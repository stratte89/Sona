# Local end-to-end rig

Runs the **real desktop binary** — one instance or several, each its own account — against
a relay on localhost, on a display nobody is looking at, with synthesized input. It exists
because two fixes in a row were written from how a webview *ought* to behave and shipped
broken, and both were settled in minutes once the actual app could be poked:

* **Drag-and-drop.** A probe page in WebKitGTK showed a dragged file arrives as
  `text/uri-list` with `dataTransfer.files` empty, so no HTML5 drop zone can work on Linux.
* **Calls that would not ring / never connected.** Two instances, one started with its
  clock 30 s slow, reproduced the report exactly on the old build and connected on the new.

Linux/X11 only. Nothing here touches the real desktop session: its pointer, its keyring,
its notifications, its sound card or its Sona profile.

## Use

```sh
(cd ../../../.. && cargo build -p server)          # the relay, once
export E2E_DIR=/tmp/sona-e2e                       # keep it SHORT (see below)
./up.sh                                            # display :77, silent audio, relay
./app.sh a ../../src-tauri/target/release/sona-desktop
./app.sh b ../../src-tauri/target/release/sona-desktop
./xt.py shot /tmp/shot.png                         # look
./xt.py click 367 479; ./xt.py type 'Some-Password-123!'; ./xt.py key Return
./xt.py drag 247 155 1000 300                      # press, glide, release
tail -f "$E2E_DIR/home-a/app.log"                  # every `diag!` line (--debug is on)
./down.sh
```

The binary has to serve its own page: build it with `cargo tauri build`, or
`cargo build --release --features tauri/custom-protocol`. First run of an instance shows
onboarding; point it at `127.0.0.1:5072`. Accounts live in `$E2E_DIR/home-<name>` and
survive `down.sh`.

`xt.py tree` lists windows with their geometry; `wmctrl -i -r <id> -e 0,x,y,w,h`
(`DISPLAY=:77`) arranges them. Coordinates are read off a screenshot.

**A device with the wrong time.** Pass libfaketime through `app.sh`:

```sh
./app.sh b <binary> LD_PRELOAD=/path/libfaketimeMT.so.1 FAKETIME=-30s DONT_FAKE_MONOTONIC=1
```

No root needed for the library: `apt-get download libfaketime && dpkg-deb -x *.deb dir`.

**Driving the page without coordinates.** WebKitGTK's remote inspector works on release
builds: start the instance with `WEBKIT_INSPECTOR_HTTP_SERVER=127.0.0.1:<port>` (an extra
`VAR=value` to `app.sh`) and `./wi.py <port> '<js>'` evaluates in the page and prints the
result (promises awaited) — DOM state, `__TAURI_INTERNALS__.invoke('call_status')`, a
button's `click()`. One port per instance.

**Three or more instances against one relay.** Every instance reaches the relay from
127.0.0.1 and, without the production proxy's `X-Real-IP`, all of them share the relay's
one "unknown" rate-limit bucket: five instances warming rosters together get 429 on the
KT reads (60/min). Give each instance's shaper its own `--real-ip 10.0.0.N`.

**A drag source.** Any file manager started on the nested display works
(`DISPLAY=:77 DBUS_SESSION_BUS_ADDRESS="$(cat $E2E_DIR/bus.addr)" nemo --no-desktop <dir>`).
It must be on the rig's bus, not the session's — a file manager is single-instance, and on
the real bus the request is forwarded to the one already running on the real desktop.

## Why each piece is the way it is

Every line of this was a failure first.

* **`E2E_DIR` must be short.** PipeWire and PulseAudio bind unix sockets under it and a
  socket path stops at 107 bytes. Too long reads as "Failed to connect to PipeWire".
* **A private PipeWire, not a dummy ALSA device.** `pcm.!default { type null }` looks like
  the obvious silent device and has no clock: writes return at once, the call engine reads
  thousands of frames a second, and the webview — whose ringtone goes through the same
  device — spins a core and stops painting the moment a call starts. The null *sink* is
  timer-driven and behaves like hardware.
* **Hardware monitors off, and checked.** WirePlumber would otherwise enumerate the real
  sound card and camera. The override must sort before the stock `90-enable-all.lua`
  (hence `51-`), and `up.sh` refuses to continue if the private instance can see an
  `alsa_` node.
* **ALSA that knows one device.** The app's call audio is cpal's ALSA host, whose
  `default` is the PipeWire plugin — the private instance here. But the same host
  enumerates every card for the device picker, opening each PCM to probe it. `up.sh`
  writes an `alsa.conf` defining only `default`, and `app.sh` points `ALSA_CONFIG_PATH`
  at it: no `hw:` name exists in the process to open.
* **A bus that activates nothing.** With service activation, the keyring and portal
  daemons the app asks for would be started against the real profile. Without a keyring
  the app runs with no device key — the vault is not device-bound and the call-control
  (capsule) layer is off; the encrypted call path is what gets exercised.
* **Instances are named, and killed by name.** `pkill -f pattern` matches the shell
  running it. Processes are found by `comm`, and `down.sh` only signals what was launched
  from `$E2E_DIR/bin`.
* **`env -i`.** An instance inherits nothing: not `XDG_RUNTIME_DIR` (the real keyring and
  audio sockets live there), not `DBUS_SESSION_BUS_ADDRESS`, not `HOME`.

## What it cannot tell you

Windows and Android. For those it narrows the question — a shell-agnostic fault (protocol,
timing, state) reproduces here; a toolkit one does not.
