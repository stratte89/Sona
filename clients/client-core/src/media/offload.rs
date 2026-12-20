//! Codec work on a thread of its own, so the engine's runtime keeps time.
//!
//! An encode, an encoder being opened, a decode, a decoded frame handed to the shell to
//! scale and show: each holds the thread it runs on for milliseconds — a software encode
//! of a moving 1280×720 screen 15 of them, a 1920×1080 one nearly twice that — up to thirty
//! times a second. Done straight in a task's poll, that is a tokio worker held for as
//! long, and two things then wait with it although the runtime's other workers are idle:
//!
//! * **Every timer and every socket of the runtime.** Tokio services both only from a
//!   worker that parks with nothing to do. A worker woken from that park to run one task
//!   wakes no other to take the park over, so while that one task's poll runs, nothing
//!   fires the timers due meanwhile — the voice tick's among them — and nothing reads
//!   the sockets.
//! * **A task woken from inside that poll.** It goes to the waking worker's own next-task
//!   slot, which no other worker may steal from, and runs when the poll ends. The decode
//!   task acknowledges each whole frame before decoding it (the sender times frames by
//!   that), which wakes the session task, which carries the voice tick, into exactly that
//!   slot.
//!
//! Measured through the share harness (`tests/share_uplink`, each end on four workers as
//! the app's engine is): with a 1280×720 share encoding in software at thirty frames a
//! second the tick ran more than 5 ms late on 19–23 % of ticks, and a bare 20 ms timer on
//! the same runtime on 24–25 % — while one on a plain thread beside it was never more than
//! 2 ms late. On the end only decoding, 3–6 %, every one of them inside a decode. An NVENC
//! encoder reopening for a new rate held the runtime 258 ms.
//!
//! So that work runs here instead, on a thread that belongs to the task that owns the
//! codec, and the task awaits it. The task is exactly as sequential as it was — one job
//! at a time, the next frame not looked at until this one is done, so nothing queues
//! here and the uplink controller is asked about the same frames at the same looks — but
//! the worker is free while the job runs: it goes back to the runtime, parks, and keeps
//! the timers and the sockets.
//!
//! (`tokio::task::block_in_place` frees the worker too, and was tried: see
//! `internal/NOTES.md`, "the voice tick, punctual". It hands the worker's whole queue to
//! another thread at every call, panics on a current-thread runtime, and leaves the task
//! running on a thread outside the runtime's count afterwards.)

use std::sync::mpsc;

type Job = Box<dyn FnOnce() + Send>;

/// One task's codec thread. Jobs run in the order given, one at a time. The thread ends
/// once this and every [`Owned`] value of its have been dropped, after the job in hand
/// and every value handed back to it to destroy.
pub(crate) struct Offload {
    jobs: Option<mpsc::Sender<Job>>,
}

impl Offload {
    /// A thread named `name`. Should the system refuse a thread, the work is done where
    /// it is asked for, as it always was.
    pub(crate) fn spawn(name: &str) -> Offload {
        Offload::start(name).0
    }

    fn start(name: &str) -> (Offload, Option<std::thread::JoinHandle<()>>) {
        let (tx, rx) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    // A job's own panic is the task's (see `run`); one in destroying an
                    // [`Owned`] value must not take the thread, and every job after it,
                    // with it.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .ok();
        let jobs = spawned.is_some().then_some(tx);
        (Offload { jobs }, spawned)
    }

    /// What a job hands a value to, to have it destroyed on this thread (see [`Owned`]).
    pub(crate) fn home(&self) -> Home {
        Home(self.jobs.clone())
    }

    /// Run `work` on this thread and wait for it without holding a worker.
    ///
    /// A panic in `work` is resumed here, in the task that asked for it: as if the work
    /// had been done in the task itself, which is how it was.
    ///
    /// The task may be dropped while it waits — the call hung up mid-encode. The work
    /// owns everything it touches (it is `'static`), so it runs to its end regardless,
    /// and what it would have handed back is dropped on this thread.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let Some(jobs) = self.jobs.as_ref() else {
            return work();
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let job: Job = Box::new(move || {
            let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)));
        });
        if let Err(mpsc::SendError(job)) = jobs.send(job) {
            // The thread is gone (it cannot be while this exists, but a job is never
            // lost for it): do it here, and its result is waiting below.
            job();
        }
        match rx.await {
            Ok(Ok(out)) => out,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            // The job was dropped unrun, which only a thread that has gone can do.
            Err(_) => panic!("codec thread ended with a job in hand"),
        }
    }
}

/// Where an [`Owned`] value goes to be destroyed: its [`Offload`] thread.
#[derive(Clone)]
pub(crate) struct Home(Option<mpsc::Sender<Job>>);

impl Home {
    /// `value`, to be destroyed on this thread wherever it is dropped.
    pub(crate) fn own<T: Send + 'static>(&self, value: T) -> Owned<T> {
        Owned {
            value: Some(value),
            home: self.0.clone(),
        }
    }
}

/// An encoder or decoder, destroyed on the thread that opened and drove it.
///
/// Opening and driving one happen on its codec thread; destroying one has to as well.
/// NVENC's teardown (an end-of-stream picture, the session, and with the last session
/// the CUDA context) and a Media Foundation transform's release are milliseconds or more
/// of the thread's time — the stall [`Offload`] exists to keep off the runtime's workers —
/// and a Media Foundation transform is COM, released through `Release` on whatever
/// thread drops it: the codec thread entered COM at the encoder's first call (the backend
/// does so at every entry point), a runtime worker no longer does. So however one is
/// dropped — a share switched off, a wedged encoder written off, a size given up, the
/// task aborted when the call ends — it is handed back to its thread and dropped there,
/// after the job in hand. (With no codec thread, it is dropped where it is.)
pub(crate) struct Owned<T: Send + 'static> {
    value: Option<T>,
    home: Option<mpsc::Sender<Job>>,
}

impl<T: Send + 'static> std::ops::Deref for Owned<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value
            .as_ref()
            .expect("an owned codec is there until it is dropped")
    }
}

impl<T: Send + 'static> std::ops::DerefMut for Owned<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value
            .as_mut()
            .expect("an owned codec is there until it is dropped")
    }
}

impl<T: Send + 'static> Drop for Owned<T> {
    fn drop(&mut self) {
        let (Some(value), Some(home)) = (self.value.take(), self.home.take()) else {
            return;
        };
        // (On the codec thread itself — a result nobody was waiting for any more — this
        // queues it behind the job in hand, which is the same thread.)
        if let Err(mpsc::SendError(job)) = home.send(Box::new(move || drop(value))) {
            job(); // the thread is gone: here, then
        }
    }
}

#[cfg(test)]
mod tests;
