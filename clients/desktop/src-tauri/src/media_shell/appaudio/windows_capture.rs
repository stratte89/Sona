//! One process loopback capture: activating it, opening the stream, and the thread that
//! pumps its packets into the mix.
//!
//! The virtual device has no mix format of its own (`GetMixFormat` is not implemented),
//! so the format is ours to state: 48 kHz stereo 16-bit, which is what the share is
//! encoded from.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{implement, IUnknown, Interface, Ref, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::BLOB;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

use super::Com;
use crate::media_shell::appaudio::mix::{Feed, Mixer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// This process tree and nothing else.
    Include,
    /// Everything but this process tree.
    Exclude,
}

/// Signalled by Windows when the asynchronous activation has finished.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(Arc<(Mutex<bool>, Condvar)>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let mut done = self.0 .0.lock().unwrap_or_else(|p| p.into_inner());
        *done = true;
        self.0 .1.notify_all();
        Ok(())
    }
}

/// How long to wait for Windows to finish activating the loopback device.
pub(super) const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);

/// What `ActivateAudioInterfaceAsync` reads: the process loopback parameters, and the
/// `PROPVARIANT` whose blob points at them. One allocation, so the pointer cannot outlive
/// what it points at.
///
/// The `ManuallyDrop` around the variant is the point of this type. In the `windows`
/// crate a `PROPVARIANT` is not plain data: it implements `Drop`, and its drop calls
/// `PropVariantClear`, which for a `VT_BLOB` hands `pBlobData` to `CoTaskMemFree`. That
/// is right for a variant COM filled in, and wrong for this one, whose blob is `params`
/// — memory Rust allocated and Rust frees. Up to 0.1.67 the variant and the parameters
/// were two boxes, both dropped after every activation, under a comment saying the
/// variant was "never cleared": dropping the variant's box freed the parameters, freeing
/// the parameters' box freed them again, and Windows ended the process with
/// STATUS_HEAP_CORRUPTION (0xc0000374) the moment a share started capturing an
/// application — or, on Windows 11, any share with system audio. Wrapped, the variant
/// has no drop at all, and the one allocation has exactly one owner.
struct Request {
    params: AUDIOCLIENT_ACTIVATION_PARAMS,
    variant: ManuallyDrop<PROPVARIANT>,
}

impl Request {
    fn new(pid: u32, mode: Mode) -> Box<Request> {
        let mut request = Box::new(Request {
            params: AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: match mode {
                            Mode::Include => PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                            Mode::Exclude => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                        },
                    },
                },
            },
            variant: ManuallyDrop::new(PROPVARIANT::default()),
        });
        let blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: std::ptr::addr_of_mut!(request.params).cast(),
        };
        // SAFETY: a default PROPVARIANT is VT_EMPTY, all zeroes; this makes it a VT_BLOB
        // by writing the tag and the member that tag selects. The blob points into the
        // same box, whose contents are never moved out of it.
        unsafe {
            let tagged = &mut *request.variant.Anonymous.Anonymous;
            tagged.vt = VT_BLOB;
            tagged.Anonymous.blob = blob;
        }
        request
    }
}

/// A [`Request`] that has been handed to Windows.
///
/// Freed only by [`InFlight::finished`], which is called once the completion handler has
/// run: Windows is done with it then. Dropped any other way — the wait timing out, the
/// call failing before any operation began, an early return, a panic — it is leaked on
/// purpose. Windows may still be about to read it, and a few dozen bytes never returned
/// are nothing beside a read of freed memory.
struct InFlight(Option<Box<Request>>);

impl InFlight {
    fn variant(&self) -> *const PROPVARIANT {
        self.0
            .as_deref()
            .map_or(std::ptr::null(), |r| &*r.variant as *const PROPVARIANT)
    }

    fn finished(mut self) {
        drop(self.0.take());
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(request) = self.0.take() {
            Box::leak(request);
        }
    }
}

/// An `IAudioClient` for the process loopback of `pid`.
///
/// SAFETY: the caller holds a [`Com`] guard for this thread. Everything handed to
/// Windows is owned by an [`InFlight`] for as long as Windows may read it.
pub(super) unsafe fn activate(pid: u32, mode: Mode) -> Result<IAudioClient, String> {
    let request = InFlight(Some(Request::new(pid, mode)));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(gate.clone()).into();
    crate::crumb!("share-audio: activating process loopback");
    let operation = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(request.variant()),
        &handler,
    )
    .map_err(|e| format!("process loopback is not available ({e})"))?;

    {
        let (lock, cv) = &*gate;
        let mut done = lock.lock().unwrap_or_else(|p| p.into_inner());
        let deadline = Instant::now() + ACTIVATE_TIMEOUT;
        while !*done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Still in flight: `request` is leaked on the way out, for whenever it
                // lands.
                return Err("Windows did not finish activating process loopback".into());
            }
            done = cv
                .wait_timeout(done, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
    request.finished();

    let mut result = HRESULT(0);
    let mut interface: Option<IUnknown> = None;
    operation
        .GetActivateResult(&mut result, &mut interface)
        .map_err(|e| e.to_string())?;
    result
        .ok()
        .map_err(|e| format!("process loopback was refused ({e})"))?;
    interface
        .ok_or("process loopback returned no audio client")?
        .cast::<IAudioClient>()
        .map_err(|e| e.to_string())
}

/// The capture format: what the share is encoded from, so nothing is converted twice.
fn capture_format() -> WAVEFORMATEX {
    const CHANNELS: u16 = 2;
    const BITS: u16 = 16;
    let rate = client_core::call::SAMPLE_RATE;
    let align = CHANNELS * BITS / 8;
    WAVEFORMATEX {
        wFormatTag: 1, // WAVE_FORMAT_PCM
        nChannels: CHANNELS,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * align as u32,
        nBlockAlign: align,
        wBitsPerSample: BITS,
        cbSize: 0,
    }
}

/// 200 ms, in the 100 ns units WASAPI counts buffers in.
///
/// Capacity, not latency: the stream is event-driven and each packet is taken as it is
/// signalled. What the size buys is room for this thread to be late — a buffer of one
/// 20 ms period overflows the first time the scheduler holds it back for two.
const BUFFER_HNS: i64 = 2_000_000;

/// An initialised, not yet started, capture of `pid`.
///
/// Tried twice, on a fresh client each time: first asking the engine to convert to our
/// format, which is what the virtual device is meant to do; then with the bare
/// loopback flags, for a build that does not accept the first set.
unsafe fn open_client(pid: u32, mode: Mode, tally: &Tally) -> Result<IAudioClient, String> {
    let format = capture_format();
    let base = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let mut last = String::new();
    for (attempt, flags) in [
        base | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
        base,
    ]
    .into_iter()
    .enumerate()
    {
        let client = activate(pid, mode)?;
        crate::crumb!("share-audio: opening the process loopback stream");
        match client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            BUFFER_HNS,
            0,
            &format,
            None,
        ) {
            Ok(()) => {
                tally.converted.store(attempt == 0, Ordering::Relaxed);
                if attempt > 0 {
                    crate::diag!(
                        "[media] share-audio: process loopback would not convert to 48 kHz stereo ({last}); opened without asking it to"
                    );
                }
                return Ok(client);
            }
            Err(e) => last = format!("the loopback stream could not be opened ({e})"),
        }
    }
    Err(last)
}

/// How much sooner than the interval this process's captures come due: up to 9% of it,
/// in eight steps. Process ids are multiples of four, so they are divided first — taken
/// as they are, they would fall into two steps.
fn stagger(pid: u32, interval: Duration) -> Duration {
    interval * ((pid / 4) % 8) / 80
}

/// How long a capture is given to stop before it is left behind (see `ProcTap::halt`).
const STOP_WAIT: Duration = Duration::from_secs(1);

/// How long a capture must have heard nothing before a refresh counts as unnoticeable.
const QUIET: Duration = Duration::from_millis(300);

/// Set by tests, in ms: the refresh interval to use instead of the platform's.
#[cfg(test)]
pub(super) static REFRESH_FOR_TESTS: AtomicU64 = AtomicU64::new(0);

/// How often a process-loopback stream is re-created; `None`: never.
///
/// Below build 26100 (Windows 10, and Windows 11 up to 23H2) a process-loopback stream
/// turns crackly after anything from ten minutes to a few hours and stays that way until
/// it is re-created — a Microsoft bug, fixed only in 24H2 and not back-ported (OBS
/// issue 8064). So there, every capture is re-created before it is ten minutes old.
/// `SONA_PROCLOOP_REFRESH_SECS` overrides it (0: never), for testing and diagnosis.
pub(super) fn refresh_interval() -> Option<Duration> {
    #[cfg(test)]
    {
        let ms = REFRESH_FOR_TESTS.load(Ordering::Relaxed);
        if ms > 0 {
            return Some(Duration::from_millis(ms));
        }
    }
    static FROM_ENV: std::sync::OnceLock<Option<Option<Duration>>> = std::sync::OnceLock::new();
    let from_env = *FROM_ENV.get_or_init(|| {
        let secs: u64 = std::env::var("SONA_PROCLOOP_REFRESH_SECS")
            .ok()?
            .parse()
            .ok()?;
        Some((secs > 0).then(|| Duration::from_secs(secs)))
    });
    from_env.unwrap_or_else(|| (super::os_build() < 26_100).then(|| Duration::from_secs(600)))
}

// Failures the fallback tests put into real captures.
#[cfg(test)]
#[path = "windows_inject.rs"]
pub(super) mod inject;

/// A sample this far from zero counts as sound (about −60 dBFS).
const AUDIBLE: i16 = 32;

/// What a capture has delivered so far. `heard` is the system path's self-check; the
/// rest goes into the log when the capture ends, and is what the Windows tests read to
/// see what the audio engine actually does.
pub(super) struct Tally {
    /// Packets that carried audible sound.
    pub(super) heard: AtomicU64,
    pub(super) packets: AtomicU64,
    pub(super) frames: AtomicU64,
    /// Packets the engine marked silent.
    pub(super) silent: AtomicU64,
    /// Packets the engine marked as following a gap in the stream.
    pub(super) gaps: AtomicU64,
    /// Waits of 200 ms that ended with nothing signalled.
    pub(super) idle: AtomicU64,
    /// The largest and smallest packet, in frames.
    pub(super) largest: AtomicU32,
    pub(super) smallest: AtomicU32,
    /// The engine accepted the first set of flags, the one that asks it to convert.
    pub(super) converted: AtomicBool,
    /// Streams re-created under this capture (see [`ProcTap::refresh`]).
    pub(super) refreshes: AtomicU64,
    /// When the capture (counted from [`Tally::born`]) last heard sound, in ms.
    last_audible: AtomicU64,
    born: Instant,
}

impl Tally {
    fn new() -> Tally {
        Tally {
            heard: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            silent: AtomicU64::new(0),
            gaps: AtomicU64::new(0),
            idle: AtomicU64::new(0),
            largest: AtomicU32::new(0),
            smallest: AtomicU32::new(u32::MAX),
            converted: AtomicBool::new(false),
            refreshes: AtomicU64::new(0),
            last_audible: AtomicU64::new(0),
            born: Instant::now(),
        }
    }

    /// How long since this capture last heard anything (since it began, if never).
    fn quiet_for(&self) -> Duration {
        let now = self.born.elapsed().as_millis() as u64;
        Duration::from_millis(now.saturating_sub(self.last_audible.load(Ordering::Relaxed)))
    }

    fn summary(&self) -> String {
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "{} packets of {}–{} frames, {} frames, {} audible, {} silent, {} after a gap, {} idle waits",
            get(&self.packets),
            self.smallest.load(Ordering::Relaxed).min(self.largest.load(Ordering::Relaxed)),
            self.largest.load(Ordering::Relaxed),
            get(&self.frames),
            get(&self.heard),
            get(&self.silent),
            get(&self.gaps),
            get(&self.idle),
        )
    }
}

/// A running capture of one process tree (or of everything but one).
pub(super) struct ProcTap {
    stop: Arc<AtomicBool>,
    /// Set as the capture thread ends, however it ends (see [`Ending`]).
    done: Arc<AtomicBool>,
    /// Why the capture thread ended, when it ended on an error or a panic.
    error: Arc<Mutex<Option<String>>>,
    pub(super) tally: Arc<Tally>,
    /// `None` only while a refresh hands it from one stream to the next.
    feed: Option<Arc<Feed>>,
    /// Joined when the tap is dropped (see `Drop`).
    thread: Option<std::thread::JoinHandle<()>>,
    pid: u32,
    mode: Mode,
    /// When this stream — not the tap — was opened (see [`ProcTap::refresh_due`]).
    opened: Instant,
}

/// The capture thread's last act, however the thread ends — returning, failing, or
/// panicking: the tap is marked ended, and a panic is given as the reason.
///
/// Before this, `done` was set by the last line of the thread, which a panic never
/// reaches. A capture whose thread had died then looked exactly like a capture of
/// something quiet: the share went on sending silence, `reconcile` never saw anything
/// end, and the system path's fallback to the output device was never taken.
struct Ending {
    done: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
}

impl Ending {
    fn because(&self, why: String) {
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(why);
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.error
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_or_insert_with(|| "the capture thread panicked".into());
        }
        self.done.store(true, Ordering::Release);
    }
}

impl ProcTap {
    /// Start capturing. Returns once the stream is running, so a failure is known here
    /// rather than as silence later.
    pub(super) fn open(pid: u32, mode: Mode, mixer: &Arc<Mixer>) -> Result<ProcTap, String> {
        ProcTap::start(pid, mode, mixer, None)
    }

    /// Open a stream; into the given feed, counted on the given tally, when it replaces
    /// one (see [`ProcTap::refresh`]).
    fn start(
        pid: u32,
        mode: Mode,
        mixer: &Arc<Mixer>,
        carry: Option<(Arc<Feed>, Arc<Tally>)>,
    ) -> Result<ProcTap, String> {
        #[cfg(test)]
        if let Some(e) = inject::refused(pid, mode) {
            return Err(e);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (feed, tally) = match carry {
            Some((feed, tally)) => (Some(feed), tally),
            None => (None, Arc::new(Tally::new())),
        };
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<Arc<Feed>, String>>();
        let ending = Ending {
            done: done.clone(),
            error: error.clone(),
        };
        let (t_stop, t_tally, t_mixer) = (stop.clone(), tally.clone(), mixer.clone());
        let thread = std::thread::Builder::new()
            .name("sona-proctap".into())
            .spawn(move || {
                // First in, so last out: whatever happens below, the tap is marked ended.
                let ending = ending;
                let _com = Com::enter();
                let started = Instant::now();
                // SAFETY: see `capture`; COM is initialised on this thread for its life.
                let ended =
                    unsafe { capture(pid, mode, &t_mixer, feed, &ready_tx, &t_stop, &t_tally) };
                crate::diag!(
                    "[media] share-audio: process loopback of {pid} ({mode:?}) ended after {:.1} s{}: {}",
                    started.elapsed().as_secs_f32(),
                    ended.as_ref().err().map(|e| format!(" ({e})")).unwrap_or_default(),
                    t_tally.summary()
                );
                if let Err(e) = ended {
                    // Before the stream was up this is the answer `open` is waiting
                    // for; after, it is why the audio stopped.
                    let _ = ready_tx.send(Err(e.clone()));
                    ending.because(e);
                }
            })
            .map_err(|e| e.to_string())?;
        let feed = match ready_rx.recv_timeout(ACTIVATE_TIMEOUT * 3) {
            Ok(Ok(feed)) => feed,
            Ok(Err(e)) => return Err(e),
            // The thread is gone without a word: it panicked. `Ending` has said so.
            Err(RecvTimeoutError::Disconnected) => {
                return Err(error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                    .unwrap_or_else(|| "the loopback capture ended before it started".into()))
            }
            Err(RecvTimeoutError::Timeout) => {
                stop.store(true, Ordering::Relaxed);
                return Err("the loopback capture did not start".into());
            }
        };
        Ok(ProcTap {
            stop,
            done,
            error,
            tally,
            feed: Some(feed),
            thread: Some(thread),
            pid,
            mode,
            opened: Instant::now(),
        })
    }

    /// Stop the stream and wait for its thread — but not for ever: a capture stuck inside
    /// the audio service must not hold the capture side, and with it the share's way to
    /// fall back, hostage. False if it did not stop within [`STOP_WAIT`]; its thread is
    /// then left to finish on its own. The feed stays open either way.
    fn halt(&mut self) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        let Some(thread) = self.thread.take() else {
            return true;
        };
        let asked = Instant::now();
        while !thread.is_finished() && asked.elapsed() < STOP_WAIT {
            std::thread::sleep(Duration::from_millis(5));
        }
        if thread.is_finished() {
            let _ = thread.join();
            true
        } else {
            crate::diag!(
                "[media] share-audio: the capture of {} ({:?}) did not stop within {} ms — left behind",
                self.pid,
                self.mode,
                STOP_WAIT.as_millis()
            );
            false
        }
    }

    /// Is this stream due to be re-created? (See [`refresh_interval`].) Before the
    /// interval is up, as soon as it has been quiet for a moment past four fifths of it,
    /// so that the seam falls where there is nothing to hear; at the interval, regardless.
    /// Captures of different processes come due at slightly different times, so that a
    /// share of many applications does not re-create them all on one pass.
    pub(super) fn refresh_due(&self) -> bool {
        // A capture that ended on its own is an ended capture, not a quiet one.
        if self.ended() {
            return false;
        }
        let Some(interval) = refresh_interval() else {
            return false;
        };
        let limit = interval - stagger(self.pid, interval);
        let age = self.opened.elapsed();
        age >= limit || (age >= limit * 4 / 5 && self.tally.quiet_for() >= QUIET)
    }

    /// Re-create the stream: stop the old one, wait for it, open a new one into the same
    /// feed. The feed's cushion bridges the moment between them; the far end hears no
    /// fade and no re-priming, as a new feed would make it.
    pub(super) fn refresh(&mut self, mixer: &Arc<Mixer>) -> Result<(), String> {
        let age = self.opened.elapsed();
        if !self.halt() {
            return Err("the old stream did not stop".into());
        }
        // Ended by itself, or its feed already given up: nothing to revive — reviving it
        // would put a live stream into a feed the mix has dropped, and the silence would
        // be reported nowhere.
        if self.ended() && self.error.lock().map_or(true, |e| e.is_some()) {
            return Err(self.error());
        }
        if self.feed.as_ref().is_none_or(|f| f.is_closed()) {
            return Err("the capture's feed was closed".into());
        }
        #[cfg(test)]
        if inject::REFUSE_REFRESH.swap(false, Ordering::Relaxed) {
            return Err("injected failure (re-creation)".into());
        }
        let Some(feed) = self.feed.take() else {
            return Err("the capture had no feed".into());
        };
        feed.seam();
        match ProcTap::start(
            self.pid,
            self.mode,
            mixer,
            Some((feed.clone(), self.tally.clone())),
        ) {
            Ok(fresh) => {
                crate::diag!(
                    "[media] share-audio: re-created the capture of {} ({:?}) after {:.0} s",
                    self.pid,
                    self.mode,
                    age.as_secs_f32()
                );
                *self = fresh;
                self.tally.refreshes.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e) => {
                self.feed = Some(feed);
                let why = format!("re-creating it failed ({e})");
                *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(why.clone());
                self.done.store(true, Ordering::Release);
                Err(why)
            }
        }
    }

    pub(super) fn ended(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub(super) fn error(&self) -> String {
        self.error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .unwrap_or_else(|| "the loopback capture stopped".into())
    }
}

impl Drop for ProcTap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(feed) = self.feed.take() {
            feed.close();
        }
        // Gone means closed, not merely told to close. On Server 2022 (build 20348) a
        // second capture of a process tree that is still being captured is refused at
        // `Initialize` with E_UNEXPECTED (seen on the Windows runners) — and a tap that
        // is dropped and opened again straight away is exactly that: an application
        // unticked and ticked again, which would then be listed as uncapturable for the
        // rest of the call. The thread sees `stop` within one packet (10 ms on every
        // engine measured), and within one idle wait (200 ms) if packets ever stop; the
        // wait is bounded all the same (see `halt`).
        self.halt();
    }
}

/// An event handle, closed when dropped.
struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from `CreateEventW` and is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The capture thread's body: open, start, and pump packets into a feed until told to
/// stop.
///
/// SAFETY: every pointer handed to WASAPI is to a live local; the buffer returned by
/// `GetBuffer` is read only between that call and the matching `ReleaseBuffer`, for
/// exactly the frame count it reported, in the 16-bit stereo layout the stream was
/// initialised with.
#[allow(clippy::too_many_arguments)]
unsafe fn capture(
    pid: u32,
    mode: Mode,
    mixer: &Arc<Mixer>,
    feed: Option<Arc<Feed>>,
    ready: &Sender<Result<Arc<Feed>, String>>,
    stop: &AtomicBool,
    tally: &Tally,
) -> Result<(), String> {
    let client = open_client(pid, mode, tally)?;
    let event = Event(CreateEventW(None, false, false, None).map_err(|e| e.to_string())?);
    client.SetEventHandle(event.0).map_err(|e| e.to_string())?;
    let packets: IAudioCaptureClient = client.GetService().map_err(|e| e.to_string())?;
    crate::crumb!("share-audio: starting process loopback capture");
    client.Start().map_err(|e| e.to_string())?;
    crate::crash::census(); // which audio add-ons the capture brought in

    let feed = feed.unwrap_or_else(|| mixer.add());
    let _ = ready.send(Ok(feed.clone()));
    let mut silence = Vec::<i16>::new();
    let mut pump = || -> Result<(), String> {
        while !stop.load(Ordering::Relaxed) {
            #[cfg(test)]
            if inject::stream_fails(tally.packets.load(Ordering::Relaxed)) {
                return Err("injected failure (the stream broke)".into());
            }
            // Nothing playing means no events at all, so the wait is bounded and a
            // timeout is the ordinary case, not a fault.
            let woke = WaitForSingleObject(event.0, 200);
            if woke == WAIT_TIMEOUT {
                tally.idle.fetch_add(1, Ordering::Relaxed);
            } else if woke != WAIT_OBJECT_0 {
                return Err("waiting for audio failed".into());
            }
            loop {
                let pending = packets.GetNextPacketSize().map_err(|e| e.to_string())?;
                if pending == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut::<u8>();
                let mut frames = 0u32;
                let mut flags = 0u32;
                packets
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(|e| e.to_string())?;
                tally.packets.fetch_add(1, Ordering::Relaxed);
                tally.frames.fetch_add(frames as u64, Ordering::Relaxed);
                tally.largest.fetch_max(frames, Ordering::Relaxed);
                tally.smallest.fetch_min(frames, Ordering::Relaxed);
                if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                    tally.gaps.fetch_add(1, Ordering::Relaxed);
                }
                let samples = frames as usize * 2;
                #[cfg(test)]
                let deaf = inject::deaf(mode);
                #[cfg(not(test))]
                let deaf = false;
                if deaf || data.is_null() || flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    // "Silent" packets carry no valid data but still occupy time.
                    tally.silent.fetch_add(1, Ordering::Relaxed);
                    silence.clear();
                    silence.resize(samples, 0);
                    feed.push(&silence);
                } else {
                    let pcm = std::slice::from_raw_parts(data.cast::<i16>(), samples);
                    if pcm.iter().any(|s| s.unsigned_abs() > AUDIBLE as u16) {
                        tally.heard.fetch_add(1, Ordering::Relaxed);
                        tally
                            .last_audible
                            .store(tally.born.elapsed().as_millis() as u64, Ordering::Relaxed);
                    }
                    feed.push(pcm);
                }
                packets.ReleaseBuffer(frames).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    };
    let ended = pump();
    #[cfg(test)]
    if inject::SLOW_STOP.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_secs(5));
    }
    let _ = client.Stop();
    // Stopped on purpose, the feed is the tap's to close or to hand on (see `refresh`);
    // ended by a fault, what it delivered plays out and it leaves the mix.
    if ended.is_err() {
        feed.close();
    }
    ended
}

/// A capture's stream with nothing of ours around it — no thread, no feed: opened, and
/// when `run` is given, started, left running that long, and stopped. For the tests that
/// tell what Windows keeps per stream from what this code keeps.
///
/// SAFETY: the caller holds a [`Com`] guard for this thread.
#[cfg(test)]
pub(super) unsafe fn bare_stream(
    pid: u32,
    mode: Mode,
    run: Option<Duration>,
) -> Result<(), String> {
    let client = open_client(pid, mode, &Tally::new())?;
    if let Some(run) = run {
        let event = Event(CreateEventW(None, false, false, None).map_err(|e| e.to_string())?);
        client.SetEventHandle(event.0).map_err(|e| e.to_string())?;
        let _packets: IAudioCaptureClient = client.GetService().map_err(|e| e.to_string())?;
        client.Start().map_err(|e| e.to_string())?;
        std::thread::sleep(run);
        let _ = client.Stop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    use super::*;

    /// Where a capture's handles go, stage by stage: streams opened (`Initialize`) and
    /// released; then opened, started and stopped as `capture` does, with no thread.
    /// Printed only — the live test that opens fifty whole captures asserts on growth.
    #[test]
    fn handles_across_opening_and_starting_streams() {
        let _com = Com::enter();
        let me = std::process::id();
        let count = || {
            let mut n = 0u32;
            // SAFETY: a count into a local.
            unsafe {
                let _ = GetProcessHandleCount(GetCurrentProcess(), &mut n);
            }
            n
        };
        // SAFETY: COM is initialised on this thread.
        let run = |start: bool| unsafe {
            bare_stream(me, Mode::Include, start.then_some(Duration::ZERO))
        };
        if let Err(e) = run(false) {
            eprintln!("handles: no stream could be opened here ({e})");
            return;
        }
        let opened = count();
        for _ in 0..50 {
            let _ = run(false);
        }
        let after_open = count();
        for _ in 0..50 {
            let _ = run(true);
        }
        let after_start = count();
        eprintln!(
            "handles: fifty streams opened and released {opened} → {after_open}; fifty opened, started and stopped {after_open} → {after_start}"
        );
    }

    #[test]
    fn captures_of_consecutive_processes_come_due_at_eight_different_times() {
        let interval = Duration::from_secs(600);
        let mut at: Vec<Duration> = (1..=8).map(|k| stagger(4 * k, interval)).collect();
        at.sort();
        at.dedup();
        assert_eq!(at.len(), 8, "{at:?}");
        assert!(at.iter().all(|d| *d < interval / 10));
    }

    #[test]
    fn a_capture_thread_that_panics_is_marked_ended_with_the_reason() {
        let done = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let ending = Ending {
            done: done.clone(),
            error: error.clone(),
        };
        let died = std::thread::spawn(move || {
            let _ending = ending;
            panic!("a capture that dies");
        })
        .join();
        assert!(died.is_err());
        assert!(done.load(Ordering::Acquire), "a dead capture looks alive");
        assert_eq!(
            error.lock().unwrap().as_deref(),
            Some("the capture thread panicked")
        );
    }

    #[test]
    fn a_capture_thread_that_returns_is_marked_ended_without_inventing_a_reason() {
        let done = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None::<String>));
        drop(Ending {
            done: done.clone(),
            error: error.clone(),
        });
        assert!(done.load(Ordering::Acquire));
        assert!(error.lock().unwrap().is_none());
    }
}
