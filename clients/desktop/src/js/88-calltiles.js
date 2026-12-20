// ═══════════════════════════════════════════════════════════════════════════════
// Input on the call stage's tiles (86-callstage.js): click or tap a thumbnail to put it
// on the stage, double-click the stage's tile for fullscreen, right-click or long-press
// any tile for its menu, and the buttons each tile carries. Every handler is on the stage
// element, so tiles the stage gains later need no wiring of their own.
// ═══════════════════════════════════════════════════════════════════════════════

// Put a stream on the stage because the user asked for it. In fullscreen the pick takes
// the fullscreen with it — switching streams there should not drop you out of it — except
// onto the avatar card (or a group's card), which has no fullscreen.
function pickTile(key) {
  stageFocus.pick = key;
  stageResume = null; // a choice made now outranks one remembered from before a reconnect
  if (volState.fullscreen) volState.fullscreen = isCardKey(key) ? null : key;
  layoutStage(true);
}

// What the first click of the current click sequence put on the stage, if anything. A
// double-click is told apart by the event's own click count, not by a timer: a slow one
// (Windows allows half a second) outlasted the swap animation, so its second click landed
// on the tile that had slid into the slot and picked that one back.
let tileGesturePick = null;

// A tile, from an event inside it — but not from one of its buttons, which do their own
// thing, and nothing while the stage is folded into the corner bubble (where a tap means
// "take me back to the call", see 81-callmini).
function tileOf(e) {
  if (callUi.collapsed || e.target.closest('.vt-ctls')) return null;
  const el = e.target.closest('#call-video .vt');
  return el ? el.dataset.key : null;
}

(() => {
  const stage = $('#call-video');
  // A click picks a tile; it must not also leave keyboard focus on it, or the next key
  // pressed — Escape, out of fullscreen — draws a focus ring around the picture.
  stage.addEventListener('mousedown', (e) => {
    if (e.target.closest('.vt') && !e.target.closest('.vt-ctls')) e.preventDefault();
  });
  stage.addEventListener('click', (e) => {
    const first = e.detail <= 1;
    if (first) tileGesturePick = null;
    const b = e.target.closest('.vt-ctls button');
    if (b && !callUi.collapsed) {
      e.stopPropagation();
      const key = b.closest('.vt').dataset.key;
      if (b.classList.contains('vt-full')) toggleFullscreen(key);
      // The one place the menu toggles: a second press of the same button closes it.
      else openTileMenu(key, ...underButton(b), b, { toggle: true });
      return;
    }
    const key = tileOf(e);
    // The second click of a double-click lands on whatever slid under the pointer after
    // the first one's swap — usually the tile that just left the stage. It is not a pick.
    if (!key || key === stageFocus.key || !first) return;
    tileGesturePick = key;
    pickTile(key);
  });
  stage.addEventListener('dblclick', (e) => {
    const hit = tileOf(e);
    if (!hit) return;
    // A double-click that began on a thumbnail is about that thumbnail: its first click
    // already put it on the stage (in fullscreen, already made it the fullscreen one), so
    // that is the one to expand — expanded, not toggled. One that began on the stage's own
    // tile toggles it.
    const key = tileGesturePick || hit;
    if (key !== stageFocus.key || isCardKey(key)) return;
    if (tileGesturePick) setFullscreen(key);
    else toggleFullscreen(key);
  });
  // Right-click anywhere on a tile, its buttons included. The whole picture is the target
  // — hunting for a 34-pixel button is not how anyone reaches for this.
  stage.addEventListener('contextmenu', (e) => {
    const el = !callUi.collapsed && e.target.closest('.vt');
    if (!el) return;
    e.preventDefault();
    e.stopPropagation();
    openTileMenu(el.dataset.key, e.clientX, e.clientY);
  });
  // Keyboard: a thumbnail is a button that puts it on the stage; on the stage's own tile,
  // the same keys are the double-click (fullscreen).
  stage.addEventListener('keydown', (e) => {
    if (e.key !== 'Enter' && e.key !== ' ') return;
    if (!e.target.classList.contains('vt') || callUi.collapsed) return;
    e.preventDefault();
    const key = e.target.dataset.key;
    if (key !== stageFocus.key) pickTile(key);
    else if (!isCardKey(key)) toggleFullscreen(key);
  });
  // Touch has no right-click: long-press opens the same menu. One listener per tile, as
  // `onHold` tracks a single element's touches. Neither path toggles — an Android WebView
  // fires `contextmenu` on the same long-press, and a toggle there closed the menu the
  // other had just opened.
  if (typeof onHold === 'function') {
    for (const t of vtiles.values()) {
      onHold(t.el, (x, y) => { if (!callUi.collapsed) openTileMenu(t.key, x, y); });
    }
  }
})();
