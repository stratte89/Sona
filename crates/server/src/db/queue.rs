//! The message queue's writer: a queued message's commit, off the relay's global lock.
//!
//! Every request the relay serves takes one global state lock, and through 0.1.71 the
//! message queue's database writes were made under it. With SQLite's default
//! (`synchronous=FULL`) a commit waits for an fsync of the log, so on a busy or slow disk
//! one queued message held every other request — a leave, a key fetch, a socket's
//! connect — for as long as the disk took: 1.5 and 6.1 s were measured.
//!
//! Now the queue's writes go to this writer instead. The rules that keep that exactly as
//! safe as before:
//!
//! * **Submitted under the lock, in the lock's order.** A request decides what changes in
//!   the in-memory queue and submits the matching writes before it lets go of the lock
//!   ([`super::Db::submit`]); the writer applies jobs strictly in the order they were
//!   submitted. So the disk sees the same order the memory did: a mailbox's rows are
//!   inserted in queue order (a restart reloads them in that order), an ack's delete can
//!   never land before its own insert, and an account deletion's sweep can never be
//!   followed by an older insert that resurrects a row.
//! * **Nothing is acknowledged before it is durable.** A sender's `202` waits for the
//!   commit of its insert ([`Committed::wait`], outside the lock). The commit is as durable
//!   as it was: `FULL` by default, `NORMAL` with `QUEUE_SYNC=normal`, on a connection that
//!   makes queue writes only.
//! * **Nothing reaches a recipient before it is durable**, as before: live frames and a
//!   connecting socket's backlog are handed to the sockets by the writer once the commit
//!   is done ([`After`]), in submission order — which is what keeps a mailbox's frames in
//!   queue order when several commits complete at once. An insert that was not committed
//!   is handed to nobody (its [`After`] hears so), and its held copy is dropped from memory
//!   (`MessageStore::drop_lost`).
//! * **Group commit.** Jobs that arrive while a commit is in progress go into the next
//!   one: one transaction, one sync, for all of them. A crash before it commits loses the
//!   whole transaction, and none of its senders was told otherwise.
//!
//! A write that fails (a full or failing disk) is reported to its sender as not stored
//! (`503`, the sender sends again) — through 0.1.71 it was acknowledged anyway. If the
//! writer itself fails (a panic: a bug), the relay stops, as on a crash, and its restart
//! reloads the queue from disk.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use protocol_types::Envelope;
use rusqlite::{params, Connection};
use tokio::sync::oneshot;

use super::{Keys, IDX_MESSAGE_TARGET};

/// How long a write on either connection waits for the other's commit before it fails.
/// A commit on a disk that stalls was measured at 6 s; a write that gives up instead is
/// an error the callers do not retry, so this is generous.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(60);

/// Jobs folded into one transaction at most. Bounds how long one commit's callers wait
/// on the ones before them; under any real load a batch is far smaller.
const MAX_BATCH: usize = 256;

/// Payload bytes after which a batch takes no more jobs (it may end one job over). Keeps
/// a commit — and the message sends waiting on it — from carrying many large uploads.
const MAX_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// Bytes counted as in flight until dropped (see `Db::submit_blob`): released whether the
/// job that holds it ran or was dropped unrun.
pub(crate) struct InFlight(Arc<AtomicU64>, u64);

impl InFlight {
    pub(crate) fn claim(counter: &Arc<AtomicU64>, bytes: u64) -> Self {
        counter.fetch_add(bytes, Ordering::SeqCst);
        Self(counter.clone(), bytes)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::SeqCst);
    }
}

/// One write to the message queue.
pub(crate) enum Op {
    /// Queue an envelope (`INSERT OR IGNORE`: a row the relay already holds stays as it is).
    Insert {
        env: Envelope,
        expires_at: Option<u64>,
    },
    /// Drop one message from one mailbox (an ack, or an eviction).
    Delete { target: String, msg_id: String },
    /// Drop a whole mailbox (account deletion).
    DeleteMailbox(String),
    /// The reaper's sweep of expired rows.
    PruneExpired(u64),
    /// Give legacy rows with no expiry the ceiling.
    ClampNullExpiry(u64),
    /// Store an attachment blob (`INSERT OR REPLACE`, under a fresh random id). Not the
    /// message queue, but the other write every client makes often, and a large one: made
    /// here, its sync no longer holds the state lock either (`Db::submit_blob`).
    Blob {
        id: String,
        data: Vec<u8>,
        expires_at: Option<u64>,
    },
}

impl Op {
    /// A write that stores something: what a job's "stored" is about. A delete that fails
    /// (an ack's, an eviction's, a sweep's) is reported and leaves a row behind that memory
    /// no longer holds; it is not why a message just written is "not stored".
    pub(crate) fn stores(&self) -> bool {
        matches!(self, Op::Insert { .. } | Op::Blob { .. })
    }
}

/// What to do once a job's writes are done: hand frames to sockets. Told whether the job is
/// stored (every write of it that stores something is committed); a job dropped unrun is
/// told `false`. Runs exactly once. Must not take the relay's state lock (the writer never
/// does) and must not hold the `AppState`.
pub(crate) type After = Box<dyn FnOnce(bool) + Send>;

/// A point in a commit where a test can look, stall or stop the writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Every statement of the batch has run; nothing is committed yet.
    BeforeCommit,
    /// The batch is committed; no caller has been told.
    AfterCommit,
}

pub(crate) type Hook = Arc<dyn Fn(Stage, &Connection) + Send + Sync>;

pub(crate) struct Job {
    ops: Vec<Op>,
    after: Option<After>,
    done: Option<oneshot::Sender<bool>>,
}

impl Job {
    /// A job and, with `wait`, the handle that resolves when it is committed.
    pub(crate) fn new(ops: Vec<Op>, after: Option<After>, wait: bool) -> (Self, Committed) {
        let (done, rx) = if wait {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        (Self { ops, after, done }, Committed(rx))
    }

    /// Payload bytes this job writes (for the batch's byte cap).
    fn bytes(&self) -> usize {
        self.ops
            .iter()
            .map(|op| match op {
                Op::Insert { env, .. } => env.ciphertext.len(),
                Op::Blob { data, .. } => data.len(),
                _ => 0,
            })
            .sum()
    }

    /// Make the writes with `write` (`false` = that write failed, already reported), then
    /// run `after`: the inline path, under the caller's lock.
    pub(crate) fn run_inline(mut self, mut write: impl FnMut(&Op) -> bool) -> Committed {
        let mut stored = true;
        for op in &self.ops {
            stored &= write(op) || !op.stores();
        }
        if let Some(after) = self.after.take() {
            after(stored);
        }
        if stored {
            Committed::done()
        } else {
            Committed::failed()
        }
    }
}

/// A job dropped before it ran (a writer that stopped with it) is not stored: its after-
/// commit action hears so, and its caller (`done` dropped) hears "not stored".
impl Drop for Job {
    fn drop(&mut self) {
        if let Some(after) = self.after.take() {
            after(false);
        }
    }
}

/// A write of this job failed (the disk is full, or failing), or the writer stopped before
/// committing it: not stored. The request is answered with an error, so its sender sends
/// again — through 0.1.71 a failed insert was acknowledged all the same.
#[derive(Debug)]
pub(crate) struct Lost;

/// Resolves once a submitted job is committed (or at once, for a job written inline or
/// submitted without `wait`).
#[must_use = "a sender must not be answered before its message is committed"]
pub(crate) struct Committed(Option<oneshot::Receiver<bool>>);

impl Committed {
    /// Already committed (written inline, or nothing to write).
    pub(crate) fn done() -> Self {
        Self(None)
    }

    /// Already known not to be stored.
    fn failed() -> Self {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(false);
        Self(Some(rx))
    }

    /// Wait for the commit. Never call it while holding the state lock.
    pub(crate) async fn wait(self) -> Result<(), Lost> {
        let Some(rx) = self.0 else {
            return Ok(());
        };
        let t0 = Instant::now();
        let out = rx.await;
        crate::reqlog::commit_waited(t0.elapsed());
        match out {
            Ok(true) => Ok(()),
            Ok(false) | Err(_) => Err(Lost),
        }
    }
}

/// The writer's handle: the way in, and the thread to join when the database closes.
pub(crate) struct Writer {
    tx: Option<mpsc::Sender<Job>>,
    thread: Option<JoinHandle<()>>,
    /// Said once: the writer is gone and jobs are written inline.
    stopped: AtomicBool,
}

impl Writer {
    /// Open the writer's own connection to `path` and start its thread.
    pub(crate) fn start(
        path: &str,
        keys: Keys,
        queue_normal: bool,
        hook: Option<Hook>,
    ) -> rusqlite::Result<Self> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // The writer's connection makes queue writes only, so `QUEUE_SYNC` is simply its
        // setting. Unset, it stays at SQLite's default — FULL, as every write was before.
        if queue_normal {
            conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        }
        let (tx, rx) = mpsc::channel::<Job>();
        let thread = std::thread::Builder::new()
            .name("queue-writer".into())
            .spawn(move || run(conn, keys, rx, hook, queue_normal))
            .map_err(|e| {
                rusqlite::Error::InvalidParameterName(format!("queue writer thread: {e}"))
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            stopped: AtomicBool::new(false),
        })
    }

    /// Queue `job` on the writer; give it back if the writer has stopped.
    pub(crate) fn send(&self, job: Job) -> Result<(), Job> {
        let Some(tx) = &self.tx else {
            return Err(job);
        };
        tx.send(job).map_err(|mpsc::SendError(job)| {
            if !self.stopped.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[db] the message queue's writer has stopped: queued messages are \
                     written under the state lock from now on"
                );
            }
            job
        })
    }
}

impl Drop for Writer {
    /// Closing the way in lets the writer finish what it holds and end; waiting for it
    /// means a database dropped and reopened (a restart, a test) sees every write that
    /// was submitted.
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(
    conn: Connection,
    keys: Keys,
    rx: mpsc::Receiver<Job>,
    hook: Option<Hook>,
    queue_normal: bool,
) {
    while let Ok(first) = rx.recv() {
        let mut bytes = first.bytes();
        let mut batch = vec![first];
        while batch.len() < MAX_BATCH && bytes < MAX_BATCH_BYTES {
            match rx.try_recv() {
                Ok(job) => {
                    bytes += job.bytes();
                    batch.push(job);
                }
                Err(_) => break,
            }
        }
        // An attachment is not the queue: a batch carrying one commits at FULL whatever
        // `QUEUE_SYNC` says (set outside the transaction, put back after it).
        let full = queue_normal
            && batch
                .iter()
                .any(|job| job.ops.iter().any(|op| matches!(op, Op::Blob { .. })));
        if full {
            if let Err(e) = conn.execute_batch("PRAGMA synchronous=FULL;") {
                report(&e);
            }
        }
        let wrote = catch_unwind(AssertUnwindSafe(|| {
            commit(&conn, &keys, &batch, hook.as_ref())
        }));
        if full {
            if let Err(e) = conn.execute_batch("PRAGMA synchronous=NORMAL;") {
                report(&e);
            }
        }
        let Ok(stored) = wrote else {
            // The writer cannot go on (a bug). The jobs it holds and the ones queued behind
            // them carry live frames, backlogs and evictions that no later path redoes in
            // their order, and memory already holds what they were writing. The relay
            // stops, as on a crash: nothing uncommitted was acknowledged, and the restart
            // reloads memory from what the disk holds (`writer_died`).
            writer_died(rx, conn, batch);
            return;
        };
        // In submission order: a mailbox's frames reach its sockets in queue order.
        for (mut job, stored) in batch.into_iter().zip(stored) {
            if let Some(after) = job.after.take() {
                if catch_unwind(AssertUnwindSafe(|| after(stored))).is_err() {
                    eprintln!("[db] a delivery after a queue commit failed");
                }
            }
            if let Some(done) = job.done.take() {
                let _ = done.send(stored);
            }
        }
    }
}

#[cfg(not(test))]
fn writer_died(_rx: mpsc::Receiver<Job>, _conn: Connection, _batch: Vec<Job>) {
    eprintln!("[db] the message queue's writer failed: stopping the relay (a restart reloads the queue from disk)");
    std::process::abort();
}

/// Tests stand in for a crash of the writer alone, in this order: the way in closes (what
/// is submitted from now on is written inline), an uncommitted transaction is rolled back
/// with the connection, and only then do the batch's callers hear that it was not stored —
/// so none of them is told a message is held that the rollback took back.
#[cfg(test)]
fn writer_died(rx: mpsc::Receiver<Job>, conn: Connection, batch: Vec<Job>) {
    drop(rx);
    if !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    drop(conn);
    drop(batch);
}

/// One transaction for the whole batch; per job, whether all its writes are stored. If the
/// transaction fails, each write is made again on its own, as the inline path would (every
/// op is idempotent), and a job any of whose storing writes ([`Op::stores`]) still fails is
/// reported not stored.
fn commit(conn: &Connection, keys: &Keys, batch: &[Job], hook: Option<&Hook>) -> Vec<bool> {
    let ops = || batch.iter().flat_map(|job| job.ops.iter());
    if ops().next().is_none() {
        return vec![true; batch.len()];
    }
    let tx = (|| {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        for op in ops() {
            apply(conn, keys, op)?;
        }
        if let Some(hook) = hook {
            hook(Stage::BeforeCommit, conn);
        }
        conn.execute_batch("COMMIT")
    })();
    if let Err(e) = tx {
        report(&e);
        if !conn.is_autocommit() {
            if let Err(e) = conn.execute_batch("ROLLBACK") {
                report(&e);
            }
        }
        let stored = batch
            .iter()
            .map(|job| {
                job.ops
                    .iter()
                    .fold(true, |ok, op| match apply(conn, keys, op) {
                        Ok(()) => ok,
                        Err(e) => {
                            report(&e);
                            ok && !op.stores()
                        }
                    })
            })
            .collect();
        if let Some(hook) = hook {
            hook(Stage::AfterCommit, conn);
        }
        return stored;
    }
    if let Some(hook) = hook {
        hook(Stage::AfterCommit, conn);
    }
    vec![true; batch.len()]
}

/// A failed queue write, said without anything about the row.
pub(crate) fn report(e: &rusqlite::Error) {
    eprintln!("[db] a message-queue write failed: {e}");
}

pub(crate) fn apply(conn: &Connection, keys: &Keys, op: &Op) -> rusqlite::Result<()> {
    match op {
        Op::Insert { env, expires_at } => insert(conn, keys, env, *expires_at),
        Op::Delete { target, msg_id } => delete(conn, keys, target, msg_id),
        Op::DeleteMailbox(target) => delete_mailbox(conn, keys, target),
        Op::PruneExpired(now) => prune_expired(conn, *now),
        Op::ClampNullExpiry(ceiling) => clamp_null_expiry(conn, *ceiling),
        Op::Blob {
            id,
            data,
            expires_at,
        } => insert_blob(conn, id, data, *expires_at),
    }
}

pub(super) fn insert(
    conn: &Connection,
    keys: &Keys,
    env: &Envelope,
    expires_at: Option<u64>,
) -> rusqlite::Result<()> {
    let plain = serde_json::to_vec(env).expect("Envelope serializes");
    let blob = keys.encrypt(&plain);
    conn.execute(
        "INSERT OR IGNORE INTO messages (msg_key, target_idx, blob, expires_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            keys.blind_row(env.to.as_str(), &env.msg_id),
            keys.blind(IDX_MESSAGE_TARGET, env.to.as_str()),
            blob,
            expires_at.map(|e| e as i64)
        ],
    )?;
    Ok(())
}

pub(super) fn delete(
    conn: &Connection,
    keys: &Keys,
    target_hash: &str,
    msg_id: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM messages WHERE msg_key = ?1",
        params![keys.blind_row(target_hash, msg_id)],
    )?;
    Ok(())
}

pub(super) fn delete_mailbox(
    conn: &Connection,
    keys: &Keys,
    target_hash: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM messages WHERE target_idx = ?1",
        params![keys.blind(IDX_MESSAGE_TARGET, target_hash)],
    )?;
    Ok(())
}

pub(super) fn prune_expired(conn: &Connection, now: u64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM messages WHERE expires_at IS NOT NULL AND expires_at <= ?1",
        params![now as i64],
    )?;
    Ok(())
}

pub(super) fn clamp_null_expiry(conn: &Connection, ceiling: u64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE messages SET expires_at = ?1 WHERE expires_at IS NULL",
        params![ceiling as i64],
    )?;
    Ok(())
}

pub(super) fn insert_blob(
    conn: &Connection,
    id: &str,
    data: &[u8],
    expires_at: Option<u64>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO blobs (blob_id, data, expires_at) VALUES (?1, ?2, ?3)",
        params![id, data, expires_at.map(|e| e as i64)],
    )?;
    Ok(())
}
