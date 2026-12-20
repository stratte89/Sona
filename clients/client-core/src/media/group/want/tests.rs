use super::*;

fn ms(t0: Instant, ms: u64) -> Instant {
    t0 + Duration::from_millis(ms)
}

/// Drive a [`Focus`] every 10 ms through `page(ms)` until `until`; the `want`s it sent.
fn drive(
    f: &mut Focus,
    t0: Instant,
    from: u64,
    until: u64,
    page: impl Fn(u64) -> Layer,
) -> Vec<(u64, Layer)> {
    let mut sent = Vec::new();
    let mut at = from;
    while at < until {
        if let Some(layer) = f.poll(page(at), ms(t0, at)) {
            sent.push((at, layer));
        }
        at += 10;
    }
    sent
}

#[test]
fn the_full_stream_is_asked_for_half_a_second_into_the_stage() {
    let t0 = Instant::now();
    let mut f = Focus::new();
    let sent = drive(&mut f, t0, 0, 3_000, |_| Layer::Full);
    // The thumbnail at once (it shows while the full stream comes), the full stream at 0.5 s.
    assert_eq!(sent, vec![(0, Layer::Thumb), (500, Layer::Full)]);
    assert_eq!(f.asked(), Some(Layer::Full));
}

#[test]
fn a_share_off_the_stage_is_let_go_twenty_seconds_later() {
    let t0 = Instant::now();
    let mut f = Focus::new();
    drive(&mut f, t0, 0, 1_000, |_| Layer::Full);
    let sent = drive(&mut f, t0, 1_000, 30_000, |_| Layer::Thumb);
    assert_eq!(sent, vec![(21_000, Layer::Thumb)]);
    // Back on stage within the twenty seconds: nothing was ever let go, nothing is said.
    let mut g = Focus::new();
    drive(&mut g, t0, 0, 1_000, |_| Layer::Full);
    let sent = drive(&mut g, t0, 1_000, 60_000, |at| {
        if at < 19_000 {
            Layer::Thumb
        } else {
            Layer::Full
        }
    });
    assert!(sent.is_empty(), "{sent:?}");
}

#[test]
fn not_shown_at_all_pauses_the_thumbnail_and_lets_the_full_stream_go_as_late() {
    let t0 = Instant::now();
    let mut f = Focus::new();
    let sent = drive(&mut f, t0, 0, 2_000, |at| {
        if at < 1_000 {
            Layer::Thumb
        } else {
            Layer::None
        }
    });
    assert_eq!(sent, vec![(0, Layer::Thumb), (1_000, Layer::None)]);
    // And back: a thumbnail again at once, the full stream half a second on stage.
    let sent = drive(&mut f, t0, 2_000, 4_000, |_| Layer::Full);
    assert_eq!(sent, vec![(2_000, Layer::Thumb), (2_500, Layer::Full)]);
    let sent = drive(&mut f, t0, 4_000, 30_000, |_| Layer::None);
    assert_eq!(sent, vec![(24_000, Layer::None)]);
}

/// However the page flips, the relay sees no more than the promised rate: a `want` at most
/// every [`WANT_EVERY`], the full stream asked for at most once per stay on stage of half
/// a second, and let go only twenty seconds after a stay ended.
#[test]
fn rapid_stage_flipping_never_exceeds_the_promised_rate() {
    let t0 = Instant::now();
    let mut rng = 0x2545_f491u32;
    let mut rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng
    };
    for period in [10u64, 50, 120, 300, 490, 510, 900, 5_000] {
        let mut f = Focus::new();
        // Flip on a jittered period, among all three.
        let mut flips = Vec::new();
        let mut at = 0;
        while at < 300_000 {
            flips.push((
                at,
                [Layer::Full, Layer::Thumb, Layer::None][rand() as usize % 3],
            ));
            at += period / 2 + rand() as u64 % period.max(1);
        }
        let page = |ms: u64| {
            flips
                .iter()
                .rev()
                .find(|(at, _)| *at <= ms)
                .map_or(Layer::Full, |(_, l)| *l)
        };
        let sent = drive(&mut f, t0, 0, 300_000, page);
        for pair in sent.windows(2) {
            assert!(
                pair[1].0 - pair[0].0 >= WANT_EVERY.as_millis() as u64,
                "period {period}: {pair:?}"
            );
        }
        let fulls: Vec<u64> = sent
            .iter()
            .filter(|(_, l)| *l == Layer::Full)
            .map(|(at, _)| *at)
            .collect();
        let stage = STAGE_AFTER.as_millis() as u64;
        for full in &fulls {
            // Asked for only after half a second on stage without a break — decided
            // then, and sent then or once the spacing allows.
            let decided = (full.saturating_sub(WANT_EVERY.as_millis() as u64)..=*full)
                .step_by(10)
                .any(|end| {
                    end >= stage
                        && (end - stage..=end)
                            .step_by(10)
                            .all(|ms| page(ms) == Layer::Full)
                });
            assert!(decided, "period {period}: full asked at {full} ms");
        }
        // Let go only after twenty seconds off stage: the first `want` after a full one.
        let mut full = false;
        for (at, layer) in &sent {
            if *layer == Layer::Full {
                full = true;
                continue;
            }
            if std::mem::take(&mut full) {
                let off = (at - RELEASE_AFTER.as_millis() as u64..*at)
                    .step_by(10)
                    .all(|ms| page(ms) != Layer::Full);
                assert!(off, "period {period}: let go at {at} ms");
            }
        }
        // Flipping every few milliseconds never stays on stage long enough.
        if period <= 10 {
            assert!(fulls.is_empty(), "period {period}: {fulls:?}");
        }
    }
}

#[test]
fn a_new_leg_hears_what_is_asked_at_once() {
    let t0 = Instant::now();
    let mut f = Focus::new();
    drive(&mut f, t0, 0, 1_000, |_| Layer::Full);
    assert!(drive(&mut f, t0, 1_000, 5_000, |_| Layer::Full).is_empty());
    f.restarted();
    let sent = drive(&mut f, t0, 5_000, 8_000, |_| Layer::Full);
    assert_eq!(sent, vec![(5_000, Layer::Full)], "no half second again");
    // Also while a change waits out the spacing.
    let mut g = Focus::new();
    drive(&mut g, t0, 0, 10, |_| Layer::Thumb);
    g.restarted();
    assert_eq!(g.poll(Layer::None, ms(t0, 20)), Some(Layer::None));
}

#[test]
fn a_stale_want_after_a_newer_one_is_ignored() {
    let mut asked = Asked::new();
    assert_eq!(asked.layer(), Layer::Thumb, "said nothing: the thumbnail");
    assert!(asked.apply(4, Layer::Full));
    assert_eq!(asked.layer(), Layer::Full);
    // Sent before it, arriving after it: history.
    assert!(!asked.apply(3, Layer::None));
    assert!(!asked.apply(4, Layer::None), "the same cell twice");
    assert_eq!(asked.layer(), Layer::Full);
    assert!(asked.apply(9, Layer::Thumb));
    assert_eq!(asked.layer(), Layer::Thumb);
    // A new leg numbers from the start again; what was asked stands until it is said.
    asked.restarted();
    assert_eq!(asked.layer(), Layer::Thumb);
    assert!(asked.apply(0, Layer::Full));
    assert_eq!(asked.layer(), Layer::Full);
}

#[test]
fn serving_is_said_on_change_and_on_every_new_leg_and_heard_in_order() {
    let mut served = Served::default();
    assert_eq!(
        served.update(Layer::Thumb, false),
        Some((Layer::Thumb, false))
    );
    assert_eq!(served.update(Layer::Thumb, false), None);
    assert_eq!(
        served.update(Layer::Thumb, true),
        Some((Layer::Thumb, true))
    );
    served.restarted();
    assert_eq!(
        served.update(Layer::Thumb, true),
        Some((Layer::Thumb, true))
    );

    let mut told = Told::default();
    assert_eq!(
        told.apply(1, Layer::Thumb, false),
        Some((Layer::Thumb, false))
    );
    assert_eq!(
        told.apply(3, Layer::Full, false),
        Some((Layer::Full, false))
    );
    assert_eq!(told.apply(2, Layer::Thumb, true), None, "history");
    assert_eq!(told.apply(4, Layer::Full, false), None, "no change");
    assert_eq!(told.now(), Some((Layer::Full, false)));
    told.restarted();
    assert_eq!(
        told.apply(0, Layer::Thumb, true),
        Some((Layer::Thumb, true))
    );
}
