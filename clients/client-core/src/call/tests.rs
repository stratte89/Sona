use super::*;

#[test]
fn ticket_shape() {
    let t = CallTicket::mint();
    assert_eq!(t.call_id.len(), 32);
    assert!(t.call_id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(STANDARD_NO_PAD.decode(&t.key_b64).unwrap().len(), 32);
    assert!(CallTicket::valid(&t.call_id, &t.key_b64));
    assert!(!CallTicket::valid("../not-a-room", &t.key_b64));
    assert!(!CallTicket::valid(&t.call_id, "not-a-key"));
    assert_ne!(CallTicket::mint().call_id, t.call_id);
}

/// Volume is a percentage, and the two ends of the range have to be exact: unity
/// must not touch a sample (it is the common path), and zero must be silence rather
/// than "very quiet".
#[test]
fn gain_is_exact_at_unity_and_zero_and_saturates_between() {
    let orig = [1000i16, -1000, 32_767, -32_768, 0, 7];
    let mut f = [0i16; SAMPLES_PER_FRAME];
    f[..orig.len()].copy_from_slice(&orig);

    let mut unity = f;
    apply_gain(&mut unity, GAIN_UNITY);
    assert_eq!(unity, f, "unity gain must be bit-for-bit untouched");

    let mut silent = f;
    apply_gain(&mut silent, 0);
    assert!(silent.iter().all(|&s| s == 0));

    // Half the slider is a quarter of the amplitude — the curve, not a typo.
    let mut half = f;
    apply_gain(&mut half, 50);
    assert_eq!(&half[..orig.len()], &[250, -250, 8191, -8192, 0, 1]);

    // Boosting a full-scale sample must hit the rail, not wrap round to the other
    // one — a wrap is a click on every peak, which is far worse than clipping.
    let mut loud = f;
    apply_gain(&mut loud, GAIN_MAX);
    assert_eq!(
        &loud[..orig.len()],
        &[4000, -4000, i16::MAX, i16::MIN, 0, 28]
    );

    // The curve itself, at the points a person actually reads off the slider.
    assert_eq!(
        gain_factor(GAIN_UNITY),
        1.0,
        "100 % must be exactly unchanged"
    );
    assert_eq!(gain_factor(0), 0.0);
    assert_eq!(gain_factor(50), 0.25);
    assert_eq!(gain_factor(GAIN_MAX), 4.0);

    // Past the top of the slider the gain is held, not extrapolated.
    let mut absurd = f;
    apply_gain(&mut absurd, 10_000);
    let mut capped = f;
    apply_gain(&mut capped, GAIN_MAX);
    assert_eq!(absurd, capped);
}

#[test]
fn frames_round_trip_constant_size_and_reject_replay_and_forgery() {
    let t = CallTicket::mint();
    let mut caller = CallKeys::derive(&t.key_b64, true).unwrap();
    let mut callee = CallKeys::derive(&t.key_b64, false).unwrap();

    // Different payload sizes → identical wire size (padding hides content length).
    let w1 = caller.seal_frame(&[7u8; 60]).unwrap();
    let w2 = caller.seal_frame(&[7u8; 3]).unwrap();
    assert_eq!(w1.len(), WIRE_FRAME);
    assert_eq!(w2.len(), WIRE_FRAME);

    assert_eq!(callee.open_frame(&w1).unwrap(), vec![7u8; 60]);
    assert_eq!(callee.open_frame(&w2).unwrap(), vec![7u8; 3]);

    // Replay is rejected.
    assert!(callee.open_frame(&w2).is_err());

    // Tampering is rejected.
    let mut bad = caller.seal_frame(&[1u8; 10]).unwrap();
    let last = bad.len() - 1;
    bad[last] ^= 0xff;
    assert!(callee.open_frame(&bad).is_err());

    // Directions are keyed apart: a caller frame does not open with caller keys.
    let w3 = caller.seal_frame(&[2u8; 10]).unwrap();
    let mut caller2 = CallKeys::derive(&t.key_b64, true).unwrap();
    assert!(caller2.open_frame(&w3).is_err());

    // A different call's keys open nothing.
    let other = CallTicket::mint();
    let mut wrong = CallKeys::derive(&other.key_b64, false).unwrap();
    let w4 = caller.seal_frame(&[3u8; 10]).unwrap();
    assert!(wrong.open_frame(&w4).is_err());
}

/// Anti-replay must survive reordering, because voice rides unreliable datagrams.
///
/// The old rule was "strictly increasing", and against a datagram transport that is
/// not merely intolerant, it is *amplifying*: one frame arriving early moves the mark
/// forward and every frame still in flight behind it is then refused as a replay. A
/// reorder of depth five throws away 100 ms of speech in one stroke — the size of gap
/// that empties a jitter buffer and is heard as a chop.
#[test]
fn reordered_frames_open_and_replays_still_do_not() {
    let t = CallTicket::mint();
    let mut send = CallKeys::derive(&t.key_b64, true).unwrap();
    let mut recv = CallKeys::derive(&t.key_b64, false).unwrap();
    let wire: Vec<Vec<u8>> = (0..40u8)
        .map(|i| send.seal_frame(&[i; 60]).unwrap())
        .collect();

    // Frame 5 overtakes 1..4. All five must still be delivered, exactly once.
    assert_eq!(recv.open_frame(&wire[0]).unwrap(), vec![0u8; 60]);
    assert_eq!(recv.open_frame(&wire[5]).unwrap(), vec![5u8; 60]);
    for (i, w) in wire.iter().enumerate().take(5).skip(1) {
        assert_eq!(
            recv.open_frame(w).unwrap(),
            vec![i as u8; 60],
            "frame {i} arrived after 5 and must not be refused"
        );
    }
    // Every one of them is now spent — a second copy is a replay, in any order.
    for (i, w) in wire.iter().enumerate().take(6) {
        assert!(recv.open_frame(w).is_err(), "replay of {i} accepted");
    }

    // A jump forward still works, and still spends what it jumps to.
    assert_eq!(recv.open_frame(&wire[30]).unwrap(), vec![30u8; 60]);
    assert!(recv.open_frame(&wire[30]).is_err());
    // …and the frames it jumped over remain openable, once each.
    assert_eq!(recv.open_frame(&wire[20]).unwrap(), vec![20u8; 60]);
    assert!(recv.open_frame(&wire[20]).is_err());
}

/// The window has an edge, and the edge has to hold: a frame older than the window
/// is refused outright rather than silently re-accepted once its bit has shifted out.
#[test]
fn frames_older_than_the_window_are_refused_not_forgotten() {
    let t = CallTicket::mint();
    let mut send = CallKeys::derive(&t.key_b64, true).unwrap();
    let mut recv = CallKeys::derive(&t.key_b64, false).unwrap();
    let n = REPLAY_WINDOW as usize;
    let wire: Vec<Vec<u8>> = (0..=n + 2)
        .map(|i| send.seal_frame(&[(i % 251) as u8; 60]).unwrap())
        .collect();

    assert!(recv.open_frame(&wire[0]).is_ok());
    // Jump a whole window ahead. Frame 0 is now out of range in both directions.
    assert!(recv.open_frame(&wire[n + 1]).is_ok());
    assert!(
        recv.open_frame(&wire[0]).is_err(),
        "a frame a full window old must never open again"
    );
    // The newest edge of the window is still live.
    assert!(recv.open_frame(&wire[n]).is_ok());
    assert!(recv.open_frame(&wire[n]).is_err());

    // A very long freeze (jump far beyond the window) clears the history without
    // re-opening anything behind it.
    let far = send.seal_frame(&[9u8; 60]).unwrap();
    for _ in 0..500 {
        let _ = send.seal_frame(&[0u8; 60]).unwrap();
    }
    let further = send.seal_frame(&[8u8; 60]).unwrap();
    assert!(recv.open_frame(&far).is_ok());
    assert!(recv.open_frame(&further).is_ok());
    assert!(recv.open_frame(&far).is_err());
}

/// In-band FEC has to actually be *in* the packets, or the receive side is decoding
/// redundancy that was never encoded.
///
/// The check that matters: with one frame of a tone dropped, recovering it from the
/// next packet's FEC must produce real signal — not the silence that a decoder with
/// no redundancy to work from would hand back. This is the whole difference between a
/// call that survives an ordinary lossy uplink and one that chops on it.
#[test]
fn a_dropped_frame_is_rebuilt_from_the_next_packets_fec_copy() {
    let mut enc = codec::Encoder::voip_mono_cbr(SAMPLE_RATE, OPUS_BITRATE).unwrap();
    let mut dec = codec::Decoder::mono(SAMPLE_RATE).unwrap();
    let mut pkt = [0u8; PADDED_PLAINTEXT];
    let mut pcm = [0i16; SAMPLES_PER_FRAME];

    // Continuous speech-ish tone: LBRR only carries frames the encoder judged worth
    // protecting, so silence would prove nothing either way.
    let tone = |n: usize| -> Vec<i16> {
        (0..SAMPLES_PER_FRAME)
            .map(|i| (((n * SAMPLES_PER_FRAME + i) as f32 * 0.07).sin() * 9000.0) as i16)
            .collect()
    };
    // Warm the encoder and the decoder up on an unbroken run.
    let mut packets: Vec<Vec<u8>> = Vec::new();
    for n in 0..12 {
        let len = enc.encode(&tone(n), &mut pkt).unwrap();
        packets.push(pkt[..len].to_vec());
    }
    for p in packets.iter().take(10) {
        dec.decode(p, &mut pcm).unwrap();
    }

    // Frame 10 is lost. Rebuild it from frame 11 before decoding frame 11 itself.
    assert_eq!(
        dec.decode_fec(&packets[11], &mut pcm).unwrap(),
        SAMPLES_PER_FRAME
    );
    let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
    assert!(
        peak > 1000,
        "the recovered frame is near-silent ({peak}) — the encoder is not emitting \
         FEC, so OPUS_SET_INBAND_FEC / OPUS_SET_PACKET_LOSS_PERC are not taking"
    );
    // And the stream carries on normally from the frame that carried the copy.
    assert_eq!(
        dec.decode(&packets[11], &mut pcm).unwrap(),
        SAMPLES_PER_FRAME
    );
}

/// Which gaps are recoverable, and — just as important — which arrivals are not gaps.
#[test]
fn only_a_one_frame_hole_asks_for_recovery() {
    let mut g = FecGap::default();
    // The first frame of a call has nothing missing in front of it.
    assert!(!g.arrived(100));
    assert!(!g.arrived(101), "in order: nothing to recover");
    // One missing (102) — 103 carries its copy.
    assert!(g.arrived(103));
    // Two missing is past what LBRR carries; that is concealment's job.
    assert!(!g.arrived(106));
    assert!(!g.arrived(107));
    // A reordered frame is not a backwards jump and must not re-arm the expectation:
    // 105 turning up late leaves 108 as the next in-order frame.
    assert!(!g.arrived(105));
    assert!(!g.arrived(108), "108 is still in order after the late 105");
    assert!(g.arrived(110), "109 is the one-frame hole");
}

/// The regression guard for the choppy-call round.
///
/// `tokio::time::interval` + `MissedTickBehavior::Delay` — what every session loop
/// used — would deliver **three** frames over this test's 120 ms instead of seven:
/// the stall is subtracted from the cadence and never returned, so the loop settles
/// permanently below 50 fps, the capture ring backs up and evicts, and the peer's
/// playout starves. If this ever fails because the pacer was "simplified" back to an
/// `Interval`, read [`VoicePacer`] before changing it back.
#[tokio::test(start_paused = true)]
async fn the_send_clock_gives_back_the_time_a_stall_took() {
    let start = tokio::time::Instant::now();
    let mut pacer = VoicePacer::new();
    let mut frames = 0u32;
    pacer.tick().await;
    frames += 1;

    // 100 ms with this task off the CPU: a phone answering a call, a 1080p decode
    // overrunning, a WebSocket flush behind congestion control.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Five slots are owed, and five come back with no further waiting.
    for _ in 0..5 {
        assert!(
            !pacer.tick().await.resync,
            "100 ms is well inside the catch-up window"
        );
        frames += 1;
    }
    assert_eq!(
        tokio::time::Instant::now() - start,
        std::time::Duration::from_millis(100),
        "the backlog must cost no wall time — it is already late"
    );

    // And the next slot is on the original grid, not 100 ms to the right of it.
    pacer.tick().await;
    frames += 1;
    assert_eq!(
        tokio::time::Instant::now() - start,
        std::time::Duration::from_millis(120)
    );
    assert_eq!(frames, 7, "120 ms is seven 20 ms slots, counting t=0");
    assert_eq!(pacer.resyncs(), 0);
}

/// The other half: catching up is bounded. A device that suspends mid-call must not
/// wake owing thousands of frames and fire them onto the wire as fast as it can seal
/// them — that is a burst the relay and the peer's jitter buffer both have to eat,
/// to replay audio nobody wants any more.
#[tokio::test(start_paused = true)]
async fn a_suspend_costs_one_gap_and_not_a_flood() {
    let mut pacer = VoicePacer::new();
    pacer.tick().await;
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;

    assert!(
        pacer.tick().await.resync,
        "30 s is not a stall to be caught up on"
    );
    assert_eq!(pacer.resyncs(), 1);

    // Straight back onto cadence, with no backlog behind it.
    let resumed = tokio::time::Instant::now();
    pacer.tick().await;
    assert_eq!(
        tokio::time::Instant::now() - resumed,
        std::time::Duration::from_millis(20)
    );
}

/// Cancel safety, which is not a nicety here: the tick shares a `select!` with the
/// wire, and it loses that race to every frame the peer sends. If a lost race moved
/// the schedule, the cadence would collapse under exactly the traffic it exists to
/// carry.
#[tokio::test(start_paused = true)]
async fn losing_a_select_race_does_not_move_the_schedule() {
    let start = tokio::time::Instant::now();
    let mut pacer = VoicePacer::new();
    pacer.tick().await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    for _ in 0..100 {
        let _ = tx.send(());
    }
    let mut ticks = 0;
    while ticks == 0 {
        tokio::select! {
            biased;
            Some(()) = rx.recv() => {}
            _ = pacer.tick() => ticks += 1,
        }
    }
    assert_eq!(
        tokio::time::Instant::now() - start,
        std::time::Duration::from_millis(20),
        "a hundred created-and-dropped tick futures must not shift the deadline"
    );
}

#[test]
fn conceal_only_fires_on_a_real_gap_and_stops_when_the_peer_is_gone() {
    let mut c = Conceal::default();
    // Nothing has ever arrived: silence, not synthesised audio.
    assert!(!c.tick(Some(0)));

    c.on_frame();
    assert!(
        !c.tick(Some(0)),
        "the frame that arrived this tick is the frame"
    );
    // Gap, but audio is still queued toward the speaker → it was a late burst.
    assert!(!c.tick(Some(2)));
    // Shell that cannot report its queue (test doubles) never conceals.
    assert!(!c.tick(None));
    // Dry playout and nothing arriving: conceal, up to the run cap.
    for _ in 0..Conceal::MAX_RUN {
        assert!(c.tick(Some(0)));
    }
    assert!(!c.tick(Some(0)), "peer is gone, not jittering");
    // A frame re-arms the whole thing.
    c.on_frame();
    let _ = c.tick(Some(0));
    assert!(c.tick(Some(0)));
}

#[test]
fn concealed_frames_decode_and_fade() {
    let mut enc = codec::Encoder::voip_mono_cbr(SAMPLE_RATE, OPUS_BITRATE).unwrap();
    let mut dec = codec::Decoder::mono(SAMPLE_RATE).unwrap();
    let mut packet = [0u8; PADDED_PLAINTEXT];
    let mut pcm = [0i16; SAMPLES_PER_FRAME];
    // Feed a loud tone so the decoder has state to extrapolate from.
    let tone: Vec<i16> = (0..SAMPLES_PER_FRAME)
        .map(|i| ((i as f32 * 0.09).sin() * 12000.0) as i16)
        .collect();
    for _ in 0..5 {
        let n = enc.encode(&tone, &mut packet).unwrap();
        dec.decode(&packet[..n], &mut pcm).unwrap();
    }
    assert_eq!(dec.conceal(&mut pcm).unwrap(), SAMPLES_PER_FRAME);
    // A long run of concealment must not run away into noise.
    for _ in 0..Conceal::MAX_RUN {
        dec.conceal(&mut pcm).unwrap();
    }
    let peak = pcm.iter().map(|s| s.unsigned_abs()).max().unwrap();
    assert!(peak < 12000, "concealment should fade, peaked at {peak}");
}

#[test]
fn opus_cbr_stays_within_padding() {
    let mut enc = codec::Encoder::voip_mono_cbr(SAMPLE_RATE, OPUS_BITRATE).unwrap();
    let mut out = [0u8; PADDED_PLAINTEXT];
    // Loud noise and pure silence must both fit (and be near-constant size).
    let loud: Vec<i16> = (0..SAMPLES_PER_FRAME)
        .map(|i| (((i * 7919) % 65536) as i32 - 32768) as i16)
        .collect();
    let n_loud = enc.encode(&loud, &mut out).unwrap();
    let silent = [0i16; SAMPLES_PER_FRAME];
    let n_silent = enc.encode(&silent, &mut out).unwrap();
    assert!(n_loud <= PADDED_PLAINTEXT - 2, "loud frame {n_loud}B");
    assert!(n_silent <= PADDED_PLAINTEXT - 2, "silent frame {n_silent}B");
}
