# Shared settings for the local end-to-end rig. Sourced, never executed.
#
# E2E_DIR must be SHORT: PipeWire, PulseAudio and D-Bus bind unix sockets under it, and
# a socket path is limited to 107 bytes. A deep directory fails with an unhelpful
# "Failed to connect to PipeWire".
: "${E2E_DIR:=${TMPDIR:-/tmp}/sona-e2e-$(id -u)}"
: "${E2E_DISPLAY:=:77}"
: "${E2E_SCREEN:=1500x900}"
: "${E2E_RELAY_BIND:=127.0.0.1:5072}"
: "${E2E_RELAY_QUIC:=4473}"
E2E_HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
E2E_REPO="$(cd "$E2E_HERE/../../../.." && pwd)"
E2E_AUD="$E2E_DIR/aud"
e2e_die() { echo "local-e2e: $*" >&2; exit 1; }
# Processes are found by their own name (`comm`), never by `pkill -f`: a command-line
# pattern also matches the shell that is running the kill.
e2e_pids() { ps -eo pid=,comm= | awk -v c="$1" '$2==c{print $1}'; }
