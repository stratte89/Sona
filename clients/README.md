# Sona clients

This is a **separate Cargo workspace** from the backend (`../Cargo.toml`), on purpose:
the Android/desktop builds must never try to cross-compile the server's native stack.
The shared crates (`crypto-core`, `kt-log`, `protocol-types`) are pulled in by relative
path.

```
clients/
  Cargo.toml          workspace: members = [client-core]; desktop is detached
  client-core/        headless client SDK — ALL client logic lives here, fully tested
    src/api/            command surface (account, chat, contacts, groups, files, calls, KT)
    src/history/        the E2E state machine: request gate, group epochs, quarantine, timers
    src/multidevice/    linking, rosters, revocation, self-sync
    src/wire/           ChatPayload — everything that travels inside the ratchet
    src/{call,groupcall,media,quicmedia,subscribe,attest,…}.rs
  desktop/            Tauri 2 app (Windows + Linux + Android); thin shell over client-core
    src-tauri/        Rust side (detached package, built with `cargo tauri`):
                        cmd/ (Tauri commands), call/, delivery engine + service,
                        Android bridges (audio, push, keystore, hw attestation)
    src/              web UI (static HTML/JS, no bundler): js/ ordered modules, vendor/
```

## client-core — the part that's tested

`client-core` is UI-agnostic: account lifecycle, KT-verified contact discovery,
sealed-sender messaging, groups, multi-device, calls, and the relay transport
(REST + WebSocket + QUIC media). It has no GUI dependency, so it builds and tests in
any plain-Rust environment.

```sh
cd clients
cargo test -p client-core        # end-to-end tests run the real relay in-process
```

The Tauri shells (`desktop/`) call into `client-core` and contain no security logic.
They have tests of their own — audio, pixel handling, notifications, the hardware
encoder — in their detached workspace:

```sh
cd clients/desktop/src-tauri
cargo test --lib                 # add `-- --ignored` for the tests that need real
                                 # hardware (a GPU encoder, a microphone, a screen)
```

## Building the desktop / Android app (Tauri 2)

The app is **not** built by `cargo build` in this workspace — it needs the platform
webview and the Tauri CLI:

```sh
cargo install tauri-cli --version "^2"
```

### Linux / Windows desktop

Prerequisites:
* Linux: `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, build tools.
* Windows: WebView2 runtime (preinstalled on Win10+), MSVC build tools.

```sh
cd clients/desktop/src-tauri
cargo tauri dev      # run
cargo tauri build    # produce installers
```

### Android

Prerequisites: Android SDK + NDK, a **JDK Gradle actually supports** — use Android
Studio's bundled JBR (21); a bleeding-edge JDK fails with "Unsupported class file major
version" — and the Rust Android targets:

```sh
rustup target add aarch64-linux-android armv7-linux-androideabi i686-linux-android x86_64-linux-android
export ANDROID_HOME=... ; export NDK_HOME=...
cd clients/desktop/src-tauri
cargo tauri android init
cargo tauri android dev     # or: cargo tauri android build
```

Release APKs go through `desktop/scripts/harden-android.sh` (FLAG_SECURE, no backup,
StrongBox keystore, MTE, back-navigation routing — see `../docs/ANDROID_HARDENING.md`).

No iOS target — by design.

## Configuring a client against your relay

1. Run your relay (`cargo run -p server` from the backend workspace). It prints the
   **KT public key** to pin and the **seed** to persist (`KT_SIGNING_KEY`).
2. In the app: set the relay base URL and paste the pinned KT key (confirm it via a
   second channel — see `../docs/KEY_TRANSPARENCY.md`).
3. Create an account (username + password) and start messaging.

## Checking UI in the right engine

The shell is a Tauri webview, and that is **three different browsers**: WebKitGTK on
Linux, WebView2 (Chromium) on Windows, Android WebView (Chromium) on Android. Checking a
change in Chrome checks two of them and misses the one most desktop users run.

```sh
python3 clients/desktop/scripts/wk-screenshot.py clients/desktop/src/index.html out.png 1200 800
```

Renders offscreen in WebKitGTK and writes a PNG. Needs `gir1.2-webkit2-4.1` and
`python3-gi`, which a machine that can build the app already has.

Worth the habit: the call volume slider was a 4 px rail with a gradient fill, verified in
headless Chrome, and shipped. WebKitGTK ignores `height` on a range input and paints the
background across its full natural height, so it arrived as a fat green bar with the knob
floating inside it. The rule that came out of it — **do not style native form controls
and expect them to survive the engine change**; draw the parts you care about and keep
the native input as an invisible hit target, which is what `.volrail` does.

## Diagnostics

The desktop app keeps its own log, because on Windows a release build has no console
(`windows_subsystem = "windows"`) and asking someone to run a redirect incantation failed
twice in the field. It is **off unless asked for** — these lines name devices, sinks and
call state, and nobody should accumulate a file of them without opting in.

```sh
sona --debug            # or: SONA_DEBUG=1 sona
```

That turns on stderr *and* a `sona-diag.log` next to the vault, which a user can be asked
for by name and paste back. Without it, no file is created at all.

The lines worth knowing:

| Line | Says |
|---|---|
| `[media] call playout device: … @ … Hz` | which device the call plays into |
| `[media] share-audio capture source: …` | which device the share captures from — **these two must match**, or there is no echo to find |
| `[media] share-audio echo: locked at N ms, removed X dB (corr …, peak …, reseat aN/bN)` | the echo canceller found the delay and is cancelling |
| `[media] share-audio echo: NOT LOCKED …` | it did not, and the peer may hear themselves |
| `[media] audio frames lost in the last 5 s: …` | a frame path is shedding audio |
| `[media] share-audio: capturing <app> (…)` | sharing chosen apps: this one is now being sent |
| `[media] share-audio: capturing everything except this app …` | Windows 11 system audio, taken without our own playout in it |
| `[media] share-audio: … failed (…) — using the output device and the echo canceller instead` | that did not work on this machine; the old path took over |
| `[call] shared audio 5 s: received N frames, C concealed (L% loss) \| ran dry …, trimmed …, evicted … \| buffered …` | the *peer's* shared audio as it arrived here: loss hidden, and whether its buffer ran dry |

`removed X dB` is reduction of the *whole* captured mix, not ERLE. Most of that mix is the
audio being shared, which is supposed to survive, so it reads far below the real
cancellation — single digits at 35 dB of actual removal is normal. `locked at N ms` with a
high `corr` and `peak`, and `reseat a0/b0`, is the healthy signature.

### Measuring the call audio path locally

Six releases of echo-cancellation work were done by shipping a build to someone else and
reading their log — hours per round, one number per round. Don't. The whole path is
testable on any Linux desktop with a sound server, using production code end to end:

```sh
cd clients/desktop/src-tauri
SONA_AUDIO_LOOPBACK=1 SONA_DEBUG=1 \
  cargo test --release --lib -- --ignored --nocapture echo_loopback
```

**These tests play audible noise through the speakers.** That is why they need
`SONA_AUDIO_LOOPBACK=1` on top of `#[ignore]`: an earlier version ran at a third of full
scale and physically hurt someone wearing headphones. Take them off, and check nothing else
is playing — other audio makes the numbers meaningless.

| Test | Question |
|---|---|
| `echo_loopback_against_the_real_audio_stack` | does the canceller actually cancel? |
| `where_do_the_frames_go` | is any frame path losing audio? (prints every counter) |
| `where_does_each_captured_frame_come_from` | is the capture a faithful, in-order copy of the playout? |
| `measure_the_real_loopback_delay` | how long is the loopback, by clicks? |
| `capture_actually_contains_our_playout` | is our audio in the capture at all, by tone? |
| `microphone_canceller_against_the_real_audio_stack` | does the **microphone's** canceller find and remove the playout on this machine? |

The last three need `SONA_AEC_BYPASS=1` as well — they measure what the canceller is
*handed*, and without the bypass the echo has already been subtracted from it.

**Silently, with no speakers and no microphone.** None of this needs real hardware or
needs to be heard: a private PipeWire with a null sink runs the same production code
against a properly clocked device that reaches nothing. `desktop/scripts/local-e2e/up.sh`
builds one; run the test binary with that instance's `XDG_RUNTIME_DIR` (and a `HOME`
holding a PulseAudio cookie, or the monitor source cannot be opened). For the microphone
test, loop the sink back into the virtual microphone first:

```sh
pw-link sona-test-sink:monitor_FL sona-test-source:input_FL
```

Measured that way on 2026-12-01, and again on 2026-12-02 after the echo changes: the
share canceller locks at 43 ms and removes 47.8 dB, and the microphone's goes from
−37 dB to −77 dB with the canceller switched on. (`measure_the_real_loopback_delay` wants
`SONA_AEC_BYPASS=1`: with the canceller on, the click it listens for is removed.)

A share that lags, rather than echoes, is a different instrument: under `--debug` every
5 s there is a `screen uplink:` line — the rate the link has been shown to carry, how
late the far end says the voice is arriving, the rung and size being sent (`link allows
N, this machine M`: which of the two is holding the size down), and how many frames
were held back. Outbound video always adapts this way; there is no user switch for it.
`SONA_VIDEO_FEEDBACK=off` makes a client behave on the wire like an old
one altogether — for tests; it is read once, at the start of a call. See the media v2
section of [docs/PROTOCOL.md](../docs/PROTOCOL.md).

A share that arrives fine but shows badly is the display path, on the watching side.
Both people in a 1:1 call may share at once, so the call stage is a set of stream tiles
(`js/86-callstage.js`, input in `88-calltiles.js`): the other person's screen and
camera and your own, keyed by who sends them and what they are. One tile has the stage;
the rest are thumbnails in a strip (over the stage's edge on a phone and in fullscreen),
and a click puts one on the stage. Decoded frames reach the webview over one Tauri
channel, and the page acknowledges each after painting it (`call_frame_ack`), at most
two in flight per stream. The page also tells the shell each tile's room in device
pixels and whether it shows the stream as a thumbnail (`call_tile_room`, `thumb`). A
stream it calls a thumbnail is sent at 320, 480 or 640 wide and at most ten frames a
second; the one on the stage gets every frame, at a width the governor raises from 1280
while the page keeps up (never on Android). Only the page's word makes a thumbnail: a
share watched in a narrow window is not one, however small its tile. Your own previews
are sized by their tile (160–1280 wide, at most 480 on Android), ten a second. Under
`--debug`:

| Line | Says |
|---|---|
| `[video] peer screen: in a small tile — sent at N px wide, ten frames a second` | the page made that stream a thumbnail |
| `[video] peer screen: shown large again — every frame, at the governed width` | and put it back on the stage |
| `[video] peer …: shown at N px wide …` / `… back to 1280 px from N …` | the governor raised or lowered the stream on the stage |
| `[video] the page has taken no frame for two write-offs running: …` | the page is gone or its channel is stuck: one small frame a second per stream until it takes one |
| `[video] the page has stopped taking frames while they keep coming: asking it to rebind …` | the shell asked the page for a fresh channel (`media_rebind`) |

The controller's own promises are checked against a link model, with the voice in the
queue, on some nine thousand simulated five-minute calls (`cargo test --release -p
client-core --lib media::uplink`, about five minutes; a debug build runs a
cross-section). The tables those gates were set from are ignored tests in
`media/uplink/tests/events.rs` (`survey_*`): run them on both sides of a change.

Every kind of bad link, at full screen size, against the real engine:

```sh
cd clients
cargo test --release -p client-core --test share_uplink -- --ignored --nocapture matrix
MATRIX=quic-up250k MATRIX_VERBOSE=1 cargo test --release -p client-core \
  --test share_uplink -- --ignored --nocapture matrix      # one row, with the engine's account
```

`MATRIX_PAGE=file` supplies a real screen to share (raw 8-bit luma, 1920 wide, at least
4320 rows); `encoder_sizes` and `encoder_quality` in the same file say what the encoder
makes of it at each rung.

See [docs/CALL_AUDIO.md](../docs/CALL_AUDIO.md) for how the path fits together and the
traps that have already cost releases.
