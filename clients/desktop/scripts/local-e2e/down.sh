#!/usr/bin/env bash
# Stop everything up.sh and app.sh started. Accounts created in $E2E_DIR/home-* are kept;
# delete the directory to start from nothing.
set -uo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/env.sh"
for comm in $(ps -eo comm= | grep -E '^sona-[A-Za-z0-9_-]+$' | sort -u); do
  for pid in $(e2e_pids "$comm"); do
    # Only instances this rig launched: their binary lives under $E2E_DIR/bin.
    case "$(readlink -f "/proc/$pid/exe" 2>/dev/null)" in "$E2E_DIR"/bin/*) kill "$pid" 2>/dev/null ;; esac
  done
done
touch "$E2E_DIR/stop"; sleep 2
for pid in $(e2e_pids server); do
  case "$(readlink -f "/proc/$pid/exe" 2>/dev/null)" in "$E2E_REPO"/target/*) kill "$pid" 2>/dev/null ;; esac
done
for pid in $(e2e_pids Xephyr); do
  tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null | grep -q -- " $E2E_DISPLAY " && kill "$pid" 2>/dev/null
done
echo "down"
