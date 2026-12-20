//! Blind call relay: pairs two WebSockets by a random room id and forwards opaque
//! binary frames between them. This is the media path for voice calls.
//!
//! What the server can and cannot see, by construction:
//!
//! * **No identities.** Joining takes only the 128-bit random `call_id` — a capability
//!   token that travels exclusively inside the two parties' Double-Ratchet session
//!   (`CallOfferV2`). The relay never learns *who* is in a call, and cannot join a call to
//!   the mailboxes involved. (An authenticated join would tie both identity hashes to
//!   one room — strictly worse metadata.)
//! * **No content.** Frames are XChaCha20-Poly1305 ciphertext under a per-call key the
//!   server never sees; a man-in-the-middle relay can drop frames but not read or forge
//!   them (the AEAD covers a strictly-increasing sequence number).
//! * **No patterns.** Voice frames are constant-size at a constant cadence (CBR Opus
//!   plus padding, silence included), so timing/size analysis yields "a call is
//!   happening" and nothing else — which the relay necessarily knows anyway. Video and
//!   screen-share cells (media v2) are padded to a 1 KiB grid by the clients but are
//!   inherently bursty; the relay additionally learns "call with video-ish bandwidth",
//!   still never content or identities.
//!
//! Abuse bounds: room ids must be 32 hex chars; at most two members; oversized frames
//! (> [`MAX_FRAME_BYTES`]) close the connection; each member gets a byte-rate budget
//! ([`RATE_BYTES_PER_SEC`]) so the blind relay cannot be repurposed as a free bulk
//! pipe; joins are rate-limited alongside the other endpoints; stale rooms are
//! garbage-collected lazily on join.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::state::{now, AppState};

/// Is call-room logging switched on? (`CALL_LOG=1`)
///
/// Opt-in for the same reason `WAKE_LOG` is: a blind relay has no business keeping a record
/// of who called when by default, and room ids are the capability tokens that pair two
/// parties. Off, this costs a `OnceLock` read per join and writes nothing.
pub(crate) fn call_log_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("CALL_LOG").is_ok_and(|v| v != "0" && !v.is_empty()))
}

/// How much of a room id may appear in a log line.
///
/// Enough to follow one call across a few lines during a debugging session, far too little to
/// reconstruct the 128-bit capability it comes from — and the room id is the only thing here
/// that could pair two parties.
/// Boundary-safe on purpose (SP-17): this is called on the **raw path parameter**,
/// before `valid_call_id` has had a chance to reject it (see `handle_call_socket`), so
/// the input is arbitrary attacker-supplied UTF-8. A byte slice at index 8 panics on
/// anything multibyte — `"€€€"` is 9 bytes and index 8 lands mid-character — which is a
/// remote panic in exactly the mode an operator turns on to debug a live incident.
/// Taking 8 *characters* cannot land off a boundary.
pub(crate) fn room_tag(call_id: &str) -> String {
    call_id.chars().take(8).collect()
}

/// Hard cap per media frame: the largest media-v2 wire cell,
/// `track(1) || seq(8) || ciphertext(16 KiB plaintext + 16 tag)` (see the client's
/// `media` module — the two constants must agree). Anything bigger is a protocol
/// violation, not a codec setting.
pub const MAX_FRAME_BYTES: usize = 1 + 8 + 16 * 1024 + 16;
/// Media protocol level advertised in the `joined` message. Clients enable video-size
/// frames only when the relay says `media >= 2` (an old relay would close on them).
///
/// `3`: reliable groups reach every member in the order their sender sent them (see
/// `quic::QuicMemberTx::send_cells_stream`). A client told so may send one frame as
/// several small groups — which lets its peer see, and acknowledge, a large frame
/// arriving piece by piece instead of all at once at the end. A relay that says `2`
/// makes no such promise about order, and has to be sent each frame as one group.
pub const MEDIA_LEVEL: u8 = 3;
/// Sustained per-member byte-rate budget (token bucket): 1 MiB/s comfortably covers
/// voice + camera + screen + screen audio (~0.5 MiB/s once cell padding is counted,
/// with the screen encoder at its 3 Mb/s ceiling) while capping bulk abuse.
pub const RATE_BYTES_PER_SEC: u64 = 1024 * 1024;
/// Token-bucket burst allowance (keyframes + fragmented cells arrive in clumps).
pub const RATE_BURST_BYTES: u64 = 4 * 1024 * 1024;
/// A room with one member older than this is a call nobody answered — reap it. Reaped by
/// age alone (see [`CallRooms::gc`]): a client that merely holds a half-open room's socket
/// open can no longer pin a slot past this window (M-4). Longer than any real ring.
const LONELY_ROOM_TTL_SECS: u64 = 120;
/// Absolute room lifetime backstop (a stuck pair of sockets can't pin memory forever).
const MAX_ROOM_AGE_SECS: u64 = 6 * 3600;
/// Default cap on total concurrent rooms; override with the `MAX_ROOMS` env var
/// (`Config::max_rooms`). Small by default, so the reaping policy matters (M-4).
pub const DEFAULT_MAX_ROOMS: usize = 1024;

// Datagram-vs-stream policy is shared with the clients (protocol-types::quicwire).
pub use protocol_types::quicwire::lossy_ok;

/// Member ids distinguish the two anonymous sockets in a room (nothing else does —
/// that's the point). Process-wide counter; ids are never reused.
static NEXT_MEMBER_ID: AtomicU64 = AtomicU64::new(1);

/// How a member's leg reaches it: the WebSocket writer queue, or a QUIC connection
/// (media goes straight on the connection; room-control lines go through the control
/// stream's writer queue).
#[derive(Clone)]
pub enum MemberTx {
    Ws(UnboundedSender<Message>),
    Quic(crate::quic::QuicMemberTx),
}

/// Most that may wait to be written toward one member, bytes.
///
/// Forwarding is a queue per member, and a queue with no bound is whatever its slowest
/// reader makes it: a member that stops reading — a dead link, or a client written to do
/// exactly that — had everything its peer sent held for it in this process's memory for
/// as long as the room lived, at up to the peer's whole byte budget every second. Eight
/// megabytes is a minute of the most a call legitimately sends and many seconds beyond
/// any backlog a live receiver would still want; past it, what arrives for that member
/// is dropped. (Its sender is told nothing: this is a room for two, and the member who
/// cannot keep up finds out from the gaps.)
pub const FORWARD_QUEUE_MAX: usize = 8 * 1024 * 1024;

/// One anonymous room member, over either transport.
#[derive(Clone)]
pub struct Member {
    pub id: u64,
    pub tx: MemberTx,
    /// Bytes queued toward this member and not yet written. Added to here, subtracted
    /// by whichever task does the writing.
    queued: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Member {
    pub fn new(tx: MemberTx) -> Member {
        Member::with_queue(tx, Default::default())
    }

    /// As [`Member::new`], sharing the queue counter with the task that drains it.
    pub fn with_queue(
        tx: MemberTx,
        queued: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Member {
        Member {
            id: NEXT_MEMBER_ID.fetch_add(1, Ordering::Relaxed),
            tx,
            queued,
        }
    }

    /// The counter of bytes queued toward this member, for the task that writes them.
    pub fn queue(&self) -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
        self.queued.clone()
    }

    /// Account for `bytes` about to be queued; `false` if the member is too far behind
    /// to be given any more (see [`FORWARD_QUEUE_MAX`]).
    fn admit(&self, bytes: usize) -> bool {
        if self.queued.load(Ordering::Relaxed) + bytes > FORWARD_QUEUE_MAX {
            return false;
        }
        self.queued.fetch_add(bytes, Ordering::Relaxed);
        true
    }

    fn closed(&self) -> bool {
        match &self.tx {
            MemberTx::Ws(tx) => tx.is_closed(),
            MemberTx::Quic(q) => q.closed(),
        }
    }

    /// Room-control notice (`joined` / `peer_joined` / `peer_left`): WS text frame or a
    /// line on the QUIC control stream. Reliable on both transports.
    pub fn send_text(&self, s: &str) {
        match &self.tx {
            MemberTx::Ws(tx) => {
                let _ = tx.send(Message::Text(s.to_string().into()));
            }
            MemberTx::Quic(q) => q.send_text(s),
        }
    }

    /// Forward one media frame that arrived as a standalone unit (WS binary or QUIC
    /// datagram). Toward QUIC, loss-tolerant frames go as datagrams and the rest get a
    /// small reliable stream.
    pub fn forward_frame(&self, frame: Vec<u8>) {
        match &self.tx {
            MemberTx::Ws(tx) => {
                if self.admit(frame.len()) {
                    let _ = tx.send(Message::Binary(frame.into()));
                }
            }
            MemberTx::Quic(q) => {
                if lossy_ok(&frame) {
                    q.send_datagram(frame); // never queued here: sent or dropped
                } else {
                    let framed = crate::quic::frame_cells(&[frame]);
                    if self.admit(framed.len()) {
                        q.send_cells_stream(framed);
                    }
                }
            }
        }
    }

    /// Forward a group of cells that arrived together on one reliable QUIC stream
    /// (one encoded video frame's fragments, or a control cell). Toward WS each cell
    /// becomes its own binary frame; toward QUIC the grouping is preserved.
    pub fn forward_cells(&self, cells: Vec<Vec<u8>>) {
        match &self.tx {
            MemberTx::Ws(tx) => {
                // All of a group or none of it: half a frame is no use to anyone.
                if self.admit(cells.iter().map(Vec::len).sum()) {
                    for cell in cells {
                        let _ = tx.send(Message::Binary(cell.into()));
                    }
                }
            }
            MemberTx::Quic(q) => {
                let framed = crate::quic::frame_cells(&cells);
                if self.admit(framed.len()) {
                    q.send_cells_stream(framed);
                }
            }
        }
    }

    /// Ask the transport to shut down (peer hung up and the room dissolved).
    pub fn close(&self) {
        match &self.tx {
            MemberTx::Ws(tx) => {
                let _ = tx.send(Message::Close(None));
            }
            MemberTx::Quic(q) => q.close(),
        }
    }
}

/// One live call room: up to two anonymous members.
#[derive(Default)]
pub struct CallRoom {
    pub created_at: u64,
    members: Vec<Member>,
}

/// All rooms, keyed by call id. Lives in its own mutex (media frames every 20 ms must
/// not contend with the message-store lock).
#[derive(Default)]
pub struct CallRooms {
    rooms: HashMap<String, CallRoom>,
    /// Which pseudonymized client CREATED each live room, and how many each currently
    /// holds (SP-11). `MAX_ROOMS` alone was a global counter one actor could exhaust:
    /// ~2048 paired sockets, held so the rooms survive the lonely reap, cost about 35
    /// IP-minutes at 60 joins/min — and every call on the relay is then refused for up
    /// to `MAX_ROOM_AGE_SECS`, six hours. Charging creation to the creating client caps
    /// how much of the shared pool one address can claim.
    room_owner: HashMap<String, String>,
    owned: HashMap<String, usize>,
}

impl CallRooms {
    /// GC: drop abandoned single-member rooms and anything past the age backstop. A
    /// lonely (half-open) room is reaped purely on **age** — not gated on the member
    /// socket being closed — so holding a connection open cannot pin a slot past
    /// [`LONELY_ROOM_TTL_SECS`] (M-4). Called lazily on every join and by the reaper.
    pub fn gc(&mut self, t: u64) {
        let owner = &mut self.room_owner;
        let owned = &mut self.owned;
        self.rooms.retain(|id, r| {
            let lonely_expired =
                r.members.len() < 2 && t.saturating_sub(r.created_at) > LONELY_ROOM_TTL_SECS;
            let too_old = t.saturating_sub(r.created_at) > MAX_ROOM_AGE_SECS;
            let keep = !(lonely_expired || too_old);
            if !keep {
                // Its members' sockets stay open and hear nothing more: say so, as a member
                // leaving does (`CALL_LOG`).
                if call_log_enabled() && !r.members.is_empty() {
                    eprintln!(
                        "[room] {} reaped with {} member(s) still in it ({})",
                        room_tag(id),
                        r.members.len(),
                        if too_old {
                            "past its age limit"
                        } else {
                            "nobody joined it in time"
                        }
                    );
                }
                release_room(owner, owned, id);
            }
            keep
        });
    }

    /// Rooms this client currently holds. Test/diagnostic accessor.
    pub fn owned_by(&self, client: &str) -> usize {
        self.owned.get(client).copied().unwrap_or(0)
    }
}

/// Give a reaped room's slot back to whoever created it.
fn release_room(
    owner: &mut HashMap<String, String>,
    owned: &mut HashMap<String, usize>,
    call_id: &str,
) {
    if let Some(client) = owner.remove(call_id) {
        if let Some(n) = owned.get_mut(&client) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                owned.remove(&client);
            }
        }
    }
}

/// Join a room over either transport: enforce caps, notify the earlier member, send
/// the `joined` message to the newcomer. Returns the member id, or `None` when the
/// join is refused (relay full / room full).
pub fn join_room(state: &AppState, call_id: &str, member: Member, client: &str) -> Option<u64> {
    let mut calls = state.lock_calls();
    let t = now();
    calls.gc(t);
    let is_new = !calls.rooms.contains_key(call_id);
    if calls.rooms.len() >= state.config.max_rooms && is_new {
        if call_log_enabled() {
            eprintln!(
                "[room] {} join REFUSED: relay at max_rooms",
                room_tag(call_id)
            );
        }
        return None; // relay full — caller retries or gives up
    }
    // Per-client share of the shared room pool (SP-11). Charged on CREATION only —
    // joining a room someone else opened is the second leg of a real call and must never
    // be refused for a quota the caller does not control.
    if is_new {
        let held = calls.owned.get(client).copied().unwrap_or(0);
        if held >= state.config.max_rooms_per_client {
            if call_log_enabled() {
                eprintln!(
                    "[room] {} create REFUSED: client at its room quota",
                    room_tag(call_id)
                );
            }
            return None;
        }
        calls
            .room_owner
            .insert(call_id.to_string(), client.to_string());
        *calls.owned.entry(client.to_string()).or_insert(0) += 1;
    }
    let room = calls
        .rooms
        .entry(call_id.to_string())
        .or_insert_with(|| CallRoom {
            created_at: t,
            members: Vec::new(),
        });
    let before = room.members.len();
    room.members.retain(|m| !m.closed());
    // The pruning above is the suspect in a call that connects and never gets audio: a member
    // that reads as closed is dropped, and then the newcomer is told the count **after** the
    // prune — so it is told it is alone — while the pruned peer, already in, is never sent a
    // `peer_joined` because there is nobody in the list to notify. Both ends then sit in the
    // same room believing the other is not there. Reported repeatedly 2026-08-01; this is what
    // makes it visible from the relay's side rather than inferred from the client's.
    if call_log_enabled() && before != room.members.len() {
        eprintln!(
            "[room] {} pruned {} closed member(s) on join ({} -> {})",
            room_tag(call_id),
            before - room.members.len(),
            before,
            room.members.len()
        );
    }
    if room.members.len() >= 2 {
        if call_log_enabled() {
            eprintln!("[room] {} join REFUSED: already full", room_tag(call_id));
        }
        return None; // full: the two legitimate parties are already here
    }
    if call_log_enabled() {
        eprintln!(
            "[room] {} join: telling {} existing member(s), newcomer sees peers={}",
            room_tag(call_id),
            room.members.len(),
            room.members.len() + 1
        );
    }
    for m in &room.members {
        m.send_text(r#"{"type":"peer_joined"}"#);
    }
    let joined = format!(
        r#"{{"type":"joined","peers":{},"media":{}}}"#,
        room.members.len() + 1,
        MEDIA_LEVEL
    );
    member.send_text(&joined);
    let id = member.id;
    room.members.push(member);
    Some(id)
}

/// Find the *other* member of a room (the forward target).
pub fn peer_of(state: &AppState, call_id: &str, my_id: u64) -> Option<Member> {
    let calls = state.lock_calls();
    calls
        .rooms
        .get(call_id)
        .and_then(|room| room.members.iter().find(|m| m.id != my_id).cloned())
}

/// Leave: dissolve the room and tell the peer (a call ends when either side hangs up
/// or drops; there is no rejoin — a new call mints a new id + key).
pub fn leave_room(state: &AppState, call_id: &str, my_id: u64) {
    let peer = {
        let mut calls = state.lock_calls();
        let peer = calls
            .rooms
            .get(call_id)
            .and_then(|room| room.members.iter().find(|m| m.id != my_id).cloned());
        calls.rooms.remove(call_id);
        // Give the creating client its room slot back (SP-11) — otherwise the quota
        // leaks on every normal hang-up and legitimate callers run out.
        let CallRooms {
            room_owner, owned, ..
        } = &mut *calls;
        release_room(room_owner, owned, call_id);
        peer
    };
    // The other side of the join line: a room dissolving early is what would leave the next
    // joiner alone, so the two together say whether the peer left before or after it arrived.
    if call_log_enabled() {
        eprintln!(
            "[room] {} dissolved by a member leaving (peer present: {})",
            room_tag(call_id),
            peer.is_some()
        );
    }
    if let Some(peer) = peer {
        peer.send_text(r#"{"type":"peer_left"}"#);
        peer.close();
    }
}

/// Per-connection byte-rate budget (token bucket), shared by the WS and QUIC legs.
pub struct RateBudget {
    budget: i64,
    last_refill: tokio::time::Instant,
}

impl Default for RateBudget {
    fn default() -> Self {
        RateBudget {
            budget: RATE_BURST_BYTES as i64,
            last_refill: tokio::time::Instant::now(),
        }
    }
}

impl RateBudget {
    /// Spend `n` bytes; `false` = over budget (drop the connection).
    pub fn spend(&mut self, n: usize) -> bool {
        let t = tokio::time::Instant::now();
        let refill =
            (t.duration_since(self.last_refill).as_secs_f64() * RATE_BYTES_PER_SEC as f64) as i64;
        self.last_refill = t;
        self.budget = (self.budget + refill).min(RATE_BURST_BYTES as i64) - n as i64;
        self.budget >= 0
    }
}

/// The instants of one member's WebSocket that say how it ended (`CALL_LOG`): milliseconds
/// since it joined, plus one, so that zero is "never". Shared by its reader and its writer.
struct LegWatch {
    opened: std::time::Instant,
    in_at: AtomicU64,
    out_at: AtomicU64,
    /// A write that has started and not finished: since when.
    out_since: AtomicU64,
    pinged_at: AtomicU64,
    ponged_at: AtomicU64,
    frames_in: AtomicU64,
    frames_out: AtomicU64,
}

impl LegWatch {
    fn new() -> LegWatch {
        LegWatch {
            opened: std::time::Instant::now(),
            in_at: AtomicU64::new(0),
            out_at: AtomicU64::new(0),
            out_since: AtomicU64::new(0),
            pinged_at: AtomicU64::new(0),
            ponged_at: AtomicU64::new(0),
            frames_in: AtomicU64::new(0),
            frames_out: AtomicU64::new(0),
        }
    }

    fn stamp(&self) -> u64 {
        self.opened.elapsed().as_millis() as u64 + 1
    }

    fn received(&self) {
        self.in_at.store(self.stamp(), Ordering::Relaxed);
        self.frames_in.fetch_add(1, Ordering::Relaxed);
    }

    fn ponged(&self) {
        self.ponged_at.store(self.stamp(), Ordering::Relaxed);
    }

    fn pinged(&self) {
        self.pinged_at.store(self.stamp(), Ordering::Relaxed);
    }

    fn writing(&self) {
        self.out_since.store(self.stamp(), Ordering::Relaxed);
    }

    fn wrote(&self, ok: bool) {
        self.out_since.store(0, Ordering::Relaxed);
        if ok {
            self.out_at.store(self.stamp(), Ordering::Relaxed);
            self.frames_out.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Where the socket stood: what it last read and wrote, whether a write is stuck,
    /// whether our ping is unanswered, how much waits for it.
    fn account(&self, queued: usize) -> String {
        let now = self.stamp();
        let ago = |at: u64| match at {
            0 => "never".to_string(),
            at => format!("{} ms ago", now.saturating_sub(at)),
        };
        let waiting = match self.out_since.load(Ordering::Relaxed) {
            0 => "none".to_string(),
            at => format!("{} ms", now.saturating_sub(at)),
        };
        let pinged = self.pinged_at.load(Ordering::Relaxed);
        let ponged = self.ponged_at.load(Ordering::Relaxed);
        let ping = match pinged {
            0 => "not pinged yet".to_string(),
            at if ponged < at => format!("our ping unanswered for {} ms", now.saturating_sub(at)),
            _ => format!("our last ping answered {}", ago(ponged)),
        };
        format!(
            "up {:.1} s; last frame in {}, last write out {} (a write waiting: {waiting}); {ping}; \
             {} in, {} out, {} kB queued toward it",
            now.saturating_sub(1) as f64 / 1000.0,
            ago(self.in_at.load(Ordering::Relaxed)),
            ago(self.out_at.load(Ordering::Relaxed)),
            self.frames_in.load(Ordering::Relaxed),
            self.frames_out.load(Ordering::Relaxed),
            queued / 1024,
        )
    }
}

/// `HH:MM:SS.mmm` UTC — enough to line the relay's log up with a client's.
fn clock(t: std::time::SystemTime) -> String {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let s = d.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_millis()
    )
}

/// A syntactically valid call id: exactly 32 lowercase hex chars (128 bits).
pub(crate) fn valid_call_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Drive one member's WebSocket: join the room, forward its binary frames to the peer,
/// relay join/leave notices, tear down on close. (The QUIC twin lives in
/// [`crate::quic`]; both share the room/join/leave/budget logic above.)
pub async fn handle_call_socket(
    socket: WebSocket,
    state: AppState,
    call_id: String,
    client: String,
) {
    // Both refusals below drop a socket that has **already upgraded**, so the client's
    // `join_call` has returned Ok and it believes it is in the room. It then waits for a peer
    // who, from the relay's side, is sharing a room with nobody. That is the fault the
    // 2026-08-01 round chased for hours: the caller logged "room joined" and the relay logged
    // no join at all for that room, and neither end could see the other's half of it.
    if !valid_call_id(&call_id) {
        if call_log_enabled() {
            eprintln!(
                "[room] {} REFUSED after upgrade: malformed call id — the client believes it \
                 joined",
                room_tag(&call_id)
            );
        }
        return;
    }
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = unbounded_channel::<Message>();
    let member = Member::new(MemberTx::Ws(tx));
    let queued = member.queue();
    let queued_now = queued.clone();
    let watch = std::sync::Arc::new(LegWatch::new());

    // ── Join ──
    let Some(my_id) = join_room(&state, &call_id, member, &client) else {
        if call_log_enabled() {
            eprintln!(
                "[room] {} REFUSED after upgrade: join_room declined — the client believes it \
                 joined",
                room_tag(&call_id)
            );
        }
        return;
    };

    // ── Pump outbound (peer → this member), with a keepalive ping. ──
    let out = watch.clone();
    let tag = room_tag(&call_id);
    let forward = tokio::spawn(async move {
        let mut ping = tokio::time::interval(std::time::Duration::from_secs(30));
        ping.tick().await;
        let ended = loop {
            tokio::select! {
                frame = rx.recv() => match frame {
                    Some(frame) => {
                        // Media is counted against the member's queue on the way in
                        // (see `Member::admit`), and off it here on the way out.
                        let media = match &frame {
                            Message::Binary(b) => b.len(),
                            _ => 0,
                        };
                        out.writing();
                        let sent = sink.send(frame).await;
                        out.wrote(sent.is_ok());
                        queued.fetch_sub(media.min(queued.load(Ordering::Relaxed)), Ordering::Relaxed);
                        if let Err(e) = sent {
                            break format!("writing to it failed: {e}");
                        }
                    }
                    // The room let it go (its peer left): not news.
                    None => return,
                },
                _ = ping.tick() => {
                    out.pinged();
                    out.writing();
                    let sent = sink.send(Message::Ping(Vec::new().into())).await;
                    out.wrote(sent.is_ok());
                    if let Err(e) = sent {
                        break format!("writing a ping to it failed: {e}");
                    }
                }
            }
        };
        // The reader carries on (it is what leaves the room); this end of it is said here,
        // where the reason is known.
        if call_log_enabled() {
            eprintln!(
                "[room] {tag} member {my_id} (ws): its writer stopped at {}: {ended} — {}",
                clock(std::time::SystemTime::now()),
                out.account(queued.load(Ordering::Relaxed))
            );
        }
    });

    // ── Inbound: opaque binary frames go to the other member, nothing is stored. ──
    // Byte-rate budget: refilled continuously, spent per frame. Overspending closes
    // the connection (legitimate clients sit far below the sustained rate).
    let mut budget = RateBudget::default();
    let ended = loop {
        let msg = match stream.next().await {
            None => break "the connection ended without a Close frame".to_string(),
            Some(Err(e)) => break format!("reading failed: {e}"),
            Some(Ok(msg)) => msg,
        };
        watch.received();
        match msg {
            Message::Binary(b) => {
                if b.len() > MAX_FRAME_BYTES {
                    // protocol violation — drop the connection
                    break format!("a {} byte frame, over the cap", b.len());
                }
                if !budget.spend(b.len()) {
                    // over the media budget — this is not a bulk pipe
                    break "over its byte-rate budget".to_string();
                }
                if let Some(peer) = peer_of(&state, &call_id, my_id) {
                    peer.forward_frame(b.to_vec());
                }
            }
            Message::Close(frame) => {
                break match frame {
                    Some(f) => format!("it closed (Close frame, code {})", f.code),
                    None => "it closed (Close frame, no code)".to_string(),
                }
            }
            Message::Pong(_) => watch.ponged(),
            _ => {} // text/pings from clients carry nothing here
        }
    };

    // ── Leave: notify the peer and dissolve the room. ──
    forward.abort();
    // Which end let go, and how: the one line that tells a member's own close from the path
    // dying under it and from this relay's limits (`CALL_LOG` only, as the room's other lines).
    if call_log_enabled() {
        eprintln!(
            "[room] {} member {my_id} (ws) gone at {}: {ended} — {}",
            room_tag(&call_id),
            clock(std::time::SystemTime::now()),
            watch.account(queued_now.load(Ordering::Relaxed))
        );
    }
    leave_room(&state, &call_id, my_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A member that stops reading must not be able to make the relay hold everything
    /// its peer sends, for as long as the room lives.
    #[test]
    fn a_member_that_stops_reading_is_given_only_so_much() {
        let (tx, mut rx) = unbounded_channel::<Message>();
        let member = Member::new(MemberTx::Ws(tx));
        // Twice the bound, in full-size cells, at a member whose writer never runs.
        let cell = vec![0x02u8; MAX_FRAME_BYTES];
        for _ in 0..(2 * FORWARD_QUEUE_MAX / cell.len()) {
            member.forward_frame(cell.clone());
        }
        let mut held = 0usize;
        while let Ok(Message::Binary(b)) = rx.try_recv() {
            held += b.len();
        }
        assert!(
            held <= FORWARD_QUEUE_MAX,
            "{held} bytes queued for a stalled member"
        );
        assert!(
            held > FORWARD_QUEUE_MAX - 2 * cell.len(),
            "refused far short of the bound"
        );
        // Once its writer has caught up, it is served again.
        member.queue().store(0, Ordering::Relaxed);
        member.forward_cells(vec![cell.clone(), cell]);
        assert!(matches!(rx.try_recv(), Ok(Message::Binary(_))));
    }

    #[test]
    fn call_id_validation() {
        assert!(valid_call_id("0123456789abcdef0123456789abcdef"));
        assert!(!valid_call_id("0123456789ABCDEF0123456789ABCDEF")); // uppercase
        assert!(!valid_call_id("0123456789abcdef0123456789abcde")); // short
        assert!(!valid_call_id("0123456789abcdef0123456789abcdefx")); // long
        assert!(!valid_call_id("../../../../../../etc/passwd"));
        assert!(!valid_call_id(""));
    }

    #[test]
    fn gc_reaps_lonely_and_ancient_rooms() {
        let mut rooms = CallRooms::default();
        // Lonely room with a dead channel, past TTL.
        let (tx, rx) = unbounded_channel::<Message>();
        drop(rx);
        rooms.rooms.insert(
            "a".into(),
            CallRoom {
                created_at: 0,
                members: vec![Member::new(MemberTx::Ws(tx))],
            },
        );
        // Fresh lonely room with a live channel — stays.
        let (tx2, _rx2) = unbounded_channel::<Message>();
        rooms.rooms.insert(
            "b".into(),
            CallRoom {
                created_at: LONELY_ROOM_TTL_SECS + 10,
                members: vec![Member::new(MemberTx::Ws(tx2))],
            },
        );
        rooms.gc(LONELY_ROOM_TTL_SECS + 30);
        assert!(!rooms.rooms.contains_key("a"));
        assert!(rooms.rooms.contains_key("b"));
        // Age backstop kills anything.
        rooms.gc(MAX_ROOM_AGE_SECS + LONELY_ROOM_TTL_SECS + 60);
        assert!(rooms.rooms.is_empty());
    }

    #[test]
    fn gc_reaps_a_lonely_room_by_age_even_with_a_live_socket() {
        // M-4: an attacker holding a half-open room's connection OPEN used to pin the slot
        // until the 6h backstop, because lonely reap required the socket to be closed. Now
        // it's reaped on age alone.
        let mut rooms = CallRooms::default();
        let (tx, _rx) = unbounded_channel::<Message>(); // live channel (not dropped)
        rooms.rooms.insert(
            "held".into(),
            CallRoom {
                created_at: 0,
                members: vec![Member::new(MemberTx::Ws(tx))],
            },
        );
        rooms.gc(LONELY_ROOM_TTL_SECS + 1);
        assert!(!rooms.rooms.contains_key("held"));
    }
}
