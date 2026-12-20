// ── GIFs: search through the relay's privacy proxy (the GIF provider never sees this
//    client's IP — not for search, not for previews, not for the send). ─────────────
let gifOk = false; // relay capability; probed at unlock, re-probed until it succeeds
let gifProbing = false;
// The probe is one HTTP GET. On Android a quick unlock (PIN/fingerprint/auto) lands
// here milliseconds after process start, before the network stack is ready — a single
// failed probe must not hide the GIF button for the whole session, so retry with
// backoff and re-probe on thread open until the capability is confirmed.
async function probeGif() {
  if (gifOk || gifProbing) return;
  gifProbing = true;
  try {
    for (let i = 0; i < 4 && !gifOk; i++) {
      if (i) await new Promise((r) => setTimeout(r, 2000 * i));
      try { gifOk = await invoke('gif_available'); } catch (_) { gifOk = false; }
    }
  } finally { gifProbing = false; }
  // The GIF surface is a tab inside the composer's emoji/GIF panel — a probe that
  // lands while the panel is already open reveals the tab in place.
  if (gifOk && cmpPanelOpen()) $('#cpt-gif').hidden = false;
}
$('#th-file').onchange = () => {
  const files = [...$('#th-file').files];
  $('#th-file').value = '';
  if (files.length && cur.username) enqueueFiles(files);
};

// ── Drag-and-drop a file onto the window → attachment queue ─────────────────────
//
// On desktop the SHELL takes the drop, not the page (Tauri's native drag-and-drop,
// which is the window default — `dragDropEnabled` must stay unset in tauri.conf.json).
// The page cannot do it: WebKitGTK, the Linux webview, hands a page a dragged file as
// a `text/uri-list` and never as `Files`, with `dataTransfer.files` empty even on
// `drop` — so an HTML5 drop zone never fires there, and the webview's own default for
// a dropped file is to *load it*, which replaced the whole app with the picture (or
// pasted the path into the composer). The native handler is given real paths by the
// toolkit before the webview is involved, tells us with `tauri://drag-*` events, and
// the file is then read by the backend (`dropped_file`, which only ever reads a path
// the toolkit reported for that drop). Same path on Windows and Linux.
//
// The files join the same queue the picker and paste feed: any type, 10 MB each.
const DROP_IMG_MIME = {
  png: 'image/png', jpg: 'image/jpeg', jpeg: 'image/jpeg', gif: 'image/gif',
  webp: 'image/webp', avif: 'image/avif', bmp: 'image/bmp',
};
function b64ToBytes(b64) {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}
(() => {
  const overlay = $('#th-drop');
  const hideDrop = () => { overlay.hidden = true; };
  // A conversation is open and it is the screen being looked at (not Settings, not
  // the lock screen — locking clears `cur`).
  const threadOpen = () => current === 'thread' && !!cur.peer;
  const canAttach = () => threadOpen() && !cur.keyChanged && !cur.left;
  // The native handler reports whatever the drag's URI list held, so a dragged link
  // or an image dragged from inside the page arrives here too. Only an absolute local
  // path is a file: /unix/path, C:\windows\path, \\server\share.
  const isFilePath = (p) => typeof p === 'string'
    && (p.startsWith('/') || /^[A-Za-z]:[\\/]/.test(p) || p.startsWith('\\\\'));
  const isWebLink = (p) => typeof p === 'string' && /^https?:\/\/\S+$/i.test(p);
  const baseName = (p) => p.replace(/[\\/]+$/, '').split(/[\\/]/).pop() || 'file';

  async function attachDropped(paths) {
    if (!threadOpen()) {
      // Signed in but no chat open: say where it goes. Anywhere else (locked,
      // onboarding) a drop is simply not for us.
      if (ORDER.indexOf(current) >= ORDER.indexOf('chats')) toast('Open a chat first, then drop the file on it');
      return;
    }
    if (cur.keyChanged) { toast('Verify the new key first', 'err'); return; }
    if (cur.left) { toast("You're no longer in this group", 'err'); return; }
    const into = draftKey();
    const files = [];
    for (const p of paths) {
      try {
        const f = await invoke('dropped_file', { path: p });
        const ext = ((/\.([A-Za-z0-9]+)$/.exec(f.name) || [])[1] || '').toLowerCase();
        files.push(new File([b64ToBytes(f.data_b64)], f.name, { type: DROP_IMG_MIME[ext] || '' }));
      } catch (e) {
        toast(`Can't attach "${baseName(p)}": ${say(e)}`, 'err');
      }
    }
    // The reads were async — only queue into the conversation they were dropped on.
    if (files.length && threadOpen() && draftKey() === into) enqueueFiles(files);
  }

  listen('tauri://drag-enter', (ev) => {
    if (((ev.payload && ev.payload.paths) || []).some(isFilePath) && canAttach()) overlay.hidden = false;
  });
  listen('tauri://drag-leave', hideDrop);
  listen('tauri://drag-drop', (ev) => {
    hideDrop();
    const dropped = (ev.payload && ev.payload.paths) || [];
    const paths = dropped.filter(isFilePath);
    if (paths.length) { attachDropped(paths); return; }
    // A link dragged in from a browser: the native handler swallowed the drop, so put
    // the address where the webview would have — in the message being written.
    const links = dropped.filter(isWebLink);
    if (links.length && canAttach()) {
      const inp = $('#th-input');
      const lead = inp.value && !/\s$/.test(inp.value.slice(0, inp.selectionStart ?? inp.value.length)) ? ' ' : '';
      insertAtCaret(inp, lead + links.join(' '));
      inp.focus();
    }
  });

  // Webviews that DO give the page real File objects (Android, or any shell running
  // without the native handler) take the ordinary HTML5 route. On desktop these never
  // fire for a file — the native handler has the drop — and a drag that carries no
  // `Files` is deliberately left alone: cancelling it would tell the toolkit the
  // window refuses the drop, and the native handler would then never be given it.
  const hasFiles = (e) => [...((e.dataTransfer && e.dataTransfer.types) || [])].includes('Files');
  window.addEventListener('dragover', (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault();
    e.dataTransfer.dropEffect = canAttach() ? 'copy' : 'none';
    if (canAttach()) overlay.hidden = false;
  });
  window.addEventListener('dragleave', (e) => {
    if (hasFiles(e) && !e.relatedTarget) hideDrop(); // left the window, not just an element
  });
  window.addEventListener('drop', (e) => {
    if (!hasFiles(e)) return;
    e.preventDefault(); hideDrop();
    if (!canAttach()) return;
    const files = [...((e.dataTransfer && e.dataTransfer.files) || [])];
    if (files.length) enqueueFiles(files);
  });
  window.addEventListener('dragend', hideDrop);
})();

// Paste an image (or any file) from the clipboard → enqueue. This is also how
// keyboard GIF/sticker insertion arrives on Android: Chromium translates the IME's
// commitContent into a paste event carrying the image as a clipboard file.
//
// Two extraction paths, because webviews genuinely differ: Chromium delivers the
// image in the paste event itself (files/items); WebKitGTK (the Linux desktop
// webview) fires the paste event with NO file payload for images — there the async
// clipboard API works, and we're inside the paste gesture it requires.
function filesFromClipboardEvent(e) {
  const out = [...(e.clipboardData?.files || [])];
  if (!out.length) {
    for (const it of e.clipboardData?.items || []) {
      if (it.kind === 'file') {
        const f = it.getAsFile();
        if (f) out.push(f);
      }
    }
  }
  return out;
}
async function readClipboardImages() {
  try {
    const items = await navigator.clipboard.read();
    const out = [];
    for (const item of items) {
      const type = (item.types || []).find((t) => t.startsWith('image/'));
      if (!type) continue;
      const blob = await item.getType(type);
      const ext = type.split('/')[1].replace('+xml', '');
      out.push(new File([blob], `pasted.${ext}`, { type }));
    }
    return out;
  } catch (_) {
    return []; // unsupported or denied: the sync path already had its chance
  }
}
function acceptPastedFiles(files) {
  if (cur.keyChanged) { toast('Verify the new key first', 'err'); return; }
  if (cur.left) { toast("You're no longer in this group", 'err'); return; }
  enqueueFiles(files);
}
// Android tier-3: the WebView never exposes clipboard images to JS in a textarea
// (empty paste events, clipboard.read() denied), so ask the native side to read the
// system clipboard directly. Runs only from an explicit paste gesture.
async function nativeClipboardImage() {
  if (!IS_ANDROID) return [];
  try {
    const r = await invoke('clipboard_image');
    if (!r || !r.b64) return [];
    return [new File([b64ToBytes(r.b64)], r.name || 'pasted.png', { type: r.mime || 'image/png' })];
  } catch (_) { return []; }
}
function handleClipboardPaste(e) {
  if (!cur.peer) return; // no thread open
  const files = filesFromClipboardEvent(e);
  if (files.length) {
    e.preventDefault();
    acceptPastedFiles(files);
    return;
  }
  // Nothing in the event: async fallbacks. No preventDefault — if the clipboard
  // turns out to be plain text, the default paste must still land.
  (async () => {
    let imgs = await readClipboardImages();
    if (!imgs.length) imgs = await nativeClipboardImage();
    if (!imgs.length) return;
    acceptPastedFiles(imgs);
    // Pasting an image-only clip can leave its content:// URI as text in the
    // composer (the paste menu coerces) — wipe that residue, keep real text.
    const inp = $('#th-input');
    if (/^content:\/\/\S*$/.test(inp.value.trim())) {
      inp.value = '';
      inp.style.height = 'auto';
    }
  })();
}
$('#th-input').addEventListener('paste', handleClipboardPaste);
// Desktop muscle memory: Ctrl+V with the thread (not the composer) focused still
// pastes the screenshot. Skip when the composer already handled it, and never steal
// pastes from other text fields (search, settings inputs…).
document.addEventListener('paste', (e) => {
  const t = e.target;
  if (t === $('#th-input') || (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA'))) return;
  const thread = document.querySelector('.screen[data-screen="thread"]');
  if (!thread || !thread.classList.contains('is-active')) return;
  handleClipboardPaste(e);
});

// ── Outgoing typing indicator (B): throttle to ~1 send / 4s while typing, plus an
// explicit stop on send/idle. Backend drops it entirely when the privacy toggle is off.
let typingSentAt = 0;
let typingStopTimer = null;
function sendTypingSignal(typing) {
  const peer = cur.peer, username = cur.username, kind = cur.kind;
  if (!peer || peer === NOTE_PEER) return; // notes have no audience
  if (kind === 'group') invoke('set_group_typing', { groupId: peer, typing }).catch(() => {});
  else invoke('set_typing', { username, peer, typing }).catch(() => {});
}
function onComposerActivity() {
  const now = Date.now();
  if (now - typingSentAt > 4000) { typingSentAt = now; sendTypingSignal(true); }
  clearTimeout(typingStopTimer);
  typingStopTimer = setTimeout(stopTyping, 5000);
}
function stopTyping() {
  clearTimeout(typingStopTimer);
  if (typingSentAt) { typingSentAt = 0; sendTypingSignal(false); }
}

// Composer.
const input = $('#th-input');
input.addEventListener('input', () => {
  input.style.height = 'auto'; input.style.height = Math.min(input.scrollHeight, 120) + 'px';
  if (input.value.trim()) onComposerActivity(); else stopTyping();
});
input.addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); $('#th-form').requestSubmit(); }
});
$('#th-form').onsubmit = async (e) => {
  e.preventDefault();
  const text = input.value.trim();
  if (!text && !attachQueue.length) return;
  // Attachments queued? Send them (with this text as caption) instead of a plain message.
  if (attachQueue.length) { input.value = ''; input.style.height = 'auto'; stopTyping(); return sendQueue(text); }
  if (!text) return;
  input.value = ''; input.style.height = 'auto';
  updateCmp(); // programmatic clear fires no input event — reset to the idle chrome
  stopTyping();
  const rt = replyTo;
  clearReply();
  await sendTextMessage(text, rt);
};

// Sends still on their way: a relay that asks us to wait can hold one for a minute, and
// every arrival repaints the thread. Their "sending" bubbles are kept here (by origin chat)
// and put back after each repaint, like the failed ones — a repaint never eats them.
const pendingSends = new Map(); // draft key -> Set of bubble elements
function notePendingSend(key, el) {
  if (!key) return;
  if (!pendingSends.has(key)) pendingSends.set(key, new Set());
  pendingSends.get(key).add(el);
}
function dropPendingSend(key, el, keepUntilRepaint) {
  const set = pendingSends.get(key);
  if (set) {
    set.delete(el);
    if (!set.size) pendingSends.delete(key);
  }
  // Sent: the repaint that follows replaces the bubble in one step (no blink).
  if (!keepUntilRepaint) el.remove();
}
function renderPendingSends(box) {
  for (const el of pendingSends.get(draftKey()) || []) box.appendChild(el);
}

// The text send itself (composer submit + failed-bubble Retry share it). On failure the
// message is parked as a red Retry/Discard bubble — a repaint can never eat it.
async function sendTextMessage(text, rt) {
  const peer = cur.peer;
  const sentFromKey = draftKey(); // failed entries file under the ORIGIN chat, not wherever the user is later
  const box = $('#th-thread');
  if (peer === NOTE_PEER) {
    // Note-to-self: the local record IS the send — failure here is a real bug, not
    // an offline relay, so no optimistic bubble theater.
    try {
      await invoke('send_note', { text, replyTo: rt || null });
      await renderThread(NOTE_PEER);
      loadChats();
    } catch (err) { toast('Note failed: ' + say(err), 'err'); }
    return;
  }
  if (cur.kind === 'group') {
    const optimistic = document.createElement('div');
    optimistic.className = 'bubble out';
    optimistic.innerHTML = `${escapeHtml(text)}<span class="t">${hhmm(Math.floor(Date.now() / 1000))}<i class="tick spin"></i></span>`;
    box.appendChild(optimistic);
    box.scrollTop = box.scrollHeight;
    notePendingSend(sentFromKey, optimistic);
    try {
      await invoke('send_group_msg', { groupId: peer, text, replyTo: rt || null });
      dropPendingSend(sentFromKey, optimistic, true);
      if (cur.peer === peer) await renderGroupThread(peer);
      optimistic.remove();
      loadChats();
    } catch (err) {
      dropPendingSend(sentFromKey, optimistic);
      noteFailedSend({ kind: 'text', text, replyTo: rt || null }, sentFromKey);
      if (cur.peer === peer) await renderGroupThread(peer);
      toast('Send failed: ' + say(err), 'err');
    }
    return;
  }
  // Optimistic: show the message immediately with a "sending" spinner — no frozen wait.
  const optimistic = bubble({
    direction: 'outgoing', body: text, sent_at: Math.floor(Date.now() / 1000),
    delete_at: cur.timer ? Math.floor(Date.now() / 1000) + cur.timer : undefined,
  }, true);
  box.appendChild(optimistic);
  box.scrollTop = box.scrollHeight;
  notePendingSend(sentFromKey, optimistic);
  try {
    await invoke('send', { username: cur.username, text, replyTo: rt });
    dropPendingSend(sentFromKey, optimistic, true);
    if (cur.peer === peer) await renderThread(peer); // replace optimistic with persisted (✓ sent)
    optimistic.remove();
    loadChats();
  } catch (err) {
    dropPendingSend(sentFromKey, optimistic);
    if (say(err) === 'KEY_CHANGED') { input.value = text; return openThread(cur.username, cur.peer); }
    noteFailedSend({ kind: 'text', text, replyTo: rt || null }, sentFromKey);
    if (cur.peer === peer) await renderThread(peer);
    toast('Send failed: ' + say(err), 'err');
  }
}

