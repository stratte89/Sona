//! Why a WebSocket media leg ended, in one line.
//!
//! A leg that drops costs the call a gap and, in a group share, a viewer who reopens cold.
//! Each of the three parties to it — this end, the relay, the far end — can be the one that
//! lets go, and until this existed none of them said so: the reader mapped every error to
//! "closed" and the session saw only that the leg was gone. [`WsWatch`] is shared by every
//! task that touches one leg's socket (the reader, the voice pump, the reliable path) and
//! keeps the few instants that tell the cases apart — when anything last arrived, when a
//! write last finished, whether one is still waiting for the socket, whether our keepalive
//! ping is unanswered, when the relay last pinged. The first of them to see the end says
//! which end it was, once.
//!
//! The line carries no room id, address or key: what happened and when, nothing that
//! names a party. It goes out with the shell's five-second call report.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// How one leg ended, as the first party to see it saw it.
#[derive(Debug)]
pub(crate) enum WsEnd {
    /// The relay sent a Close frame (its code and reason, if it gave one).
    RelayClosed(Option<String>),
    /// The stream ended with no Close frame: the relay's end of the connection went away,
    /// or something between dropped it.
    Ended,
    /// Reading failed (a reset, a protocol error).
    ReadFailed(String),
    /// Writing failed (`what`: which path was writing).
    WriteFailed(&'static str, String),
    /// Nothing at all arrived for this long — no frame, no answer to our pings.
    Idle(std::time::Duration),
    /// The relay said the peer left: the far end's leg ended first (its own line says why).
    PeerLeft,
    /// This end closed it (`why`).
    Ours(&'static str),
}

impl std::fmt::Display for WsEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WsEnd::RelayClosed(None) => write!(f, "the relay closed it (Close frame, no code)"),
            WsEnd::RelayClosed(Some(c)) => write!(f, "the relay closed it (Close frame, {c})"),
            WsEnd::Ended => write!(
                f,
                "the connection ended without a Close frame (the relay's side went away, or the \
                 path did)"
            ),
            WsEnd::ReadFailed(e) => write!(f, "reading failed: {e}"),
            WsEnd::WriteFailed(what, e) => write!(f, "writing {what} failed: {e}"),
            WsEnd::Idle(d) => write!(f, "we gave up: nothing received for {} s", d.as_secs()),
            WsEnd::PeerLeft => write!(f, "the relay said the peer left (the far end's leg ended)"),
            WsEnd::Ours(why) => write!(f, "we closed it ({why})"),
        }
    }
}

/// The instants of one WebSocket leg that say how it ended. Times are milliseconds since
/// the leg opened, plus one, so that zero can mean "never".
pub(crate) struct WsWatch {
    opened: Instant,
    rx_at: AtomicU64,
    tx_at: AtomicU64,
    /// A write that has started and not finished: since when.
    tx_since: AtomicU64,
    /// Our last keepalive ping.
    pinged_at: AtomicU64,
    /// The relay's last ping.
    relay_ping_at: AtomicU64,
    rx_frames: AtomicU64,
    tx_frames: AtomicU64,
    told: AtomicBool,
}

impl WsWatch {
    pub(crate) fn new() -> WsWatch {
        WsWatch {
            opened: Instant::now(),
            rx_at: AtomicU64::new(0),
            tx_at: AtomicU64::new(0),
            tx_since: AtomicU64::new(0),
            pinged_at: AtomicU64::new(0),
            relay_ping_at: AtomicU64::new(0),
            rx_frames: AtomicU64::new(0),
            tx_frames: AtomicU64::new(0),
            told: AtomicBool::new(false),
        }
    }

    fn stamp(&self) -> u64 {
        self.opened.elapsed().as_millis() as u64 + 1
    }

    /// Anything arrived (a frame, a ping, a pong, a notice).
    pub(crate) fn received(&self) {
        self.rx_at.store(self.stamp(), Ordering::Relaxed);
        self.rx_frames.fetch_add(1, Ordering::Relaxed);
    }

    /// The relay pinged us.
    pub(crate) fn relay_pinged(&self) {
        self.relay_ping_at.store(self.stamp(), Ordering::Relaxed);
    }

    /// We pinged the relay.
    pub(crate) fn pinged(&self) {
        self.pinged_at.store(self.stamp(), Ordering::Relaxed);
    }

    /// A write is about to wait for the socket; [`Writing::done`] when it is over. (One
    /// writer at a time: the sink's lock is held around it.)
    pub(crate) fn writing(&self) -> Writing<'_> {
        self.tx_since.store(self.stamp(), Ordering::Relaxed);
        Writing {
            watch: self,
            done: false,
        }
    }

    /// The leg is over, as seen from here. Only the first call says anything: whoever sees
    /// the end first is the one that knows why; the rest are its consequences.
    pub(crate) fn ended(&self, how: WsEnd) {
        if let Some(line) = self.first_end(&how) {
            crate::media::note_process_wide(line);
        }
    }

    /// The line for the first end; `None` for every later one.
    fn first_end(&self, how: &WsEnd) -> Option<String> {
        if self.told.swap(true, Ordering::Relaxed) {
            return None;
        }
        Some(self.line(how, self.stamp(), SystemTime::now()))
    }

    /// The account of an end seen at `now` (ms since the leg opened, plus one).
    fn line(&self, how: &WsEnd, now: u64, wall: SystemTime) -> String {
        let ago = |at: u64| -> String {
            match at {
                0 => "never".into(),
                at => format!("{} ms ago", now.saturating_sub(at)),
            }
        };
        let rx = self.rx_at.load(Ordering::Relaxed);
        let pinged = self.pinged_at.load(Ordering::Relaxed);
        let waiting = match self.tx_since.load(Ordering::Relaxed) {
            0 => "none".into(),
            at => format!("{} ms", now.saturating_sub(at)),
        };
        // Our ping is unanswered while nothing has arrived since it went: any frame proves
        // the path alive as well as a pong would.
        let ping = match pinged {
            0 => "never pinged".to_string(),
            at if rx < at => format!("our ping unanswered for {} ms", now.saturating_sub(at)),
            at => format!("our last ping answered ({} ms ago)", now.saturating_sub(at)),
        };
        format!(
            "ws media leg ended at {} UTC, {:.1} s after it opened: {how} — last received {}, \
             last sent {} (a write waiting: {waiting}); {ping}; relay's last ping {}; {} in, {} \
             out",
            clock(wall),
            now.saturating_sub(1) as f64 / 1000.0,
            ago(rx),
            ago(self.tx_at.load(Ordering::Relaxed)),
            ago(self.relay_ping_at.load(Ordering::Relaxed)),
            self.rx_frames.load(Ordering::Relaxed),
            self.tx_frames.load(Ordering::Relaxed),
        )
    }
}

/// A write in progress (see [`WsWatch::writing`]). Dropped unfinished — its future was
/// cancelled — it no longer counts as waiting.
pub(crate) struct Writing<'a> {
    watch: &'a WsWatch,
    done: bool,
}

impl Writing<'_> {
    /// The write is over: taken by the socket (`ok`), or failed.
    pub(crate) fn done(mut self, ok: bool) {
        self.done = true;
        self.watch.tx_since.store(0, Ordering::Relaxed);
        if ok {
            let at = self.watch.stamp();
            self.watch.tx_at.store(at, Ordering::Relaxed);
            self.watch.tx_frames.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.watch.tx_since.store(0, Ordering::Relaxed);
        }
    }
}

/// A Close frame's code and reason, as the line shows them.
pub(crate) fn close_code(
    frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame<'_>>,
) -> Option<String> {
    frame.map(|f| {
        let code: u16 = f.code.into();
        if f.reason.is_empty() {
            format!("code {code}")
        } else {
            // The relay's reasons are its own fixed words; bounded all the same.
            let reason: String = f.reason.chars().take(60).collect();
            format!("code {code} \"{reason}\"")
        }
    })
}

/// `HH:MM:SS.mmm`, UTC: enough to line this up with the relay's log and the far end's.
fn clock(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let s = d.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_says_who_ended_it_and_what_was_outstanding() {
        let w = WsWatch::new();
        // Received at 1000 ms, wrote at 1500, pinged at 2000 (nothing since), a write
        // waiting from 2100; the end seen at 3000.
        w.rx_at.store(1001, Ordering::Relaxed);
        w.tx_at.store(1501, Ordering::Relaxed);
        w.pinged_at.store(2001, Ordering::Relaxed);
        w.tx_since.store(2101, Ordering::Relaxed);
        let line = w.line(
            &WsEnd::RelayClosed(Some("code 1000".into())),
            3001,
            UNIX_EPOCH + std::time::Duration::from_millis(3_723_045),
        );
        assert!(
            line.starts_with("ws media leg ended at 01:02:03.045 UTC, 3.0 s"),
            "{line}"
        );
        assert!(
            line.contains("the relay closed it (Close frame, code 1000)"),
            "{line}"
        );
        assert!(line.contains("last received 2000 ms ago"), "{line}");
        assert!(line.contains("last sent 1500 ms ago"), "{line}");
        assert!(line.contains("a write waiting: 900 ms"), "{line}");
        assert!(line.contains("our ping unanswered for 1000 ms"), "{line}");
        assert!(line.contains("relay's last ping never"), "{line}");
    }

    #[test]
    fn only_the_first_end_is_told() {
        let w = WsWatch::new();
        let first = w.first_end(&WsEnd::ReadFailed("Connection reset by peer".into()));
        assert!(
            first.is_some_and(|l| l.contains("reading failed: Connection reset by peer")),
            "the first end is told"
        );
        // A later one is a consequence of the first and says nothing.
        assert!(w
            .first_end(&WsEnd::Ours("the call let the leg go"))
            .is_none());
    }
}
