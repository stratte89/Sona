//! The group media engine's entry point — the one function the shell calls with the flag
//! on, in place of [`crate::groupcall::run_group_call`]. Its signature is the contract
//! between the engine and the shell, which were built against it separately.

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;

use crate::call::AudioIo;
use crate::groupcall::GroupLeg;
use crate::media::{ScreenAudioSource, VideoSource};
use crate::Result;

use super::api::{GroupMediaEvent, GroupMediaIo, GroupMediaShared, GroupMediaSink};

/// Whether this build carries the engine. The shell answers "not available yet" to share
/// commands in a group call, and keeps running the voice-only engine, while it is `false`.
/// (With group sharing off — `super::enabled` — the voice-only engine runs either way.)
pub const ENGINE_BUILT: bool = true;

/// Run one group call's media: every member's voice, and screen shares both ways, over the
/// pair legs that arrive on `legs` (members join mid-call; the channel closing does not end
/// the call — only `stop` does). Returns when the call ends.
///
/// A leg whose peer never advertised `gshare1` (see `shared.caps`) and never proved it on
/// the leg carries v1 voice frames only, exactly as [`crate::groupcall::run_group_call`]
/// sends them. The engine is `crate::media::group` (its module docs say how it is built).
pub async fn run_group_media<A, S, SA, K>(
    legs: UnboundedReceiver<GroupLeg>,
    io: GroupMediaIo<A, S, SA, K>,
    shared: GroupMediaShared,
    stop: watch::Receiver<bool>,
    events: UnboundedSender<GroupMediaEvent>,
) -> Result<()>
where
    A: AudioIo,
    S: VideoSource,
    SA: ScreenAudioSource,
    K: GroupMediaSink,
{
    crate::media::group::engine::run(legs, io, shared, stop, events).await
}
