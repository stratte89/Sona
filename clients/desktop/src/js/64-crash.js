// ═══════════════════════════════════════════════════════════════════════════════
// Crash reports: the settings row, and the one notice after a crash.
// The records are kept on this device by the backend (crash/); nothing here sends
// them anywhere — the user can read them and copy them by hand.
// ═══════════════════════════════════════════════════════════════════════════════

// The row is desktop-only (the backend says `supported: false` on Android, where the
// system's own crash log already has everything).
async function renderCrashRow() {
  let r;
  try { r = await invoke('crash_reports'); } catch (_) { return null; }
  const row = $('#se-crash');
  row.hidden = !r.supported;
  if (!r.supported) return null;
  $('#se-crash-state').textContent = r.count ? `${r.count} recorded` : 'none';
  return r;
}

function crashReportModal(r) {
  const card = openModal(
    `<h3>Crash reports</h3>
     <p class="hint">Kept on this device only — Sona never sends them anywhere. Each one
       says what Sona was doing and where it stopped: the app version, codes, module names
       and steps, but no names, messages or files. Not every entry is a crash: Sona also
       notes when it ended without quitting normally, and why when it knows. Copy them if
       you want to share them.</p>
     ${r.count
    ? `<textarea class="linkcode crashtext" id="mo-crash" rows="12" readonly spellcheck="false">${escapeHtml(r.text)}</textarea>
       <button class="btn" id="mo-copy">Copy</button>`
    : '<p>Nothing has been recorded.</p>'}
     <button class="btn btn-ghost btn-sm" id="mo-no">Close</button>`);
  const copy = card.querySelector('#mo-copy');
  if (copy) {
    copy.onclick = async () => {
      if (await copyText(r.text)) toast('Copied', 'ok');
      else { card.querySelector('#mo-crash').select(); toast('Select the text and copy it', ''); }
    };
  }
  card.querySelector('#mo-no').onclick = closeModal;
}

async function openCrashReports() {
  const r = await renderCrashRow();
  if (r) crashReportModal(r);
}
$('#se-crash').onclick = openCrashReports;

// A toast that holds a button: the ordinary toast, made clickable and given longer to
// be read. The next ordinary toast replaces it like any other.
function actionToast(msg, label, onAct) {
  const t = $('#toast');
  const text = document.createElement('span');
  text.textContent = msg;
  const b = document.createElement('button');
  b.className = 'btn btn-ghost btn-sm';
  b.textContent = label;
  b.onclick = () => { clearTimeout(toastTimer); t.className = 'toast'; onAct(); };
  t.replaceChildren(text, b);
  t.className = 'toast show act';
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (t.className = 'toast'), 12000);
}

// Once per crash with a cause on record (the backend decides, and hands the notice over
// a single time; an end it cannot explain is only recorded). A moment after
// startup, so it does not land on top of whatever the first screen says.
setTimeout(async () => {
  if (CALL_WINDOW) return; // the notice is handed over once: to the main window
  let notice = null;
  try { notice = await invoke('crash_notice'); } catch (_) { return; }
  if (notice) actionToast(notice, 'View report', openCrashReports);
}, 1500);
