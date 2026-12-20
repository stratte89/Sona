//! Onion relays: reached through Tor, by name, or not at all.
//!
//! The properties that matter are about what leaves the machine, so they are asserted
//! against a stand-in SOCKS5 server that records what it was asked to connect to.

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ONION: &str = "sonarelayexampleaddressxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx.onion";
const KT: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// What a SOCKS5 CONNECT asked for: the address type byte and the target.
#[derive(Debug, PartialEq)]
struct Asked {
    by_name: bool,
    host: String,
    port: u16,
}

/// A SOCKS5 server that accepts one connection, records its CONNECT target, and
/// refuses it. Returns the proxy URL and a receiver for what was asked.
async fn recording_socks() -> (String, tokio::sync::oneshot::Receiver<Asked>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        // Greeting: VER, NMETHODS, METHODS… → "no authentication".
        let mut head = [0u8; 2];
        sock.read_exact(&mut head).await.unwrap();
        let mut methods = vec![0u8; head[1] as usize];
        sock.read_exact(&mut methods).await.unwrap();
        sock.write_all(&[5, 0]).await.unwrap();
        // Request: VER, CMD, RSV, ATYP, then the address in the form ATYP names.
        let mut req = [0u8; 4];
        sock.read_exact(&mut req).await.unwrap();
        let (by_name, host) = match req[3] {
            3 => {
                let mut len = [0u8; 1];
                sock.read_exact(&mut len).await.unwrap();
                let mut name = vec![0u8; len[0] as usize];
                sock.read_exact(&mut name).await.unwrap();
                (true, String::from_utf8(name).unwrap())
            }
            1 => {
                let mut ip = [0u8; 4];
                sock.read_exact(&mut ip).await.unwrap();
                (false, std::net::Ipv4Addr::from(ip).to_string())
            }
            _ => {
                let mut ip = [0u8; 16];
                sock.read_exact(&mut ip).await.unwrap();
                (false, std::net::Ipv6Addr::from(ip).to_string())
            }
        };
        let mut port = [0u8; 2];
        sock.read_exact(&mut port).await.unwrap();
        let _ = tx.send(Asked {
            by_name,
            host,
            port: u16::from_be_bytes(port),
        });
        // "Host unreachable" — the client's request fails, which is all the test needs.
        let _ = sock.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    });
    (format!("socks5://{addr}"), rx)
}

#[test]
fn onion_addresses_are_recognised() {
    for url in [
        format!("http://{ONION}"),
        format!("http://{ONION}:8080/"),
        format!("HTTPS://{}", ONION.to_uppercase()),
        format!("ws://{ONION}/v1/ws"),
    ] {
        assert!(is_onion_url(&url), "{url}");
    }
    for url in [
        "https://relay.example",
        "https://onion.example",
        "https://relay.example/x.onion",
        "https://x.onion.example",
        "http://.onion",
        "https://user.onion@relay.example",
    ] {
        assert!(!is_onion_url(url), "{url}");
    }
}

/// With no proxy configured, an onion relay still goes to Tor — at construction, and
/// after an explicit "no proxy". A clearnet relay is untouched.
#[test]
fn an_onion_relay_is_never_dialled_directly() {
    let base = format!("http://{ONION}");
    let ws = format!("ws://{ONION}/v1/ws");
    let c = Client::new(base.clone(), ws.clone(), KT);
    assert_eq!(c.proxy.as_deref(), Some(TOR_DEFAULT_PROXY));
    assert!(c.proxy_active(), "which also keeps the QUIC media path off");
    let c = c.with_proxy(None);
    assert_eq!(c.proxy.as_deref(), Some(TOR_DEFAULT_PROXY));
    // A proxy the user chose wins (Tor Browser's port, a remote Tor).
    let c = c.with_proxy(Some("socks5://127.0.0.1:9150".into()));
    assert_eq!(c.proxy.as_deref(), Some("socks5h://127.0.0.1:9150"));

    let clear = Client::new("https://relay.example", "wss://relay.example/v1/ws", KT);
    assert_eq!(clear.proxy, None);
    assert!(!clear.proxy_active());
}

/// HTTP to an onion relay hands the proxy the **name**. Resolving it here first would
/// both fail and leak the onion address to the local resolver.
#[tokio::test]
async fn http_sends_the_onion_name_to_the_proxy_unresolved() {
    let (proxy, asked) = recording_socks().await;
    let base = format!("http://{ONION}");
    let _ = Client::fetch_kt_pubkey_via(&base, None, Some(&proxy)).await;
    assert_eq!(
        asked.await.unwrap(),
        Asked {
            by_name: true,
            host: ONION.into(),
            port: 80
        }
    );
}

/// The WebSocket path has its own SOCKS code (tungstenite has none), so it gets its
/// own assertion — plain `ws://`, since an onion service is its own encrypted channel.
#[tokio::test]
async fn websocket_sends_the_onion_name_to_the_proxy_unresolved() {
    let (proxy, asked) = recording_socks().await;
    let ws = format!("ws://{ONION}/v1/ws");
    let c = Client::new(format!("http://{ONION}"), ws.clone(), KT).with_proxy(Some(proxy));
    let req = c.ws_request(&ws).unwrap();
    assert!(c.ws_connect(req).await.is_err(), "the stand-in refuses");
    assert_eq!(
        asked.await.unwrap(),
        Asked {
            by_name: true,
            host: ONION.into(),
            port: 80
        }
    );
}

/// The real thing, against a real onion service — ignored by default because it needs
/// Tor and a relay published as a hidden service:
///
/// ```text
/// SONA_ONION_E2E_URL=http://<address>.onion SONA_ONION_E2E_PROXY=socks5://127.0.0.1:9050 \
///   cargo test -p client-core --lib -- --ignored onion_relay_end_to_end --nocapture
/// ```
///
/// Covers both transports a session needs: the HTTP API (the KT key fetch, which is
/// the very first request a new install makes) and the WebSocket upgrade.
#[tokio::test]
#[ignore]
async fn onion_relay_end_to_end() {
    let base = std::env::var("SONA_ONION_E2E_URL").expect("SONA_ONION_E2E_URL");
    let proxy = std::env::var("SONA_ONION_E2E_PROXY").ok();
    assert!(is_onion_url(&base), "{base} is not an onion address");
    let kt = Client::fetch_kt_pubkey_via(&base, None, proxy.as_deref())
        .await
        .expect("KT key over Tor");
    println!("KT key over Tor: {kt}");
    let ws = base.replacen("http://", "ws://", 1) + "/v1/ws";
    let c = Client::new(base, ws.clone(), kt).with_proxy(proxy);
    assert!(c.proxy_active());
    let req = c.ws_request(&ws).unwrap();
    c.ws_connect(req).await.expect("WebSocket upgrade over Tor");
    println!("WebSocket upgrade over Tor: ok");
}
