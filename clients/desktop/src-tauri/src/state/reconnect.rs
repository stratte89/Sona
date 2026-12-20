//! Building and re-arming the state a dropped 1:1 call leaves behind for its resume.

use super::*;

impl PendingReconnect {
    /// The state a connected call's dropped media leg leaves behind, to resume it from:
    /// the window starts now.
    pub(crate) fn of(call: &CallCtl) -> PendingReconnect {
        use std::sync::atomic::Ordering::Relaxed;
        PendingReconnect {
            call_instance_id: call.call_instance_id.clone(),
            offer_id: call.offer_id.clone(),
            ring_handle: call.ring_handle.clone(),
            old_call_id: call.call_id.clone(),
            peer_username: call.peer_username.clone(),
            peer_key: call.peer_key.clone(),
            peer_device_key: call.peer_device_key.clone(),
            peer_reply_to_mailbox: call.peer_reply_to_mailbox.clone(),
            caller: call.caller,
            peer_media2: call.peer_media2.load(Relaxed),
            clock: call.clock.clone(),
            media: call.media.clone(),
            deadline: tokio::time::Instant::now() + resume_window(call.peer_resumes),
            peer_resumes: call.peer_resumes,
            rooms: call.rooms.clone(),
        }
    }

    /// A resumed session that ended before the peer joined it, back to waiting for its
    /// resume: the same drop, the same window, the same offer both ends know.
    pub(crate) fn again(call: &CallCtl, of: &ResumeOf) -> PendingReconnect {
        PendingReconnect {
            old_call_id: of.old_call_id.clone(),
            offer_id: of.old_offer_id.clone(),
            deadline: of.deadline,
            ..PendingReconnect::of(call)
        }
    }

    /// What a session that resumes this call is resuming.
    pub(crate) fn resume_of(&self) -> ResumeOf {
        ResumeOf {
            old_call_id: self.old_call_id.clone(),
            old_offer_id: self.offer_id.clone(),
            deadline: self.deadline,
        }
    }
}
