#!/usr/bin/env bash
# Boots the Windows 10 guest with dockur/windows, waits for the payload to report, and
# says how it ended. Exits 0 only if the payload ran and exited with 0.
#
# Environment:
#   WORK                     work directory from prepare.sh: storage/ holds the verified
#                            ISO, shared/ (the guest's \\host.lan\Data) holds payload/
#                            and harness/, results/ receives everything for the artifact
#   DOCKUR_IMAGE             pinned dockur/windows image
#   GUEST_RAM, GUEST_CPUS    guest size
#   QEMU_AUDIO               QEMU arguments that give the guest its sound card
#   BOOT_TIMEOUT_MINUTES     container start -> payload started (install + first logon + setup)
#   PAYLOAD_TIMEOUT_MINUTES  payload started -> payload exit code reported
#
# Outcomes: passed, payload-failed, timed-out, never-up (the guest never reached its
# first logon), harness-failed (it did, but the guest harness could not start the
# payload), guest-died (the VM stopped while the payload ran), guest-hung (the VM still
# runs but the guest has given no sign of life for 12 minutes).
set -Eeuo pipefail

: "${WORK:?}" "${DOCKUR_IMAGE:?}" "${GUEST_RAM:?}" "${GUEST_CPUS:?}" "${QEMU_AUDIO:?}"
: "${BOOT_TIMEOUT_MINUTES:?}" "${PAYLOAD_TIMEOUT_MINUTES:?}"

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
oem=$(cd "$here/../guest" && pwd)
tools="$here/vmtools.py"
name=win10
results="$WORK/results"
out="$WORK/shared/out"
summary=${GITHUB_STEP_SUMMARY:-/dev/null}
mkdir -p "$results"

clock() { printf '%d:%02d' $(($1 / 60)) $(($1 % 60)); }

# --- Start the guest ---------------------------------------------------------------

pull_started=$SECONDS
docker pull --quiet "$DOCKUR_IMAGE" >/dev/null
echo "pulled $DOCKUR_IMAGE in $((SECONDS - pull_started)) s"

# VERSION=10e makes dockur install Windows 10 Enterprise Evaluation unattended, from
# the ISO that fetch.sh left in /storage. /oem becomes C:\OEM in the guest and its
# install.bat runs at the first logon. The QEMU monitor gets a Unix socket in /storage,
# so the host can take a screenshot without going through the guest's port forwarding.
docker run --detach --name "$name" \
  --device /dev/kvm --device /dev/net/tun --cap-add NET_ADMIN \
  --env VERSION=10e \
  --env RAM_SIZE="$GUEST_RAM" --env CPU_CORES="$GUEST_CPUS" --env DISK_SIZE=64G \
  --env DEBUG=Y \
  --env MONITOR=/storage/qemu-monitor.sock \
  --env "ARGUMENTS=$QEMU_AUDIO" \
  --volume "$WORK/storage:/storage" \
  --volume "$WORK/shared:/shared" \
  --volume "$oem:/oem:ro" \
  "$DOCKUR_IMAGE" >/dev/null
started=$SECONDS
echo "container started at $(date -u +%H:%M:%S) UTC; boot window $BOOT_TIMEOUT_MINUTES min, payload window $PAYLOAD_TIMEOUT_MINUTES min"

# The container log carries dockur's progress, QEMU, and the guest's COM1 lines. With
# the wav audio backend QEMU complains about the missing input each time Windows opens
# it; once is enough.
docker logs --follow "$name" 2>&1 | awk '
  { sub(/\r$/, "") }
  /Can not open .adc./ { if (adc++) next; $0 = $0 " (further repeats not shown)" }
  { print "[vm] " $0; fflush() }' &
follow_pid=$!

# Saves what the guest's screen shows as $results/NAME.png.
screenshot() {
  if sudo python3 "$tools" monitor "$WORK/storage/qemu-monitor.sock" "screendump /storage/$1.ppm"; then
    sudo python3 "$tools" ppm2png "$WORK/storage/$1.ppm" "$results/$1.png" || true
  fi
}

# Prints what the guest has published of payload.log since the last call.
payload_offset=0
print_payload_output() {
  local size
  size=$(sudo stat -c %s "$out/payload.log" 2>/dev/null || echo 0)
  if (( size < payload_offset )); then payload_offset=0; fi
  if (( size > payload_offset )); then
    { sudo tail -c "+$((payload_offset + 1))" "$out/payload.log" | head -c $((size - payload_offset)) |
      tr -d '\r' | sed 's/^/[payload] /'; } || true
    payload_offset=$size
  fi
}

# --- Wait for the verdict ------------------------------------------------------------

boot_deadline=$((started + BOOT_TIMEOUT_MINUTES * 60))
payload_deadline=0
t_up="" t_payload="" t_end=""
outcome="" detail="" code=""
last_note=$SECONDS
declare -A shots=()
# While the payload runs, the guest shows it is alive by publishing payload.log (every
# 10 s while it grows) and by a COM1 heartbeat every 5 minutes. Neither for this long
# means the guest itself has stopped (one froze, clock and all, during a test run).
SILENT_LIMIT=$((12 * 60))
last_sign=$SECONDS last_beats=0 last_size=0

while :; do
  log=$(docker logs "$name" 2>&1 | tr -d '\r' || true)
  state=$(docker inspect --format '{{.State.Status}}' "$name" 2>/dev/null || echo missing)
  now=$SECONDS

  if [[ -z $t_up ]] && grep -aq 'HARNESS_GUEST_UP' <<<"$log"; then t_up=$now; fi
  if [[ -z $t_payload ]] && grep -aq 'HARNESS_PAYLOAD_STARTED' <<<"$log"; then
    t_payload=$now
    payload_deadline=$((now + PAYLOAD_TIMEOUT_MINUTES * 60))
    screenshot screen-payload-start
  fi
  # Screenshots the payload asks for: "HARNESS_SCREENSHOT <name>" on COM1. Taken from
  # QEMU's own display, so they show what is really on the screen (a copy made inside
  # Windows misses windows that DirectComposition draws, WebView2's among them); the
  # payload is told through the share when each is saved.
  while read -r shot; do
    [[ -z $shot || -n ${shots[$shot]:-} ]] && continue
    shots[$shot]=1
    screenshot "$shot"
    mkdir -p "$WORK/shared/screens"
    : >"$WORK/shared/screens/$shot.done"
  done < <(grep -aoE 'HARNESS_SCREENSHOT [A-Za-z0-9_.-]+' <<<"$log" | cut -d' ' -f2 | sort -u || true)
  print_payload_output

  code=$(grep -aoE 'HARNESS_PAYLOAD_EXIT=-?[0-9]+' <<<"$log" | tail -1 | cut -d= -f2 || true)
  if [[ -n $code ]]; then
    t_end=$now
    if (( code == 0 )); then
      outcome=passed detail="the payload exited with 0"
    else
      outcome=payload-failed
      detail=$(printf 'the payload exited with %d (0x%08X)' "$code" $((code & 0xFFFFFFFF)))
    fi
    break
  fi
  failure=$(grep -aoE 'HARNESS_SETUP_FAILED=.*' <<<"$log" | tail -1 | cut -d= -f2- || true)
  if [[ -n $failure ]]; then
    outcome=harness-failed detail="the guest harness failed: $failure"
    break
  fi
  if [[ $state != running ]]; then
    exit_code=$(docker inspect --format '{{.State.ExitCode}}' "$name" 2>/dev/null || echo '?')
    if [[ -n $t_payload ]]; then
      outcome=guest-died detail="the VM stopped (container exit $exit_code) while the payload ran"
    elif [[ -n $t_up ]]; then
      outcome=harness-failed detail="the VM stopped (container exit $exit_code) before the payload started"
    else
      outcome=never-up detail="the VM stopped (container exit $exit_code) before Windows reached its first logon"
    fi
    break
  fi
  if [[ -z $t_up ]] && grep -aqiE 'KVM internal error|KVM: entry failed|Triple fault' <<<"$log"; then
    outcome=never-up detail="QEMU/KVM failed before Windows reached its first logon"
    break
  fi
  if [[ -n $t_payload ]]; then
    beats=$(grep -ac 'HARNESS_STEP payload still running' <<<"$log" || true)
    size=$(sudo stat -c %s "$out/payload.log" 2>/dev/null || echo 0)
    if (( beats != last_beats || size != last_size )); then
      last_sign=$now last_beats=$beats last_size=$size
    elif (( now - last_sign > SILENT_LIMIT )); then
      outcome=guest-hung
      detail="the guest stopped responding while the payload ran: no output and no heartbeat for $((SILENT_LIMIT / 60)) min (see the screenshot)"
      break
    fi
  fi
  if [[ -n $t_payload ]] && (( now > payload_deadline )); then
    outcome=timed-out detail="the payload started but did not finish within $PAYLOAD_TIMEOUT_MINUTES min"
    break
  fi
  if [[ -z $t_payload ]] && (( now > boot_deadline )); then
    if [[ -z $t_up ]]; then
      outcome=never-up detail="Windows did not reach its first logon within $BOOT_TIMEOUT_MINUTES min"
    else
      outcome=harness-failed detail="Windows logged on, but the payload did not start within $BOOT_TIMEOUT_MINUTES min"
    fi
    break
  fi
  if (( now - last_note >= 120 )); then
    phase="installing/booting"
    [[ -n $t_up ]] && phase="guest up, harness preparing"
    [[ -n $t_payload ]] && phase="payload running"
    disk=$(sudo du -sh "$WORK/storage" 2>/dev/null | cut -f1 || true)
    echo "[host] $(clock $((now - started))) since container start: $phase (storage $disk)"
    last_note=$now
  fi
  sleep 2
done
print_payload_output

# --- Collect -------------------------------------------------------------------------

# A screenshot of the guest at the end says more about a hang than any log.
screenshot screen-end
docker kill "$name" >/dev/null 2>&1 || true
kill "$follow_pid" 2>/dev/null || true
wait "$follow_pid" 2>/dev/null || true

docker logs "$name" >"$results/container.log" 2>&1 || true
if [[ -d $out ]]; then sudo cp -r "$out/." "$results/"; fi
sudo chown -R "$(id -u):$(id -g)" "$results"

echo
echo "::group::Storage used by the guest (for the caching question)"
sudo du -sh --apparent-size "$WORK"/storage/* 2>/dev/null || true
sudo du -sh "$WORK"/storage/* 2>/dev/null || true
echo "::endgroup::"

echo
echo "===== What the guest's sound card played, recorded on the host ====="
if [[ -f $WORK/storage/guest-audio.wav ]]; then
  sudo python3 "$tools" wav-report "$WORK/storage/guest-audio.wav" | tee "$results/guest-audio.txt" || true
else
  echo "no recording (QEMU_AUDIO does not use the wav backend)"
fi

echo
echo "===== Payload output (stdout and stderr, merged) ====="
if [[ -f $results/payload.log ]]; then
  tr -d '\r' <"$results/payload.log"
else
  echo "(the guest published no payload output)"
fi
echo "===== End of payload output ====="

# --- Verdict -------------------------------------------------------------------------

total=$((SECONDS - started))
row() { if [[ -n $2 ]]; then echo "| $1 | $(clock $(($2 - started))) |"; else echo "| $1 | - |"; fi; }
{
  echo "### Windows 10 VM gate: $outcome"
  echo
  echo "$detail."
  echo
  echo "| Phase | Time since container start (m:ss) |"
  echo "|---|---|"
  row "Windows installed, first logon (HARNESS_GUEST_UP)" "$t_up"
  row "payload started" "$t_payload"
  row "payload exit code reported" "$t_end"
  echo "| verdict | $(clock "$total") |"
  if [[ -n ${JOB_T0:-} ]]; then echo "| (job start to verdict) | $(clock $(($(date +%s) - JOB_T0))) |"; fi
  if [[ -f $results/payload.log ]]; then
    echo
    echo "Last lines of the payload output:"
    echo '```'
    tr -d '\r' <"$results/payload.log" | tail -n 25
    echo '```'
  fi
} >>"$summary"

echo
echo "outcome: $outcome: $detail"
case $outcome in
  passed) exit 0 ;;
  payload-failed) echo "::error title=Payload failed::$detail" ;;
  timed-out) echo "::error title=Timed out::$detail" ;;
  never-up) echo "::error title=Guest never came up::$detail" ;;
  harness-failed) echo "::error title=Guest harness failed::$detail" ;;
  guest-died) echo "::error title=Guest died::$detail" ;;
  guest-hung) echo "::error title=Guest stopped responding::$detail" ;;
esac
exit 1
