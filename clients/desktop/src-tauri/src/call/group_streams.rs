//! Stream ids for group members' media on the page's frame channel.
//!
//! The channel's frame header names a stream in one byte (`media_shell::ui_frame`), and
//! the page keeps its tiles and its flow control (`call_frame_ack`, `call_tile_room`) by that
//! byte. A 1:1 call needs four: the peer's camera and screen (1, 2) and the user's own
//! previews (101, 102), and those keep their meaning in a group call too. Each other
//! member's share needs its own, which is what this hands out: **3..=16**, fourteen ids —
//! one per kind of video for each of the seven other members a call of eight can have.
//!
//! An id belongs to one member device and one kind of video for the whole call:
//!
//! * **stable across re-offers** — a dropped leg that is re-offered is the same member,
//!   and the page keeps the pick, the fullscreen and the room it gave the stream by its id;
//!   so nothing here is let go when a leg drops, only when the member leaves the call;
//! * **not reused for someone else while there is a never-used id left** — a frame still
//!   in flight for the old owner must not paint as the new one's. Released ids queue behind
//!   the unused ones and come round again only once all fourteen have been handed out; and a
//!   member who leaves and comes back on the same device gets its old id back if no one
//!   took it meanwhile.
//!
//! Keyed by device key, not username: a leg is a device (caps are per device too), and a
//! member who leaves on the phone and rejoins on the desktop is a new stream to the page.
//! Pure — the call's stage holds one (`call::group_stage`); nothing here touches the
//! channel.

use std::collections::{HashMap, VecDeque};

use client_core::media::Track;

/// The first and last id a group member's stream can have.
pub(crate) const FIRST_GROUP_STREAM: u8 = 3;
pub(crate) const LAST_GROUP_STREAM: u8 = 16;

/// Whether a channel id is a group member's stream (as opposed to 1, 2, 101, 102).
pub(crate) fn is_group_stream(id: u8) -> bool {
    (FIRST_GROUP_STREAM..=LAST_GROUP_STREAM).contains(&id)
}

type Owner = (String, Track);

/// The ids of one group call's member streams.
#[derive(Debug)]
pub(crate) struct GroupStreams {
    /// Live bindings: (member device key, video track) → id.
    live: HashMap<Owner, u8>,
    /// Ids nobody holds, oldest-released last: never-used ones first, in order.
    free: VecDeque<u8>,
    /// What a member that left last held, so it can have it back.
    left: HashMap<Owner, u8>,
}

impl Default for GroupStreams {
    fn default() -> Self {
        GroupStreams {
            live: HashMap::new(),
            free: (FIRST_GROUP_STREAM..=LAST_GROUP_STREAM).collect(),
            left: HashMap::new(),
        }
    }
}

impl GroupStreams {
    /// The id of `member`'s `track`, handing one out the first time. `None` for a track
    /// that is not video, or — past fourteen streams live at once, which a call of eight
    /// with one kind of video each cannot reach — when every id is held.
    pub(crate) fn id(&mut self, member: &str, track: Track) -> Option<u8> {
        if !matches!(track, Track::Screen | Track::Camera) {
            return None;
        }
        let owner = (member.to_string(), track);
        if let Some(id) = self.live.get(&owner) {
            return Some(*id);
        }
        // Back from leaving, and nobody has its id: the same one again.
        let again = self
            .left
            .remove(&owner)
            .and_then(|id| self.free.iter().position(|f| *f == id))
            .and_then(|at| self.free.remove(at));
        let id = match again {
            Some(id) => id,
            None => {
                let id = self.free.pop_front()?;
                // Whoever held this before has lost the claim to it.
                self.left.retain(|_, held| *held != id);
                id
            }
        };
        self.live.insert(owner, id);
        Some(id)
    }

    /// The id `member`'s `track` has, without handing one out.
    pub(crate) fn get(&self, member: &str, track: Track) -> Option<u8> {
        self.live.get(&(member.to_string(), track)).copied()
    }

    /// Who an id belongs to (member device key, track).
    pub(crate) fn owner(&self, id: u8) -> Option<(&str, Track)> {
        self.live
            .iter()
            .find(|(_, held)| **held == id)
            .map(|((member, track), _)| (member.as_str(), *track))
    }

    /// `member` left the call: its ids go back to the end of the queue, remembered for it.
    /// Returns them, for the page's tiles to come down. Not for a dropped leg — that member
    /// is still in the call, and its leg will be re-offered.
    pub(crate) fn release_member(&mut self, member: &str) -> Vec<u8> {
        let gone: Vec<Owner> = self
            .live
            .keys()
            .filter(|(m, _)| m == member)
            .cloned()
            .collect();
        let mut ids = Vec::new();
        for owner in gone {
            if let Some(id) = self.live.remove(&owner) {
                self.free.push_back(id);
                self.left.insert(owner, id);
                ids.push(id);
            }
        }
        ids.sort_unstable();
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_3_to_16_and_never_the_1_1_ones() {
        let mut s = GroupStreams::default();
        let mut got = Vec::new();
        for i in 0..7 {
            for track in [Track::Screen, Track::Camera] {
                got.push(s.id(&format!("member{i}"), track).unwrap());
            }
        }
        got.sort_unstable();
        assert_eq!(got, (3..=16).collect::<Vec<u8>>());
        assert!(got.iter().all(|id| is_group_stream(*id)));
        for one_to_one in [1, 2, 101, 102, 0, 17] {
            assert!(!is_group_stream(one_to_one));
        }
        assert_eq!(s.id("member7", Track::Screen), None, "all fourteen held");
        assert_eq!(s.id("member0", Track::ScreenAudio), None, "not video");
        assert_eq!(s.id("member0", Track::Control), None);
    }

    #[test]
    fn an_id_is_stable_for_the_member_and_its_kind() {
        let mut s = GroupStreams::default();
        let bob = s.id("bob", Track::Screen).unwrap();
        let carol = s.id("carol", Track::Screen).unwrap();
        assert_ne!(bob, carol);
        // A dropped leg and its re-offer touch nothing here: asked again, the same id.
        assert_eq!(s.id("bob", Track::Screen), Some(bob));
        assert_eq!(s.get("bob", Track::Screen), Some(bob));
        assert_eq!(s.owner(bob), Some(("bob", Track::Screen)));
        assert_ne!(s.id("bob", Track::Camera), Some(bob), "per kind");
        assert_eq!(s.get("dave", Track::Screen), None, "get hands nothing out");
    }

    #[test]
    fn a_leaver_s_id_is_not_someone_else_s_while_unused_ones_remain() {
        let mut s = GroupStreams::default();
        let bob = s.id("bob", Track::Screen).unwrap();
        assert_eq!(s.release_member("bob"), vec![bob]);
        assert_eq!(s.owner(bob), None);
        assert_eq!(s.release_member("bob"), Vec::<u8>::new(), "once");
        // Thirteen newcomers after him — none of them gets his id…
        for i in 0..13 {
            let id = s.id(&format!("new{i}"), Track::Screen).unwrap();
            assert_ne!(id, bob, "reused while unused ids remained");
        }
        // …and coming back on the same device, he has it again.
        assert_eq!(s.id("bob", Track::Screen), Some(bob));
    }

    #[test]
    fn once_every_id_has_been_used_the_longest_released_comes_round_first() {
        let mut s = GroupStreams::default();
        let ids: Vec<u8> = (0..14)
            .map(|i| s.id(&format!("m{i}"), Track::Screen).unwrap())
            .collect();
        s.release_member("m3");
        s.release_member("m1");
        // The longest released (m3's) goes to a newcomer; m3, back, cannot have it again
        // and gets the next (m1's) — which leaves nothing for m1.
        assert_eq!(s.id("late", Track::Screen), Some(ids[3]));
        assert_eq!(s.id("m3", Track::Screen), Some(ids[1]));
        assert_eq!(s.owner(ids[1]), Some(("m3", Track::Screen)));
        assert_eq!(s.id("m1", Track::Screen), None, "all held again");
    }
}
