pub mod accept;
mod auth;
pub mod capsule;
// The camera and share switches, and a capture that stops by itself.
pub mod capsule_apply;
pub mod capsule_send;
pub mod capture;
pub mod claim;
// How long a call was connected: what its history chip says.
pub(crate) mod clock;
#[cfg(test)]
mod clock_tests;
pub mod cmd;
// The frame channel and what the page says about the frames it paints.
pub mod engine;
pub mod frame_cmd;
pub mod group;
mod group_control;
// A network cut early in a group call, and its no-answer timeout.
#[cfg(test)]
mod group_call_age_tests;
pub mod group_end;
// An answer to a group ring whose winner never comes: in by itself, as "Join call" gets in.
mod group_fallback;
#[cfg(test)]
mod group_fallback_tests;
// One install of a group call is not the next install of the same call.
#[cfg(test)]
mod group_install_tests;
// Joining a group call this device answered: the won claim until the call is installed.
mod group_join;
#[cfg(test)]
mod group_join_tests;
// A join ended before our offers are out: the coordinator is told.
#[cfg(test)]
mod group_join_end_tests;
// The starter leaving a group call others are in: a leave, not the end of the call.
mod group_leave;
#[cfg(test)]
mod group_leave_tests;
// A pair leg dropping and coming back.
mod group_legs;
#[cfg(test)]
mod group_legs_tests;
// A group ring with nobody left in the call to join: it stops.
mod group_nobody;
#[cfg(test)]
mod group_nobody_tests;
// Which engine runs a group call's media, and what it is started with.
pub(crate) mod group_media;
// The group media engine wired up in the shell, driven by a scripted engine.
#[cfg(test)]
mod group_media_tests;
mod group_offer;
// A member who rings the group while a call of it runs is shown into that call.
mod group_redirect;
#[cfg(test)]
mod group_redirect_tests;
// One account in a group call on two devices: the newer one takes it over.
pub(crate) mod group_takeover;
#[cfg(test)]
mod group_takeover_seen_tests;
#[cfg(test)]
mod group_takeover_tests;
// Two devices of one account answering in the same moment: every word opens where it lands.
#[cfg(test)]
mod group_winner_tests;
// A group call's engine events, turned into the page's and the session's.
pub(crate) mod group_pump;
#[cfg(test)]
mod group_pump_tests;
// A dropped pair, brought back as persistently as a 1:1 call is resumed.
pub(crate) mod group_recover;
#[cfg(test)]
mod group_recover_mesh;
#[cfg(test)]
mod group_recover_tests;
// Getting (back) into a group call that runs without us, and what we know of such calls.
pub(crate) mod group_rejoin;
#[cfg(test)]
mod group_rejoin_mesh;
#[cfg(test)]
mod group_rejoin_tests;
pub(crate) mod group_seen;
// Screen sharing in group calls (behind `SONA_GROUP_SHARE`): who can see a share, the
// switches a share command reaches, and the members' stream ids.
pub mod group_share;
#[cfg(test)]
mod group_share_tests;
mod group_signal;
// A group call's stage: members' streams by id, the page's focus, share volumes, reach.
pub(crate) mod group_stage;
// Starting a group call: from its offers going out to its call being installed.
mod group_start;
#[cfg(test)]
mod group_start_tests;
// A small group-call mesh the shell's group tests run against.
pub mod group_streams;
#[cfg(test)]
pub(crate) mod group_test_mesh;
pub mod identity;
pub mod reconnect;
// A call we placed, while it rings out: how long it waits for an answer, and its end.
pub(crate) mod ring_out;
#[cfg(test)]
mod ring_out_tests;
// The vault locking during a group call: the others hear a leave.
#[cfg(test)]
mod group_lock_tests;
// The re-dialling end of a resume: offering it until the call is back or its window closes.
#[cfg(test)]
mod resume_hangup_tests;
mod resume_offer;
pub mod route;
pub mod self_signal;
pub mod share_audio;
pub mod signal;
pub mod store;
pub mod store_locked;
// What the user has switched on in a call, kept for the whole call (across a silent
// resume), and the capture that ends with it.
pub mod switches;
pub mod system;
// A stand-in relay for the call tests: one per device, and that device's network.
#[cfg(test)]
pub(crate) mod test_relay;
pub mod unlock;
pub mod volume;
