//! The decode task: one pair's sealed video cells → frames → the sink.
//!
//! Off the socket task so a slow decode can't delay voice. Requests a keyframe
//! (rate-limited) on errors, acknowledges what it opens (so the sender knows what has
//! arrived — see [`super::uplink`]), and paces what it shows (see [`super::playout`]).
//! The decoders, and the hand-off of what they make to the shell, run on a codec thread
//! of the task's own ([`super::offload`]).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::{offload, peer_slot, playout, stamp, video, MediaSink, Track, TrackOpen};

/// Bytes of queued cells past which the decode task stops decoding and starts skipping,
/// and the depth it skips down to.
///
/// In bytes, not cells: a cell is anything from 1 kB to 16 kB depending on what the
/// sender chose (small ones on a shared byte stream, so voice can pass between them), so
/// a count of them says nothing about how much video is waiting. Half a megabyte is over
/// a second of the best rung — enough to absorb one slow decode or one clump from the
/// network without letting a genuinely overloaded receiver build a queue it will never
/// work off.
const DECODE_BACKLOG_MAX: usize = 512 * 1024;
const DECODE_BACKLOG_KEEP: usize = 160 * 1024;

/// Cells from the socket to the decode task.
pub(crate) enum DecodeMsg {
    Cell(Vec<u8>),
    /// Peer turned a track off: drop decoder state, tell the sink.
    Reset(Track),
}

/// Every cell the decode task opens: `(track, sequence, when, completes a frame)`.
pub(crate) type Opened = (Track, u64, std::time::Instant, bool);

/// The task itself, until `dec_rx`'s senders are gone. `dec_queued` is the bytes of cells
/// queued for it (the socket side adds, this side takes off); `open_cam`/`open_scr` open
/// the peer's camera and screen cells; what is opened goes to `ack_tx`, keyframe requests
/// to `kfreq_tx`, decoded frames to `sink` when their moment comes.
pub(crate) async fn run<K: MediaSink>(
    mut dec_rx: tokio::sync::mpsc::UnboundedReceiver<DecodeMsg>,
    dec_queued: Arc<AtomicUsize>,
    mut open_cam: TrackOpen,
    mut open_scr: TrackOpen,
    sink: Arc<std::sync::Mutex<K>>,
    ack_tx: tokio::sync::mpsc::UnboundedSender<Opened>,
    kfreq_tx: tokio::sync::mpsc::UnboundedSender<Track>,
) {
    // Destroyed on the codec thread, wherever they are let go (see `offload::Owned`).
    let mut dec_cam: Option<offload::Owned<video::Decoder>> = None;
    let mut dec_scr: Option<offload::Owned<video::Decoder>> = None;
    let mut last_kfreq: [Option<std::time::Instant>; 2] = [None, None];
    // Decoded frames waiting for their moment, per track ([`peer_slot`] order).
    let mut held: [playout::Dejitter<video::Frame>; 2] =
        [playout::Dejitter::new(), playout::Dejitter::new()];
    const HELD_TRACKS: [Track; 2] = [Track::Camera, Track::Screen];
    // Where the decoders run, and the shell scales and hands over what they made
    // (see [`offload`]); the thread ends with this task.
    let codec = offload::Offload::spawn("sona-decode");
    loop {
        // Show whatever has come due. First, every time round: cells can arrive
        // faster than they are handled, and a frame whose moment has come must
        // not wait behind a queue of cells for frames after it.
        let now = std::time::Instant::now();
        for (slot, track) in HELD_TRACKS.into_iter().enumerate() {
            if let Some(frame) = held[slot].pop_due(now) {
                let sink = sink.clone();
                codec
                    .run(move || {
                        if let Ok(mut s) = sink.lock() {
                            s.video(track, frame);
                        }
                    })
                    .await;
            }
        }
        let due = held.iter().filter_map(|h| h.next_due()).min();
        let msg = tokio::select! {
            msg = dec_rx.recv() => match msg {
                Some(msg) => msg,
                None => break,
            },
            _ = async {
                match due {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            } => continue,
        };
        // Never decode a backlog. Video decoding is the slowest thing in a call —
        // ~10 ms per 1080p frame in software, 20 of them a second — and this queue
        // was unbounded, so a receiver that could not keep up did not drop frames,
        // it *accumulated* them: every frame decoded was staler than the last and
        // the delay grew without limit for the rest of the call. That is the "his
        // screen is minutes behind and freezing while the audio is fine" report,
        // and it only became visible once the sender got a hardware encoder and
        // started delivering a genuine 20 fps instead of a governed trickle.
        //
        // A live frame is worth decoding and a stale one is worth skipping, so when
        // the queue runs deep the oldest cells go and the newest are kept. Whole
        // frames simply fail to reassemble and the next keyframe recovers the
        // picture — the track's cell reassembler already treats an incomplete frame
        // as nothing at all, so there is no corrupt output to guard against.
        //
        // Only a cell is ever skipped past. `msg` itself being a `Reset` means a
        // track just went off, which is never stale and never dropped — it is the
        // reason a tile hides, and losing it leaves the peer's last frame frozen on
        // screen after they stopped sharing.
        if let DecodeMsg::Cell(wire) = &msg {
            dec_queued.fetch_sub(wire.len(), Ordering::Relaxed);
        }
        let backlogged = matches!(msg, DecodeMsg::Cell(_))
            && dec_queued.load(Ordering::Relaxed) > DECODE_BACKLOG_MAX;
        let msg = if backlogged {
            let mut newest = msg;
            while dec_queued.load(Ordering::Relaxed) > DECODE_BACKLOG_KEEP {
                let next = dec_rx.try_recv();
                if let Ok(DecodeMsg::Cell(wire)) = &next {
                    dec_queued.fetch_sub(wire.len(), Ordering::Relaxed);
                }
                match next {
                    // A track going off must not be skipped past: it is the reason
                    // a tile hides, and dropping it leaves the last frame frozen
                    // on screen after the peer stopped sending.
                    Ok(DecodeMsg::Reset(t)) => {
                        held[peer_slot(t)].reset();
                        if let Ok(mut s) = sink.lock() {
                            s.video_off(t);
                        }
                        match t {
                            Track::Camera => dec_cam = None,
                            Track::Screen => dec_scr = None,
                            _ => {}
                        }
                    }
                    Ok(other) => newest = other,
                    Err(_) => break,
                }
            }
            newest
        } else {
            msg
        };
        match msg {
            DecodeMsg::Reset(track) => {
                match track {
                    Track::Camera => dec_cam = None,
                    Track::Screen => dec_scr = None,
                    _ => {}
                }
                // Frames still waiting for their moment belong to a track that
                // no longer exists; showing one after the tile hid would bring
                // it back.
                held[peer_slot(track)].reset();
                if let Ok(mut s) = sink.lock() {
                    s.video_off(track);
                }
            }
            DecodeMsg::Cell(wire) => {
                let (track, open, dec) = match Track::from_byte(wire[0]) {
                    Some(Track::Camera) => (Track::Camera, &mut open_cam, &mut dec_cam),
                    Some(Track::Screen) => (Track::Screen, &mut open_scr, &mut dec_scr),
                    _ => continue,
                };
                let slot = peer_slot(track);
                // Bad cells are dropped (untrusted relay), not fatal.
                let encoded = match open.open_cell(&wire) {
                    Ok(Some(encoded)) => encoded,
                    Ok(None) => {
                        // Part of a frame. The session reports it as it comes:
                        // on a slow link the whole of a keyframe is seconds
                        // away, and the sender is waiting to learn how fast the
                        // link is.
                        if let Some(seq) = open.last_seq() {
                            let _ = ack_tx.send((track, seq, std::time::Instant::now(), false));
                        }
                        continue;
                    }
                    Err(_) => continue,
                };
                // A whole frame has arrived and authenticated: tell the sender,
                // before spending the time to decode it. Arrival is what the
                // sender is timing; how long this machine takes to decode is not
                // the network's doing. (A decoder that cannot keep up still
                // shows in the timing, as it should — cells wait in the queue
                // above before they are opened.)
                if let Some(seq) = open.last_seq() {
                    let _ = ack_tx.send((track, seq, std::time::Instant::now(), true));
                }
                let (fresh, home) = (dec.take(), codec.home());
                let (decoder, encoded, decoded) = codec
                    .run(move || {
                        let mut d =
                            fresh.or_else(|| video::Decoder::new().ok().map(|d| home.own(d)));
                        let decoded = d.as_mut().map(|d| d.decode(&encoded));
                        (d, encoded, decoded)
                    })
                    .await;
                *dec = decoder;
                let Some(decoded) = decoded else { continue };
                match decoded {
                    Ok(Some(frame)) => {
                        // At most 48 MB of pictures waiting for their moment,
                        // whatever size the peer sends them at.
                        held[slot].room((48 << 20) / frame.i420.len().max(1));
                        held[slot].push(stamp::read(&encoded), frame, std::time::Instant::now());
                    }
                    Ok(None) => {}
                    Err(_) => {
                        // Lost sync — rebuild and ask for an IDR, ≤ 1/s/track.
                        *dec = None;
                        let now = std::time::Instant::now();
                        let due =
                            last_kfreq[slot].is_none_or(|t| now.duration_since(t).as_secs() >= 1);
                        if due {
                            last_kfreq[slot] = Some(now);
                            let _ = kfreq_tx.send(track);
                        }
                    }
                }
            }
        }
    }
}
