//! The relay's HTTP client, and how long a request may wait.
//!
//! Without bounds a request written into a connection that died — a pooled connection after
//! the network went away or changed, a captive portal, a stalled Wi-Fi — waits for the OS
//! to give up on the connection (many minutes) or for ever when something on the path
//! keeps accepting and never answers. Shells hold their own locks across some requests,
//! so one such request could freeze an app. Every ordinary request is therefore bounded:
//! the connection must open within [`CONNECT`], and an answer must start, and keep coming,
//! within [`ANSWER`] (a read timeout: it covers the time to the response headers and any
//! pause in the body, never the length of a body that keeps arriving). Through a proxy
//! (Tor) both are longer: circuits are slow to build.
//!
//! Uploads of unbounded size (attachments, history-sync blobs) go through a second client
//! bounded only on connecting: their answer comes after the whole body is sent, which on a
//! slow link can take minutes, and a timeout on it would cut a legitimate upload. Nothing
//! here is a long poll; the delivery socket is a WebSocket with its own keepalive.

use std::time::Duration;

/// The longest a connection to the relay (or the proxy's tunnel to it) may take to open.
#[cfg(not(test))]
const CONNECT: Duration = Duration::from_secs(15);
#[cfg(test)]
const CONNECT: Duration = Duration::from_millis(300);
/// The longest an ordinary request may wait for its answer to start, or for its next part.
#[cfg(not(test))]
const ANSWER: Duration = Duration::from_secs(20);
#[cfg(test)]
const ANSWER: Duration = Duration::from_millis(500);
/// Both, through a SOCKS proxy.
const PROXIED_CONNECT: Duration = Duration::from_secs(60);
const PROXIED_ANSWER: Duration = Duration::from_secs(60);

/// What a client built by [`build_http`] carries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Traffic {
    /// Requests and answers of bounded size: connect and answer bounded.
    Ordinary,
    /// Uploads of unbounded size, and the app's update downloads: connect bounded only.
    Bulk,
}

/// Build an HTTP client, attaching the access token as a default header when present
/// (marked sensitive so proxies/logging layers redact it) and routing through the
/// SOCKS5 proxy when one is set.
pub(crate) fn build_http(
    access_token: Option<&str>,
    proxy: Option<&str>,
    traffic: Traffic,
) -> reqwest::Client {
    let mut builder = reqwest::Client::builder();
    if let Some(token) = access_token {
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(mut v) = reqwest::header::HeaderValue::from_str(token) {
            v.set_sensitive(true);
            headers.insert(crate::ACCESS_HEADER, v);
        }
        builder = builder.default_headers(headers);
    }
    let (connect, answer) = if proxy.is_some() {
        (PROXIED_CONNECT, PROXIED_ANSWER)
    } else {
        (CONNECT, ANSWER)
    };
    builder = builder.connect_timeout(connect);
    if traffic == Traffic::Ordinary {
        builder = builder.read_timeout(answer);
    }
    if let Some(url) = proxy {
        // FAIL CLOSED: when a proxy is configured but its URL doesn't parse (corrupted
        // prefs edited outside the app — the settings path validates before saving),
        // every request must fail rather than silently go direct. A Tor user's traffic
        // leaking to the network unproxied is strictly worse than an outage, so the
        // fallback proxy is a guaranteed-dead loopback port.
        let p = reqwest::Proxy::all(url).unwrap_or_else(|_| {
            reqwest::Proxy::all("socks5h://127.0.0.1:1").expect("static fallback proxy parses")
        });
        builder = builder.proxy(p);
    }
    builder.build().expect("reqwest client builds")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A relay that accepts connections and never answers (a pooled connection that died,
    /// a captive portal), or answers slowly but steadily.
    async fn relay(answer: Option<Duration>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let Some(every) = answer else {
                        tokio::time::sleep(Duration::from_secs(600)).await;
                        return;
                    };
                    // Headers at once, then the body in parts, each part `every` apart,
                    // for longer in all than `ANSWER`.
                    let parts = 8;
                    let _ = sock
                        .write_all(
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {parts}\r\n\r\n")
                                .as_bytes(),
                        )
                        .await;
                    for _ in 0..parts {
                        tokio::time::sleep(every).await;
                        let _ = sock.write_all(b"x").await;
                    }
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_request_nobody_answers_gives_up() {
        let url = relay(None).await;
        let http = build_http(None, None, Traffic::Ordinary);
        let started = std::time::Instant::now();
        let r = http.get(format!("{url}/v1/capabilities")).send().await;
        assert!(r.is_err(), "answered by nobody");
        assert!(started.elapsed() < ANSWER * 4, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn an_answer_that_keeps_coming_is_not_cut() {
        let url = relay(Some(ANSWER / 4)).await;
        let http = build_http(None, None, Traffic::Ordinary);
        let started = std::time::Instant::now();
        let body = http
            .get(format!("{url}/v1/kt/leaves"))
            .send()
            .await
            .expect("headers came at once")
            .bytes()
            .await
            .expect("every part came in time");
        assert_eq!(body.len(), 8);
        assert!(
            started.elapsed() > ANSWER,
            "longer in all than one answer wait"
        );
    }

    #[tokio::test]
    async fn an_upload_is_not_cut_by_the_answer_wait() {
        // A relay that answers only after longer than an ordinary answer may take (as after
        // a long upload): the bulk client waits for it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(ANSWER * 3).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        });
        let http = build_http(None, None, Traffic::Bulk);
        let r = http
            .post(format!("http://{addr}/v1/blobs"))
            .body(vec![0u8; 1024])
            .send()
            .await;
        assert!(r.is_ok(), "{r:?}");
    }
}
