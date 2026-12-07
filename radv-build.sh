#!/usr/bin/env bash
# Per-game Mesa RADV (libvulkan_radeon.so) builder for AMD RDNA2 (GFX10.3) on
# Mesa 26.3+. Builds RADV-only without LLVM (and with built-in driconf defaults
# via -Dxmlconfig=disabled) so it links cleanly against the host's system
# libraries, requires no root privileges, leaves system Mesa untouched, and
# isolates itself to Wine via VK_DRIVER_FILES.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PATCH_FILE="$HERE/patches/mesa-radv-rdna2-pfp-sync.patch"
DEFAULT_ROLLBACK_VERSION="26.2.6"
DEFAULT_PATCH_VERSION="26.3.1"
PATCH_SUFFIX="-larp-pfpsync1"
MIN_MESON_VERSION="1.5.0"

usage() {
  cat <<'EOF' >&2
Usage:
  ./radv-build.sh patch [--version X.Y.Z] [--out DIR] [--yes]
  ./radv-build.sh rollback [--version 26.2.6] [--out DIR] [--yes] [--instructions]

Builds an isolated, per-game 64-bit Mesa RADV driver (libvulkan_radeon.so,
RADV-only, LLVM disabled, built-in driconf defaults) under DIR (default:
./deps/radv) and registers it in DIR/state so launch-linux.sh uses it
automatically for Wine on RDNA2:
  patch         Build Mesa X.Y.Z with patches/mesa-radv-rdna2-pfp-sync.patch
                (restores AC_BARRIER_PFP_SYNC_ME on GFX10.3 GFX flushes) and
                embed the -larp-pfpsync1 version marker.
  rollback      Build Mesa 26.2.6 (last release before Mesa commit ed9f7acc).

Options:
  --version X.Y.Z   Mesa release version to fetch and build
  --out DIR         Output root directory (default: ./deps/radv)
  --yes             Do not ask for interactive confirmation before building
  --instructions    Print distro-specific rollback steps and exit
  -h, --help        Show this help
EOF
}

print_rollback_instructions() {
  cat <<'EOF' >&2
System-wide Mesa rollback is not automated because it requires root privileges
and must keep mesa, vulkan-radeon, lib32-* packages, and LLVM in sync.

Manual options to roll back or isolate Mesa < 26.3:
  - Recommended (per-game, no root): install the Mesa build dependencies below
    and re-run:  ./radv-build.sh rollback   (or ./radv-build.sh patch)
  - Arch / CachyOS: downgrade vulkan-radeon + mesa (+ lib32-*) together via the
    Arch Linux Archive / pacman cache (e.g. `downgrade mesa vulkan-radeon ...`),
    or pin a custom PKGBUILD with patches/mesa-radv-rdna2-pfp-sync.patch.
  - Fedora: `sudo dnf downgrade mesa-vulkan-drivers mesa-dri-drivers ...`
  - Debian / Ubuntu: pin or downgrade mesa-vulkan-drivers via apt / Kisak PPA.
  - SteamOS / Bazzite (immutable): do not downgrade system Mesa; use a per-game
    build (`./radv-build.sh patch` in a distrobox/container or host toolbox)
    and point `mesa_icd = /path/to/radeon_icd.json` in options.ini.
  - Self-built Mesa 26.3+: append `-larp-pfpsync1` to Mesa's `VERSION` file so
    launch-linux.sh recognizes your patched driver automatically.
  - To return to your system RADV driver later: remove ./deps/radv.
EOF
}

print_dep_hints() {
  cat <<'EOF' >&2
Install build dependencies and retry:
  - Arch / CachyOS:
      sudo pacman -S --needed base-devel meson ninja python-mako python-yaml python-packaging glslang libdrm libelf zlib zstd wayland wayland-protocols libx11 libxcb xcb-util-keysyms libxshmfence libxrandr
  - Fedora:
      sudo dnf install meson ninja-build gcc gcc-c++ python3-mako python3-pyyaml python3-packaging glslang libdrm-devel elfutils-libelf-devel zlib-devel libzstd-devel wayland-devel wayland-protocols-devel libX11-devel libxcb-devel libxshmfence-devel libXrandr-devel
  - Ubuntu / Debian:
      sudo apt install meson ninja-build build-essential python3-mako python3-yaml python3-packaging glslang-tools libdrm-dev libelf-dev zlib1g-dev libzstd-dev libwayland-dev wayland-protocols libx11-dev libx11-xcb-dev libxcb-dri3-dev libxcb-present-dev libxcb-shm0-dev libxcb-randr0-dev libxshmfence-dev libxrandr-dev
EOF
}

version_lt() {
  local a1 a2 a3 b1 b2 b3
  IFS=. read -r a1 a2 a3 <<< "${1:-0.0.0}"
  IFS=. read -r b1 b2 b3 <<< "${2:-0.0.0}"
  a1="${a1%%[^0-9]*}"; a2="${a2%%[^0-9]*}"; a3="${a3%%[^0-9]*}"
  b1="${b1%%[^0-9]*}"; b2="${b2%%[^0-9]*}"; b3="${b3%%[^0-9]*}"
  a1="${a1:-0}"; a2="${a2:-0}"; a3="${a3:-0}"
  b1="${b1:-0}"; b2="${b2:-0}"; b3="${b3:-0}"
  if [ "$a1" -ne "$b1" ]; then [ "$a1" -lt "$b1" ]; return; fi
  if [ "$a2" -ne "$b2" ]; then [ "$a2" -lt "$b2" ]; return; fi
  [ "$a3" -lt "$b3" ]
}

json_escape() {
  local s="$1"
  s="${s//\\/\\\\}"
  s="${s//\"/\\\"}"
  printf '%s' "$s"
}

if [ $# -lt 1 ]; then
  usage
  exit 2
fi

MODE="$1"
shift
case "$MODE" in
  patch|rollback) ;;
  -h|--help) usage; exit 0 ;;
  *) echo "error: unknown mode '$MODE' (expected patch or rollback)" >&2; usage; exit 2 ;;
esac

VERSION=""
OUT_DIR="$HERE/deps/radv"
ASSUME_YES=0
INSTRUCTIONS_ONLY=0

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      [ $# -ge 2 ] || { echo "error: --version requires X.Y.Z" >&2; exit 2; }
      VERSION="$2"
      shift 2
      ;;
    --out)
      [ $# -ge 2 ] || { echo "error: --out requires a directory" >&2; exit 2; }
      OUT_DIR="$2"
      shift 2
      ;;
    --yes)
      ASSUME_YES=1
      shift
      ;;
    --instructions)
      INSTRUCTIONS_ONLY=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument '$1'" >&2
      usage
      exit 2
      ;;
  esac
done

if [ "$INSTRUCTIONS_ONLY" = 1 ]; then
  print_rollback_instructions
  exit 0
fi

if [ -z "$VERSION" ]; then
  if [ "$MODE" = "rollback" ]; then
    VERSION="$DEFAULT_ROLLBACK_VERSION"
  else
    VERSION="$DEFAULT_PATCH_VERSION"
  fi
fi

# Strip distro suffixes (e.g. "26.3.1-arch3.5" -> "26.3.1").
if [[ "$VERSION" =~ ^([0-9]+\.[0-9]+\.[0-9]+) ]]; then
  VERSION="${BASH_REMATCH[1]}"
else
  echo "error: invalid Mesa version '$VERSION' (expected X.Y.Z)" >&2
  exit 2
fi

if [ "$MODE" = "patch" ] && [ ! -f "$PATCH_FILE" ]; then
  echo "error: Mesa patch not found at $PATCH_FILE" >&2
  exit 1
fi

# Check required host build tools and libraries before downloading anything.
# Exit code 3 signals missing build prerequisites to launch-linux.sh.
check_prereqs() {
  local missing_tools=() missing_pkgs=() tool pkg meson_ver
  for tool in meson ninja python3 pkg-config curl tar patch; do
    command -v "$tool" >/dev/null 2>&1 || missing_tools+=("$tool")
  done
  if command -v meson >/dev/null 2>&1; then
    meson_ver="$(meson --version 2>/dev/null | head -n 1 || true)"
    if [ -n "$meson_ver" ] && version_lt "$meson_ver" "$MIN_MESON_VERSION"; then
      missing_tools+=("meson>=${MIN_MESON_VERSION} (found ${meson_ver})")
    fi
  fi
  if ! command -v gcc >/dev/null 2>&1 && ! command -v clang >/dev/null 2>&1; then
    missing_tools+=("gcc|clang")
  fi
  if ! command -v g++ >/dev/null 2>&1 && ! command -v clang++ >/dev/null 2>&1; then
    missing_tools+=("g++|clang++")
  fi
  if ! command -v glslangValidator >/dev/null 2>&1; then
    missing_tools+=("glslangValidator")
  fi
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import mako' >/dev/null 2>&1 || missing_tools+=("python3-mako")
    python3 -c 'import yaml' >/dev/null 2>&1 || missing_tools+=("python3-yaml")
    python3 -c 'import packaging' >/dev/null 2>&1 || missing_tools+=("python3-packaging")
  fi
  if command -v pkg-config >/dev/null 2>&1; then
    for pkg in libdrm libdrm_amdgpu libelf zlib libzstd wayland-client wayland-protocols xcb x11-xcb xcb-dri3 xcb-present xcb-randr xshmfence; do
      pkg-config --exists "$pkg" 2>/dev/null || missing_pkgs+=("$pkg")
    done
  fi
  if [ "${#missing_tools[@]}" -gt 0 ] || [ "${#missing_pkgs[@]}" -gt 0 ]; then
    echo "error: missing Mesa RADV build dependencies:" >&2
    if [ "${#missing_tools[@]}" -gt 0 ]; then
      echo "  missing tools: ${missing_tools[*]}" >&2
    fi
    if [ "${#missing_pkgs[@]}" -gt 0 ]; then
      echo "  missing pkg-config libs: ${missing_pkgs[*]}" >&2
    fi
    print_dep_hints
    if [ "$MODE" = "rollback" ]; then
      echo "" >&2
      print_rollback_instructions
    fi
    return 3
  fi
  return 0
}

check_prereqs || exit $?

# Canonicalize OUT_DIR to an absolute path so radeon_icd.json library_path is always absolute.
mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

if [ "$MODE" = "patch" ]; then
  TARGET_NAME="mesa-${VERSION}${PATCH_SUFFIX}"
  DESC="per-game patched Mesa ${VERSION} RADV (with AC_BARRIER_PFP_SYNC_ME on GFX10.3)"
else
  TARGET_NAME="mesa-${VERSION}"
  DESC="per-game Mesa ${VERSION} RADV (pre-ed9f7acc rollback)"
fi

if [ "$ASSUME_YES" != 1 ]; then
  if [ ! -t 0 ] || [ ! -t 2 ]; then
    echo "error: pass --yes to build $DESC non-interactively" >&2
    exit 2
  fi
  printf 'Build %s into %s/%s? This downloads Mesa %s (~25 MB) and compiles RADV (~2-4 min). [y/N] ' \
    "$DESC" "$OUT_DIR" "$TARGET_NAME" "$VERSION" >&2
  reply=""
  IFS= read -r reply || exit 1
  case "${reply,,}" in
    y|yes) ;;
    *) echo "Cancelled." >&2; exit 1 ;;
  esac
fi

CACHE_DIR="$HERE/cache/radv-build"
mkdir -p "$CACHE_DIR"

TMP_TAR=""
WORK_DIR=""
STAGE_DIR=""
cleanup() {
  [ -n "$TMP_TAR" ] && rm -f "$TMP_TAR"
  [ -n "$WORK_DIR" ] && rm -rf "$WORK_DIR"
  [ -n "$STAGE_DIR" ] && rm -rf "$STAGE_DIR"
}
trap cleanup EXIT

TARBALL="$CACHE_DIR/mesa-${VERSION}.tar.xz"
ARCHIVE_URL="https://archive.mesa3d.org/mesa-${VERSION}.tar.xz"
GITLAB_URL="https://gitlab.freedesktop.org/mesa/mesa/-/archive/mesa-${VERSION}/mesa-mesa-${VERSION}.tar.gz"

if [ ! -f "$TARBALL" ]; then
  if [ -f "$CACHE_DIR/mesa-${VERSION}.tar.gz" ]; then
    TARBALL="$CACHE_DIR/mesa-${VERSION}.tar.gz"
  else
    TMP_TAR="$(mktemp "$CACHE_DIR/mesa-${VERSION}.XXXXXX")"
    echo "Downloading Mesa ${VERSION} source..." >&2
    if curl -fsSL --connect-timeout 20 --max-time 300 --retry 2 -o "$TMP_TAR" "$ARCHIVE_URL"; then
      mv "$TMP_TAR" "$TARBALL"
      TMP_TAR=""
    else
      rm -f "$TMP_TAR"
      TMP_TAR=""
      TARBALL="$CACHE_DIR/mesa-${VERSION}.tar.gz"
      TMP_TAR="$(mktemp "$CACHE_DIR/mesa-${VERSION}.XXXXXX")"
      echo "archive.mesa3d.org unavailable for ${VERSION}; trying GitLab tag archive..." >&2
      curl -fsSL --connect-timeout 20 --max-time 300 --retry 2 -o "$TMP_TAR" "$GITLAB_URL"
      mv "$TMP_TAR" "$TARBALL"
      TMP_TAR=""
    fi
  fi
fi

WORK_DIR="$(mktemp -d "$CACHE_DIR/work-${VERSION}.XXXXXX")"

echo "Extracting Mesa ${VERSION}..." >&2
tar -xf "$TARBALL" -C "$WORK_DIR"
SRC_DIR="$(find "$WORK_DIR" -mindepth 1 -maxdepth 1 -type d | head -n 1)"
if [ -z "$SRC_DIR" ] || [ ! -f "$SRC_DIR/meson.build" ]; then
  echo "error: extracted archive did not contain Mesa meson.build" >&2
  exit 1
fi

if [ "$MODE" = "patch" ]; then
  echo "Applying $PATCH_FILE..." >&2
  if ! patch -d "$SRC_DIR" -p1 --batch --forward < "$PATCH_FILE" >&2; then
    echo "error: failed to apply $PATCH_FILE cleanly to Mesa ${VERSION}" >&2
    exit 1
  fi
  if [ -f "$SRC_DIR/VERSION" ]; then
    cur_ver="$(tr -d '\r\n' < "$SRC_DIR/VERSION")"
    printf '%s%s\n' "$cur_ver" "$PATCH_SUFFIX" > "$SRC_DIR/VERSION"
  fi
fi

BUILD_DIR="$WORK_DIR/build"
echo "Configuring RADV-only Mesa ${VERSION} (LLVM disabled, built-in driconf defaults)..." >&2
meson setup "$BUILD_DIR" "$SRC_DIR" \
  --buildtype=release \
  -Dvulkan-drivers=amd \
  -Dgallium-drivers= \
  -Dglx=disabled \
  -Degl=disabled \
  -Dgles1=disabled \
  -Dgles2=disabled \
  -Dopengl=false \
  -Dllvm=disabled \
  -Dxmlconfig=disabled \
  -Dplatforms=x11,wayland \
  -Dvideo-codecs= \
  -Dandroid-libbacktrace=disabled \
  -Dvalgrind=disabled \
  -Dlibunwind=disabled >&2

echo "Building libvulkan_radeon.so..." >&2
ninja -C "$BUILD_DIR" src/amd/vulkan/libvulkan_radeon.so >&2

BUILT_SO="$BUILD_DIR/src/amd/vulkan/libvulkan_radeon.so"
if [ ! -f "$BUILT_SO" ]; then
  echo "error: expected $BUILT_SO was not produced" >&2
  exit 1
fi

# Verify 64-bit ELF and all shared library dependencies resolve cleanly on this host.
ELF_HDR="$(od -An -tx1 -N5 "$BUILT_SO" 2>/dev/null | tr -d ' \n')"
if [ "$ELF_HDR" != "7f454c4602" ]; then
  echo "error: built $BUILT_SO is not a 64-bit ELF binary" >&2
  exit 1
fi
LDD_OUT="$(ldd "$BUILT_SO" 2>&1)" || {
  echo "error: ldd failed on built $BUILT_SO:" >&2
  printf '%s\n' "$LDD_OUT" >&2
  exit 1
}
if printf '%s\n' "$LDD_OUT" | grep -q 'not found'; then
  echo "error: built $BUILT_SO has unresolved shared library dependencies:" >&2
  printf '%s\n' "$LDD_OUT" | grep 'not found' >&2
  exit 1
fi

# Read Vulkan API version from Mesa's own generated ICD JSON when present.
API_VERSION="1.4.305"
GEN_ICD="$(find "$BUILD_DIR/src/amd/vulkan" -maxdepth 1 -name 'radeon_icd*.json' -type f | head -n 1 || true)"
if [ -n "$GEN_ICD" ]; then
  parsed_api="$(sed -n 's/.*"api_version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$GEN_ICD" | head -n 1 || true)"
  if [ -n "$parsed_api" ]; then
    API_VERSION="$parsed_api"
  fi
fi

BUILT_VERSION="$(LC_ALL=C grep -a -o -m1 'Mesa [0-9]\+\.[0-9]\+\.[0-9]\+[-._+A-Za-z0-9]*' "$BUILT_SO" || true)"
BUILT_SHA256="$(sha256sum "$BUILT_SO" | awk '{print $1}')"

# Publish into a versioned immutable directory and atomically update state under flock
# so concurrent Wine launches never see a missing directory or half-written state.
FINAL_DIR="$OUT_DIR/${TARGET_NAME}-${BUILT_SHA256:0:12}"
FINAL_SO="$FINAL_DIR/libvulkan_radeon.so"
FINAL_ICD="$FINAL_DIR/radeon_icd.json"
ESCAPED_SO="$(json_escape "$FINAL_SO")"
ESCAPED_API="$(json_escape "$API_VERSION")"

STAGE_DIR="$(mktemp -d "$OUT_DIR/.stage-${TARGET_NAME}.XXXXXX")"
install -m 0755 "$BUILT_SO" "$STAGE_DIR/libvulkan_radeon.so"
cat > "$STAGE_DIR/radeon_icd.json" <<EOF
{
    "ICD": {
        "api_version": "$ESCAPED_API",
        "library_path": "$ESCAPED_SO"
    },
    "file_format_version": "1.0.0"
}
EOF
cat > "$STAGE_DIR/manifest" <<EOF
mode=$MODE
version=${BUILT_VERSION:-Mesa $VERSION}
sha256=$BUILT_SHA256
EOF

publish_and_record() {
  if [ ! -d "$FINAL_DIR" ]; then
    mv "$STAGE_DIR" "$FINAL_DIR"
    STAGE_DIR=""
  else
    rm -rf "$STAGE_DIR"
    STAGE_DIR=""
  fi
  local state_file="$OUT_DIR/state"
  local tmp_state
  tmp_state="$(mktemp "$OUT_DIR/.state.XXXXXX")"
  if [ -f "$state_file" ]; then
    grep -vE '^(managed_icd|managed_lib|managed_mode|managed_sha256|managed_version)=' "$state_file" > "$tmp_state" || true
  fi
  {
    printf 'managed_icd=%s\n' "$FINAL_ICD"
    printf 'managed_lib=%s\n' "$FINAL_SO"
    printf 'managed_mode=%s\n' "$MODE"
    printf 'managed_sha256=%s\n' "$BUILT_SHA256"
    printf 'managed_version=%s\n' "${BUILT_VERSION:-Mesa $VERSION}"
  } >> "$tmp_state"
  mv "$tmp_state" "$state_file"
}

if command -v flock >/dev/null 2>&1; then
  (
    flock -x 9
    publish_and_record
  ) 9>"$OUT_DIR/.lock"
  STAGE_DIR=""
else
  publish_and_record
fi

echo "Installed per-game RADV to $FINAL_DIR (${BUILT_VERSION:-Mesa $VERSION}, sha256=${BUILT_SHA256:0:12})" >&2
printf 'RADV_BUILT_ICD=%s\n' "$FINAL_ICD"
printf 'RADV_BUILT_LIB=%s\n' "$FINAL_SO"
printf 'RADV_BUILT_SHA256=%s\n' "$BUILT_SHA256"
printf 'RADV_BUILT_VERSION=%s\n' "${BUILT_VERSION:-Mesa $VERSION}"
