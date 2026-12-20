//! QUIC media-relay integration: real UDP endpoint, real quinn clients, and a mixed
//! WebSocket+QUIC room. The relay must pair members across transports, keep the
//! datagram/stream framing rules straight, and enforce the same abuse bounds.

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use server::quic::{frame_cells, parse_cells, ALPN};
use server::{app, AppState};
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::Message as Ws;

const CALL_ID: &str = "fedcba9876543210fedcba9876543210";

/// Certificate pinning by exact hash — the same trust model the real client uses
/// (the hash arrives over the already-trusted HTTPS channel).
#[derive(Debug)]
struct PinnedCert {
    sha256: Vec<u8>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if Sha256::digest(end_entity.as_ref()).as_slice() == self.sha256 {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("certificate pin mismatch".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Relay with both transports: returns (ws base url, quic addr, cert hash).
async fn spawn_relay() -> (String, std::net::SocketAddr, Vec<u8>) {
    let state = AppState::default();
    let info = server::quic::start(state.clone(), 0).expect("quic endpoint");
    *state.quic.lock().unwrap() = Some(info.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app(state).into_make_service())
            .await
            .unwrap();
    });

    use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
    let hash = STANDARD_NO_PAD.decode(&info.cert_sha256_b64).unwrap();
    let quic_addr = std::net::SocketAddr::from(([127, 0, 0, 1], info.port));
    (format!("ws://{addr}"), quic_addr, hash)
}

struct QuicLeg {
    conn: quinn::Connection,
    ctrl: quinn::RecvStream,
    _ep: quinn::Endpoint,
}

async fn quic_join(addr: std::net::SocketAddr, cert_hash: &[u8], call_id: &str) -> QuicLeg {
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCert {
            sha256: cert_hash.to_vec(),
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep.set_default_client_config(cfg);
    let conn = ep.connect(addr, "sona-relay").unwrap().await.unwrap();
    let (mut tx, ctrl) = conn.open_bi().await.unwrap();
    tx.write_all(call_id.as_bytes()).await.unwrap();
    QuicLeg {
        conn,
        ctrl,
        _ep: ep,
    }
}

/// Next room event with a loud timeout: either a control line, or — for a dissolved
/// room — the connection-close reason (the server closes with `peer_left` so the
/// notice can't be lost to an unflushed stream write).
async fn next_line(ctrl: &mut quinn::RecvStream) -> String {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            match ctrl.read_exact(&mut byte).await {
                Ok(()) => {}
                Err(e) => return format!("<closed: {e:?}>"),
            }
            if byte[0] == b'\n' {
                return String::from_utf8(line).unwrap();
            }
            line.push(byte[0]);
        }
    })
    .await
    .expect("timed out waiting for a control line")
}

#[tokio::test]
async fn quic_members_pair_datagrams_and_streams_flow() {
    let (_ws, addr, hash) = spawn_relay().await;

    let mut a = quic_join(addr, &hash, CALL_ID).await;
    let joined = next_line(&mut a.ctrl).await;
    assert!(joined.contains(r#""peers":1"#) && joined.contains(r#""media":3"#));

    let mut b = quic_join(addr, &hash, CALL_ID).await;
    assert!(next_line(&mut b.ctrl).await.contains(r#""peers":2"#));
    assert!(next_line(&mut a.ctrl).await.contains("peer_joined"));

    // Voice-shaped datagram (first byte 0) crosses as a datagram.
    let voice = vec![0u8; 280];
    a.conn.send_datagram(voice.clone().into()).unwrap();
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), b.conn.read_datagram())
        .await
        .expect("datagram in time")
        .unwrap();
    assert_eq!(got.as_ref(), &voice[..]);

    // A video frame's cells (track byte 1) cross as one uni stream, grouped.
    let cells = vec![vec![1u8; 1049], vec![1u8; 500]];
    let mut s = a.conn.open_uni().await.unwrap();
    s.write_all(&frame_cells(&cells)).await.unwrap();
    s.finish().unwrap();
    let mut incoming = tokio::time::timeout(std::time::Duration::from_secs(5), b.conn.accept_uni())
        .await
        .expect("stream in time")
        .unwrap();
    let group = incoming.read_to_end(1 << 20).await.unwrap();
    assert_eq!(parse_cells(&group).unwrap(), cells);

    // Hangup: closing the connection dissolves the room; the peer hears peer_left.
    a.conn.close(0u32.into(), b"bye");
    assert!(next_line(&mut b.ctrl).await.contains("peer_left"));
}

/// Voice must not wait behind a video frame that is still arriving.
///
/// A reliable stream is only complete when its last byte lands, and on a congested or
/// lossy uplink that can be a retransmit away — tens to hundreds of milliseconds. The
/// relay used to read datagrams and drain uni streams in one `select!`, so those
/// milliseconds were milliseconds it also spent not forwarding voice: one screen share
/// made both parties' speech break up. The two paths now live in separate tasks, and this
/// is the property that says so — a video stream deliberately left half-written must cost
/// the voice path nothing at all.
#[tokio::test]
async fn a_half_sent_video_frame_does_not_stall_voice() {
    let (_ws, addr, hash) = spawn_relay().await;

    let mut a = quic_join(addr, &hash, CALL_ID).await;
    next_line(&mut a.ctrl).await;
    let mut b = quic_join(addr, &hash, CALL_ID).await;
    assert!(next_line(&mut b.ctrl).await.contains(r#""peers":2"#));
    assert!(next_line(&mut a.ctrl).await.contains("peer_joined"));

    // A video frame that starts and then hangs: the length prefix promises a second cell
    // that never comes, so the relay's `read_to_end` on this stream cannot finish. The
    // stream is deliberately *not* finished and stays open for the rest of the test.
    let cells = vec![vec![1u8; 1049], vec![1u8; 800]];
    let framed = frame_cells(&cells);
    let mut stuck = a.conn.open_uni().await.unwrap();
    stuck.write_all(&framed[..framed.len() / 2]).await.unwrap();

    // Voice keeps its cadence straight through it. Every frame must arrive, in order,
    // while that stream is still outstanding.
    for i in 0..10u8 {
        let mut voice = vec![0u8; 280];
        voice[279] = i; // marker, so ordering is checked and not just arrival
        a.conn.send_datagram(voice.clone().into()).unwrap();
        let got = tokio::time::timeout(std::time::Duration::from_secs(2), b.conn.read_datagram())
            .await
            .unwrap_or_else(|_| panic!("voice frame {i} stalled behind an unfinished video frame"))
            .unwrap();
        assert_eq!(
            got.as_ref(),
            &voice[..],
            "voice frame {i} arrived corrupted"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // And the video frame still completes normally once its bytes do arrive — decoupling
    // the two paths must not have cost the reliable path its reliability.
    stuck.write_all(&framed[framed.len() / 2..]).await.unwrap();
    stuck.finish().unwrap();
    let mut incoming = tokio::time::timeout(std::time::Duration::from_secs(5), b.conn.accept_uni())
        .await
        .expect("the completed frame still crosses")
        .unwrap();
    let group = incoming.read_to_end(1 << 20).await.unwrap();
    assert_eq!(parse_cells(&group).unwrap(), cells);
}

#[tokio::test]
async fn mixed_ws_and_quic_members_bridge_both_framings() {
    let (base, addr, hash) = spawn_relay().await;

    // WS member first…
    let (mut w, _) = tokio_tungstenite::connect_async(format!("{base}/v1/call/{CALL_ID}"))
        .await
        .unwrap();
    // consume "joined"
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), w.next())
        .await
        .unwrap();

    // …QUIC member second.
    let mut q = quic_join(addr, &hash, CALL_ID).await;
    assert!(next_line(&mut q.ctrl).await.contains(r#""peers":2"#));

    // WS voice binary → QUIC datagram.
    w.send(Ws::Binary(vec![0u8; 280])).await.unwrap();
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), q.conn.read_datagram())
        .await
        .expect("datagram in time")
        .unwrap();
    assert_eq!(got.len(), 280);

    // WS video cell (16 KiB-class, track byte 1) → QUIC uni stream.
    let big_cell = vec![1u8; 16 * 1024];
    w.send(Ws::Binary(big_cell.clone())).await.unwrap();
    let mut incoming = tokio::time::timeout(std::time::Duration::from_secs(5), q.conn.accept_uni())
        .await
        .expect("stream in time")
        .unwrap();
    let group = incoming.read_to_end(1 << 20).await.unwrap();
    assert_eq!(parse_cells(&group).unwrap(), vec![big_cell]);

    // QUIC datagram → WS binary.
    q.conn.send_datagram(vec![3u8; 281].into()).unwrap();
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match w.next().await.expect("ws open").expect("frame ok") {
                Ws::Binary(b) => return b.to_vec(),
                _ => continue,
            }
        }
    })
    .await
    .expect("ws binary in time");
    assert_eq!(got.len(), 281);

    // QUIC stream group of 3 cells → three separate WS binaries.
    let cells = vec![vec![15u8; 153], vec![2u8; 1049], vec![2u8; 400]];
    let mut s = q.conn.open_uni().await.unwrap();
    s.write_all(&frame_cells(&cells)).await.unwrap();
    s.finish().unwrap();
    for want in &cells {
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match w.next().await.expect("ws open").expect("frame ok") {
                    Ws::Binary(b) => return b.to_vec(),
                    _ => continue,
                }
            }
        })
        .await
        .expect("ws binary in time");
        assert_eq!(&got, want);
    }
}

#[tokio::test]
async fn quic_rejects_bad_ids_and_non_lossy_datagrams() {
    let (_ws, addr, hash) = spawn_relay().await;

    // Bad call id: connection is closed without a joined line.
    let mut bad = quic_join(addr, &hash, "not-a-valid-id-not-a-valid-id-xx").await;
    let ev = next_line(&mut bad.ctrl).await;
    assert!(ev.contains("<closed:"), "bad id must close, got {ev}");
    assert!(!ev.contains("joined"));

    // Video-track bytes in a datagram = protocol violation → sender dropped.
    let mut a = quic_join(addr, &hash, CALL_ID).await;
    let _ = next_line(&mut a.ctrl).await;
    let mut b = quic_join(addr, &hash, CALL_ID).await;
    let _ = next_line(&mut b.ctrl).await;
    let _ = next_line(&mut a.ctrl).await; // peer_joined

    a.conn.send_datagram(vec![1u8; 100].into()).unwrap();
    assert!(next_line(&mut b.ctrl).await.contains("peer_left"));
}

/// Token-mode relay: the QUIC join must carry the shared access token (newline line
/// after the 32-byte id) — without it the port was the one hole in the token perimeter.
#[tokio::test]
async fn quic_join_requires_access_token_in_token_mode() {
    let config = server::Config {
        access_mode: server::access::AccessMode::Token,
        access_token_hashes: vec![server::access::token_digest("quic-gate-token-1")],
        ..server::Config::default()
    };
    let state = AppState::new(config);
    let info = server::quic::start(state.clone(), 0).expect("quic endpoint");
    let quic_addr = std::net::SocketAddr::from(([127, 0, 0, 1], info.port));
    use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
    let hash = STANDARD_NO_PAD.decode(&info.cert_sha256_b64).unwrap();

    // Bare join (old-style, id only): refused before the room is touched.
    let mut bare = quic_join(quic_addr, &hash, CALL_ID).await;
    let line = next_line(&mut bare.ctrl).await;
    assert!(line.starts_with("<closed"), "expected refusal, got {line}");

    // Wrong token: same refusal.
    let mut wrong = quic_join_token(quic_addr, &hash, CALL_ID, Some("nope-nope")).await;
    let line = next_line(&mut wrong.ctrl).await;
    assert!(line.starts_with("<closed"), "expected refusal, got {line}");

    // Right token: joined like normal.
    let mut ok = quic_join_token(quic_addr, &hash, CALL_ID, Some("quic-gate-token-1")).await;
    let line = next_line(&mut ok.ctrl).await;
    assert!(line.contains("joined"), "expected join, got {line}");
}

/// SP-14: `access::check` runs only as axum middleware, which the UDP endpoint never
/// traverses — so an `ACCESS_MODE=open` relay with an `IP_ALLOWLIST` (the documented
/// "only these addresses may use the relay" posture) answered anyone on udp/4443. The
/// allowlist is now enforced on the QUIC connection itself, against the real peer
/// address rather than a proxy header.
#[tokio::test]
async fn quic_join_is_refused_off_the_ip_allowlist() {
    use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};

    // Open mode + an allowlist that does not contain loopback: the documented posture,
    // and exactly the combination that used to leave this port open.
    let blocked = AppState::new(server::Config {
        ip_allowlist: vec![server::access::Cidr::parse("203.0.113.0/24").unwrap()],
        ..server::Config::default()
    });
    let info = server::quic::start(blocked.clone(), 0).expect("quic endpoint");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], info.port));
    let hash = STANDARD_NO_PAD.decode(&info.cert_sha256_b64).unwrap();
    let mut leg = quic_join(addr, &hash, CALL_ID).await;
    let line = next_line(&mut leg.ctrl).await;
    assert!(line.starts_with("<closed"), "expected refusal, got {line}");

    // Same relay, allowlist that does contain loopback — including in its IPv4-mapped
    // IPv6 form, which must not be a way around the check.
    let allowed = AppState::new(server::Config {
        ip_allowlist: vec![server::access::Cidr::parse("127.0.0.0/8").unwrap()],
        ..server::Config::default()
    });
    let info = server::quic::start(allowed.clone(), 0).expect("quic endpoint");
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], info.port));
    let hash = STANDARD_NO_PAD.decode(&info.cert_sha256_b64).unwrap();
    let mut leg = quic_join(addr, &hash, CALL_ID).await;
    let line = next_line(&mut leg.ctrl).await;
    assert!(line.contains("joined"), "expected join, got {line}");
}

async fn quic_join_token(
    addr: std::net::SocketAddr,
    cert_hash: &[u8],
    call_id: &str,
    token: Option<&str>,
) -> QuicLeg {
    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCert {
            sha256: cert_hash.to_vec(),
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep.set_default_client_config(cfg);
    let conn = ep.connect(addr, "sona-relay").unwrap().await.unwrap();
    let (mut tx, ctrl) = conn.open_bi().await.unwrap();
    let mut join = call_id.as_bytes().to_vec();
    if let Some(t) = token {
        join.extend_from_slice(t.as_bytes());
        join.push(b'\n');
    }
    tx.write_all(&join).await.unwrap();
    QuicLeg {
        conn,
        ctrl,
        _ep: ep,
    }
}

/// Reliable groups must reach a QUIC member in the order they were sent.
///
/// The relay used to forward each group from its own freshly spawned task, and two tasks
/// spawned back to back are not obliged to open their streams in that order. A client
/// reads streams in the order they were opened, so a later group could simply arrive
/// first — and every track seals its cells under a counter the receiver requires to
/// rise. For video that is a frame thrown away and a keyframe requested; for the control
/// track it was a message that arrived intact and was discarded as a replay, which is
/// how a `TrackOff` came to "not always arrive".
///
/// Many small groups in a burst, on a multi-threaded runtime, is the shape that exposes
/// it: each is one control-sized cell, the kind sent several times a second now that
/// video is acknowledged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn groups_reach_a_quic_member_in_the_order_they_were_sent() {
    let (ws_base, quic_addr, hash) = spawn_relay().await;
    let call_id = "0123456789abcdef0123456789abcdee";

    let mut q = quic_join(quic_addr, &hash, call_id).await;
    next_line(&mut q.ctrl).await; // joined
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("{ws_base}/v1/call/{call_id}"))
        .await
        .unwrap();
    next_line(&mut q.ctrl).await; // peer_joined

    const GROUPS: u32 = 400;
    for n in 0..GROUPS {
        // First byte 15: a control cell, which the relay forwards as a reliable group.
        let mut cell = vec![15u8; 153];
        cell[1..5].copy_from_slice(&n.to_be_bytes());
        ws.send(Ws::Binary(cell)).await.unwrap();
    }

    let mut last: Option<u32> = None;
    for _ in 0..GROUPS {
        let mut s = tokio::time::timeout(std::time::Duration::from_secs(10), q.conn.accept_uni())
            .await
            .expect("a group in time")
            .unwrap();
        let group = s.read_to_end(1 << 20).await.unwrap();
        let cells = parse_cells(&group).unwrap();
        assert_eq!(cells.len(), 1);
        let n = u32::from_be_bytes(cells[0][1..5].try_into().unwrap());
        assert!(
            last.is_none_or(|prev| n == prev + 1),
            "group {n} arrived after group {last:?}"
        );
        last = Some(n);
    }
    assert_eq!(last, Some(GROUPS - 1));
}
