#!/usr/bin/env bash
# Downloads what the guest is built from, from the vendors' own servers, and refuses
# anything whose SHA-256 differs from the pin in the workflow:
#   - the Windows 10 Enterprise Evaluation ISO, placed where dockur/windows looks for the
#     image of VERSION=10e, so that dockur does not download (and verify) one itself;
#   - the VC++ redistributable, if the payload asked for it, for the guest harness.
# Environment: WORK, WIN10_ISO_URL, WIN10_ISO_SHA256, VCREDIST (true/false),
# VCREDIST_URL, VCREDIST_SHA256.
set -Eeuo pipefail

fetch() {
  local url=$1 sha256=$2 target=$3 started=$SECONDS
  # Several connections: one connection to Microsoft's server can be slow (5 minutes
  # for the ISO has been seen). aria2c is preinstalled on the Ubuntu runners.
  if command -v aria2c >/dev/null; then
    aria2c --quiet=true --allow-overwrite=true --file-allocation=none \
      --max-connection-per-server=8 --split=8 --min-split-size=64M \
      --max-tries=5 --retry-wait=10 --connect-timeout=30 \
      --dir "$(dirname "$target")" --out "$(basename "$target")" "$url"
  else
    curl --fail --location --silent --show-error --retry 5 --retry-delay 10 --retry-all-errors \
      --connect-timeout 30 --output "$target" "$url"
  fi
  echo "downloaded $(basename "$target"): $(stat -c %s "$target") bytes in $((SECONDS - started)) s"
  if ! echo "$sha256  $target" | sha256sum --check --strict --quiet; then
    echo "::error title=Checksum mismatch::$url does not have the pinned SHA-256 $sha256"
    rm -f "$target"
    exit 1
  fi
  echo "SHA-256 verified: $sha256"
}

fetch "$WIN10_ISO_URL" "$WIN10_ISO_SHA256" "$WORK/storage/win10x64-enterprise-eval.iso"

if [[ ${VCREDIST:-false} == true ]]; then
  fetch "$VCREDIST_URL" "$VCREDIST_SHA256" "$WORK/shared/harness/vc_redist.x64.exe"
else
  echo "the payload does not ask for the VC++ runtime"
fi
