// ═══════════════════════════════════════════════════════════════════════════════
// Voice calls: overlay UI over backend call events. All media/crypto is native —
// this file only shows state and pushes buttons.
// ═══════════════════════════════════════════════════════════════════════════════
const callUi = {
  mode: null, username: null, startedAt: 0, timer: null, muted: false,
  // media v2 state
  videoReady: false, cameraOn: false, screenOn: false, screenAudioOn: false,
  screenAudioAvail: false, peerCam: false, peerScr: false, channel: null,
  // Desktop diagnostics from the backend: where video encoding ended up
  // ('hardware' | 'software' | 'idle'), why if it declined, and which media transport
  // the call negotiated ('quic' | 'ws').
  videoEncode: 'idle', videoEncodeWhy: null, transport: null,
  // Which way the share's audio is taken ('exclude' | 'byapp' | 'endpoint' | 'apps' |
  // 'off' | 'android'), and why when it fell back.
  shareAudioRoute: 'off', shareAudioWhy: null,
  // user hung up while setup was still in flight → kill the call when it lands
  cancelled: false,
  // group call: same overlay, voice-only; `peers` = usernames with audio flowing
  group: false, peers: new Set(),
  // group call: everyone heard in it since we joined, and whose leave was announced
  everPeers: new Set(), leftSaid: new Set(),
  // 1:1 media leg dropped, backend resuming silently — freezes the timer text
  reconnecting: false,
  // Android: call audio routed to the loudspeaker (earpiece is the default).
  speakerOn: false,
  // The user tapped the loudspeaker button before the call connected. Kept apart from
  // `speakerOn` on purpose: that one also mirrors the platform's route once connected.
  speakerArmed: false,
  // Minimised into the corner bubble (the rest of the app is in use).
  collapsed: false,
  // The call is shown in a window of its own (91-callwin.js): this window is the chat
  // again, with the call as a small card, and paints none of its video.
  away: false,
  // Android audio routes: {bt, bt_name, route} from the backend; null off-call.
  // pendingRoute = user's pick made before 'connected' (applied when audio starts).
  routes: null, pendingRoute: null,
};

// The speaker/route button: with a Bluetooth headset connected it becomes a
// Bluetooth-marked route chooser; without one it stays the plain loudspeaker toggle.
function updateRouteBtn() {
  const b = $('#call-speaker');
  const r = callUi.routes;
  if (r && r.bt) {
    b.innerHTML = icon('bt');
    b.setAttribute('aria-label', 'Audio output');
    b.classList.toggle('on', r.route === 'bluetooth' || r.route === 'speaker');
  } else {
    // Mirror the platform's route only once audio is up. Before that the reported
    // route is not the call's: while a phone rings, the system has the ringtone on the
    // loudspeaker and says so. Reading that as "the user wants speaker" is how an
    // answered call used to come up on the loudspeaker, button lit, with nobody having
    // touched it — the connect step below then asked for exactly that.
    if (r && callUi.mode === 'connected') callUi.speakerOn = r.route === 'speaker';
    b.innerHTML = icon('vol');
    b.setAttribute('aria-label', 'Loudspeaker');
    b.classList.toggle('on', callUi.speakerOn);
  }
}

async function refreshRoutes() {
  if (!IS_ANDROID || !callUi.mode) return;
  try { callUi.routes = await invoke('call_audio_routes'); } catch (_) { return; }
  updateRouteBtn();
}

// The frames themselves are painted by `onMediaFrame` (86-callstage.js).
// (Re)bind the frame channel — called when a call starts, after webview reloads, and when
// the backend finds the channel stuck (`media_rebind`).
async function bindMediaChannel() {
  if (callUi.away) return; // the call's own window has the frames
  try {
    const { Channel } = window.__TAURI__.core;
    const ch = new Channel();
    ch.onmessage = onMediaFrame;
    await invoke('call_media_channel', { channel: ch });
    if (typeof resayRooms === 'function') resayRooms();
    const old = callUi.channel;
    callUi.channel = ch; // keep alive
    // Let the old channel go. A channel delivers in order and holds anything that arrives
    // ahead of a gap; one stuck behind a lost frame would otherwise keep every frame sent
    // into it, megabytes each, for as long as the page lives.
    if (old && old !== ch && typeof old.cleanupCallback === 'function') old.cleanupCallback();
  } catch (e) { console.error('media channel bind failed:', e); }
}

function setCallButtons() {
  const inCall = callUi.mode === 'connected';
  // A group call offers sharing only once its own `video_ready` has come (89-groupstage.js):
  // without it the shell answers every share command "no active call".
  const vid = inCall && callUi.videoReady && (!callUi.group || groupShareReady());
  // A group call shares screens only (its camera is not built yet).
  $('#call-cam').hidden = !vid || callUi.group;
  $('#call-share').hidden = !vid;
  $('#call-cam').innerHTML = icon(callUi.cameraOn ? 'cam' : 'camoff');
  $('#call-cam').classList.toggle('on', callUi.cameraOn);
  $('#call-share').classList.toggle('on', callUi.screenOn);
  // Both people may share at once; the button only ever says which way it goes.
  $('#call-share').title = callUi.screenOn ? 'Stop sharing' : 'Share your screen';
  // The per-person voice menu only exists where there is one person to point at.
  if (typeof syncCallMenus === 'function') syncCallMenus();
}

// What we send is a tile on the stage like everything else — see updateSelfStage
// (86-callstage.js).

// Mute is shown in two places (control bar + bubble); one writer keeps them in step.
function paintMuted(on) {
  callUi.muted = on;
  for (const id of ['#call-mute', '#cm-mute']) {
    $(id).innerHTML = icon(on ? 'micoff' : 'mic');
    $(id).classList.toggle('on', on);
  }
}

// Identity and status live in two slots at once (top bar on a phone, control pill on
// a desktop window — see the CSS), plus the bubble; every writer goes through these.
function paintCallId() {
  const name = callUi.username || '—';
  $('#call-topname').textContent = name;
  $('#call-barname').textContent = name;
  $('#cm-awayname').textContent = name;
  for (const id of ['#call-avatar', '#cm-avatar', '#call-baravatar', '#cm-awayav']) {
    const av = $(id);
    av.textContent = initial(name);
    av.style.setProperty('--av-h', hue(name));
  }
}
// `html` sticks until the next call; omit it to just repaint the current text (used
// when the layout changes, e.g. on collapse/expand).
let callStateHtml = '';
function paintCallState(html) {
  if (html !== undefined) callStateHtml = html;
  $('#call-topstate').innerHTML = callStateHtml;
  $('#call-barstate').innerHTML = callStateHtml;
  paintMiniState(); // and the corner bubble's (81-callmini.js)
}

function showCall(mode, username) {
  const wasMode = callUi.mode;
  callUi.mode = mode;
  if (username) callUi.username = username;
  // Collapse is for a call in progress; an incoming ring always takes the screen.
  if (mode === 'incoming' && callUi.collapsed) setCollapsed(false);
  paintCallId();
  // The collapse control reads as "minimise" on a desktop window and as "back" on a
  // phone, matching where the identity sits in each layout.
  // (A call's own window has "back to the main window" there instead: 91-callwin.js.)
  if (!CALL_WINDOW) $('#call-collapse').innerHTML = icon(window.innerWidth <= 700 ? 'back' : 'pip');
  $('#call-accept').hidden = mode !== 'incoming';
  $('#call-mute').hidden = mode !== 'connected';
  $('#cm-mute').hidden = mode !== 'connected';
  // Nothing to minimise into while a call is only ringing at us.
  $('#call-collapse').hidden = mode === 'incoming';
  // Loudspeaker toggle: phones only (earpiece↔speaker routing; desktop has no
  // earpiece). Available from the first ring — before 'connected' it arms the
  // preference, which is applied to routing the moment audio starts.
  $('#call-speaker').hidden = !IS_ANDROID || mode === 'incoming';
  $('#call-speaker').classList.toggle('on', callUi.speakerOn);
  // Call settings (gear, top-right): audio prefs modal — see below.
  $('#call-gear').hidden = mode === 'incoming';
  if (mode === 'connected') {
    // Sync persisted prefs into the backend on connect (a fresh process starts with
    // backend defaults, which may not match; routing resets with each audio session).
    invoke('call_set_noise_suppression', { on: nsOn() }).catch(() => {});
    invoke('call_set_echo_cancellation', { on: ecOn() }).catch(() => {});
    invoke('call_set_share_buffer', { ms: shareBufPref() }).catch(() => {});
    // Device pins are re-asserted the same way. Setting one it already holds is a
    // no-op in the backend, so this never rebuilds a healthy stream mid-call.
    applyAudioDevicePrefs();
    if (IS_ANDROID && callUi.pendingRoute) {
      // Route picked while still ringing/connecting: apply now that audio exists.
      const want = callUi.pendingRoute;
      callUi.pendingRoute = null;
      invoke('call_set_route', { route: want })
        .then((r) => { callUi.routes = r; updateRouteBtn(); }).catch(() => {});
    } else if (IS_ANDROID && callUi.speakerArmed && !(callUi.routes && callUi.routes.bt)) {
      // The loudspeaker only because the user tapped it while the call was ringing —
      // never because of what the route happened to read at that point.
      callUi.speakerArmed = false;
      invoke('call_set_speaker', { on: true }).catch(() => {});
    } else if (IS_ANDROID) {
      // Nothing was asked for: the button starts unlit, and `refreshRoutes` below
      // lights it only if the live call really is on the loudspeaker.
      callUi.speakerOn = false;
    }
    refreshRoutes();
  }
  if (IS_ANDROID && mode && mode !== 'incoming') refreshRoutes();
  paintCallState(
    mode === 'connecting' ? '<span class="spinner-sm"></span> establishing secure connection…' :
    mode === 'incoming' ? 'incoming call' :
    mode === 'outgoing' ? 'ringing…' :
    // Re-entering 'connected' (reconnect) keeps the running timer's text.
    wasMode === 'connected' ? callStateHtml : '0:00');
  $('#callui').classList.toggle('ringing', mode !== 'connected');
  $('#callui').classList.toggle('incoming', mode === 'incoming');
  $('#callui').hidden = callUi.collapsed || callUi.away;
  $('#callmini').hidden = !(callUi.collapsed || callUi.away);
  // Caller-side ringback while the peer's phone rings; stops the moment audio flows.
  // Callee-side in-app ringtone while the overlay shows 'incoming'; any transition
  // away (accept → connecting, decline/handled → hideCall) silences it.
  if (mode === 'outgoing') startRingback(); else stopRingback();
  if (mode === 'incoming') startIncomingRing(); else stopIncomingRing();
  setCallButtons();
  if (mode === 'connected' && !callUi.timer) {
    // A call's own window opened mid-call counts from when the call began (91-callwin.js).
    callUi.startedAt = callUi.sinceHint || Date.now();
    callUi.timer = setInterval(() => {
      // A tile whose frames stopped arriving is a tile that should not still be up.
      //
      // Belt and braces on purpose. A track going off is announced twice — a `peer_track`
      // event and a zero-sized frame — and this call has now twice ended with a stopped
      // share still showing its last picture on the far side, which means one or both of
      // those announcements does not always arrive. Rather than keep guessing which, the
      // absence of frames is treated as its own evidence: video that has stopped for this
      // long has stopped, whatever the control path said or failed to say.
      reapStaleTiles();
      if (callUi.reconnecting) return; // status line shows "reconnecting…"
      const t = callLength(Math.floor((Date.now() - callUi.startedAt) / 1000));
      paintCallState(callUi.group ? `${t} · ${callUi.peers.size + 1} in call` : t);
      $('#cm-time').textContent = t;
    }, 500);
  }
}

// The running call's length as its history chip will say it: m:ss, and h:mm:ss from an hour.
function callLength(s) {
  s = Math.max(0, s | 0);
  if (s < 3600) return mss(s);
  const m = Math.floor(s / 60) % 60;
  return Math.floor(s / 3600) + ':' + String(m).padStart(2, '0') + ':' + String(s % 60).padStart(2, '0');
}

function hideCall() {
  // End-of-call beep only when a live call ends; a ring that never connected
  // (declined / no answer / cancelled / missed) just goes quiet.
  if (callUi.mode === 'connected') endBeep();
  else { stopRingback(); stopIncomingRing(); }
  clearInterval(callUi.timer);
  callUi.mode = null; callUi.username = null; callUi.timer = null;
  callUi.muted = false;
  callUi.group = false; callUi.peers = new Set();
  callUi.everPeers = new Set(); callUi.leftSaid = new Set();
  callUi.reconnecting = false; callUi.sinceHint = null;
  callUi.speakerOn = false; callUi.speakerArmed = false;
  callUi.routes = null; callUi.pendingRoute = null;
  $('#call-speaker').classList.remove('on');
  $('#call-speaker').innerHTML = icon('vol');
  $('#call-settings').hidden = true;
  // Fullscreen and the stream menus are per-call: a stage still covering the window
  // after a hang-up would leave the app looking wedged.
  if (typeof resetCallMenus === 'function') resetCallMenus();
  closeSharePick(); // the call ended while the picker was up
  if (typeof resetShareApps === 'function') resetShareApps();
  callUi.videoReady = false; callUi.cameraOn = false; callUi.screenOn = false;
  callUi.screenAudioOn = false; callUi.peerCam = false; callUi.peerScr = false;
  $('#call-mute').innerHTML = icon('mic');
  $('#cm-mute').innerHTML = icon('mic');
  $('#cm-mute').classList.remove('on');
  $('#cm-time').textContent = '0:00';
  resetStage(); // every tile down and every picture dropped, ours and theirs
  $('#callui').classList.remove('incoming');
  // Order matters: setCollapsed(false) puts the peer-video element back on the stage
  // before the overlay closes, so the next call starts with the DOM where it belongs.
  setCollapsed(false);
  $('#callui').hidden = true;
  $('#callmini').hidden = true;
  // No window stays fullscreen and no call window stays open after its call (91-callwin.js).
  if (typeof callwinGone === 'function') callwinGone();
}

$('#th-call').onclick = async () => {
  // Already in a call: the call button is the way back to it (you got here by
  // minimising it), not a second dial.
  if (callUi.mode) {
    if (callUi.away) showCallWindow(); // in its own window: that window, in front
    else setCollapsed(false);
    return;
  }
  if (cur.keyChanged || !cur.peer) return;
  // Overlay comes up instantly — key exchange, mic init and the room join run behind
  // this state, and the backend's "outgoing" event flips it to "ringing…".
  callUi.cancelled = false;
  if (cur.kind === 'group') {
    callUi.group = true;
    showCall('connecting', cur.username);
    try { await invoke('group_call_start', { groupId: cur.peer }); }
    catch (e) { toast(say(e), 'err'); hideCall(); }
    return;
  }
  if (cur.kind !== 'chat') return;
  showCall('connecting', cur.display || cur.username);
  try { await invoke('call_start', { username: cur.username }); }
  catch (e) { toast(say(e), 'err'); hideCall(); }
};
async function acceptIncoming() {
  callUi.cancelled = false;
  showCall('connecting');
  try { await invoke(callUi.group ? 'group_call_accept' : 'call_accept'); }
  catch (e) { toast(say(e), 'err'); hideCall(); }
}
$('#call-accept').onclick = acceptIncoming;

// Answer tapped on the OS ring notification is NOT handled here any more: it goes
// straight to the engine, which owns the one answer path (the same one Core-Telecom, a
// headset, and a watch use) and holds the answer for the exact call while the vault is
// opened. The old flag here answered whatever rang inside a 60-second window — including
// a later, unrelated call.
$('#call-hangup').onclick = async () => {
  if (callUi.mode === 'incoming') {
    try { await invoke(callUi.group ? 'group_call_decline' : 'call_decline'); } catch (_) {}
    hideCall();
    return;
  }
  // May race call setup: flag it so a late "outgoing"/"connected" event tears the
  // call down instead of resurrecting the overlay.
  const wasGroup = callUi.group;
  callUi.cancelled = true;
  hideCall();
  try { await invoke(wasGroup ? 'group_call_hangup' : 'call_hangup'); } catch (_) {}
};
$('#call-speaker').onclick = async () => {
  // Bluetooth headset connected: the button is a route chooser, not a toggle — the
  // headset is the default and staying on it must always be one tap away.
  if (callUi.routes && callUi.routes.bt) {
    const r = callUi.routes;
    const current = callUi.pendingRoute || r.route;
    const opts = [
      ['bluetooth', `Bluetooth — ${escapeHtml(r.bt_name || 'headset')}`], // a device's advertised name is not ours
      ['speaker', 'Loudspeaker'],
      ['earpiece', 'Phone earpiece'],
    ];
    const card = openModal(`<h3>Audio output</h3>
      <div class="modal-list">${opts.map(([v, l]) =>
        `<button data-v="${v}" ${v === current ? 'class="sel"' : ''}>${l}${v === current ? '<em>current</em>' : ''}</button>`).join('')}</div>
      <button class="btn btn-ghost btn-sm" id="mo-no">Cancel</button>`, { onCall: true });
    card.querySelectorAll('[data-v]').forEach((b) => {
      b.onclick = async () => {
        closeModal();
        const want = b.dataset.v;
        if (callUi.mode !== 'connected') {
          // Armed — applied the moment audio starts (routing needs a live session).
          callUi.pendingRoute = want;
          callUi.routes = { ...callUi.routes, route: want };
          updateRouteBtn();
          return;
        }
        try {
          callUi.routes = await invoke('call_set_route', { route: want });
          updateRouteBtn();
        } catch (e) { toast(say(e), 'err'); }
      };
    });
    card.querySelector('#mo-no').onclick = closeModal;
    return;
  }
  // No headset: the classic loudspeaker toggle. Flip instantly (the tap must feel
  // immediate); the routing call confirms right after and reverts on failure.
  const want = !callUi.speakerOn;
  callUi.speakerOn = want;
  $('#call-speaker').classList.toggle('on', want);
  if (callUi.mode !== 'connected') { callUi.speakerArmed = want; return; } // applied when audio starts
  try {
    const on = await invoke('call_set_speaker', { on: want });
    callUi.speakerOn = on;
    $('#call-speaker').classList.toggle('on', on);
  } catch (e) {
    callUi.speakerOn = !want;
    $('#call-speaker').classList.toggle('on', !want);
    toast(say(e), 'err');
  }
};

// ── Call settings modal (gear, top-right of the call screen) ─────────────────────
// Noise suppression (desktop: RNNoise; Android: the platform NoiseSuppressor) and
// share-system-audio. Both persisted across calls and app restarts; on by default.
const nsOn = () => localStorage.getItem('sona-ns') !== '0';
// Echo cancellation (desktop microphone; Android's is the platform's and not optional).
const ecOn = () => localStorage.getItem('sona-ec') !== '0';
// Outbound video always adapts to the link now; the switch that once turned it off is
// gone, so its stored choice is dropped rather than left behind.
localStorage.removeItem('sona-adaptive');
// How much of the *peer's* shared sound to hold back before playing it, in ms; 0 is
// automatic. About this end's connection, so it outlives the call (unlike the share's
// volume, which is about one share).
const SHARE_BUF_CHOICES = [0, 150, 500, 1000];
const shareBufPref = () => {
  const ms = Number(localStorage.getItem('sona-sharebuf'));
  return SHARE_BUF_CHOICES.includes(ms) ? ms : 0;
};
const shareAudioPref = () => localStorage.getItem('sona-sharesysaudio') !== '0';
// One writer for the share-system-audio preference, because it is shown in two places
// (the gear's switch and the share picker's checkbox) and changing either has to move
// the other — including when the picker is what changed it.
function setShareAudioPref(on) {
  localStorage.setItem('sona-sharesysaudio', on ? '1' : '0');
  $('#cset-shareaudio').classList.toggle('on', on);
  $('#sp-audio').classList.toggle('on', on);
  $('#sp-audio').setAttribute('aria-checked', on ? 'true' : 'false');
  // The app list is what system audio being off looks like: show or hide it with this.
  if (typeof syncShareApps === 'function') syncShareApps();
}

$('#call-gear').onclick = async () => {
  const pane = $('#call-settings');
  pane.hidden = !pane.hidden;
  $('#cset-ns').classList.toggle('on', nsOn());
  $('#cset-ec').classList.toggle('on', ecOn());
  $('#cset-ec').hidden = $('#cset-ec-hint').hidden = IS_ANDROID;
  $('#cset-shareaudio').classList.toggle('on', shareAudioPref());
  $('#cset-sharebuf').value = String(shareBufPref());
  if (!pane.hidden) {
    // Row only where the platform can capture system audio (e.g. not macOS).
    await refreshScreenAudioAvail();
    $('#cset-shareaudio').hidden = !callUi.screenAudioAvail;
    $('#cset-shareaudio-hint').hidden = !callUi.screenAudioAvail;
    $('#cset-devices').hidden = IS_ANDROID || !audioDev.supported;
    if (!IS_ANDROID) refreshAudioDevices();
    // Where video encoding ended up, and on which transport. Shown only while it matters
    // (a call with video negotiated). 'idle' is its own answer, not a synonym for
    // software: nothing opens an encoder until this machine actually has a frame to send,
    // so a call where only the peer is sharing has not decided anything yet. Saying
    // "software" there was wrong, and it masked a real hardware failure on the other end.
    // The reason line is only worth showing when a backend declined and said why.
    const hw = $('#cset-hw');
    hw.hidden = !callUi.videoReady;
    const enc = {
      hardware: 'hardware (GPU)',
      software: 'software (CPU)',
      idle: 'not encoding yet',
    }[callUi.videoEncode] || 'software (CPU)';
    const via = callUi.transport === 'quic' ? 'QUIC'
      : callUi.transport === 'ws' ? 'WebSocket (fallback)' : null;
    // And, while a share sends audio, which way that audio is taken (Windows and Linux):
    // only the fallback, the output device, leans on the echo canceller.
    const route = {
      exclude: 'everything except Sona',
      byapp: 'everything except Sona, app by app',
      endpoint: 'output device + echo canceller',
      apps: 'chosen apps',
    }[callUi.shareAudioRoute];
    hw.textContent = `Video encoding: ${enc}`
      + (via ? ` · media over ${via}` : '')
      + (callUi.videoEncode === 'software' && callUi.videoEncodeWhy
        ? ` — ${callUi.videoEncodeWhy}` : '')
      + (callUi.screenAudioOn && route
        ? ` · share audio: ${route}`
          + (callUi.shareAudioWhy ? ` (${callUi.shareAudioWhy})` : '')
        : '');
  }
  if (typeof syncShareApps === 'function') syncShareApps();
};
// Tap outside the card closes the modal.
$('#call-settings').onclick = (e) => {
  if (e.target === $('#call-settings')) {
    $('#call-settings').hidden = true;
    if (typeof syncShareApps === 'function') syncShareApps();
  }
};
$('#cset-ns').onclick = async () => {
  const next = !nsOn();
  try {
    await invoke('call_set_noise_suppression', { on: next });
    localStorage.setItem('sona-ns', next ? '1' : '0');
    $('#cset-ns').classList.toggle('on', next);
  } catch (e) { toast(say(e), 'err'); }
};
$('#cset-ec').onclick = async () => {
  const next = !ecOn();
  try {
    await invoke('call_set_echo_cancellation', { on: next });
    localStorage.setItem('sona-ec', next ? '1' : '0');
    $('#cset-ec').classList.toggle('on', next);
  } catch (e) { toast(say(e), 'err'); }
};
$('#cset-sharebuf').onchange = async (e) => {
  const want = Number(e.target.value);
  try {
    // The backend answers with the depth it actually set (it snaps to what it offers).
    const ms = await invoke('call_set_share_buffer', { ms: want });
    localStorage.setItem('sona-sharebuf', String(ms));
    e.target.value = String(ms);
  } catch (err) {
    e.target.value = String(shareBufPref());
    toast(say(err), 'err');
  }
};
$('#cset-shareaudio').onclick = async () => {
  const next = !shareAudioPref();
  setShareAudioPref(next);
  // Live-apply to a share already running; otherwise it just takes effect next share.
  if (callUi.screenOn && callUi.screenAudioAvail) {
    try {
      await invoke('call_set_screen_audio', { on: next });
      callUi.screenAudioOn = next;
    } catch (e) { toast(say(e), 'err'); }
  }
  // Off: from here the share carries the ticked apps instead, starting now.
  if (!next && typeof pushShareApps === 'function') await pushShareApps();
};

$('#call-mute').onclick = async () => {
  const next = !callUi.muted;
  try {
    await invoke(callUi.group ? 'group_call_set_muted' : 'call_set_muted', { muted: next });
    paintMuted(next);
  } catch (e) { toast(say(e), 'err'); }
};
$('#call-cam').onclick = async () => {
  const next = !callUi.cameraOn;
  try {
    await invoke('call_set_camera', { on: next });
    callUi.cameraOn = next;
    setCallButtons();
    updateSelfStage();
  } catch (e) { toast(say(e), 'err'); }
};
// Start (or stop) the screen-share track. `source` is the picker's choice — omitted on
// Android and as the fallback everywhere, meaning the primary monitor.
async function setScreenShare(on, source) {
  try {
    await invoke('call_set_screen', { on, source: source || null });
    callUi.screenOn = on;
    if (typeof shareAppsUnsent === 'function') shareAppsUnsent();
    callUi.screenAudioOn = false; // backend clears audio with the share
    if (on) {
      // System audio rides the share per the preference the picker just confirmed.
      // Ordering is audio *after* share on purpose: the gap direction is silence,
      // never a leak (and on Android the bridge attaches capture once the projection
      // lands).
      if (callUi.screenAudioAvail && shareAudioPref()) {
        try {
          await invoke('call_set_screen_audio', { on: true });
          callUi.screenAudioOn = true;
        } catch (e) { toast(say(e), 'err'); }
      } else if (typeof pushShareApps === 'function') {
        // System audio off: the apps ticked in the picker, and only those.
        await pushShareApps();
      }
    }
    setCallButtons();
    updateSelfStage();
  } catch (e) { toast(say(e), 'err'); }
}

// The window we were sharing was closed. The backend has already stopped sending it (and
// will not substitute the desktop); take the track down like a manual stop. A `reason`
// says when it was something else (e.g. Android's consent declined).
function shareLost(p) {
  if (!callUi.screenOn) return;
  setScreenShare(false);
  toast(p.reason === 'declined' ? 'Screen share was not allowed'
    : p.reason ? 'Screen share ended' : 'Screen share ended — the shared window was closed');
}

// Group-call events drive the same overlay in voice-only mode. Connectivity is
// per-peer: the first peer with flowing audio flips the overlay to "connected";
// the call stays up (users can wait alone) until WE hang up or the backend ends it.
function onGroupCallEvent(ev) {
  const p = ev.payload || {};
  if (callUi.cancelled && !callUi.mode && p.kind === 'outgoing') {
    invoke('group_call_hangup').catch(() => {});
    return;
  }
  switch (p.kind) {
    case 'incoming':
      callUi.group = true;
      showCall('incoming', p.name || 'Group');
      paintCallState(`incoming group call · ${escapeHtml(p.from || '')}`);
      break;
    case 'outgoing':
      callUi.group = true;
      // Getting into the group's running call (90-groupcall.js): nobody is rung.
      if (p.rejoin) groupJoining(p.name);
      else showCall('outgoing', p.name);
      break;
    case 'rejoin_over': groupRejoinOver(); break;
    case 'running': groupRunning(p); break;
    case 'peer_connected':
      callUi.peers.add(p.username);
      callUi.everPeers.add(p.username);
      callUi.leftSaid.delete(p.username);
      if (callUi.mode !== 'connected') showCall('connected');
      groupPeerChanged(p);
      break;
    case 'peer_left':
    case 'peer_declined':
      if (p.username) callUi.peers.delete(p.username);
      sayLeftOrDeclined(p);
      groupPeerChanged(p);
      break;
    // Screen sharing in a group call (89-groupstage.js). A shell that never says
    // `video_ready` leaves the call voice-only, exactly as before.
    case 'video_ready':
    case 'member_stream':
    case 'share_reach':
    case 'media_rebind':
      if (callUi.group && callUi.mode) onGroupStageEvent(p);
      break;
    case 'share_lost': if (callUi.group && !callUi.away) shareLost(p); break;
    case 'claiming':
    case 'accepted': if (callUi.mode === 'incoming') showCall('connecting'); break;
    case 'no_answer': toast('No one answered'); hideCall(); break;
    case 'missed': if (callUi.mode === 'incoming') { toast('Missed group call'); hideCall(); } break;
    case 'handled': if (handledClosesUi()) { toast(handledText(p)); hideCall(); } break;
    case 'ended': if (callUi.group) { toast(p.error ? String(p.error) : 'Call ended', p.error ? 'err' : undefined); hideCall(); } break;
    // Another of our devices joined the call: it has it now (90-groupcall.js).
    case 'moved': groupMoved(); break;
  }
}

function onCallEvent(ev) {
  const p = ev.payload || {};
  // Hung up while setup was in flight? Kill whatever landed; don't resurrect the UI.
  if (callUi.cancelled && !callUi.mode && (p.kind === 'outgoing' || p.kind === 'connected')) {
    invoke('call_hangup').catch(() => {});
    return;
  }
  switch (p.kind) {
    case 'incoming': showCall('incoming', p.username); break;
    case 'outgoing': showCall('outgoing', p.username); bindMediaChannel(); break;
    case 'connected': {
      const wasReconnecting = callUi.reconnecting;
      callUi.reconnecting = false;
      showCall('connected');
      bindMediaChannel();
      // A dropped call is back: show what it is sending, as the backend has it.
      if (wasReconnecting) resyncSwitches();
      break;
    }
    // Media leg dropped; the backend is silently resuming. Keep the overlay (and the
    // running timer) — only the status line changes until 'connected' lands again.
    case 'reconnecting':
      callUi.reconnecting = true;
      // The peer's tiles go down with the leg; what the user was watching (and whether
      // fullscreen) is remembered so the resumed stream comes back where they had it.
      stageReconnecting();
      if (!callUi.mode) showCall('connecting', p.username);
      paintCallState('<span class="spinner-sm"></span> reconnecting…');
      break;
    // The backend sees frames going in and nothing coming back: the channel is stuck (a
    // frame lost in delivery holds every later one back). A fresh channel clears it.
    case 'media_rebind': if (callUi.mode) bindMediaChannel(); break;
    case 'video_ready': callUi.videoReady = !!p.ready; refreshScreenAudioAvail(); break;
    case 'peer_track': {
      if (p.track === 'camera') callUi.peerCam = !!p.on;
      if (p.track === 'screen') callUi.peerScr = !!p.on;
      // This is the other announcement of the same fact as the frame channel's zero-sized
      // marker, on a different transport, with no ordering between them — so whichever
      // lands first does the work and the other is a no-op.
      const id = p.track === 'camera' ? 1 : p.track === 'screen' ? 2 : 0;
      if (id) {
        if (p.on) trackCameOn(id);
        else trackWentOff(id);
      }
      break;
    }
    // Our share stopped by itself (see shareLost). With the call in its own window, that
    // window turns the button off and says so — not both.
    case 'share_lost': if (!callUi.away) shareLost(p); break;
    // The camera could not be opened (permission refused, the device busy or gone).
    case 'camera_lost':
      if (callUi.cameraOn && !callUi.away) {
        $('#call-cam').click();
        toast(p.reason === 'declined' ? 'Camera access was not allowed' : 'Camera stopped');
      }
      break;
    // Answered via the headset button while the incoming overlay was up.
    case 'claiming':
    case 'accepted': if (callUi.mode === 'incoming') showCall('connecting'); break;
    case 'declined': toast('Call declined'); hideCall(); break;
    case 'no_answer': toast('No answer'); hideCall(); break;
    case 'missed': if (callUi.mode === 'incoming') { toast('Missed call'); hideCall(); } break;
    // Another of this account's devices, or the caller, ended the ring — say which.
    case 'handled': if (handledClosesUi()) { toast(handledText(p)); hideCall(); } break;
    // An answer is held over the keyguard and the OS can check nobody: ask for Sona's own.
    case 'unlock_credential': promptAnswerCredential(); break;
    // Both ends say the same when a dropped call could not be got back in its window.
    case 'ended':
      toast(p.reason === 'connection_lost' ? 'Call ended — connection lost' : 'Call ended');
      hideCall();
      break;
  }
}

// Webview reloaded mid-call? Re-sync the overlay from backend state.
async function resyncCall() {
  try {
    const st = await invoke('call_status');
    if (st.active) {
      callUi.videoReady = !!st.active.video_ready;
      callUi.cameraOn = !!st.active.camera_on;
      callUi.screenOn = !!st.active.screen_on;
      callUi.screenAudioOn = !!st.active.screen_audio_on;
      callUi.screenAudioAvail = !!st.active.screen_audio_available;
      callUi.videoEncode = st.active.video_encode || 'idle';
      callUi.videoEncodeWhy = st.active.video_encode_why || null;
      callUi.shareAudioRoute = st.active.share_audio_route || 'off';
      callUi.shareAudioWhy = st.active.share_audio_why || null;
      callUi.transport = st.active.transport || null;
      callUi.peerCam = !!st.active.peer_camera;
      callUi.peerScr = !!st.active.peer_screen;
      showCall(st.active.connected ? 'connected' : st.active.reconnecting ? 'connecting' : 'outgoing',
        st.active.username);
      applyCallSwitches(st.active);
      bindMediaChannel(); // frames resume painting after a reload
      // A resume in its room, waiting for the other end to come back: still reconnecting.
      if (st.active.reconnecting) {
        callUi.reconnecting = true;
        paintCallState('<span class="spinner-sm"></span> reconnecting…');
      }
    } else if (st.incoming) {
      showCall('incoming', st.incoming.username);
    } else if (st.claiming) {
      showCall('connecting', st.claiming.username);
    } else if (st.reconnecting) {
      callUi.reconnecting = true;
      showCall('connecting', st.reconnecting.username);
      paintCallState('<span class="spinner-sm"></span> reconnecting…');
      // The dropped call keeps what it was sending, and resumes sending it.
      applyCallSwitches(st.reconnecting);
    } else if (st.group_active) {
      callUi.group = true;
      callUi.peers = new Set(st.group_active.peers || []);
      callUi.everPeers = new Set(callUi.peers);
      if (callUi.peers.size || !st.group_active.joining) showCall(callUi.peers.size ? 'connected' : 'outgoing', st.group_active.name);
      else groupJoining(st.group_active.name);
      if (st.group_active.muted) paintMuted(true);
      resyncGroupStage(st.group_active); // shares, if the call carries them
    } else if (st.group_incoming) {
      callUi.group = true;
      showCall('incoming', st.group_incoming.name);
      paintCallState(`incoming group call · ${escapeHtml(st.group_incoming.from || '')}`);
    } else if (st.group_claiming) {
      callUi.group = true;
      showCall('connecting', st.group_claiming.name);
    }
    // Answered over the keyguard, and the backend is waiting on a human check it could not
    // get from the OS. This flow *starts* the webview, so the event that asks for it is
    // usually sent before anything is listening — reading it here is what makes the request
    // survive a cold start.
    if (st.unlock_credential) promptAnswerCredential();
    // A reload while the call is out in a window of its own: it stays there (91-callwin.js).
    if (typeof callwinResync === 'function') callwinResync();
  } catch (_) {}
}

// What the backend says the call is sending is what the buttons and our own tiles show —
// after a reload, while a dropped call reconnects, once it is back. The page must never
// disagree with the engine about what goes out: a reload during "reconnecting…" used to
// paint every switch off while the resumed call went on sending camera and screen.
function applyCallSwitches(sw) {
  callUi.cameraOn = !!sw.camera_on;
  callUi.screenOn = !!sw.screen_on;
  callUi.screenAudioOn = !!sw.screen_audio_on;
  paintMuted(!!sw.muted);
  setCallButtons();
  updateSelfStage();
}
async function resyncSwitches() {
  try {
    const st = await invoke('call_status');
    if (st.active && !callUi.group) applyCallSwitches(st.active);
  } catch (_) {}
}

// Screen-audio availability is platform-static per call; cached from call_status.
async function refreshScreenAudioAvail() {
  try {
    const st = await invoke('call_status');
    // A group call that carries shares answers the same questions about itself.
    const a = st.active || (callUi.group ? st.group_active : null);
    callUi.screenAudioAvail = !!(a && a.screen_audio_available);
    callUi.videoEncode = (a && a.video_encode) || 'idle';
    callUi.videoEncodeWhy = (a && a.video_encode_why) || null;
    callUi.shareAudioRoute = (a && a.share_audio_route) || 'off';
    callUi.shareAudioWhy = (a && a.share_audio_why) || null;
    callUi.transport = (a && a.transport) || null;
  } catch (_) {}
  setCallButtons();
}

// ── Backend events ───────────────────────────────────────────────────────────────
// `sync` = new inbound state (repaint), `conn` = relay link up/down. If event
// registration fails (e.g. a missing capability), fall back to polling so the UI
// still refreshes — delivery must never depend on a silent promise rejection.
// A "seen" receipt is a promise the user actually LOOKED at the message. A thread
// left open behind a minimized / backgrounded window (taskbar, another virtual
// desktop, screen off) is NOT looked at — sending a read receipt then is a lie the
// sender sees as two blue ticks. Only ack as seen when the window is genuinely on
// screen and focused; otherwise the receipt waits for the next real focus.
function threadOnScreen() {
  return document.visibilityState === 'visible' && document.hasFocus();
}
async function onSync() {
  if (current === 'chats') loadChats();
  else if (current === 'requests') loadRequests();
  else if (current === 'thread' && cur.peer && !cur.keyChanged) {
    const seeable = threadOnScreen();
    if (cur.kind === 'group') {
      await renderGroupThread(cur.peer);
      if (seeable) { try { await invoke('mark_group_seen', { groupId: cur.peer }); } catch (_) {} }
    } else {
      await renderThread(cur.peer);
      if (seeable) markSeen(); // thread is open AND on screen — ack as seen
    }
  }
}
// Coming back to a thread that received messages while the window was hidden/blurred
// (where onSync deliberately withheld the receipt) — ack them now that they're seen.
window.addEventListener('focus', () => {
  if (current !== 'thread' || !cur.peer || cur.keyChanged || !threadOnScreen()) return;
  if (cur.kind === 'group') { invoke('mark_group_seen', { groupId: cur.peer }).catch(() => {}); }
  else markSeen();
});
(async () => {
  // Nothing is registered until the whole page has run. These handlers reach into files
  // loaded after this one (the call stage is 86-callstage.js), and the scripts are fetched
  // one by one: on a reload mid-call an event could be delivered in the gap between two of
  // them and land in a handler whose helpers do not exist yet.
  if (document.readyState === 'loading') {
    await new Promise((r) => document.addEventListener('DOMContentLoaded', r, { once: true }));
  }
  try {
    await listen('conn', (ev) => {
      const up = !!ev.payload;
      $('#conn-dot').classList.toggle('off', !up);
      $('#conn-note').hidden = up;
    });
    await listen('sync', onSync);
    // Something addressed to us arrived that we couldn't decrypt. We can't name the
    // sender (a non-prekey message carries none), so point at the cure rather than a
    // chat: without this the conversation just looks silent on both ends. Rate-limited
    // to one warning per app run so a backlog can't spam.
    await listen('undecryptable', () => {
      if (window.__undecWarned) return;
      window.__undecWarned = true;
      toast('A message arrived that could not be decrypted. If a chat has gone silent, open it → Reset secure session.', 'err');
    });
    await listen('call', onCallEvent);
    await listen('group_call', onGroupCallEvent);
    await listen('typing', (ev) => {
      const p = ev.payload || {};
      applyTyping(p.peer, p.group, !!p.typing, p.who || '');
    });
    await listen('navigate', (ev) => { handleNavigate(ev.payload || {}); });
    // Call-audio routing changed under us (headset connected/unplugged, auto-switch):
    // adapt the in-call button live.
    await listen('audio_route', (ev) => {
      if (!callUi.mode) return;
      callUi.routes = ev.payload || null;
      updateRouteBtn();
    });
    // The engine locked the vault while we were backgrounded (idle auto-lock):
    // sync the UI to the lock screen. doLock's own invoke('lock') is idempotent.
    await listen('locked', () => { doLock(true); });
  } catch (e) {
    console.error('event listen failed, falling back to polling:', e);
    setInterval(onSync, 1500);
  }
})();
