// ═══════════════════════════════════════════════════════════════════════════════
// Share sound from chosen apps.
//
// With "share system audio" off, a screen share carries the sound of exactly the apps
// ticked here — and nothing of Sona's own, so the person watching never hears
// themselves coming back. Desktop only; a phone's share is the whole device.
//
// The same list is painted in two places: the share picker (before a share starts) and
// the call-settings gear (to change it while sharing). Who owns the ticks depends on
// whether a share is running:
//
//   * not sharing — the ticks live here. Nothing is captured yet; they are applied when
//     the share starts.
//   * sharing — the backend owns them, because it is the one that knows when a ticked
//     app has exited, and an exit has to untick it. Each refresh adopts its answer.
//
// The list is only fetched while it is on screen (it is a round trip to the sound
// server), refreshed every second and a half so an app that starts playing turns up
// without the panel having to be reopened.
// ═══════════════════════════════════════════════════════════════════════════════
// `pushed`: the backend has been sent this share's ticks. Until it has, its idea of
// them is empty (or stale), and adopting that would untick everything a moment before
// the ticks were due to be sent.
const shareApps = { list: null, ticked: new Set(), timer: null, seq: 0, pushed: false };
const SHARE_APPS_EVERY = 1500;

// Is either copy of the list on screen, and meant to be (system audio off)?
function shareAppsShown() {
  if (IS_ANDROID || shareAudioPref()) return false;
  return !$('#call-settings').hidden || sharePick.open;
}

function paintShareApps() {
  const off = !IS_ANDROID && !shareAudioPref();
  const res = shareApps.list;
  // No list on a machine that can share no audio at all (there is no system-audio
  // switch either, so there is nothing for this to be the alternative to).
  const show = off && !!res && (res.supported || callUi.screenAudioAvail);
  const rows = (res && res.supported && res.apps) || [];
  const html = rows
    .map((a) => {
      const on = shareApps.ticked.has(a.id);
      const usable = a.available !== false;
      // Names are whatever each program calls itself, and details are window and tab
      // titles: arbitrary text, escaped. The id goes back to the backend untouched.
      const detail = usable ? a.detail : (a.reason || 'Cannot be shared');
      return `<button class="sa-app${on && usable ? ' on' : ''}" type="button" role="checkbox"
          aria-checked="${on && usable}" data-id="${escapeHtml(a.id)}"${usable ? '' : ' disabled'}>
        <span class="sp-box" aria-hidden="true"></span>
        <span class="sa-text">
          <span class="sa-name">${escapeHtml(a.name || 'Unknown app')}</span>
          ${detail ? `<span class="sa-detail">${escapeHtml(detail)}</span>` : ''}
        </span>
      </button>`;
    })
    .join('');
  let note = '';
  if (res && !res.supported) note = res.reason || 'Not available on this system.';
  else if (!rows.length) note = 'Nothing is playing sound right now. Apps appear here when they do.';
  else if (!shareApps.ticked.size) note = 'Tick an app to share its sound. Nothing is shared until you do.';
  for (const [box, list, noteEl] of [
    ['#cset-apps', '#cset-applist', '#cset-apps-note'],
    ['#sp-apps', '#sp-applist', '#sp-apps-note'],
  ]) {
    $(box).hidden = !show;
    // Repaint only on a change: this runs on a timer, and replacing the buttons under
    // a pointer that is about to click one loses the click.
    if ($(list).dataset.sig !== html) {
      $(list).dataset.sig = html;
      $(list).innerHTML = html;
      $(list).querySelectorAll('.sa-app').forEach((b) => {
        b.onclick = () => toggleShareApp(b.dataset.id);
      });
    }
    $(noteEl).textContent = note;
  }
}

async function refreshShareApps() {
  if (IS_ANDROID || callUi.mode !== 'connected') return;
  const seq = ++shareApps.seq;
  let res;
  try {
    res = await invoke('call_share_apps');
  } catch (_) { return; }
  if (seq !== shareApps.seq) return; // a newer answer (or a tick) has superseded this one
  adoptShareApps(res);
}

function adoptShareApps(res) {
  shareApps.list = res;
  const apps = (res && res.apps) || [];
  if (callUi.screenOn && !shareAudioPref() && shareApps.pushed) {
    shareApps.ticked = new Set(apps.filter((a) => a.selected).map((a) => a.id));
    callUi.screenAudioOn = shareApps.ticked.size > 0;
  } else {
    // Not being captured yet, so nobody has told us an app went away: drop ticks for
    // apps that are no longer there to be shared.
    const here = new Set(apps.filter((a) => a.available !== false).map((a) => a.id));
    for (const id of [...shareApps.ticked]) if (!here.has(id)) shareApps.ticked.delete(id);
  }
  paintShareApps();
}

// Send the ticks to the backend. Only meaningful while a share is running with system
// audio off — which is also the only time the backend will accept them.
async function pushShareApps() {
  if (IS_ANDROID || !callUi.screenOn || shareAudioPref()) return;
  const seq = ++shareApps.seq;
  try {
    const res = await invoke('call_set_share_apps', { ids: [...shareApps.ticked] });
    shareApps.pushed = true;
    if (seq === shareApps.seq) adoptShareApps(res);
  } catch (e) {
    toast(say(e), 'err');
    refreshShareApps();
  }
}

async function toggleShareApp(id) {
  if (shareApps.ticked.has(id)) shareApps.ticked.delete(id);
  else shareApps.ticked.add(id);
  shareApps.seq++; // an answer already on its way predates this click
  paintShareApps(); // the tick must move under the pointer, not a round trip later
  await pushShareApps();
}

// Start or stop the refresh timer to match what is on screen. Called whenever that
// could have changed: either panel opening or closing, and the system-audio switch.
function syncShareApps() {
  const shown = shareAppsShown() && callUi.mode === 'connected';
  if (shown && !shareApps.timer) {
    refreshShareApps();
    shareApps.timer = setInterval(() => {
      if (shareAppsShown() && callUi.mode === 'connected') refreshShareApps();
      else syncShareApps();
    }, SHARE_APPS_EVERY);
  } else if (!shown && shareApps.timer) {
    clearInterval(shareApps.timer);
    shareApps.timer = null;
  }
  paintShareApps();
}

// The share started or stopped: the backend's ticks are cleared with it, so they are
// ours again until they have been sent.
function shareAppsUnsent() {
  shareApps.pushed = false;
  shareApps.seq++;
}

// A call ended: its ticks are process ids of that moment and mean nothing to the next.
function resetShareApps() {
  if (shareApps.timer) clearInterval(shareApps.timer);
  shareApps.timer = null;
  shareApps.list = null;
  shareApps.ticked = new Set();
  shareApps.pushed = false;
  shareApps.seq++;
  for (const list of ['#cset-applist', '#sp-applist']) {
    $(list).innerHTML = '';
    delete $(list).dataset.sig;
  }
  $('#cset-apps').hidden = true;
  $('#sp-apps').hidden = true;
}
