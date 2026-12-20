//! Which relay addresses the app will talk to.
//!
//! The relay is untrusted for content — messages are end-to-end encrypted and the key
//! directory is pinned — but the connection to it still carries things worth hiding:
//! the relay's shared access token, the mailbox addresses this account reads and
//! writes, and the timing of all of it. Over plain `http://` every network between the
//! user and the relay reads that, and can strip or replay the token.
//!
//! So cleartext is refused wherever it would cross a network nobody chose to trust.
//! It stays allowed exactly where TLS adds nothing or cannot exist:
//!
//! * this machine (`localhost`, loopback) — development and same-host relays;
//! * a private network (RFC 1918 / link-local / unique-local addresses, single-label
//!   and `.local`/`.lan`/`.internal`/`.home.arpa` names) — self-hosting at home;
//! * `.onion` — the onion service is the encrypted, authenticated channel, and there
//!   is no certificate authority that could issue for it.
//!
//! Checked when a relay is *entered* (the key fetch and the configure step). A relay
//! that was configured before this existed keeps working: refusing it here would lock
//! people out of their account, which no cleartext warning is worth.

use std::net::IpAddr;

/// `Ok` if `base_url` may be used as a relay address, else a message for the user.
pub(crate) fn check(base_url: &str) -> Result<(), String> {
    let url = base_url.trim();
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("https://") {
        return Ok(());
    }
    let Some(rest) = lower.strip_prefix("http://") else {
        return Err("relay address must start with https://".into());
    };
    if cleartext_allowed(host_of(rest)) {
        return Ok(());
    }
    Err(
        "this relay address is not encrypted (http://) — use https://. Plain http:// is \
         only accepted for a relay on this computer, on your own local network, or at a \
         .onion address"
            .into(),
    )
}

/// The host part of `authority[/path]`: no userinfo, no port, no IPv6 brackets.
fn host_of(rest: &str) -> &str {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or("");
    if let Some(v6) = authority.strip_prefix('[') {
        return v6.split(']').next().unwrap_or("");
    }
    authority.split(':').next().unwrap_or("")
}

fn cleartext_allowed(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
            IpAddr::V6(v6) => {
                let first = v6.segments()[0];
                v6.is_loopback()
                    || (first & 0xfe00) == 0xfc00 // unique-local fc00::/7
                    || (first & 0xffc0) == 0xfe80 // link-local fe80::/10
            }
        };
    }
    // A name that only looks like an address must not slip through as "single-label".
    if host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return false;
    }
    host == "localhost"
        || !host.contains('.')
        || [
            ".onion",
            ".localhost",
            ".local",
            ".lan",
            ".internal",
            ".home.arpa",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::check;

    #[test]
    fn https_is_always_accepted() {
        assert!(check("https://relay.example").is_ok());
        assert!(check("  HTTPS://Relay.Example:8443/ ").is_ok());
    }

    #[test]
    fn cleartext_to_the_internet_is_refused() {
        for url in [
            "http://relay.example",
            "http://relay.example:5002",
            "http://8.8.8.8:5002",
            "http://[2001:db8::1]:5002",
            // Userinfo must not be mistaken for the host.
            "http://localhost@relay.example",
            "http://127.0.0.1:80@relay.example/",
            // Not an onion address just because the label appears somewhere.
            "http://onion.example",
            "http://x.onion.example",
            // Numeric-looking names are not "single-label local names".
            "http://1234",
            "http://",
        ] {
            assert!(check(url).is_err(), "{url} should be refused");
        }
    }

    #[test]
    fn cleartext_stays_available_where_tls_adds_nothing() {
        for url in [
            "http://127.0.0.1:5002",
            "http://localhost:5002",
            "http://[::1]:5002",
            "http://192.168.1.20:5002",
            "http://10.0.0.5",
            "http://172.16.4.4:5002",
            "http://[fd12:3456::1]:5002",
            "http://nas:5002",
            "http://relay.local:5002",
            "http://relay.lan",
            "http://abcdefghijklmnop.onion",
        ] {
            assert!(check(url).is_ok(), "{url} should be accepted");
        }
    }

    #[test]
    fn an_address_without_a_scheme_is_refused() {
        assert!(check("relay.example").is_err());
        assert!(check("ftp://relay.example").is_err());
    }
}
