#!/usr/bin/env bash
# Bring up everything the test apps need, isolated from the real desktop:
#   * a nested X server (Xephyr) with a window manager — input is synthesized there, so
#     nothing moves the real pointer;
#   * a private, SILENT PipeWire (null sink + null source, hardware monitors off) — the
#     app and its webview get properly clocked audio that reaches no speaker and no mic;
#   * a relay on localhost with in-memory state.
# See README.md for why each piece is the way it is.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/env.sh"
for tool in Xephyr metacity dbus-run-session pipewire wireplumber pipewire-pulse; do
  command -v "$tool" >/dev/null || e2e_die "missing $tool"
done
python3 -c "import Xlib, PIL" 2>/dev/null || e2e_die "need python3-xlib and python3-pil (xt.py)"
RELAY="$E2E_REPO/target/debug/server"
[ -x "$RELAY" ] || e2e_die "build the relay first: (cd $E2E_REPO && cargo build -p server)"
[ "${#E2E_DIR}" -le 40 ] || e2e_die "E2E_DIR is too long for unix socket paths: $E2E_DIR"
mkdir -p "$E2E_DIR" "$E2E_AUD/run" "$E2E_AUD/home" \
  "$E2E_AUD/cfg/pipewire/pipewire.conf.d" "$E2E_AUD/cfg/wireplumber/main.lua.d" \
  "$E2E_AUD/cfg/wireplumber/bluetooth.lua.d"
chmod 700 "$E2E_AUD/run"
rm -f "$E2E_DIR/stop"

# A session bus that activates nothing: no keyring, no portals, no notification daemon
# from the real desktop can be reached through it.
cat > "$E2E_DIR/dbus.conf" <<'CONF'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <keep_umask/>
  <listen>unix:tmpdir=/tmp</listen>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
CONF

# ── display ──
if ! DISPLAY="$E2E_DISPLAY" xwininfo -root >/dev/null 2>&1; then
  setsid nohup Xephyr "$E2E_DISPLAY" -screen "$E2E_SCREEN" -ac -noreset \
    -title "sona local-e2e (automated)" >"$E2E_DIR/xephyr.log" 2>&1 &
  for _ in $(seq 20); do DISPLAY="$E2E_DISPLAY" xwininfo -root >/dev/null 2>&1 && break; sleep 0.3; done
fi
cat > "$E2E_DIR/session.sh" <<SESSION
#!/bin/bash
export DISPLAY=$E2E_DISPLAY; unset WAYLAND_DISPLAY
metacity --replace >"$E2E_DIR/wm.log" 2>&1 &
echo "\$DBUS_SESSION_BUS_ADDRESS" >"$E2E_DIR/bus.addr"
while [ ! -f "$E2E_DIR/stop" ]; do sleep 1; done
SESSION
chmod +x "$E2E_DIR/session.sh"
setsid nohup dbus-run-session --config-file="$E2E_DIR/dbus.conf" -- "$E2E_DIR/session.sh" \
  >"$E2E_DIR/session.log" 2>&1 &

# ── audio ──
cat > "$E2E_AUD/cfg/pipewire/pipewire.conf.d/10-null.conf" <<'CONF'
context.objects = [
    { factory = adapter
        args = { factory.name = support.null-audio-sink node.name = "sona-test-sink"
                 media.class = Audio/Sink audio.position = [ FL FR ]
                 priority.session = 3000 priority.driver = 3000 } }
    { factory = adapter
        args = { factory.name = support.null-audio-sink node.name = "sona-test-source"
                 media.class = Audio/Source/Virtual audio.position = [ FL FR ]
                 priority.session = 3000 priority.driver = 3000 } }
]
CONF
# "51-": must sort BEFORE the stock 90-enable-all.lua, which is what reads these flags.
cat > "$E2E_AUD/cfg/wireplumber/main.lua.d/51-no-hardware.lua" <<'CONF'
alsa_monitor.enabled = false
v4l2_monitor.enabled = false
libcamera_monitor.enabled = false
CONF
echo 'bluez_monitor.enabled = false' > "$E2E_AUD/cfg/wireplumber/bluetooth.lua.d/51-no-hardware.lua"
cat > "$E2E_AUD/start.sh" <<AUDIO
#!/bin/bash
export HOME=$E2E_AUD/home XDG_RUNTIME_DIR=$E2E_AUD/run XDG_CONFIG_HOME=$E2E_AUD/cfg \
       XDG_STATE_HOME=$E2E_AUD/home/.state XDG_DATA_HOME=$E2E_AUD/home/.data
pipewire >"$E2E_AUD/pipewire.log" 2>&1 & sleep 1
wireplumber >"$E2E_AUD/wireplumber.log" 2>&1 & sleep 1
pipewire-pulse >"$E2E_AUD/pulse.log" 2>&1 &
while [ ! -f "$E2E_DIR/stop" ]; do sleep 1; done
kill %1 %2 %3 2>/dev/null
AUDIO
chmod +x "$E2E_AUD/start.sh"
env -i PATH="$PATH" LANG=C.UTF-8 setsid nohup dbus-run-session \
  --config-file="$E2E_DIR/dbus.conf" -- "$E2E_AUD/start.sh" >"$E2E_AUD/session.log" 2>&1 &

# The apps' ALSA: only `default`, which is the private PipeWire. Without this an app that
# enumerates devices (cpal's ALSA host lists every card) opens the real sound card's PCMs
# while probing them; with it, no `hw:`/`plughw:`/`front:` name exists to open.
cat > "$E2E_DIR/alsa.conf" <<'CONF'
pcm.!default { type pipewire playback_node "-1" capture_node "-1" }
ctl.!default { type pipewire }
CONF

# ── relay ──
if [ -z "$(e2e_pids server)" ]; then
  BIND="$E2E_RELAY_BIND" QUIC_PORT="$E2E_RELAY_QUIC" setsid nohup "$RELAY" >"$E2E_DIR/relay.log" 2>&1 &
fi
# Read the node list into a variable before searching it: under `pipefail`, `grep -q`
# closing the pipe early would fail the pipeline even when it found what it wanted.
nodes=""
for _ in $(seq 20); do
  nodes="$(XDG_RUNTIME_DIR="$E2E_AUD/run" pw-cli ls Node 2>/dev/null || true)"
  case "$nodes" in *sona-test-source*) break ;; esac
  sleep 0.5
done
case "$nodes" in
  *sona-test-sink*) ;;
  *) e2e_die "the private PipeWire did not come up (see $E2E_AUD/*.log)" ;;
esac
case "$nodes" in
  *alsa_*) e2e_die "the private PipeWire can see real audio hardware — refusing to continue" ;;
esac
echo "up: display $E2E_DISPLAY, relay http://$E2E_RELAY_BIND, state in $E2E_DIR"
echo "pin for the relay: $(grep -o 'pin this in clients: .*' "$E2E_DIR/relay.log" | head -1)"
