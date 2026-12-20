//! A group call's stage, on the shell's side: the members' streams on the page's frame
//! channel (ids 3..=16, [`super::group_streams`]), what the page says it shows of each (the
//! focus behind the engine's `Want`, and whose share sound plays), each sharer's share
//! volume, who receives our own share, and the members whose leg dropped and is being
//! brought back.
//!
//! One per call, cheap to clone and shared: the call holds it ([`CallStage`] in
//! `GroupCallCtl::stage`), the event pump writes what the group media engine reports, the
//! sink reads it on every frame it is handed, and the page's frame-channel commands —
//! which carry no call with them — reach it through [`live`] while it is the stage of the
//! group call in progress. Nothing here waits: one short lock, never held across an await.
//!
//! The page reads the shapes it builds as they are (`src/js/89-groupstage.js`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use client_core::groupshare::api::{Layer, ShareFocus};
use client_core::media::Track;
use serde_json::{json, Value};
use tokio::time::Instant as TokioInstant;

use super::group_streams::GroupStreams;

/// How a member's stream ended, as the page is told (`member_stream.reason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The member stopped sharing (`TrackOff`).
    Stopped,
    /// Their leg died without a terminal: the pair is being brought back.
    Dropped,
    /// They left the call (their terminal).
    Left,
}

impl Ended {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Ended::Stopped => "stopped",
            Ended::Dropped => "dropped",
            Ended::Left => "left",
        }
    }
}

/// A member's stream that is on: who it belongs to, and the name the page knows them by.
#[derive(Clone, Debug)]
struct On {
    owner: String,
    track: Track,
    username: String,
}

/// What a stream keeps through a dropped leg: when the shell first saw it on (unix ms —
/// the page orders shares by it), and what the sharer last said it is sending us.
#[derive(Clone, Copy, Debug, Default)]
struct Kept {
    since: u64,
    served: Option<&'static str>,
}

/// A member whose leg dropped, until it is back, they leave, or the window runs out.
#[derive(Clone, Debug)]
struct Reconnecting {
    username: String,
    until: TokioInstant,
}

/// How long the share sound of a member nobody put on the stage keeps the speaker after
/// its last frame, against another's (see [`GroupStage::audible`]).
const HOLD_AUDIO: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
struct Viewers {
    full: Vec<String>,
    thumb: Vec<String>,
    limited: Vec<String>,
}

#[derive(Default)]
struct State {
    ids: GroupStreams,
    /// Member devices whose terminal is in: their frames bind nothing (a frame still in
    /// flight from a member who left must not take an id back), until they are back.
    gone: HashSet<String>,
    /// Streams that are on, by id.
    on: BTreeMap<u8, On>,
    kept: HashMap<(String, Track), Kept>,
    /// The sharer the page put on the stage (said `thumb: false` for), if it said.
    stage: Option<String>,
    /// With no stage said: whose share sound has the speaker, and when its last frame came.
    holder: Option<(String, Instant)>,
    /// Each sharer's share volume (percent, muted), by username: per call.
    gains: HashMap<String, (u32, bool)>,
    /// Who receives our share, by device key (the engine's `Viewers`).
    viewers: Viewers,
    /// Member devices heard in this call at some point.
    heard: HashSet<String>,
    reconnecting: HashMap<String, Reconnecting>,
}

#[derive(Default)]
struct Inner {
    /// This call runs the group media engine (the page's `video_ready`).
    media: bool,
    focus: ShareFocus,
    state: Mutex<State>,
}

/// The stage of one group call. See the module doc.
#[derive(Clone, Default)]
pub(crate) struct GroupStage(Arc<Inner>);

/// One of a member's streams that a leave took down: for its `member_stream` "off" and the
/// channel's off marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StreamEnd {
    pub(crate) id: u8,
    pub(crate) event: Value,
}

fn served_word(layer: Layer, reduced: bool) -> Option<&'static str> {
    match layer {
        Layer::None => None,
        _ if reduced => Some("reduced"),
        Layer::Full => Some("full"),
        Layer::Thumb => Some("thumb"),
    }
}

/// The kind of stream a track is to the page; only shares this round.
fn stream_kind(track: Track) -> Option<&'static str> {
    matches!(track, Track::Screen).then_some("screen")
}

fn stream_on(id: u8, on: &On, kept: Kept) -> Value {
    let mut event = json!({
        "kind": "member_stream",
        "username": on.username,
        "stream": stream_kind(on.track).unwrap_or("screen"),
        "id": id,
        "on": true,
        "since": kept.since,
    });
    if let Some(served) = kept.served {
        event["served"] = served.into();
    }
    event
}

fn stream_off(id: u8, on: &On, why: Ended) -> Value {
    json!({
        "kind": "member_stream",
        "username": on.username,
        "stream": stream_kind(on.track).unwrap_or("screen"),
        "id": id,
        "on": false,
        "reason": why.word(),
    })
}

impl GroupStage {
    /// The stage of a call that runs the group media engine (`media`), or of one that does
    /// not (voice only: nothing ever comes on).
    pub(crate) fn new(media: bool) -> GroupStage {
        GroupStage(Arc::new(Inner {
            media,
            ..Inner::default()
        }))
    }

    /// Whether this call runs the group media engine: what the page's `video_ready` says.
    pub(crate) fn media(&self) -> bool {
        self.0.media
    }

    /// The page's focus, shared with the engine (`GroupMediaShared::focus`).
    pub(crate) fn focus(&self) -> ShareFocus {
        self.0.focus.clone()
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.0.state.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn same(&self, other: &GroupStage) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    // ── Stream ids ──────────────────────────────────────────────────────────────────

    /// The id of `member`'s `track`, handed out the first time (a member back after
    /// leaving is a member again). The pump binds through [`GroupStage::track_on`].
    #[cfg(test)]
    pub(crate) fn id(&self, member: &str, track: Track) -> Option<u8> {
        self.with(|s| {
            s.gone.remove(member);
            s.ids.id(member, track)
        })
    }

    /// The id `member`'s `track` has, without handing one out.
    pub(crate) fn get(&self, member: &str, track: Track) -> Option<u8> {
        self.with(|s| s.ids.get(member, track))
    }

    /// The id a decoded frame of `member`'s `track` goes to the page on: bound on the first
    /// frame if the announcement has not been handled yet (the page holds such a frame until
    /// it is), never for a member who has left, never for anything but a share.
    pub(crate) fn frame_id(&self, member: &str, track: Track) -> Option<u8> {
        stream_kind(track)?;
        self.with(|s| {
            if s.gone.contains(member) {
                return None;
            }
            s.ids.id(member, track)
        })
    }

    /// `member` left the call (their terminal): their ids go back, every stream of theirs
    /// that was on ends ("left"), and what the page said about their share is forgotten.
    pub(crate) fn release_member(&self, member: &str) -> Vec<StreamEnd> {
        self.0.focus.forget(member);
        self.with(|s| {
            s.gone.insert(member.to_string());
            s.ids.release_member(member);
            s.kept.retain(|(owner, _), _| owner != member);
            if s.stage.as_deref() == Some(member) {
                s.stage = None;
            }
            s.reconnecting.remove(member);
            let ended: Vec<u8> =
                s.on.iter()
                    .filter(|(_, on)| on.owner == member)
                    .map(|(id, _)| *id)
                    .collect();
            ended
                .into_iter()
                .filter_map(|id| s.on.remove(&id).map(|on| (id, on)))
                .map(|(id, on)| StreamEnd {
                    id,
                    event: stream_off(id, &on, Ended::Left),
                })
                .collect()
        })
    }

    // ── What the engine reports ─────────────────────────────────────────────────────

    /// `owner` announced `track` (`username` to the page): its id bound, and the page's
    /// `member_stream` "on". `None` for a track the page has no tile for.
    pub(crate) fn track_on(
        &self,
        owner: &str,
        username: &str,
        track: Track,
        now_ms: u64,
    ) -> Option<Value> {
        stream_kind(track)?;
        self.with(|s| {
            s.gone.remove(owner);
            let id = s.ids.id(owner, track)?;
            // (What the sharer serves may have been said first; when it began was not.)
            let kept = s.kept.entry((owner.to_string(), track)).or_default();
            if kept.since == 0 {
                kept.since = now_ms;
            }
            let kept = *kept;
            let on = On {
                owner: owner.to_string(),
                track,
                username: username.to_string(),
            };
            let event = stream_on(id, &on, kept);
            s.on.insert(id, on);
            Some(event)
        })
    }

    /// `owner`'s `track` ended, for `why`: the page's `member_stream` "off", and the id
    /// whose tile comes down. A stop or a leave forgets when it began and what the page
    /// said of it; a drop keeps both for its return.
    pub(crate) fn track_off(&self, owner: &str, track: Track, why: Ended) -> Option<StreamEnd> {
        let ended = self.with(|s| {
            let id = s.ids.get(owner, track)?;
            if why != Ended::Dropped {
                s.kept.remove(&(owner.to_string(), track));
            }
            let on = s.on.remove(&id)?;
            Some(StreamEnd {
                id,
                event: stream_off(id, &on, why),
            })
        });
        if why != Ended::Dropped {
            self.forget_focus(owner);
        }
        ended
    }

    /// Every stream of `owner`'s that is on, ended for `why` (their leg went).
    pub(crate) fn member_off(&self, owner: &str, why: Ended) -> Vec<StreamEnd> {
        let tracks: Vec<Track> = self.with(|s| {
            s.on.values()
                .filter(|on| on.owner == owner)
                .map(|on| on.track)
                .collect()
        });
        tracks
            .into_iter()
            .filter_map(|track| self.track_off(owner, track, why))
            .collect()
    }

    fn forget_focus(&self, owner: &str) {
        self.0.focus.forget(owner);
        self.with(|s| {
            if s.stage.as_deref() == Some(owner) {
                s.stage = None;
            }
        });
    }

    /// What `owner` says it is sending us of `track`: the `member_stream` "on" again when
    /// that changed and the stream is on (the label goes with it).
    pub(crate) fn serving(
        &self,
        owner: &str,
        track: Track,
        layer: Layer,
        reduced: bool,
    ) -> Option<Value> {
        stream_kind(track)?;
        let served = served_word(layer, reduced);
        self.with(|s| {
            let kept = s.kept.entry((owner.to_string(), track)).or_default();
            if kept.served == served {
                return None;
            }
            kept.served = served;
            let kept = *kept;
            let id = s.ids.get(owner, track)?;
            let on = s.on.get(&id)?;
            Some(stream_on(id, on, kept))
        })
    }

    /// Who receives our share now (the engine's `Viewers`), by device key.
    pub(crate) fn set_viewers(&self, full: Vec<String>, thumb: Vec<String>, limited: Vec<String>) {
        self.with(|s| {
            s.viewers = Viewers {
                full,
                thumb,
                limited,
            }
        });
    }

    /// `{seen, cant, limited}` of our share, by username: `name` turns a device key into
    /// the page's name; `cant` is worked out by the caller (it is about the call's members,
    /// not the share).
    pub(crate) fn reach(&self, name: impl Fn(&str) -> String, cant: Vec<String>) -> Value {
        self.with(|s| {
            let names = |keys: &[String]| -> Vec<String> {
                let mut names: Vec<String> = keys.iter().map(|k| name(k)).collect();
                names.sort();
                names.dedup();
                names
            };
            let seen: Vec<String> = {
                let mut both = s.viewers.full.clone();
                both.extend(s.viewers.thumb.iter().cloned());
                names(&both)
            };
            json!({ "seen": seen, "cant": cant, "limited": names(&s.viewers.limited) })
        })
    }

    /// The streams that are on, for `call_status` (a page reloaded mid-call).
    pub(crate) fn streams_status(&self) -> Value {
        self.with(|s| {
            let streams: Vec<Value> =
                s.on.iter()
                    .map(|(id, on)| {
                        let kept = s
                            .kept
                            .get(&(on.owner.clone(), on.track))
                            .copied()
                            .unwrap_or_default();
                        let mut status = json!({
                            "username": on.username,
                            "stream": stream_kind(on.track).unwrap_or("screen"),
                            "id": id,
                            "since": kept.since,
                        });
                        if let Some(served) = kept.served {
                            status["served"] = served.into();
                        }
                        status
                    })
                    .collect();
            Value::Array(streams)
        })
    }

    // ── What the page says ──────────────────────────────────────────────────────────

    /// The page reported channel id `id` with `thumb` (`call_tile_room`/`call_frame_ack`):
    /// for a member's stream, `false` (or nothing) is "on the stage" — the engine asks the
    /// sharer for the full layer — and `true` anywhere else. Unsmoothed: the engine keeps
    /// the hysteresis. Whether the id is a member's stream.
    pub(crate) fn page_says(&self, id: u8, thumb: Option<bool>) -> bool {
        let layer = if thumb == Some(true) {
            Layer::Thumb
        } else {
            Layer::Full
        };
        let Some(owner) = self.with(|s| {
            let owner = s.ids.owner(id).map(|(owner, _)| owner.to_string())?;
            match layer {
                Layer::Thumb if s.stage.as_deref() == Some(owner.as_str()) => s.stage = None,
                Layer::Thumb => {}
                _ => s.stage = Some(owner.clone()),
            }
            Some(owner)
        }) else {
            return false;
        };
        self.0.focus.set(&owner, layer);
        true
    }

    /// Whether `owner`'s share sound plays — only the share on the stage's does, and only
    /// while the page shows it there — and at what level (`username`'s share volume).
    /// With no stage said yet (a page that never reports one), one sharer's sound at a time
    /// rather than two interleaved: whoever's came first, until it pauses.
    pub(crate) fn audible(&self, owner: &str, username: Option<&str>) -> Option<u32> {
        if self.0.focus.get(owner) != Layer::Full {
            return None;
        }
        self.with(|s| {
            match &s.stage {
                Some(on_stage) if on_stage != owner => return None,
                Some(_) => {}
                None => {
                    let held = s
                        .holder
                        .as_ref()
                        .is_some_and(|(who, at)| who != owner && at.elapsed() < HOLD_AUDIO);
                    if held {
                        return None;
                    }
                    s.holder = Some((owner.to_string(), Instant::now()));
                }
            }
            let (gain, muted) = username
                .and_then(|u| s.gains.get(u).copied())
                .unwrap_or((crate::audio::SHARE_AUDIO_DEFAULT, false));
            Some(if muted { 0 } else { gain })
        })
    }

    /// `username`'s share volume in this call: (percent, muted).
    pub(crate) fn share_volume(&self, username: &str) -> (u32, bool) {
        self.with(|s| {
            s.gains
                .get(username)
                .copied()
                .unwrap_or((crate::audio::SHARE_AUDIO_DEFAULT, false))
        })
    }

    pub(crate) fn set_share_gain(&self, username: &str, percent: u32) {
        let muted = self.share_volume(username).1;
        self.with(|s| s.gains.insert(username.to_string(), (percent, muted)));
    }

    pub(crate) fn set_share_muted(&self, username: &str, muted: bool) {
        let gain = self.share_volume(username).0;
        self.with(|s| s.gains.insert(username.to_string(), (gain, muted)));
    }

    // ── A member's leg dropping and coming back ─────────────────────────────────────

    /// `owner`'s leg is up (as `username`): it is not reconnecting, nor is any other device
    /// of theirs that dropped (they came back on this one).
    pub(crate) fn heard(&self, owner: &str, username: &str) {
        self.with(|s| {
            s.heard.insert(owner.to_string());
            s.gone.remove(owner);
            s.reconnecting.retain(|_, r| r.username != username);
        });
    }

    /// `owner` (`username`) was heard in this call at some point.
    pub(crate) fn was_heard(&self, owner: &str) -> bool {
        self.with(|s| s.heard.contains(owner))
    }

    /// `owner`'s leg dropped without a terminal: `username` is reconnecting until `until`.
    pub(crate) fn dropped(&self, owner: &str, username: &str, until: TokioInstant) {
        self.with(|s| {
            s.reconnecting.insert(
                owner.to_string(),
                Reconnecting {
                    username: username.to_string(),
                    until,
                },
            );
        });
    }

    /// When the next reconnecting member's window runs out.
    pub(crate) fn next_lapse(&self) -> Option<TokioInstant> {
        self.with(|s| s.reconnecting.values().map(|r| r.until).min())
    }

    /// The members whose window ran out by `now` without them coming back: no longer
    /// reconnecting. Their usernames — less any of them in the call on another device.
    pub(crate) fn lapsed(&self, now: TokioInstant, in_call: &HashSet<String>) -> Vec<String> {
        self.with(|s| {
            let mut gone: Vec<String> = Vec::new();
            s.reconnecting.retain(|_, r| {
                let lapsed = r.until <= now;
                if lapsed && !in_call.contains(&r.username) {
                    gone.push(r.username.clone());
                }
                !lapsed
            });
            gone.sort();
            gone.dedup();
            gone
        })
    }

    /// The members being brought back right now, by username (`call_status`).
    pub(crate) fn reconnecting(&self) -> Vec<String> {
        self.with(|s| {
            let mut names: Vec<String> = s
                .reconnecting
                .values()
                .map(|r| r.username.clone())
                .collect();
            names.sort();
            names.dedup();
            names
        })
    }
}

// ── The live stage, for the page's commands ─────────────────────────────────────────

/// The stage of the group call in progress, if it runs the media engine. The frame-channel
/// commands (`call_tile_room`, `call_frame_ack`) are synchronous and carry no call, and
/// must not wait on the session for every acknowledgement; the share-volume commands
/// likewise.
static LIVE: Mutex<Option<GroupStage>> = Mutex::new(None);

/// The live group call's stage (see [`LIVE`]).
pub(crate) fn live() -> Option<GroupStage> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// A call's hold on being the live stage: taken when the call is made, let go when the
/// call is — whichever way it ends, since every way drops the `GroupCallCtl`. Never lets go
/// of a newer call's.
struct Live(GroupStage);

impl Live {
    fn take(stage: &GroupStage) -> Live {
        *LIVE.lock().unwrap_or_else(PoisonError::into_inner) = Some(stage.clone());
        Live(stage.clone())
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
        if live.as_ref().is_some_and(|s| s.same(&self.0)) {
            *live = None;
            // Whatever share sound is still in the mixer plays at the 1:1 level again.
            crate::audio::set_group_share_gain(None);
        }
    }
}

/// What a group call holds of its stage: the stage, and — for a call that runs the media
/// engine — its hold on being the live one.
#[derive(Default)]
pub(crate) struct CallStage {
    stage: GroupStage,
    _live: Option<Live>,
}

impl CallStage {
    /// The stage of a call that runs the group media engine, live from now.
    pub(crate) fn live(stage: GroupStage) -> CallStage {
        CallStage {
            _live: Some(Live::take(&stage)),
            stage,
        }
    }

    /// The stage of a voice-only call: never live (nothing reaches it from the page).
    pub(crate) fn voice(stage: GroupStage) -> CallStage {
        CallStage { stage, _live: None }
    }
}

impl std::ops::Deref for CallStage {
    type Target = GroupStage;
    fn deref(&self) -> &GroupStage {
        &self.stage
    }
}

impl std::fmt::Debug for CallStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallStage")
            .field("media", &self.stage.media())
            .finish()
    }
}

#[cfg(test)]
#[path = "group_stage_tests.rs"]
mod tests;
