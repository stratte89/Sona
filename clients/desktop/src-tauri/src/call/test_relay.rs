//! A stand-in relay for the shell's call tests, one per device — so it also stands for that
//! device's network. It writes down which call rooms the device asks to join and which
//! envelopes it posts, and accepts the posts. Joins are refused (the socket closed), so a
//! leg is attempted exactly once and nothing reaches a real network — unless
//! [`Asked::admit_joins`] is set: then they are admitted as the real relay admits them (the
//! WebSocket upgrade, then `joined`). QUIC discovery is always refused: legs go over
//! WebSocket.
//!
//! [`Net`] is the device's network: up; down (every connection dropped at once, as when
//! there is no route); or a black hole (connections accepted and never answered, as over a
//! pooled connection that died in a hand-over).

use std::io::{Read, Write};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use base64::Engine as _;
use client_core::Client;

/// The state of a device's network, as its stand-in relay plays it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Net {
    Up = 0,
    Down = 1,
    BlackHole = 2,
}

/// What a stand-in relay was asked, and its network switch.
#[derive(Clone, Default)]
pub(crate) struct Asked {
    pub(crate) rooms: Arc<StdMutex<Vec<String>>>,
    pub(crate) posted: Arc<StdMutex<Vec<serde_json::Value>>>,
    /// Posts that reached this relay, counted as they arrive (`posted` is drained by
    /// whoever reads it; this is not).
    pub(crate) arrived: Arc<std::sync::atomic::AtomicUsize>,
    /// While set, a post is held — its connection open, unanswered, not yet arrived — as
    /// on a slow path; `holding` counts those held right now.
    hold: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) holding: Arc<std::sync::atomic::AtomicUsize>,
    net: Arc<AtomicU8>,
    admit: Arc<std::sync::atomic::AtomicBool>,
    /// While set, the relay also answers an unlock's steps (see [`Asked::answer_unlocks`]).
    unlocks: Arc<std::sync::atomic::AtomicBool>,
    /// Capability probes answered, and one-time-key batches accepted.
    pub(crate) capabilities: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) key_uploads: Arc<std::sync::atomic::AtomicUsize>,
    /// Push (un)registrations accepted.
    pub(crate) push_posts: Arc<std::sync::atomic::AtomicUsize>,
    /// Posts still to refuse as over the rate budget (`429`, `Retry-After: 1`), and how
    /// many were.
    refuse: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) refused: Arc<std::sync::atomic::AtomicUsize>,
    /// Posts still to drop unanswered (the connection closed: a transport error).
    drop_posts: Arc<std::sync::atomic::AtomicUsize>,
    /// The same for KT reads (`/v1/kt/*`).
    refuse_kt: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) kt_refused: Arc<std::sync::atomic::AtomicUsize>,
}

impl Asked {
    pub(crate) fn set_net(&self, net: Net) {
        self.net.store(net as u8, Ordering::SeqCst);
    }

    /// Admit room joins from here on (see the module doc).
    pub(crate) fn admit_joins(&self) {
        self.admit.store(true, Ordering::SeqCst);
    }

    /// Refuse them again (posts still go through).
    pub(crate) fn refuse_joins(&self) {
        self.admit.store(false, Ordering::SeqCst);
    }

    /// Answer an unlock's relay steps as a multi-device relay that holds this account's
    /// binding and is low on its one-time keys (otherwise they are 404s, as from an old
    /// relay).
    pub(crate) fn answer_unlocks(&self) {
        self.unlocks.store(true, Ordering::SeqCst);
    }

    /// Hold posts on their way in (see [`Asked::holding`]) until [`Asked::let_posts_in`].
    pub(crate) fn hold_posts(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    /// Refuse the next `n` posts for rate, as the relay does when a client is over budget.
    pub(crate) fn refuse_posts(&self, n: usize) {
        self.refuse.store(n, Ordering::SeqCst);
    }

    /// Drop the next `n` posts: their connections closed with no answer.
    pub(crate) fn drop_posts(&self, n: usize) {
        self.drop_posts.store(n, Ordering::SeqCst);
    }

    /// Refuse the next `n` KT reads for rate, the same way.
    pub(crate) fn refuse_kt_reads(&self, n: usize) {
        self.refuse_kt.store(n, Ordering::SeqCst);
    }

    pub(crate) fn let_posts_in(&self) {
        self.hold.store(false, Ordering::SeqCst);
    }

    fn net(&self) -> Net {
        match self.net.load(Ordering::SeqCst) {
            1 => Net::Down,
            2 => Net::BlackHole,
            _ => Net::Up,
        }
    }
}

pub(crate) fn room_recorder() -> (Arc<Client>, Asked) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let asked = Asked::default();
    let seen = asked.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let seen = seen.clone();
            std::thread::spawn(move || serve(conn, &seen));
        }
    });
    let client = Client::new(format!("http://{addr}"), format!("ws://{addr}/v1/ws"), "");
    (Arc::new(client), asked)
}

fn serve(mut conn: std::net::TcpStream, seen: &Asked) {
    match seen.net() {
        Net::Down => return, // dropped: no route
        Net::BlackHole => {
            // Accepted, never answered: held (for longer than any test runs) and dropped.
            std::thread::sleep(Duration::from_secs(600));
            return;
        }
        Net::Up => {}
    }
    let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
    let (mut raw, mut buf) = (Vec::new(), [0u8; 4096]);
    let head_end = loop {
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break Some(at + 4);
        }
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => break None,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    };
    let Some(head_end) = head_end else { return };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let mut words = head.split_whitespace();
    let (method, path) = (
        words.next().unwrap_or_default(),
        words.next().unwrap_or_default(),
    );
    let header = |name: &str| {
        head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
    };
    let length: usize = header("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while raw.len() < head_end + length {
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    }
    if method == "POST" && path == "/v1/messages" {
        if seen.hold.load(Ordering::SeqCst) {
            seen.holding.fetch_add(1, Ordering::SeqCst);
            while seen.hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            seen.holding.fetch_sub(1, Ordering::SeqCst);
        }
        let dropped = seen
            .drop_posts
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if dropped.is_ok() {
            return; // closed unanswered
        }
        let refuse = seen
            .refuse
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if refuse.is_ok() {
            seen.refused.fetch_add(1, Ordering::SeqCst);
            let _ = conn.write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        let body = &raw[head_end..(head_end + length).min(raw.len())];
        if let Ok(envelope) = serde_json::from_slice(body) {
            seen.posted.lock().unwrap().push(envelope);
        }
        seen.arrived.fetch_add(1, Ordering::SeqCst);
        let _ =
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        return;
    }
    if method == "GET" && path.starts_with("/v1/kt/") {
        let refuse = seen
            .refuse_kt
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if refuse.is_ok() {
            seen.kt_refused.fetch_add(1, Ordering::SeqCst);
            let _ = conn.write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
    }
    // The delivery socket's challenge, as the relay issues it.
    if method == "GET" && path.starts_with("/v1/challenge") {
        let nonce = base64::engine::general_purpose::STANDARD_NO_PAD.encode([7u8; 32]);
        let body = format!("{{\"nonce\":\"{nonce}\"}}");
        let _ = conn.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
        return;
    }
    if seen.unlocks.load(Ordering::SeqCst) {
        let body = match (method, path) {
            ("GET", "/v1/capabilities") => {
                seen.capabilities.fetch_add(1, Ordering::SeqCst);
                Some(format!(
                    "{{\"capabilities\":[\"{}\"]}}",
                    client_core::multidevice::CAP_MULTI_DEVICE
                ))
            }
            ("GET", p) if p.starts_with("/v1/kt/proof/") => Some("{}".to_string()),
            ("GET", p) if p.starts_with("/v1/keys/count/") => {
                Some("{\"level\":\"low\",\"low_watermark\":10}".to_string())
            }
            ("POST", "/v1/push/register" | "/v1/push/unregister") => {
                seen.push_posts.fetch_add(1, Ordering::SeqCst);
                Some("{}".to_string())
            }
            ("POST", "/v1/onetimekeys") => {
                seen.key_uploads.fetch_add(1, Ordering::SeqCst);
                Some("{}".to_string())
            }
            _ => None,
        };
        if let Some(body) = body {
            let _ = conn.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            return;
        }
    }
    if let Some(room) = path.strip_prefix("/v1/call/") {
        let room = room.split('?').next().unwrap_or_default();
        if room != "quic" {
            seen.rooms.lock().unwrap().push(room.to_string());
            if let Some(key) =
                header("sec-websocket-key").filter(|_| seen.admit.load(Ordering::SeqCst))
            {
                admit(conn, &key);
                return;
            }
        }
    }
    let _ =
        conn.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
}

/// The relay admitting a member to a room: the upgrade, `joined`, and the socket held open
/// until the member leaves (or the device's network goes).
fn admit(mut conn: std::net::TcpStream, key: &str) {
    let accept = base64::engine::general_purpose::STANDARD.encode(sha1(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ));
    let upgrade = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if conn.write_all(upgrade.as_bytes()).is_err() {
        return;
    }
    let joined = br#"{"type":"joined","peers":1,"media":1}"#;
    let mut frame = vec![0x81, joined.len() as u8];
    frame.extend_from_slice(joined);
    let _ = conn.write_all(&frame);
    let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
    let mut buf = [0u8; 1024];
    for _ in 0..600 {
        match conn.read(&mut buf) {
            Ok(0) => return,
            Err(e)
                if e.kind() != std::io::ErrorKind::WouldBlock
                    && e.kind() != std::io::ErrorKind::TimedOut =>
            {
                return
            }
            _ => {}
        }
    }
}

/// SHA-1, for the WebSocket accept header only (the shell has no SHA-1 dependency).
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (hi, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *hi = hi.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

#[test]
fn sha1_is_sha1() {
    let hex = |b: [u8; 20]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    assert_eq!(
        hex(sha1(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
}
