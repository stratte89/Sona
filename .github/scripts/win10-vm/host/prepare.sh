#!/usr/bin/env bash
# Prepares a GitHub-hosted Ubuntu runner for the Windows 10 guest: checks KVM, finds a
# filesystem with room for the installation (frees some if needed) and creates the work
# directory. Exports WORK for the following steps.
set -Eeuo pipefail

echo "JOB_T0=$(date +%s)" >>"$GITHUB_ENV"

# Peak use during the unattended install: the ISO, its unpacked copy, the rebuilt ISO
# with the answer file, and the growing system disk.
NEED_GB=45

if [[ ! -c /dev/kvm ]]; then
  echo "::error title=No KVM::/dev/kvm is missing on this runner, the guest cannot run"
  exit 1
fi
echo "CPUs: $(nproc), memory: $(free -g | awk '/^Mem:/ {print $2}') GB"
df -h / /mnt 2>/dev/null || df -h /

avail_gb() { df --output=avail -BG "$1" 2>/dev/null | tail -1 | tr -dc 0-9; }

base=""
for candidate in /mnt "$RUNNER_TEMP"; do
  if [[ -d $candidate ]] && (( $(avail_gb "$candidate" || echo 0) >= NEED_GB )); then
    base=$candidate
    break
  fi
done

if [[ -z $base ]]; then
  # Same list as dockur/windows' own CI: large toolchains this job does not use.
  echo "Less than $NEED_GB GB free anywhere; removing preinstalled toolchains"
  sudo rm -rf /usr/local/.ghcup /usr/local/lib/android /usr/local/lib/node_modules \
    /usr/local/share/boost /usr/local/share/chromium /usr/local/share/powershell \
    /usr/share/dotnet /usr/share/swift /opt/az /opt/ghc /opt/google /opt/hostedtoolcache \
    /opt/microsoft /opt/pipx
  sudo apt-get clean
  docker system prune --all --force --volumes >/dev/null || true
  df -h /
  if (( $(avail_gb "$RUNNER_TEMP") < NEED_GB )); then
    echo "::error title=No disk space::still less than $NEED_GB GB free after cleanup"
    exit 1
  fi
  base=$RUNNER_TEMP
fi

work="$base/win10"
sudo mkdir -p "$work"
sudo chown "$(id -u):$(id -g)" "$work"
mkdir -p "$work/storage" "$work/shared/harness" "$work/results"
echo "work directory: $work ($(avail_gb "$base") GB free)"
echo "WORK=$work" >>"$GITHUB_ENV"
