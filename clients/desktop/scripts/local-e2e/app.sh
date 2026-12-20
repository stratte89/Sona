#!/usr/bin/env bash
# Run one app instance, fully isolated: its own HOME (so its own vault and history), its
# own runtime dir and session bus, the nested display, the silent audio stack.
#
#   app.sh <name> <binary> [VAR=value ...]
#
# <name> picks the instance's home, so the same name reopens the same account. The binary
# is copied to sona-<name> first: instances are told apart, placed and stopped by process
# name, so two of them must not share one.
#
# A slow or fast clock: build libfaketime (or `apt-get download libfaketime` and unpack
# it) and pass, for a device 30 s behind,
#   LD_PRELOAD=/path/libfaketimeMT.so.1 FAKETIME=-30s DONT_FAKE_MONOTONIC=1
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/env.sh"
[ $# -ge 2 ] || e2e_die "usage: app.sh <name> <binary> [VAR=value ...]"
NAME="$1"; BIN="$(readlink -f "$2")"; shift 2
[ -x "$BIN" ] || e2e_die "no such binary: $BIN"
[ -f "$E2E_DIR/bus.addr" ] && [ -f "$E2E_DIR/alsa.conf" ] || e2e_die "run up.sh first"
H="$E2E_DIR/home-$NAME"; R="$E2E_DIR/run-$NAME"; COMM="sona-$NAME"
mkdir -p "$H" "$R" "$E2E_DIR/bin"; chmod 700 "$R"
for pid in $(e2e_pids "$COMM"); do kill "$pid" 2>/dev/null || true; done; sleep 1
cp "$BIN" "$E2E_DIR/bin/$COMM"
cd "$H"
env -i PATH="$PATH" LANG=C.UTF-8 HOME="$H" XDG_RUNTIME_DIR="$R" DISPLAY="$E2E_DISPLAY" \
    XDG_DATA_HOME="$H/.local/share" XDG_CONFIG_HOME="$H/.config" XDG_CACHE_HOME="$H/.cache" \
    WEBKIT_DISABLE_DMABUF_RENDERER=1 \
    PIPEWIRE_RUNTIME_DIR="$E2E_AUD/run" PULSE_SERVER="unix:$E2E_AUD/run/pulse/native" \
    ALSA_CONFIG_PATH="$E2E_DIR/alsa.conf" "$@" \
    setsid nohup dbus-run-session --config-file="$E2E_DIR/dbus.conf" -- \
    "$E2E_DIR/bin/$COMM" --debug >"$H/app.log" 2>&1 &
echo "started $COMM — log: $H/app.log"
