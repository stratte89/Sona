// ═══════════════════════════════════════════════════════════════════════════════
// The minimised call: collapse the call screen into a draggable corner bubble so the
// chat list and every conversation stay usable while the call runs. Loaded after
// 80-calls.js — it drives that file's `callUi` state and is driven by its showCall/
// hideCall (and by the Android back button, via routeBack in 00-core.js).
//
// The stage element is MOVED between the call screen and the bubble rather than
// duplicated — the WebGL contexts that paint its tiles belong to those canvases and
// survive a reparent, while a second set of canvases would never receive a frame.
// ═══════════════════════════════════════════════════════════════════════════════
function setCollapsed(on) {
  if (!callUi.mode) on = false;
  callUi.collapsed = on;
  const video = $('#call-video');
  const home = on ? $('#cm-stage') : $('#call-stage');
  if (video.parentElement !== home) home.insertBefore(video, home.firstChild);
  // With the call in its own window (91-callwin.js) this window shows only the bubble, in
  // its form without a picture.
  $('#callui').hidden = on || callUi.away;
  $('#callmini').hidden = !(on || callUi.away);
  $('#callmini').classList.toggle('away', !!callUi.away);
  // Which stream the bubble shows (one of theirs, never ours) and every tile's room, in
  // whichever container now holds the stage.
  updateVideoStage();
  if (on) {
    $('#call-settings').hidden = true; // the gear modal belongs to the full screen
    placeMini(false);
  }
  paintCallState();
}

// Positioned by a transform from the top-left, so dragging and the snap to the nearest
// corner on release are one mechanism; the corner persists across calls.
const callMini = { corner: localStorage.getItem('sona-callmini-corner') || 'br', drag: null, moved: false };
function placeMini(animate) {
  const el = $('#callmini');
  if (el.hidden) { keepThreadClear(null); return; }
  const m = 14;
  // The bubble is placed by transform, so it cannot inherit the CSS safe-area insets
  // the rest of the edge-to-edge UI uses; --cm-sa* carry them here (0 where the engine
  // does not substitute env() into a custom property — desktop has no insets anyway).
  const cs = getComputedStyle(el);
  const inset = (n) => parseFloat(cs.getPropertyValue(n)) || 0;
  const x = callMini.corner.includes('l') ? m + inset('--cm-sal')
    : window.innerWidth - el.offsetWidth - m - inset('--cm-sar');
  const top = callMini.corner.includes('t'), w = el.offsetWidth, h = el.offsetHeight;
  let y = top ? m + inset('--cm-sat') : window.innerHeight - h - m - 8 - inset('--cm-sab');
  // It stays up while the user writes, so it never covers what writing needs. Over the open
  // chat it keeps inside the thread's box — clear of the header above it and of the composer,
  // a reply or a recording below it — and the thread keeps room at that end for it, so the
  // newest message scrolls clear of it. Elsewhere, in a bottom corner, it sits above the
  // chat list's new-chat button (a narrow window shows the list across its whole width).
  const th = chatInView();
  let over = false;
  if (th && th.r.left < x + w && th.r.right > x) {
    over = true;
    y = top ? Math.max(y, th.r.top + 10) : Math.min(y, th.r.bottom - h - 10);
  } else if (!top) {
    for (const f of $$('.screen.is-active .fab')) {
      const r = f.getBoundingClientRect();
      if (r.width && r.left < x + w && r.right > x) y = Math.min(y, r.top - h - 10);
    }
  }
  y = Math.max(0, y);
  el.classList.toggle('snap', !!animate);
  el.style.transform = `translate(${Math.max(0, x)}px, ${y}px)`;
  keepThreadClear(over ? th : null, top, y, h);
}

// The chat on screen, if any: its thread's box.
function chatInView() {
  const box = $('#th-thread');
  if (!box || !box.closest('.screen.is-active')) return null;
  const r = box.getBoundingClientRect();
  return r.width > 0 && r.height > 0 ? { box, r } : null;
}

// Room at one end of the thread for the bubble lying over it (`th` null: none), kept by an
// empty box the thread scrolls like its messages (`.cm-room-b` / `.cm-room-t`, styles.css).
// The reader stays where they were: at the bottom when they were at the bottom, else on the
// message they were reading (a box growing at the top would push it down).
function keepThreadClear(th, top, y, h) {
  const box = $('#th-thread');
  if (!box) return;
  let want = { b: 0, t: 0 };
  if (th) {
    const cs = getComputedStyle(box);
    const room = top ? y + h - th.r.top - (parseFloat(cs.paddingTop) || 0)
      : th.r.bottom - y - (parseFloat(cs.paddingBottom) || 0);
    // Never more than the thread can give: a few lines stay readable in a short window.
    const px = Math.round(Math.max(0, Math.min(room + 8, box.clientHeight - 80)));
    want = top ? { b: 0, t: px } : { b: px, t: 0 };
  }
  // The jump-to-latest button (bottom right) stays above the bubble in that corner.
  const scr = box.closest('.screen'), fab = $('#th-jump');
  if (scr && fab) {
    const base = scr.getBoundingClientRect().bottom - (parseFloat(getComputedStyle(fab).bottom) || 0);
    const lift = want.b && callMini.corner.includes('r') ? Math.max(0, Math.ceil(base - (y - 8))) : 0;
    scr.style.setProperty('--cm-fab-lift', `${lift}px`);
  }
  const has = (s) => (box.classList.contains(`cm-room-${s}`) ? parseFloat(box.style.getPropertyValue(`--cm-room-${s}`)) || 0 : 0);
  if (Math.abs(has('b') - want.b) < 1 && Math.abs(has('t') - want.t) < 1) return;
  const atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 4;
  const r0 = box.getBoundingClientRect();
  let anchor = null;
  for (const c of box.children) if (c.getBoundingClientRect().bottom > r0.top) { anchor = c; break; }
  const was = anchor ? anchor.getBoundingClientRect().top : 0;
  for (const s of ['b', 't']) {
    box.classList.toggle(`cm-room-${s}`, want[s] > 0);
    if (want[s] > 0) box.style.setProperty(`--cm-room-${s}`, `${want[s]}px`);
    else box.style.removeProperty(`--cm-room-${s}`);
  }
  if (atBottom) box.scrollTop = box.scrollHeight;
  else if (anchor && anchor.isConnected) box.scrollTop += anchor.getBoundingClientRect().top - was;
}

// What the bubble shows besides the picture: the call's state, as the call screen's own
// status line has it — "reconnecting…" while the call's leg is being resumed (the time
// stands still meanwhile, so it must not look like a call that is simply running).
function paintMiniState() {
  $('#callmini').classList.toggle('reconnecting', !!(callUi.mode && callUi.reconnecting));
}
(() => {
  const el = $('#callmini');
  el.addEventListener('pointerdown', (e) => {
    if (el.hidden || e.target.closest('button')) return;
    const r = el.getBoundingClientRect();
    callMini.drag = { id: e.pointerId, dx: e.clientX - r.left, dy: e.clientY - r.top };
    callMini.moved = false;
    el.setPointerCapture(e.pointerId);
    el.classList.remove('snap');
  });
  el.addEventListener('pointermove', (e) => {
    const d = callMini.drag;
    if (!d || e.pointerId !== d.id) return;
    callMini.moved = true;
    el.style.transform = `translate(${e.clientX - d.dx}px, ${e.clientY - d.dy}px)`;
  });
  const drop = (e) => {
    const d = callMini.drag;
    if (!d || e.pointerId !== d.id) return;
    callMini.drag = null;
    const r = el.getBoundingClientRect();
    const cx = r.left + r.width / 2, cy = r.top + r.height / 2;
    callMini.corner = (cy < window.innerHeight / 2 ? 't' : 'b') + (cx < window.innerWidth / 2 ? 'l' : 'r');
    try { localStorage.setItem('sona-callmini-corner', callMini.corner); } catch (_) {}
    placeMini(true);
    // A tap (no drag) on the bubble body is "take me back to the call" — to its own window
    // when it has one.
    if (!callMini.moved) {
      if (callUi.away) showCallWindow();
      else setCollapsed(false);
    }
  };
  el.addEventListener('pointerup', drop);
  el.addEventListener('pointercancel', drop);
  // Shown, hidden (which also gives the thread its room back) or resized.
  // A drag the card's hiding cut short (its drop never comes) holds nothing up.
  new ResizeObserver(() => { if (el.hidden) callMini.drag = null; if (!callMini.drag) placeMini(false); }).observe(el);
  window.addEventListener('resize', () => { if (!callMini.drag) placeMini(false); });
  // A chat opened or closed, another screen shown, or the thread's box changed (a reply bar,
  // a recording, a taller composer, the emoji panel): place it again.
  const again = () => { if (!callMini.drag) placeMini(true); };
  if (typeof ResizeObserver === 'function') new ResizeObserver(again).observe($('#th-thread'), { box: 'border-box' });
  if (typeof MutationObserver === 'function') {
    const mo = new MutationObserver(again);
    for (const s of $$('.screen')) mo.observe(s, { attributes: true, attributeFilter: ['class'] });
  }
})();
$('#call-collapse').onclick = () => setCollapsed(true);
$('#cm-expand').onclick = () => setCollapsed(false);
$('#cm-hangup').onclick = () => $('#call-hangup').click();
$('#cm-mute').onclick = () => $('#call-mute').click();
