//! The message queue's writer: nothing told before it is committed, nothing lost or
//! reordered by moving the commit off the state lock, and a writer that dies mid-commit
//! leaves the disk as a crash would.

use super::queue::{Hook, Lost, Op, Stage};
use super::*;
use protocol_types::{IdentityHash, PayloadKind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

const KEY: [u8; 32] = [8u8; 32];

fn temp_path() -> String {
    let mut n = [0u8; 8];
    rand::rngs::OsRng.fill_bytes(&mut n);
    let hex: String = n.iter().map(|b| format!("{b:02x}")).collect();
    std::env::temp_dir()
        .join(format!("sc-queue-test-{hex}.sqlite"))
        .to_string_lossy()
        .into_owned()
}

fn remove(path: &str) {
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

fn env(to: &str, id: &str) -> Envelope {
    Envelope {
        to: IdentityHash::from_identifier(to),
        ciphertext: format!("ciphertext-of-{id}"),
        kind: PayloadKind::Message,
        msg_id: id.into(),
        expires_at: None,
        wake: Default::default(),
        raw_identifier: None,
    }
}

fn insert(to: &str, id: &str) -> Op {
    Op::Insert {
        env: env(to, id),
        expires_at: Some(u64::MAX / 4),
    }
}

fn writer(path: &str, hook: Option<Hook>) -> Db {
    let mut db = Db::open(path, &KEY).unwrap();
    db.start_queue_writer_with(hook);
    assert!(db.queue.is_some(), "the writer started");
    db
}

/// What a fresh connection (a restart) finds for `to`, in the order a reload queues it.
fn on_disk(path: &str, to: &str) -> Vec<String> {
    let to = IdentityHash::from_identifier(to);
    Db::open(path, &KEY)
        .unwrap()
        .load_messages(1)
        .unwrap()
        .into_iter()
        .filter(|e| e.to == to)
        .map(|e| e.msg_id)
        .collect()
}

fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(f)
}

/// A hook that stops the writer at `stage` of its first batch until the test lets go,
/// and says when it got there.
fn gate(stage: Stage) -> (Hook, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (reached_tx, reached) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let reached_tx = std::sync::Mutex::new(reached_tx);
    let release_rx = std::sync::Mutex::new(release_rx);
    let first = AtomicBool::new(true);
    let hook: Hook = Arc::new(move |at, _conn| {
        if at == stage && first.swap(false, Ordering::SeqCst) {
            let _ = reached_tx.lock().unwrap().send(());
            // Bounded, so a failing test ends instead of hanging on its own writer.
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        }
    });
    (hook, reached, release)
}

/// The contract a sender's `202` rests on: the handle resolves only after the commit, and
/// until then the row is nowhere a restart could find it.
#[test]
fn a_sender_is_told_only_once_the_message_is_committed() {
    let path = temp_path();
    let (hook, reached, release) = gate(Stage::BeforeCommit);
    let db = writer(&path, Some(hook));
    let committed = db.submit(vec![insert("bob", "m1")], None, true);
    reached.recv_timeout(Duration::from_secs(10)).unwrap();

    // Stopped between the write and the commit: not told, not on disk.
    let (early, committed) = block_on(async {
        let mut committed = Box::pin(committed.wait());
        let early = tokio::time::timeout(Duration::from_millis(300), &mut committed).await;
        (early.is_ok(), committed)
    });
    assert!(!early, "told before the commit");
    // A reader of the file (as a restart would be) sees no row yet. A plain read-only
    // connection: opening a `Db` writes its schema and would wait for the writer.
    let reader = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY);
    let rows: i64 = reader
        .unwrap()
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "visible before the commit");

    let second = db.submit(vec![insert("bob", "m2")], None, true);
    release.send(()).unwrap();
    block_on(async {
        committed.await.unwrap();
        second.wait().await.unwrap();
    });
    assert_eq!(on_disk(&path, "bob"), ["m1", "m2"]);
    drop(db);
    remove(&path);
}

/// A crash between the batch's writes and its commit (here: the writer dies there). Nothing
/// of the batch is on disk, and nobody was told it was; what was committed before stays.
/// After that the relay keeps going: later writes are made inline, and they are durable.
#[test]
fn a_writer_that_dies_before_its_commit_loses_only_what_nobody_was_told() {
    let path = temp_path();
    let batches = AtomicUsize::new(0);
    let hook: Hook = Arc::new(move |at, _conn| {
        // The second batch dies before its commit.
        if at == Stage::BeforeCommit && batches.fetch_add(1, Ordering::SeqCst) == 1 {
            panic!("the writer dies between its writes and its commit (a test)");
        }
    });
    let db = writer(&path, Some(hook));
    block_on(db.submit(vec![insert("bob", "m0")], None, true).wait()).unwrap();

    let lost = block_on(db.submit(vec![insert("bob", "m1")], None, true).wait());
    assert!(
        matches!(lost, Err(Lost)),
        "a sender told about a rolled-back insert"
    );
    assert_eq!(on_disk(&path, "bob"), ["m0"], "the dead batch left nothing");

    // The writer is gone: the next write is made inline, and it is durable when told.
    block_on(db.submit(vec![insert("bob", "m2")], None, true).wait()).unwrap();
    assert_eq!(on_disk(&path, "bob"), ["m0", "m2"]);
    drop(db);
    remove(&path);
}

/// A crash after the commit but before anyone was told: the message is durable, its
/// sender is not told (and sends again — an idempotent retry).
#[test]
fn a_writer_that_dies_after_its_commit_keeps_what_it_committed() {
    let path = temp_path();
    let hook: Hook = Arc::new(|at, _conn| {
        if at == Stage::AfterCommit {
            panic!("the writer dies after its commit (a test)");
        }
    });
    let db = writer(&path, Some(hook));
    let lost = block_on(db.submit(vec![insert("bob", "m1")], None, true).wait());
    assert!(matches!(lost, Err(Lost)));
    assert_eq!(on_disk(&path, "bob"), ["m1"]);
    drop(db);
    remove(&path);
}

/// The writer's connection carries `QUEUE_SYNC`: FULL by default (as every write was), and
/// NORMAL only when the operator asked — while the main connection (the KT log, the
/// directory) stays FULL either way.
#[test]
fn the_writer_commits_at_full_unless_queue_sync_says_normal() {
    for (normal, want) in [(false, 2i64), (true, 1i64)] {
        let path = temp_path();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = seen.clone();
        let hook: Hook = Arc::new(move |at, conn| {
            if at == Stage::BeforeCommit {
                let sync: i64 = conn
                    .query_row("PRAGMA synchronous", [], |r| r.get(0))
                    .unwrap();
                record.lock().unwrap().push(sync);
            }
        });
        let mut db = Db::open(&path, &KEY)
            .unwrap()
            .with_queue_sync_normal(normal);
        db.start_queue_writer_with(Some(hook));
        block_on(db.submit(vec![insert("bob", "m1")], None, true).wait()).unwrap();
        assert_eq!(*seen.lock().unwrap(), [want], "QUEUE_SYNC normal={normal}");
        let main: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap();
        assert_eq!(main, 2, "the main connection stays FULL");
        drop(db);
        remove(&path);
    }
}

/// Many threads change a model queue under one lock — as requests change the relay's queue
/// under its state lock — and submit the matching writes there, some waiting for their
/// commit outside the lock, some (acks) not. The writer must apply them in exactly that
/// order: what is on disk afterwards is the model, mailbox by mailbox, in queue order (no
/// row lost, doubled, resurrected or reordered), and the after-commit actions ran in
/// submission order (a mailbox's live frames leave in queue order).
#[test]
fn many_writers_and_acks_interleaved_leave_exactly_the_queue_in_its_order() {
    use rand::Rng;
    let path = temp_path();
    let db = Arc::new(writer(&path, None));
    let mailboxes = ["ann", "ben", "cat", "dan"];
    // (the model queue per mailbox, next submission number)
    type Model = (Vec<Vec<String>>, usize);
    let model: Arc<std::sync::Mutex<Model>> = Arc::new(std::sync::Mutex::new((
        vec![Vec::new(); mailboxes.len()],
        0,
    )));
    let ran = Arc::new(std::sync::Mutex::new(Vec::<usize>::new()));
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let (db, model, ran) = (db.clone(), model.clone(), ran.clone());
            std::thread::spawn(move || {
                let mut rng = rand::thread_rng();
                for i in 0..150 {
                    let committed = {
                        let mut guard = model.lock().unwrap();
                        let (queues, seq) = &mut *guard;
                        let m = rng.gen_range(0..mailboxes.len());
                        let ack = rng.gen_bool(0.35) && !queues[m].is_empty();
                        let (op, wait) = if ack {
                            let k = rng.gen_range(0..queues[m].len());
                            let id = queues[m].remove(k);
                            let target = IdentityHash::from_identifier(mailboxes[m]);
                            let target = target.as_str().to_owned();
                            (Op::Delete { target, msg_id: id }, false)
                        } else {
                            let id = format!("t{t}-m{i}");
                            queues[m].push(id.clone());
                            (insert(mailboxes[m], &id), true)
                        };
                        let n = *seq;
                        *seq += 1;
                        let ran = ran.clone();
                        db.submit(
                            vec![op],
                            Some(Box::new(move |_| ran.lock().unwrap().push(n))),
                            wait,
                        )
                    };
                    block_on(committed.wait()).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    // Closing the database waits for the writer to finish what it holds.
    drop(Arc::try_unwrap(db).ok().expect("the only handle"));

    let ran = ran.lock().unwrap();
    let (queues, submitted) = &*model.lock().unwrap();
    assert_eq!(
        *ran,
        (0..*submitted).collect::<Vec<_>>(),
        "after-commit order"
    );
    for (m, name) in mailboxes.iter().enumerate() {
        assert_eq!(on_disk(&path, name), queues[m], "mailbox {name}");
    }
    remove(&path);
}

/// An account deletion's sweep submitted after an insert for the same mailbox removes it,
/// even when both wait in the same batch: the order of submission is the order applied.
#[test]
fn a_mailbox_sweep_after_an_insert_leaves_nothing() {
    let path = temp_path();
    let (hook, reached, release) = gate(Stage::BeforeCommit);
    let db = writer(&path, Some(hook));
    // Hold the writer in a first batch so the next two queue up together.
    let first = db.submit(vec![insert("eve", "m0")], None, true);
    reached.recv_timeout(Duration::from_secs(10)).unwrap();
    let inserted = db.submit(vec![insert("bob", "m1")], None, true);
    let target = IdentityHash::from_identifier("bob").as_str().to_owned();
    let sweep = db.submit(vec![Op::DeleteMailbox(target)], None, true);
    release.send(()).unwrap();
    block_on(async {
        first.wait().await.unwrap();
        inserted.wait().await.unwrap();
        sweep.wait().await.unwrap();
    });
    assert!(on_disk(&path, "bob").is_empty());
    assert_eq!(on_disk(&path, "eve"), ["m0"]);
    drop(db);
    remove(&path);
}

/// The reaper sweeps attachments and sync blobs on the main connection, under the state
/// lock, once a minute — and nearly always finds nothing. A delete takes the file's write
/// lock even to change nothing, so it would wait out a queue commit in progress (a stalled
/// disk's whole fsync) with the state lock held. With nothing to sweep it must not wait.
#[test]
fn a_sweep_with_nothing_to_sweep_does_not_wait_for_a_queue_commit() {
    let path = temp_path();
    let (hook, reached, release) = gate(Stage::BeforeCommit);
    let db = writer(&path, Some(hook));
    let committed = db.submit(vec![insert("bob", "m1")], None, true);
    reached.recv_timeout(Duration::from_secs(10)).unwrap();
    // The writer holds the write lock, its commit stalled.
    let t0 = std::time::Instant::now();
    db.prune_blobs(1).unwrap();
    db.prune_sync(1).unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "an empty sweep waited {:?} for the queue's commit",
        t0.elapsed()
    );
    release.send(()).unwrap();
    block_on(committed.wait()).unwrap();
    drop(db);
    remove(&path);
}

/// A write that fails is not acknowledged. Through 0.1.71 an insert that failed (a full or
/// failing disk) was answered `202` all the same; now its sender hears it was not stored,
/// and sends again. Here the table vanishes under the writer, so the batch's transaction
/// and the write made again on its own both fail.
#[test]
fn a_failed_write_is_not_acknowledged() {
    let path = temp_path();
    let first = AtomicBool::new(true);
    let hook: Hook = Arc::new(move |at, conn| {
        if at == Stage::BeforeCommit && first.swap(false, Ordering::SeqCst) {
            conn.execute_batch("ROLLBACK; ALTER TABLE messages RENAME TO messages_gone;")
                .unwrap();
        }
    });
    let db = writer(&path, Some(hook));
    let failed = block_on(db.submit(vec![insert("bob", "m1")], None, true).wait());
    assert!(
        matches!(failed, Err(Lost)),
        "a failed insert was acknowledged"
    );
    drop(db);
    remove(&path);
}

/// A job's after-commit action hears whether the job was stored — on the writer and on the
/// inline path alike — so a message whose insert failed is handed to no socket. It used to
/// run the same whatever the commit did: the sender was told "not stored" and the
/// recipient was handed the message all the same (and again when the sender sent again).
#[test]
fn a_write_that_fails_tells_its_after_commit_action_so() {
    let heard = |db: &Db, to: &str| {
        let (tx, rx) = mpsc::channel::<bool>();
        let after: super::queue::After = Box::new(move |stored| tx.send(stored).unwrap());
        let told = block_on(db.submit(vec![insert(to, "m1")], Some(after), true).wait());
        (
            told.is_ok(),
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
        )
    };
    // On the writer: the table vanishes under its first batch, both the transaction and
    // the write made again on its own fail.
    let path = temp_path();
    let first = AtomicBool::new(true);
    let hook: Hook = Arc::new(move |at, conn| {
        if at == Stage::BeforeCommit && first.swap(false, Ordering::SeqCst) {
            conn.execute_batch("ROLLBACK; ALTER TABLE messages RENAME TO messages_gone;")
                .unwrap();
        }
    });
    let db = writer(&path, Some(hook));
    assert_eq!(
        heard(&db, "bob"),
        (false, false),
        "the writer's failed write"
    );
    drop(db);
    remove(&path);

    // Inline (no writer): the same.
    let path = temp_path();
    let db = Db::open(&path, &KEY).unwrap();
    assert_eq!(heard(&db, "bob"), (true, true), "a write that succeeds");
    db.conn
        .lock()
        .unwrap()
        .execute_batch("ALTER TABLE messages RENAME TO messages_gone;")
        .unwrap();
    assert_eq!(
        heard(&db, "carol"),
        (false, false),
        "the inline failed write"
    );
    drop(db);
    remove(&path);
}

/// Attachments ride the queue's writer but are not the queue: with `QUEUE_SYNC=normal` a
/// batch that carries one still commits at FULL (and the writer goes back to NORMAL after).
/// Their in-flight bytes are released once committed.
#[test]
fn an_attachment_commits_at_full_even_with_queue_sync_normal() {
    let path = temp_path();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    let hook: Hook = Arc::new(move |at, conn| {
        if at == Stage::BeforeCommit {
            let sync: i64 = conn
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap();
            record.lock().unwrap().push(sync);
        }
    });
    let mut db = Db::open(&path, &KEY).unwrap().with_queue_sync_normal(true);
    db.start_queue_writer_with(Some(hook));
    block_on(db.submit_blob("b1".into(), vec![1u8; 1000], None).wait()).unwrap();
    block_on(db.submit(vec![insert("bob", "m1")], None, true).wait()).unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [2, 1],
        "the blob at FULL, then the queue at NORMAL"
    );
    assert_eq!(
        db.storage_bytes().unwrap(),
        1000,
        "counted once, by the table"
    );
    drop(db);
    remove(&path);
}
