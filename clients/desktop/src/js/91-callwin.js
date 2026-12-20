// ═══════════════════════════════════════════════════════════════════════════════
// The call in a window of its own (as Discord pops a call out), and a stage's fullscreen
// that is the screen's own.
//
// Pop-out: the shell opens a second window, `call-<n>`, that runs this same page in its
// call-only mode (CALL_WINDOW, 00-core.js). It shows the call and nothing else, built from
// the same backend events and `call_status` a reload uses, and the frame channel is handed
// to it: exactly one window owns the stage at a time, and the shell ignores frames, rooms
// and acknowledgements from the other. Meanwhile this window is the chat again, with the
// call as a small card — the corner bubble in its `away` form: who, the time, mute,
// hang-up and "back". Closing the call's window is never a hang-up: the call comes back.
// Where the call is shown is the shell's to decide (src-tauri/src/callwin); a page asks
// and follows what it is told on `call_window`.
//
// Fullscreen: a stage expanded to fullscreen (83-callmenus.js) puts its window into the
// system's own fullscreen — no title bar, no panel — and every way the expanded stage goes
// away takes the window out again, because every one of them passes through layoutStage.
// In fullscreen and in the call's own window the controls and the pointer fade after a
// moment's stillness and come back with the first movement.
// ═══════════════════════════════════════════════════════════════════════════════

// A desktop app with windows to open (not an Android WebView, not a browser).
const CAN_POP_OUT = !IS_ANDROID && !CALL_WINDOW && !!(window.__TAURI__ && window.__TAURI__.window);
const HAS_WINDOWS = CAN_POP_OUT || CALL_WINDOW;

// ── After every layout of the stage (86-callstage.js) ───────────────────────────────────
let winFullSaid = false; // what this page last asked of its window's fullscreen
let pickNoted; // the stage's pick as last told to the shell (a call's own window)
function callwinAfterLayout() {
  const want = !!volState.fullscreen && !!callUi.mode && !callUi.away && !callUi.collapsed;
  if (want !== winFullSaid && HAS_WINDOWS) {
    winFullSaid = want;
    invoke('call_window_fullscreen', { on: want }).catch(() => {});
  }
  // Whenever any camera or screen share is up, ours or theirs.
  $('#call-popout').hidden = !(CAN_POP_OUT && callUi.mode === 'connected' && !callUi.away
    && $('#callui').classList.contains('has-tiles'));
  if (CALL_WINDOW) {
    const pick = stageFocus.pick || null;
    if (pick !== pickNoted) {
      pickNoted = pick;
      invoke('call_window_note', { pick }).catch(() => {});
    }
  }
  armIdle();
}

// ── Out: the main window's side ─────────────────────────────────────────────────────────
function popOutArgs() {
  return { title: callUi.username || '', since: callUi.startedAt || null, pick: stageFocus.pick || null };
}

async function popOutCall() {
  if (!CAN_POP_OUT || callUi.mode !== 'connected' || callUi.away) return;
  try {
    await invoke('call_popout', popOutArgs());
  } catch (e) {
    // The call ended while the shell was answering: its "no call" is no news to anybody.
    if (callUi.mode) toast(say(e), 'err');
    return;
  }
  // Ended (or gone out by another way) while the window was being opened: nothing goes
  // away here, and the shell is told to close what it opened for a call that is over.
  if (callUi.mode !== 'connected' || callUi.away) {
    if (!callUi.mode) invoke('call_window_reset').catch(() => {});
    return;
  }
  setCallAway(true);
}

// The call's own window, in front (it is already open: the shell focuses it).
function showCallWindow() {
  invoke('call_popout', popOutArgs()).catch((e) => toast(say(e), 'err'));
}

// This window stops (or starts again) showing the call. Going away, nothing of it stays
// painted here: every picture is dropped — somebody's screen in GPU memory — the other
// side's tiles are down until their frames come back, and every room is forgotten so the
// stage says them all again when it returns. The pick and the call itself are untouched.
function setCallAway(on) {
  if (!!callUi.away === on) return;
  callUi.away = on;
  if (on) {
    closeVolMenu();
    volState.fullscreen = null; // the window leaves it below (callwinAfterLayout)
    $('#call-settings').hidden = true;
    closeSharePick();
    for (const t of vtiles.values()) if (t.owner !== 'self' && t.track) t.live = false;
    clearTiles();
    for (const k of Object.keys(roomSent)) delete roomSent[k];
    roomDue.clear();
  }
  setCollapsed(false); // the call screen, or (away) only the bubble in its away form
  if (on) placeMini(false);
  layoutStage(false);
}

// The call is back in this window: where it was before it left — the call screen, with the
// tile that had the stage there given back the moment its picture comes.
function stageBack(pick) {
  if (!callUi.away) return;
  callUi.away = false;
  if (pick) stageResume = { pick, full: null, at: Date.now() };
  setCollapsed(false);
  bindMediaChannel();
  // What the call sends may have changed while it was elsewhere: as the shell has it now.
  if (callUi.group) groupResync();
  else resyncSwitches();
  layoutStage(true);
  stillACall();
}

// The call's window closed while its hang-up was still on its way (closed by hand the moment
// End was pressed): a hang-up here says no `ended`, so ask the shell whether there is still
// a call to show, rather than bring back one that is over.
async function stillACall() {
  let st = null;
  try { st = await invoke('call_status'); } catch (_) { return; }
  const ours = callUi.group ? !!(st && st.group_active) : !!(st && (st.active || st.reconnecting || st.claiming));
  if (st && !ours && callUi.mode && !callUi.away) hideCall();
}

// The call screen went away (80's hideCall): no window stays fullscreen, and no call window
// stays open after its call. Said to the shell even when this page thinks there is nothing
// to close — it may have reloaded while the call was out.
function callwinGone() {
  callUi.away = false;
  $('#callmini').classList.remove('away');
  winFullSaid = false;
  pickNoted = undefined;
  setIdle(false);
  if (HAS_WINDOWS) invoke('call_window_reset').catch(() => {});
}

// After a reload of this page (80's resyncCall): the call may be out in its own window.
async function callwinResync() {
  if (!HAS_WINDOWS || !callUi.mode) return;
  try {
    const w = await invoke('call_window_state');
    if (CAN_POP_OUT && w && w.at !== MY_LABEL && callUi.mode) setCallAway(true);
  } catch (_) {}
}

$('#call-popout').onclick = () => popOutCall();
$('#cm-back').onclick = (e) => {
  e.stopPropagation();
  invoke('call_popin', { pick: null }).catch(() => {});
};

// ── The call's own window ───────────────────────────────────────────────────────────────
async function bootCallWindow() {
  document.documentElement.classList.add('callwin');
  const back = $('#call-collapse');
  back.innerHTML = icon('popin');
  back.setAttribute('aria-label', 'Back to the main window');
  back.title = 'Back to the main window';
  back.onclick = () => invoke('call_popin', { pick: stageFocus.pick || null }).catch(() => {});
  let w = null;
  try { w = await invoke('call_window_state'); } catch (_) {}
  // Not (or no longer) where the call is shown: the shell closes it.
  if (!w || w.at !== MY_LABEL) { invoke('call_popin', { pick: null }).catch(() => {}); return; }
  if (w.pick) stageResume = { pick: w.pick, full: null, at: Date.now() };
  // The call's time runs from when it began — also when it only connects again here (a
  // 1:1 call opened while reconnecting).
  if (w.since) callUi.sinceHint = w.since;
  await resyncCall();
  // The call ended while this window was opening.
  if (!callUi.mode) { invoke('call_window_reset').catch(() => {}); return; }
  // A group call everybody else has left, running in the main window ("1 in call"), is not
  // ringing here.
  if (callUi.group && callUi.mode === 'outgoing' && w.since) showCall('connected');
  // A 1:1 call still reconnecting is not bound by the resync: bind it here, or the shell
  // gives up on a call window that never binds.
  if (callUi.reconnecting) bindMediaChannel();
  if (w.since && callUi.mode === 'connected') {
    callUi.startedAt = w.since;
    if (!callUi.reconnecting) {
      const t = callLength(Math.floor((Date.now() - callUi.startedAt) / 1000));
      paintCallState(callUi.group ? `${t} · ${callUi.peers.size + 1} in call` : t);
    }
  }
  layoutStage(false);
  invoke('call_window_ready').catch(() => {});
}

if (CALL_WINDOW) {
  // Hung up here: the hang-up is sent before this window goes (closing it with the
  // request still in flight could lose it), and the main window is told the call is over.
  $('#call-hangup').onclick = async () => {
    if (callUi.ending) return;
    callUi.ending = true;
    callUi.cancelled = true;
    paintCallState('ending…');
    try { await invoke(callUi.group ? 'group_call_hangup' : 'call_hangup'); } catch (_) {}
    callUi.ending = false;
    hideCall();
  };
  // The vault locked (the main window's lock, or the engine's): the call is over.
  window.__TAURI__.event.listen('locked', () => { if (callUi.mode) hideCall(); });
}

// ── What the shell says ─────────────────────────────────────────────────────────────────
(async () => {
  if (!HAS_WINDOWS) return;
  if (document.readyState === 'loading') {
    await new Promise((r) => document.addEventListener('DOMContentLoaded', r, { once: true }));
  }
  try {
    // Where the call is shown now.
    await listen('call_window', (ev) => {
      const p = ev.payload || {};
      if (CALL_WINDOW) return; // the shell closes this window when the call leaves it
      if (p.at === 'main') {
        // Nothing of a call that is over stays here, whatever the order things were said in.
        if (callUi.away && !callUi.mode) hideCall();
        else if (p.ended) { if (callUi.mode && callUi.away) hideCall(); }
        else if (callUi.away) stageBack(typeof p.pick === 'string' ? p.pick : null);
        // The stage is ours without having left (a call window that never opened): the
        // channel this page had was let go when the shell tried, so bind a fresh one.
        else if (callUi.mode) bindMediaChannel();
      } else if (callUi.mode && !callUi.away) {
        setCallAway(true);
      }
    });
    // The window manager took this window out of fullscreen (its own key, the window hidden
    // to the tray): the stage follows.
    await listen('call_fullscreen', (ev) => {
      const p = ev.payload || {};
      if (p.label !== MY_LABEL || p.on) return;
      winFullSaid = false;
      if (volState.fullscreen) setFullscreen(null);
    });
    // Muted or unmuted from the call's other window.
    await listen('call_muted', (ev) => {
      if (callUi.mode) paintMuted(!!(ev.payload && ev.payload.muted));
    });
  } catch (e) { console.error('call window events:', e); }
  // A page that starts (or reloads) never leaves its window fullscreen behind it; the
  // shell only undoes a fullscreen it was asked for.
  invoke('call_window_fullscreen', { on: false }).catch(() => {});
})();

// ── Controls that fade ──────────────────────────────────────────────────────────────────
// In fullscreen, and over the picture in a call's own window: after a moment with no
// movement the controls, the names and the pointer go, and the first movement brings them
// back. Never while a menu, the settings, a dialog or the share picker is open, while the
// pointer rests on a control, or when there is no picture to look at.
const IDLE_MS = 2500;
let idleTimer = 0;
function idleAllowed() {
  // Desktop only (a touch screen's first tap would land on a control it cannot see).
  return !IS_ANDROID && callUi.mode === 'connected' && !callUi.collapsed && !callUi.away && !callUi.reconnecting
    && (!!volState.fullscreen || CALL_WINDOW)
    && $('#callui').classList.contains('has-video')
    && !volState.open && $('#call-settings').hidden && $('#sharepick').hidden && $('#modal').hidden
    && !pointerOnControls();
}
function pointerOnControls() {
  try {
    return !!document.querySelector('.call-bar:hover, .call-top:hover, .vt-ctls:hover, .vt-thumb:hover, #volmenu:hover');
  } catch (_) { return false; }
}
function setIdle(on) {
  const ui = $('#callui');
  if (ui.classList.contains('ui-idle') !== on) ui.classList.toggle('ui-idle', on);
}
function armIdle() {
  clearTimeout(idleTimer);
  // Desktop only: on a touch screen the first tap would land on a control it cannot see.
  if (IS_ANDROID || !(callUi.mode === 'connected' && (volState.fullscreen || CALL_WINDOW))) { setIdle(false); return; }
  // Whatever made fading wrong now (the picture gone, "reconnecting…", a menu) brings the
  // controls back at once, not at the next movement.
  if (!idleAllowed()) setIdle(false);
  idleTimer = setTimeout(() => {
    if (idleAllowed()) setIdle(true);
    else armIdle();
  }, IDLE_MS);
}
function wake() {
  setIdle(false);
  armIdle();
}
for (const ev of ['pointermove', 'pointerdown', 'keydown', 'wheel', 'touchstart']) {
  document.addEventListener(ev, wake, { passive: true, capture: true });
}
// The pointer left the window: nothing to keep the controls up for.
document.documentElement.addEventListener('mouseleave', () => {
  clearTimeout(idleTimer);
  if (idleAllowed()) setIdle(true);
});
