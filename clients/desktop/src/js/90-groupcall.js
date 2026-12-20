// ═══════════════════════════════════════════════════════════════════════════════
// The people in a group call that carries shares (89-groupstage.js is their streams):
// who is in it, by name, on the group's card; who cannot see shares; who dropped and is
// being brought back; and the whole picture again from `call_status` after a reload or
// when the window comes back. Like 89, nothing here shows before the group's own
// `video_ready`: a voice-only group call looks exactly as it always did.
// ═══════════════════════════════════════════════════════════════════════════════

// A member whose leg came back but whose stream did not: given this long to say it is
// still sharing (it does within a second when it is) before its tile goes.
const AWAY_BACK_MS = 10000;

// From 80's peer_connected / peer_left / peer_declined.
function groupPeerChanged(p) {
  if (!p.username) return;
  const u = p.username;
  groupTouch('peer:' + u);
  if (p.kind === 'peer_connected') {
    if (typeof p.gshare === 'boolean') gshare.caps.set(u, p.gshare);
    memberBack(u, false);
  } else {
    // A leave the shell could not tell from a drop counts as a drop: the shell is bringing
    // the leg back, and a member who does not come back is let go after RESUME_MS. "lost":
    // the shell gave up waiting for them — gone like a leave, though they may
    // still come back with a new peer_connected.
    const reason = p.kind === 'peer_declined' || p.reason === 'left' || p.reason === 'lost' ? 'left' : 'dropped';
    const key = memberKey(u, 'screen');
    const s = streamByKey(key);
    if (reason === 'dropped' && gshare.ready) {
      const a = gshare.away.get(u);
      if (a) clearTimeout(a.backTimer);
      gshare.away.set(u, { at: a ? a.at : Date.now(), backTimer: 0 });
      if (s) streamAway(s);
    } else {
      const a = gshare.away.get(u);
      if (a) clearTimeout(a.backTimer);
      gshare.away.delete(u);
      if (s) groupStreamDown(s.id, reason);
      else if (gshare.gone.has(key)) noteGone(key, null, reason);
    }
  }
  paintMembers();
}

// Their leg is up again. `streamSeen`: the shell announced their stream on it, which is
// the stream back too (89 has done that part). Otherwise a stream still marked away gets
// AWAY_BACK_MS to show itself.
function memberBack(u, streamSeen) {
  const a = gshare.away.get(u);
  if (a) { clearTimeout(a.backTimer); gshare.away.delete(u); }
  const s = streamByKey(memberKey(u, 'screen'));
  if (s && s.away && !streamSeen) {
    clearTimeout(s.backTimer);
    s.backTimer = setTimeout(() => {
      if (gshare.streams.get(s.id) === s && s.away) groupStreamDown(s.id, 'stopped');
    }, AWAY_BACK_MS);
  }
  if (a) paintMembers();
}

// Every half second while the call is up (79's reaper): a member away for longer than a
// call is resumed is let go — their tile goes and the member list stops waiting for them.
function groupTick() {
  const now = Date.now();
  let changed = false;
  for (const s of [...gshare.streams.values()]) {
    if (s.away && now - s.away > RESUME_MS) groupStreamDown(s.id, 'stopped');
  }
  for (const [u, a] of [...gshare.away]) {
    if (now - a.at > RESUME_MS) { clearTimeout(a.backTimer); gshare.away.delete(u); changed = true; }
  }
  if (changed) paintMembers();
}

// The window hidden (minimised, another app in front on a phone) changes nothing the
// shell hears: the share on the stage keeps its full stream and its sound, as a 1:1
// call's share does — people share music and video and switch windows. No animation
// frame runs meanwhile, which is all `groupUnwatched` is for.
// Back on screen, the page catches up with whatever happened while it was asleep.
const groupUnwatched = () => document.visibilityState === 'hidden';
document.addEventListener('visibilitychange', () => {
  if (!callUi.group || !gshare.ready || groupUnwatched()) return;
  layoutStage(false);
  groupResync();
});

// ── The member list (the group's card) ───────────────────────────────────────────────
// Everyone else in the call by name, with what is worth knowing about each: sharing,
// reconnecting, or a version that cannot see shares. Written only when it changes.
function paintMembers() {
  const el = $('#call-members');
  const show = callUi.group && gshare.ready && !!callUi.mode;
  const who = show ? [...new Set([...callUi.peers, ...gshare.away.keys()])].sort((a, b) => a.localeCompare(b)) : [];
  const rows = who.map((u) => {
    const away = gshare.away.has(u);
    const sharing = !!streamByKey(memberKey(u, 'screen'));
    const mark = away ? 'reconnecting…' : gshare.caps.get(u) === false ? "can't see shares (update)" : sharing ? 'sharing' : '';
    const cls = away ? 'away' : gshare.caps.get(u) === false ? 'old' : sharing ? 'live' : '';
    return { u, mark, cls };
  });
  const sig = JSON.stringify(rows);
  if (el.dataset.sig === sig) return;
  el.dataset.sig = sig;
  el.hidden = rows.length === 0;
  el.innerHTML = rows.map(({ u, mark, cls }) => `<li class="cmem ${cls}">`
    + `<span class="avatar cmem-av" style="--av-h:${hue(u)}">${escapeHtml(initial(u))}</span>`
    + `<span class="cmem-name">${escapeHtml(u)}</span>`
    + (mark ? `<span class="cmem-mark">${mark === 'reconnecting…' ? '<span class="spinner-sm"></span>' : ''}${escapeHtml(mark)}</span>` : '')
    + '</li>').join('');
}

// ── A reload, or the window back ─────────────────────────────────────────────────────
// What `call_status` says the call carries, made the page's: the shares, who can see
// them, ours. Run on a webview reload (80's resyncCall) and when the window comes back;
// either way, what the page holds that the shell no longer lists goes. `asked`: the
// event count (89's gshare.tick) when the answer was asked for — what an event changed
// since then, the event has the last word on (the answer was taken before it). A reload
// passes nothing: nothing came before it.
function resyncGroupStage(ga, asked) {
  if (!ga) return;
  if (!ga.video_ready) { if (gshare.ready) setGroupReady(false); return; }
  const newer = (what) => groupTouchedSince(what, asked);
  if (ga.caps && typeof ga.caps === 'object') {
    const caps = new Map(Object.entries(ga.caps).map(([u, can]) => [u, !!can]));
    for (const [u, can] of gshare.caps) if (newer('peer:' + u)) caps.set(u, can);
    gshare.caps = caps;
  }
  if (!newer('reach')) {
    gshare.reach = ga.reach ? { seen: names(ga.reach.seen), cant: names(ga.reach.cant), limited: names(ga.reach.limited) } : null;
  }
  callUi.screenOn = !!ga.screen_on;
  callUi.screenAudioOn = !!ga.screen_audio_on;
  // Members the shell is bringing back, if it says (an older shell does not).
  if (Array.isArray(ga.reconnecting)) {
    const now = Date.now();
    for (const u of names(ga.reconnecting)) {
      if (!gshare.away.has(u) && !newer('peer:' + u)) gshare.away.set(u, { at: now, backTimer: 0 });
    }
  }
  if (!gshare.ready) setGroupReady(true);
  const listed = new Set();
  for (const s of Array.isArray(ga.streams) ? ga.streams : []) {
    if (!s || !s.username) continue;
    // Ended (or changed hands) since the answer was taken: not brought back.
    if (newer('stream:' + memberKey(s.username, s.stream || 'screen')) || newer('id:' + Number(s.id))) continue;
    memberStreamOn({ ...s, on: true }, true);
    listed.add(`${Number(s.id)}:${s.username}`);
  }
  for (const s of [...gshare.streams.values()]) {
    if (listed.has(`${s.id}:${s.username}`) || s.away) continue;
    if (newer('stream:' + s.key)) continue; // announced since the answer was taken
    if (gshare.away.has(s.username)) streamAway(s);
    else groupStreamDown(s.id, 'stopped');
  }
  for (const s of gshare.streams.values()) if (gshare.away.has(s.username)) streamAway(s);
  setCallButtons();
  updateSelfStage();
  paintMembers();
  layoutStage(false);
}

async function groupResync() {
  try {
    const asked = gshare.tick;
    const st = await invoke('call_status');
    const ga = st && st.group_active;
    if (!ga || !callUi.group || !callUi.mode) return;
    // Who is in the call: the answer's word, unless a member came or went since.
    const peers = new Set(ga.peers || []);
    for (const u of new Set([...callUi.peers, ...peers])) {
      if (!groupTouchedSince('peer:' + u, asked)) continue;
      if (callUi.peers.has(u)) peers.add(u);
      else peers.delete(u);
    }
    callUi.peers = peers;
    resyncGroupStage(ga, asked);
  } catch (_) { /* the next event says it anyway */ }
}

// ── A call of the group that runs without us ─────────────────────────────────────────
// The shell believes one runs (we left it, or were rung and did not join): the group's
// call button then gets us into it — the shell decides, `group_call_start` either way —
// and says so ("Join call"). Not about shares: shown with or without them.
function paintGroupCallBtn(running) {
  const b = $('#th-call');
  if (!b || b.classList.contains('join') === !!running) return;
  b.classList.toggle('join', !!running);
  b.setAttribute('aria-label', running ? 'Join call' : 'Voice call');
  b.innerHTML = icon('phone') + (running ? '<span>Join call</span>' : '');
}

// The shell's `running` for a group: the open group's button follows it.
function groupRunning(p) {
  if (cur.kind === 'group' && cur.peer === p.group_id) paintGroupCallBtn(!!p.running);
}

// We are getting into the running call: nobody is rung, so no ringback.
function groupJoining(name) {
  showCall('connecting', name);
  paintCallState('<span class="spinner-sm"></span> joining the call…');
}

// Nobody was in it any more: the shell starts a fresh call (its `outgoing` follows).
function groupRejoinOver() {
  if (callUi.group && callUi.mode) paintCallState('<span class="spinner-sm"></span> the call has ended — calling the group…');
}

// "X left" for a member we had in the call, "X declined" for one who never came — said
// once per leave (the shell may say a leave twice: `peer_left` "left", `peer_declined`).
function sayLeftOrDeclined(p) {
  // With the call in its own window, that window says it (91-callwin.js) — not both.
  if (!callUi.mode || callUi.away) return;
  const u = p.username || 'Someone';
  const wasIn = callUi.everPeers.has(u);
  if (p.kind === 'peer_left' && !(wasIn && p.reason === 'left')) return;
  // Busy: in another call — perhaps this group's own, which we are about to be shown into.
  if (!wasIn) { toast(p.busy ? `${u} is busy` : `${u} declined`); return; }
  if (callUi.leftSaid.has(u)) return;
  callUi.leftSaid.add(u);
  toast(`${u} left`);
}

// Another of our devices joined this call (the newer one has it): this one stepped out
// quietly — nobody saw us leave — and the group's button offers to take it back.
function groupMoved() {
  if (!callUi.group || !callUi.mode) return;
  toast('The call moved to your other device');
  hideCall();
}
