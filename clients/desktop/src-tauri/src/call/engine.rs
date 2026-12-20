use crate::*;

// ── Call history chips ─────────────────────────────────────────────────────────────
// Every call outcome leaves a local, centered chip in the conversation's timeline
// ("📞 Missed call", "📞 Call · 4:12") — a missed call must still be discoverable an
// hour later, not just as a toast that already faded. Purely local annotations
// (record_call_event never touches the wire); `sync` repaints an open thread and the
// chat-list preview. The 📞 prefix is the UI's render marker (phone icon + time).

/// Persist a call-outcome chip into a 1:1 thread.
pub(crate) fn log_call_event(s: &mut Session, peer_key: &str, label: &str) {
    if peer_key.is_empty() {
        return;
    }
    s.history.record_call_event(peer_key, label, now_secs());
    let _ = s.persist();
    eng().emit("sync", ());
}

/// Persist a call-outcome chip into a group thread.
pub(crate) fn log_group_call_event(s: &mut Session, group_id: &str, label: &str) {
    s.history
        .record_group_call_event(group_id, label, now_secs());
    let _ = s.persist();
    eng().emit("sync", ());
}

/// How long call setup waits for the room join, and for the platform's audio devices,
/// before giving up on the call.
///
/// Neither wait was bounded, and both happen **before** `run_media_call` is even spawned —
/// so the media session's own give-ups, which live inside its loop, cannot see a hang here at
/// all. What the user got instead was "establishing secure connection…" until they hung up by
/// hand (measured 2026-08-01, through v0.1.47).
///
/// Generous, because a slow relay or a device that takes its time is not a failure: this is
/// the threshold for "this is not going to happen", and it is still far inside the ring
/// window, so the user learns the call failed while they are still looking at it.
const CALL_SETUP_GIVEUP: std::time::Duration = std::time::Duration::from_secs(15);

/// Join the room, start platform audio + lazy capture sources, and run the media
/// session; installs the [`CallCtl`] into the session. The event pump translates
/// engine events into UI events and clears the call state when the session ends.
///
/// `peer_media2`: whether the peer already advertised media v2 (known from the offer
/// when we're the callee; unknown — `false` — for the caller until the answer lands,
/// at which point [`handle_call_signal`] flips the flag live).
///
/// `setup`: how the call came to be — see [`Setup`].
///
/// Called with the session mutex **released**: the room join is a network wait, and the
/// [`CallCtl`] is installed under a fresh lock once the media leg exists — refusing to
/// install if a terminal control landed for this call in the meantime.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn spawn_call(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_instance_id: String,
    offer_id: String,
    ring_handle: String,
    call_id: String,
    key_b64: String,
    peer_username: String,
    peer_key: String,
    peer_reply_to_mailbox: String,
    caller: bool,
    peer_media2_now: bool,
    ring_fanout: usize,
    setup: Setup,
) -> Result<(), String> {
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    // Native (cpal) capture can't raise Android's runtime permission prompt itself:
    // trigger it here so a first-ever call fails once with a visible prompt instead of
    // failing forever silently. The user retries after granting.
    #[cfg(target_os = "android")]
    android_media::ensure_mic_permission();
    let (voice_gain, clock) = {
        let s = inner.lock().await;
        // A room this device has already run a session in is never joined again (a call key
        // is used once): see `claim_room`, which takes it as the session starts.
        if s.used_rooms.contains(&call_id) {
            crate::diag!("[call] media setup: this room was used once already — not joining it");
            return Err("this call room was already used".into());
        }
        (
            s.history.voice_gain(&peer_username),
            clock_for(&s, &setup, &call_id),
        )
    };
    // Audio device init and the network join are independent — overlap them so call
    // setup takes max(mic init, join) instead of the sum.
    #[cfg(not(test))]
    let audio_task = eng().spawn_blocking(audio::start);
    // Never this machine's real devices from a unit test: one that reaches call setup would
    // open its default microphone and play out through its sound server.
    #[cfg(test)]
    let audio_task =
        eng().spawn_blocking(|| -> Result<(audio::ShellAudio, audio::AuxSink), String> {
            Err("no audio devices in unit tests".into())
        });
    // Both of these were unbounded, and both sit **upstream of every give-up the media
    // session has** — `PEER_JOIN_GIVEUP` and `VOICE_SILENCE_GIVEUP` live inside a loop that
    // `run_media_call` only reaches after this function returns. So a hang here is invisible
    // to all of them: `s.call` is never installed, the session is never spawned, and the
    // callee sits on "establishing secure connection…" for as long as the user tolerates it.
    // Measured 2026-08-01 through v0.1.47 — minutes, ended only by hand.
    //
    // Bounded and reported separately, because they fail for unrelated reasons: the join is
    // the relay and the network, the audio start is the platform's capture device.
    crate::diag!("[call] media setup: joining call room (caller={caller})");
    let mut media = match tokio::time::timeout(CALL_SETUP_GIVEUP, client.join_call(&call_id)).await
    {
        Ok(joined) => joined.map_err(|e| {
            crate::diag!("[call] media setup: call room join FAILED: {e}");
            e.to_string()
        })?,
        Err(_) => {
            crate::diag!(
                "[call] media setup: call room join TIMED OUT after {}s — giving up instead \
                 of waiting forever",
                CALL_SETUP_GIVEUP.as_secs()
            );
            return Err("could not join the call room".into());
        }
    };
    crate::diag!("[call] media setup: room joined; waiting for audio devices");
    let (audio, aux_tx) = match tokio::time::timeout(CALL_SETUP_GIVEUP, audio_task).await {
        Ok(joined) => joined
            .map_err(|e| {
                crate::diag!("[call] media setup: audio task panicked: {e}");
                e.to_string()
            })?
            .map_err(|e| {
                crate::diag!("[call] media setup: audio devices FAILED to start: {e}");
                e
            })?,
        Err(_) => {
            crate::diag!(
                "[call] media setup: audio devices did not start within {}s — giving up",
                CALL_SETUP_GIVEUP.as_secs()
            );
            return Err("the audio devices did not start".into());
        }
    };
    crate::diag!("[call] media setup: audio devices up");
    let transport = media.transport();
    // Which pipe this leg got, in the log rather than only in the UI. The two transports
    // have genuinely different failure modes — QUIC voice rides unreliable datagrams (loss
    // and reordering are normal), WebSocket rides TCP (head-of-line stalls instead) — so a
    // report of choppy audio cannot be read at all without knowing which one was in use.
    crate::diag!("[call] media transport: {transport}");

    let media_ui = &eng().media_ui;
    if let Some(wait) = setup.join_giveup() {
        media.set_join_giveup(wait);
    }
    // A resumed call is the same call, and what the user switched — mute above all — is
    // still what they want. Its toggles are this session's from before the session
    // exists, so not one captured frame is read against anything else: a muted user who
    // drops off the network comes back muted, and one who presses mute while it comes up
    // is muted from that moment. (Every session used to start with new ones, all off,
    // while the page went on showing the old.) A new call makes its own switches here.
    let (toggles, fresh) = match &setup {
        Setup::Resume(toggles, _) => (toggles.clone(), None),
        Setup::Start { .. } | Setup::Answer { .. } => {
            let fresh = crate::call::switches::CallMedia::new();
            (fresh.toggles.clone(), Some(fresh))
        }
    };
    if fresh.is_some() {
        // This peer's remembered volume, applied from the first decoded frame rather than
        // when the UI gets round to asking. Mute and the shared-audio level are per-call
        // and reset here; the saved levels are not touched. A resumed call keeps them all,
        // the gain the engine was applying included.
        crate::call::volume::reset_for_new_call();
        // The previews start as they always have — today's size, unmetered — until this
        // call's page shows it reports their tiles and acknowledges them. A resumed call's
        // page already has.
        media_shell::frames::new_call();
        // Which audio a share carries is chosen per call, and the choice drives this
        // call's audio-track switch directly: the track is on exactly while there is
        // something selected to send on it. A resumed call's choice, and the switch it
        // drives, are the ones already bound.
        #[cfg(not(target_os = "android"))]
        media_shell::appaudio::bind(toggles.screen_audio_on.clone());
        toggles
            .voice_gain
            .store(voice_gain, std::sync::atomic::Ordering::Relaxed);
    }
    // The session is about to derive the room's keys: the room is spent from here on.
    if !crate::call::reconnect::claim_room(&mut *inner.lock().await, &call_id) {
        return Err("this call room was already used".into());
    }
    let connected = Arc::new(AtomicBool::new(false));
    let voice = Arc::new(AtomicBool::new(false));
    let peer_media2 = Arc::new(AtomicBool::new(peer_media2_now));
    let video_ready = Arc::new(AtomicBool::new(false));
    let peer_camera = Arc::new(AtomicBool::new(false));
    let peer_screen = Arc::new(AtomicBool::new(false));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();

    // The media session itself: voice exactly as before, plus negotiated camera /
    // screen / screen-audio tracks (see client-core's `media` module for the design).
    {
        let key_b64 = key_b64.clone();
        let toggles = toggles.clone();
        let peer_media2 = peer_media2.clone();
        let io = client_core::media::MediaIo {
            audio,
            camera: media_shell::SlotSource::camera(media_ui.clone()),
            screen: media_shell::SlotSource::screen(media_ui.clone(), toggles.screen_width.clone()),
            screen_audio: media_shell::SystemAudioSource::new(),
            sink: media_shell::ShellSink {
                ui: media_ui.clone(),
                aux: aux_tx,
            },
            // Hardware H.264 where this machine has proved it works; software
            // otherwise, and software again the moment a hardware encoder misbehaves.
            // Android has no hardware factory: the Kotlin bridge hands over raw I420/RGBA
            // frames, and the engine's built-in software encoder encodes them.
            #[cfg(not(target_os = "android"))]
            encoders: Some(hwenc::factory()),
            #[cfg(target_os = "android")]
            encoders: None,
        };
        eng().spawn(async move {
            // The session's own reason for ending was discarded here. That is the half of
            // E-7 no log could see: a call that failed inside the media loop — keys that
            // never opened a frame, a relay that stopped forwarding — looked from outside
            // exactly like one that ended normally.
            // The line that separates "the session never started" from "it started and went
            // quiet". Everything inside `run_media_call`'s loop is bounded — a peer that
            // never joins, a peer that joins and sends nothing that opens — and every one of
            // those ends with the error logged below. So if this line appears and neither a
            // `VoiceFlowing` nor an error follows, the fault is inside the loop; if it never
            // appears at all, the call died in setup above.
            crate::diag!("[call] media session starting");
            if let Err(error) = client_core::media::run_media_call(
                media,
                &key_b64,
                caller,
                peer_media2,
                io,
                stop_rx,
                toggles,
                ev_tx,
            )
            .await
            {
                crate::diag!("[call] media session ended with error: {error}");
            }
        });
    }

    // Event pump: engine → UI, and session-state cleanup on end.
    {
        use client_core::media::{MediaEvent, Track};
        let inner = inner.clone();
        let client = client.clone();
        let connected = connected.clone();
        let voice = voice.clone();
        let clock = clock.clone();
        let video_ready = video_ready.clone();
        let peer_camera = peer_camera.clone();
        let peer_screen = peer_screen.clone();
        let call_id = call_id.clone();
        let call_instance_id_for_events = call_instance_id.clone();
        let offer_id_for_events = offer_id.clone();
        let ring_for_events = ring_handle.clone();
        let stop_for_events = stop_tx.clone();
        eng().spawn(async move {
            let mut ended = false;
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    MediaEvent::Connected => {
                        let mut session = inner.lock().await;
                        let transition = session.calls().registry.transition(
                            &call_instance_id_for_events,
                            &offer_id_for_events,
                            client_core::callstate::CallPhase::Active,
                            now_secs(),
                        );
                        if !matches!(
                            transition,
                            client_core::callstate::TransitionDecision::Applied
                                | client_core::callstate::TransitionDecision::Duplicate
                        ) {
                            // A room connection is not an answer decision. Refuse
                            // media until the authenticated caller-issued winner has
                            // advanced this exact offer to Winner.
                            let _ = stop_for_events.send(true);
                            let should_signal = !matches!(
                                transition,
                                client_core::callstate::TransitionDecision::Terminal(_)
                            );
                            if should_signal {
                                let _ = record_call_terminal(&mut session,
                                    &call_instance_id_for_events,
                                    &offer_id_for_events,
                                    client_core::callstate::CallTerminalReason::TransportError);
                            }
                            if let Some(call) = session.call.take_if(|call| call.call_id == call_id)
                            {
                                if should_signal {
                                    if call.caller {
                                        send_call_terminal_everywhere(
                                            &client,
                                            &mut session,
                                            &call.peer_username,
                                            &call.peer_key,
                                            &call.call_instance_id,
                                            &call.offer_id,
                                            client_core::callstate::CallTerminalReason::TransportError,
                                        );
                                    } else {
                                        let _ = send_call_terminal_to_device(
                                            &client,
                                            &mut session,
                                            &call.peer_device_key,
                                            &call.peer_reply_to_mailbox,
                                            &call.call_instance_id,
                                            &call.offer_id,
                                            client_core::callstate::CallTerminalReason::TransportError,
                                        );
                                    }
                                }
                                log_call_end(
                                    &mut session,
                                    &call.peer_key,
                                    call.caller,
                                    &call.clock,
                                );
                            }
                            drop(session);
                            eng().end_system_call(&ring_for_events, telecom::cause::ERROR);
                            eng().emit("call", serde_json::json!({ "kind": "ended" }));
                            break;
                        }
                        drop(session);
                        // The room is up and the winner check passed. `connected` keeps its
                        // existing meaning here — every gate that reads it (the capsule
                        // poll, the resume paths) is about "this call reached the room" —
                        // but nothing is claimed to the *user* yet: that waits for audio
                        // that actually opened (E-7).
                        connected.store(true, Relaxed);
                    }
                    MediaEvent::VoiceFlowing => {
                        // A frame decrypted and decoded. This is the first moment anything
                        // is entitled to say the call is up: the room, the relay and the
                        // direction-derived track keys have all just been proved to agree.
                        //
                        // `Connected` used to carry this, and it only ever meant the relay
                        // reported two peers in the room — so a call whose frames never
                        // opened at either end ran a timer over total silence, and took the
                        // system call out of CONNECTING while it did.
                        eng().system_call_active(&ring_for_events);
                        voice.store(true, Relaxed);
                        // A resumed call is back: the delivery socket can rest again.
                        crate::delivery_link::call_resumed();
                        // The call is up (again): a resumed session runs on the dropped
                        // call's clock, so the chip spans the whole call.
                        clock.heard();
                        eng().emit("call", serde_json::json!({ "kind": "connected" }));
                    }
                    MediaEvent::VideoReady(ready) => {
                        video_ready.store(ready, Relaxed);
                        eng().emit(
                            "call",
                            serde_json::json!({ "kind": "video_ready", "ready": ready }),
                        );
                    }
                    MediaEvent::PeerTrack { track, on } => {
                        let name = match track {
                            Track::Camera => {
                                peer_camera.store(on, Relaxed);
                                "camera"
                            }
                            Track::Screen => {
                                peer_screen.store(on, Relaxed);
                                "screen"
                            }
                            Track::ScreenAudio => "screen_audio",
                            Track::Control => continue,
                        };
                        eng().emit(
                            "call",
                            serde_json::json!({ "kind": "peer_track", "track": name, "on": on }),
                        );
                    }
                    MediaEvent::PeerLeft | MediaEvent::Ended => {
                        // Whatever comes of it, the call's media stopped here: if it is not
                        // resumed, its connected time ends now, not when its end is decided.
                        clock.lost();
                        ended = true;
                        let mut s = inner.lock().await;
                        if let Some(call) = s.call.take_if(|c| c.call_id == call_id) {
                            // A CONNECTED call losing its media leg is a network drop
                            // until the peer's terminal says otherwise (a deliberate
                            // hangup closes the room first; the terminal control lands
                            // within the grace) — hold the state for a silent resume.
                            if let Some(of) = call.unjoined_resume().cloned() {
                                // A resume whose voice never flowed: inside its window one
                                // attempt, not the end — back to waiting, where the owner
                                // offers a fresh room; past it (or locked), the call is over,
                                // and the peer is told.
                                if tokio::time::Instant::now() < of.deadline && s.account.is_some()
                                {
                                    crate::diag!("[call] resumed session ended before the peer was heard: waiting for the resume again");
                                    s.reconnect = Some(PendingReconnect::again(&call, &of));
                                } else {
                                    let rc = end_unjoined_resume(&mut s, call);
                                    tell_peer_resume_failed(&client, &mut s, &rc);
                                }
                            } else if connected.load(Relaxed) && s.account.is_some() {
                                // The user's switches go with it, and with them the
                                // call's capture: it is not over.
                                let rc = PendingReconnect::of(&call);
                                let deadline = rc.deadline;
                                s.reconnect = Some(rc);
                                drop(s);
                                // The peer's streams went with the media leg, and a session
                                // that ends says nothing about them. Their tiles come down
                                // now — the resumed session starts with none, which is what
                                // `call_status` reports — and come back with the peer's
                                // tracks, instead of freezing on a last frame until the
                                // page's stale-tile reaper notices.
                                for (on, track, name) in [
                                    (&call.peer_camera, Track::Camera, "camera"),
                                    (&call.peer_screen, Track::Screen, "screen"),
                                ] {
                                    if on.swap(false, Relaxed) {
                                        media_shell::peer_track_off(&eng().media_ui, track);
                                        eng().emit(
                                            "call",
                                            serde_json::json!({
                                                "kind": "peer_track", "track": name, "on": false,
                                            }),
                                        );
                                    }
                                }
                                start_call_reconnect(
                                    inner.clone(),
                                    client.clone(),
                                    call.call_id.clone(),
                                    deadline,
                                );
                            } else {
                                // The media leg is gone for good (never connected, or the
                                // vault closed under it): the system call goes with it.
                                // Never connected, the peer is still ringing or waiting for
                                // the room: it is told the call is over.
                                if !connected.load(Relaxed) {
                                    crate::call::ring_out::tell_peer_never_joined(
                                        &client, &mut s, &call,
                                    );
                                }
                                eng().end_system_call(&call.ring_handle, telecom::cause::REMOTE);
                                log_call_end(&mut s, &call.peer_key, call.caller, &call.clock);
                                eng().emit("call", serde_json::json!({ "kind": "ended" }));
                            }
                        }
                        break;
                    }
                }
            }
            // The session went away without saying it ended (its task died): its media
            // stopped all the same, and a call left up after it is not connected time.
            if !ended {
                crate::diag!("[call] media session gone without an end");
                clock.lost();
            }
        });
    }

    // Outgoing ring timeout: nobody picked up → tear down and tell the peer, when the callee's
    // ring is over (`call::ring_out`). Not for a resumed call's room, which the owner joins as
    // the "caller": nothing rings there, the drop's resume window bounds it, and a peer whose
    // network is still down may take most of that window to come — at 45 s this used to end a
    // call that had been up for minutes as "No answer", with a terminal naming an offer the
    // offline peer had never seen.
    if let Some(ring_expires_at) = setup.ring_out(caller) {
        crate::call::ring_out::spawn_ring_out_timer(
            inner.clone(),
            client.clone(),
            call_id.clone(),
            ring_expires_at,
        );
    }

    let mut s = inner.lock().await;
    // The lock was released across the join: a caller cancellation or a sibling's
    // terminal may have ended this call while the room was coming up.
    if let Err(error) = call_still_live(&s, client, &call_instance_id) {
        let _ = stop_tx.send(true);
        return Err(error);
    }
    // Never over a call that is there: one call at a time is the invariant everything else
    // (the capture guard included) leans on. A new call has the slot to itself by now, so
    // finding one means something let it go too early; the session just built stands down.
    // (An answer's own won claim is in `answering`, and is taken below.)
    let others_answering = matches!(setup, Setup::Start { .. }) && s.answering.is_some();
    if s.call.is_some()
        || others_answering
        || (fresh.is_some() && (s.reconnect.is_some() || s.resuming.is_some()))
    {
        crate::diag!("[call] media session NOT installed: another call holds the slot");
        let _ = stop_tx.send(true);
        return Err("another call is in progress".into());
    }
    // A resumed session takes the call's switches from where they waited for it — and is
    // installed only if they are still there: a hang-up, the peer's terminal, the window
    // running out or the vault locking while it joined took them, and with them the call.
    // An answered call likewise, from the won claim that waited for it.
    // (Whether the peer holds a dropped call as long as we do, and what a resume resumes.)
    let (switches, peer_device_key, peer_resumes, resume_of, rooms) = match (setup, fresh) {
        // The callee's caps arrive with its claim (`call/claim.rs`).
        (Setup::Start { .. }, Some(fresh)) => {
            (fresh, peer_key.clone(), false, None, vec![call_id.clone()])
        }
        (Setup::Answer { peer_resumes }, Some(fresh)) => {
            if s.answering
                .take_if(|a| a.offer.call_instance_id == call_instance_id)
                .is_none()
            {
                let _ = stop_tx.send(true);
                return Err("the call ended while it was being answered".into());
            }
            (
                fresh,
                peer_key.clone(),
                peer_resumes,
                None,
                vec![call_id.clone()],
            )
        }
        (_, _) => match crate::call::reconnect::finish_resume(&mut s, &call_id) {
            // The device that was in the call (and that a later resume is checked against).
            Some(r) => {
                let of = r.rc.resume_of();
                let peer_resumes = r.rc.peer_resumes;
                // (Bounded: a call that flaps for hours keeps its last rooms only.)
                let mut rooms = r.rc.rooms.clone();
                rooms.push(call_id.clone());
                let rooms = rooms.split_off(rooms.len().saturating_sub(32));
                let switches = r.rc.media.with_toggles(toggles);
                // The session has run on the clock it took from this resume (`clock_for`):
                // a room is joined once, so it cannot be another's. Said if it ever is.
                if !r.rc.clock.same(&clock) {
                    crate::diag!("[call] resumed session: not on the dropped call's clock");
                }
                (
                    switches,
                    r.rc.peer_device_key,
                    peer_resumes,
                    Some(of),
                    rooms,
                )
            }
            None => {
                let _ = stop_tx.send(true);
                return Err("the call ended while it was being resumed".into());
            }
        },
    };
    s.call = Some(CallCtl {
        answer_arbiter: caller.then(|| {
            client_core::callstate::AnswerArbiter::new(call_instance_id.clone(), offer_id.clone())
        }),
        call_instance_id,
        offer_id,
        ring_handle,
        call_id,
        peer_username,
        peer_device_key,
        peer_key,
        peer_reply_to_mailbox,
        caller,
        media: switches,
        connected,
        clock,
        peer_media2,
        video_ready,
        peer_camera,
        peer_screen,
        transport,
        ring_fanout,
        busy_devices: std::collections::HashSet::new(),
        stop: stop_tx,
        peer_resumes,
        resume_of,
        voice,
        rooms,
    });
    Ok(())
}

/// The clock (`call::clock`) of the session being set up in room `call_id`: a new call's
/// own; a resumed session goes on with the dropped call's, from where it waits for this room
/// — and never anything else's. (A resume nothing waits for any more is not installed: the
/// clock it gets goes unused.)
pub(crate) fn clock_for(s: &Session, setup: &Setup, call_id: &str) -> CallClock {
    match setup {
        Setup::Resume(..) => s
            .resuming
            .as_ref()
            .filter(|r| r.call_id == call_id)
            .map(|r| r.rc.clock.clone())
            .unwrap_or_default(),
        Setup::Start { .. } | Setup::Answer { .. } => CallClock::new(),
    }
}

/// How a call being set up came to be — which decides whose switches it runs with and what
/// must still be there, under the install lock, for it to be installed.
pub(crate) enum Setup {
    /// We placed it (`call_start`): new switches; `CallSlot` holds the account meanwhile.
    /// With the offer's ring deadline (local seconds), which its ring-out keeps to
    /// (`call::ring_out`).
    Start { ring_expires_at: u64 },
    /// We answered and won: new switches; installed only by taking the won claim from
    /// `Session::answering` (see there). With whether the caller's offer advertised
    /// `client_core::media::RESUME2_CAP`.
    Answer { peer_resumes: bool },
    /// It dropped and is coming back: the dropped call's toggles (see
    /// [`crate::call::switches`]); installed only by taking it from `Session::resuming`.
    /// With when the drop's resume window closes.
    Resume(client_core::media::MediaToggles, tokio::time::Instant),
}

impl Setup {
    /// Whether this session is an outgoing ring, bounded by the ring timeout — a call we
    /// placed, never a resume (which the pair's owner joins as the caller) — and the ring's
    /// deadline if it is.
    pub(crate) fn ring_out(&self, caller: bool) -> Option<u64> {
        match self {
            Setup::Start { ring_expires_at } if caller => Some(*ring_expires_at),
            _ => None,
        }
    }

    /// How long this session waits in its room for the peer to join, when that is not the
    /// ordinary [`client_core::media::PEER_JOIN_GIVEUP`] (an answered call's: its caller is
    /// in the room already). A resume, as long as its window lasts: the other end may join
    /// late, when its network is back. A call we placed, for as long as the callee can still
    /// answer it, and then the ordinary wait for the winner (`call::ring_out::join_giveup`).
    pub(crate) fn join_giveup(&self) -> Option<std::time::Duration> {
        match self {
            Setup::Resume(_, deadline) => {
                Some(deadline.saturating_duration_since(tokio::time::Instant::now()))
            }
            Setup::Start { ring_expires_at } => Some(crate::call::ring_out::join_giveup(
                *ring_expires_at,
                now_secs(),
            )),
            Setup::Answer { .. } => None,
        }
    }
}

/// Send a final outcome to every verified peer device. Network-free: the sealed copies
/// go to the durable control outbox, which posts them off-lock.
pub(crate) fn send_call_terminal_everywhere(
    client: &Arc<Client>,
    s: &mut Session,
    peer_username: &str,
    peer_key: &str,
    call_instance_id: &str,
    offer_id: &str,
    reason: client_core::callstate::CallTerminalReason,
) {
    let multi = s.multi_device;
    let actor_device_id = s.history.self_device_id();
    let expires_at = now_secs().saturating_add(client_core::callstate::CALL_SIGNAL_TTL_SECS);
    let contact = contact_for(peer_username, peer_key);
    let envelopes = {
        let sess = &mut *s;
        let Some(account) = sess.account.as_mut() else {
            return;
        };
        let Ok(primary) = client.prepare_call_terminal_v2(
            account,
            &contact,
            call_instance_id,
            offer_id,
            reason,
            &actor_device_id,
            expires_at,
        ) else {
            return;
        };
        let mut envelopes = vec![primary];
        if multi {
            if let Ok(mut extras) = client.extra_call_terminal_envelopes_v2(
                account,
                &sess.history,
                &contact,
                call_instance_id,
                offer_id,
                reason,
                &actor_device_id,
                expires_at,
            ) {
                envelopes.append(&mut extras);
            }
        }
        envelopes
    };
    let _ = post_call_controls(client, s, &envelopes);
    // The same outcome on the capsule layer, so a peer device whose vault is locked (or
    // whose process slept after posting a native ring) can still stop ringing.
    send_terminal_capsules(
        s,
        client,
        peer_username,
        call_instance_id,
        offer_id,
        reason,
        expires_at,
    );
}

/// Send a final outcome to the exact authenticated peer device route.
#[allow(clippy::too_many_arguments)]
pub(crate) fn send_call_terminal_to_device(
    client: &Arc<Client>,
    s: &mut Session,
    peer_device_key: &str,
    peer_reply_to_mailbox: &str,
    call_instance_id: &str,
    offer_id: &str,
    reason: client_core::callstate::CallTerminalReason,
) -> Result<(), String> {
    let actor_device_id = s.history.self_device_id();
    let expires_at = now_secs().saturating_add(client_core::callstate::CALL_SIGNAL_TTL_SECS);
    let envelope = {
        let account = s.account.as_mut().ok_or("locked")?;
        client
            .prepare_call_terminal_v2_to_mailbox(
                account,
                peer_device_key,
                peer_reply_to_mailbox,
                call_instance_id,
                offer_id,
                reason,
                &actor_device_id,
                expires_at,
            )
            .map_err(|error| error.to_string())?
    };
    post_call_controls(client, s, &[envelope])
        .into_iter()
        .next()
        .unwrap_or_else(|| Err("terminal control was not queued".into()))
}

/// Send one answer claim to the exact caller device authenticated by the offer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn send_call_claim_to_origin(
    client: &Arc<Client>,
    s: &mut Session,
    caller_identity_key: &str,
    caller_reply_to_mailbox: &str,
    call_instance_id: &str,
    offer_id: &str,
    claim_nonce: &str,
    answering_device_id: &str,
    reply_to_mailbox: &str,
    expires_at: u64,
) -> Result<(), String> {
    let envelope = {
        let account = s.account.as_mut().ok_or("locked")?;
        client
            .prepare_call_answer_claim_v2_to_mailbox(
                account,
                caller_identity_key,
                caller_reply_to_mailbox,
                call_instance_id,
                offer_id,
                claim_nonce,
                answering_device_id,
                reply_to_mailbox,
                expires_at,
            )
            .map_err(|error| error.to_string())?
    };
    post_call_controls(client, s, &[envelope])
        .into_iter()
        .next()
        .unwrap_or_else(|| Err("answer claim was not queued".into()))
}

/// Route the caller's idempotent winner acknowledgement to the exact winner, then
/// best-effort copies to siblings so their stale rings stop immediately.
#[allow(clippy::too_many_arguments)]
pub(crate) fn send_call_winner_everywhere(
    client: &Arc<Client>,
    s: &mut Session,
    peer_username: &str,
    winner_identity_key: &str,
    call_instance_id: &str,
    offer_id: &str,
    claim_nonce: &str,
    winner_device_id: &str,
    winner_reply_to_mailbox: &str,
) -> Result<(), String> {
    let multi = s.multi_device;
    let expires_at = now_secs().saturating_add(client_core::callstate::CALL_SIGNAL_TTL_SECS);
    // Using the winner identity as the fanout contact makes the helper include the
    // primary mailbox when a linked device won, while still covering every sibling.
    let contact = contact_for(peer_username, winner_identity_key);
    let envelopes = {
        let sess = &mut *s;
        let account = sess.account.as_mut().ok_or("locked")?;
        let exact = client
            .prepare_call_winner_v2_to_mailbox(
                account,
                winner_identity_key,
                winner_reply_to_mailbox,
                call_instance_id,
                offer_id,
                claim_nonce,
                winner_device_id,
                expires_at,
            )
            .map_err(|error| error.to_string())?;
        let mut envelopes = vec![exact];
        if multi {
            if let Ok(mut extras) = client.extra_call_winner_envelopes_v2(
                account,
                &sess.history,
                &contact,
                call_instance_id,
                offer_id,
                claim_nonce,
                winner_device_id,
                expires_at,
            ) {
                envelopes.append(&mut extras);
            }
        }
        envelopes
    };
    let results = post_call_controls(client, s, &envelopes);
    if results.first().is_some_and(Result::is_ok) {
        Ok(())
    } else {
        Err("winner acknowledgement could not be delivered".into())
    }
}

/// Report this device busy without cancelling sibling rings.
pub(crate) fn send_call_busy_to_origin(
    client: &Arc<Client>,
    s: &mut Session,
    caller_identity_key: &str,
    caller_reply_to_mailbox: &str,
    call_instance_id: &str,
    offer_id: &str,
) -> Result<(), String> {
    let device_id = s.history.self_device_id();
    let expires_at = now_secs().saturating_add(client_core::callstate::CALL_SIGNAL_TTL_SECS);
    let envelope = {
        let account = s.account.as_mut().ok_or("locked")?;
        client
            .prepare_call_busy_v2_to_mailbox(
                account,
                caller_identity_key,
                caller_reply_to_mailbox,
                call_instance_id,
                offer_id,
                &device_id,
                expires_at,
            )
            .map_err(|error| error.to_string())?
    };
    post_call_controls(client, s, &[envelope])
        .into_iter()
        .next()
        .unwrap_or_else(|| Err("busy control was not queued".into()))
}
