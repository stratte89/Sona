//! The Android audio thread: both directions through the Kotlin `MediaBridge`.

use super::*;

/// Serial number of the newest Android voice-audio session. Consecutive sessions
/// overlap: a reconnect (or an instant re-dial) starts the new session's thread while
/// the old one is still winding down, and the old thread's bridge `stop` calls would
/// otherwise land AFTER the new thread's `start` calls — tearing down the freshly
/// started mic/AudioTrack and leaving the whole call one-way silent. Each thread takes
/// a ticket on start and only issues the stop calls if it is still the newest.
static VOICE_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Android: both directions live in the Kotlin bridge (see the module docs — cpal's
/// AAudio streams are wrong for telephony in both directions). This thread pumps the
/// echo-cancelled voice mic into the engine and the engine's playout (voice + peer
/// screen audio, mixed) into the VOICE_COMMUNICATION AudioTrack. 5 ms poll on a 20 ms
/// frame cadence keeps added latency negligible.
pub(super) fn audio_thread(
    cap: Arc<FrameRing<[i16; SAMPLES_PER_FRAME]>>,
    play: Arc<FrameRing<[i16; SAMPLES_PER_FRAME]>>,
    aux: Arc<FrameRing<[i16; SCREEN_AUDIO_SAMPLES]>>,
    starving: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) {
    let session = VOICE_SESSION.fetch_add(1, Ordering::SeqCst) + 1;
    let mut last_health = std::time::Instant::now();
    // Mirrored before the baseline, not just before each report: a baseline taken from
    // the previous call's last mirror is a baseline from the wrong call.
    probe::mirror_engine();
    let mut health_base = probe::snapshot();
    // Has a single decoded frame ever arrived this session? Until it has, the peer simply
    // is not in the room yet and silence from them is not a fault.
    let mut heard_peer = false;
    crate::android_media::set_voice_capture(true);
    crate::android_media::set_voice_playout(true);
    // The bridge's start calls are best-effort "ensure alive" (the watchdog below
    // re-kicks them); there is no build step that can fail the call outright.
    let _ = ready.send(Ok(()));
    let mut frame = [0i16; SAMPLES_PER_FRAME];
    let mut mixed = [0i16; SAMPLES_PER_FRAME];
    // The cushion in front of the AudioTrack. Nothing else provides one: the Kotlin
    // thread's `write` is blocking, so once the track holds a cushion it paces itself at
    // exactly 20 ms a frame and keeps it — but if it is fed one frame at a time as they
    // arrive off the network it never builds one at all, and sits a hair above empty
    // where every jitter event is a hardware underrun. Handing over the whole cushion at
    // once is what puts 60 ms into the track for it to ride out.
    let mut mix = Mixdown::new();
    // Device time for the shared-audio buffer, and the pacing of frames that carry
    // shared audio only (see the loop below).
    let mut last_pass = std::time::Instant::now();
    let mut credit_ms: i64 = 0;
    // Watchdog: a healthy mic delivers a frame every 20 ms regardless of mute (mute is
    // engine-side). Going quiet means the record died (route change, HAL restart) or
    // never started (permission granted mid-prompt) — re-kick the bridge, whose
    // start calls are "ensure alive": no-ops on a healthy pipeline, rebuilds otherwise.
    let mut last_frame = std::time::Instant::now();
    let mut last_kick = std::time::Instant::now();
    while !stop.load(Ordering::Relaxed) {
        while crate::android_media::read_voice_frame(&mut frame) {
            last_frame = std::time::Instant::now();
            cap.push(frame);
        }
        if last_frame.elapsed().as_secs() >= 2 && last_kick.elapsed().as_secs() >= 2 {
            last_kick = std::time::Instant::now();
            crate::android_media::set_voice_capture(true);
            crate::android_media::set_voice_playout(true);
        }
        // The track reported running dry: whatever cushion it had is gone, so build a
        // new one (deeper) instead of resuming a frame at a time into an empty track.
        if crate::android_media::take_playout_underrun() {
            probe::PLAYOUT_UNDERRUN.bump();
            mix.jit.underran();
        }
        let elapsed_ms = last_pass.elapsed().as_millis() as u64;
        last_pass += std::time::Duration::from_millis(elapsed_ms);
        // A backlog of voice that arrived in one clump after a stall is delay, not
        // audio — the same trim the desktop mixer does, for the same reason — and the
        // shared-audio buffer is told how much device time has gone by. Everything is
        // 48 kHz here; no resampling.
        mix.begin(
            &play,
            &aux,
            elapsed_ms * (SAMPLE_RATE as u64 / 1000),
            0,
            &starving,
        );
        // One 20 ms step per frame handed to the track: voice and/or peer screen audio,
        // summed exactly like the desktop playout callback (stereo aux downmixed — the
        // voice path is mono end-to-end).
        //
        // Voice sets the pace: every voice frame queued is handed over at once, as it
        // always was, which is what puts a cushion into the track. Shared audio has a
        // buffer of its own to keep, so it must *not* be drained the same way — it is
        // stepped once per frame handed over, and when there is no voice to carry it,
        // once per 20 ms of real time. That is the same rate either way; the credit
        // below is what stops a pass from emptying the shared-audio buffer into the
        // track, where its depth would become latency on the voice.
        credit_ms = (credit_ms + elapsed_ms as i64).min(40);
        loop {
            let voice_due = mix.voice_armed() && play.len() > 0;
            if !voice_due && credit_ms < 20 {
                break; // caught up — the track plays out the cushion it is holding
            }
            let Some(step) = mix.step(&play, &aux, &starving, false) else {
                break;
            };
            credit_ms = (credit_ms - 20).max(-200);
            let (voice, aux_frame) = (step.voice, step.aux);
            // The listener's level for the shared audio, on that contribution only.
            let share = client_core::call::gain_factor(share_audio_gain());
            for (i, out) in mixed.iter_mut().enumerate() {
                let v = voice.map_or(0.0, |f| f[i] as f32);
                let a = aux_frame.map_or(0.0, |f| (f[2 * i] as f32 + f[2 * i + 1] as f32) / 2.0);
                *out = (v + a * share).clamp(-32768.0, 32767.0) as i16;
            }
            crate::android_media::push_playout_frame(&mixed);
        }
        if last_health.elapsed() >= std::time::Duration::from_secs(5) {
            last_health = std::time::Instant::now();
            // Same report as the desktop path, and the same counters: the Kotlin bridge
            // pushes into these very rings, so a dead microphone or a silent playout is
            // visible here too. Quiet while both directions are moving.
            if let Some(line) = probe::voice_health_since(&health_base, &mut heard_peer) {
                crate::diag!("[call] {line}");
            }
            // The full picture, printed whether or not anything looks wrong. The two
            // reports above can *both* stay silent through a call that is chopping
            // steadily — one only speaks when a direction is dead, the other only names
            // what was lost — which is exactly what happened on 2026-08-02 and cost a
            // round of testing.
            probe::mirror_engine();
            crate::diag!("[call] {}", probe::voice_report_since(&health_base));
            if let Some(line) = probe::share_report_since(&health_base) {
                crate::diag!("[call] {line}");
            }
            // The transport's own account, when it keeps one. On QUIC this is what
            // separates "the wire dropped our audio" from "the transport never sent it" —
            // a datagram send that returned Ok has been queued, not transmitted.
            if let Some(line) = client_core::call::take_transport_stats() {
                crate::diag!("[call] {line}");
            }
            // And what our own video is doing on the way out — the rung the link was
            // judged to carry, whether anything is queued, how many frames were held
            // back. A share that "lags" is this machine's uplink, the far machine, or
            // the display path, and this is the line that says which.
            for line in client_core::media::take_video_stats() {
                crate::diag!("[call] {line}");
            }
            health_base = probe::snapshot();
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // What the call's end itself said (how its media legs closed), not left for the next.
    for line in client_core::media::take_video_stats() {
        crate::diag!("[call] {line}");
    }
    // A newer session is already running its own mic/playout — leaving them alive is
    // the point (see VOICE_SESSION); stopping here would kill the successor's audio.
    if VOICE_SESSION.load(Ordering::SeqCst) == session {
        crate::android_media::set_voice_playout(false);
        crate::android_media::set_voice_capture(false);
    }
}
