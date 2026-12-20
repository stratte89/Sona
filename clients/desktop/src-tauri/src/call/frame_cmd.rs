//! The frame channel to the page, and what the page says back about it: which webview
//! binds it, each frame's acknowledgement, and how much room each tile has. Only the window
//! that shows the call's stage is listened to (`callwin`).

use crate::*;

/// The UI (re)binds the channel decoded peer video frames are streamed over.
/// Message layout: `track(1) || w(2 BE) || h(2 BE) || I420` (w=h=0 ⇒ track off).
#[tauri::command]
pub async fn call_media_channel(
    webview: tauri::Webview,
    channel: tauri::ipc::Channel<tauri::ipc::InvokeResponseBody>,
) -> Result<(), String> {
    // Frames go to the one window that shows the call's stage (`callwin`); the other's
    // page asking is ignored.
    if !crate::callwin::shows_call(webview.label()) {
        return Ok(());
    }
    *eng().media_ui.lock().map_err(|_| "poisoned")? = Some(channel);
    // A fresh channel owes nothing: whatever the previous webview had in hand is never
    // going to be acknowledged, and holding those slots would stall video for the call.
    media_shell::frames::reset();
    crate::callwin::bound(webview.label());
    Ok(())
}

/// The webview has painted a peer frame and is ready for another.
///
/// This is the whole of the flow control on the frame path, and it has to exist: Tauri's
/// channel is fire-and-forget and parks large payloads in an unbounded map, so without an
/// acknowledgement there is no way to know the webview is falling behind — and at 3.1 MB
/// per 1080p frame, twenty times a second, "falling behind" stops being slow and starts
/// being a dead process.
///
/// `tile_w`/`tile_h` are the room the frame's tile has on screen, in device pixels: what
/// decides whether a wider frame would show anything more (see `media_shell::display`).
/// Optional, so a page that does not send them still works — the room is then taken as
/// large and only the webview's own pace limits the width.
///
/// `thumb`: the page shows this stream as a thumbnail (in the strip, parked off screen, or
/// in the corner bubble) — the same word as `call_tile_room`'s, and the newest of the two
/// counts. Absent or false, the stream is large, whatever its room.
///
/// The page acknowledges its own previews (101, 102) the same way, which is what lets them
/// be sent one at a time; a page that never does gets them as it always did.
///
/// For a group member's stream (3..=16, a group call running the media engine) `thumb` is
/// also what the page shows of that share — the focus behind what its sharer sends us (see
/// [`call_tile_room`]).
#[tauri::command]
pub fn call_frame_ack(
    webview: tauri::Webview,
    track: u8,
    tile_w: Option<f64>,
    tile_h: Option<f64>,
    thumb: Option<bool>,
) {
    if crate::callwin::shows_call(webview.label()) {
        frame_ack(track, tile_w, tile_h, thumb);
    } // else: not the window showing the call (see `call_media_channel`)
}

/// [`call_frame_ack`], once it is known to come from the window showing the call.
pub(crate) fn frame_ack(track: u8, tile_w: Option<f64>, tile_h: Option<f64>, thumb: Option<bool>) {
    let room = tile_w.map(device_px).zip(tile_h.map(device_px));
    media_shell::frames::acked(track, room, thumb);
    if crate::call::group_streams::is_group_stream(track) {
        if let Some(stage) = crate::call::group_stage::live() {
            stage.page_says(track, thumb);
        }
    }
}

/// A size from the page, in device pixels. Taken as a number and rounded here: an integer
/// parameter refuses the whole call over a fractional one (CSS pixels times the device
/// pixel ratio often is), and on this path a refused acknowledgement is a frame the page
/// never paid for — enough of them and video stops.
fn device_px(v: f64) -> u32 {
    v.round().clamp(0.0, u32::MAX as f64) as u32
}

/// How much room a stream's tile has on screen right now, in device pixels — sent by the
/// page whenever that changes for any reason (the viewer picks another stream to watch,
/// a tile comes or goes, the window is resized, the stage goes fullscreen or down to the
/// corner bubble), rather than only with the next acknowledgement.
///
/// `track` is the media channel's id: 1 the peer's camera, 2 the peer's screen, 101 and
/// 102 the user's own. Anything else is ignored: the page is not trusted to name a track
/// that does not exist.
///
/// `thumb`: the page shows the stream as a thumbnail — a tile in the strip, a stream with
/// no tile on screen (parked), the one in the corner bubble. A peer stream it says that of
/// is sent small and at most ten frames a second; one it does not — absent counts as not —
/// goes exactly as it always has, however small its tile (the share being watched in a
/// narrow window). The user's own previews are sized by their room and take no notice of
/// it (see `media_shell::frames`).
///
/// In a group call running the media engine, 3..=16 are its members' streams, and for those
/// `thumb` decides more than the size: `false` (or absent) is "on the stage", and the
/// sharer is asked for its full stream; `true` is anywhere else, and it sends the thumbnail
/// layer. Said as the page has it, unsmoothed — the engine keeps the hysteresis
/// (`call::group_stage::GroupStage::page_says`). A deliberate difference from a 1:1 call,
/// where `thumb` is the display path's alone.
#[tauri::command]
pub fn call_tile_room(
    webview: tauri::Webview,
    track: u8,
    tile_w: f64,
    tile_h: f64,
    thumb: Option<bool>,
) -> Result<(), String> {
    if crate::callwin::shows_call(webview.label()) {
        tile_room(track, tile_w, tile_h, thumb);
    } // else: not the window showing the call (see `call_media_channel`)
    Ok(())
}

/// [`call_tile_room`], once it is known to come from the window showing the call.
pub(crate) fn tile_room(track: u8, tile_w: f64, tile_h: f64, thumb: Option<bool>) {
    let room = (device_px(tile_w), device_px(tile_h));
    if matches!(track, 1 | 2 | 101 | 102) {
        media_shell::frames::room(track, room, thumb);
    } else if crate::call::group_streams::is_group_stream(track) {
        if let Some(stage) = crate::call::group_stage::live() {
            media_shell::frames::room(track, room, thumb);
            stage.page_says(track, thumb);
        }
    }
}
