use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;
use crate::groupshare::api::GroupMediaSink;
use crate::media::{video, SCREEN_AUDIO_SAMPLES};

/// A sink that counts the tiles taken down.
#[derive(Default)]
struct Offs(Arc<Mutex<Vec<String>>>);

impl GroupMediaSink for Offs {
    fn video(&mut self, _: &str, _: Track, _: video::Frame) {}

    fn video_off(&mut self, peer_key: &str, _: Track) {
        self.0.lock().unwrap().push(peer_key.to_string());
    }

    fn screen_audio(&mut self, _: &str, _: &[i16; SCREEN_AUDIO_SAMPLES]) {}
}

/// The session loop never waits on the sink: a decode task holds it while it scales a frame
/// for the page, and the voice tick that waited behind it was late for every member. A tile
/// that cannot come down this moment comes down at the next tick.
#[test]
fn a_tile_comes_down_without_the_session_loop_waiting_on_the_sink() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink: SharedSink = Arc::new(Mutex::new(Offs(seen.clone())));
    let mut peers = Peers::default();
    // A decode task, scaling a frame: the sink is its for a while.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let busy = {
        let sink = sink.clone();
        std::thread::spawn(move || {
            let _s = sink.lock().unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
        })
    };
    held_rx.recv().unwrap();
    let began = Instant::now();
    video_off(&sink, &mut peers, "bob");
    let took = began.elapsed();
    assert!(
        took < Duration::from_millis(50),
        "the session loop waited {took:?} on the sink"
    );
    busy.join().unwrap();
    // The next tick, the sink free: down.
    peers.deliver_offs(&sink);
    assert_eq!(*seen.lock().unwrap(), vec!["bob".to_string()]);
    // Owed once, delivered once.
    peers.deliver_offs(&sink);
    assert_eq!(seen.lock().unwrap().len(), 1);
    // The sink free: down at once.
    video_off(&sink, &mut peers, "carol");
    assert_eq!(seen.lock().unwrap().len(), 2);
}
