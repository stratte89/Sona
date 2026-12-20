//! Video of ours held up past the pacer, somewhere the voice does not go.
//!
//! Everything else in [`Path`] reads the path by the voice, and on a path where the voice
//! and the video wait in the same queue that is exactly right. On QUIC they do not always.
//! The voice is datagrams and the video is streams, and a QUIC sender that is short of
//! congestion window sends its datagrams first: whatever holds the window short — the far
//! end's acknowledgements delayed on their way back, a loss — leaves the streams waiting
//! in a sender's buffer while the voice goes past them on time. The relay is such a
//! sender, for everything it forwards.
//!
//! Measured (`tests/share_uplink`, `gate_a_home_line_carries_both_shares`; both ends
//! sharing, the far end on a 1.5 Mbit/s uplink): each time the far end's own share
//! climbed into its uplink, the acknowledgements of *our* share coming in queued behind
//! it, the relay's sending toward the far end stalled, and our frames waited there for a
//! second and a half while our voice arrived 40–60 ms late, as ever. Nothing here saw
//! it: the voice was on time, the pacer had nothing waiting, the transport took every
//! cell. So the share went on sending thirty frames a second into the stall, every one of
//! them shown 1–1.8 s late when it cleared. On the engine as shipped that failed the
//! gate in 3 of 9 runs, whenever it happened inside its window; with this, 0 of 5, and no
//! frame of ours in any of them was shown more than 750 ms old.
//!
//! What does see it is our own video: a frame that left the pacer whole and has not been
//! acknowledged a round trip later is waiting somewhere. Later than the voice has lately
//! been, by [`UNSEEN`] — it is a queue the voice is not in: nothing new is encoded until
//! that frame has arrived. (Against the voice, not against the round trip alone: a path
//! that has got longer, or that jitters, delays the voice as much as the video, and is
//! the voice's to judge — held to the round trip it had, every frame on it was overdue.)
//! The rate is not touched — the voice still decides that — but what can pile up where
//! nobody is looking is a moment's worth, not however long the stall lasts: a frame that
//! would arrive a second late is not worth sending, and not sending it is what lets the
//! next one arrive on time.

use std::time::{Duration, Instant};

use super::*;

/// How much later than a round trip and the voice's own lateness a frame that has left
/// the pacer may go unacknowledged before it is taken to be queued where the voice cannot
/// see it. Well over what a report's spacing and the far end's decoder add to an
/// acknowledgement, and well under a share being visibly behind.
pub(super) const UNSEEN: Duration = Duration::from_millis(300);

impl Path {
    /// Is a frame of ours that left the pacer whole long overdue at the far end — later
    /// than the voice has lately been?
    pub(super) fn unseen(&self, now: Instant) -> bool {
        let voice = self.lates.iter().map(|(_, late)| *late).max().unwrap_or(0);
        let due = self.trip() + Duration::from_millis(voice.max(0) as u64) + UNSEEN;
        self.tracks.iter().any(|track| {
            track.on
                && track
                    .flight
                    .front()
                    .and_then(|frame| frame.out_last)
                    .is_some_and(|out| now.saturating_duration_since(out) > due)
        })
    }
}
