use crate::*;

/// Password-policy check, surfaced live in the create-account form.
#[tauri::command]
pub fn password_strength(password: String) -> StrengthView {
    let r = check_password(&password);
    StrengthView {
        acceptable: r.acceptable,
        problems: r.problems,
    }
}

/// Where the UI should start: is a relay configured, does a vault exist, are we unlocked.
#[tauri::command]
pub async fn app_status(state: tauri::State<'_, AppState>) -> Result<StatusView, String> {
    let s = state.inner.lock().await;
    Ok(StatusView {
        configured: s.config.is_some(),
        has_vault: s.vault_path().exists(),
        unlocked: s.account.is_some(),
        account_id: s.account.as_ref().map(|a| a.account_id().to_string()),
        base_url: s.config.as_ref().map(|c| c.base_url.clone()),
        revoked: s.account.is_some() && s.history.revoked(),
        private_relay: s.config.as_ref().is_some_and(|c| c.access_token.is_some()),
    })
}

/// The relay invite payload: everything a new member needs in one scan/paste — URL,
/// pinned KT key, and (for a private relay) the shared access token. Rendered as a QR
/// in settings; consumed by the connect screen's scan/paste path.
#[tauri::command]
pub async fn relay_invite(state: tauri::State<'_, AppState>) -> Result<String, String> {
    let s = state.inner.lock().await;
    let cfg = s.config.as_ref().ok_or("not configured")?;
    let mut v = serde_json::json!({
        "sona": "invite",
        "v": 1,
        "url": cfg.base_url,
        "kt": cfg.pinned_kt_key,
    });
    if let Some(token) = &cfg.access_token {
        v["token"] = serde_json::Value::String(token.clone());
    }
    Ok(v.to_string())
}

/// Does this relay gate new accounts behind an invite code (`CAP_INVITE_REGISTER`)?
/// The create-account screen shows the code field only when true.
#[tauri::command]
pub async fn registration_needs_invite(state: tauri::State<'_, AppState>) -> Result<bool, String> {
    let client = state
        .inner
        .lock()
        .await
        .client
        .clone()
        .ok_or("not configured")?;
    Ok(client
        .server_capabilities()
        .await
        .map(|caps| caps.iter().any(|c| c == client_core::CAP_INVITE_REGISTER))
        .unwrap_or(false))
}

/// Bootstrap helper for onboarding: fetch the relay's advertised KT public key so the user
/// can pre-fill the pin. The UI must warn that this value is to be confirmed out-of-band —
/// trusting it blindly defeats Key Transparency.
#[tauri::command]
pub async fn fetch_kt_pubkey(
    state: tauri::State<'_, AppState>,
    base_url: String,
    access_token: Option<String>,
) -> Result<String, String> {
    let token = access_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    // Before anything leaves the machine: this request already carries the access token.
    crate::cmd::relay_url::check(&base_url)?;
    // Honor an already-configured SOCKS proxy: the bootstrap fetch happening outside
    // Tor would leak the relay hostname and the user's IP before the pin is even set.
    let proxy = state.inner.lock().await.prefs.socks_proxy.clone();
    Client::fetch_kt_pubkey_via(base_url.trim(), token, proxy.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// The proxy setting an onion relay gets when none was chosen: Tor's default SOCKS
/// port (the `tor` daemon, and Orbot on Android), in the form the Settings field shows.
const TOR_PROXY_SETTING: &str = "socks5://127.0.0.1:9050";

/// Point the app at a relay and pin its KT public key. Persists `config.json` and builds
/// the client. Derives the WebSocket URL from the base URL.
#[tauri::command]
pub async fn configure(
    state: tauri::State<'_, AppState>,
    base_url: String,
    pinned_kt_key: String,
    access_token: Option<String>,
) -> Result<(), String> {
    let base_url = base_url.trim().trim_end_matches('/').to_string();
    let pinned_kt_key = pinned_kt_key.trim().to_string();
    let access_token = access_token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if base_url.is_empty() || pinned_kt_key.is_empty() {
        return Err("relay URL and pinned KT key are both required".into());
    }
    crate::cmd::relay_url::check(&base_url)?;
    let ws_url = base_url
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1)
        + "/v1/ws";
    let cfg = RelayConfig {
        base_url: base_url.clone(),
        ws_url: ws_url.clone(),
        pinned_kt_key: pinned_kt_key.clone(),
        access_token: access_token.clone(),
    };
    let mut s = state.inner.lock().await;
    // An onion relay is only reachable through Tor. The client would route it there
    // regardless (`client_core::TOR_DEFAULT_PROXY`), but making it the *setting* does
    // two things that matters to someone who picked an onion relay to hide their
    // address: it is visible and editable in Settings rather than implicit, and the
    // rest of the app's traffic — the update check, which talks to a different host —
    // follows it instead of going out directly.
    if client_core::is_onion_url(&base_url) && s.prefs.socks_proxy.is_none() {
        s.prefs.socks_proxy = Some(TOR_PROXY_SETTING.to_string());
        s.save_prefs()?;
    }
    // Owner-only: this carries the relay's shared access token (SP-15).
    crate::privfile::write_private(
        &s.config_path(),
        &serde_json::to_vec_pretty(&cfg).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    // What the old client still waits to post gives up instead of going out the old way.
    if let Some(old) = s.client.take() {
        old.retire();
    }
    s.client = Some(Arc::new(
        Client::with_access_token(base_url, ws_url, pinned_kt_key, access_token)
            .with_proxy(s.prefs.socks_proxy.clone()),
    ));
    s.config = Some(cfg);
    // What the last relay answered says nothing about this one.
    if s.prefs.relay_multi_device.take().is_some() {
        s.save_prefs()?;
    }
    Ok(())
}

/// Current SOCKS proxy setting (`None` = direct).
#[tauri::command]
pub async fn socks_proxy(state: tauri::State<'_, AppState>) -> Result<Option<String>, String> {
    Ok(state.inner.lock().await.prefs.socks_proxy.clone())
}

/// Set or clear the SOCKS5 proxy (Tor/Orbot) for every relay connection. Persists the
/// pref, rebuilds the client, and — when a session is unlocked — restarts the
/// subscriber so the new route applies immediately (the old task stops via its watch
/// channel; in-flight sockets on the old route die with it).
#[tauri::command]
pub async fn set_socks_proxy(
    state: tauri::State<'_, AppState>,
    proxy: Option<String>,
) -> Result<(), String> {
    let proxy = proxy
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());
    if let Some(p) = &proxy {
        let rest = p
            .strip_prefix("socks5h://")
            .or_else(|| p.strip_prefix("socks5://"))
            .unwrap_or(p);
        // host:port, both non-empty, port numeric — catches pasted garbage early
        // without trying to be a full URL parser.
        let ok = matches!(rest.rsplit_once(':'), Some((h, port)) if !h.is_empty()
            && !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()));
        if !ok {
            return Err("expected socks5://host:port (e.g. socks5://127.0.0.1:9050)".into());
        }
    }
    let mut s = state.inner.lock().await;
    // Turning the proxy off under an onion relay would not make the relay reachable —
    // it would only take the update check (and anything else that follows this
    // setting) off Tor while the relay traffic stays on it. Say so instead.
    if proxy.is_none()
        && s.config
            .as_ref()
            .is_some_and(|c| client_core::is_onion_url(&c.base_url))
    {
        return Err(
            "this relay is a .onion address and can only be reached through Tor —              change the proxy address instead of turning it off"
                .into(),
        );
    }
    s.prefs.socks_proxy = proxy;
    s.save_prefs()?;
    if let Some(cfg) = s.config.clone() {
        // Nothing still waiting may go out around (or through) the proxy as it was.
        if let Some(old) = s.client.take() {
            old.retire();
        }
        s.client = Some(Arc::new(
            Client::with_access_token(
                cfg.base_url,
                cfg.ws_url,
                cfg.pinned_kt_key,
                cfg.access_token,
            )
            .with_proxy(s.prefs.socks_proxy.clone()),
        ));
        if s.account.is_some() {
            crate::runtime::spawn_subscriber(&state.inner, &mut s);
        }
    }
    Ok(())
}

/// Create a new account, register it, seal the vault + empty history to disk, and start
/// the live poll. Returns the new account id.
#[tauri::command]
pub async fn create_account(
    state: tauri::State<'_, AppState>,
    username: String,
    password: String,
    invite_code: Option<String>,
) -> Result<String, String> {
    let username = username.trim().to_string();
    let invite_code = invite_code
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty());
    crate::diag!("[create] start (deriving vault key + device binding)");
    let dk = device_key_or_create();
    crate::diag!(
        "[create] device key: {}",
        if dk.is_some() { "bound" } else { "none" }
    );
    let (mut account, _vault) =
        create_account_with_username_bound(&username, &password, dk.as_ref())
            .map_err(|e| e.to_string())?;
    crate::diag!("[create] vault sealed; registering with relay");
    let mut s = state.inner.lock().await;
    let client = s.client.clone().ok_or("not configured")?;
    // `register` advances the ratchet (mints one-time keys); persist happens below.
    client
        .register_with_invite(&mut account, 20, invite_code.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    crate::diag!("[create] registered");
    match super::unlock_steps::probe_multi_device(&client).await {
        Some(multi) => super::unlock_steps::remember_multi_device(&mut s, multi),
        None => s.multi_device = false,
    }
    let id = account.account_id().to_string();
    let my_key = account.ratchet_ref().identity_key();
    s.account = Some(account);
    s.history = History::new();
    // A freshly created account is its own primary — seed the self key (see
    // `install_unlocked_account`).
    s.history.set_self_primary_key(&my_key);
    s.persist()?;
    spawn_subscriber(&state.inner, &mut s);
    drop(s);
    // First launch is the moment the delivery-mode default matters most: resolve it now
    // (mirrors `finish_unlock` — without this, a fresh account keeps "connection" until
    // the next app restart even when the relay supports push). The push registration
    // also kicks the FCM token fetch, whose arrival re-runs the auto-default.
    spawn_push_registration(&state.inner);
    {
        let inner = state.inner.clone();
        eng().spawn(async move {
            maybe_auto_delivery_mode(&inner).await;
        });
    }
    Ok(id)
}

/// Shared tail of every unlock path (password / PIN / biometric / auto): load history,
/// top up one-time keys, install the account, persist, start live delivery (main mailbox
/// plus former-username alias mailboxes). Any successful unlock resets the PIN counter.
pub(crate) async fn finish_unlock(
    inner: &Arc<Mutex<Session>>,
    s: &mut Session,
    account: Account,
) -> Result<String, String> {
    let id = install_unlocked_account(inner, s, account).await?;
    spawn_subscriber(inner, s);
    // Delivery mode C+P / P: (re-)register the push endpoint — idempotent upsert, and
    // it self-heals a rotated FCM token (§6.4 token lifecycle).
    spawn_push_registration(inner);
    // No mode ever chosen in settings? Resolve the default now that the relay's
    // capabilities and this device's push transports can actually be probed.
    {
        let inner = inner.clone();
        eng().spawn(async move {
            maybe_auto_delivery_mode(&inner).await;
        });
    }
    // Who may ring this device while it is locked, distilled from the state that just
    // came out of the vault.
    refresh_call_screen(s);
    // Pick the call-control store back up: its tombstones are what stop a call that ended
    // while this process was gone from ringing again, and reconciliation takes down a ring
    // this device died holding.
    load_call_store(s);
    // Make sure this device can be rung while locked: mint/keep its call-control key and
    // put the current one on the relay's shelf. Off-lock, best effort — a device with no
    // key store simply has no capsule identity.
    if let Some(client) = s.client.clone() {
        let inner = inner.clone();
        eng().spawn(async move {
            ensure_call_identity(&inner, &client).await;
            // Pin the rosters this device needs to *screen* an incoming call, and rebuild
            // the index from them (E-1).
            //
            // `refresh_call_screen` above rebuilds the index faithfully — from rosters that
            // a receive-only device never had, because a roster was pinned by exactly one
            // call site and that site is reached only when this device *places* a call. So
            // the index stayed empty, every capsule was refused as unplaceable, and the
            // locked ring had nothing behind it. Confirmed on a device 2026-07-31: a single
            // outgoing call was the whole difference between a dead notification and a real,
            // answerable ring. This is the path a device that only receives calls runs.
            warm_call_screen(&inner, &client).await;
            // Anything the call-control mailbox collected while this device was locked
            // (or down) converges with call state now, before it can ring stale.
            drain_call_capsules(&inner, &client).await;
        });
    }
    // An answer this device accepted while locked: now that the vault is open, finish it
    // — but only for that exact call, and only if it is still live.
    if s.pending_unlock.is_some() {
        let inner = inner.clone();
        eng().spawn(async move {
            resume_pending_unlock(&inner).await;
        });
    }
    // A primary-transfer offer (or a half-finished accept) survived the restart —
    // surface it again so the user can accept/retry.
    if s.history.pending_promotion().is_some() {
        eng().emit("primary_transfer", ());
    }
    // A revocation observed before the restart: re-surface the lockout immediately (the
    // delivery loop would also rediscover it, but only after a network round-trip).
    if s.history.revoked() {
        eng().emit("revoked", ());
    }
    Ok(id)
}

/// The longest one network step of an unlock may take (see [`super::unlock_steps`]).
#[cfg(not(test))]
pub(crate) const UNLOCK_STEP: std::time::Duration = std::time::Duration::from_secs(10);
#[cfg(test)]
pub(crate) const UNLOCK_STEP: std::time::Duration = std::time::Duration::from_secs(1);

pub(crate) fn unlock_step_late(what: &str) {
    crate::diag!(
        "[unlock] the relay did not answer ({what}) within {UNLOCK_STEP:?}: left for later"
    );
}

/// The delivery-agnostic half of an unlock: load + install history and the account,
/// persist. Shared by the interactive unlock paths (which then start the full subscriber)
/// and the headless push drain (which starts a drain loop instead). Waits on no network:
/// the relay's steps (capabilities, self-audit, key top-up) run beside the unlock, off the
/// session lock ([`super::unlock_steps`]).
pub(crate) async fn install_unlocked_account(
    inner: &Arc<Mutex<Session>>,
    s: &mut Session,
    account: Account,
) -> Result<String, String> {
    // Load encrypted history (fail-soft to empty on a bad/missing blob).
    let mut history = match std::fs::read(s.history_path()) {
        Ok(hist_blob) => History::open(&account.data_key(), &hist_blob),
        Err(_) => History::new(),
    };
    // On the primary (which includes every single-device account) our own identity key IS
    // the account primary key. Seed it so History::apply can recognize "us" in a group
    // epoch (kick/re-add detection) without waiting for a multi-device selfsync to run —
    // on a single-device account no selfsync ever runs, so this is the only seed.
    if history.is_primary_device() {
        history.set_self_primary_key(&account.ratchet_ref().identity_key());
    }
    let id = account.account_id().to_string();
    s.account = Some(account);
    s.history = history;
    s.unlock_seq = s.unlock_seq.wrapping_add(1);
    // How everything is sent depends on it: the relay's last answer, or (none kept yet) a
    // bounded ask.
    super::unlock_steps::install_multi_device(s).await;
    if s.prefs.pin_attempts != 0 {
        s.prefs.pin_attempts = 0;
        let _ = s.save_prefs();
    }
    s.persist()?;
    // Locked-state generics ("You may have new messages", the generic ring) are now
    // superseded: the subscriber/drain this unlock starts produces the real, leveled
    // notifications. A generic ring left ringing past this point reads as a second
    // incoming call (§7.4).
    eng().clear_generics();
    super::unlock_steps::spawn(inner, s.unlock_seq);
    Ok(id)
}

/// Unlock the on-disk vault with the password, load history, top up one-time keys, and
/// start the live poll. Returns the account id.
#[tauri::command]
pub async fn unlock(state: tauri::State<'_, AppState>, password: String) -> Result<String, String> {
    let mut s = state.inner.lock().await;
    let blob = std::fs::read(s.vault_path()).map_err(|_| "no vault on this device")?;
    let account =
        unlock_bound(&password, device_key().as_ref(), &blob).map_err(|e| e.to_string())?;
    finish_unlock(&state.inner, &mut s, account).await
}

/// Drop the unlocked identity from memory and stop the poller. The sealed vault stays on
/// disk; the relay config stays configured.
#[tauri::command]
pub async fn lock(state: tauri::State<'_, AppState>) -> Result<(), String> {
    // The connection state is `do_lock`'s to set: it is the only place that knows whether
    // the process hold was kept for a wake transport (E-2), and overriding it here with a
    // blanket `Off` is what made "locked" and "unreachable" the same thing.
    do_lock(&state.inner).await;
    Ok(())
}

/// Must the foreground process hold survive a lock? (E-2, `internal/CALL_PLAN.md` §9)
///
/// A locked vault has no session and no socket, so the hold buys nothing *for messages*.
/// It buys the one thing that still matters: a process an incoming-call wake can reach.
/// Dropping it unconditionally is what turned "locked" into "unreachable" — the caller
/// rang out while the phone produced no ring, no notification and no missed call.
///
/// `push_endpoint` is the honest condition rather than the mode string alone. Mode `c`
/// unregisters its endpoint, so a locked `c` device really cannot be reached until the user
/// unlocks, and holding a foreground service (and its persistent notification) open to
/// imply otherwise is exactly the dishonesty §4.5 forbids. Mode `p` never holds one.
pub(crate) fn keep_hold_while_locked(prefs: &Prefs) -> bool {
    prefs.delivery_mode != "p" && prefs.push_endpoint.is_some()
}

/// The lock itself — shared by the command and the engine's background auto-lock
/// (the UI-side idle timer freezes when the webview is backgrounded; see §7.3).
pub(crate) async fn do_lock(inner: &Arc<Mutex<Session>>) {
    // A call ends here as a hang-up ends it, while there is still a key to seal its end
    // with. A connected 1:1 call was told anyway — its room closes with it — but one
    // waiting on its resume ("reconnecting…") has no room, and a group call's members hear
    // a closed leg as a drop: without a terminal each waited out its window, up to two
    // minutes. Whichever is here; the rest of the lock then finds nothing of it.
    let _ = call_hangup_inner(inner).await;
    let _ = group_call_hangup_inner(inner).await;
    let mut s = inner.lock().await;
    // What the outbox holds — those ends included — goes out without the vault, and leaves
    // it: nothing of it is posted a second time at the next unlock.
    crate::outbox::hand_over_at_lock(inner, &mut s);
    s.account = None;
    s.history = History::new();
    s.last_presence_ok = None;
    // Locking mid-call hangs up: the session keys leave memory, so must the call's.
    if let Some(call) = s.call.take() {
        let _ = call.stop.send(true);
        eng().end_system_call(&call.ring_handle, telecom::cause::LOCAL);
    }
    if let Some(offer) = s.incoming.take() {
        eng().cancel_ring(&offer.ring_handle, "");
    }
    if let Some(pending) = s.claiming.take().or_else(|| s.answering.take()) {
        eng().end_system_call(&pending.offer.ring_handle, telecom::cause::LOCAL);
    }
    if let Some(rc) = s
        .reconnect
        .take()
        .or_else(|| s.resuming.take().map(|r| r.rc))
    {
        eng().end_system_call(&rc.ring_handle, telecom::cause::LOCAL);
    }
    // The capsule layer's view goes with it: pending rings belong to calls that just
    // ended, and cached peer call keys are re-warmed at the next call. The sealed store
    // stays on disk — its tombstones are what stop a late offer ringing after a restart.
    // A call start that was mid-flight is over: its claim buffer names ids that will never
    // have an `s.call` now (E-6).
    s.outgoing_setup = None;
    s.call_store.rings.clear();
    s.mark_calls_dirty();
    save_call_store(&mut s);
    s.call_bindings.clear();
    if let Some(gc) = s.group_call.take() {
        crate::call::group_end::log_group_end(&gc, "the vault locked");
        let _ = gc.stop.send(true);
        eng().end_system_call(&gc.ring_handle, telecom::cause::LOCAL);
    }
    if let Some(offer) = s.group_incoming.take() {
        eng().cancel_ring(&offer.ring_handle, "");
    }
    if let Some(pending) = s.group_claiming.take() {
        eng().end_system_call(&pending.offer.ring_handle, telecom::cause::LOCAL);
    }
    if let Some(start) = s.group_starting.take() {
        eng().end_system_call(&start.ring_handle, telecom::cause::LOCAL);
    }
    // What we knew of calls running without us — and the rooms held for them — goes too.
    crate::call::group_seen::clear(&mut s);
    if let Some(stop) = s.stop.take() {
        let _ = stop.send(true); // the live-delivery task exits promptly
    }
    // E-2. Closing the vault closes the *session*. It must not also close this device's
    // ability to **receive a wake** (`internal/CALL_PLAN.md` §9).
    //
    // This used to drop the foreground service unconditionally, on the reasoning that a
    // locked app has nothing to deliver — and the push registration was deliberately left
    // in place so a wake could still arrive and surface an honest generic. On a real
    // device it did not: with no session, no socket and now no foreground component,
    // Android reclaimed the process, and an incoming call produced nothing at all. No
    // ring, no notification, no missed call, while the caller rang out believing the phone
    // was ringing. That is a worse failure than any degraded ring.
    //
    // So the hold survives the lock wherever a wake is the transport. `push_endpoint` is
    // the exact condition: mode `c` unregisters it, so this is false there and the service
    // still stops — with no socket and no push, a locked `c` device genuinely cannot be
    // reached until the user unlocks, and claiming otherwise with a persistent
    // notification would be the dishonesty §4.5 forbids.
    if keep_hold_while_locked(&s.prefs) {
        eng().set_conn_state(notifier::ConnState::LockedWakeable);
    } else {
        delivery_service::set_background_delivery(false);
        eng().set_conn_state(notifier::ConnState::Off);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// E-2: locking the vault must not make the device unreachable.
    ///
    /// `do_lock` used to stop the foreground service unconditionally, and the comment said
    /// why — no session, no delivery, let Android reclaim the process — with the push
    /// registration deliberately left in place so a wake could still arrive. On a real
    /// device it did not. With no session, no socket and no foreground component, the
    /// process was reclaimed and an incoming call produced *nothing*: no ring, no
    /// notification, no missed call, while the caller rang out believing the phone rang.
    ///
    /// Measured 2026-07-31: the relay recorded the offer and the capsule for both callee
    /// devices, and the phone's logcat over the whole window contained zero Sona lines.
    #[test]
    fn locking_keeps_the_process_hold_exactly_when_a_wake_can_reach_it() {
        let wakeable = Prefs {
            delivery_mode: "cp".into(),
            push_endpoint: Some("fcm:token".into()),
            ..Prefs::default()
        };
        assert!(
            keep_hold_while_locked(&wakeable),
            "connection+push with a registered endpoint: the wake is the transport, and it \
             needs a process to reach"
        );

        // Mode `c` unregisters its endpoint. A locked `c` device genuinely cannot be
        // reached until the user unlocks, and holding a foreground service open to imply
        // otherwise would be the dishonesty §4.5 forbids.
        let connection_only = Prefs {
            delivery_mode: "c".into(),
            push_endpoint: None,
            ..Prefs::default()
        };
        assert!(!keep_hold_while_locked(&connection_only));

        // Mode `p` never holds a persistent service in the first place.
        let push_only = Prefs {
            delivery_mode: "p".into(),
            push_endpoint: Some("fcm:token".into()),
            ..Prefs::default()
        };
        assert!(!keep_hold_while_locked(&push_only));

        // The registration is what makes the hold worth keeping — a mode that *wants* push
        // but has no endpoint yet has nothing to be woken through.
        let no_endpoint_yet = Prefs {
            delivery_mode: "cp".into(),
            push_endpoint: None,
            ..Prefs::default()
        };
        assert!(!keep_hold_while_locked(&no_endpoint_yet));
    }
}
