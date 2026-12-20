// ═══════════════════════════════════════════════════════════════════════════════
// Per-stream call controls: the three-dot menu on every stream tile and on the peer's
// avatar, the volume sliders behind them, and fullscreen.
//
// Everything here is a *listener-side* control — how loud this device plays somebody,
// whether their share is muted for us, how big the picture is. None of it is sent, so
// the other end never learns they were turned down. The backend owns the levels
// (`call::volume`); this file only draws them and pushes changes.
// ═══════════════════════════════════════════════════════════════════════════════

// Which menu is open: a stream tile's key ('peer:screen', 'self:screen', …) for that
// tile's menu, or 'voice' for the person we are talking to. `anchor` is the button it
// hangs off, if any.
//
// `fullscreen` names *which* tile is expanded (its stream key), not merely that one is:
// several streams can be up at once, and a menu has to expand the one it was opened on.
// Expanding the wrong thing once put a black rectangle over the app — the peer's stage,
// fullscreened from our own share's menu while the peer had no video at all.
const volState = { open: null, anchor: null, fullscreen: null };

// ── The popover ───────────────────────────────────────────────────────────────────
// One node, rebuilt per open. `items` is a small spec rather than markup so the three
// menus cannot drift apart in styling or keyboard behaviour.
function closeVolMenu() {
  const m = $('#volmenu');
  m.hidden = true;
  m.innerHTML = '';
  volState.open = null;
  if (volState.anchor) volState.anchor.setAttribute('aria-expanded', 'false');
  volState.anchor = null;
  $$('#call-video .vt.menu-open').forEach((el) => el.classList.remove('menu-open'));
}

// Must match the thumb size in `.volslider input[type="range"]::-*-slider-thumb`.
const SLIDER_THUMB = 15;

// `y` is the menu's top edge, unless `above` is set — then it is the line the menu's
// *bottom* should sit on. The bar avatar lives at the bottom of the window, and a menu
// dropped below it would be clipped; guessing its height to compensate would go stale
// the moment a row is added, so it is measured instead.
function openVolMenu(x, y, kind, items, anchor, above) {
  const m = $('#volmenu');
  m.innerHTML = '';
  volState.open = kind;
  // Fills that can only be computed once the menu has a width.
  const paints = [];
  for (const it of items) {
    if (it.kind === 'title') {
      const h = document.createElement('h5');
      h.textContent = it.label;
      m.appendChild(h);
    } else if (it.kind === 'sep') {
      m.appendChild(document.createElement('hr'));
    } else if (it.kind === 'note') {
      // A line that only says something (who can see our share in a group call).
      const p = document.createElement('p');
      p.className = 'volnote';
      p.textContent = it.label;
      m.appendChild(p);
    } else if (it.kind === 'check') {
      const b = document.createElement('button');
      b.className = 'volrow';
      b.type = 'button';
      b.setAttribute('role', 'menuitemcheckbox');
      b.setAttribute('aria-checked', it.on ? 'true' : 'false');
      b.innerHTML = `${icon(it.icon || '')}<span>${escapeHtml(it.label)}</span><span class="volcheck" aria-hidden="true"></span>`;
      b.onclick = () => {
        const next = b.getAttribute('aria-checked') !== 'true';
        b.setAttribute('aria-checked', next ? 'true' : 'false');
        // The label flips with the state ("Mute"/"Unmute"), so re-render it in place
        // rather than closing — people nudge these controls repeatedly.
        const lbl = b.querySelector('span');
        if (it.labelFor) lbl.textContent = it.labelFor(next);
        it.fn(next);
      };
      m.appendChild(b);
    } else if (it.kind === 'slider') {
      const wrap = document.createElement('div');
      wrap.className = 'volslider' + (it.disabled ? ' off' : '');
      // Named when a menu has two, so a switch greys out its own (`#volmenu [data-id=…]`).
      if (it.id) wrap.dataset.id = it.id;
      wrap.innerHTML =
        `<label>${escapeHtml(it.label)}<em>${it.value}%</em></label>` +
        '<div class="volrail"><span class="volrail-fill"></span><span class="volrail-knob"></span>' +
        `<input type="range" min="0" max="${it.max}" step="5" value="${it.value}" aria-label="${escapeHtml(it.label)}"></div>`;
      const out = wrap.querySelector('em');
      const input = wrap.querySelector('input');
      const rail = wrap.querySelector('.volrail');
      const fill = wrap.querySelector('.volrail-fill');
      const knob = wrap.querySelector('.volrail-knob');
      // The thumb's *centre* travels from half a thumb in to half a thumb from the end,
      // not from 0 % to 100 % — so a fill computed straight from the value runs ahead of
      // it in the middle and sits well short of it at the top. Measure the same path the
      // thumb takes. `clientWidth` is only real once the menu is in the document, so the
      // first paint is deferred to `paints` below.
      const paint = () => {
        const span = (input.max - input.min) || 1;
        const frac = (input.value - input.min) / span;
        const w = rail.clientWidth || 1;
        const centre = SLIDER_THUMB / 2 + frac * (w - SLIDER_THUMB);
        fill.style.width = `${centre}px`;
        knob.style.left = `${centre}px`;
      };
      paints.push(paint);
      // `input` fires continuously while dragging: the level has to follow the thumb,
      // because the only way to set a volume is to hear it move.
      input.oninput = () => {
        out.textContent = `${input.value}%`;
        paint();
        it.fn(Number(input.value));
      };
      m.appendChild(wrap);
    } else {
      const b = document.createElement('button');
      b.className = 'volrow' + (it.danger ? ' danger' : '');
      b.type = 'button';
      b.setAttribute('role', 'menuitem');
      b.innerHTML = `${icon(it.icon || '')}<span>${escapeHtml(it.label)}</span>`;
      b.onclick = () => { closeVolMenu(); it.fn(); };
      m.appendChild(b);
    }
  }
  m.hidden = false;
  for (const p of paints) p();
  const r = m.getBoundingClientRect();
  const at = clampSafe(x, above ? y - r.height : y, r.width, r.height);
  m.style.left = `${at.left}px`;
  m.style.top = `${at.top}px`;
  if (volState.anchor && volState.anchor !== anchor) volState.anchor.setAttribute('aria-expanded', 'false');
  volState.anchor = anchor || null;
  if (anchor) anchor.setAttribute('aria-expanded', 'true');
  // Keep the tile's buttons visible while its menu is open, or they fade out from under
  // the pointer the moment it moves onto the menu.
  $$('#call-video .vt').forEach((el) => el.classList.toggle('menu-open', el.dataset.key === kind));
  const first = m.querySelector('button, input');
  if (first) setTimeout(() => first.focus(), 0);
}

// Dismissal: anywhere outside, Escape, or the call going away.
document.addEventListener('pointerdown', (e) => {
  if (!volState.open) return;
  if (e.target.closest('#volmenu')) return;
  if (e.target.closest('.vt-menu, #call-voicemenu, #call-barav, .vt-more')) return;
  closeVolMenu();
}, true);
document.addEventListener('keydown', (e) => {
  if (e.key !== 'Escape') return;
  if (volState.open) { e.stopPropagation(); closeVolMenu(); return; }
  // Escape leaves fullscreen before it does anything else with the call.
  if (volState.fullscreen) { e.stopPropagation(); setFullscreen(null); }
}, true);

// ── Fullscreen ────────────────────────────────────────────────────────────────────
// A class, not the Fullscreen API: this has to behave identically inside a WebKitGTK
// webview, a WebView2 one and an Android WebView, and `requestFullscreen` is refused or
// silently ignored in enough of those that a control which sometimes does nothing would
// be worse than one that always covers the window.
//
// Any stream tile can be expanded, one at a time. Expanding one also picks it: it is the
// stream the user asked to see, and it keeps the stage when fullscreen ends. The stage
// itself does the expanding (86-callstage.js lays the tile over the whole window and the
// other streams small over its corner, where they can still be picked).

// `key` is a stream tile's key, or null for "nothing expanded".
function setFullscreen(key) {
  volState.fullscreen = key || null;
  if (key) {
    stageFocus.pick = key;
    stageResume = null; // a choice made now outranks one remembered from before a reconnect
  }
  layoutStage(true);
}
function toggleFullscreen(key) {
  setFullscreen(volState.fullscreen === key ? null : key);
}

// ── Menu contents ─────────────────────────────────────────────────────────────────
async function shareMenuItems() {
  let v = { gain: 50, muted: false, max: 100 };
  try { v = await invoke('call_share_volume'); } catch { /* defaults are fine */ }
  const who = callUi.username || 'This stream';
  return [
    { kind: 'title', label: `${who}'s screen` },
    {
      kind: 'check',
      label: v.muted ? 'Unmute stream' : 'Mute stream',
      labelFor: (on) => (on ? 'Unmute stream' : 'Mute stream'),
      icon: 'voloff',
      on: v.muted,
      fn: (on) => {
        invoke('call_set_share_muted', { muted: on }).catch((e) => toast(say(e), 'err'));
        const sl = $('#volmenu .volslider');
        if (sl) sl.classList.toggle('off', on);
      },
    },
    {
      kind: 'slider',
      label: 'Stream volume',
      value: v.gain,
      max: v.max,
      disabled: v.muted,
      fn: (n) => invoke('call_set_share_gain', { percent: n }).catch(() => {}),
    },
    { kind: 'sep' },
    fullscreenItem('peer:screen'),
  ];
}

// The same row on every stream's menu.
function fullscreenItem(key) {
  const on = volState.fullscreen === key;
  return {
    kind: 'item',
    label: on ? 'Exit fullscreen' : 'Fullscreen',
    icon: on ? 'unfull' : 'full',
    fn: () => toggleFullscreen(key),
  };
}

// Our own share: there is nothing to turn down (it is never played back to us), so the
// menu is the two things that *are* ours to do with it.
function selfShareMenuItems() {
  return [
    { kind: 'title', label: 'Your screen' },
    fullscreenItem('self:screen'),
    { kind: 'sep' },
    {
      kind: 'item',
      label: 'Stop screen share',
      icon: 'stopsq',
      danger: true,
      fn: () => setScreenShare(false),
    },
  ];
}

// Our own camera: the same two things, for the camera.
function selfCameraMenuItems() {
  return [
    { kind: 'title', label: 'Your camera' },
    fullscreenItem('self:camera'),
    { kind: 'sep' },
    { kind: 'item', label: 'Turn camera off', icon: 'camoff', danger: true, fn: () => $('#call-cam').click() },
  ];
}

async function voiceMenuItems() {
  const who = callUi.username;
  if (!who) return null;
  let v = { gain: 100, muted: false, max: 200 };
  try { v = await invoke('call_voice_volume', { username: who }); } catch { /* defaults */ }
  return [
    { kind: 'title', label: who },
    {
      kind: 'check',
      label: v.muted ? 'Unmute voice audio' : 'Mute voice audio',
      labelFor: (on) => (on ? 'Unmute voice audio' : 'Mute voice audio'),
      icon: 'voloff',
      on: v.muted,
      fn: (on) => {
        invoke('call_set_voice_muted', { username: who, muted: on })
          .catch((e) => toast(say(e), 'err'));
        const sl = $('#volmenu .volslider');
        if (sl) sl.classList.toggle('off', on);
      },
    },
    {
      kind: 'slider',
      label: 'Voice volume',
      value: v.gain,
      max: v.max,
      disabled: v.muted,
      // Saved against the contact, so it is still there next time you call them.
      fn: (n) => invoke('call_set_voice_gain', { username: who, percent: n }).catch(() => {}),
    },
  ];
}

// ── Openers ───────────────────────────────────────────────────────────────────────
// What a tile's menu holds. Their camera is them, so it carries their voice level; their
// avatar tile is nothing but them.
async function tileMenuItems(key) {
  // A group call's tiles: its members' shares, ours with who can see it, the group's card.
  if (callUi.group) return groupTileMenuItems(key);
  switch (key) {
    case 'peer:screen': return shareMenuItems();
    case 'self:screen': return selfShareMenuItems();
    case 'self:camera': return selfCameraMenuItems();
    case 'peer:camera': {
      const items = await voiceMenuItems();
      return items && [...items, { kind: 'sep' }, fullscreenItem(key)];
    }
    case 'peer:avatar': return voiceMenuItems();
    default: return null;
  }
}
// `opts.toggle`: a second open of the same menu closes it instead. Only the buttons ask for
// that. Right-click and long-press always open — an Android WebView fires `contextmenu` on
// the same long-press that `onHold` answers, and with both toggling the menu opened and
// closed again in one gesture.
//
// The items take a round trip to the backend (the current levels), and the world can move
// meanwhile: the stream stops, the call ends, the call is folded into the bubble. A menu
// that opened anyway would sit over a dead tile, the bubble, or the chats after hang-up —
// so whether it may open is asked again once the answer is in.
async function openTileMenu(key, x, y, anchor, opts = {}) {
  if (volState.open === key && opts.toggle) return closeVolMenu();
  const items = await tileMenuItems(key);
  if (!items) return; // group call: no single person to attach a level to
  const t = vtiles.get(key);
  if (callUi.mode !== 'connected' || callUi.collapsed || !t || t.el.hidden) return;
  openVolMenu(x, y, key, items, anchor);
}
async function openVoiceMenu(x, y, opts = {}) {
  if (volState.open === 'voice' && opts.toggle) return closeVolMenu();
  const who = callUi.username;
  const items = await voiceMenuItems();
  if (!items) return; // group call: no single person to attach a level to
  if (callUi.mode !== 'connected' || callUi.collapsed || callUi.group || callUi.username !== who) return;
  openVolMenu(x, y, 'voice', items, opts.anchor || $('#call-voicemenu'), opts.above);
}

// Anchor a menu under a button rather than at the pointer, so the keyboard path and
// the touch path both land somewhere sensible.
function underButton(btn) {
  const r = btn.getBoundingClientRect();
  return [r.left, r.bottom + 6];
}

// ── Wiring ────────────────────────────────────────────────────────────────────────
// The tiles' own buttons, right-click and long-press are wired with the rest of their
// input in 88-calltiles.js.
$('#call-voicemenu').onclick = (e) => {
  e.stopPropagation();
  openVoiceMenu(...underButton(e.currentTarget), { toggle: true });
};
// The bar avatar opens the same menu — anchored *above* it, since the bar is at the
// bottom of the screen and a menu dropped below it would be clipped off.
$('#call-barav').onclick = (e) => {
  e.stopPropagation();
  const r = e.currentTarget.getBoundingClientRect();
  openVoiceMenu(r.left, r.top - 8, { above: true, anchor: e.currentTarget, toggle: true });
};

// The avatar is the peer, so right-clicking it is the voice menu. The name in the top
// bar too: during a video call the avatar is hidden behind the picture, and the control
// has to stay reachable.
for (const sel of ['#call-avatar', '#call-barav', '#call-topname', '#call-barname']) {
  const el = $(sel);
  if (!el) continue;
  el.oncontextmenu = (e) => {
    if (!callUi.username || callUi.group) return;
    e.preventDefault();
    e.stopPropagation();
    openVoiceMenu(e.clientX, e.clientY);
  };
}
// Touch has no right-click: long-press opens the same menu.
if (typeof onHold === 'function') onHold($('#call-avatar'), (x, y) => openVoiceMenu(x, y));

// ── State ─────────────────────────────────────────────────────────────────────────
// Called from the call UI whenever the streams, the layout or the call itself change.
// (The tiles' buttons ride inside the tiles, so they need no placing of their own.)
function syncCallMenus() {
  // The voice menu needs exactly one person to point at: a group call has no avatar
  // per participant to hang it off, so it stays hidden there.
  const oneToOne = callUi.mode === 'connected' && !!callUi.username && !callUi.group;
  $('#call-voicemenu').hidden = !oneToOne;
  // In the bar only while a stream has the stage, covering the idle card's avatar —
  // otherwise the same control would be offered twice, a foot apart.
  const covered = !!stageFocus.key && !isCardKey(stageFocus.key) && !callUi.collapsed;
  $('#call-barav').hidden = !(oneToOne && covered);
  // A menu about a stream that stopped cannot stay open, and nothing stays open over the
  // app once the call is folded into the bubble — the voice menu included, which used to
  // be left floating over the chats. Fullscreen is the stage's to drop — see layoutStage.
  // The "+N" chip's list goes with the chip.
  if (volState.open) {
    const solo = volState.open === 'voice' || volState.open === MORE_KEY;
    const t = solo ? null : vtiles.get(volState.open);
    const chipGone = volState.open === MORE_KEY && $('#call-more').hidden;
    if (callUi.collapsed || chipGone || (!solo && (!t || t.el.hidden))) closeVolMenu();
  }
}

// Ending a call drops every per-call control back to its resting state. The backend
// resets its own levels when the next call starts; this is the view side of that.
function resetCallMenus() {
  closeVolMenu();
  setFullscreen(null);
  stageResume = stageLost = null; // nothing chosen in this call carries into the next
}
