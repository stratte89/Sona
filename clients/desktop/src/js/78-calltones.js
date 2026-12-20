// ═══════════════════════════════════════════════════════════════════════════════
// Call tones: outgoing ringback, incoming ringtone, end-of-call beep.
// Split out of 80-calls.js, which drives them from the call overlay's state.
// ═══════════════════════════════════════════════════════════════════════════════
// ── Call progress tones: outgoing ringback + end-of-call beep ────────────────────
// Android plays them natively on the voice-call stream (webview audio is silent in
// MODE_IN_COMMUNICATION); the desktop webview synthesizes the same tones with WebAudio.
let ringbackOn = false;
let toneCtx = null, ringbackTimer = null, ringNodes = null;
function toneBeep(freq, at, dur, gain = 0.12) {
  const o = toneCtx.createOscillator(), g = toneCtx.createGain();
  o.frequency.value = freq;
  g.gain.setValueAtTime(0, at);
  g.gain.linearRampToValueAtTime(gain, at + 0.02);
  g.gain.setValueAtTime(gain, at + dur - 0.03);
  g.gain.linearRampToValueAtTime(0, at + dur);
  o.connect(g).connect(toneCtx.destination);
  o.start(at); o.stop(at + dur + 0.01);
  return g;
}
function startRingback() {
  if (CALL_WINDOW) return; // the main window plays the call's tones, never both
  if (ringbackOn) return;
  ringbackOn = true;
  if (IS_ANDROID) { invoke('call_tone', { kind: 'ringback' }).catch(() => {}); return; }
  try {
    toneCtx = toneCtx || new AudioContext();
    // ETSI ringback: 425 Hz, 1 s on / 4 s off.
    const cycle = () => { ringNodes = toneBeep(425, toneCtx.currentTime + 0.05, 1.0); };
    cycle();
    ringbackTimer = setInterval(cycle, 5000);
  } catch (_) {}
}
function stopRingback() {
  if (!ringbackOn) return;
  ringbackOn = false;
  if (IS_ANDROID) { invoke('call_tone', { kind: 'stop' }).catch(() => {}); return; }
  clearInterval(ringbackTimer); ringbackTimer = null;
  if (ringNodes) { try { ringNodes.disconnect(); } catch (_) {} ringNodes = null; }
}
function endBeep() {
  if (CALL_WINDOW) return; // the main window plays the call's tones, never both
  stopRingback();
  stopIncomingRing();
  if (IS_ANDROID) { invoke('call_tone', { kind: 'end' }).catch(() => {}); return; }
  try {
    toneCtx = toneCtx || new AudioContext();
    const t = toneCtx.currentTime + 0.02;
    toneBeep(425, t, 0.14); toneBeep(425, t + 0.22, 0.14);
  } catch (_) {}
}
// Incoming ring. Android asks the backend, which plays the system ringtone — and
// refuses when a native ring is already sounding (opened from the ring notification),
// so the two never overlap. Desktop has no system ringtone to borrow: the OS
// notification makes one short sound and is done, which is not a ring anyone crosses a
// room for. So the webview synthesizes one and plays it for as long as the call is
// ringing — focused, in the background or hidden to the tray alike.
let inRingOn = false, inRingTimer = null, inRingNodes = null;
// One struck note: fast attack, long decay, a quiet octave partial on top so it reads
// as a bell rather than a test tone.
function ringNote(freq, at, dur, gain) {
  const g = toneCtx.createGain();
  g.gain.setValueAtTime(0, at);
  g.gain.linearRampToValueAtTime(gain, at + 0.012);
  g.gain.exponentialRampToValueAtTime(0.0001, at + dur);
  g.connect(toneCtx.destination);
  for (const [mul, type] of [[1, 'sine'], [2, 'triangle']]) {
    const o = toneCtx.createOscillator(), og = toneCtx.createGain();
    o.type = type;
    o.frequency.value = freq * mul;
    og.gain.value = mul === 1 ? 1 : 0.22;
    o.connect(og).connect(g);
    o.start(at); o.stop(at + dur + 0.02);
  }
  return g;
}
// The phrase: a rising arpeggio played twice, then rest. [semitone-free Hz, beat].
const RING_PHRASE = [[659.25, 0], [783.99, 1], [987.77, 2], [1318.5, 3], [987.77, 4.5], [1318.5, 5.5]];
const RING_BEAT = 0.16, RING_CYCLE_MS = 3000;
function startIncomingRing() {
  if (CALL_WINDOW) return; // the main window plays the call's tones, never both
  if (inRingOn) return;
  inRingOn = true;
  if (IS_ANDROID) { invoke('call_tone', { kind: 'ring' }).catch(() => {}); return; }
  try {
    toneCtx = toneCtx || new AudioContext();
    // A context created before any click starts suspended on some webviews.
    if (toneCtx.state === 'suspended') toneCtx.resume().catch(() => {});
    const cycle = () => {
      const t = toneCtx.currentTime + 0.05;
      inRingNodes = [];
      for (const rep of [0, 1.15]) {
        for (const [f, beat] of RING_PHRASE) {
          inRingNodes.push(ringNote(f, t + rep + beat * RING_BEAT, 0.55, 0.16));
        }
      }
    };
    cycle();
    inRingTimer = setInterval(cycle, RING_CYCLE_MS);
  } catch (_) {}
}
function stopIncomingRing() {
  if (!inRingOn) return;
  inRingOn = false;
  if (IS_ANDROID) { invoke('call_tone', { kind: 'stop' }).catch(() => {}); return; }
  clearInterval(inRingTimer); inRingTimer = null;
  (inRingNodes || []).forEach((g) => { try { g.disconnect(); } catch (_) {} });
  inRingNodes = null;
}

