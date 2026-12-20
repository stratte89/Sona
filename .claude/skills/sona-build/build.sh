#!/usr/bin/env bash
# Sona release-build helper. Builds the desktop .deb and/or the Android .apk with all the
# host-environment workarounds baked in, so the build doesn't have to be re-derived.
#
#   ./build.sh deb      # desktop .deb only
#   ./build.sh apk      # Android .apk only (arm64, hardened)
#   ./build.sh exe      # Windows NSIS .exe installer (cross-compiled, no Windows box)
#   ./build.sh all      # deb + apk  (default; exe only when asked)
#   ./build.sh release  # deb + apk + exe under ONE version bump — the only correct way
#                       # to build a publishable release: publish-updates.sh matches
#                       # artifacts against tauri.conf's version, and separate runs
#                       # would bump past each other.
#
# Artifacts are copied to ~/Desktop/ at the end, and their in-tree paths printed.
#
# WHY the workarounds (each was a real build failure on this box, 2026-07-09):
#   * cmake: system cmake 3.28 can't detect NDK 30 on a fresh configure (Android-Determine
#     "Neither the NDK or a standalone toolchain was found"). The pip-installed cmake 3.27.7
#     does. Its `~/.local/bin/cmake` entrypoint shim is broken (missing module), but the
#     BUNDLED binary under site-packages works — point $CMAKE straight at it.
#   * NDK: cmake reads $ANDROID_NDK_ROOT / $ANDROID_NDK, NOT $NDK_HOME. Export them.
#   * JDK: JDK 25 breaks Gradle 8.14 / AGP 8.11 (":buildSrc > 25.0.2"). Use JDK 17 or 21.
#   * ABI: Opus's x86 asm emits non-PIC R_386_32 relocs -> i686/x86_64 shared-lib link
#     fails. Physical phones are arm64, so build --target aarch64 only. (x86 = emulator.)
#   * Hardening: run scripts/harden-android.sh before the apk build. The generated manifest
#     ships usesCleartextTraffic="${usesCleartextTraffic}" (a placeholder) which the harden
#     --check reads as "MISSING"; pin it to literal "false" so cleartext stays off + check passes.
set -euo pipefail

MODE="${1:-all}"
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
DESKTOP="$REPO/clients/desktop"
DEST="${SONA_DIST_DIR:-$HOME/Desktop}"
TAURI_CONF="$DESKTOP/src-tauri/tauri.conf.json"

# stderr: build_deb/build_apk run in $(…) capture — stdout is their return value.
log() { printf '\033[1;36m==>\033[0m %s\n' "$*" >&2; }
die() { echo "error: $*" >&2; exit 1; }

# ---- resolve a JDK 17 or 21 (NOT 25) -------------------------------------------------
# Also looks where IDEs and SDKMAN put them (~/.jdks, ~/.sdkman): a machine set up for
# Android Studio / IntelliJ has a 21 there and nothing under /usr/lib/jvm, and SDKMAN's
# `current` may well be 25 — which is why $JAVA_HOME is never trusted here.
pick_jdk() {
  for c in \
    "$HOME"/jdk/java-21-* "$HOME"/jdk/jdk-21* /usr/lib/jvm/java-21-* \
    "$HOME"/.jdks/*-21* "$HOME"/.sdkman/candidates/java/21* \
    "$HOME"/jdk/jdk-17* /usr/lib/jvm/java-17-* \
    "$HOME"/.jdks/*-17* "$HOME"/.sdkman/candidates/java/17* ; do
    [ -x "$c/bin/javac" ] && { echo "$c"; return; }
  done
  return 1
}

# ---- resolve a cmake that supports NDK 30 (bundled pip cmake preferred) ---------------
pick_cmake() {
  for c in "$HOME"/.local/lib/python3*/site-packages/cmake/data/bin/cmake ; do
    [ -x "$c" ] && { echo "$c"; return; }
  done
  # fall back to system cmake only if it configures NDK cleanly (>= 3.30 usually does)
  command -v cmake >/dev/null && { command -v cmake; return; }
  return 1
}

# ---- resolve the NDK -----------------------------------------------------------------
pick_ndk() {
  [ -n "${ANDROID_NDK_ROOT:-}" ] && { echo "$ANDROID_NDK_ROOT"; return; }
  [ -n "${NDK_HOME:-}" ] && { echo "$NDK_HOME"; return; }
  ls -d "${ANDROID_HOME:-$HOME/Android/Sdk}"/ndk/* 2>/dev/null | sort -V | tail -1
}

# ---- Linux system headers the desktop build links against (no root) -------------------
# cpal's ALSA host needs libasound's headers and pkg-config file, which live in
# libasound2-dev — not in the runtime library every desktop already has. On a machine
# without it the build dies in alsa-sys' build script ("The system library `alsa`
# required by crate `alsa-sys` was not found"), which is exactly what a fresh Mint
# install did, 2026-11. There is no sudo here, so do what the NSIS step does: download
# the package, unpack it under the user's home, and point pkg-config at it. Two fix-ups
# make that usable from somewhere other than /usr: the .pc file's prefix, and the
# unversioned libasound.so link (relative to /usr/lib in the package, so it is re-aimed
# at the system's runtime library, which is what the binary loads anyway).
SYSDEV="$HOME/.local/opt/sysdev"
ensure_linux_prereqs() {
  pkg-config --exists alsa 2>/dev/null && return 0
  local multiarch; multiarch="$(gcc -dumpmachine 2>/dev/null || echo x86_64-linux-gnu)"
  if [ ! -f "$SYSDEV/pkgconfig/alsa.pc" ]; then
    log "libasound2-dev is not installed — unpacking it into $SYSDEV (no root)"
    [ -e "/usr/lib/$multiarch/libasound.so.2" ] \
      || die "libasound.so.2 not found — install the ALSA runtime library first"
    local tmp; tmp="$(mktemp -d)"
    ( cd "$tmp" && apt-get download libasound2-dev >/dev/null \
      && mkdir -p "$SYSDEV/root" "$SYSDEV/pkgconfig" \
      && for d in ./*.deb; do dpkg-deb -x "$d" "$SYSDEV/root"; done ) \
      || die "could not fetch libasound2-dev (apt-get download)"
    rm -rf "$tmp"
    ln -sfn "/usr/lib/$multiarch/libasound.so.2" "$SYSDEV/root/usr/lib/$multiarch/libasound.so"
    sed "s|^prefix=/usr|prefix=$SYSDEV/root/usr|; s|^exec_prefix=/usr|exec_prefix=$SYSDEV/root/usr|" \
      "$SYSDEV/root/usr/lib/$multiarch/pkgconfig/alsa.pc" > "$SYSDEV/pkgconfig/alsa.pc"
  fi
  export PKG_CONFIG_PATH="$SYSDEV/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
  pkg-config --exists alsa || die "ALSA headers still not visible to pkg-config ($SYSDEV)"
  log "using ALSA headers unpacked in $SYSDEV"
}

# ---- version bump: every build run gets a fresh, strictly increasing patch number ----
# Single source of truth is tauri.conf.json (Android's versionCode derives from it:
# major*1e6 + minor*1e3 + patch, so patch bumps keep upgrade installs working). The
# bump is committed immediately — two builds must never share a version number.
bump_version() {
  local cur next
  cur="$(grep -oE '"version": *"[0-9]+\.[0-9]+\.[0-9]+"' "$TAURI_CONF" | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1)"
  [ -n "$cur" ] || die "cannot read version from tauri.conf.json"
  # Escape hatch: rebuild the version already committed (e.g. a prior run bumped, then a
  # build step failed) instead of bumping past it. Only the build steps re-run.
  if [ -n "${SONA_NO_BUMP:-}" ]; then
    VERSION="$cur"
    log "version: keeping $cur (SONA_NO_BUMP set — no bump, no commit)"
    return
  fi
  next="${cur%.*}.$(( ${cur##*.} + 1 ))"
  sed -i "s|\"version\": \"$cur\"|\"version\": \"$next\"|" "$TAURI_CONF"
  ( cd "$REPO" && git add "$TAURI_CONF" && git commit -q -m "chore(release): v$next" ) \
    || die "version bump commit failed (dirty tauri.conf.json?)"
  log "version: $cur -> $next (committed)"
  VERSION="$next"
}

# ---- update channel (in-app updates, src-tauri/src/update.rs) -------------------------
# clients/desktop/.env.update (gitignored) bakes the channel into the binaries:
#   SONA_UPDATE_BASE    e.g. https://relay.example.org   (serves /updates + /apt)
#   SONA_UPDATE_PUBKEY  minisign public key (the base64 line of the .pub file)
#   SONA_APT_KEYRING    path to the exported binary GPG archive key (for deb enrollment)
# Missing file = builds ship with in-app updates disabled. deploy/publish-updates.sh
# generates the keys and prints this file's contents on first run.
load_update_env() {
  if [ -f "$DESKTOP/.env.update" ]; then
    log "sourcing update-channel config from clients/desktop/.env.update"
    set -a; . "$DESKTOP/.env.update"; set +a
  else
    log "no clients/desktop/.env.update — building with in-app updates disabled"
  fi
}

# ---- Windows cross-build (x86_64-pc-windows-msvc via cargo-xwin, NSIS installer) ------
# No Windows box and no sudo needed. One-time prerequisites are auto-installed to the
# user's home. WHY each piece (all real failures on this box, 2026-07-19):
#   * clang-cl/lld-link: taken from the Android NDK's LLVM (no system clang here); a
#     tiny wrapper script gives NDK clang the `--driver-mode=cl` personality.
#   * makensis: Ubuntu package extracted with dpkg-deb into ~/.local/opt/nsis (no root).
#     The binary has /usr/share/nsis BAKED IN (no NSISDIR env support), so a wrapper
#     bind-mounts the extracted data dir over that path with bubblewrap (bwrap ships
#     with Ubuntu). tauri-bundler additionally reads $NSIS_PATH for Plugins/Stubs.
#   * TARGET_CFLAGS=-FIintrin.h: mozjpeg-sys uses MSVC intrinsics (_BitScanForward64)
#     without including <intrin.h>; real MSVC auto-declares them, clang-cl does not.
#   * cmake wrapper (cmake-sona): clang-cl defines _MSC_VER, so opus's "#ifdef _MSC_VER"
#     __builtin_ctz fallback redefines clang's builtin in silk/x86/NSQ_del_dec_avx2.c.
#     The wrapper appends -DOPUS_X86_MAY_HAVE_AVX2=OFF to opusic-sys configures only
#     (SSE4.1 paths remain). It also pins the working pip cmake (the shim is broken).
#   * ninja: cargo-xwin forces the Ninja generator; pip-installed, ~/.local/bin.
XWIN_TOOLS="$HOME/.local/opt/xwin-tools"
NSIS_PREFIX="$HOME/.local/opt/nsis"

ensure_exe_prereqs() {
  rustup target list --installed | grep -q x86_64-pc-windows-msvc || {
    log "installing rust target x86_64-pc-windows-msvc"
    rustup target add x86_64-pc-windows-msvc
  }
  command -v cargo-xwin >/dev/null || { log "installing cargo-xwin"; cargo install cargo-xwin; }
  # pip where there is one; `uv` otherwise (a box with no python3-pip still tends to
  # have it, and both drop the same self-contained binary in ~/.local/bin).
  [ -x "$HOME/.local/bin/ninja" ] || command -v ninja >/dev/null || {
    if command -v pip >/dev/null; then
      log "installing ninja (pip --user)"
      pip install --user --break-system-packages ninja
    elif command -v uv >/dev/null; then
      log "installing ninja (uv tool)"
      uv tool install ninja
    else
      die "ninja missing and neither pip nor uv is available to install it"
    fi
  }

  # NDK LLVM → clang-cl / lld-link / llvm-lib / llvm-rc
  local ndkbin
  ndkbin="$(ls -d "${ANDROID_HOME:-$HOME/Android/Sdk}"/ndk/*/toolchains/llvm/prebuilt/linux-x86_64/bin 2>/dev/null | sort -V | tail -1)"
  [ -n "$ndkbin" ] || die "no Android NDK LLVM found (source of clang-cl for the cross-build)"
  mkdir -p "$XWIN_TOOLS"
  printf '#!/bin/sh\nexec "%s/clang" --driver-mode=cl "$@"\n' "$ndkbin" > "$XWIN_TOOLS/clang-cl"
  chmod +x "$XWIN_TOOLS/clang-cl"
  ln -sf "$ndkbin/lld-link" "$XWIN_TOOLS/lld-link"
  ln -sf "$ndkbin/llvm-lib" "$XWIN_TOOLS/llvm-lib"
  ln -sf "$ndkbin/llvm-rc"  "$XWIN_TOOLS/llvm-rc"
  # cc-rs archives some C crates for this target with llvm-ar rather than llvm-lib
  # (ring: 'failed to find tool "llvm-ar"'). A box with a system LLVM has it on PATH
  # already; one with only a versioned llvm-NN package does not. The NDK ships it.
  for tool in llvm-ar llvm-ranlib llvm-nm llvm-dlltool llvm-objcopy; do
    [ -x "$ndkbin/$tool" ] && ln -sf "$ndkbin/$tool" "$XWIN_TOOLS/$tool"
  done

  # NSIS without root: extract the Ubuntu debs into ~/.local/opt/nsis
  if [ ! -x "$NSIS_PREFIX/usr/bin/makensis" ]; then
    log "extracting NSIS debs into $NSIS_PREFIX (no root install)"
    local tmp; tmp="$(mktemp -d)"
    ( cd "$tmp" && apt-get download nsis nsis-common >/dev/null \
      && mkdir -p "$NSIS_PREFIX" \
      && for d in ./*.deb; do dpkg-deb -x "$d" "$NSIS_PREFIX"; done )
    rm -rf "$tmp"
    [ -x "$NSIS_PREFIX/usr/bin/makensis" ] || die "NSIS extraction failed"
  fi
  command -v bwrap >/dev/null || die "bubblewrap (bwrap) missing — needed to remap makensis's baked /usr/share/nsis"
  cat > "$XWIN_TOOLS/makensis" <<'WRAP'
#!/bin/sh
# Ubuntu's makensis has /usr/share/nsis baked in (no NSISDIR env support) and nsis
# isn't root-installed here: bind the extracted data dir over that path in a
# bubblewrap mount namespace.
exec bwrap --dev-bind / / --tmpfs /usr/share \
  --ro-bind "$HOME/.local/opt/nsis/usr/share/nsis" /usr/share/nsis \
  "$HOME/.local/opt/nsis/usr/bin/makensis" "$@"
WRAP
  chmod +x "$XWIN_TOOLS/makensis"

  # cmake wrapper (see header). Regenerated every run so the pinned path stays fresh.
  local realcmake; realcmake="$(pick_cmake)" || die "no usable cmake found"
  {
    printf '#!/bin/sh\nREAL="%s"\n' "$realcmake"
    printf 'case "$1" in --build) exec "$REAL" "$@" ;; esac\n'
    printf 'case "$*" in *opusic-sys*) exec "$REAL" "$@" -DOPUS_X86_MAY_HAVE_AVX2=OFF ;; *) exec "$REAL" "$@" ;; esac\n'
  } > "$XWIN_TOOLS/cmake-sona"
  chmod +x "$XWIN_TOOLS/cmake-sona"
}

build_exe() {
  ensure_exe_prereqs
  log "building Windows NSIS installer (cross, cargo-xwin)"
  local stamp; stamp="$(mktemp)"
  ( cd "$DESKTOP" && \
    env PATH="$XWIN_TOOLS:$HOME/.local/bin:$PATH" \
        NSIS_PATH="$NSIS_PREFIX/usr/share/nsis" \
        TARGET_CFLAGS="-FIintrin.h" \
        CMAKE="$XWIN_TOOLS/cmake-sona" \
        cargo tauri build --runner cargo-xwin --target x86_64-pc-windows-msvc --bundles nsis ) 1>&2 \
    || die "windows cross-build failed"
  local exe
  exe="$(pick_fresh "$stamp" ".exe" "$DESKTOP"/src-tauri/target/x86_64-pc-windows-msvc/release/bundle/nsis/*.exe)"
  cp "$exe" "$DEST/"
  echo "$exe"
}

# ---- artifact selection ---------------------------------------------------------------
# Pick the newest match, and REFUSE one that predates this build. A stage that fails but
# still exits 0 (tauri has done exactly that on a cross-build compile error) would
# otherwise hand back the PREVIOUS release's file and it would ship as the new version —
# which is how a stale 0.1.14 Windows installer once came out of a 0.1.15 release run.
pick_fresh() { # pick_fresh <stamp-file> <what> <glob...>
  local stamp="$1" what="$2"; shift 2
  local f
  f="$(ls -t "$@" 2>/dev/null | head -1)"
  [ -n "$f" ] && [ -f "$f" ] || die "no $what produced"
  [ "$f" -nt "$stamp" ] || die "$what is STALE: $f predates this run — the build stage failed silently"
  printf '%s\n' "$f"
}

build_deb() {
  log "building desktop .deb"
  # Self-enrolling deb (Chrome/VS Code model): ship the apt source + archive keyring so
  # installed machines get every future version through plain `apt upgrade`. Generated
  # into tauri.linux.conf.json (gitignored, auto-merged by the tauri CLI on Linux
  # bundles only) so the public repo stays free of any operator-specific host.
  local lconf="$DESKTOP/src-tauri/tauri.linux.conf.json"
  rm -f "$lconf"
  if [ -n "${SONA_UPDATE_BASE:-}" ] && [ -n "${SONA_APT_KEYRING:-}" ] && [ -f "${SONA_APT_KEYRING:-}" ]; then
    local enroll="$DESKTOP/src-tauri/target/apt-enroll"
    mkdir -p "$enroll"
    printf 'deb [arch=amd64 signed-by=/usr/share/keyrings/sona-archive.gpg] %s/apt stable main\n' \
      "${SONA_UPDATE_BASE%/}" > "$enroll/sona.list"
    cp "$SONA_APT_KEYRING" "$enroll/sona-archive.gpg"
    cat > "$lconf" <<EOF
{
  "bundle": {
    "linux": {
      "deb": {
        "files": {
          "/etc/apt/sources.list.d/sona.list": "$enroll/sona.list",
          "/usr/share/keyrings/sona-archive.gpg": "$enroll/sona-archive.gpg"
        }
      }
    }
  }
}
EOF
    log "deb self-enrolls apt repo: ${SONA_UPDATE_BASE%/}/apt"
  else
    log "no SONA_UPDATE_BASE/SONA_APT_KEYRING — plain deb (no apt enrollment)"
  fi
  # opusic-sys builds Opus via cmake here too. Bare `cmake` on this box resolves to the
  # broken ~/.local/bin pip shim (missing module) — point $CMAKE at the same working
  # bundled binary the apk build uses, or the deb dies before it starts.
  local CMAKE_BIN; CMAKE_BIN="$(pick_cmake)" || die "no usable cmake found"
  ensure_linux_prereqs
  local stamp; stamp="$(mktemp)"
  ( cd "$DESKTOP" && CMAKE="$CMAKE_BIN" cargo tauri build --bundles deb ) || die ".deb build failed"
  local deb
  deb="$(pick_fresh "$stamp" ".deb" "$DESKTOP"/src-tauri/target/release/bundle/deb/*.deb)"
  cp "$deb" "$DEST/"
  echo "$deb"
}

# Refuse an APK whose native libraries cannot be loaded on a 16 KB-page device.
# Android 15+ devices may run with 16 KB pages; a .so with 4 KB-aligned LOAD segments
# fails to map there and the app dies at startup. build.rs asks the linker for 16 KB,
# but the alignment used to depend silently on the NDK (r28+ default 16 KB, r27 4 KB) —
# 0.1.62 was first built on an r27 box and came out 4 KB where 0.1.61 had been 16 KB,
# and only a size comparison of the two APKs gave it away. So it is checked, on the
# artifact that ships.
check_16k_pages() { # check_16k_pages <apk> <ndk>
  local apk="$1" ndk="$2" readelf tmp lib bad=0
  readelf="$(ls "$ndk"/toolchains/llvm/prebuilt/*/bin/llvm-readelf 2>/dev/null | head -1)"
  [ -x "$readelf" ] || { log "WARNING: no llvm-readelf in the NDK — 16 KB alignment NOT checked"; return 0; }
  tmp="$(mktemp -d)"
  unzip -q -o "$apk" 'lib/*' -d "$tmp" || die "cannot unpack $apk to check its libraries"
  local align
  while IFS= read -r lib; do
    # The last column of each LOAD line is the segment's alignment, in hex. Compared in
    # the shell: `strtonum` is gawk-only and this box's awk is mawk.
    while IFS= read -r align; do
      if [ "$(( align ))" -lt 16384 ]; then
        log "NOT 16 KB aligned ($align): ${lib#"$tmp"/}"
        bad=1
        break
      fi
    done < <("$readelf" -lW "$lib" | awk '$1=="LOAD"{print $NF}')
  done < <(find "$tmp/lib" -name '*.so')
  rm -rf "$tmp"
  [ "$bad" -eq 0 ] || die "the APK has native libraries a 16 KB-page device cannot load"
  log "native libraries are 16 KB aligned"
}

# Like build_deb/build_exe this runs inside $(…): its stdout IS its return value (the
# artifact path), so every tool it runs is sent to stderr. They used not to be, and the
# closing summary printed the hardening script's chatter where the APK path belonged.
build_apk() {
  local JDK CMAKE_BIN NDK
  JDK="$(pick_jdk)"   || die "no JDK 17/21 found (JDK 25 breaks Gradle/AGP)"
  CMAKE_BIN="$(pick_cmake)" || die "no usable cmake found"
  NDK="$(pick_ndk)"  || die "no Android NDK found"
  log "JDK=$JDK"
  log "CMAKE=$CMAKE_BIN ($("$CMAKE_BIN" --version | head -1))"
  log "NDK=$NDK"

  export JAVA_HOME="$JDK"
  export PATH="$JDK/bin:$PATH"
  export CMAKE="$CMAKE_BIN"
  export ANDROID_NDK_ROOT="$NDK" ANDROID_NDK="$NDK"
  # The tauri CLI wants these two by name and does not guess them; a shell that never
  # had them exported (nothing in ~/.bashrc on a machine set up through Android Studio)
  # fails `android init` before anything is built.
  export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"
  export NDK_HOME="${NDK_HOME:-$NDK}"

  # FCM identifiers (public, but kept out of the repo for reproducible builds).
  # Without them the APK builds fine — push modes P/C+P are simply unavailable.
  if [ -f "$DESKTOP/.env.fcm" ]; then
    log "sourcing FCM build fields from clients/desktop/.env.fcm"
    set -a; . "$DESKTOP/.env.fcm"; set +a
  else
    log "no clients/desktop/.env.fcm — building without FCM (push modes disabled)"
  fi

  # The Android project (gen/android) is generated per machine, not committed — a fresh
  # or recreated tree has none, and hardening edits files that init produces. Generate it
  # first when absent. (Signing still needs gen/android/keystore.properties per machine.)
  if [ ! -d "$DESKTOP/src-tauri/gen/android/app" ]; then
    log "generating Android project (cargo tauri android init)"
    ( cd "$DESKTOP" && cargo tauri android init ) 1>&2
  fi

  # `android init` ships STOCK Tauri launcher icons; stamp the Sona icon into the fresh
  # res/mipmap-* so the APK isn't ugly. `tauri icon` also re-encodes the committed
  # desktop/iOS icons — revert those, leaving only the (gitignored) gen/android mipmaps.
  log "stamping Sona launcher icons"
  ( cd "$DESKTOP" && cargo tauri icon src-tauri/icons/icon.png >/dev/null 2>&1 )
  git -C "$REPO" checkout -- clients/desktop/src-tauri/icons 2>/dev/null || true

  log "applying Android hardening"
  ( cd "$DESKTOP" && bash scripts/harden-android.sh ) 1>&2
  # Pin the cleartext placeholder to literal false (generated manifest; regenerated on init).
  local manifest="$DESKTOP/src-tauri/gen/android/app/src/main/AndroidManifest.xml"
  [ -f "$manifest" ] && sed -i 's/android:usesCleartextTraffic="${usesCleartextTraffic}"/android:usesCleartextTraffic="false"/' "$manifest" || true
  ( cd "$DESKTOP" && bash scripts/harden-android.sh --check ) 1>&2 || die "hardening check failed"

  # Restore the release signing config from its DURABLE home (kept with the other release
  # keys outside the repo — the gen/ copy is regenerated on every init and was lost when
  # the working dir was deleted, which is why 0.1.7's key became unrecoverable). Harden
  # step 12 wired gradle to read gen/android/keystore.properties; supply it here. Override
  # the source with SONA_KEYSTORE_PROPS.
  local ks_props="${SONA_KEYSTORE_PROPS:-$HOME/.config/sona-release/android-keystore.properties}"
  if [ -f "$ks_props" ]; then
    cp "$ks_props" "$DESKTOP/src-tauri/gen/android/keystore.properties"
    log "restored release signing config from $ks_props"
  else
    log "WARNING: no keystore.properties at $ks_props — the APK will build UNSIGNED"
  fi

  # Fresh opus dirs avoid a stale CMakeCache pinning a bad install prefix.
  rm -rf "$DESKTOP"/src-tauri/target/*-linux-android*/release/build/opusic-sys-* 2>/dev/null || true

  log "building arm64 .apk"
  local stamp; stamp="$(mktemp)"
  ( cd "$DESKTOP" && cargo tauri android build --target aarch64 --apk ) 1>&2 || die ".apk build failed"
  local apk
  apk="$(pick_fresh "$stamp" ".apk" "$DESKTOP"/src-tauri/gen/android/app/build/outputs/apk/universal/release/*.apk)"
  check_16k_pages "$apk" "$NDK"
  cp "$apk" "$DEST/Sona-${VERSION}-arm64.apk"
  echo "$apk"
}

mkdir -p "$DEST"
load_update_env
bump_version
DEB_OUT="" APK_OUT="" EXE_OUT=""
case "$MODE" in
  deb) DEB_OUT="$(build_deb)" ;;
  apk) APK_OUT="$(build_apk)" ;;
  exe) EXE_OUT="$(build_exe)" ;;
  all) DEB_OUT="$(build_deb)"; APK_OUT="$(build_apk)" ;;
  release) DEB_OUT="$(build_deb)"; APK_OUT="$(build_apk)"; EXE_OUT="$(build_exe)" ;;
  *)   die "usage: build.sh [deb|apk|exe|all|release]" ;;
esac

echo
log "done. artifacts:"
[ -n "$DEB_OUT" ] && echo "  .deb: $DEB_OUT  (copied to $DEST/)"
[ -n "$APK_OUT" ] && echo "  .apk: $APK_OUT  (copied to $DEST/Sona-${VERSION}-arm64.apk)"
[ -n "$EXE_OUT" ] && echo "  .exe: $EXE_OUT  (copied to $DEST/)"
exit 0
