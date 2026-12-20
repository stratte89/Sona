//! A group call's event pump: what its media engine reports, turned into the page's
//! `group_call` events and the session's state — and the call cleared when the engine ends.
//!
//! The same pump runs behind both engines. The voice-only one (`run_group_call`, the
//! engine with group sharing off) reports a member's leg coming and going and its own end;
//! with the flag off the page is told exactly what v0.1.69 told it. The group media engine
//! (`groupshare::run`) reports members' streams, what each sharer serves us, and who
//! receives our share as well; those become `member_stream`, `share_reach` and the
//! extended `peer_connected`/`peer_left`.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use client_core::groupcall::GroupCallEvent;
use client_core::groupshare::api::GroupMediaEvent;
use client_core::groupshare::{PeerCaps, GROUP_SHARE_CAP};
use client_core::media::{MediaToggles, Track};
use tokio::time::Instant;

use super::group_stage::{Ended, GroupStage, StreamEnd};
use crate::*;

/// How long a member whose leg dropped is shown as reconnecting before the page is told
/// they are gone (`peer_left` "lost"): the 1:1 resume window, and the time the delivery
/// socket is kept urgent for a dropped pair (`group_recover::peer_left`). The pair's
/// recovery may go on longer; if it brings them back, `peer_connected` says so.
pub(crate) const RECONNECTING_WINDOW: Duration = Duration::from_secs(120);

/// How long a member's dropped leg goes unannounced to the page (group sharing on): a
/// member who hangs up loses their leg a moment before their leave arrives, and the
/// starter's hang-up — the call's end — the same. Announced at once, each showed
/// "reconnecting…" just before "X left" or the call's end (seen on real app instances). A
/// leave or the end within this says it instead; a real drop is shown this much later.
/// Under the page's wait for the reason of a stream's off marker (`OFF_WAIT_MS` in
/// 89-groupstage.js, 800 ms: the engine's marker comes at the drop), or a share's tile
/// would go instead of waiting as reconnecting.
pub(crate) const DROP_GRACE: Duration = Duration::from_millis(500);

/// An engine's event, as the pump reads it.
pub(crate) trait PumpEvent: Send + 'static {
    fn into_media(self) -> GroupMediaEvent;
}

impl PumpEvent for GroupCallEvent {
    fn into_media(self) -> GroupMediaEvent {
        match self {
            GroupCallEvent::PeerConnected { peer_key } => {
                GroupMediaEvent::PeerConnected { peer_key }
            }
            GroupCallEvent::PeerLeft { peer_key } => GroupMediaEvent::PeerLeft { peer_key },
            GroupCallEvent::Ended => GroupMediaEvent::Ended,
        }
    }
}

impl PumpEvent for GroupMediaEvent {
    fn into_media(self) -> GroupMediaEvent {
        self
    }
}

/// Everything the pump of one call works with.
pub(crate) struct Pump {
    pub(crate) inner: Arc<Mutex<Session>>,
    pub(crate) client: Arc<Client>,
    pub(crate) call_instance: String,
    /// The install of the call whose engine this is (`GroupCallCtl::install`). Once it is
    /// not the session's call any more — hung up, ended, and maybe installed again by a
    /// return — what its engine still says is about nothing.
    pub(crate) install: u64,
    pub(crate) ring_id: String,
    pub(crate) connected: Arc<StdMutex<HashMap<String, String>>>,
    pub(crate) gains: client_core::groupcall::PeerGains,
    pub(crate) caps: PeerCaps,
    pub(crate) stage: GroupStage,
    pub(crate) toggles: MediaToggles,
    /// The page's frame channel: the off marker of a stream that ended.
    pub(crate) ui: media_shell::UiChannel,
    /// Group sharing is on (`SONA_GROUP_SHARE`). Off, the page hears v0.1.69's events.
    pub(crate) on: bool,
    /// [`RECONNECTING_WINDOW`] (tests shorten it).
    pub(crate) window: Duration,
    /// [`DROP_GRACE`] (tests shorten it).
    pub(crate) drop_grace: Duration,
}

/// A member's leg that ended, not yet announced to the page ([`DROP_GRACE`]).
struct PendingDrop {
    due: Instant,
    peer_key: String,
    username: String,
    /// When the leg ended.
    at: Instant,
}

impl Pump {
    /// Run until the engine ends (or its channel closes).
    pub(crate) async fn run<E: PumpEvent>(
        self,
        mut events: tokio::sync::mpsc::UnboundedReceiver<E>,
    ) {
        let mut drops: Vec<PendingDrop> = Vec::new();
        loop {
            let lapse = self.stage.next_lapse();
            let due = drops.iter().map(|d| d.due).min();
            let ev = tokio::select! {
                ev = events.recv() => match ev {
                    Some(ev) => ev.into_media(),
                    None => break,
                },
                _ = tokio::time::sleep_until(lapse.unwrap_or_else(Instant::now)), if lapse.is_some() => {
                    self.lapsed();
                    continue;
                }
                _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    let now = Instant::now();
                    let (ready, rest): (Vec<_>, Vec<_>) =
                        std::mem::take(&mut drops).into_iter().partition(|d| d.due <= now);
                    drops = rest;
                    for drop in ready {
                        self.announce_drop(drop).await;
                    }
                    continue;
                }
            };
            if !self.handle(ev, &mut drops).await {
                break;
            }
        }
    }

    /// One event. `false`: the call is over here, stop.
    async fn handle(&self, ev: GroupMediaEvent, drops: &mut Vec<PendingDrop>) -> bool {
        if !matches!(ev, GroupMediaEvent::Ended) && !self.mine().await {
            return true;
        }
        match ev {
            GroupMediaEvent::PeerConnected { peer_key } => self.peer_connected(&peer_key).await,
            GroupMediaEvent::PeerLeft { peer_key } => {
                drops.extend(self.left(&peer_key).await);
                true
            }
            GroupMediaEvent::Ended => {
                self.ended().await;
                false
            }
            // Only the group media engine says any of these, and only with the flag on.
            _ if !self.on => true,
            GroupMediaEvent::Capable { peer_key } => {
                self.capable(&peer_key).await;
                true
            }
            GroupMediaEvent::PeerTrack {
                peer_key,
                track,
                on,
            } => {
                self.track(&peer_key, track, on).await;
                true
            }
            GroupMediaEvent::Serving {
                peer_key,
                track,
                layer,
                reduced,
            } => {
                if let Some(event) = self.stage.serving(&peer_key, track, layer, reduced) {
                    eng().emit("group_call", event);
                }
                true
            }
            GroupMediaEvent::Viewers {
                full,
                thumb,
                limited,
            } => {
                self.stage.set_viewers(full, thumb, limited);
                self.reach().await;
                true
            }
        }
    }

    /// Its install is the session's call.
    async fn mine(&self) -> bool {
        let s = self.inner.lock().await;
        s.group_call
            .as_ref()
            .is_some_and(|g| g.is(&self.call_instance, self.install))
    }

    /// A member's leg is up.
    async fn peer_connected(&self, peer_key: &str) -> bool {
        {
            let mut s = self.inner.lock().await;
            let transition = s.calls().registry.transition(
                &self.call_instance,
                &self.ring_id,
                client_core::callstate::CallPhase::Active,
                now_secs(),
            );
            // A call we came back to keeps our ring's tombstone (we declined it, missed it,
            // left it): the registry does not decide its legs (`group_rejoin`).
            let rejoined = s
                .group_call
                .as_ref()
                .is_some_and(|g| g.is(&self.call_instance, self.install) && g.rejoin.is_some());
            if !rejoined
                && !matches!(
                    transition,
                    client_core::callstate::TransitionDecision::Applied
                        | client_core::callstate::TransitionDecision::Duplicate
                )
            {
                if let Some(gc) = s
                    .group_call
                    .take_if(|g| g.is(&self.call_instance, self.install))
                {
                    super::group_end::log_group_end(&gc, "its ring is no longer active here");
                    let _ = gc.stop.send(true);
                }
                let _ = record_call_terminal(
                    &mut s,
                    &self.call_instance,
                    &self.ring_id,
                    client_core::callstate::CallTerminalReason::TransportError,
                );
                eng().emit("group_call", serde_json::json!({ "kind": "ended" }));
                return false;
            }
        }
        // A working leg: the member's budget is whole again, any recovery of the pair
        // stops, and it counts as connected (the first one: the call connected — its
        // `clock`).
        let username = super::group_recover::mark_heard(
            &mut *self.inner.lock().await,
            &self.call_instance,
            peer_key,
        );
        // Apply this member's remembered volume now that the leg has a name to look it up
        // by. Until this point they play as sent, which is a frame or two — the event lands
        // with their audio.
        {
            let s = self.inner.lock().await;
            let gain = s.history.voice_gain(&username);
            if gain != client_core::call::GAIN_UNITY {
                self.gains.set(peer_key, gain);
            }
        }
        // With group sharing on, it says whether this member can see a share.
        super::group_share::emit_peer_connected(
            &self.inner,
            &self.call_instance,
            peer_key,
            &username,
            self.on,
        )
        .await;
        if self.on {
            self.stage.heard(peer_key, &username);
            self.reach_if_sharing().await;
        }
        true
    }

    /// A member's leg ended: a leave (their terminal is in) or a drop, which the pair's
    /// recovery brings back — announced after [`DROP_GRACE`] (the one returned).
    async fn left(&self, peer_key: &str) -> Option<PendingDrop> {
        let (username, nobody) = {
            let mut connected = self.connected.lock().unwrap();
            let username = connected.remove(peer_key);
            (username, connected.is_empty())
        };
        // Nobody heard any more: unless a pair comes back, the call's connected time for
        // this device stops here — time alone in it, or waiting for members who never
        // return, is not.
        if nobody {
            let s = self.inner.lock().await;
            if let Some(gc) = s
                .group_call
                .as_ref()
                .filter(|g| g.is(&self.call_instance, self.install))
            {
                gc.clock.lost();
            }
        }
        super::group_recover::peer_left(
            &self.inner,
            &self.client,
            &self.call_instance,
            peer_key,
            username.clone(),
        )
        .await;
        // Its member is still heard on another device (the call moved there): nobody left.
        if username
            .as_deref()
            .is_some_and(|name| self.elsewhere(peer_key, name))
        {
            self.moved(peer_key).await;
            return None;
        }
        if !self.on {
            eng().emit(
                "group_call",
                serde_json::json!({
                    "kind": "peer_left",
                    "username": username.unwrap_or_default(),
                }),
            );
            return None;
        }
        let departed = match &username {
            Some(name) => self.departed(name).await.unwrap_or(true),
            None => false,
        };
        match username {
            // A drop, as far as we know yet: said after the grace, unless a leave or the
            // call's end has said otherwise by then (`announce_drop`).
            Some(username) if !departed => {
                let at = Instant::now();
                Some(PendingDrop {
                    due: at + self.drop_grace,
                    peer_key: peer_key.to_string(),
                    username,
                    at,
                })
            }
            username => {
                self.announce_left(peer_key, username, departed).await;
                None
            }
        }
    }

    /// Whether `name` has left this install of the call (their terminal is in); `None`
    /// when the install is not the session's call any more.
    async fn departed(&self, name: &str) -> Option<bool> {
        self.inner
            .lock()
            .await
            .group_call
            .as_ref()
            .filter(|g| g.is(&self.call_instance, self.install))
            .map(|g| g.departed.contains(name))
    }

    /// A leg that ended and that the page hears of now: a leave (`departed`), or one never
    /// heard (no name: "dropped", nothing to wait for).
    async fn announce_left(&self, peer_key: &str, username: Option<String>, departed: bool) {
        let why = if departed {
            Ended::Left
        } else {
            Ended::Dropped
        };
        self.ended_streams(self.stage.member_off(peer_key, why));
        eng().emit(
            "group_call",
            serde_json::json!({
                "kind": "peer_left",
                "username": username.unwrap_or_default(),
                "reason": why.word(),
            }),
        );
        self.reach_if_sharing().await;
    }

    /// [`DROP_GRACE`] after a member's leg ended: still a drop — the call goes on here,
    /// they have not left (their leave told the page itself: `member_left`), and they are
    /// not back — so the page hears it: their streams end "dropped", they are reconnecting.
    async fn announce_drop(&self, drop: PendingDrop) {
        let PendingDrop {
            peer_key,
            username,
            at,
            ..
        } = drop;
        if self.departed(&username).await != Some(false)
            || self.connected.lock().unwrap().contains_key(&peer_key)
        {
            return;
        }
        // Their other device came up meanwhile: the call moved, nobody is reconnecting.
        if self.elsewhere(&peer_key, &username) {
            self.moved(&peer_key).await;
            return;
        }
        self.ended_streams(self.stage.member_off(&peer_key, Ended::Dropped));
        self.stage.dropped(&peer_key, &username, at + self.window);
        eng().emit(
            "group_call",
            serde_json::json!({ "kind": "peer_left", "username": username, "reason": "dropped" }),
        );
        self.reach_if_sharing().await;
    }

    /// Whether `username`'s account is heard in the call on a device other than `peer_key`.
    fn elsewhere(&self, peer_key: &str, username: &str) -> bool {
        self.connected
            .lock()
            .unwrap()
            .iter()
            .any(|(key, name)| key != peer_key && name == username)
    }

    /// A member's device whose leg ended while the member is heard on another of theirs (the
    /// call moved there: `group_takeover`): what it was sharing ended, and that is all — no
    /// leave, no drop, nothing for the page's member list. (With group sharing off, nothing.)
    async fn moved(&self, peer_key: &str) {
        if !self.on {
            return;
        }
        self.ended_streams(self.stage.member_off(peer_key, Ended::Stopped));
        self.reach_if_sharing().await;
    }

    /// The engine stopped: the call is over here.
    async fn ended(&self) {
        let mut s = self.inner.lock().await;
        if let Some(gc) = s
            .group_call
            .take_if(|g| g.is(&self.call_instance, self.install))
        {
            super::group_end::log_group_end(&gc, "the media engine stopped");
            log_group_call_end(&mut s, &gc.group_id, true, &gc.clock);
            eng().emit("group_call", serde_json::json!({ "kind": "ended" }));
            // Nobody was told we left: the call goes on without us, joinable.
            super::group_seen::engine_stopped(&mut s, &gc);
        }
    }

    /// A member device proved `gshare1` on its leg though no offer of its said so: known
    /// from now on as if one had, and the page told.
    async fn capable(&self, peer_key: &str) {
        if !self.caps.group_share(peer_key) {
            let mut caps = self.caps.get(peer_key).unwrap_or_default();
            caps.push(GROUP_SHARE_CAP.to_string());
            self.caps.learn(peer_key, &caps);
        }
        let username = self.connected.lock().unwrap().get(peer_key).cloned();
        if let Some(username) = username {
            eng().emit(
                "group_call",
                super::group_share::peer_connected_event(&username, Some(true), true),
            );
        }
        self.reach_if_sharing().await;
    }

    /// A member announced or withdrew a track.
    async fn track(&self, peer_key: &str, track: Track, on: bool) {
        if on {
            let username = self.name(peer_key).await;
            if let Some(event) = self.stage.track_on(peer_key, &username, track, now_ms()) {
                eng().emit("group_call", event);
            }
        } else if let Some(end) = self.stage.track_off(peer_key, track, Ended::Stopped) {
            self.ended_streams(vec![end]);
        }
    }

    /// Streams that ended: the page told, and their tiles taken down on the channel too
    /// (the engine says so as well; whichever comes first takes the tile down).
    fn ended_streams(&self, ended: Vec<StreamEnd>) {
        for end in ended {
            eng().emit("group_call", end.event);
            media_shell::stream_off(&self.ui, end.id);
        }
    }

    /// Reconnecting members whose window ran out without them coming back: gone, as far as
    /// the page is concerned.
    fn lapsed(&self) {
        let in_call: HashSet<String> = self.connected.lock().unwrap().values().cloned().collect();
        for username in self.stage.lapsed(Instant::now(), &in_call) {
            eng().emit(
                "group_call",
                serde_json::json!({ "kind": "peer_left", "username": username, "reason": "lost" }),
            );
        }
    }

    /// Our share's reach, when we are sharing (membership changed).
    async fn reach_if_sharing(&self) {
        if self
            .toggles
            .screen_on
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.reach().await;
        }
    }

    /// `share_reach`: who sees our share, who cannot (older versions), who is held on the
    /// thumbnail.
    async fn reach(&self) {
        let s = self.inner.lock().await;
        let connected = self.connected.lock().unwrap().clone();
        let mut event = self.stage.reach(
            |key| self.name_in(&s, &connected, key),
            cant(&connected, &self.caps),
        );
        event["kind"] = "share_reach".into();
        drop(s);
        eng().emit("group_call", event);
    }

    async fn name(&self, key: &str) -> String {
        let s = self.inner.lock().await;
        let connected = self.connected.lock().unwrap().clone();
        self.name_in(&s, &connected, key)
    }

    /// The page's name for a member device: the one its leg connected as, else the
    /// group's, else (as `mark_heard`) the key's first characters.
    fn name_in(&self, s: &Session, connected: &HashMap<String, String>, key: &str) -> String {
        connected
            .get(key)
            .cloned()
            .or_else(|| super::auth::member_username(&s.history, key))
            .unwrap_or_else(|| key.chars().take(8).collect())
    }
}

/// The members in the call whose device in it cannot see shares (it said so: an older
/// version). A member whose device has not said is in neither list.
pub(crate) fn cant(connected: &HashMap<String, String>, caps: &PeerCaps) -> Vec<String> {
    let members = super::group_share::member_caps(connected, caps);
    let mut cant: Vec<String> = members
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(_, can)| can.as_bool() == Some(false))
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default();
    cant.sort();
    cant
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A member left the call (their terminal, under the session lock): their stream ids go
/// back, a later offer of theirs is their newest word whatever its stamp (they are joining
/// afresh), and — with group sharing on — the page hears that their streams ended
/// ("left"), and, if their leg had already dropped, that they left (`peer_left` "left": a
/// "dropped" it was told earlier was not a blip).
/// `device_only`: another device of the member's is in the call — only this device's streams
/// end ("stopped"); the member did not leave.
pub(crate) fn member_left(
    call: &mut GroupCallCtl,
    member_key: &str,
    username: &str,
    device_only: bool,
) {
    // (A call on the group media engine is one the feature started.)
    let on = client_core::groupshare::enabled() || call.stage.media();
    if device_only {
        call.caps_seen.remove(member_key);
        let mut ended = call.stage.member_off(member_key, Ended::Stopped);
        ended.extend(call.stage.release_member(member_key));
        if on {
            for end in ended {
                eng().emit("group_call", end.event);
                media_shell::stream_off(&eng().media_ui, end.id);
            }
        }
        return;
    }
    member_left_in(call, member_key, username, on, &eng().media_ui)
}

pub(crate) fn member_left_in(
    call: &mut GroupCallCtl,
    member_key: &str,
    username: &str,
    on: bool,
    ui: &media_shell::UiChannel,
) {
    call.caps_seen.remove(member_key);
    let ended = call.stage.release_member(member_key);
    if !on {
        return;
    }
    for end in ended {
        eng().emit("group_call", end.event);
        media_shell::stream_off(ui, end.id);
    }
    let connected = call.connected.lock().unwrap().contains_key(member_key);
    if call.stage.was_heard(member_key) && !connected && !username.is_empty() {
        eng().emit(
            "group_call",
            serde_json::json!({ "kind": "peer_left", "username": username, "reason": "left" }),
        );
    }
}
