use std::sync::Mutex;

use super::*;

/// A stand-in for the engine's scaler (`media::scale::scale_i420`, which this test must not
/// copy): point sampling, at most `max_w` wide, aspect kept, even dimensions.
fn point_scale(f: video::Frame, max_w: usize) -> video::Frame {
    let ow = max_w.min(f.width) & !1;
    if ow >= f.width {
        return f;
    }
    let oh = ((f.height * ow / f.width) & !1).max(16);
    let mut i420 = vec![0u8; ow * oh * 3 / 2];
    let (w, h) = (f.width, f.height);
    for y in 0..oh {
        for x in 0..ow {
            i420[y * ow + x] = f.i420[(y * h / oh) * w + x * w / ow];
        }
    }
    let (cw, ch, ocw, och) = (w / 2, h / 2, ow / 2, oh / 2);
    for plane in 0..2 {
        let (src, dst) = (w * h + plane * cw * ch, ow * oh + plane * ocw * och);
        for y in 0..och {
            for x in 0..ocw {
                i420[dst + y * ocw + x] = f.i420[src + (y * ch / och) * cw + x * cw / ocw];
            }
        }
    }
    video::Frame {
        width: ow,
        height: oh,
        i420,
    }
}

/// A screen with a lot on it: a mosaic of 8×8 blocks of every brightness, fine stripes
/// across it (text-like detail), colour that changes block by block, and `seed` moving it.
fn busy(w: usize, h: usize, seed: u32) -> video::Frame {
    let mut rng = seed | 1;
    let mut rand = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng
    };
    let mut i420 = vec![0u8; w * h * 3 / 2];
    let blocks: Vec<u8> = (0..(w / 8 + 1) * (h / 8 + 1))
        .map(|_| rand() as u8)
        .collect();
    for y in 0..h {
        for x in 0..w {
            let block = blocks[(y / 8) * (w / 8 + 1) + x / 8];
            let stripe = if (x / 2 + y / 3) % 5 == 0 { 60 } else { 0 };
            i420[y * w + x] = block.wrapping_add(stripe);
        }
    }
    for (i, c) in i420[w * h..].iter_mut().enumerate() {
        *c = blocks[(i / 4) % blocks.len()] / 2 + 64;
    }
    video::Frame {
        width: w,
        height: h,
        i420,
    }
}

/// A page of text: dark strokes, a few pixels tall, in lines on white.
fn text(w: usize, h: usize, seed: u32) -> video::Frame {
    let mut i420 = vec![128u8; w * h * 3 / 2];
    for y in 0..h {
        for x in 0..w {
            let line = (y / 24) as u32;
            let glyph =
                ((x / 9) as u32).wrapping_mul(2_654_435_761) ^ line.wrapping_mul(40_503) ^ seed;
            let ink =
                y % 24 > 6 && y % 24 < 20 && !glyph.is_multiple_of(7) && !(x + y).is_multiple_of(3);
            i420[y * w + x] = if ink { 30 } else { 235 };
        }
    }
    video::Frame {
        width: w,
        height: h,
        i420,
    }
}

#[test]
fn a_thumbnail_is_480_on_its_longer_side_with_even_dimensions() {
    let size = |w, h| {
        let f = point_scale(busy(w, h, 1), thumb_width(w, h));
        (f.width, f.height)
    };
    assert_eq!(size(1920, 1080), (480, 270));
    assert_eq!(size(2560, 1440), (480, 270));
    assert_eq!(size(1280, 1024), (480, 384));
    assert_eq!(size(1080, 2400), (216, 480), "portrait: the longer side");
    assert_eq!(size(1366, 768), (480, 268), "even");
    assert_eq!(size(320, 240), (320, 240), "never larger than the source");
    assert_eq!(
        thumb_width(16, 4000),
        16,
        "never under the least a frame may be"
    );
}

/// What the fake encoder saw, and on which threads.
#[derive(Default)]
struct Seen {
    sizes: Vec<(usize, usize)>,
    threads: Vec<String>,
    dropped_on: Option<String>,
}

struct Fake(Arc<Mutex<Seen>>);

impl ThumbEncode for Fake {
    fn encode_key(&mut self, frame: &video::Frame) -> Result<Vec<u8>, String> {
        let mut seen = self.0.lock().unwrap();
        seen.sizes.push((frame.width, frame.height));
        seen.threads
            .push(std::thread::current().name().unwrap_or("").to_string());
        Ok(vec![0, 0, 0, 1, 0x65, frame.width as u8])
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.0.lock().unwrap().dropped_on =
            Some(std::thread::current().name().unwrap_or("").to_string());
    }
}

fn fake_maker(seen: &Arc<Mutex<Seen>>, opens: &Arc<Mutex<u32>>) -> ThumbMaker {
    let (seen, opens) = (seen.clone(), opens.clone());
    ThumbMaker::new(
        Arc::new(move || {
            *opens.lock().unwrap() += 1;
            Some(Box::new(Fake(seen.clone())) as Box<dyn ThumbEncode>)
        }),
        Arc::new(point_scale),
    )
}

#[tokio::test]
async fn one_picture_a_second_however_many_ask_and_the_codec_lives_on_its_thread() {
    let (seen, opens) = (Arc::default(), Arc::default());
    let mut maker = fake_maker(&seen, &opens);
    let t0 = Instant::now();
    assert!(maker.stale(t0), "nothing in hand");
    // Viewers due every 100 ms for three seconds: a new picture only when the one in hand
    // is THUMB_FRESH old; the rest are sent the one in hand.
    let mut sent = Vec::new();
    for k in 0..30u64 {
        let now = t0 + Duration::from_millis(100 * k);
        if maker.stale(now) {
            maker.make(busy(1920, 1080, k as u32 + 1), now).await;
        }
        sent.push(maker.latest().expect("a picture").made);
    }
    let made = maker.made;
    assert_eq!(made, 4, "at 0, 0.9, 1.8, 2.7 s");
    assert!(sent
        .iter()
        .zip(0u64..)
        .all(
            |(made, k)| (t0 + Duration::from_millis(100 * k)).duration_since(*made) < THUMB_FRESH
        ));
    {
        let seen = seen.lock().unwrap();
        assert!(seen.sizes.iter().all(|s| *s == (480, 270)));
        assert!(
            seen.threads.iter().all(|t| t == "sona-thumb"),
            "{:?}",
            seen.threads
        );
    }
    assert_eq!(*opens.lock().unwrap(), 1);
    // A new share starts with a new picture; the same encoder.
    maker.stop();
    assert!(maker.stale(t0 + Duration::from_secs(3)));
    drop(maker);
    // Destroyed on its own thread, after the job in hand.
    for _ in 0..200 {
        if seen.lock().unwrap().dropped_on.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        seen.lock().unwrap().dropped_on.as_deref(),
        Some("sona-thumb")
    );
}

#[tokio::test]
async fn an_encoder_that_will_not_open_is_asked_again_later_not_every_time() {
    let opens = Arc::new(Mutex::new(0u32));
    let counted = opens.clone();
    let mut maker = ThumbMaker::new(
        Arc::new(move || {
            *counted.lock().unwrap() += 1;
            None
        }),
        Arc::new(point_scale),
    );
    let t0 = Instant::now();
    for k in 0..40u64 {
        let now = t0 + Duration::from_millis(250 * k);
        assert!(maker.make(busy(640, 360, 1), now).await.is_none());
    }
    // 0, 5 s (RETRY_OPEN) in ten seconds.
    assert_eq!(*opens.lock().unwrap(), 2);
}

/// The NAL unit types of an Annex-B access unit, in order.
fn nal_types(au: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            types.push(au[i + 3] & 0x1f);
            i += 3;
        }
        i += 1;
    }
    types
}

/// The one test with the real thing: a T frame of a busy 1920×1080 screen, made by the
/// software encoder the engine uses, is an IDR that a fresh decoder shows on its own —
/// the next one too, in another fresh decoder — and it fits the layer's budget.
#[tokio::test]
async fn a_real_thumbnail_decodes_alone_and_fits_its_budget() {
    let mut maker = ThumbMaker::software(Arc::new(point_scale));
    let t0 = Instant::now();
    let mut sizes = Vec::new();
    // Four of the busiest picture there is (a mosaic of 8 px blocks of every brightness:
    // noise, at 480 px), then four of a page of text.
    for k in 0..8u32 {
        let now = t0 + Duration::from_secs(k as u64);
        let screen = if k < 4 {
            busy(1920, 1080, 7 + k)
        } else {
            text(1920, 1080, k)
        };
        let thumb = maker.make(screen, now).await.expect("a T frame").clone();
        // (480×270, or a third smaller where even the coarsest quantiser is too fine.)
        assert!(
            [(480, 270), (320, 180)].contains(&(thumb.width, thumb.height)),
            "{}×{}",
            thumb.width,
            thumb.height
        );
        let nals = nal_types(&thumb.au);
        assert!(
            [7, 8, 5].iter().all(|t| nals.contains(t)) && !nals.contains(&1),
            "frame {k} is not a keyframe that stands alone: NAL units {nals:?}"
        );
        let mut fresh = video::Decoder::new().unwrap();
        let shown = fresh
            .decode(&thumb.au)
            .expect("decodes")
            .expect("a picture from the one frame");
        assert_eq!((shown.width, shown.height), (thumb.width, thumb.height));
        sizes.push((thumb.au.len(), thumb.width));
    }
    eprintln!("T frames of a busy screen: {sizes:?} bytes");
    // 50–120 kbit/s at a frame a second: at most 15 kB each.
    for (k, (bytes, _)) in sizes.iter().enumerate() {
        assert!(
            *bytes <= THUMB_CAP,
            "frame {k}: {bytes} bytes, over 120 kbit/s at one a second"
        );
    }
}
