use super::*;
use std::time::{Duration, Instant};

#[tokio::test]
async fn runs_the_work_elsewhere_and_hands_back_its_result() {
    let codec = Offload::spawn("test-codec");
    let here = std::thread::current().id();
    let (there, sum) = codec
        .run(|| (std::thread::current().id(), (1..=10).sum::<u32>()))
        .await;
    assert_ne!(there, here);
    assert_eq!(sum, 55);
    // In order, one at a time, on the same thread.
    let again = codec.run(|| std::thread::current().id()).await;
    assert_eq!(again, there);
}

/// What it is for: a task waiting on long work holds no worker, so a timer due meanwhile
/// fires on time. Done in the task itself, the same work holds the timer back for as long
/// as it runs (the second half: what the engine did before).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timer_due_during_the_work_fires_on_time() {
    let work = Duration::from_millis(60);
    let spin = move || {
        let began = Instant::now();
        while began.elapsed() < work {
            std::hint::spin_loop();
        }
    };
    let late = |inline: bool| async move {
        let codec = Offload::spawn("test-codec");
        // Let the runtime settle into its parked state, as between two frames.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let due = tokio::time::Instant::now() + Duration::from_millis(15);
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(due).await;
            tokio::time::Instant::now().saturating_duration_since(due)
        });
        // Woken by a timer of its own, as the encode task is by its tick.
        let job = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if inline {
                spin();
            } else {
                codec.run(spin).await;
            }
        });
        let late = timer.await.unwrap();
        job.await.unwrap();
        late
    };
    let offloaded = late(false).await;
    assert!(
        offloaded < Duration::from_millis(10),
        "a timer was {offloaded:?} late while the work ran on its own thread"
    );
    // (The behaviour this replaces, for the record; not asserted, since another worker
    // can happen to be the one holding the timers.)
    let inline = late(true).await;
    eprintln!("timer late by {offloaded:?} offloaded, {inline:?} with the work in the task");
}

#[tokio::test]
async fn a_panic_in_the_work_is_the_tasks_panic() {
    let codec = Offload::spawn("test-codec");
    let task = tokio::spawn(async move {
        codec.run(|| -> u32 { panic!("codec fell over") }).await;
    });
    let err = task.await.expect_err("the task panicked");
    assert!(err.is_panic());
}

#[test]
fn works_without_a_multi_thread_runtime() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let codec = Offload::spawn("test-codec");
    assert_eq!(rt.block_on(codec.run(|| 7)), 7);
}

/// Says, when dropped, on which thread.
struct Tell(std::sync::mpsc::Sender<Option<String>>);

impl Drop for Tell {
    fn drop(&mut self) {
        let _ = self
            .0
            .send(std::thread::current().name().map(str::to_string));
    }
}

#[test]
fn an_owned_value_is_destroyed_on_its_thread_wherever_it_is_dropped() {
    let (codec, thread) = Offload::start("test-owner");
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = codec.home().own(Tell(tx));
    drop(owned); // here, on the test's thread
    let on = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("destroyed at all");
    assert_eq!(on.as_deref(), Some("test-owner"));
    // And the thread goes once nothing of it is left.
    drop(codec);
    thread.expect("a thread").join().expect("it ended");
}

/// The call hung up while a frame was being encoded: the task waiting for it is dropped
/// mid-job. The job runs to its end on what it owns, the codec it was handed back is
/// destroyed on the codec thread, and the thread ends after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_dropped_mid_job_leaves_nothing_behind() {
    let (codec, thread) = Offload::start("test-owner");
    let (tx, rx) = std::sync::mpsc::channel();
    let owned = codec.home().own(Tell(tx));
    let (began_tx, began_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let back = codec
            .run(move || {
                let _ = began_tx.send(());
                std::thread::sleep(Duration::from_millis(100));
                owned
            })
            .await;
        drop(back);
        unreachable!("aborted before the job ended");
    });
    began_rx.await.expect("the job began");
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());
    let on = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("destroyed at all");
    assert_eq!(on.as_deref(), Some("test-owner"));
    tokio::task::spawn_blocking(move || thread.expect("a thread").join().expect("it ended"))
        .await
        .unwrap();
}

/// A value that panics as it is destroyed takes neither the thread nor the next job.
#[tokio::test]
async fn a_panic_in_destroying_a_value_leaves_the_thread_working() {
    struct Bad;
    impl Drop for Bad {
        fn drop(&mut self) {
            panic!("a driver fell over in its teardown");
        }
    }
    let codec = Offload::spawn("test-codec");
    drop(codec.home().own(Bad));
    assert_eq!(codec.run(|| 3).await, 3);
}
