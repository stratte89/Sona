//! Tests of the call-room transport ([`super`]).

use super::*;

/// The Tor invariant (`internal/CALL_PLAN.md` §10.3): with a SOCKS proxy set, the QUIC media
/// path is never even attempted. QUIC is UDP, which SOCKS5-over-TCP does not carry,
/// so a direct connect would bypass the proxy and leak the IP it exists to hide.
/// Asserted against a base URL that resolves to nothing — the only way this can
/// return `None` immediately is by refusing before the discovery request.
#[tokio::test]
async fn a_socks_proxy_disables_the_quic_media_path() {
    let client = Client::new(
        "http://invalid.invalid:1",
        "ws://invalid.invalid:1",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    )
    .with_proxy(Some("socks5://127.0.0.1:9050".into()));
    assert!(client.proxy_active());
    let started = std::time::Instant::now();
    assert!(client.try_join_call_quic("callid").await.is_none());
    assert!(
        started.elapsed() < crate::quicmedia::CONNECT_TIMEOUT,
        "the proxy check must short-circuit before the discovery timeout"
    );
}

/// The escape hatch has to actually be reachable, and it has to be exact: a typo'd
/// or unset variable must leave the QUIC path alone rather than silently disabling
/// the low-latency transport for everyone.
#[test]
fn only_an_explicit_ws_pin_disables_the_quic_media_path() {
    // Not a global mutation the rest of the suite can see — each case is set and
    // cleared around its own assertion.
    for (value, want) in [
        (Some("ws"), true),
        (Some("WS"), true),
        (Some("quic"), false),
        (Some(""), false),
        (Some("websocket"), false),
        (None, false),
    ] {
        match value {
            Some(v) => std::env::set_var("SONA_CALL_TRANSPORT", v),
            None => std::env::remove_var("SONA_CALL_TRANSPORT"),
        }
        assert_eq!(force_ws_media(), want, "SONA_CALL_TRANSPORT={value:?}");
    }
    std::env::remove_var("SONA_CALL_TRANSPORT");
}

/// A group pair's bound reaches the socket under its WebSocket leg, through the TLS-or-
/// plain stream and the split: what the kernel reads back is what was asked, changed
/// when asked again, and gone (its default) when the bound is.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[tokio::test]
async fn a_websocket_legs_unsent_bound_reaches_its_socket() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(tcp).await.unwrap()
    });
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (ws, _) = tokio_tungstenite::client_async_tls(format!("ws://{addr}/"), tcp)
        .await
        .unwrap();
    let _server = server.await.unwrap();
    let sock = WsSock::of(&ws);
    let (sink, _source) = ws.split();
    let cells = CellSender {
        inner: CellTransport::Ws(
            Arc::new(tokio::sync::Mutex::new(sink)),
            sock.clone(),
            Arc::new(WsWatch::new()),
        ),
    };
    let lowat = || {
        sock.0
            .as_ref()
            .expect("a plain TCP socket")
            .0
            .tcp_notsent_lowat()
            .unwrap()
    };
    cells.bound_unsent(Some(12_000));
    assert_eq!(lowat(), 12_000);
    cells.bound_unsent(Some(4_096));
    assert_eq!(lowat(), 4_096);
    cells.bound_unsent(None);
    assert_eq!(lowat(), u32::MAX);
}

/// The reader never waits on the sink. A group pair's video cell holds it for as long as
/// the kernel takes to make room under the pair's bound on what it holds unsent —
/// seconds on a collapsed uplink: a relay ping read meanwhile is answered all the same
/// (tungstenite's own pong, written by the reader), and the voice behind it is read at
/// once.
#[tokio::test]
async fn a_ping_read_while_the_sink_is_busy_holds_up_nothing() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(tcp).await.unwrap()
    });
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (ws, _) = tokio_tungstenite::client_async_tls(format!("ws://{addr}/"), tcp)
        .await
        .unwrap();
    let mut relay = server.await.unwrap();
    let sock = WsSock::of(&ws);
    let (sink, source) = ws.split();
    let sink = Arc::new(tokio::sync::Mutex::new(sink));
    let mut media = CallMedia {
        inner: MediaTransport::Ws {
            sink: sink.clone(),
            source,
            alive: WsAlive::new(),
            sock,
            watch: Arc::new(WsWatch::new()),
        },
        pending: None,
        join_giveup: crate::media::PEER_JOIN_GIVEUP,
    };
    // A video cell waiting for the kernel to take it.
    let busy = sink.lock().await;
    relay
        .send(WsMessage::Ping(b"relay".to_vec()))
        .await
        .unwrap();
    relay.send(WsMessage::Binary(vec![7; 4])).await.unwrap();
    let ev = tokio::time::timeout(std::time::Duration::from_secs(2), media.next_event())
        .await
        .expect("the reader waited for the sink")
        .unwrap();
    assert!(
        matches!(ev, CallWireEvent::Frame(ref b) if b == &[7; 4]),
        "{ev:?}"
    );
    let pong = tokio::time::timeout(std::time::Duration::from_secs(2), relay.next())
        .await
        .expect("no pong while the sink was busy")
        .unwrap()
        .unwrap();
    assert_eq!(pong, WsMessage::Pong(b"relay".to_vec()));
    drop(busy);
}

/// `socks5://` is normalized to `socks5h://` — the relay hostname must be resolved
/// BY the proxy, or every connection leaks a DNS lookup for it.
#[test]
fn proxy_urls_resolve_through_the_proxy() {
    for input in ["socks5://127.0.0.1:9050", "socks5h://127.0.0.1:9050"] {
        assert_eq!(
            crate::normalize_proxy(Some(input.into())).as_deref(),
            Some("socks5h://127.0.0.1:9050")
        );
    }
    assert_eq!(crate::normalize_proxy(Some("  ".into())), None);
}
