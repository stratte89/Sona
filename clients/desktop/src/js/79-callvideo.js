// ═══════════════════════════════════════════════════════════════════════════════
// Call video: the WebGL I420 painter, and when the other person's tracks are on or off.
// Split out of 80-calls.js, which is overlay state and button wiring — this is the
// GPU-side paint path. The tiles it paints into (which exist, where they go, which one
// has the stage) are 86-callstage.js.
// ═══════════════════════════════════════════════════════════════════════════════
// ── WebGL I420 painter ────────────────────────────────────────────────────────────
// Decoded peer frames arrive as raw I420 planes over a Tauri IPC channel; a tiny
// fragment shader does YUV→RGB on the GPU so even 1080p screen shares paint cheaply.
class YuvCanvas {
  constructor(canvas) {
    this.canvas = canvas;
    // A WebGL context is not forever. Any GPU driver reset — Windows TDR, a driver
    // update, an unrelated application hanging the GPU — invalidates every D3D11 device
    // on the machine, and the webview's WebGL context dies with them. That is not
    // hypothetical: it took a call's video to a permanently black tile while the audio
    // carried on, because a lost context keeps accepting draw calls and silently draws
    // nothing. `preventDefault` on the loss event is what makes the browser willing to
    // restore it at all; the restore then rebuilds the program and textures from
    // scratch, and the peer's next frame (20 a second) repaints. Nothing above needs to
    // know it happened.
    canvas.addEventListener('webglcontextlost', (e) => {
      e.preventDefault();
      this.gl = null;
      console.warn('call video: WebGL context lost (GPU reset?) — awaiting restore');
    });
    canvas.addEventListener('webglcontextrestored', () => {
      console.warn('call video: WebGL context restored');
      this._init();
    });
    this._init();
  }

  _init() {
    const canvas = this.canvas;
    const gl = canvas.getContext('webgl', { preserveDrawingBuffer: false });
    this.gl = gl;
    if (!gl) return; // painted never; tile stays black (webgl unavailable)
    // Force a resize on the next paint: after a restore the drawing buffer is new and
    // the cached dimensions would otherwise suppress the viewport setup.
    this.canvas.width = 1;
    this.canvas.height = 1;
    const vs = 'attribute vec2 p;varying vec2 t;void main(){t=vec2((p.x+1.)/2.,(1.-p.y)/2.);gl_Position=vec4(p,0.,1.);}';
    const fs = 'precision mediump float;varying vec2 t;uniform sampler2D y,u,v;' +
      'void main(){float Y=1.1643*(texture2D(y,t).r-0.0625);float U=texture2D(u,t).r-0.5;float V=texture2D(v,t).r-0.5;' +
      'gl_FragColor=vec4(Y+1.5958*V,Y-0.39173*U-0.8129*V,Y+2.017*U,1.);}';
    const sh = (type, src) => {
      const h = gl.createShader(type);
      gl.shaderSource(h, src); gl.compileShader(h);
      return h;
    };
    const prog = gl.createProgram();
    gl.attachShader(prog, sh(gl.VERTEX_SHADER, vs));
    gl.attachShader(prog, sh(gl.FRAGMENT_SHADER, fs));
    gl.linkProgram(prog); gl.useProgram(prog);
    const quad = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, quad);
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
    const loc = gl.getAttribLocation(prog, 'p');
    gl.enableVertexAttribArray(loc);
    gl.vertexAttribPointer(loc, 2, gl.FLOAT, false, 0, 0);
    this.tex = ['y', 'u', 'v'].map((n, i) => {
      const t = gl.createTexture();
      gl.activeTexture(gl.TEXTURE0 + i);
      gl.bindTexture(gl.TEXTURE_2D, t);
      for (const [k, w] of [['TEXTURE_MIN_FILTER', 'LINEAR'], ['TEXTURE_MAG_FILTER', 'LINEAR'],
        ['TEXTURE_WRAP_S', 'CLAMP_TO_EDGE'], ['TEXTURE_WRAP_T', 'CLAMP_TO_EDGE']]) {
        gl.texParameteri(gl.TEXTURE_2D, gl[k], gl[w]);
      }
      gl.uniform1i(gl.getUniformLocation(prog, n), i);
      return t;
    });
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
  }
  paint(w, h, bytes) {
    const gl = this.gl;
    // `isContextLost` as well as the null check: the loss event is delivered on a later
    // task, so between the GPU reset and the handler running there is a window where the
    // context is dead but still looks usable. Uploading three planes of a 1080p frame
    // into it every 50 ms for that window is pure waste.
    if (!gl || gl.isContextLost()) return;
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w; this.canvas.height = h;
      gl.viewport(0, 0, w, h);
      // The picture's aspect may have changed with its size: refit the stage (a tile's
      // box depends on the aspect, not on the size) — see refitStage.
      refitStage();
    }
    const ysz = w * h, csz = ysz >> 2, cw = w >> 1, ch = h >> 1;
    const planes = [[w, h, bytes.subarray(0, ysz)], [cw, ch, bytes.subarray(ysz, ysz + csz)],
      [cw, ch, bytes.subarray(ysz + csz, ysz + 2 * csz)]];
    planes.forEach(([pw, ph, data], i) => {
      gl.activeTexture(gl.TEXTURE0 + i);
      gl.bindTexture(gl.TEXTURE_2D, this.tex[i]);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.LUMINANCE, pw, ph, 0, gl.LUMINANCE, gl.UNSIGNED_BYTE, data);
    });
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
  }
  // Forget the picture. Resizing the canvas is what actually does it — that drops the
  // drawing buffer and reallocates it as transparent black — and it hands a 1080p
  // share's worth of GPU memory back at the same time. `paint` resizes again on the
  // next frame, so nothing else has to know this happened.
  clear() {
    if (!this.gl) return;
    this.canvas.width = 1;
    this.canvas.height = 1;
    this.gl.viewport(0, 0, 1, 1);
  }
  // The stream this painted has ended and its canvas is put aside for the next one (see
  // the pool in 89-groupstage.js): the textures go too, not just the drawing buffer — a
  // 1080p frame's planes are three megabytes of somebody's screen.
  park() {
    this.clear();
    const gl = this.gl;
    if (!gl || gl.isContextLost()) return;
    const one = new Uint8Array(1);
    this.tex.forEach((t, i) => {
      gl.activeTexture(gl.TEXTURE0 + i);
      gl.bindTexture(gl.TEXTURE_2D, t);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.LUMINANCE, 1, 1, 0, gl.LUMINANCE, gl.UNSIGNED_BYTE, one);
    });
  }
}
// track id → YuvCanvas (1 = peer camera, 2 = peer screen, 101/102 = self, 3..16 a group
// member's stream). Filled on first use by `tileFor` (86-callstage.js), which owns the
// canvases these paint into.
const yuvTiles = {};

// Wipe every tile. Hiding one is not enough: a hidden canvas keeps the last frame it
// was given, so the next thing to reveal it shows the *previous* call's picture — which
// is how the peer's shared screen ended up behind the ringing state of the call after
// it. It is also somebody's screen sitting in GPU memory long after they stopped
// sharing it, which is not ours to keep.
function clearTiles() {
  Object.values(yuvTiles).forEach((t) => t.clear());
}

// ── Peer track on/off, across three transports that do not agree on order ──────────
// A track stopping is announced twice: as a `peer_track` app event, and as a zero-sized
// frame on the media channel. Neither is ordered against the frames themselves (see
// onMediaFrame). So "off" is recorded as a timestamp and frames for that track are
// ignored until the peer says it is on again — an explicit `peer_track on` clears it
// immediately, and the window is only a backstop for the case where that is late too.
const OFF_GUARD_MS = 1500;
// How long a visible tile may go without a frame before it is taken down anyway.
//
// Long, and on purpose just behind the backend's own last resort (PEER_TRACK_TIMEOUT in
// client-core's media.rs, 40 s — which arrives here as a `peer_track off` and takes the
// tile down the proper way). A track that is *on* can be silent for a good while with
// nothing wrong: a sender steering by the voice holds its video while a queue drains,
// rests for up to half a minute at a time on a link too small for it, and sends one
// frame every two seconds while it cannot hear back. This used to be 2.5 s, from when
// video came at a fixed rate whatever the link; at that, every one of those designed
// pauses hid the picture, dropped the next second and a half of frames, and told the
// rest of the UI the peer had stopped sharing while the backend still said they had not.
const STALE_TILE_MS = 45000;
// Keyed by channel id: the peer's 1 and 2, and a group member's 3..16 as they come.
const trackOffAt = { 1: 0, 2: 0 };
const lastFrameAt = { 1: 0, 2: 0 };

// A group member's stream, as the media channel numbers it (the shell gives each member's
// stream one of these for the call; 1/2 and 101/102 keep their 1:1 meaning).
const isGroupId = (id) => id >= 3 && id <= 16;

// Take down any tile that has stopped receiving. The off signals remain the fast path —
// this only catches the case where one never arrives.
function reapStaleTiles() {
  // With the call in its own window no frame comes here, and none is missed.
  if (callUi.mode !== 'connected' || callUi.away) return;
  if (callUi.group) groupTick(); // members gone too long to keep waiting for (90)
  for (const track of [1, 2, ...Object.keys(vtileOf).map(Number).filter(isGroupId)]) {
    if (!vtileOf[track].live) continue; // (not tileFor: that would make a painter for nothing)
    const last = lastFrameAt[track] || 0;
    if (!last || Date.now() - last <= STALE_TILE_MS) continue;
    // A group member's silent stream hides but stays theirs: no event will name it again.
    if (isGroupId(track)) groupStreamStale(track);
    else trackWentOff(track);
  }
}
function offGuardActive(track) {
  const t = trackOffAt[track] || 0;
  return t !== 0 && Date.now() - t < OFF_GUARD_MS;
}
// `soon`: from the frame path, which must not lay the stage out itself (see onMediaFrame).
function trackWentOff(track, soon) {
  // A group member's stream goes the way their tile came: see 89-groupstage.js.
  if (isGroupId(track)) { groupMarkerOff(track, soon); return; }
  trackOffAt[track] = Date.now();
  // Announced twice (see above), so the second time is usually a no-op for the stage.
  const changed = setTileLive(vtileOf[track], false);
  // Drop the picture as well as the tile: a hidden canvas keeps its last frame, and that
  // frame is somebody's screen sitting in GPU memory after they stopped sharing it.
  if (yuvTiles[track]) yuvTiles[track].clear();
  // The track is off, so the flags that describe it must say so too.
  //
  // Taking the tile down without this was worse than the bug it fixed: the watchdog hid a
  // stopped share correctly, `peerScr` stayed true because the control message it depends
  // on never arrived, and the share button stayed greyed out for the rest of the call —
  // nobody could share at all (back when only one person could). Whatever evidence is good enough to remove the picture is
  // good enough to update the state behind it.
  if (track === 1) callUi.peerCam = false;
  if (track === 2) callUi.peerScr = false;
  if (changed) {
    if (soon) stageSoon(true);
    else updateVideoStage();
  }
  setCallButtons();
}
function trackCameOn(track) {
  trackOffAt[track] = 0;
  lastFrameAt[track] = Date.now(); // don't reap a track that has only just been announced
}
