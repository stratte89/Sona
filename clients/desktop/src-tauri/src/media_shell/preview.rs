//! Getting the user's own previews to the page.
//!
//! A preview is made on the engine's encode task, the moment a frame is captured, and that
//! task's time belongs to the encoder: whatever is spent here is a frame encoded later.
//! The old previews were a whole-factor shrink to 480 wide, which costs nothing worth
//! counting. A preview sized for a tile that can be 1280 across has to be scaled with a
//! filter, and that costs milliseconds (2.8 ms for 1920×1080 to 1280×720, measured on a
//! Ryzen 5 3600 — a laptop or a phone takes longer). So the encode task hands a copy of
//! the frame to one thread that exists to do the scaling and the send, and goes back to
//! encoding: the copy is a memcpy, a fraction of a millisecond.

use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::OnceLock;

use client_core::media::video;

use super::pixels::scale_i420;
use super::{frames, ui_frame, UiChannel};

/// One preview to scale and send.
struct Job {
    ui: UiChannel,
    track: u8,
    frame: video::Frame,
    width: usize,
}

/// The preview thread's queue: one place for each of the two previews. A preview that
/// finds it full is skipped — the next comes a tenth of a second later, and a queue of
/// them would only show the user an older picture of themselves.
const QUEUE: usize = 2;

/// The thread, started the first time a large preview is asked for. `None` if it could
/// not be started; previews then go at the old size from the encode task, as they did.
fn worker() -> Option<&'static SyncSender<Job>> {
    static WORKER: OnceLock<Option<SyncSender<Job>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (tx, rx) = sync_channel::<Job>(QUEUE);
            std::thread::Builder::new()
                .name("sona-preview".into())
                .spawn(move || {
                    for job in rx {
                        let frame = scale_i420(job.frame, job.width);
                        deliver(&job.ui, job.track, &frame);
                    }
                })
                .map_err(|e| crate::diag!("[media] preview thread did not start: {e}"))
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

/// Scale a copy of `f` to `width` and send it, off this thread. `false`: there is no
/// preview thread, and the caller should do what it did before there was one.
pub(super) fn scale(ui: &UiChannel, track: u8, f: &video::Frame, width: usize) -> bool {
    let Some(tx) = worker() else {
        return false;
    };
    let job = Job {
        ui: ui.clone(),
        track,
        frame: f.clone(),
        width,
    };
    match tx.try_send(job) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            frames::preview_release(track); // skipped: the slot it reserved is free again
            true
        }
        // The thread is gone (it can only have panicked): the old way, rather than no
        // preview for the rest of the process.
        Err(TrySendError::Disconnected(_)) => false,
    }
}

/// Send a finished preview, or give its slot back if no page is listening.
pub(super) fn deliver(ui: &UiChannel, track: u8, frame: &video::Frame) {
    if let Ok(ch) = ui.lock() {
        if let Some(ch) = ch.as_ref() {
            let _ = ch.send(tauri::ipc::InvokeResponseBody::Raw(ui_frame(
                track,
                Some(frame),
            )));
            return;
        }
    }
    frames::preview_release(track);
}
