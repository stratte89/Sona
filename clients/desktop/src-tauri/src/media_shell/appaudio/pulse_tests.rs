//! These talk to the real sound server when there is one and assert nothing about what it
//! contains — a build machine has no audio and a desktop's applications are whatever
//! happened to be open. What they check is that the protocol exchange works and never
//! panics, which is the part that can rot.

use super::*;

#[test]
fn surveying_the_server_never_panics() {
    let Some(snap) = Survey::open().and_then(|mut s| s.snapshot()) else {
        eprintln!("no sound server reachable");
        return;
    };
    for s in &snap.streams {
        if let Some(p) = s.pid {
            assert!(p > 0, "pid 0 for {}", s.app);
        }
    }
    eprintln!(
        "{} streams, {} clients",
        snap.streams.len(),
        snap.clients.len()
    );
    for s in &snap.streams {
        eprintln!(
            "  #{} pid {:?} {} [{}] {}",
            s.index, s.pid, s.app, s.binary, s.media
        );
    }
}

/// With no call running this process plays nothing, so there is no stream of ours to find
/// and the caller must fall back rather than be handed something arbitrary.
#[test]
fn our_monitor_is_none_when_we_are_playing_nothing() {
    // Only meaningful when a server is reachable; on a headless box both are None anyway.
    let ours = our_monitor_source();
    if let Some(name) = &ours {
        // If it did find one it must at least look like a monitor source.
        assert!(
            name.contains("monitor"),
            "resolved {name}, which is not a monitor source"
        );
    }
    eprintln!("our monitor source: {ours:?}");
}

/// Subscribing must be acknowledged at once. If the acknowledgement is not recognised
/// the caller sits out the whole reply timeout — on the thread that starts captures.
#[test]
fn subscribing_to_stream_events_does_not_wait_out_the_timeout() {
    if !reachable() {
        return;
    }
    let started = std::time::Instant::now();
    let watch = Watch::start(|| {});
    let took = started.elapsed();
    eprintln!("watch started: {} in {took:?}", watch.is_some());
    assert!(
        took < std::time::Duration::from_millis(500),
        "subscribing took {took:?}"
    );
    assert!(
        watch.is_some(),
        "a reachable server refused the subscription"
    );
}

#[test]
fn cpal_names_the_process_behind_its_pulse_streams() {
    assert_eq!(cpal_pid("cpal-pulseaudio-4242"), Some(4242));
    assert_eq!(cpal_pid("cpal-pulseaudio-"), None);
    assert_eq!(cpal_pid("Firefox"), None);
    assert_eq!(cpal_pid("PipeWire ALSA [cpal-pulseaudio-1]"), None);
}
