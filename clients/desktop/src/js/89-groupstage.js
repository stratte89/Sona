// ═══════════════════════════════════════════════════════════════════════════════
// Screen sharing in a group call: whose stream each channel id is, the order the stage
// gives them, the "+N" chip for what does not fit, who can see our own share, and the
// canvases members' streams paint into. The stage is the one a 1:1 call uses
// (86-callstage.js); this file feeds it a group's tiles and rules. The people in the call
// — the member list, a member who is reconnecting, a reload mid-call — are 90-groupcall.js.
//
// Nothing here happens until the shell says the call carries shares (`video_ready` on the
// `group_call` event). Without that — the feature off, or a shell that predates it — a
// group call is voice-only and looks exactly as it always did.
// ═══════════════════════════════════════════════════════════════════════════════

const gshare = {
  ready: false, // the shell said this call carries shares
  bound: false, // the media channel was bound for this call
  streams: new Map(), // channel id → { id, key, username, kind, since, seq, served, away, … }
  idKey: new Map(), // channel id → the key it was last bound to (outlives the stream)
  caps: new Map(), // username → whether their device can see shares (false: older version)
  reach: null, // who can see our share: { seen, cant, limited } (usernames)
  gone: new Map(), // key → { since, at, keep }: a stream that ended, for RESUME_MS
  held: {}, // id → { w, h, data, at }: a frame for an id nobody has named yet
  over: [], // keys behind the "+N" chip, as last laid out
  away: new Map(), // username → { at, backTimer }: their leg dropped, the shell is recovering it
  limitedSaid: false, // the sharer was told their connection cannot carry the share
  seq: 0,
  tick: 0, // counts the shell's events below; a `call_status` asked at tick n predates any later one
  touched: new Map(), // what an event last changed ('stream:<key>', 'id:<n>', 'peer:<username>', 'reach') → its tick
};
// The shell said something about `what` (see 90's resync: a `call_status` answer older
// than this does not undo it).
function groupTouch(what) { gshare.touched.set(what, ++gshare.tick); }
const groupTouchedSince = (what, asked) => asked !== undefined && (gshare.touched.get(what) || 0) > asked;
// A frame that came before the event naming its owner is shown if the event follows
// within this long; older than that it would be a stale picture.
const UNBOUND_HOLD_MS = 2000;
// The channel's off marker does not say why a stream ended; the event does, and the two
// travel apart. A tile whose marker came first waits this long for the reason before it
// goes: "dropped" keeps it up as reconnecting, anything else (or nothing) takes it down.
// The shell holds a drop's "dropped" for up to 500 ms (`group_pump::DROP_GRACE`, so a
// leave or the call's end that follows at once is said instead): keep this above that.
const OFF_WAIT_MS = 800;

// Keyed by the person, never by the channel's number. The "@" keeps a member called
// "peer" or "self" clear of the 1:1 tiles' keys.
const memberKey = (username, kind) => `@${username}:${kind}`;
const streamByKey = (key) => [...gshare.streams.values()].find((s) => s.key === key) || null;

// ── The group's card ─────────────────────────────────────────────────────────────────
// The 1:1 avatar tile's twin: the group, as a thumbnail, while our share has the stage
// and nobody else shares. It has no menu — there is no single person behind it.
buildTile({ key: GROUP_CARD, owner: 'group', kind: 'avatar', track: 0 });
vtiles.get(GROUP_CARD).menu.hidden = true;

function groupCardLive() {
  if (!callUi.group) return false;
  for (const s of gshare.streams.values()) if (tileLive(s.key)) return false;
  return vtiles.get('self:screen').live || vtiles.get('self:camera').live;
}

// Members' shares by when they started; then the group's card; then ours.
function groupFocusOrder() {
  const remote = [...gshare.streams.values()].sort((a, b) => a.since - b.since || a.seq - b.seq);
  return [...remote.map((s) => s.key), GROUP_CARD, 'self:screen', 'self:camera'];
}

// What has the stage when nobody picked: the earliest share — but a share already on the
// stage keeps it when another one turns up, even one that says it started earlier (its
// event or first frame was late, or it came back from a stop). Only a share holds on like
// this: the group's card and our own preview give way to the first member's share.
function groupDefaultFocus(live) {
  // A share that had the stage when its tile went with a dropped leg takes it back on its
  // return (see memberStreamOn): it is the one the user was watching.
  for (const key of live) {
    const s = streamByKey(key);
    if (!s || !s.reclaim) continue;
    const fresh = Date.now() - s.reclaim < 5000;
    s.reclaim = 0;
    if (fresh) return key;
  }
  const k = stageFocus.key;
  if (k && live.includes(k) && isRemoteStream(k)) return k;
  return live[0] || null;
}

// Thumbnails the stage shows before the rest go behind the "+N" chip: five in a desktop
// window's strip, four over the corner of a call's own window, two on a phone (either way
// up: 86's stageMode makes a short window compact in a group call) and in fullscreen.
function groupThumbCap(mode) {
  return mode === 'strip' ? 5 : mode === 'window' ? 4 : 2;
}

// ── Canvases ─────────────────────────────────────────────────────────────────────────
// A page holds 16 WebGL contexts at most; the seventeenth takes the oldest one's, which
// is never given back. Releasing one does not reliably free its place: WebKitGTK — the
// Linux app's engine — went on counting a context after `loseContext()` and the canvas
// removed (8 kept + 9 made and released evicted a kept one, with half a second between
// each; Chromium freed the place at once). Streams come and go all call long, so a
// member's canvas is not thrown away when its stream ends: its picture and textures are
// (`park`), and the canvas waits here for the next stream. A call never holds more
// contexts than it has had streams up at once — seven members' at most, beside the four
// a 1:1 call's tiles keep.
const glPool = [];
const GL_POOL_MAX = 8;
// A context lost under a live stream (the GPU reset, or the page ran out of contexts
// after all) is given this long to come back by itself before the tile gets a new canvas.
const GL_REVIVE_MS = 1000;

function takeCanvas() {
  while (glPool.length) {
    const c = glPool.pop();
    if (!c.painter || (c.painter.gl && !c.painter.gl.isContextLost())) return c;
  }
  const canvas = document.createElement('canvas');
  canvas.className = 'vt-pic';
  canvas.addEventListener('webglcontextlost', () => setTimeout(() => reviveCanvas(canvas), GL_REVIVE_MS));
  return { canvas, painter: null };
}

function parkCanvas(canvas, painter) {
  canvas.remove();
  if (painter && (!painter.gl || painter.gl.isContextLost())) return; // dead: nothing to keep
  if (painter) painter.park();
  if (glPool.length < GL_POOL_MAX) { glPool.push({ canvas, painter }); return; }
  const lose = painter && painter.gl && painter.gl.getExtension('WEBGL_lose_context');
  if (lose) lose.loseContext();
}

function reviveCanvas(canvas) {
  const i = glPool.findIndex((c) => c.canvas === canvas);
  if (i >= 0) { glPool.splice(i, 1); return; } // a parked one: just never hand it out
  for (const s of gshare.streams.values()) {
    const t = vtiles.get(s.key);
    if (!t || t.canvas !== canvas) continue;
    const p = yuvTiles[s.id];
    if (p && p.gl && !p.gl.isContextLost()) return; // it came back by itself
    // Once per stream in a while: a page truly out of contexts would otherwise trade
    // tiles back and forth, each new canvas taking the next one's place.
    const now = Date.now();
    if (t.revivedAt && now - t.revivedAt < 10000) return;
    t.revivedAt = now;
    console.warn(`call video: a group stream lost its WebGL context — new canvas for ${s.id}`);
    const fresh = takeCanvas();
    // A canvas nobody has painted keeps the picture's shape until the next frame, so a
    // layout meanwhile does not reshape the tile (a pooled one has a painter that sizes it).
    if (!fresh.painter) { fresh.canvas.width = canvas.width; fresh.canvas.height = canvas.height; }
    canvas.replaceWith(fresh.canvas);
    t.canvas = fresh.canvas;
    if (fresh.painter) yuvTiles[s.id] = fresh.painter;
    else delete yuvTiles[s.id]; // the next frame makes one (tileFor)
    return;
  }
}

// ── A member's stream ────────────────────────────────────────────────────────────────
function bindStream(s) {
  buildTile({ key: s.key, owner: 'member', member: s.username, kind: s.kind, track: s.id });
  const t = vtiles.get(s.key);
  const { canvas, painter } = takeCanvas();
  t.canvas.replaceWith(canvas);
  t.canvas = canvas;
  if (painter) yuvTiles[s.id] = painter;
  // What the stage is showing when it is not the full stream (see paintGroupLabels).
  t.q = document.createElement('span');
  t.q.className = 'vt-q';
  t.q.hidden = true;
  t.name.after(t.q);
  // Top-left, on the stage only: this end's connection is the reason it is a preview.
  t.flag = document.createElement('span');
  t.flag.className = 'vt-flag';
  t.flag.hidden = true;
  t.el.appendChild(t.flag);
  // Over the frozen picture while their leg is being brought back.
  t.awayNote = document.createElement('span');
  t.awayNote.className = 'vt-note vt-awaynote';
  t.awayNote.hidden = true;
  t.awayNote.innerHTML = '<span class="spinner-sm"></span>reconnecting…';
  t.el.appendChild(t.awayNote);
  if (typeof onHold === 'function') onHold(t.el, (x, y) => { if (!callUi.collapsed) openTileMenu(t.key, x, y); });
  gshare.idKey.set(s.id, s.key);
  // The shell is told at once that nobody is watching it yet: an id it has not heard about
  // is sent full size, which costs the sharer's upload for a stream nobody has on the
  // stage. The stage says otherwise the moment it puts it there (layoutStage).
  setRoom(s.id, null, true); // (at once while hidden too: 86's groupHidden)
}

function dropTile(t) {
  clearTimeout(t.startTimer);
  if (t.anim) { t.anim.cancel(); t.anim = null; }
  vtiles.delete(t.key);
  if (vtileOf[t.track] === t) delete vtileOf[t.track];
  parkCanvas(t.canvas, yuvTiles[t.track]);
  delete yuvTiles[t.track];
  t.el.remove();
}

// What the page last said about an id goes with its stream, so the stream coming back
// (a leg re-offered) hears where it stands again instead of being taken as settled.
function forgetRoom(id) {
  delete roomSent[id];
  delete tileRooms[id];
  roomDue.delete(id);
  tileThumbs[id] = true;
}

function holdUnbound(id, w, h, data) {
  if (!callUi.group || callUi.mode !== 'connected' || offGuardActive(id)) return;
  const now = Date.now();
  // A frame is megabytes: none is kept past the point it could be shown.
  for (const k of Object.keys(gshare.held)) if (now - gshare.held[k].at > UNBOUND_HOLD_MS) delete gshare.held[k];
  gshare.held[id] = { w, h, data, at: now };
}

function paintHeld(s) {
  const f = gshare.held[s.id];
  delete gshare.held[s.id];
  if (!f || Date.now() - f.at > UNBOUND_HOLD_MS || callUi.mode !== 'connected') return;
  const { tile, painter } = tileFor(s.id);
  lastFrameAt[s.id] = Date.now();
  painter.paint(f.w, f.h, f.data);
  if (setTileLive(tile, true)) stageSoon(true);
}

// `resync`: from call_status, which may still list a stream whose member is reconnecting —
// that is no sign the stream is back.
function memberStreamOn(p, resync) {
  const id = Number(p.id);
  const kind = p.stream || 'screen';
  if (!isGroupId(id) || !p.username || kind !== 'screen') return;
  const key = memberKey(p.username, kind);
  let s = gshare.streams.get(id);
  // An id stays with its member while they are in the call; once they leave, the shell may
  // hand it to someone else. A stream on it that is still up is taken down first, as is
  // this member's stream on another id — never two tiles for one, nor one for two. (Theirs
  // on another id while reconnecting: their other device, back; the stream keeps its pick.)
  if (s && s.key !== key) { groupStreamDown(id, 'stopped'); s = null; }
  for (const o of [...gshare.streams.values()]) {
    if (o.key === key && o.id !== id) groupStreamDown(o.id, o.away ? 'dropped' : 'stopped');
  }
  // Changing hands, the id keeps the off guard its last stream left: whatever arrives for
  // it inside that window is the previous owner's, late, and is not this stream's picture.
  const prev = gshare.idKey.get(id);
  const handover = !s && !!prev && prev !== key;
  if (handover) lastFrameAt[id] = Date.now();
  else if (!(resync && s)) trackCameOn(id);
  if (!s) {
    const now = Date.now();
    const gone = gshare.gone.get(key);
    // Back from a dropped leg: the same stream, in the same place in the order.
    const back = gone && gone.keep && now - gone.at < RESUME_MS && gone.since !== null;
    gshare.gone.delete(key);
    s = { id, key, username: p.username, kind, since: back ? gone.since : Number(p.since) || now,
      seq: ++gshare.seq, served: null, away: 0, offAt: 0, reclaim: back && gone.hadStage ? now : 0,
      // Until then an off marker on this id is the previous owner's too.
      oldUntil: handover ? (trackOffAt[id] || 0) + OFF_GUARD_MS : 0 };
    gshare.streams.set(id, s);
    bindStream(s);
    bindGroupChannel();
    paintHeld(s);
    if (typeof paintMembers === 'function') paintMembers();
  } else if (!resync && (s.away || s.offAt)) {
    // The shell says the track is on again: their leg is back (or the off was not one).
    streamBack(s);
  }
  // Announced on their leg: whatever we thought of their leg, it is up.
  if (!resync && typeof memberBack === 'function') memberBack(p.username, true);
  setServed(s, p.served);
}

// A member's stream ended. `reason`: 'dropped' (their leg went; it may well come back),
// 'stopped' or 'left' (it will not), or null — the channel's off marker, which does not
// say, and leaves the reason to the event.
function groupStreamDown(id, reason, soon) {
  const s0 = gshare.streams.get(id);
  if (reason === null && s0 && Date.now() < s0.oldUntil) return; // the previous owner's marker
  trackOffAt[id] = Date.now();
  delete gshare.held[id];
  const s = s0;
  const key = s ? s.key : gshare.idKey.get(id);
  if (key) noteGone(key, s ? s.since : null, reason, !!s && stageFocus.key === s.key && !stageFocus.pick);
  if (!s) return;
  clearTimeout(s.offTimer);
  clearTimeout(s.backTimer);
  // Everything the page knew about this id goes with the stream: the tile, its canvas
  // (picture and textures freed, the context back to the pool), its room and thumbnail
  // state, when it last had a frame, what it was served. A later stream on the same id —
  // the same member back, or someone else — starts from nothing.
  gshare.streams.delete(id);
  const t = vtiles.get(s.key);
  if (t) { setTileLive(t, false); dropTile(t); }
  forgetRoom(id);
  delete lastFrameAt[id];
  if (typeof paintMembers === 'function') paintMembers();
  if (soon) stageSoon(true);
  else layoutStage(true);
}

// The channel's off marker for a group id (79's trackWentOff). Frames after it are
// stragglers either way; whether the tile goes is the event's to say (see OFF_WAIT_MS).
function groupMarkerOff(id, soon) {
  const s = gshare.streams.get(id);
  if (!s) { groupStreamDown(id, null, soon); return; }
  if (Date.now() < s.oldUntil) return; // the previous owner's marker
  trackOffAt[id] = Date.now();
  if (s.away || s.offAt) return;
  if (gshare.away.has(s.username)) { streamAway(s); return; } // their leg is known to be down
  s.offAt = Date.now();
  s.offTimer = setTimeout(() => {
    if (gshare.streams.get(id) === s && s.offAt && !s.away) groupStreamDown(id, null);
  }, OFF_WAIT_MS);
}

// Their leg dropped and the shell is bringing it back: the tile stays where it is, with
// its last picture under "reconnecting…", keeping the stage and any pick or fullscreen.
// Nothing is said to the shell: what it last heard about this id is still true, and it
// re-sends it on the new leg.
function streamAway(s) {
  if (s.away) return;
  s.away = Date.now();
  s.offAt = 0;
  clearTimeout(s.offTimer);
  trackOffAt[s.id] = Date.now(); // the last frames of the old leg are not the stream back
  const t = vtiles.get(s.key);
  if (t) { t.el.classList.add('vt-away'); t.awayNote.hidden = false; }
  paintTileLabels(stageFocus.key);
  if (typeof paintMembers === 'function') paintMembers();
}

function streamBack(s) {
  s.away = 0;
  s.offAt = 0;
  clearTimeout(s.offTimer);
  clearTimeout(s.backTimer);
  const t = vtiles.get(s.key);
  if (t) { t.el.classList.remove('vt-away'); t.awayNote.hidden = true; }
  // Say where it stands again: a new leg starts from what it is told.
  delete roomSent[s.id];
  stageSoon(false);
  if (typeof paintMembers === 'function') paintMembers();
}

// A frame on a stream marked away (86's frame path): it is flowing again.
function groupFrameBack(id) {
  const s = gshare.streams.get(id);
  if (s && (s.away || s.offAt)) streamBack(s);
}

// No frame for STALE_TILE_MS (79's reaper): the tile goes down as a 1:1 one would, and
// the next frame brings it back — the stream is still announced, so it stays bound. Not
// while reconnecting: that tile is up on purpose, frames or not.
function groupStreamStale(id) {
  const s = gshare.streams.get(id);
  if (s && s.away) return;
  trackOffAt[id] = Date.now();
  const t = vtileOf[id];
  if (t && setTileLive(t, false)) layoutStage(true);
}

// `hadStage`: it was on the stage by default (not picked) when its tile went.
function noteGone(key, since, reason, hadStage) {
  const now = Date.now();
  const g = gshare.gone.get(key) || { since, at: now, keep: false, hadStage: false };
  if (since !== null) { g.since = since; g.at = now; g.hadStage = !!hadStage; }
  if (reason === 'dropped') {
    g.keep = true;
    stageDropped(key);
  } else if (reason) {
    g.keep = false;
    if (stageResume && stageResume.pick === key) stageResume = null;
  }
  gshare.gone.set(key, g);
}

// The stream the user had picked went down with its member's leg: keep the pick (and the
// fullscreen) for when it comes back, as a 1:1 call does across a reconnect. The event
// may come after the stage has already dropped the pick, hence the look at `stageLost`.
function stageDropped(key) {
  const now = Date.now();
  const was = stageFocus.pick === key ? { pick: key, full: volState.fullscreen === key ? key : null }
    : stageLost && stageLost.pick === key && now - stageLost.at < 5000 ? stageLost : null;
  if (was) stageResume = { pick: was.pick, full: was.full, at: now };
}

// What the sharer says it is sending us. Labelled only on the stage (see paintGroupLabels).
function setServed(s, served) {
  const v = served === 'full' || served === 'thumb' || served === 'reduced' ? served : null;
  if (s.served === v) return;
  s.served = v;
  paintTileLabels(stageFocus.key);
}

// ── Events ───────────────────────────────────────────────────────────────────────────
// Whether this group call carries shares: only the group's own `video_ready` says so.
const groupShareReady = () => gshare.ready;

function bindGroupChannel() {
  if (gshare.bound) return;
  gshare.bound = true;
  bindMediaChannel();
}

function setGroupReady(on) {
  const was = gshare.ready;
  gshare.ready = on;
  callUi.videoReady = on;
  if (on) bindGroupChannel();
  else if (was) {
    // The call stopped carrying shares (its media engine went): nothing of it is coming,
    // and nothing of ours is going.
    for (const s of [...gshare.streams.values()]) groupStreamDown(s.id, 'stopped');
    gshare.away.clear();
    if (callUi.screenOn) {
      callUi.screenOn = false;
      callUi.screenAudioOn = false;
      invoke('call_set_screen', { on: false, source: null }).catch(() => {});
      updateSelfStage();
    }
  }
  setCallButtons();
  refreshScreenAudioAvail(); // whether share audio is on offer, and the buttons again
  if (typeof paintMembers === 'function') paintMembers();
}

const names = (v) => (Array.isArray(v) ? v.filter((u) => typeof u === 'string') : []);

function onGroupStageEvent(p) {
  switch (p.kind) {
    case 'video_ready': setGroupReady(!!p.ready); break;
    // The one source for members' streams: on (and its `served` updates) and off.
    case 'member_stream':
      if (p.username) groupTouch('stream:' + memberKey(p.username, p.stream || 'screen'));
      if (isGroupId(Number(p.id))) groupTouch('id:' + Number(p.id));
      if (p.on) memberStreamOn(p);
      else memberStreamOff(p);
      break;
    case 'share_reach':
      groupTouch('reach');
      gshare.reach = { seen: names(p.seen), cant: names(p.cant), limited: names(p.limited) };
      sayLimited();
      paintTileLabels(stageFocus.key);
      break;
    case 'media_rebind': if (gshare.bound) bindMediaChannel(); break;
  }
}

function memberStreamOff(p) {
  const id = Number(p.id);
  const reason = p.reason === 'dropped' || p.reason === 'left' ? p.reason : p.reason === 'lost' ? 'left' : 'stopped';
  const key = p.username ? memberKey(p.username, p.stream || 'screen') : null;
  // By owner first: an id may have changed hands since, and the previous owner's "off" is
  // not the new one's.
  const s = (key && streamByKey(key)) || (!key && gshare.streams.get(id)) || null;
  if (s) {
    // Their leg went: the tile waits for it (see streamAway).
    if (reason === 'dropped' && gshare.ready) streamAway(s);
    else groupStreamDown(s.id, reason);
    return;
  }
  // Already down (the channel's marker came first): the reason still counts.
  const was = key || (isGroupId(id) ? gshare.idKey.get(id) : null);
  if (was) noteGone(was, null, reason);
  if (isGroupId(id) && !gshare.streams.has(id)) {
    trackOffAt[id] = Date.now();
    delete gshare.held[id];
  }
}

// ── What the page says ───────────────────────────────────────────────────────────────
// "Seen by k of m": m is everyone else in the call, whoever the shell counted.
function reachCounts() {
  const r = gshare.reach;
  if (!r) return null;
  const everyone = new Set([...callUi.peers, ...r.seen, ...r.cant]);
  return { k: r.seen.length, m: everyone.size, j: r.cant.length, n: r.limited.length };
}
const people = (n) => `${n} ${n === 1 ? 'person' : 'people'}`;

// The sharer hears once, as a notice, that their own upload is the limit — the line on
// their tile stays while it lasts, but that tile is usually a thumbnail.
function sayLimited() {
  if (callUi.away) return; // said by the call's own window (91-callwin.js)
  const c = reachCounts();
  if (!callUi.screenOn || !c || !c.n) { if (!callUi.screenOn) gshare.limitedSaid = false; return; }
  if (gshare.limitedSaid) return;
  gshare.limitedSaid = true;
  toast(`Your connection can't carry your share to ${people(c.n)}`, 'err');
}

// "Preview" on the stage while the sharer still sends the thumbnail layer (a pick a moment
// ago: the full stream follows); a notice when it stays a preview because this end's
// connection cannot carry the full stream. Nothing on thumbnails.
const QUALITY = { thumb: 'Preview' };
const REDUCED_FLAG = 'Slow connection — showing a preview, retrying';
// Our own share's reach lines, made once, on the tile that never goes away. On a
// thumbnail the short forms (see the CSS).
const reachEl = (() => {
  const el = document.createElement('span');
  el.className = 'vt-reach';
  el.hidden = true;
  el.innerHTML = '<span class="vt-reach-seen"><span></span><span class="vt-reach-why"> (older version)</span></span>'
    + '<span class="vt-reach-lim"><span class="vt-reach-long"></span><span class="vt-reach-short"></span></span>';
  vtiles.get('self:screen').el.appendChild(el);
  return el;
})();
const setText = (el, s) => { if (el.textContent !== s) el.textContent = s; };

// Called by paintTileLabels for every tile on screen, in a group call only.
function paintGroupLabels(t, focus) {
  if (t.q) {
    const s = gshare.streams.get(t.track);
    const onStage = !!s && t.key === focus && !s.away;
    const q = onStage ? QUALITY[s.served] || '' : '';
    setText(t.q, q);
    t.q.hidden = !q;
    const flag = onStage && s.served === 'reduced' ? REDUCED_FLAG : '';
    setText(t.flag, flag);
    t.flag.hidden = !flag;
  }
  if (t.key === 'self:screen') {
    const c = reachCounts();
    reachEl.hidden = !c;
    if (!c) return;
    const [seen, lim] = reachEl.children;
    setText(seen.firstChild, `Seen by ${c.k} of ${c.m}` + (c.j ? ` · ${c.j} can't` : ''));
    seen.lastChild.hidden = !c.j;
    lim.hidden = !c.n;
    setText(lim.firstChild, c.n ? `Your connection can't carry your share to ${people(c.n)}` : '');
    setText(lim.lastChild, c.n ? `Can't reach ${c.n}` : '');
  }
}

// After every layout of a group call's stage.
function groupAfterLayout(boxes, over, mode, focus) {
  placeMoreChip(boxes.get(MORE_KEY) || null, over, mode);
  liftStageTag(boxes, mode, focus);
}

// Thumbnails lie over the stage's tile in fullscreen and on a phone, and two of them and
// the chip span the width there: the tile's name would be under them. It moves up above
// the row instead — only when they actually meet.
function liftStageTag(boxes, mode, focus) {
  let lift = 0;
  const t = focus && vtiles.get(focus);
  const b = t && boxes.get(focus);
  const tag = t && $('.vt-tag', t.el);
  if (tag && b && mode !== 'bubble') {
    const x0 = b.x + tag.offsetLeft, x1 = x0 + tag.offsetWidth;
    const y1 = b.y + tag.offsetTop + tag.offsetHeight, y0 = y1 - tag.offsetHeight;
    let top = Infinity;
    for (const [k, o] of boxes) {
      if (k !== focus && o.x < x1 && o.x + o.w > x0 && o.y < y1 && o.y + o.h > y0) top = Math.min(top, o.y);
    }
    if (top < Infinity) lift = Math.ceil(y1 - top + 8);
  }
  for (const u of vtiles.values()) {
    const want = u === t ? lift : 0;
    if ((u.lift || 0) === want) continue;
    u.lift = want;
    $('.vt-tag', u.el).style.transform = want ? `translateY(-${want}px)` : '';
  }
}

// ── The "+N" chip ────────────────────────────────────────────────────────────────────
// What does not fit the strip is one tap away: the chip lists it, and a pick from the
// list has the stage.
function placeMoreChip(box, over, mode) {
  const chip = $('#call-more');
  const was = gshare.over.join('\n');
  gshare.over = over;
  if (!box || mode === 'bubble') {
    chip.hidden = true;
    chip.dataset.geo = '';
    return;
  }
  const geo = `${box.x},${box.y},${box.w},${box.h}`;
  // The list is placed where the chip was and says what was behind it: either changing
  // closes it, like a tile's menu.
  if (volState.open === MORE_KEY && (chip.dataset.geo !== geo || was !== over.join('\n'))) closeVolMenu();
  if (chip.dataset.geo !== geo) {
    chip.dataset.geo = geo;
    const st = chip.style;
    st.left = `${box.x}px`; st.top = `${box.y}px`; st.width = `${box.w}px`; st.height = `${box.h}px`;
  }
  chip.hidden = false;
  setText(chip, `+${over.length}`);
  const label = `${over.length} more`;
  if (chip.getAttribute('aria-label') !== label) { chip.setAttribute('aria-label', label); chip.title = label; }
}

function tileWhat(key) {
  const t = vtiles.get(key);
  if (!t) return key;
  if (t.kind === 'avatar') return callUi.username || '';
  return t.owner === 'self' ? `Your ${t.kind}` : `${t.member}'s ${t.kind}`;
}

$('#call-more').addEventListener('click', (e) => {
  e.stopPropagation();
  if (callUi.collapsed) return;
  if (volState.open === MORE_KEY) { closeVolMenu(); return; }
  const chip = e.currentTarget;
  const items = [{ kind: 'title', label: `${gshare.over.length} more` },
    ...gshare.over.map((k) => ({ kind: 'item', icon: vtiles.get(k) && vtiles.get(k).kind === 'avatar' ? 'users' : 'screen',
      label: tileWhat(k), fn: () => pickTile(k) }))];
  const r = chip.getBoundingClientRect();
  // Above the chip: it sits at the bottom of the stage, where a list hung below is cut off.
  openVolMenu(r.left, r.top - 8, MORE_KEY, items, chip, true);
});

// ── Menus ────────────────────────────────────────────────────────────────────────────
// A member's share: its sound, the member's voice, fullscreen. Ours: who can see it.
async function groupTileMenuItems(key) {
  if (key === 'self:screen') return groupSelfShareItems();
  const s = streamByKey(key);
  if (!s) return null; // the group's card: nobody single to point at
  const username = s.username;
  let v = { gain: 50, muted: false, max: 100 };
  let vv = { gain: 100, muted: false, max: 200 };
  try { v = await invoke('call_share_volume', { username }); } catch { /* defaults are fine */ }
  try { vv = await invoke('call_voice_volume', { username }); } catch { /* defaults */ }
  return [
    { kind: 'title', label: `${username}'s screen` },
    {
      kind: 'check',
      label: v.muted ? 'Unmute stream' : 'Mute stream',
      labelFor: (on) => (on ? 'Unmute stream' : 'Mute stream'),
      icon: 'voloff',
      on: v.muted,
      fn: (on) => {
        invoke('call_set_share_muted', { muted: on, username }).catch((e) => toast(say(e), 'err'));
        const sl = $('#volmenu .volslider[data-id="share"]');
        if (sl) sl.classList.toggle('off', on);
      },
    },
    {
      kind: 'slider',
      id: 'share',
      label: 'Stream volume',
      value: v.gain,
      max: v.max,
      disabled: v.muted,
      fn: (n) => invoke('call_set_share_gain', { percent: n, username }).catch(() => {}),
    },
    // Only the share on the stage is heard: say so where its volume is set.
    ...(stageFocus.key === key ? [] : [{ kind: 'note', label: 'Heard when it is on the stage' }]),
    { kind: 'sep' },
    {
      kind: 'slider',
      id: 'voice',
      label: 'Voice volume',
      value: vv.gain,
      max: vv.max,
      disabled: vv.muted,
      // Saved against the contact, as in a 1:1 call.
      fn: (n) => invoke('call_set_voice_gain', { username, percent: n }).catch(() => {}),
    },
    { kind: 'sep' },
    fullscreenItem(key),
  ];
}

function groupSelfShareItems() {
  const [title, ...rest] = selfShareMenuItems();
  const r = gshare.reach;
  const notes = [];
  if (r) {
    notes.push({ kind: 'note', label: r.seen.length ? `Seen by ${r.seen.join(', ')}` : 'Seen by no one yet' });
    if (r.cant.length) notes.push({ kind: 'note', label: `Can't see it: ${r.cant.join(', ')} (older version)` });
    if (r.limited.length) {
      notes.push({ kind: 'note', label: `Your connection can't carry your share to ${r.limited.join(', ')}` });
    }
  }
  return [title, ...notes, ...rest];
}

// ── Call end ─────────────────────────────────────────────────────────────────────────
// From resetStage: the call ended. Every member's tile goes, its canvas to the pool.
function resetGroupStage() {
  for (const s of gshare.streams.values()) {
    clearTimeout(s.offTimer);
    clearTimeout(s.backTimer);
    const t = vtiles.get(s.key);
    if (t) dropTile(t);
    forgetRoom(s.id);
  }
  for (const a of gshare.away.values()) clearTimeout(a.backTimer);
  gshare.streams.clear();
  gshare.idKey.clear();
  gshare.caps.clear();
  gshare.gone.clear();
  gshare.away.clear();
  gshare.touched.clear();
  gshare.held = {};
  gshare.over = [];
  gshare.reach = null;
  gshare.limitedSaid = false;
  gshare.ready = false;
  gshare.bound = false;
  for (const k of Object.keys(trackOffAt)) if (isGroupId(Number(k))) delete trackOffAt[k];
  for (const k of Object.keys(lastFrameAt)) if (isGroupId(Number(k))) delete lastFrameAt[k];
  $('#call-more').hidden = true;
  reachEl.hidden = true;
  if (typeof paintMembers === 'function') paintMembers();
  liftStageTag(new Map(), 'strip', null); // every name back where a 1:1 call has it
}
