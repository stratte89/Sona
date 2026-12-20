use super::*;

fn frame(w: usize, h: usize) -> video::Frame {
    let mut i420 = vec![0u8; w * h * 3 / 2];
    for (i, b) in i420.iter_mut().enumerate() {
        *b = (i % 251) as u8; // non-power-of-two modulus: no accidental symmetry
    }
    video::Frame {
        width: w,
        height: h,
        i420,
    }
}

#[test]
fn rotate_90_moves_top_row_to_right_column() {
    let (w, h) = (32, 16);
    let mut f = frame(w, h);
    for x in 0..w {
        f.i420[x] = 255; // paint the top Y row
    }
    let r = rotate_i420(f, 90);
    assert_eq!((r.width, r.height), (h, w));
    assert!(r.valid());
    for row in 0..r.height {
        assert_eq!(r.i420[row * r.width + (r.width - 1)], 255);
    }
}

#[test]
fn four_quarter_turns_are_identity_and_two_are_a_half_turn() {
    let same = |a: &video::Frame, b: &video::Frame| {
        a.width == b.width && a.height == b.height && a.i420 == b.i420
    };
    let f = frame(32, 16);
    let two = rotate_i420(rotate_i420(f.clone(), 90), 90);
    assert!(same(&two, &rotate_i420(f.clone(), 180)));
    let four = rotate_i420(rotate_i420(two, 90), 90);
    assert!(same(&four, &f));
    assert!(same(&rotate_i420(rotate_i420(f.clone(), 270), 90), &f));
}

#[test]
fn i420_conversion_shapes_and_decimation() {
    let (w, h) = (64usize, 48usize);
    let rgb = vec![200u8; w * h * 3];
    let f = packed_to_i420(&rgb, w, h, 3, (0, 1, 2), 1).unwrap();
    assert_eq!((f.width, f.height), (64, 48));
    assert!(f.valid());
    let f2 = packed_to_i420(&rgb, w, h, 3, (0, 1, 2), 2).unwrap();
    assert_eq!((f2.width, f2.height), (32, 24));
    // Grey input → mid chroma, bright luma.
    assert!(f.i420[0] > 150);
    let c = f.i420[w * h];
    assert!((120..=136).contains(&c));
    // Undersized buffer refused.
    assert!(packed_to_i420(&rgb[..10], w, h, 3, (0, 1, 2), 1).is_none());
}

#[test]
fn decimation_targets() {
    assert_eq!(decim_for(640, 960), 1);
    assert_eq!(decim_for(1920, 960), 2);
    assert_eq!(decim_for(3840, 1920), 2);
    assert_eq!(decim_for(1920, 1920), 1);
}

#[test]
fn shrink_preserves_shape_and_passthrough() {
    let f = video::Frame {
        width: 640,
        height: 480,
        i420: vec![90u8; 640 * 480 * 3 / 2],
    };
    let s = shrink_i420(&f, 480);
    assert_eq!((s.width, s.height), (320, 240));
    assert!(s.valid());
    assert!(s.i420.iter().all(|&b| b == 90));
    // Already small enough → untouched copy.
    let p = shrink_i420(&f, 640);
    assert_eq!((p.width, p.height), (640, 480));
}

/// A packed 4-byte frame from a pixel function `(x, y) -> (r, g, b)`.
fn packed(w: usize, h: usize, order: Order, px: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
    let (ro, go, bo) = order.offsets();
    let mut data = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = px(x, y);
            let p = &mut data[(y * w + x) * 4..][..4];
            (p[ro], p[go], p[bo], p[3]) = (r, g, b, 255);
        }
    }
    data
}

/// Something with detail everywhere and no symmetry to hide a misplaced pixel.
fn busy(x: usize, y: usize) -> [u8; 3] {
    [
        ((x * 7 + y * 3) % 251) as u8,
        ((x * x + y * 11) % 241) as u8,
        ((x ^ y) % 256) as u8,
    ]
}

fn planes(f: &video::Frame) -> (&[u8], &[u8], &[u8]) {
    let (y, uv) = f.i420.split_at(f.width * f.height);
    let (u, v) = uv.split_at(f.width * f.height / 4);
    (y, u, v)
}

#[test]
fn screen_frames_come_out_at_the_width_asked_for_with_their_aspect() {
    for ((w, h), max_w, want) in [
        ((1920, 1080), 1440, (1440, 810)),
        ((1920, 1080), 1280, (1280, 720)),
        ((1920, 1080), 960, (960, 540)),
        // Wider than the top width: scaled to it, not halved.
        ((2560, 1440), 1920, (1920, 1080)),
        ((3440, 1440), 1920, (1920, 804)),
        ((3840, 2160), 1920, (1920, 1080)),
        ((3840, 2160), 1440, (1440, 810)),
        ((3840, 2160), 960, (960, 540)),
        ((1366, 768), 1280, (1280, 720)),
        // Odd sizes (a window being dragged): even on both sides.
        ((1001, 601), 640, (640, 384)),
        ((1001, 601), 1440, (1000, 600)),
        ((1921, 1081), 1920, (1920, 1080)),
        // Never made larger.
        ((800, 600), 1920, (800, 600)),
        // Portrait and tall: the longer side is what is bounded, so each is the
        // landscape picture turned on its side, at every size the ladder asks for.
        ((1080, 1920), 1920, (1080, 1920)),
        ((1080, 1920), 1440, (810, 1440)),
        ((1080, 1920), 1280, (720, 1280)),
        ((1080, 1920), 960, (540, 960)),
        ((2160, 3840), 1920, (1080, 1920)),
        ((2160, 3840), 1440, (810, 1440)),
        ((2160, 3840), 960, (540, 960)),
        ((1440, 2560), 1920, (1080, 1920)),
        ((1080, 2400), 1280, (576, 1280)),
        ((720, 1280), 1920, (720, 1280)),
        ((601, 1001), 640, (384, 640)),
        // Square: either way.
        ((1920, 1920), 1440, (1440, 1440)),
        ((1920, 1920), 960, (960, 960)),
        ((1080, 1080), 1920, (1080, 1080)),
    ] {
        assert_eq!(scaled_size(w, h, max_w), want, "{w}x{h} asked {max_w}");
        for order in [Order::Bgrx, Order::Rgbx] {
            let f =
                screen_to_i420(&packed(w, h, order, busy), w, h, order, max_w).expect("converts");
            assert_eq!((f.width, f.height), want, "{w}x{h} asked {max_w}");
            assert!(f.valid(), "{w}x{h} asked {max_w}: not a valid frame");
        }
    }
}

#[test]
fn a_source_no_wider_than_asked_is_converted_exactly_as_before() {
    for (w, h) in [
        (1920, 1080),
        (1366, 768),
        (1001, 601),
        (64, 48),
        (1080, 1920),
        (601, 1001),
    ] {
        let long = w.max(h);
        for (order, offsets) in [(Order::Bgrx, (2, 1, 0)), (Order::Rgbx, (0, 1, 2))] {
            let data = packed(w, h, order, busy);
            let before = packed_to_i420(&data, w, h, 4, offsets, 1).expect("converts");
            for max_w in [long, long + 1, 1920.max(long), 4096] {
                let now = screen_to_i420(&data, w, h, order, max_w).expect("converts");
                assert_eq!((now.width, now.height), (before.width, before.height));
                assert!(
                    now.i420 == before.i420,
                    "{w}x{h} asked {max_w}: bytes differ"
                );
            }
        }
    }
}

/// Lines one pixel apart — text at its smallest, a grille, a fence in a game — are the
/// case nearest-neighbour cannot do: keeping every second row keeps only the dark ones,
/// or only the light ones, depending on where the grid falls. A real reduction turns
/// them into the grey they average to.
#[test]
fn lines_finer_than_the_new_size_become_grey_not_stripes() {
    let rows = |_: usize, y: usize| {
        if y.is_multiple_of(2) {
            [0; 3]
        } else {
            [255; 3]
        }
    };
    let cols = |x: usize, _: usize| {
        if x.is_multiple_of(2) {
            [0; 3]
        } else {
            [255; 3]
        }
    };
    let grey = (16 + 235) / 2; // the luma of black and white, averaged
    for (w, h, max_w) in [(1920, 1080, 960), (2880, 1620, 960), (3840, 2160, 960)] {
        for pattern in [&rows as &dyn Fn(usize, usize) -> [u8; 3], &cols] {
            let f = screen_to_i420(
                &packed(w, h, Order::Bgrx, pattern),
                w,
                h,
                Order::Bgrx,
                max_w,
            )
            .expect("converts");
            let (y, ..) = planes(&f);
            let (lo, hi) = (*y.iter().min().unwrap(), *y.iter().max().unwrap());
            assert!(
                lo + 2 >= grey && hi <= grey + 2,
                "{w}→{max_w}: luma {lo}..{hi}, want {grey} ± 2"
            );
            // The decimation this replaces, for the record: black and white, never grey.
            let d = packed_to_i420(
                &packed(w, h, Order::Bgrx, pattern),
                w,
                h,
                4,
                (2, 1, 0),
                w / max_w,
            )
            .expect("converts");
            let (dy, ..) = planes(&d);
            assert!(dy.iter().all(|&l| l == 16 || l == 235));
        }
    }
    // At a fractional ratio a two-tap filter cannot make them uniform, but it keeps
    // what they average to — where keeping one pixel in some would not.
    for (w, h, max_w) in [(1920, 1080, 1440), (1920, 1080, 1280), (2560, 1440, 1920)] {
        let f = screen_to_i420(&packed(w, h, Order::Bgrx, rows), w, h, Order::Bgrx, max_w)
            .expect("converts");
        let (y, ..) = planes(&f);
        let mean = y.iter().map(|&l| l as f64).sum::<f64>() / y.len() as f64;
        assert!(
            (mean - grey as f64).abs() < 3.0,
            "{w}→{max_w}: mean luma {mean:.1}"
        );
    }
}

#[test]
fn a_flat_colour_stays_that_colour_at_any_size() {
    for rgb in [
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [200, 120, 40],
        [255, 255, 255],
    ] {
        // The colour as the 1:1 conversion has always had it.
        let one = packed_to_i420(
            &packed(64, 48, Order::Rgbx, |_, _| rgb),
            64,
            48,
            4,
            (0, 1, 2),
            1,
        )
        .expect("converts");
        let (y0, u0, v0) = planes(&one);
        let want = (y0[0], u0[0], v0[0]);
        for (w, h, max_w) in [(1920, 1080, 1440), (1920, 1080, 960), (3840, 2160, 1280)] {
            for order in [Order::Bgrx, Order::Rgbx] {
                let f = screen_to_i420(&packed(w, h, order, |_, _| rgb), w, h, order, max_w)
                    .expect("converts");
                let (y, u, v) = planes(&f);
                for (plane, want, name) in [(y, want.0, "Y"), (u, want.1, "U"), (v, want.2, "V")] {
                    assert!(
                        plane.iter().all(|&p| p.abs_diff(want) <= 1),
                        "{rgb:?} {order:?} {w}→{max_w}: {name} is not {want}"
                    );
                }
            }
        }
    }
}

#[test]
fn what_cannot_be_converted_is_refused_not_guessed_at() {
    let (w, h) = (1920, 1080);
    let data = packed(w, h, Order::Bgrx, busy);
    // A buffer short of its claimed size, scaled or not.
    for max_w in [1920, 1440, 960] {
        assert!(screen_to_i420(&data[..data.len() - 1], w, h, Order::Bgrx, max_w).is_none());
    }
    // A result under 16 pixels on a side, which the encoder would refuse.
    let thin = packed(400, 20, Order::Bgrx, busy);
    assert!(screen_to_i420(&thin, 400, 20, Order::Bgrx, 200).is_none());
    assert!(screen_to_i420(&thin, 400, 20, Order::Bgrx, 8).is_none());
}

/// `cargo test --release --lib -- --ignored --nocapture screen_conversion_cost` — the
/// numbers in the notes at the top of the scaling code.
#[test]
#[ignore = "a measurement: run in release with --ignored --nocapture"]
fn screen_conversion_cost() {
    // The best of five batches of twenty, after ten to warm up: what the allocator
    // does with a few megabytes freed and asked for again settles after the first
    // few, and is not what is being measured.
    let time = |name: &str, f: &dyn Fn() -> Option<video::Frame>| {
        let mut size = (0, 0);
        for _ in 0..10 {
            let frame = f().expect("converts");
            size = (frame.width, frame.height);
        }
        let best = (0..5)
            .map(|_| {
                let t = std::time::Instant::now();
                for _ in 0..20 {
                    std::hint::black_box(f());
                }
                t.elapsed().as_secs_f64() * 1000.0 / 20.0
            })
            .fold(f64::MAX, f64::min);
        eprintln!("{name:<44} {best:>6.2} ms  → {}x{}", size.0, size.1);
    };
    // Figures for the arithmetic, not for the allocator. Which sizes were freed
    // before decides whether glibc hands an output frame back from its heap or as
    // fresh pages to fault in, and that alone moves a case here by up to 1.6 ms
    // (the same either way for the old conversion's output). So the scaled cases
    // run first, and each source is made only when its turn comes.
    let order = (2, 1, 0);
    {
        let hd = packed(1920, 1080, Order::Bgrx, busy);
        for max_w in [1440, 1280, 960] {
            time(&format!("1920x1080 → {max_w}, now"), &|| {
                screen_to_i420(&hd, 1920, 1080, Order::Bgrx, max_w)
            });
        }
        time("1920x1080, 1:1, now", &|| {
            screen_to_i420(&hd, 1920, 1080, Order::Bgrx, 1920)
        });
        time("1920x1080, 1:1, as before (decimation 1)", &|| {
            packed_to_i420(&hd, 1920, 1080, 4, order, 1)
        });
        time("1920x1080 → 960, as before (decimation 2)", &|| {
            packed_to_i420(&hd, 1920, 1080, 4, order, 2)
        });
    }
    {
        let uhd = packed(3840, 2160, Order::Bgrx, busy);
        time("3840x2160 → 1920, as before (decimation 2)", &|| {
            packed_to_i420(&uhd, 3840, 2160, 4, order, 2)
        });
        for max_w in [1920, 1440, 960] {
            time(&format!("3840x2160 → {max_w}, now"), &|| {
                screen_to_i420(&uhd, 3840, 2160, Order::Bgrx, max_w)
            });
        }
    }
    {
        let wide = packed(3440, 1440, Order::Bgrx, busy);
        time("3440x1440 → 1720, as before (decimation 2)", &|| {
            packed_to_i420(&wide, 3440, 1440, 4, order, 2)
        });
        time("3440x1440 → 1920, now", &|| {
            screen_to_i420(&wide, 3440, 1440, Order::Bgrx, 1920)
        });
    }
    let peer = frame(1920, 1080);
    time("peer 1920x1080 → 1280, display path", &|| {
        Some(scale_i420(peer.clone(), 1280))
    });
    time("peer 1920x1080 → 960, as before (shrink)", &|| {
        Some(shrink_i420(&peer, 1280))
    });
    // The thumbnail sizes (`frames::small`), and the self-view as it was (480,
    // nearest-neighbour, on the encode task) — what a preview wider than that costs is the
    // 1280 case above, and is why it is done on the preview thread.
    for w in [320, 480, 640] {
        time(&format!("peer 1920x1080 → {w}, thumbnail"), &|| {
            Some(scale_i420(peer.clone(), w))
        });
    }
    time("self 1920x1080 → 480, preview as before", &|| {
        Some(shrink_i420(&peer, 480))
    });
}
