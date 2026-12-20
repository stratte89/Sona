//! Platform capture + render plumbing for video calls and screen share (desktop).
//!
//! The client-core engine ([`client_core::media`]) owns codecs and crypto; this module
//! feeds it raw I420 frames and system audio, and pushes the peer's decoded frames to
//! the webview over a Tauri IPC channel (the UI paints them onto a WebGL canvas — no
//! frame ever touches disk or the DOM as an image element).
//!
//! Capture is *lazy and self-stopping*: the engine polls a source only while its track
//! is toggled on, so each capture thread starts on the first poll and exits (releasing
//! the camera / stopping screen grabs — and the camera LED) about a second after polls
//! stop. Nothing captures while a track is off.
//!
//! Backends:
//! * camera — `nokhwa` (V4L2 / AVFoundation / MSMF)
//! * screen — X11 `GetImage` via pure-Rust `x11rb` on Linux, through the MIT-SHM
//!   extension where the server offers it (Wayland needs a PipeWire portal — not
//!   wired yet, see the README); `xcap` on Windows/macOS
//! * screen audio — the whole machine via cpal: WASAPI loopback on Windows (input stream
//!   on the output device), a PulseAudio/PipeWire "monitor" input on Linux when one is
//!   exposed; absent otherwise and the toggle reports unavailable rather than failing
//!   the share. Or chosen applications only, captured one by one ([`appaudio`]):
//!   PulseAudio/PipeWire per-stream taps on Linux, WASAPI process loopback on Windows
//! * Android — capture comes from Kotlin bridges over JNI (see `android_media`); the
//!   same sources read frames from the JNI slots instead of spawning threads.
//!
//! Desktop shares are *targeted*: the user picks a monitor or a single application
//! window before the share starts ([`ScreenTarget`], [`screen_sources`]). Sharing
//! whichever monitor the platform calls primary is the wrong guess on any multi-head
//! desk — the game is on the other screen.

//! The pieces live in submodules by device: [`pixels`] (colour conversion shared by
//! all of them), [`camera`], [`screen`] (+ its X11 backend), and [`sysaudio`]. What
//! stays here is what they have in common — the lazy capture-thread mailbox every
//! video source is built on, and the sink that pushes decoded peer media out.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client_core::media::{video, MediaSink, Track, VideoSource, SCREEN_AUDIO_SAMPLES};

// Sharing chosen applications' audio rather than the whole machine's, and — on Linux —
// asking the sound server which sink our own playout uses.
#[cfg(not(target_os = "android"))]
pub(crate) mod appaudio;
mod camera;
// How wide the peer's frames go to the webview: the cap below, lifted while the webview
// shows it can carry more and the tile has the pixels to show it.
mod display;
// A local harness for the screen-share echo canceller: real playout, real monitor
// capture, real suppressor, on whatever machine runs the tests.
#[cfg(all(test, target_os = "linux"))]
mod echo_loopback_test;
// Is the captured timeline the same timeline the reference describes? Splits "these two
// signals do not correlate" into its two possible causes.
#[cfg(all(test, target_os = "linux"))]
mod echo_timebase_test;
mod pixels;
// The user's own previews, when they are wide enough to be worth scaling properly.
mod preview;
mod screen;
// When the page has stopped taking frames altogether: ask it for a fresh channel.
mod stall;
mod sysaudio;

use pixels::{scale_i420, shrink_i420};
// The capture threads are desktop-only: on Android the Kotlin bridge fills the frame
// slots over JNI and there is nothing for `SlotSource` to spawn.
#[cfg(not(target_os = "android"))]
use camera::capture_camera;
#[cfg(not(target_os = "android"))]
use screen::capture_screen;

// Android feeds its JNI frames through the same conversion the desktop capture paths
// use; on desktop those callers are inside this module already.
#[cfg(not(target_os = "android"))]
pub use camera::{list_cameras, pinned_camera, set_camera};
#[cfg(target_os = "android")]
pub(crate) use pixels::{rotate_i420, screen_to_i420, Order};
#[cfg(not(target_os = "android"))]
pub use screen::screen_sources;
pub use screen::{set_screen_target, ScreenTarget};
pub use sysaudio::{screen_audio_available, SystemAudioSource};

/// The applications whose audio can be shared on their own. On Android there is no
/// such thing — a share there is the whole device — and the type exists only so the
/// command that returns it has one signature everywhere.
#[cfg(not(target_os = "android"))]
pub use appaudio::AppList as ShareApps;
#[cfg(target_os = "android")]
#[derive(serde::Serialize)]
pub struct ShareApps {
    pub supported: bool,
    pub reason: Option<String>,
    pub apps: Vec<()>,
}

/// How long after the last engine poll a capture thread keeps running. Polls arrive
/// every ~10 ms while a track is on; 1.5 s of silence means the track is off (or the
/// call ended) and the device must be released.
const CAPTURE_LINGER: Duration = Duration::from_millis(1500);

/// Self-view preview: local capture is mirrored to the UI channel so the user sees
/// what they're sending. Track ids on the wire are offset past the real [`Track`]
/// ids (camera → 101, screen → 102) so the UI can tell self from peer.
const SELF_TRACK_BASE: u8 = 100;
/// Preview cadence: 10 fps — it's for the user to see what they are sending, not the
/// encode path. (How wide it goes is the page's room for it: see `frames::small`.)
const PREVIEW_INTERVAL: Duration = Duration::from_millis(100);

/// Width cap for the peer's frames on their way to the webview. Not an encode setting —
/// the wire still carries whatever the sender chose — only a bound on what the display
/// path has to move, which is the thing that could not keep up. See [`ShellSink::video`].
/// The floor rather than the ceiling since [`display`]: a webview that keeps up, with a
/// tile that has the pixels, is sent more (up to the stream's own width).
const PEER_MAX_W: usize = 1280;

// ── Lazy capture sources ────────────────────────────────────────────────────────────

/// Latest-frame mailbox shared between a capture thread and the engine.
struct SlotShared {
    slot: Mutex<Option<video::Frame>>,
    last_poll: Mutex<Instant>,
    running: AtomicBool,
}

impl SlotShared {
    fn new() -> Arc<SlotShared> {
        Arc::new(SlotShared {
            slot: Mutex::new(None),
            last_poll: Mutex::new(Instant::now()),
            running: AtomicBool::new(false),
        })
    }
    /// Capture threads call this to decide whether to keep going.
    fn wanted(&self) -> bool {
        self.last_poll
            .lock()
            .map(|t| t.elapsed() < CAPTURE_LINGER)
            .unwrap_or(false)
    }
    fn publish(&self, frame: video::Frame) {
        if let Ok(mut s) = self.slot.lock() {
            *s = Some(frame);
        }
    }
}

#[derive(Clone, Copy)]
enum CaptureKind {
    Camera,
    Screen,
}

/// A [`VideoSource`] backed by a lazily-spawned platform capture thread (desktop) or
/// the Kotlin JNI bridge (Android, where the bridge fills the slot instead). Every
/// frame handed to the engine is also mirrored (throttled + shrunk) to the UI channel
/// as the user's self-view.
pub struct SlotSource {
    shared: Arc<SlotShared>,
    kind: CaptureKind,
    ui: UiChannel,
    last_preview: Instant,
    screen_width: Option<Arc<std::sync::atomic::AtomicU32>>,
}

impl SlotSource {
    pub fn camera(ui: UiChannel) -> SlotSource {
        SlotSource {
            shared: SlotShared::new(),
            kind: CaptureKind::Camera,
            ui,
            last_preview: Instant::now() - PREVIEW_INTERVAL,
            screen_width: None,
        }
    }
    /// `width` is the encode governor's target capture width (see
    /// `client_core::media::SCREEN_WIDTHS`): it drops when the machine cannot encode
    /// full resolution inside its CPU budget, and the capture follows it live.
    pub fn screen(ui: UiChannel, width: Arc<std::sync::atomic::AtomicU32>) -> SlotSource {
        SlotSource {
            shared: SlotShared::new(),
            kind: CaptureKind::Screen,
            ui,
            last_preview: Instant::now() - PREVIEW_INTERVAL,
            screen_width: Some(width),
        }
    }

    /// Mirror a captured frame to the webview as the self-view.
    ///
    /// This runs on the engine's encode task, between a frame being captured and it being
    /// encoded, so it has to cost next to nothing there. Up to [`frames::PREVIEW_W`] it is
    /// the old whole-factor shrink, a tenth of a millisecond for a 1080p frame. Wider, it
    /// is scaled properly, and that is not cheap — 2.8 ms for 1920×1080 to 1280 on a
    /// Ryzen 5 3600, more on a laptop — so it is done on the preview thread instead (see
    /// [`preview`]), which is handed a copy.
    fn send_preview(&mut self, f: &video::Frame) {
        if self.last_preview.elapsed() < PREVIEW_INTERVAL {
            return;
        }
        let track = SELF_TRACK_BASE
            + match self.kind {
                CaptureKind::Camera => Track::Camera as u8,
                CaptureKind::Screen => Track::Screen as u8,
            };
        // One preview the page has not acknowledged at a time — once it has shown it
        // acknowledges them at all. One that cannot go is skipped, not queued: the next is
        // a tenth of a second behind it.
        if !frames::preview_reserve(track) {
            return;
        }
        self.last_preview = Instant::now();
        let width = frames::preview_width(track, (f.width, f.height));
        if width > frames::PREVIEW_W && preview::scale(&self.ui, track, f, width) {
            return;
        }
        preview::deliver(
            &self.ui,
            track,
            &shrink_i420(f, width.min(frames::PREVIEW_W)),
        );
    }
}

impl VideoSource for SlotSource {
    fn frame(&mut self) -> Option<video::Frame> {
        if let Ok(mut t) = self.shared.last_poll.lock() {
            *t = Instant::now();
        }
        #[cfg(not(target_os = "android"))]
        if !self.shared.running.swap(true, Ordering::Relaxed) {
            let shared = self.shared.clone();
            let kind = self.kind;
            let width = self.screen_width.clone();
            std::thread::Builder::new()
                .name("sona-media-capture".into())
                .spawn(move || {
                    let r = match kind {
                        CaptureKind::Camera => capture_camera(&shared),
                        CaptureKind::Screen => capture_screen(&shared, width),
                    };
                    if let Err(e) = r {
                        crate::diag!("[media] capture ended: {e}");
                        // Its switch goes off, as the button would turn it off, and the
                        // page is told — rather than the engine respawning this failed
                        // thread at every poll while the button stays lit.
                        crate::call::capture::capture_lost(
                            match kind {
                                CaptureKind::Camera => crate::call::capture::Lost::Camera,
                                CaptureKind::Screen => crate::call::capture::Lost::Screen,
                            },
                            Some("failed"),
                        );
                    }
                    shared.running.store(false, Ordering::Relaxed);
                })
                .ok();
        }
        // Kotlin pushes frames over JNI into per-track slots (see android_media);
        // start/stop is driven by the toggle commands, not by polling.
        #[cfg(target_os = "android")]
        let frame = crate::android_media::take_frame(matches!(self.kind, CaptureKind::Camera));
        #[cfg(not(target_os = "android"))]
        let frame = self.shared.slot.lock().ok()?.take();
        if let Some(f) = frame.as_ref() {
            self.send_preview(f);
        }
        frame
    }

    /// A share (or the camera) begins: what waits in the slot was captured while the track
    /// was off — the capture thread runs on for [`CAPTURE_LINGER`] after the last poll, and
    /// its last frame stays here for as long as nothing polls — and is not this share's.
    fn begin(&mut self) {
        #[cfg(target_os = "android")]
        let _ = crate::android_media::take_frame(matches!(self.kind, CaptureKind::Camera));
        #[cfg(not(target_os = "android"))]
        if let Ok(mut s) = self.shared.slot.lock() {
            *s = None;
        }
    }
}

// ── Sink: decoded peer media → UI channel + speaker mixer ───────────────────────────

/// Wire format of one UI video message: `track(1) || w(2 BE) || h(2 BE) || I420`.
/// `w == h == 0` means "track off — hide the tile". The UI feeds the planes straight
/// into a WebGL YUV shader; nothing is re-encoded. `track` is a raw byte: real
/// [`Track`] ids for peer media, [`SELF_TRACK_BASE`]-offset ids for the self-view.
fn ui_frame(track: u8, frame: Option<&video::Frame>) -> Vec<u8> {
    let (w, h, planes): (u16, u16, &[u8]) = match frame {
        Some(f) => (f.width as u16, f.height as u16, &f.i420),
        None => (0, 0, &[]),
    };
    let mut msg = Vec::with_capacity(5 + planes.len());
    msg.push(track);
    msg.extend_from_slice(&w.to_be_bytes());
    msg.extend_from_slice(&h.to_be_bytes());
    msg.extend_from_slice(planes);
    msg
}

/// Flow control for every frame on its way to the webview, and the size each goes at.
pub mod frames;

/// One of the peer's video tracks has stopped: its display state is forgotten and the page
/// is sent the zero-sized frame that takes its tile down. Also used when the media session
/// carrying it has gone (see `call::engine`), which says nothing on its own.
pub fn peer_track_off(ui: &UiChannel, track: Track) {
    stream_off(ui, track as u8);
}

/// The stream on channel id `id` has stopped (a 1:1 peer track, or a group member's
/// stream): its display state is forgotten and the page is sent the off marker.
pub fn stream_off(ui: &UiChannel, id: u8) {
    frames::off(id);
    if let Ok(ch) = ui.lock() {
        if let Some(ch) = ch.as_ref() {
            let _ = ch.send(tauri::ipc::InvokeResponseBody::Raw(ui_frame(id, None)));
        }
    }
}

/// Live handle the UI (re)binds its IPC channel to; survives webview reloads.
pub type UiChannel = Arc<Mutex<Option<tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>>>>;

/// [`MediaSink`] pushing video to the webview and screen audio into the speaker mix.
pub struct ShellSink {
    pub ui: UiChannel,
    /// Into the playout mixer in `audio.rs` (summed with the peer's voice).
    pub aux: crate::audio::AuxSink,
}

// A group call's members' media, by member: their streams on the channel's ids 3..=16.
mod group_sink;
pub(crate) use group_sink::GroupShellSink;

/// A frame of a stream shown as a thumbnail, at `width`: through the same credit as any
/// other (a page that has stopped taking frames must not be buried in small ones either),
/// scaled with the same filter — a 1920 share to 320 by decimation is mostly aliasing — and
/// recorded as a thumbnail's, so nothing about it reaches a governor.
fn thumbnail(ui: &UiChannel, track: u8, frame: video::Frame, width: usize) {
    if !frames::reserve_thumb(track) {
        return;
    }
    let frame = scale_i420(frame, width);
    if let Ok(ch) = ui.lock() {
        if let Some(ch) = ch.as_ref() {
            frames::sent_thumb(track, frame.width);
            let _ = ch.send(tauri::ipc::InvokeResponseBody::Raw(ui_frame(
                track,
                Some(&frame),
            )));
            return;
        }
    }
    frames::release(track);
}

impl MediaSink for ShellSink {
    fn video(&mut self, track: Track, frame: video::Frame) {
        peer_frame(&self.ui, track as u8, frame);
    }
    fn video_off(&mut self, track: Track) {
        peer_track_off(&self.ui, track);
    }
    fn screen_audio(&mut self, pcm: &[i16; SCREEN_AUDIO_SAMPLES]) {
        self.aux.push(*pcm); // mixer full → the oldest frame goes, not this one
    }
}

/// A decoded frame of the peer stream on channel id `track` (a 1:1 peer track, or a group
/// member's stream), on its way to the webview: flow control, the road it takes (large or
/// thumbnail), and the size it goes at.
fn peer_frame(ui: &UiChannel, track: u8, frame: video::Frame) {
    // Do not hand the webview a frame while it still owes us for the last ones.
    //
    // A 1080p I420 frame is 3.1 MB, and Tauri delivers a payload this size by parking
    // it in a process-wide map and asking the webview to come and fetch it. That map
    // is unbounded. Sending unconditionally at 20 fps therefore does not "run slowly"
    // when the webview cannot keep up — it accumulates 62 MB a second of frames nobody
    // has collected, until the UI stops responding and the process dies. Both ends of
    // a call saw exactly that, and only once a hardware encoder started delivering a
    // real 20 fps: the software encoder had been rate-limiting this path by accident.
    //
    // The self-view beside this has always been throttled and shrunk; peer frames were
    // the one video path with no limit of any kind on them.
    frames::offered(track, frame.width, frame.height);
    // A stream in a small tile — beside the one being watched, or with the stage down
    // in the corner bubble — goes small and slow, and never past the governor below
    // (see `frames::small`). Everything after this is a stream shown large.
    match frames::route(track) {
        frames::Route::Governed => {}
        frames::Route::Thumb(width) => return thumbnail(ui, track, frame, width),
        frames::Route::Skip => return,
    }
    if !frames::reserve(track) {
        return; // webview is behind — drop this frame, keep the newest
    }
    // Shrink before crossing to the webview. The credit above stops a slow webview
    // from being buried, but dropping frames is how it pays for that, and the reported
    // result was exactly what that trades for: no more freezing, plenty of choppiness.
    // Every megabyte here costs the delivery path twice — once to hand over, once to
    // fetch — so a 1080p frame at 3.1 MB is most of the reason the webview cannot keep
    // up in the first place. At [`PEER_MAX_W`] it is 1.4 MB and the same webview paints
    // more than twice as many of them.
    //
    // The cost is sharpness on a full-screen share of small text, which is real; the
    // benefit is a share that moves. A frozen sharp frame is worth less than a soft
    // moving one, and the encoder still sends full resolution — this is only what the
    // *display* path carries.
    //
    // Scaled, not decimated. This used to be the thumbnail's whole-factor shrink,
    // which takes a 1920-wide frame to 960×540 (every second pixel of every second
    // row) rather than the 1280×720 this was meant to be: a full-size share arrived
    // and was shown at half size, aliased, whatever the sender did.
    //
    // [`PEER_MAX_W`] is where this starts, not where it has to stay: a webview that
    // keeps up and a tile with the pixels for it get the stream at up to its own size
    // (see [`display`]), and go back to the cap the moment that stops being true.
    let width = frames::width(track, frame.width);
    let frame = scale_i420(frame, width);
    if let Ok(ch) = ui.lock() {
        if let Some(ch) = ch.as_ref() {
            // Recorded before the send: the acknowledgement can come back first.
            frames::sent(track, frame.width);
            let _ = ch.send(tauri::ipc::InvokeResponseBody::Raw(ui_frame(
                track,
                Some(&frame),
            )));
            return;
        }
    }
    frames::release(track); // no channel bound; reservation unspent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_frame_layout() {
        let f = video::Frame {
            width: 32,
            height: 16,
            i420: vec![7u8; 32 * 16 * 3 / 2],
        };
        let m = ui_frame(Track::Camera as u8, Some(&f));
        assert_eq!(m[0], Track::Camera as u8);
        assert_eq!(u16::from_be_bytes([m[1], m[2]]), 32);
        assert_eq!(u16::from_be_bytes([m[3], m[4]]), 16);
        assert_eq!(m.len(), 5 + 32 * 16 * 3 / 2);
        let off = ui_frame(Track::Screen as u8, None);
        assert_eq!(off.len(), 5);
        assert_eq!(&off[1..5], &[0, 0, 0, 0]);
    }

    /// A share that stops and starts again never opens with a frame its capture grabbed in
    /// between. The capture thread runs on for [`CAPTURE_LINGER`] after the last poll and
    /// its last frame stays in the slot — for hours, if nothing polls — and the next
    /// share's first poll took it: whatever was on the screen after the last share
    /// stopped, maybe another window, sent to whoever watches the next one.
    #[test]
    fn a_share_never_opens_with_a_frame_captured_while_it_was_off() {
        let ui: UiChannel = Arc::new(Mutex::new(None));
        let mut src = SlotSource::screen(ui, Arc::new(std::sync::atomic::AtomicU32::new(0)));
        // A capture thread is running (none is started here: it would grab the screen).
        src.shared.running.store(true, Ordering::Relaxed);
        let frame = |v: u8| video::Frame {
            width: 16,
            height: 16,
            i420: vec![v; 16 * 16 * 3 / 2],
        };
        let first = |f: Option<video::Frame>| f.map(|f| f.i420[0]);
        // Sharing: the newest frame captured is what the encoder gets.
        src.begin();
        src.shared.publish(frame(1));
        src.shared.publish(frame(2));
        assert_eq!(first(src.frame()), Some(2));
        assert_eq!(first(src.frame()), None, "nothing new since");
        src.shared.publish(frame(3));
        assert_eq!(first(src.frame()), Some(3), "mid-share, as before");
        // The share stops (no more polls); the capture grabs once more as it lingers.
        src.shared.publish(frame(4));
        // The next share begins: not with that.
        src.begin();
        assert_eq!(first(src.frame()), None, "a frame from between the shares");
        src.shared.publish(frame(5));
        assert_eq!(first(src.frame()), Some(5));
    }

    #[test]
    fn only_the_peer_tracks_are_governed() {
        // The self-view (101/102) and anything unknown have no governor: the cap, as
        // before. (The self-view comes through `frames` only for its own one-at-a-time
        // credit, never `width`; this is the guarantee that it could not be raised if it
        // did.) "Unknown" was 7 here until a group call's members' streams took 3..=16
        // (`call::group_streams`); those are peer streams with governors of their own, so
        // the unknown ids are the ones either side of them.
        assert_eq!(frames::width(101, 480), 480);
        assert_eq!(frames::width(102, 1920), PEER_MAX_W);
        for unknown in [0, 17, 100, 255] {
            assert_eq!(frames::width(unknown, 1920), PEER_MAX_W, "{unknown}");
        }
        // The peer's camera arrives at 640×480 and goes on at that size.
        frames::offered(Track::Camera as u8, 640, 480);
        assert_eq!(frames::width(Track::Camera as u8, 640), 640);
    }
}
