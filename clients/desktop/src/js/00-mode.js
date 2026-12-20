// Loaded in <head>, before anything is drawn: a call's own window (`call-<n>`, see
// 91-callwin.js) shows the call and nothing else, so the page is marked before its first
// paint — never a flash of the loading screen, the chats or the lock screen in it.
(() => {
  try {
    const w = window.__TAURI__ && window.__TAURI__.window;
    if (w && /^call-[1-9][0-9]*$/.test(w.getCurrentWindow().label)) {
      document.documentElement.classList.add('callwin');
    }
  } catch (_) { /* no window API: the main window, or no shell at all */ }
})();
