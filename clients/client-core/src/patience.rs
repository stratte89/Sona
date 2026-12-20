//! A relay that answers `429` is saying "later", not "no".
//!
//! The relay meters every client address over fixed one-minute windows (sealed sender: the
//! address is all it can count by), so a refusal is over by the time the window rolls —
//! the relay says when, in `Retry-After`. A message refused there used to surface as "Send
//! failed", and a manual Retry sealed it again under a new id. Chat traffic is now sent
//! **patiently**: the same request (the same sealed envelope, so the relay's id dedup keeps
//! it to one delivery) goes again once the window has opened, for up to [`PATIENCE`].
//! Everything that is not chat (calls, their controls) keeps failing fast — those have
//! deadlines of their own and their own retry machinery.
//!
//! Patient posts to one mailbox go one at a time, in the order they started
//! ([`Client::post_envelope_patient`]): an envelope that waited must not be overtaken by
//! the later traffic of its session, or the receiving ratchet can no longer open it.
//!
//! Two more things here spare the budget for what matters:
//! * **Pressure.** Once a refusal has been seen, [`Client::under_rate_pressure`] stays true
//!   until the relay said it would admit us again, and while any request still waits one
//!   out; ephemeral traffic (typing) stays home meanwhile, so it never takes a slot a
//!   waiting message needs.
//! * **Reuse of a resolve.** A message re-verifies both accounts' KT binding and device
//!   roster before it is sealed (two reads each). In a burst to one contact that was four
//!   reads per message; a resolve is now used again while the log has not moved since it
//!   was made (one read of the signed tree head says so) — see [`Reuse`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use crate::multidevice::{ResolvedDevices, RosterUpdate};
use crate::{Client, ClientError, Envelope, History, Result};

/// The longest one request waits out refusals before its caller is told. The relay's
/// window is a minute, so this is over two of them: a request that still cannot get in
/// has company in the queue that a window will not clear, and its caller should know.
pub const PATIENCE: Duration = Duration::from_secs(150);

/// How long a KT-verified resolve of an account's devices may stand for a read receipt's
/// fan-out without asking the log again ([`Reuse::IfRecent`]).
pub const ROUTE_REUSE: Duration = Duration::from_secs(10);

/// How long after a resolve was made or confirmed a sealing under a shell's lock (which
/// asks nothing) may use it: the gap between the off-lock confirmation and the sealing.
const SEALING_REUSE: Duration = Duration::from_secs(2);

/// When a KT-verified resolve of an account's devices may stand in for asking again.
///
/// A message's resolve must be current: one made before the peer linked a device would seal
/// past that device (the message never reaches it), and one made before a revocation would
/// still seal to the revoked device. Age alone cannot say whether it is current; the log
/// can — every binding, roster epoch, release and revocation is an append, so a log whose
/// signed tree head has the same size and root as when the resolve was made has nothing
/// newer for anyone. One read of the tree head instead of two of the account, and exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reuse {
    /// Only while the log is unchanged since the resolve (a message: one tree-head read).
    IfUnchanged,
    /// One made or confirmed in the last [`ROUTE_REUSE`], without asking (a read receipt:
    /// a just-linked device missing a tick, or a just-revoked one getting one, is harmless).
    IfRecent,
    /// Never: ask the relay.
    Never,
}

/// The log as a resolve was verified against: the size and root of its signed tree head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LogHead {
    size: u64,
    root: String,
}

impl LogHead {
    pub(crate) fn of(sth: &kt_log::SignedTreeHead) -> Self {
        Self {
            size: sth.tree_size,
            root: sth.root_b64.clone(),
        }
    }
}

/// A resolve kept for reuse.
struct Kept {
    /// When it was made, or last confirmed current against the log.
    checked: Instant,
    head: LogHead,
    answer: (ResolvedDevices, RosterUpdate),
}

/// One wait never exceeds the relay's window (a `Retry-After` larger than that is not one
/// this relay would send).
const MAX_ONE_WAIT: Duration = Duration::from_secs(61);
/// Without a `Retry-After` (an older relay): 2 s, doubling, at most 30 s.
const FIRST_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Requests one patient batch has out at once.
const POSTS_IN_FLIGHT: usize = 8;

/// The per-relay state behind the above. Lives in [`Client`], so it dies with it.
pub(crate) struct RateState {
    /// Unix milliseconds until which the relay is refusing us (0 = not known to be).
    pressure_until_ms: AtomicU64,
    /// Requests waiting out a refusal right now (an older relay says no `Retry-After`, so
    /// its refusal has no known end: it lasts while anything still waits).
    waiting: AtomicUsize,
    routes: StdMutex<HashMap<String, Kept>>,
    reuse: StdMutex<Duration>,
    /// One turn per recipient mailbox for patient posts (see [`Client::post_envelope_patient`]).
    mailboxes: StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Replaced by a client for another relay or route ([`Client::retire`]): what still
    /// waits stops trying.
    retired: std::sync::atomic::AtomicBool,
    /// Own-device copies were queued in a history's outbox ([`Client::own_copies_in_order`]).
    queued: tokio::sync::Notify,
}

impl Default for RateState {
    fn default() -> Self {
        Self {
            pressure_until_ms: AtomicU64::new(0),
            waiting: AtomicUsize::new(0),
            routes: StdMutex::new(HashMap::new()),
            reuse: StdMutex::new(ROUTE_REUSE),
            mailboxes: StdMutex::new(HashMap::new()),
            retired: std::sync::atomic::AtomicBool::new(false),
            queued: tokio::sync::Notify::new(),
        }
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The relay's `Retry-After`, in whole seconds (the only form it sends).
fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

impl RateState {
    fn note_refusal(&self, wait: Duration) {
        let until = unix_ms().saturating_add(wait.as_millis() as u64);
        self.pressure_until_ms.fetch_max(until, Ordering::Relaxed);
    }

    pub(crate) fn remember_routes(
        &self,
        username: &str,
        fetched: &(ResolvedDevices, RosterUpdate),
        head: LogHead,
    ) {
        let mut routes = self.routes.lock().unwrap();
        // A slow fetch that finishes last must not replace an answer made at a later head.
        if routes
            .get(username)
            .is_some_and(|kept| kept.head.size > head.size)
        {
            return;
        }
        routes.insert(
            username.to_string(),
            Kept {
                checked: Instant::now(),
                head,
                answer: fetched.clone(),
            },
        );
    }

    /// A kept resolve made or confirmed less than `within` ago.
    fn recent_routes(
        &self,
        username: &str,
        within: Duration,
    ) -> Option<(ResolvedDevices, RosterUpdate)> {
        let routes = self.routes.lock().unwrap();
        routes
            .get(username)
            .filter(|kept| kept.checked.elapsed() < within)
            .map(|kept| kept.answer.clone())
    }

    /// A kept resolve made against the log as `head` shows it now — confirmed current.
    fn routes_at(&self, username: &str, head: &LogHead) -> Option<(ResolvedDevices, RosterUpdate)> {
        let mut routes = self.routes.lock().unwrap();
        let kept = routes.get_mut(username).filter(|kept| &kept.head == head)?;
        kept.checked = Instant::now();
        Some(kept.answer.clone())
    }

    fn has_routes(&self, username: &str) -> bool {
        self.routes.lock().unwrap().contains_key(username)
    }

    fn reuse_window(&self) -> Duration {
        *self.reuse.lock().unwrap()
    }

    /// Wait for `mailbox`'s turn: patient posts to one mailbox go in the order they started.
    async fn mailbox_turn(&self, mailbox: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.mailboxes.lock().unwrap();
            turns.retain(|_, t| Arc::strong_count(t) > 1);
            turns
                .entry(mailbox.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        turn.lock_owned().await
    }

    pub(crate) fn forget_routes(&self, username: Option<&str>) {
        let mut routes = self.routes.lock().unwrap();
        match username {
            Some(u) => {
                routes.remove(u);
            }
            None => routes.clear(),
        }
    }
}

impl Client {
    /// This client was replaced (another relay, another route such as a proxy turned on):
    /// a patient request still waiting gives up before its next try instead of going out
    /// the old way — through a proxy no longer wanted, or around one now wanted.
    pub fn retire(&self) {
        self.rate.retired.store(true, Ordering::Relaxed);
    }

    /// Has the relay refused this client for rate within its current window? Ephemeral
    /// traffic (typing) should not be sent while it has: it would take a slot from a
    /// message waiting for one.
    pub fn under_rate_pressure(&self) -> bool {
        self.rate.waiting.load(Ordering::Relaxed) > 0
            || self.rate.pressure_until_ms.load(Ordering::Relaxed) > unix_ms()
    }

    /// Note a rate refusal answered to a request sent without patience, so ephemeral
    /// traffic holds back all the same.
    pub(crate) fn note_rate_refusal(&self, resp: &reqwest::Response) {
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            self.rate
                .note_refusal(retry_after(resp).unwrap_or(FIRST_BACKOFF).min(MAX_ONE_WAIT));
        }
    }

    /// Run `attempt` until the relay answers it with anything but `429`, waiting what the
    /// relay asks between tries, for up to [`PATIENCE`]. Past that the last answer (a 429)
    /// is returned for the caller to report. Transport errors are returned at once — that
    /// is not the relay saying "later".
    pub(crate) async fn patiently<F, Fut>(&self, mut attempt: F) -> Result<reqwest::Response>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = reqwest::Result<reqwest::Response>>,
    {
        let give_up = Instant::now() + PATIENCE;
        let mut backoff = FIRST_BACKOFF;
        loop {
            if self.rate.retired.load(Ordering::Relaxed) {
                return Err(ClientError::Protocol(
                    "the relay settings changed meanwhile — not sent".into(),
                ));
            }
            let resp = attempt().await?;
            if resp.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Ok(resp);
            }
            let wait = retry_after(&resp)
                .unwrap_or(backoff)
                .clamp(Duration::from_millis(250), MAX_ONE_WAIT);
            self.rate.note_refusal(wait);
            backoff = (backoff * 2).min(MAX_BACKOFF);
            if Instant::now() + wait > give_up {
                return Ok(resp);
            }
            let _waiting = Waiting::new(&self.rate.waiting);
            tokio::time::sleep(wait).await;
        }
    }

    /// [`post_envelope`](Client::post_envelope), waiting out rate refusals: the same
    /// sealed envelope is posted again (the relay treats a repeated id as delivered), so
    /// it reaches its mailbox once. For chat traffic only — see the module docs.
    ///
    /// **One mailbox, one line.** Patient posts to a mailbox go one at a time, in the order
    /// they started. An envelope that waited must not be overtaken by later ones to the same
    /// device: the receiving ratchet keeps only a bounded window of skipped keys (40 per
    /// chain, 5 chains), so a message that arrives after enough later traffic from the same
    /// session — a minute of receipts in a fast chat — could no longer be decrypted. (A
    /// refused envelope that is simply lost leaves a gap, which the ratchet tolerates; one
    /// that arrives late after too much else does not.)
    pub async fn post_envelope_patient(&self, envelope: &Envelope) -> Result<()> {
        let _turn = self.rate.mailbox_turn(envelope.to.as_str()).await;
        crate::sealorder::posting(envelope);
        let url = format!("{}/v1/messages", self.base_url);
        let resp = self
            .patiently(|| self.http.post(&url).json(envelope).send())
            .await?;
        crate::ensure_ok(resp).await
    }

    /// [`post_envelope_patient`](Self::post_envelope_patient) for a batch, concurrently and
    /// bounded like [`post_envelopes_concurrent`](Client::post_envelopes_concurrent). Every
    /// target is attempted; the first error is returned.
    ///
    /// Every envelope asks for its place in its mailbox's line as soon as this is first
    /// polled, in batch order — not when a request slot frees up (as it used to: a copy
    /// beyond the slots joined its line only once an earlier one was done, and a later
    /// message to its device could get ahead of it for as long as the batch waited). A
    /// caller that sealed the batch under its lock and calls this right after releasing it,
    /// awaiting nothing in between, has its envelopes in line in about the order they were
    /// sealed: what can still come between is only what another task seals in that instant
    /// — a reorder of an envelope or two, which the receiving ratchet absorbs.
    pub async fn post_envelopes_patient(&self, envelopes: &[Envelope]) -> Result<()> {
        self.post_envelopes_patient_then(envelopes, &[]).await
    }

    /// Post `first`, then `then` only if every one of `first` got in — each envelope's place
    /// in its mailbox's line asked for at once, in that order (see
    /// [`post_envelopes_patient`](Self::post_envelopes_patient)). A `then` envelope holds
    /// its place while it waits for `first`, and gives it up unposted if any of `first`
    /// failed (a gap its session tolerates; a late arrival it might not). Every `first` is
    /// attempted and the first of their errors is returned; `then` copies are best effort,
    /// like self-sync copies — one that fails after every `first` got in fails nothing.
    ///
    /// `then` is for our own devices' copies of what `first` sends to other accounts: a
    /// `then` holds its line while it waits, and a `first` never waits on anything but its
    /// own line, so no two batches can wait on each other as long as no `then` goes to a
    /// mailbox that a `first` of a batch with `then`s posts to.
    pub async fn post_envelopes_patient_then(
        &self,
        first: &[Envelope],
        then: &[Envelope],
    ) -> Result<()> {
        let slots = tokio::sync::Semaphore::new(POSTS_IN_FLIGHT);
        let (outcome, heard) = tokio::sync::watch::channel(None::<bool>);
        let firsts = async {
            let results = join_in_order(
                first
                    .iter()
                    .map(|e| self.post_in_line(e, &slots, None, None)),
            )
            .await;
            let _ = outcome.send(Some(results.iter().all(Result::is_ok)));
            results
        };
        let thens = join_in_order(
            then.iter()
                .map(|e| self.post_in_line(e, &slots, Some(heard.clone()), None)),
        );
        // Unconstrained: the runtime's per-poll budget must not leave the tail of a large
        // batch out of its lines on the first poll.
        let (firsts, _thens) =
            tokio::task::unconstrained(async { tokio::join!(firsts, thens) }).await;
        firsts.into_iter().collect()
    }

    /// Ask now for the place of each of `envelopes` in its mailbox's line, in order — no
    /// waiting — and hand back the batch, to be posted patiently (each in its turn) by
    /// [`PatientBatch::outcome`]. For a caller that must let go of something before the
    /// posts are done (the durable outbox's one-pass-at-a-time hold) but must not let a later
    /// caller's envelopes get ahead of these.
    ///
    /// An envelope that did not get in because the relay kept refusing it past the patience,
    /// or the connection failed, stops the rest of its mailbox's envelopes in this batch
    /// (they fail unposted, to be posted again after it — not before). Any other answer
    /// does not: an envelope the relay always refuses must not hold its device's queue for
    /// good.
    pub async fn line_up_patient<'a>(&'a self, envelopes: &'a [Envelope]) -> PatientBatch<'a> {
        let mut posting: std::pin::Pin<Box<dyn Future<Output = Vec<Result<()>>> + Send + 'a>> =
            Box::pin(tokio::task::unconstrained(async move {
                let slots = tokio::sync::Semaphore::new(POSTS_IN_FLIGHT);
                let stopped = StdMutex::new(std::collections::HashSet::new());
                join_in_order(
                    envelopes
                        .iter()
                        .map(|e| self.post_in_line(e, &slots, None, Some(&stopped))),
                )
                .await
            }));
        // One poll: every envelope asks for its place (and those whose line is free start).
        let first =
            std::future::poll_fn(|cx| std::task::Poll::Ready(posting.as_mut().poll(cx))).await;
        PatientBatch(match first {
            std::task::Poll::Ready(done) => Batch::Done(done),
            std::task::Poll::Pending => Batch::Posting(posting),
        })
    }

    /// One envelope of a patient batch: its place in its mailbox's line first, then (for a
    /// `then` envelope) the outcome of the batch's first part, then the post — holding one
    /// of `slots` only while a request is out, never across a wait for the relay's window.
    /// With `stopped`, see [`line_up_patient`](Self::line_up_patient).
    async fn post_in_line(
        &self,
        envelope: &Envelope,
        slots: &tokio::sync::Semaphore,
        after: Option<tokio::sync::watch::Receiver<Option<bool>>>,
        stopped: Option<&StdMutex<std::collections::HashSet<String>>>,
    ) -> Result<()> {
        let _turn = self.rate.mailbox_turn(envelope.to.as_str()).await;
        if let Some(mut after) = after {
            let went = match after.wait_for(Option::is_some).await {
                Ok(outcome) => outcome.unwrap_or(false),
                Err(_) => false,
            };
            if !went {
                return Ok(());
            }
        }
        let to = envelope.to.as_str();
        if stopped.is_some_and(|s| s.lock().unwrap().contains(to)) {
            return Err(ClientError::Protocol(
                "not posted: an envelope ahead of it to its device did not get in".into(),
            ));
        }
        crate::sealorder::posting(envelope);
        let url = format!("{}/v1/messages", self.base_url);
        let posted = async {
            let resp = self
                .patiently(|| async {
                    let _slot = slots.acquire().await;
                    self.http.post(&url).json(envelope).send().await
                })
                .await?;
            crate::ensure_ok(resp).await
        }
        .await;
        if let (Err(e), Some(stopped)) = (&posted, stopped) {
            let transport = matches!(e, ClientError::Http(e) if e.status().is_none());
            if transport || e.is_rate_limited() {
                stopped.lock().unwrap().insert(to.to_string());
            }
        }
        posted
    }

    /// Is a patient post to `mailbox` running or waiting? Other posts to it (the durable
    /// outbox's) should stay behind it, for the reason given at
    /// [`post_envelope_patient`](Self::post_envelope_patient).
    pub fn mailbox_busy(&self, mailbox: &str) -> bool {
        self.rate
            .mailboxes
            .lock()
            .unwrap()
            .get(mailbox)
            .is_some_and(|t| Arc::strong_count(t) > 1)
    }

    /// Our own devices' copies of what was just sealed, kept in the order sealed with what the
    /// durable outbox already holds for those devices.
    ///
    /// A message's self-sync copies wait in the outbox for their privacy jitter, and what is
    /// queued there waits for what is ahead of it. A copy sealed to the same device after them
    /// and posted straight to the relay — a read receipt's, a group message's — gets there
    /// first; and while two devices of one account answer each other (read receipts do, both
    /// ways, for every message read), each such copy can turn their session, until the waiting
    /// copy arrives past the receiving ratchet's window and cannot be opened there (see
    /// [`crate::sealorder`]). So a copy whose device has nothing in the outbox and no patient
    /// post running is handed back, to be posted at once; any other joins the outbox behind
    /// what is there, due at `due_at` (0: at once; later: held, as a copy that may go only
    /// once something else got in), and the drain posts it in its turn.
    ///
    /// Call it in the same hold of the account as the sealing, and post what it hands back
    /// before letting go of that hold — or right after, awaiting nothing in between, so its
    /// place in its device's line is taken before anything sealed later asks for one. Returns
    /// (to post now, queued); the caller persists. A shell drains its outbox when
    /// [`own_copies_queued`](Self::own_copies_queued) says something was queued.
    pub fn own_copies_in_order(
        &self,
        history: &mut History,
        own: Vec<Envelope>,
        due_at: u64,
    ) -> (Vec<Envelope>, Vec<Envelope>) {
        let (now, queued): (Vec<_>, Vec<_>) = own.into_iter().partition(|env| {
            let to = env.to.as_str();
            !history.outbox_holds(to) && !self.mailbox_busy(to)
        });
        if !queued.is_empty() {
            history.outbox_push(queued.clone(), due_at);
            self.rate.queued.notify_one();
        }
        (now, queued)
    }

    /// Returns once [`own_copies_in_order`](Self::own_copies_in_order) has queued copies in
    /// an outbox since the last return (at once if it has meanwhile): a shell's cue to drain
    /// it, whichever path sealed them.
    pub async fn own_copies_queued(&self) {
        self.rate.queued.notified().await;
    }

    /// A GET on the KT surface, patient when `patient` (see the module docs).
    pub(crate) async fn kt_get(&self, url: &str, patient: bool) -> Result<reqwest::Response> {
        if patient {
            return self.patiently(|| self.http.get(url).send()).await;
        }
        let resp = self.http.get(url).send().await?;
        self.note_rate_refusal(&resp);
        Ok(resp)
    }

    /// [`fetch_account_devices`](Client::fetch_account_devices) for a sealing under a
    /// shell's lock: a resolve made, or confirmed current against the log, in the last
    /// moment (the off-lock step before the sealing does that — [`warm_routes_patiently`]
    /// (Self::warm_routes_patiently)) is used again instead of two more KT reads; anything
    /// older is fetched afresh, as every sealing used to.
    ///
    /// Why reusing does not weaken what the per-send resolve is for:
    /// * Every resolve is still a fresh, fully verified KT fetch (tree head, inclusion,
    ///   binding validation); a reused one is the same verified answer. It is applied to the
    ///   local pin exactly as a fresh one, so rollback protection is unchanged — a reused
    ///   answer older than the pin is refused, and then fetched fresh.
    /// * A message reuses one only while the log is unchanged since it was made ([`Reuse`]):
    ///   a link, a revocation, a changed binding are appends, so a message never seals past
    ///   a device just linked nor to one just revoked because of the reuse. Read receipts may
    ///   reuse one up to [`ROUTE_REUSE`] old without asking.
    /// * Any fresh fetch (an audit, the Devices screen, a call's warm) replaces the kept
    ///   answer, and anything this client publishes about its own account (a roster epoch,
    ///   a binding) drops every kept answer at once.
    pub async fn fetch_account_devices_reusing(
        &self,
        username: &str,
    ) -> Result<(ResolvedDevices, RosterUpdate)> {
        let within = self.rate.reuse_window().min(SEALING_REUSE);
        if let Some(reused) = self.rate.recent_routes(username, within) {
            return Ok(reused);
        }
        self.fetch_account_devices(username).await
    }

    /// Resolve `usernames` with no lock held, waiting out rate refusals, a kept resolve
    /// confirmed against the log (one tree-head read for all of them) rather than asked for
    /// again — called before a message is sealed, so the sealing (which holds the shell's
    /// session lock) finds its resolves here and makes no request. Best effort: a failure
    /// here leaves the sealing to fetch as it always did.
    pub async fn warm_routes_patiently(&self, usernames: &[String]) {
        let names: Vec<&str> = usernames.iter().map(String::as_str).collect();
        let _ = self
            .resolve_patiently(&names, Reuse::IfUnchanged, true)
            .await;
    }

    /// KT-verified resolves of `usernames` for a caller holding no lock, waiting out rate
    /// refusals, kept ones used again as `reuse` allows (see [`Reuse`]); each new one kept.
    /// With `best_effort`, an account that cannot be resolved is left out instead of failing
    /// the rest. Each answer says whether it was a kept one (the local pin may refuse that,
    /// where a fresh fetch would do).
    pub(crate) async fn resolve_patiently(
        &self,
        usernames: &[&str],
        reuse: Reuse,
        best_effort: bool,
    ) -> Result<Vec<((ResolvedDevices, RosterUpdate), bool)>> {
        type Answer = ((ResolvedDevices, RosterUpdate), bool);
        let mut out: Vec<Option<Answer>> = usernames.iter().map(|_| None).collect();
        let mut fetched_here = vec![false; usernames.len()];
        // A round: one look at the log, every kept answer confirmed against it at once, then
        // what is not kept fetched. A fetch may wait out a refusal for a long while, and what
        // the round confirmed before it is only as current as that look: then another round
        // confirms everything again (the fetched ones are kept by now), and the last round —
        // nothing left to fetch — is quick.
        for _round in 0..3 {
            let started = Instant::now();
            let head = match reuse {
                Reuse::IfUnchanged if usernames.iter().any(|u| self.rate.has_routes(u)) => {
                    match self.current_log_head(true).await {
                        Ok(head) => Some(head),
                        Err(e) if !best_effort => return Err(e),
                        Err(_) => None,
                    }
                }
                _ => None,
            };
            for (i, username) in usernames.iter().enumerate() {
                let kept = match (reuse, &head) {
                    (Reuse::IfUnchanged, Some(head)) => self.rate.routes_at(username, head),
                    (Reuse::IfRecent, _) => {
                        self.rate.recent_routes(username, self.rate.reuse_window())
                    }
                    _ => None,
                };
                out[i] = kept.map(|kept| (kept, !fetched_here[i]));
            }
            let mut fetched_any = false;
            for (i, username) in usernames.iter().enumerate() {
                if out[i].is_some() {
                    continue;
                }
                fetched_any = true;
                match self.fetch_account_devices_headed(username, true).await {
                    Ok((fetched, head)) => {
                        self.rate.remember_routes(username, &fetched, head);
                        fetched_here[i] = true;
                        out[i] = Some((fetched, false));
                    }
                    Err(e) if !best_effort => return Err(e),
                    Err(_) => {}
                }
            }
            if reuse != Reuse::IfUnchanged || !fetched_any || started.elapsed() < SEALING_REUSE {
                break;
            }
        }
        Ok(out.into_iter().flatten().collect())
    }

    /// The log's signed tree head as the relay shows it now, verified against the pinned
    /// key; `patient` waits out rate refusals.
    async fn current_log_head(&self, patient: bool) -> Result<LogHead> {
        let resp = self
            .kt_get(&format!("{}/v1/kt/sth", self.base_url), patient)
            .await?;
        let sth: kt_log::SignedTreeHead = resp.error_for_status()?.json().await?;
        if !crate::verify_sth_b64(&self.pinned_kt_key, &sth) {
            return Err(ClientError::KtVerification(
                crypto_core::kt::KtCheck::BadTreeHead,
            ));
        }
        Ok(LogHead::of(&sth))
    }

    /// Set how long a kept resolve stands without asking (tests; [`ROUTE_REUSE`] otherwise;
    /// a sealing's reuse is the shorter of this and a moment).
    pub fn set_route_reuse(&self, reuse: Duration) {
        *self.rate.reuse.lock().unwrap() = reuse;
    }

    /// Keep `answer` as a resolve of `username` made just now, as a verified fetch keeps one.
    /// For a shell's tests only: their stand-in relay has no log to verify against.
    #[cfg(feature = "test-hooks")]
    pub fn keep_resolve_for_tests(&self, username: &str, answer: (ResolvedDevices, RosterUpdate)) {
        let head = LogHead {
            size: 0,
            root: String::new(),
        };
        self.rate.remember_routes(username, &answer, head);
    }

    /// Drop the reusable resolves: this client changed something about an account (its
    /// own roster or binding), so nothing resolved before may stand in for a fresh fetch.
    pub(crate) fn forget_reused_routes(&self) {
        self.rate.forget_routes(None);
    }

    /// Drop one account's reusable resolve (its reuse was refused by the local pin).
    pub(crate) fn forget_reused_route(&self, username: &str) {
        self.rate.forget_routes(Some(username));
    }
}

/// Drive `futures` together, polling every one still pending on every wake, in order — so
/// on the first poll each asks for its place in its line before the next does, however
/// many there are (a general-purpose join may poll only some of a large set at first).
async fn join_in_order<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut futures: Vec<std::pin::Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut done: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(move |cx| {
        let mut pending = false;
        for (future, out) in futures.iter_mut().zip(done.iter_mut()) {
            if out.is_none() {
                match future.as_mut().poll(cx) {
                    std::task::Poll::Ready(value) => *out = Some(value),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            return std::task::Poll::Pending;
        }
        std::task::Poll::Ready(done.iter_mut().filter_map(Option::take).collect())
    })
    .await
}

/// A batch whose places in the mailboxes' lines are taken ([`Client::line_up_patient`]).
pub struct PatientBatch<'a>(Batch<'a>);

enum Batch<'a> {
    Done(Vec<Result<()>>),
    Posting(std::pin::Pin<Box<dyn Future<Output = Vec<Result<()>>> + Send + 'a>>),
}

impl PatientBatch<'_> {
    /// Post the batch (patiently, each in its turn): the outcome of each envelope, in order.
    pub async fn outcome(self) -> Vec<Result<()>> {
        match self.0 {
            Batch::Done(done) => done,
            Batch::Posting(posting) => posting.await,
        }
    }
}

/// Counts a request waiting out a refusal for as long as it lives (also when the waiting
/// future is dropped).
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl ClientError {
    /// The relay refused for rate (after any patience was spent).
    pub fn is_rate_limited(&self) -> bool {
        match self {
            ClientError::Status(429) => true,
            ClientError::Http(e) => e.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(byte: u8, id: &str) -> Envelope {
        Envelope {
            to: protocol_types::IdentityHash::from_hex(&format!("{byte:02x}").repeat(32)).unwrap(),
            ciphertext: String::new(),
            kind: protocol_types::PayloadKind::Message,
            msg_id: id.into(),
            expires_at: None,
            wake: protocol_types::WakeClass::None,
            raw_identifier: None,
        }
    }

    /// A copy to a device the outbox holds something for is queued behind it (and the shell
    /// told to drain); one to a device with nothing queued goes at once.
    #[tokio::test]
    async fn own_copies_queue_behind_what_the_outbox_holds_for_their_device() {
        let client = Client::new("http://127.0.0.1:9", "ws://127.0.0.1:9/v1/ws", "");
        let mut history = History::new();
        history.outbox_push(vec![to(0xc1, "waiting")], u64::MAX);
        let (now, queued) =
            client.own_copies_in_order(&mut history, vec![to(0xc1, "behind"), to(0xc2, "free")], 0);
        assert_eq!(
            now.iter().map(|e| e.msg_id.as_str()).collect::<Vec<_>>(),
            ["free"]
        );
        assert_eq!(
            queued.iter().map(|e| e.msg_id.as_str()).collect::<Vec<_>>(),
            ["behind"]
        );
        assert!(
            history.outbox_due_in_order(1).is_empty(),
            "behind what waits"
        );
        tokio::time::timeout(Duration::from_secs(1), client.own_copies_queued())
            .await
            .expect("told to drain");
        let (now, _) = client.own_copies_in_order(&mut history, vec![to(0xc2, "free2")], 0);
        assert_eq!(now.len(), 1);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), client.own_copies_queued())
                .await
                .is_err(),
            "nothing queued, nothing to drain"
        );
    }
}
