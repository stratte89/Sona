//! What a key-transparency re-resolve teaches attribution about an account with no roster.
//!
//! A sender whose key no verified roster maps and no contact pins, claiming the name of a
//! contact or group member, is quarantined and the claimed account re-resolved from KT
//! ([`History::device_resolution_candidate`]; the shell's `attr_heal`). For an account
//! that linked a device, the resolve pins its roster, and the roster maps the key. An
//! account that never linked one publishes no roster: its KT binding is its one device,
//! and nothing is pinned — so its key stayed unattributed and the same rule dropped its
//! events as a spoof even after the resolve had verified it. Such a binding is remembered
//! here, for [`KT_BINDING_TTL`]:
//!
//! * only the key KT binds to that username, and only for that username;
//! * in memory, never persisted, and never a contact: it only spares an event the
//!   quarantine (the request gate, the call handlers' membership checks and the block list
//!   still apply in full), and it pins nothing (a roster pin and its anti-rollback rule are
//!   untouched — `Absent` after a pin is still refused before anything is remembered);
//! * short-lived: a key rotation or a name taken over (which a 7-day grace precedes) is
//!   seen by the next resolve.

use std::time::{Duration, Instant};

use super::*;

/// How long a resolved single-device binding stands in for a re-resolve.
pub const KT_BINDING_TTL: Duration = Duration::from_secs(600);

/// A KT binding learned on a resolve: the username a key is bound to, and when.
#[derive(Debug, Clone)]
pub(crate) struct KtBinding {
    username: String,
    at: Instant,
}

impl History {
    /// Remember that key transparency binds `key` to `username`, an account with no
    /// roster (see the module docs). Called by a resolve that verified it.
    pub fn remember_kt_binding(&mut self, username: &str, key: &str) {
        self.kt_bindings.insert(
            key.to_string(),
            KtBinding {
                username: username.to_string(),
                at: Instant::now(),
            },
        );
    }

    /// Whether `key` was resolved, less than [`KT_BINDING_TTL`] ago, as `username`'s.
    pub(super) fn kt_bound(&self, key: &str, username: &str) -> bool {
        self.kt_bindings
            .get(key)
            .is_some_and(|b| b.username == username && b.at.elapsed() < KT_BINDING_TTL)
    }

    /// The username a group we are in (not left) lists `key` under — its own key, or the
    /// account a verified roster attributes it to. `None` when no group lists it, or two
    /// disagree. Naming only: who may do what in a group is checked against its members.
    pub fn group_member_username(&self, key: &str) -> Option<String> {
        let account = self.attribute_device(key);
        let mut names = self
            .groups
            .values()
            .filter(|group| !group.left)
            .flat_map(|group| group.members.iter())
            .filter(|member| member.identity_key == key || member.identity_key == account)
            .map(|member| member.username.as_str());
        let first = names.next()?;
        names.all(|name| name == first).then(|| first.to_string())
    }

    /// Make every remembered binding as old as `age` (tests).
    #[cfg(test)]
    pub(super) fn age_kt_bindings(&mut self, age: Duration) {
        for binding in self.kt_bindings.values_mut() {
            binding.at = Instant::now()
                .checked_sub(age)
                .expect("a monotonic clock that old");
        }
    }
}
