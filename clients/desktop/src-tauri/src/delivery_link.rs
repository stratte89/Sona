//! The delivery socket while a dropped call is being resumed, and opening it without
//! holding the session.
//!
//! **The resume offer arrives on the delivery socket**, so the end that waits for it hears
//! of it only once that socket is up — and a network that dropped everything for a while
//! leaves it in the worst shape for that: torn down and backing off towards a minute
//! between attempts, or worse, a zombie TCP connection whose retransmissions back off so
//! far over a long outage that what was queued on it during one arrives half a minute after
//! the network is back. So from a drop until the call is back or its window closes, the
//! socket is *urgent* ([`call_dropped`]): it is made to prove itself at once and every few
//! seconds (`Subscription::set_urgent`), and a failed reconnect is retried every
//! [`URGENT_RETRY`] instead of on the backoff.
//!
//! **Opening the socket used to hold the session lock** across both of its network round
//! trips, for the one signature in the middle. On a network that drops everything each can
//! hang for minutes (TCP's own connect retries; nothing bounded them), and every call
//! button waits on that lock — a hang-up during "reconnecting…" included. [`subscribe`]
//! takes the lock for the signature alone, and bounds each half — tightly only while a
//! resume needs the socket.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use client_core::{Client, ClientError, Subscription};
use tokio::sync::{watch, Mutex};

use crate::Session;

/// A failed reconnect is retried this soon while a call is being resumed.
const URGENT_RETRY: Duration = Duration::from_secs(2);

/// How long either half of opening the socket may take while a call is being resumed: long
/// enough for a slow relay, an order of magnitude less than TCP gives up on a connect by
/// itself — the next try, two seconds on, is a fresh connection. Through a proxy (Tor),
/// where building a circuit alone can take this long, three times that.
const URGENT_OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// … and otherwise: what 0.1.68 effectively allowed. It bounded neither half itself, so the
/// connect ran until the system gave up on it — Linux and Android send an unanswered SYN
/// six more times, about 127 s, Windows about 21 s — and a reply that never came was waited
/// for without end. On a link that loses most SYNs (2G, EDGE) a short bound would mean the
/// socket never opens at all, where 0.1.68 got there in the end; this keeps the connect's
/// own course, ends the wait that had none, and holds no lock meanwhile. A resume beginning
/// cuts it short (see [`open`]).
const OPEN_TIMEOUT: Duration = Duration::from_secs(130);

/// While an open on that bound has not had its challenge answered, another request for it
/// goes alongside this often (see [`challenge`]).
const FRESH_CHALLENGE_EVERY: Duration = Duration::from_secs(15);
/// At most this many requests for one open's challenge out at once.
const MAX_CHALLENGES: usize = 3;

/// Until when the socket is urgent, `None` when it is not. A watch, so that a loop parked
/// on its socket hears the moment it changes.
fn urgency() -> &'static watch::Sender<Option<tokio::time::Instant>> {
    static URGENT: OnceLock<watch::Sender<Option<tokio::time::Instant>>> = OnceLock::new();
    URGENT.get_or_init(|| watch::channel(None).0)
}

/// A call dropped and is being resumed until `until`: make the delivery socket prove itself
/// now, and keep reconnecting it quickly until then.
pub(crate) fn call_dropped(until: tokio::time::Instant) {
    urgency().send_modify(|u| *u = Some(u.map_or(until, |was| was.max(until))));
    // A loop asleep on its backoff wakes and tries now.
    crate::eng().nudge_network();
}

/// Is a dropped call's resume pending in this session — waiting for its offer, joining its
/// room, or in a room whose peer has not been heard yet?
pub(crate) fn resume_pending(s: &Session) -> bool {
    s.reconnect.is_some()
        || s.resuming.is_some()
        || s.call
            .as_ref()
            .is_some_and(|c| c.unjoined_resume().is_some())
}

/// The socket is urgent only while a resume is pending: once it ends — however: a hang-up,
/// the peer's terminal, the window closing, the vault locking — the socket rests again
/// instead of pinging every 2 s and giving up after 8 s for the rest of the window.
fn settle_unless_pending(s: &Session) {
    if !resume_pending(s) && urgency().send_if_modified(|u| u.take().is_some()) {
        crate::diag!("[delivery] no resume pending: the socket rests again");
    }
}

/// Voice is flowing: if a dropped call was being resumed, it is back.
pub(crate) fn call_resumed() {
    if urgency().send_if_modified(|u| u.take().is_some()) {
        crate::diag!("[call] resumed: voice flowing again");
    }
}

/// Is a call being resumed?
pub(crate) fn urgent() -> bool {
    urgency()
        .borrow()
        .is_some_and(|until| tokio::time::Instant::now() < until)
}

/// A reconnect backoff, cut short while a call is being resumed.
pub(crate) fn backoff(delay: Duration) -> Duration {
    if urgent() {
        delay.min(URGENT_RETRY)
    } else {
        delay
    }
}

/// For a delivery loop: hears when the socket becomes urgent.
pub(crate) fn watch() -> watch::Receiver<Option<tokio::time::Instant>> {
    urgency().subscribe()
}

/// The next frame from the delivery socket, proving the socket while a call is being
/// resumed. Cancel-safe, as `Subscription::next_frame` is: everything it keeps is in `sub`.
pub(crate) async fn next_frame(
    sub: &mut Subscription,
    urgent_rx: &mut watch::Receiver<Option<tokio::time::Instant>>,
    inner: &Arc<Mutex<Session>>,
) -> client_core::Result<Option<String>> {
    loop {
        let until =
            (*urgent_rx.borrow_and_update()).filter(|until| tokio::time::Instant::now() < *until);
        sub.set_urgent(until.is_some());
        tokio::select! {
            frame = sub.next_frame() => {
                match &frame {
                    Err(e) => crate::diag!("[delivery] socket lost: {e}"),
                    Ok(None) => crate::diag!("[delivery] socket closed by the relay"),
                    Ok(Some(_)) => {}
                }
                return frame;
            }
            _ = urgent_rx.changed() => {}
            // (The window closing ends it too, whether or not anything says so.)
            _ = tokio::time::sleep_until(until.unwrap_or_else(tokio::time::Instant::now)),
                if until.is_some() => {}
            // And so does the resume ending any other way: looked at every couple of
            // seconds, never waiting for the session.
            _ = tokio::time::sleep(URGENT_RETRY), if until.is_some() => {
                if let Ok(s) = inner.try_lock() {
                    settle_unless_pending(&s);
                }
            }
        }
    }
}

/// Open the delivery subscription — of `hash`, or the account's own mailbox — with the
/// session lock held only to read the mailbox and to sign. `None`: the vault is locked.
///
/// Says in the log whether it opened, and why not: whether the resume offer could have
/// reached this device is otherwise a guess.
pub(crate) async fn subscribe(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    hash: Option<&str>,
) -> Option<client_core::Result<Subscription>> {
    let opened = open(inner, client, hash).await;
    match &opened {
        Some(Ok(_)) => crate::diag!(
            "[delivery] socket open{}",
            if urgent() { " (urgent)" } else { "" }
        ),
        Some(Err(e)) => crate::diag!("[delivery] socket not opened: {e}"),
        None => {}
    }
    opened
}

/// How long each half of opening the socket may take, as things stand.
fn open_limit(urgent: bool, proxied: bool) -> Duration {
    match (urgent, proxied) {
        (true, false) => URGENT_OPEN_TIMEOUT,
        (true, true) => URGENT_OPEN_TIMEOUT * 3,
        (false, _) => OPEN_TIMEOUT,
    }
}

async fn open(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    hash: Option<&str>,
) -> Option<client_core::Result<Subscription>> {
    let hash = {
        let s = inner.lock().await;
        settle_unless_pending(&s);
        let account = s.account.as_ref()?;
        hash.map_or_else(
            || account.identity_hash().as_str().to_string(),
            str::to_string,
        )
    };
    let urgent_now = urgent();
    let limit = open_limit(urgent_now, client.proxy_active());
    let timed_out = || ClientError::Ws("delivery socket: timed out".into());
    let attempt = async {
        let fresh_every = if urgent_now {
            limit // the urgent loop starts a fresh open every two seconds itself
        } else {
            FRESH_CHALLENGE_EVERY
        };
        let challenge = match challenge(client, &hash, limit, fresh_every).await {
            Ok(challenge) => challenge,
            Err(e) => return Some(Err(e)),
        };
        let signature = {
            let s = inner.lock().await;
            s.account
                .as_ref()?
                .ratchet_ref()
                .sign(&challenge.signing_message())
        };
        Some(
            tokio::time::timeout(limit, client.subscribe_signed(challenge, signature))
                .await
                .unwrap_or_else(|_| Err(timed_out())),
        )
    };
    if urgent_now {
        return attempt.await;
    }
    // A slow open on the ordinary bound gives way the moment a resume needs the socket: the
    // loop starts again at once, on the short one. So does one begun before the platform said
    // the network changed: it may be a connect into the network that is gone, waiting out
    // its 130 s, while the one that is back would answer a fresh connect at once.
    let mut rx = watch();
    let became_urgent = async {
        while rx.changed().await.is_ok() {
            if urgent() {
                return;
            }
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        opened = attempt => opened,
        () = became_urgent => Some(Err(ClientError::Ws(
            "delivery socket: a call is being resumed — opening again".into(),
        ))),
        () = crate::eng().network_changed() => Some(Err(ClientError::Ws(
            "delivery socket: the network changed — opening again".into(),
        ))),
    }
}

/// The first half of opening the socket, bounded by `limit`: the challenge.
///
/// A request for it that has not been answered within `fresh_every` gets another alongside
/// it (up to [`MAX_CHALLENGES`] at once), and the first answer is taken. An open begun while
/// the network was gone otherwise waited out its whole bound after the network came back —
/// over a connection opened into the outage, or behind a SYN backing off towards a minute —
/// and nothing could ring this device meanwhile: 120 s, after a 150 s outage on the 0.1.69
/// rig. The first request still runs its full course, for a link slow enough to need it,
/// and a relay holds every challenge it issues for a mailbox (up to 64, for a minute), so
/// whichever answers first can be signed.
async fn challenge(
    client: &Arc<Client>,
    hash: &str,
    limit: Duration,
    fresh_every: Duration,
) -> client_core::Result<client_core::SocketChallenge> {
    let until = tokio::time::Instant::now() + limit;
    let mut out = tokio::task::JoinSet::new();
    let mut failed = None;
    loop {
        if out.len() < MAX_CHALLENGES {
            let (client, hash) = (client.clone(), hash.to_string());
            out.spawn(async move { client.socket_challenge(&hash).await });
        }
        let next = (tokio::time::Instant::now() + fresh_every).min(until);
        loop {
            tokio::select! {
                done = out.join_next(), if !out.is_empty() => match done {
                    Some(Ok(Ok(challenge))) => return Ok(challenge),
                    Some(Ok(Err(e))) if out.is_empty() => return Err(e),
                    Some(Ok(Err(e))) => failed = Some(e),
                    _ => {}
                },
                () = tokio::time::sleep_until(next) => break,
            }
        }
        if tokio::time::Instant::now() >= until {
            return Err(
                failed.unwrap_or_else(|| ClientError::Ws("delivery socket: timed out".into()))
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Urgent only while a resume is pending — waiting, joining, or in a room whose peer has
    /// not been heard; ended any way at all, the socket rests again.
    #[tokio::test]
    async fn a_resume_is_pending_only_while_it_is() {
        use crate::call::system::tests::a_call;
        let mut s = Session::default();
        assert!(!resume_pending(&s));
        let call = a_call("ring", "old-room");
        s.reconnect = Some(crate::PendingReconnect::of(&call));
        assert!(resume_pending(&s), "waiting for its offer");
        let rc = s.reconnect.take().unwrap();
        crate::begin_resume(&mut s, rc, "new-room");
        assert!(resume_pending(&s), "joining its room");
        let r = s.resuming.take().unwrap();
        let mut resumed = a_call("ring", "new-room");
        resumed.resume_of = Some(r.rc.resume_of());
        s.call = Some(resumed);
        assert!(resume_pending(&s), "in its room, the peer not heard yet");
        s.call
            .as_ref()
            .unwrap()
            .voice
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!resume_pending(&s), "back: voice flowed");
        // A hang-up (or a terminal, a window, a lock) takes the call: nothing pending.
        s.call = None;
        assert!(!resume_pending(&s));
    }

    /// The short bound is for while a resume needs the socket; otherwise what 0.1.68 had
    /// in effect, so a link that loses most connects still gets there.
    #[test]
    fn the_short_open_bound_is_only_for_a_resume() {
        assert_eq!(open_limit(true, false), Duration::from_secs(10));
        assert_eq!(open_limit(true, true), Duration::from_secs(30));
        assert_eq!(open_limit(false, false), Duration::from_secs(130));
        assert_eq!(open_limit(false, true), Duration::from_secs(130));
    }

    /// An ordinary open begun while the network is gone — its request for the challenge
    /// accepted into a black hole — gets its challenge soon after the network is back, not
    /// when its 130 s run out.
    #[tokio::test]
    async fn an_open_begun_in_an_outage_gets_through_soon_after_it() {
        use crate::call::test_relay::{room_recorder, Net};
        let (client, relay) = room_recorder();
        relay.set_net(Net::BlackHole);
        let fresh_every = Duration::from_secs(2);
        let open =
            tokio::spawn(
                async move { challenge(&client, "mailbox", OPEN_TIMEOUT, fresh_every).await },
            );
        tokio::time::sleep(Duration::from_secs(3)).await;
        relay.set_net(Net::Up);
        let back = tokio::time::Instant::now();
        let got = tokio::time::timeout(Duration::from_secs(10), open)
            .await
            .expect("still no challenge 10 s after the network came back");
        assert!(got.unwrap().is_ok());
        assert!(back.elapsed() <= fresh_every + Duration::from_millis(500));
    }
}
