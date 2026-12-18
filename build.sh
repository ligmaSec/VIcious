#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

usage() {
  cat <<'EOF' >&2
Usage:
  ./build.sh [--diag] [--deploy /path/to/larp/bin] [--reinstall] [--prompt-licenses]
  ./build.sh --deps-only [--reinstall] [--prompt-licenses] [--deploy /path/to/larp/bin]

Cross-compiles larp.exe for x86_64-pc-windows-msvc from Linux using
clang-cl, lld-link, llvm-lib, and a Windows/MSVC SDK sysroot.

  --deps-only, --setup                 Download/verify runtime DLLs only (d3dcompiler_47, FSR, DLSS, Streamline, XeSS) without building
  --reinstall                          Install the FSR, DLSS, XeSS and Streamline files again
  --prompt-licenses                    Ask about the licences again, even if an earlier run declined

On a bare run, build.sh asks before downloading anything that needs a licence
and remembers each answer in deps/.licenses. Later runs skip a declined file
with a note; --prompt-licenses asks again.

Environment variables:
  MSVC_SDK=/path/to/msvc               Path to MSVC + Windows SDK sysroot
  XWIN_ACCEPT_LICENSE=1                Accept the Microsoft licence and download the SDK when none is found
  XWIN_ACCEPT_LICENSE=0                Never download the SDK (same as MSVC_SDK_FETCH=0)
  MSVC_SDK_FETCH=0                     Never download the SDK (default: 1)
  XWIN=/path/to/xwin                   Use an existing xwin binary
  XWIN_VERSION=0.10.0                  xwin release to download
  XWIN_CACHE_DIR=/path/to/cache        xwin download/cache directory
  SHADER_REPLACE_DIR=/path/to/dir      Precompiled shader-replace dir when dxc is unavailable
  DXC=/path/to/dxc                     Explicit DXC compiler path
  DXC_FETCH=0                          Disable automatic DXC download (default: 1)
  DXC_DIR=/path/to/dxc                 Directory for downloaded DXC (default: ./deps/dxc)
  D3DCOMPILER_ACCEPT_LICENSE=1         Accept the Windows SDK licence and download a native d3dcompiler_47.dll
  D3DCOMPILER_ACCEPT_LICENSE=0         Do not download it (build.sh then stops unless D3DCOMPILER_FETCH=0)
  D3DCOMPILER_FETCH=0                  Build without d3dcompiler_47.dll when none is found, instead of stopping
  D3DCOMPILER_DIR=/path/to/dir         Directory for d3dcompiler_47.dll (default: ./deps)
  D3DCOMPILER_47=/path/to/dll          Use this native d3dcompiler_47.dll (the launcher's variable)
  D3DCOMPILER_VERSION=10.0.26100.7705  Microsoft.Windows.SDK.CPP NuGet version to extract; a
                                       different one needs its D3DCOMPILER_SHA256 too
  XESS_ACCEPT_LICENSE=1                Accept Intel's XeSS SDK licence and download SR, FG and XeLL
  XESS_ACCEPT_LICENSE=0                Never download them
  XESS_DIR=/path/to/dir                Where the XeSS files go (default: ./bin/xess)
  FSR_ACCEPT_LICENSE=1                 Accept AMD's FidelityFX SDK licence and download the FSR DLLs
  FSR_ACCEPT_LICENSE=0                 Never download them
  DLSS_ACCEPT_LICENSE=1                Accept NVIDIA's DLSS SDK licence and download nvngx_dlss.dll
  DLSS_ACCEPT_LICENSE=0                Never download it
  STREAMLINE_ACCEPT_LICENSE=1          Accept NVIDIA's Streamline SDK licence and download its DLLs
  STREAMLINE_ACCEPT_LICENSE=0          Never download them
  FSR_DIR=/path/to/dir                 Where the FSR DLLs go (default: ./bin/fsr)
  DLSS_DIR=/path/to/dir                Where nvngx_dlss.dll goes (default: ./bin/dlss)
  STREAMLINE_DIR=/path/to/dir          Where Streamline's DLLs go (default: ./bin/streamline)
  FSR_VERSION=2.4.0                    AMD FidelityFX SDK release to fetch
  DLSS_VERSION=310.9.16                NVIDIA DLSS release to fetch
  STREAMLINE_VERSION=2.14.16           NVIDIA Streamline release to fetch
  PROFILE=release|diag                 Build profile (default: release)
  TARGET_CPU=x86-64-v3                 LLVM target CPU for rustc (default: x86-64-v3; e.g. znver5, native)
EOF
}

PROFILE="${PROFILE:-release}"
TARGET_CPU="${TARGET_CPU:-x86-64-v3}"
XWIN_VERSION="${XWIN_VERSION:-0.10.0}"
XWIN_CACHE_DIR="${XWIN_CACHE_DIR:-$HERE/cache/xwin}"
DXC_DIR="${DXC_DIR:-$HERE/deps/dxc}"
DXC_ASSET="${DXC_ASSET:-linux_dxc_2026_11_25.x86_x64.tar.gz}"
DXC_SHA256="${DXC_SHA256:-71ee050836a94a9086dd8dfae37c7aa82e7bec55743f4601c3c38d6fb648f005}"
DXC_URL="${DXC_URL:-https://github.com/microsoft/DirectXShaderCompiler/releases/download/v1.10.2611/$DXC_ASSET}"
D3DCOMPILER_VERSION="${D3DCOMPILER_VERSION:-10.0.26100.7705}"
D3DCOMPILER_DIR="${D3DCOMPILER_DIR:-$HERE/deps}"
D3DCOMPILER_SHA256="${D3DCOMPILER_SHA256:-ff455660bee071a744715a9665666fa29c07681579d3d815959a9eec5a556424}"
D3DCOMPILER_URL="${D3DCOMPILER_URL:-https://api.nuget.org/v3-flatcontainer/microsoft.windows.sdk.cpp/$D3DCOMPILER_VERSION/microsoft.windows.sdk.cpp.$D3DCOMPILER_VERSION.nupkg}"
# The optional run-time pieces the F10 menu offers. larp.exe loads them from
# bin/fsr, bin/dlss, bin/xess and bin/streamline at run time (LARP_FSR_PATH and
# LARP_DLSS_PATH, which launch-linux.sh sets when the folders are there, and
# the default <exe>/streamline).
FSR_VERSION="${FSR_VERSION:-2.4.0}"
FSR_BASE_URL="${FSR_BASE_URL:-https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/v$FSR_VERSION/Kits/FidelityFX/signedbin}"
FSR_LOADER_SHA256="${FSR_LOADER_SHA256:-e2191d3c0828be45eb8affd4e3ec0378f2293adc345b772a7170edcf3b021ecb}"
FSR_UPSCALER_SHA256="${FSR_UPSCALER_SHA256:-aad4fccccb29084a655f9a4f9f613bd22c8c03fb4a0f8840148cc6543b4ccace}"
FSR_FRAMEGEN_SHA256="${FSR_FRAMEGEN_SHA256:-e6843252f58b0341a0d80f6a20bc0d840643ee95bc48c22cac08745344577bb6}"
FSR_DIR="${FSR_DIR:-$HERE/bin/fsr}"
DLSS_VERSION="${DLSS_VERSION:-310.9.16}"
DLSS_ASSET="${DLSS_ASSET:-ngx_dlss_demo_windows.zip}"
DLSS_URL="${DLSS_URL:-https://github.com/NVIDIA/DLSS/releases/download/v$DLSS_VERSION/$DLSS_ASSET}"
DLSS_SHA256="${DLSS_SHA256:-ae025a276ed03d35fab05157acc528c23dac17be7d7ded81bfd26d6e0de0e092}"
DLSS_MEMBER="${DLSS_MEMBER:-DLSS_Sample_App/bin/ngx_dlss_demo/nvngx_dlss.dll}"
DLSS_DLL_SHA256="${DLSS_DLL_SHA256:-d00b5b0ab29c3ca101b70c3a5ecb3a01b7ef33766a3383a28a18623083e6123e}"
DLSS_DIR="${DLSS_DIR:-$HERE/bin/dlss}"
STREAMLINE_VERSION="${STREAMLINE_VERSION:-2.14.16}"
STREAMLINE_ASSET="${STREAMLINE_ASSET:-streamline-sdk-v$STREAMLINE_VERSION.zip}"
STREAMLINE_URL="${STREAMLINE_URL:-https://github.com/NVIDIA-RTX/Streamline/releases/download/v$STREAMLINE_VERSION/$STREAMLINE_ASSET}"
STREAMLINE_SHA256="${STREAMLINE_SHA256:-32041e51db0cab709a271b72a352281b690c2abbd669a827809401a5dd23956b}"
STREAMLINE_DIR="${STREAMLINE_DIR:-$HERE/bin/streamline}"
LICENSE_STATE="${LICENSE_STATE:-$HERE/deps/.licenses}"
DEPLOY_DIR=""
DEPS_ONLY=0
REINSTALL=0
PROMPT_LICENSES=0

while [ $# -gt 0 ]; do
  case "$1" in
    --diag)
      PROFILE="diag"
      shift
      ;;
    --deps-only|--setup)
      DEPS_ONLY=1
      shift
      ;;
    --deploy)
      [ $# -ge 2 ] || { echo "error: --deploy requires a directory path" >&2; exit 1; }
      DEPLOY_DIR="$2"
      shift 2
      ;;
    --reinstall)
      REINSTALL=1
      shift
      ;;
    --prompt-licenses)
      PROMPT_LICENSES=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage
      exit 1
      ;;
  esac
done

validate_target_cpu() {
  local LC_ALL=C
  local cpu="${1:-}"
  if [ -z "$cpu" ] || [[ "$cpu" == *$'\n'* ]] || ! [[ "$cpu" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]]; then
    echo "error: invalid TARGET_CPU='$cpu' (expected [a-zA-Z0-9][a-zA-Z0-9._-]*)" >&2
    return 1
  fi
}

if [ "$DEPS_ONLY" != 1 ]; then
  validate_target_cpu "$TARGET_CPU" || exit 1

  for tool in cargo clang-cl lld-link llvm-lib; do
    if ! command -v "$tool" >/dev/null 2>&1; then
      echo "error: required build tool '$tool' not found in PATH" >&2
      exit 1
    fi
  done
fi

find_sdk() {
  if [ -n "${MSVC_SDK:-}" ]; then
    if [ -d "$MSVC_SDK" ]; then
      (cd "$MSVC_SDK" && pwd)
      return 0
    fi
    return 1
  fi
  for cand in \
    "$HERE/deps/msvc" \
    "$HERE/../deps/msvc" \
    "$HERE/../../deps/msvc"; do
    if [ -d "$cand/crt" ] || [ -d "$cand/VC" ] || [ -d "$cand/sdk" ]; then
      (cd "$cand" && pwd)
      return 0
    fi
  done
  return 1
}

# clang-cl and lld-link take the sysroot as /winsysroot, which needs the Visual Studio
# layout with Microsoft arch names: what xwin splat --use-winsysroot-style
# --preserve-ms-arch-notation makes. Plain xwin splat makes crt/ + sdk/ instead.
sdk_layout_ok() {
  local lib
  [ -d "$1/Windows Kits/10/Lib" ] || return 1
  for lib in "$1"/VC/Tools/MSVC/*/lib/x64; do
    [ -d "$lib" ] && return 0
  done
  return 1
}

# Unfinished downloads and installs, removed however the script ends.
CLEANUP=()
cleanup() {
  [ "${#CLEANUP[@]}" -eq 0 ] || rm -rf -- "${CLEANUP[@]}"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    return 1
  fi
}

download() {
  local url="$1" out="$2" part="$2.part.$$"
  mkdir -p "$(dirname "$out")"
  CLEANUP+=("$part")
  rm -f "$part"
  if command -v curl >/dev/null 2>&1; then
    curl -fL --retry 3 --connect-timeout 20 -o "$part" "$url" || { rm -f "$part"; return 1; }
  elif command -v wget >/dev/null 2>&1; then
    wget -O "$part" "$url" || { rm -f "$part"; return 1; }
  else
    echo "error: curl or wget is required to download $url" >&2
    return 1
  fi
  mv "$part" "$out"
}

# Leaves a copy of URL $1 with SHA-256 $3 at $2, downloading it unless one is
# already there.
fetch_archive() {
  local url="$1" archive="$2" want="$3" actual
  if [ ! -f "$archive" ] || [ "$(sha256_of "$archive" 2>/dev/null || true)" != "$want" ]; then
    echo "Downloading $url ..." >&2
    download "$url" "$archive" || {
      echo "error: failed to download $url" >&2
      return 1
    }
  fi
  actual="$(sha256_of "$archive" 2>/dev/null || true)"
  if [ "$actual" != "$want" ]; then
    rm -f "$archive"
    echo "error: checksum mismatch for $url (expected $want, got ${actual:-none})" >&2
    return 1
  fi
}

# What an install by this script leaves in its directory: the SHA-256 of the
# archive it came from.
STAMP=".fetched-by-build.sh"

# Whether directory $1 is a finished install of the archive with SHA-256 $2.
installed() {
  [ "$(cat "$1/$STAMP" 2>/dev/null || true)" = "$2" ]
}

# Whether $1 may become an install: it must be absent, empty, or an earlier
# install of ours. Nothing else is ever replaced.
can_install() {
  if [ -e "$1" ] && [ ! -f "$1/$STAMP" ] && { [ ! -d "$1" ] || [ -n "$(ls -A "$1")" ]; }; then
    echo "error: $1 exists and was not put there by build.sh; remove it or use another directory" >&2
    return 1
  fi
}

# Unpacks archive $1 (SHA-256 $2) as directory $3, dropping $4 leading path
# components, and fails unless the files named after that are in it. The
# directory appears finished or not at all.
install_archive() {
  local archive="$1" sha="$2" dir="$3" strip="$4" tmp="$3.partial.$$" f
  shift 4
  can_install "$dir" || return 1
  mkdir -p "$(dirname "$dir")"
  CLEANUP+=("$tmp")
  rm -rf "$tmp"
  mkdir "$tmp" || return 1
  if ! tar -xzf "$archive" -C "$tmp" --strip-components="$strip"; then
    echo "error: failed to unpack $archive" >&2
    return 1
  fi
  for f in "$@"; do
    if [ ! -f "$tmp/$f" ]; then
      echo "error: $archive does not contain $f" >&2
      return 1
    fi
  done
  printf '%s\n' "$sha" > "$tmp/$STAMP" || return 1
  rm -rf "$dir"
  mv "$tmp" "$dir"
}

# Verify a file is a 64-bit Windows PE (PE signature, COFF machine 0x8664)
is_pe64() {
  local f="$1" mz off machine
  [ -f "$f" ] || return 1
  mz="$(od -An -tx2 -N2 -- "$f" 2>/dev/null | tr -d ' \n')" || return 1
  [ "$mz" = "5a4d" ] || return 1
  off="$(od -An -tu4 -j60 -N4 -- "$f" 2>/dev/null | tr -d ' \n')" || return 1
  [[ "$off" =~ ^[0-9]+$ ]] || return 1
  [ "$(od -An -tx1 -j"$off" -N4 -- "$f" 2>/dev/null | tr -d ' \n')" = "50450000" ] || return 1
  machine="$(od -An -tx2 -j$((off + 4)) -N2 -- "$f" 2>/dev/null | tr -d ' \n')" || return 1
  [ "$machine" = "8664" ]
}

# The licence choices an earlier run made: one key=value line each, 1 accepted
# and 0 declined. deps/ is gitignored, like the downloads it describes.
license_state_get() {
  [ -f "$LICENSE_STATE" ] || return 0
  sed -n "s/^$1=\([01]\)$/\1/p" "$LICENSE_STATE" | tail -n 1
}

license_state_set() {
  local key="$1" value="$2" tmp="$LICENSE_STATE.partial.$$"
  mkdir -p "$(dirname "$LICENSE_STATE")" || return 1
  CLEANUP+=("$tmp")
  if [ -f "$LICENSE_STATE" ]; then
    grep -v "^$key=" "$LICENSE_STATE" > "$tmp" || true
  else
    : > "$tmp"
  fi
  printf '%s=%s\n' "$key" "$value" >> "$tmp" || return 1
  mv -f "$tmp" "$LICENSE_STATE"
}

# Whether to download $2 under the licence at $3. $1 is the key the answer is
# saved under; $4 names the variable that answers without a prompt (1 accepts,
# 0 declines). When --prompt-licenses is given, an earlier answer is ignored
# and the question is asked again. Returns 1, downloading nothing, when the
# licence is not accepted.
accept_license() {
  local key="$1" what="$2" licence="$3" var="$4" saved answer
  case "${!var:-}" in
    1)
      license_state_set "$key" 1
      return 0
      ;;
    0)
      license_state_set "$key" 0
      return 1
      ;;
  esac
  if [ "$PROMPT_LICENSES" != 1 ]; then
    saved="$(license_state_get "$key")"
    if [ "$saved" = 1 ]; then
      return 0
    elif [ "$saved" = 0 ]; then
      return 1
    fi
  fi
  if [ ! -t 0 ]; then
    if [ "$PROMPT_LICENSES" = 1 ]; then
      echo "note: $what requires an interactive terminal (or $var=1) to accept $licence" >&2
    fi
    return 1
  fi
  {
    echo "$what"
    echo "Downloading it means accepting the licence: $licence"
    printf 'Accept the licence and download it? [y/N] '
  } >&2
  if ! read -r answer; then
    echo "no answer (not interactive); leaving the licence choice as it was" >&2
    return 1
  fi
  case "$answer" in
    [yY]*)
      license_state_set "$key" 1
      return 0
      ;;
    *)
      license_state_set "$key" 0
      return 1
      ;;
  esac
}

fetch_sdk() {
  if [ "${MSVC_SDK_FETCH:-1}" = "0" ]; then
    return 1
  fi
  if ! accept_license xwin \
      "The MSVC + Windows SDK is not installed (build.sh downloads it with xwin)" \
      "https://go.microsoft.com/fwlink/?LinkId=2086102" \
      XWIN_ACCEPT_LICENSE; then
    return 1
  fi

  local out="$HERE/deps/msvc" tmp="$HERE/deps/msvc.partial.$$"
  if [ -e "$out" ] && ! rmdir "$out" 2>/dev/null; then
    echo "error: $out exists but is not an MSVC/Windows SDK sysroot; remove it or set MSVC_SDK" >&2
    return 1
  fi

  local xwin_bin="${XWIN:-}"
  if [ -n "$xwin_bin" ]; then
    if [ ! -x "$xwin_bin" ]; then
      echo "error: XWIN='$xwin_bin' is not an executable" >&2
      return 1
    fi
  else
    if ! command -v tar >/dev/null 2>&1; then
      echo "error: tar is required to unpack xwin" >&2
      return 1
    fi
    local xwin_arch want xwin_dir archive
    case "$(uname -m)" in
      x86_64|amd64)
        xwin_arch="x86_64-unknown-linux-musl"
        want="${XWIN_SHA256:-d870eb4b2f390878af6da1ccd3cf321d22fcb72720984853b4be732ae597fc88}"
        ;;
      aarch64|arm64)
        xwin_arch="aarch64-unknown-linux-musl"
        want="${XWIN_SHA256:-6d56d28537a86f37aa3d041318898f25ee3100c6b6ec332ad873c28faf37be23}"
        ;;
      *)
        echo "error: no xwin build for '$(uname -m)'; set MSVC_SDK=/path/to/msvc" >&2
        return 1
        ;;
    esac
    xwin_dir="$XWIN_CACHE_DIR/xwin-$XWIN_VERSION-$xwin_arch"
    if ! installed "$xwin_dir" "$want" || [ ! -x "$xwin_dir/xwin" ]; then
      archive="$XWIN_CACHE_DIR/downloads/xwin-$XWIN_VERSION-$xwin_arch.tar.gz"
      fetch_archive \
        "https://github.com/Jake-Shadle/xwin/releases/download/$XWIN_VERSION/xwin-$XWIN_VERSION-$xwin_arch.tar.gz" \
        "$archive" "$want" || return 1
      echo "Extracting xwin..." >&2
      install_archive "$archive" "$want" "$xwin_dir" 1 xwin || return 1
    fi
    xwin_bin="$xwin_dir/xwin"
  fi

  mkdir -p "$HERE/deps"
  CLEANUP+=("$tmp")
  rm -rf "$tmp"
  echo "Fetching MSVC + Windows SDK into $out (first run downloads several hundred MB)..." >&2
  if ! "$xwin_bin" --accept-license \
      --cache-dir "$XWIN_CACHE_DIR/downloads" \
      splat --use-winsysroot-style --preserve-ms-arch-notation \
      --output "$tmp"; then
    echo "error: xwin failed to prepare the MSVC/Windows SDK" >&2
    return 1
  fi
  mv "$tmp" "$out"
}

# A manually installed compiler can be reused without claiming ownership of
# its directory or treating it as a verified download of the pinned archive.
dxc_usable() {
  [ -x "$DXC_DIR/bin/dxc" ] && [ -f "$DXC_DIR/lib/libdxcompiler.so" ] &&
    "$DXC_DIR/bin/dxc" --version >/dev/null 2>&1
}

fetch_dxc() {
  if [ "${DXC_FETCH:-1}" = "0" ]; then
    return 1
  fi
  if ! command -v tar >/dev/null 2>&1; then
    echo "error: tar is required to unpack DXC" >&2
    return 1
  fi
  case "$(uname -m)" in
    x86_64|amd64) ;;
    *)
      echo "error: no prebuilt Linux DXC for '$(uname -m)'; set DXC=/path/to/dxc" >&2
      return 1
      ;;
  esac

  local archive="$HERE/cache/dxc/$DXC_ASSET"
  can_install "$DXC_DIR" || return 1
  fetch_archive "$DXC_URL" "$archive" "$DXC_SHA256" || return 1
  echo "Extracting DXC into $DXC_DIR..." >&2
  install_archive "$archive" "$DXC_SHA256" "$DXC_DIR" 0 bin/dxc lib/libdxcompiler.so
}

# Finds the native Microsoft x64 d3dcompiler_47.dll that larp.exe compiles its host
# ray-tracing shaders with under Wine, and leaves its path in D3DCOMPILER_DLL. A copy the
# user put in $D3DCOMPILER_DIR or bin/ is used as it is. Otherwise, once the licence is
# accepted, the DLL is taken from the official Microsoft.Windows.SDK.CPP NuGet package.
D3DCOMPILER_DLL=""
D3DCOMPILER_DOWNLOAD_FAILED=0
fetch_d3dcompiler() {
  local dest="$D3DCOMPILER_DIR/d3dcompiler_47.dll"
  local stamp="$dest$STAMP" ours=0 cand
  [ -f "$stamp" ] && ours=1
  # Ours and from the pinned package, or the user's own.
  if is_pe64 "$dest" && { [ "$ours" = 0 ] || [ "$(cat "$stamp")" = "$D3DCOMPILER_SHA256" ]; }; then
    D3DCOMPILER_DLL="$dest"
    return 0
  fi
  for cand in "$HERE/bin/d3dcompiler_47.dll" ${DEPLOY_DIR:+"$DEPLOY_DIR/d3dcompiler_47.dll"}; do
    if is_pe64 "$cand"; then
      D3DCOMPILER_DLL="$cand"
      return 0
    fi
  done
  # From here only a download helps; an older download of ours still serves without one.
  if [ "$ours" = 1 ] && is_pe64 "$dest"; then
    D3DCOMPILER_DLL="$dest"
  fi
  if [ "${D3DCOMPILER_FETCH:-1}" = "0" ]; then
    [ -n "$D3DCOMPILER_DLL" ]
    return
  fi
  if ! accept_license d3dcompiler \
      "No native 64-bit d3dcompiler_47.dll was found (host ray tracing needs one under Wine)" \
      "https://aka.ms/WinSDKLicenseURL" \
      D3DCOMPILER_ACCEPT_LICENSE; then
    [ -n "$D3DCOMPILER_DLL" ]
    return
  fi
  D3DCOMPILER_DOWNLOAD_FAILED=1
  if [ -e "$dest" ] && [ "$ours" = 0 ]; then
    echo "error: $dest exists and is not a 64-bit d3dcompiler_47.dll; remove it or set D3DCOMPILER_DIR" >&2
    return 1
  fi

  local archive="$HERE/cache/d3dcompiler/microsoft.windows.sdk.cpp.$D3DCOMPILER_VERSION.nupkg"
  local member="c/Redist/D3D/x64/d3dcompiler_47.dll" tmp="$dest.partial.$$" ok=0
  fetch_archive "$D3DCOMPILER_URL" "$archive" "$D3DCOMPILER_SHA256" || return 1
  mkdir -p "$D3DCOMPILER_DIR" || return 1
  CLEANUP+=("$tmp")
  if command -v unzip >/dev/null 2>&1; then
    unzip -p "$archive" "$member" > "$tmp" 2>/dev/null && ok=1
  elif command -v bsdtar >/dev/null 2>&1; then
    bsdtar -xOf "$archive" "$member" > "$tmp" 2>/dev/null && ok=1
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]))' \
      "$archive" "$member" > "$tmp" 2>/dev/null && ok=1
  else
    echo "error: unzip, bsdtar, or python3 is required to extract d3dcompiler_47.dll" >&2
    return 1
  fi
  if [ "$ok" != 1 ] || ! is_pe64 "$tmp"; then
    echo "error: could not extract a 64-bit $member from $archive" >&2
    return 1
  fi
  # The stamp goes first: a DLL without one would pass for the user's own.
  printf '%s\n' "$D3DCOMPILER_SHA256" > "$stamp" || return 1
  mv -f "$tmp" "$dest" || return 1
  D3DCOMPILER_DLL="$dest"
  D3DCOMPILER_DOWNLOAD_FAILED=0
}

# The FSR runtime AMD ships in its FidelityFX SDK: the loader, the upscaler and
# the frame generator. larp.exe loads them from LARP_FSR_PATH (bin/fsr by
# default); the loader picks FSR 4 on the cards that have it, else FSR 3.1.
FSR_STAMP="FidelityFX SDK v$FSR_VERSION $FSR_LOADER_SHA256 $FSR_UPSCALER_SHA256 $FSR_FRAMEGEN_SHA256"
fsr_present() {
  is_pe64 "$FSR_DIR/amd_fidelityfx_loader_dx12.dll" \
    && is_pe64 "$FSR_DIR/amd_fidelityfx_upscaler_dx12.dll" \
    && is_pe64 "$FSR_DIR/amd_fidelityfx_framegeneration_dx12.dll"
}
fsr_ready() {
  installed "$FSR_DIR" "$FSR_STAMP" && fsr_present
}

# The DLSS model NGX loads for upscaling, from NVIDIA's DLSS SDK.
DLSS_STAMP="DLSS v$DLSS_VERSION $DLSS_SHA256"
dlss_present() {
  is_pe64 "$DLSS_DIR/nvngx_dlss.dll"
}
dlss_ready() {
  installed "$DLSS_DIR" "$DLSS_STAMP" && dlss_present
}

# Leaves URL $1 with SHA-256 $3 at file $2, downloading it unless an identical
# copy is already there.
fetch_file() {
  local url="$1" dest="$2" want="$3" actual
  if [ ! -f "$dest" ] || [ "$(sha256_of "$dest" 2>/dev/null || true)" != "$want" ]; then
    echo "Downloading $url ..." >&2
    download "$url" "$dest" || {
      echo "error: failed to download $url" >&2
      return 1
    }
  fi
  actual="$(sha256_of "$dest" 2>/dev/null || true)"
  if [ "$actual" != "$want" ]; then
    rm -f "$dest"
    echo "error: checksum mismatch for $url (expected $want, got ${actual:-none})" >&2
    return 1
  fi
}

# Writes member $2 of zip $1 to file $3.
extract_zip_member() {
  local archive="$1" member="$2" out="$3" ok=0
  if command -v unzip >/dev/null 2>&1; then
    unzip -p "$archive" "$member" > "$out" 2>/dev/null && ok=1
  elif command -v bsdtar >/dev/null 2>&1; then
    bsdtar -xOf "$archive" "$member" > "$out" 2>/dev/null && ok=1
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import sys, zipfile; sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]))' \
      "$archive" "$member" > "$out" 2>/dev/null && ok=1
  else
    echo "error: unzip, bsdtar, or python3 is required to extract $member" >&2
    return 1
  fi
  if [ "$ok" != 1 ] || [ ! -s "$out" ]; then
    echo "error: could not extract $member from $archive" >&2
    return 1
  fi
}

# Intel XeSS SDK 3.0.2. Only the three redistributable runtime DLLs
# and their notices are copied. The archive digest pins all five files.
XESS_DIR="${XESS_DIR:-$HERE/bin/xess}"
if [[ "$XESS_DIR" != /* ]]; then XESS_DIR="$PWD/$XESS_DIR"; fi
XESS_ASSET="XeSS_SDK_3.0.2.zip"
XESS_URL="https://github.com/intel/xess/releases/download/v3.0.2/$XESS_ASSET"
XESS_SHA256="88b8a373f30e33f3558a77a93e634f11b8132fc3047ea1a8edeead32b8471990"
XESS_FILES=(LICENSE.txt third-party-programs.txt libxess.dll libxell.dll libxess_fg.dll)

xess_complete() {
  local f
  for f in "${XESS_FILES[@]}"; do
    [ -s "$1/$f" ] || return 1
    if [[ "$f" == *.dll ]]; then
      is_pe64 "$1/$f" || return 1
    fi
  done
}

# A partial manual installation can still run SR or FG independently.
# Leave it alone unless --reinstall was requested, including at deployment.
copy_xess() {
  local src="$1" dest="$2" force="$3" f
  xess_complete "$src" || return 1
  [ "$src" -ef "$dest" ] && return 0
  if [ "$force" != 1 ]; then
    for f in "${XESS_FILES[@]}"; do
      if [ -e "$dest/$f" ] && ! cmp -s -- "$src/$f" "$dest/$f"; then
        echo "note: preserving different XeSS files in $dest (use --reinstall to replace)" >&2
        return 0
      fi
    done
  fi
  mkdir -p "$dest" || return 1
  for f in "${XESS_FILES[@]}"; do
    install -m 0644 "$src/$f" "$dest/$f" || return 1
  done
  echo "Installed Intel XeSS files in $dest" >&2
}

fetch_xess() {
  local force="$1" archive="$HERE/cache/xess/$XESS_ASSET" tmp f member
  if [ "$force" != 1 ]; then
    xess_complete "$XESS_DIR" && return 0
    for f in "${XESS_FILES[@]}"; do
      if [ -e "$XESS_DIR/$f" ]; then
        echo "note: incomplete XeSS set in $XESS_DIR, keeping local files (use --reinstall to replace)" >&2
        return 0
      fi
    done
  fi
  if ! accept_license xess \
      "Intel XeSS SDK 3.0.2 (optional upscaling, frame generation and XeLL)" \
      "https://github.com/intel/xess/blob/v3.0.2/LICENSE.txt" XESS_ACCEPT_LICENSE; then
    echo "note: skipping the XeSS download (use --prompt-licenses to revisit the licence)" >&2
    return 0
  fi
  fetch_archive "$XESS_URL" "$archive" "$XESS_SHA256" || return 1
  tmp="$(mktemp -d "$HERE/cache/xess/install.XXXXXXXX")" || return 1
  CLEANUP+=("$tmp")
  for f in "${XESS_FILES[@]}"; do
    member="$f"
    if [[ "$f" == *.dll ]]; then member="bin/$f"; fi
    extract_zip_member "$archive" "$member" "$tmp/$f" || return 1
  done
  copy_xess "$tmp" "$XESS_DIR" "$force"
}

# SR and FG load only from xess/ next to the executable that will run.
deploy_xess() {
  local bin="${DEPLOY_DIR:-${OUT_BIN%/*}}"
  [ -d "$XESS_DIR" ] || return 0
  copy_xess "$XESS_DIR" "$bin/xess" "$REINSTALL" || {
    echo "warning: XeSS deploy needs all three 64-bit DLLs, LICENSE.txt and third-party-programs.txt" >&2
    return 1
  }
}

# Fetches the FSR DLLs into $FSR_DIR. $1=1 replaces an earlier install even
# when its files are present.
fetch_fsr() {
  local force="${1:-0}" tmp="$FSR_DIR.partial.$$" f
  if [ "$force" != 1 ] && fsr_present; then
    fsr_ready || echo "Using FSR files already in $FSR_DIR" >&2
    return 0
  fi
  if ! accept_license fsr \
      "AMD's FidelityFX SDK is not installed (FSR upscaling and frame generation)" \
      "https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/blob/v$FSR_VERSION/docs/license.md" \
      FSR_ACCEPT_LICENSE; then
    echo "note: not downloading the FSR files; the F10 menu will not offer FSR (run ./start.sh --prompt-licenses or ./build.sh --deps-only --prompt-licenses to accept the licence)" >&2
    return 0
  fi
  CLEANUP+=("$tmp")
  rm -rf "$tmp"
  mkdir -p "$(dirname "$tmp")" || return 1
  mkdir "$tmp" || return 1
  fetch_file "$FSR_BASE_URL/amd_fidelityfx_loader_dx12.dll" \
    "$tmp/amd_fidelityfx_loader_dx12.dll" "$FSR_LOADER_SHA256" || return 1
  fetch_file "$FSR_BASE_URL/amd_fidelityfx_upscaler_dx12.dll" \
    "$tmp/amd_fidelityfx_upscaler_dx12.dll" "$FSR_UPSCALER_SHA256" || return 1
  fetch_file "$FSR_BASE_URL/amd_fidelityfx_framegeneration_dx12.dll" \
    "$tmp/amd_fidelityfx_framegeneration_dx12.dll" "$FSR_FRAMEGEN_SHA256" || return 1
  for f in amd_fidelityfx_loader_dx12.dll amd_fidelityfx_upscaler_dx12.dll amd_fidelityfx_framegeneration_dx12.dll; do
    if ! is_pe64 "$tmp/$f"; then
      echo "error: the fetched $f is not a 64-bit Windows DLL" >&2
      return 1
    fi
  done
  # The folder also holds Proton's amdxcffx64.dll for --fsr4-fg: replace only
  # the files fetched here, leaving anything else in place.
  mkdir -p "$FSR_DIR" || return 1
  rm -f "$FSR_DIR/$STAMP"
  for f in amd_fidelityfx_loader_dx12.dll amd_fidelityfx_upscaler_dx12.dll amd_fidelityfx_framegeneration_dx12.dll; do
    install -m 0644 "$tmp/$f" "$FSR_DIR/$f" || return 1
  done
  printf '%s\n' "$FSR_STAMP" > "$FSR_DIR/$STAMP" || return 1
  echo "Fetched AMD FidelityFX SDK v$FSR_VERSION into $FSR_DIR" >&2
}

# Fetches NVIDIA's DLSS model into $DLSS_DIR. $1=1 replaces an earlier install
# even when its file is present.
fetch_dlss() {
  local force="${1:-0}" tmp="$DLSS_DIR.partial.$$" archive="$HERE/cache/dlss/$DLSS_ASSET"
  if [ "$force" != 1 ] && dlss_present; then
    dlss_ready || echo "Using DLSS files already in $DLSS_DIR" >&2
    return 0
  fi
  if ! accept_license dlss \
      "NVIDIA's DLSS model is not installed (DLSS upscaling)" \
      "https://github.com/NVIDIA/DLSS/blob/v$DLSS_VERSION/LICENSE.txt" \
      DLSS_ACCEPT_LICENSE; then
    echo "note: not downloading the DLSS model; the F10 menu will not offer DLSS (run ./start.sh --prompt-licenses or ./build.sh --deps-only --prompt-licenses to accept the licence)" >&2
    return 0
  fi
  fetch_archive "$DLSS_URL" "$archive" "$DLSS_SHA256" || return 1
  CLEANUP+=("$tmp")
  rm -rf "$tmp"
  mkdir -p "$(dirname "$tmp")" || return 1
  mkdir "$tmp" || return 1
  extract_zip_member "$archive" "$DLSS_MEMBER" "$tmp/nvngx_dlss.dll" || return 1
  if ! is_pe64 "$tmp/nvngx_dlss.dll" \
      || [ "$(sha256_of "$tmp/nvngx_dlss.dll" 2>/dev/null || true)" != "$DLSS_DLL_SHA256" ]; then
    echo "error: $DLSS_MEMBER in $archive is not the pinned 64-bit nvngx_dlss.dll" >&2
    return 1
  fi
  # Other models a user put here stay.
  mkdir -p "$DLSS_DIR" || return 1
  rm -f "$DLSS_DIR/$STAMP"
  install -m 0644 "$tmp/nvngx_dlss.dll" "$DLSS_DIR/nvngx_dlss.dll" || return 1
  printf '%s\n' "$DLSS_STAMP" > "$DLSS_DIR/$STAMP" || return 1
  echo "Fetched NVIDIA DLSS v$DLSS_VERSION into $DLSS_DIR" >&2
}

# Streamline, which DLSS frame generation and Reflex through it run on: the
# interposer, the plugins the layer asks for (DLSS-G, Reflex, PCL) and the
# DLSS-G model. larp.exe looks in LARP_STREAMLINE_DIR, else bin/streamline.
STREAMLINE_STAMP="Streamline v$STREAMLINE_VERSION $STREAMLINE_SHA256"
streamline_present() {
  is_pe64 "$STREAMLINE_DIR/sl.interposer.dll" \
    && is_pe64 "$STREAMLINE_DIR/sl.common.dll" \
    && is_pe64 "$STREAMLINE_DIR/sl.dlss_g.dll" \
    && is_pe64 "$STREAMLINE_DIR/sl.reflex.dll" \
    && is_pe64 "$STREAMLINE_DIR/sl.pcl.dll" \
    && is_pe64 "$STREAMLINE_DIR/nvngx_dlssg.dll" \
    && is_pe64 "$STREAMLINE_DIR/nvngx_dlssd.dll"
}
streamline_ready() {
  installed "$STREAMLINE_DIR" "$STREAMLINE_STAMP" && streamline_present
}

# Fetches NVIDIA's Streamline files into $STREAMLINE_DIR. $1=1 replaces an
# earlier install even when its files are present.
fetch_streamline() {
  local force="${1:-0}" tmp="$STREAMLINE_DIR.partial.$$" archive="$HERE/cache/streamline/$STREAMLINE_ASSET" f
  if [ "$force" != 1 ] && streamline_present; then
    streamline_ready || echo "Using Streamline files already in $STREAMLINE_DIR" >&2
    return 0
  fi
  if ! accept_license streamline \
      "NVIDIA's Streamline is not installed (DLSS frame generation and Reflex through it)" \
      "https://github.com/NVIDIA-RTX/Streamline/blob/v$STREAMLINE_VERSION/license.txt" \
      STREAMLINE_ACCEPT_LICENSE; then
    echo "note: not downloading Streamline; DLSS frame generation will not be offered and Reflex is the driver's own (run ./start.sh --prompt-licenses or ./build.sh --deps-only --prompt-licenses to accept the licence)" >&2
    return 0
  fi
  fetch_archive "$STREAMLINE_URL" "$archive" "$STREAMLINE_SHA256" || return 1
  CLEANUP+=("$tmp")
  rm -rf "$tmp"
  mkdir -p "$(dirname "$tmp")" || return 1
  mkdir "$tmp" || return 1
  for f in sl.interposer.dll sl.common.dll sl.dlss.dll sl.dlss_d.dll sl.dlss_g.dll \
      sl.deepdvc.dll sl.directsr.dll sl.nis.dll sl.nvperf.dll sl.pcl.dll sl.reflex.dll \
      nvngx_dlssd.dll nvngx_dlssg.dll NvLowLatencyVk.dll; do
    extract_zip_member "$archive" "bin/x64/$f" "$tmp/$f" || return 1
    if ! is_pe64 "$tmp/$f"; then
      echo "error: bin/x64/$f in $archive is not a 64-bit Windows DLL" >&2
      return 1
    fi
  done
  # Other models or plugins a user put here stay.
  mkdir -p "$STREAMLINE_DIR" || return 1
  rm -f "$STREAMLINE_DIR/$STAMP"
  for f in sl.interposer.dll sl.common.dll sl.dlss.dll sl.dlss_d.dll sl.dlss_g.dll \
      sl.deepdvc.dll sl.directsr.dll sl.nis.dll sl.nvperf.dll sl.pcl.dll sl.reflex.dll \
      nvngx_dlssd.dll nvngx_dlssg.dll NvLowLatencyVk.dll; do
    install -m 0644 "$tmp/$f" "$STREAMLINE_DIR/$f" || return 1
  done
  printf '%s\n' "$STREAMLINE_STAMP" > "$STREAMLINE_DIR/$STAMP" || return 1
  echo "Fetched NVIDIA Streamline v$STREAMLINE_VERSION into $STREAMLINE_DIR" >&2
}

# What the F10 menu's upscaler, frame generator and Reflex rows need. Each is
# optional and its licence is asked for before it is downloaded.
fetch_f10_files() {
  fetch_xess "$REINSTALL" || echo "warning: could not install the optional XeSS runtime" >&2
  fetch_fsr "$REINSTALL" || echo "warning: FSR files are not installed; FSR will not be offered in the F10 menu" >&2
  fetch_dlss "$REINSTALL" || echo "warning: DLSS files are not installed; DLSS will not be offered in the F10 menu" >&2
  fetch_streamline "$REINSTALL" \
    || echo "warning: Streamline files are not installed; DLSS frame generation will not be offered and Reflex is the driver's own" >&2
}

# Copies the .dll files of folder $1 into $2, unless they are already there.
deploy_dlls() {
  local src="$1" dest="$2" f found=0
  [ -d "$src" ] || return 0
  mkdir -p "$dest" || return 1
  [ "$(cd "$src" && pwd -P)" = "$(cd "$dest" && pwd -P)" ] && return 0
  for f in "$src"/*.dll; do
    [ -f "$f" ] || continue
    install -m 0644 "$f" "$dest/$(basename "$f")" || return 1
    found=1
  done
  [ "$found" = 0 ] || echo "Deployed to: $dest"
}

# Settled before the SDK and DXC downloads, so a missing DLL stops the build early. A DLL the
# launcher is told to use (D3DCOMPILER_47, which `launch-linux.sh --rebuild` passes on) settles
# it here as it does there. Its path is made absolute: the deploy step runs from $HERE.
if [ -n "${D3DCOMPILER_47:-}" ]; then
  if ! is_pe64 "$D3DCOMPILER_47"; then
    echo "error: D3DCOMPILER_47='$D3DCOMPILER_47' is not a 64-bit Windows PE DLL" >&2
    exit 1
  fi
  D3DCOMPILER_DLL="$(cd "$(dirname "$D3DCOMPILER_47")" && pwd)/$(basename "$D3DCOMPILER_47")"
else
  fetch_d3dcompiler || true
fi
if [ "$DEPS_ONLY" = 1 ]; then
  if [ "$D3DCOMPILER_DOWNLOAD_FAILED" = 1 ]; then
    echo "error: could not fetch a native d3dcompiler_47.dll (see docs/LINUX-GUIDE.md). Check the download and run ./build.sh --deps-only again, or run with D3DCOMPILER_FETCH=0 to skip it." >&2
    exit 1
  elif [ -n "$D3DCOMPILER_DLL" ]; then
    echo "Using native d3dcompiler_47: $D3DCOMPILER_DLL" >&2
  elif [ "${D3DCOMPILER_FETCH:-1}" = "0" ]; then
    echo "warning: skipping native d3dcompiler_47.dll (D3DCOMPILER_FETCH=0); under Wine, host ray tracing will be off. See docs/LINUX-GUIDE.md" >&2
  else
    echo "note: skipping native d3dcompiler_47.dll; under Wine, host ray tracing needs one (run ./start.sh --prompt-licenses or ./build.sh --deps-only --prompt-licenses to revisit the licence)" >&2
  fi
  fetch_f10_files
  if [ -n "$DEPLOY_DIR" ]; then
    mkdir -p "$DEPLOY_DIR"
    if [ -n "${D3DCOMPILER_DLL:-}" ] && [ -f "$D3DCOMPILER_DLL" ]; then
      if [ ! "$D3DCOMPILER_DLL" -ef "$DEPLOY_DIR/d3dcompiler_47.dll" ]; then
        install -m 0644 "$D3DCOMPILER_DLL" "$DEPLOY_DIR/d3dcompiler_47.dll"
      fi
      echo "Deployed to: $DEPLOY_DIR/d3dcompiler_47.dll"
    fi
    deploy_dlls "$FSR_DIR" "$DEPLOY_DIR/fsr" || echo "warning: could not deploy the FSR files to $DEPLOY_DIR/fsr" >&2
    deploy_dlls "$DLSS_DIR" "$DEPLOY_DIR/dlss" || echo "warning: could not deploy the DLSS files to $DEPLOY_DIR/dlss" >&2
    deploy_dlls "$STREAMLINE_DIR" "$DEPLOY_DIR/streamline" \
      || echo "warning: could not deploy the Streamline files to $DEPLOY_DIR/streamline" >&2
    deploy_xess || echo "warning: XeSS files were not deployed beside the executable" >&2
  elif [ -d "$XESS_DIR" ] && xess_complete "$XESS_DIR"; then
    TARGET_DIR="${CARGO_TARGET_DIR:-$HERE/target}"
    for cand in \
      "$HERE/bin/larp.exe" \
      "$TARGET_DIR/x86_64-pc-windows-msvc/release/larp.exe" \
      "$TARGET_DIR/x86_64-pc-windows-msvc/diag/larp.exe"; do
      if [ -f "$cand" ]; then
        copy_xess "$XESS_DIR" "$(dirname "$cand")/xess" "$REINSTALL" \
          || echo "warning: XeSS files were not deployed beside $cand" >&2
      fi
    done
  fi
  exit 0
fi
if [ -n "$D3DCOMPILER_DLL" ]; then
  echo "Using native d3dcompiler_47: $D3DCOMPILER_DLL" >&2
elif [ "${D3DCOMPILER_FETCH:-1}" = "0" ]; then
  echo "warning: building without a native d3dcompiler_47.dll (D3DCOMPILER_FETCH=0); under Wine, host ray tracing will be off. See docs/LINUX-GUIDE.md" >&2
elif [ "${D3DCOMPILER_ACCEPT_LICENSE:-}" = "1" ] || [ "$(license_state_get d3dcompiler)" = "1" ]; then
  echo "error: could not fetch a native d3dcompiler_47.dll (see docs/LINUX-GUIDE.md). Check the download and run ./build.sh again, or run with D3DCOMPILER_FETCH=0 to build without it." >&2
  exit 1
else
  cat >&2 <<EOF
error: no native 64-bit d3dcompiler_47.dll in $D3DCOMPILER_DIR, $HERE/bin${DEPLOY_DIR:+, or $DEPLOY_DIR}.
Under Wine, larp.exe needs one for host ray tracing; without it, lighting is degraded.
build.sh can download it from Microsoft's Microsoft.Windows.SDK.CPP package. That requires
accepting the Windows SDK License Terms:
  https://aka.ms/WinSDKLicenseURL
To accept them and download, run again with ./build.sh --prompt-licenses
(or set D3DCOMPILER_ACCEPT_LICENSE=1).
To build without it, run again with D3DCOMPILER_FETCH=0.
Or copy your own 64-bit d3dcompiler_47.dll into $HERE/bin, or name it with
D3DCOMPILER_47=/path/to/d3dcompiler_47.dll (see docs/LINUX-GUIDE.md).
EOF
  exit 1
fi

if [ -n "${MSVC_SDK:-}" ] && [ ! -d "$MSVC_SDK" ]; then
  echo "error: MSVC_SDK='$MSVC_SDK' is not a directory" >&2
  exit 1
fi
SDK="$(find_sdk || true)"
if [ -z "$SDK" ]; then
  if fetch_sdk; then
    SDK="$(find_sdk || true)"
  fi
fi
if [ -z "$SDK" ] || [ ! -d "$SDK" ]; then
  echo "error: could not find MSVC/Windows SDK sysroot. Set MSVC_SDK=/path/to/msvc, run ./build.sh --prompt-licenses, or set XWIN_ACCEPT_LICENSE=1 to download one." >&2
  exit 1
fi
if ! sdk_layout_ok "$SDK"; then
  cat >&2 <<EOF
error: $SDK is not laid out for /winsysroot: it needs VC/Tools/MSVC/<version>/lib/x64
and "Windows Kits/10". Plain "xwin splat" makes a crt/ + sdk/ layout that does not build.
Recreate it with:
  xwin --accept-license splat --use-winsysroot-style --preserve-ms-arch-notation --output "$SDK"
or delete it (and unset MSVC_SDK) and run ./build.sh --prompt-licenses (or XWIN_ACCEPT_LICENSE=1 ./build.sh) to download it into deps/msvc.
EOF
  exit 1
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$HERE/target}"
export CARGO_TARGET_DIR="$TARGET_DIR"
SHADER_OUT="$HERE/target/shader-replace"

# A DXC that an earlier run downloaded serves like an installed one, unless
# precompiled shaders were asked for.
if [ -z "${DXC:-}" ] && [ -z "${SHADER_REPLACE_DIR:-}" ] && ! command -v dxc >/dev/null 2>&1 && dxc_usable; then
  DXC="$DXC_DIR/bin/dxc"
  export DXC
fi

# Use an existing dxc when available; otherwise seed precompiled replacement
# shaders, and only download DXC when neither is available.
# (apps/larp/build.rs reads $HERE/target/shader-replace regardless of CARGO_TARGET_DIR)
shader_sources_hash() {
  (
    cd "$HERE" || exit 1
    local list="" line="" broken=""
    if [ -e shaders ] || [ -L shaders ]; then
      [ -d shaders ] || exit 1
      broken="$(find -L shaders -type l \( -name '*.hlsl' -o -name '*.hlsli' -o -name '*.h' -o -name '*.views' -o -name '*.interface' \))" || exit 1
      [ -z "$broken" ] || exit 1
      line="$(find -L shaders -type f \( -name '*.hlsl' -o -name '*.hlsli' -o -name '*.h' -o -name '*.views' -o -name '*.interface' \))" || exit 1
      [ -z "$line" ] || list+="$line"$'\n'
    fi
    if [ -e crates/larp-gpu/src/hdr/renodx ] || [ -L crates/larp-gpu/src/hdr/renodx ]; then
      [ -d crates/larp-gpu/src/hdr/renodx ] || exit 1
      broken="$(find -L crates/larp-gpu/src/hdr/renodx -type l \( -name '*.hlsl' -o -name '*.hlsli' -o -name '*.h' \))" || exit 1
      [ -z "$broken" ] || exit 1
      line="$(find -L crates/larp-gpu/src/hdr/renodx -type f \( -name '*.hlsl' -o -name '*.hlsli' -o -name '*.h' \))" || exit 1
      [ -z "$line" ] || list+="$line"$'\n'
    fi
    if [ -e apps/larp/build.rs ] || [ -L apps/larp/build.rs ]; then
      [ -f apps/larp/build.rs ] || exit 1
      list+=$'apps/larp/build.rs\n'
    fi
    list="$(printf '%s' "$list" | LC_ALL=C sort)" || exit 1
    local hashes="" rel h
    while IFS= read -r rel; do
      [ -n "$rel" ] || continue
      h="$(sha256sum -- "$rel")" || exit 1
      hashes+="$h"$'\n'
    done <<< "$list"
    h="$(printf '%s' "$hashes" | sha256sum)" || exit 1
    printf '%s\n' "${h%% *}"
  )
}

prune_shader_orphans() {
  local dst base src_ok
  shopt -s nullglob
  if [ -d "$SHADER_OUT" ] && [ ! -L "$SHADER_OUT" ]; then
    for dst in "$SHADER_OUT"/*.dxil "$SHADER_OUT"/*.views "$SHADER_OUT"/*.interface; do
      [ -f "$dst" ] || continue
      base="$(basename "$dst")"
      case "$base" in
        *.packed.2m.dxil) src_ok="$HERE/shaders/replace/${base%.packed.2m.dxil}.hlsl" ;;
        *.packed.dxil)    src_ok="$HERE/shaders/replace/${base%.packed.dxil}.hlsl" ;;
        *.ss4x.2m.dxil)   src_ok="$HERE/shaders/replace/${base%.ss4x.2m.dxil}.hlsl" ;;
        *.ss4x.dxil)      src_ok="$HERE/shaders/replace/${base%.ss4x.dxil}.hlsl" ;;
        *.2m.dxil)        src_ok="$HERE/shaders/replace/${base%.2m.dxil}.hlsl" ;;
        *.dxil)           src_ok="$HERE/shaders/replace/${base%.dxil}.hlsl" ;;
        *.views|*.interface) src_ok="$HERE/shaders/replace/$base" ;;
        *)                src_ok="" ;;
      esac
      if [ -n "$src_ok" ] && [ ! -f "$src_ok" ]; then
        rm -f -- "$dst"
      fi
    done
  fi
  if [ -d "$SHADER_OUT" ] && [ ! -L "$SHADER_OUT" ] && [ -d "$SHADER_OUT/rr_bypass" ] && [ ! -L "$SHADER_OUT/rr_bypass" ]; then
    if [ -d "$HERE/shaders/replace/rr_bypass" ]; then
      for dst in "$SHADER_OUT/rr_bypass"/*.dxil "$SHADER_OUT/rr_bypass"/*.primary.sha256; do
        [ -f "$dst" ] || continue
        base="$(basename "$dst")"
        if [ "${base%.dxil}" != "$base" ]; then
          [ -f "$HERE/shaders/replace/rr_bypass/${base%.dxil}.hlsl" ] || rm -f -- "$dst"
        elif [ "${base%.primary.sha256}" != "$base" ]; then
          [ -f "$HERE/shaders/replace/rr_bypass/${base%.primary.sha256}.hlsl" ] || rm -f -- "$dst"
        fi
      done
    else
      for dst in "$SHADER_OUT/rr_bypass"/*.dxil "$SHADER_OUT/rr_bypass"/*.primary.sha256; do
        [ -f "$dst" ] || continue
        rm -f -- "$dst"
      done
      rmdir "$SHADER_OUT/rr_bypass" 2>/dev/null || true
    fi
  fi
  shopt -u nullglob
}

shader_out_has_managed() {
  local f
  shopt -s nullglob
  for f in "$SHADER_OUT"/*.dxil "$SHADER_OUT"/*.views "$SHADER_OUT"/*.interface "$SHADER_OUT/rr_bypass"/*.dxil "$SHADER_OUT/rr_bypass"/*.primary.sha256; do
    if [ -f "$f" ] || [ -L "$f" ]; then
      shopt -u nullglob
      return 0
    fi
  done
  shopt -u nullglob
  return 1
}

shader_outputs_hash() {
  local dir="$1"
  [ -d "$dir" ] || return 1
  (
    cd "$dir" || exit 1
    local list="" line="" broken=""
    broken="$(find -L . -maxdepth 1 -type l \( -name '*.dxil' -o -name '*.views' -o -name '*.interface' \))" || exit 1
    [ -z "$broken" ] || exit 1
    line="$(find -L . -maxdepth 1 -type f \( -name '*.dxil' -o -name '*.views' -o -name '*.interface' \) -printf '%P\n')" || exit 1
    [ -z "$line" ] || list+="$line"$'\n'
    if [ -e rr_bypass ] || [ -L rr_bypass ]; then
      [ -d rr_bypass ] || exit 1
      broken="$(find -L rr_bypass -maxdepth 1 -type l \( -name '*.dxil' -o -name '*.primary.sha256' \))" || exit 1
      [ -z "$broken" ] || exit 1
      line="$(find -L rr_bypass -maxdepth 1 -type f \( -name '*.dxil' -o -name '*.primary.sha256' \) -printf 'rr_bypass/%P\n')" || exit 1
      [ -z "$line" ] || list+="$line"$'\n'
    fi
    [ -n "$list" ] || exit 1
    list="$(printf '%s' "$list" | LC_ALL=C sort)" || exit 1
    local hashes="" rel h
    while IFS= read -r rel; do
      [ -n "$rel" ] || continue
      h="$(sha256sum -- "$rel")" || exit 1
      hashes+="$h"$'\n'
    done <<< "$list"
    h="$(printf '%s' "$hashes" | sha256sum)" || exit 1
    printf '%s\n' "${h%% *}"
  )
}

shader_manifest_valid() {
  local dir="$1" expected_src="$2" manifest="$1/.sources.sha256"
  local got_src="" got_out="" expected_out=""
  [ -n "$expected_src" ] && [ -f "$manifest" ] || return 1
  {
    IFS= read -r got_src || true
    IFS= read -r got_out || true
  } < "$manifest"
  [ "$got_src" = "$expected_src" ] && [ -n "$got_out" ] || return 1
  expected_out="$(shader_outputs_hash "$dir")" || return 1
  [ "$got_out" = "$expected_out" ]
}

write_shader_manifest() {
  local dir="$1" expected_src="$2" manifest="$1/.sources.sha256"
  local expected_out="" cur_src="" cur_out=""
  [ -n "$expected_src" ] && [ -d "$dir" ] || return 1
  expected_out="$(shader_outputs_hash "$dir")" || return 1
  if [ -f "$manifest" ]; then
    {
      IFS= read -r cur_src || true
      IFS= read -r cur_out || true
    } < "$manifest"
    if [ "$cur_src" = "$expected_src" ] && [ "$cur_out" = "$expected_out" ]; then
      return 0
    fi
  fi
  printf '%s\n%s\n' "$expected_src" "$expected_out" > "$manifest"
}

EXPECTED_SHADER_HASH="$(shader_sources_hash)"
SEED_MATCHES_SOURCES=0
SEED_COMPLETE=0
CAN_CERTIFY_SHADERS=0

if [ -z "${DXC:-}" ] && ! command -v dxc >/dev/null 2>&1; then
  SHADERS_SRC=""
  for cand in \
    "${SHADER_REPLACE_DIR:-}" \
    "$HERE/shader-replace" \
    "$HERE/../bin/shader-replace"; do
    if [ -n "$cand" ] && [ -d "$cand" ] && ls "$cand"/*.dxil >/dev/null 2>&1; then
      SHADERS_SRC="$cand"
      break
    fi
  done
  HLSL_DIRTY=0
  if command -v git >/dev/null 2>&1 && git -C "$HERE" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    if [ -n "$(git -C "$HERE" status --porcelain -- shaders crates/larp-gpu/src/hdr/renodx apps/larp/build.rs 2>/dev/null || true)" ]; then
      HLSL_DIRTY=1
    fi
  fi
  if [ -n "$SHADERS_SRC" ] && [ "$HLSL_DIRTY" -eq 0 ] && shader_manifest_valid "$SHADERS_SRC" "$EXPECTED_SHADER_HASH"; then
    SEED_MATCHES_SOURCES=1
  fi
  if [ "$SEED_MATCHES_SOURCES" -eq 1 ]; then
    mkdir -p "$SHADER_OUT"
    SEED_COMPLETE=1
    NEWEST_SRC=""
    while IFS= read -r -d '' f; do
      if [ -z "$NEWEST_SRC" ] || [ "$f" -nt "$NEWEST_SRC" ]; then NEWEST_SRC="$f"; fi
    done < <(
      [ -d "$HERE/shaders" ] && find -L "$HERE/shaders" -type f -print0
      [ -d "$HERE/crates/larp-gpu/src/hdr/renodx" ] && find -L "$HERE/crates/larp-gpu/src/hdr/renodx" -type f -print0
      [ -f "$HERE/apps/larp/build.rs" ] && printf '%s\0' "$HERE/apps/larp/build.rs"
    )
    shopt -s nullglob
    for f in "$SHADERS_SRC"/*; do
      [ -f "$f" ] || continue
      dst="$SHADER_OUT/$(basename "$f")"
      if [[ "$dst" == *.dxil ]]; then
        # Preserve the seed's age and any newer local build so a differing
        # locally compiled DXIL is never clobbered or falsely refreshed.
        if [ ! -f "$dst" ] || { [ "$f" -nt "$dst" ] && ! cmp -s "$f" "$dst"; }; then
          cp -p "$f" "$dst"
        fi
        # A differing local variant must pass preflight on its own timestamp.
        if ! cmp -s "$f" "$dst"; then
          SEED_COMPLETE=0
          continue
        fi
      elif [ ! -f "$dst" ] || ! cmp -s "$f" "$dst"; then
        cp "$f" "$dst"
      fi
      # Fresh git checkouts give shader sources/build.rs newer mtimes than
      # precompiled .dxil files; refresh timestamps now that .sources.sha256
      # matches the current sources, sidecars, shared includes, and build.rs.
      if [ -n "$NEWEST_SRC" ] &&
         { [ "$NEWEST_SRC" -nt "$dst" ] ||
           { [[ "$dst" == *.packed.dxil || "$dst" == *.packed.2m.dxil ]] && [ "$HERE/shaders/replace" -nt "$dst" ]; }; }; then
        touch "$dst"
      fi
    done
    if [ -d "$HERE/shaders/replace/rr_bypass" ]; then
      mkdir -p "$SHADER_OUT/rr_bypass"
      if [ -d "$SHADERS_SRC/rr_bypass" ]; then
        for f in "$SHADERS_SRC/rr_bypass"/*.dxil "$SHADERS_SRC/rr_bypass"/*.primary.sha256; do
          [ -f "$f" ] || continue
          base="$(basename "$f")"
          stem="${base%.dxil}"
          if [ "$stem" = "$base" ]; then
            stem="${base%.primary.sha256}"
          fi
          [ -f "$HERE/shaders/replace/rr_bypass/${stem}.hlsl" ] || continue
          dst="$SHADER_OUT/rr_bypass/$base"
          if [ ! -f "$dst" ] || { [ "$f" -nt "$dst" ] && ! cmp -s "$f" "$dst"; }; then
            cp -p "$f" "$dst"
          fi
          if ! cmp -s "$f" "$dst"; then
            SEED_COMPLETE=0
            continue
          fi
          if [ "${base%.dxil}" != "$base" ] && [ -n "$NEWEST_SRC" ] && [ "$NEWEST_SRC" -nt "$dst" ]; then
            touch "$dst"
          fi
        done
      fi
    fi
    shopt -u nullglob
    prune_shader_orphans
    shopt -s nullglob
    # Any remaining managed file in $SHADER_OUT absent from $SHADERS_SRC means
    # the output directory does not match the verified seed 1-to-1.
    for dst in "$SHADER_OUT"/*.dxil "$SHADER_OUT"/*.views "$SHADER_OUT"/*.interface; do
      [ -f "$dst" ] || continue
      if [ ! -f "$SHADERS_SRC/$(basename "$dst")" ]; then
        SEED_COMPLETE=0
      fi
    done
    if [ -d "$SHADER_OUT/rr_bypass" ]; then
      for dst in "$SHADER_OUT/rr_bypass"/*.dxil "$SHADER_OUT/rr_bypass"/*.primary.sha256; do
        [ -f "$dst" ] || continue
        if [ ! -f "$SHADERS_SRC/rr_bypass/$(basename "$dst")" ]; then
          SEED_COMPLETE=0
        fi
      done
    fi
    shopt -u nullglob
    if [ "$SEED_COMPLETE" -eq 0 ] || { [ -f "$SHADER_OUT/.sources.sha256" ] && ! shader_manifest_valid "$SHADER_OUT" "$EXPECTED_SHADER_HASH"; }; then
      rm -f -- "$SHADER_OUT/.sources.sha256"
    fi
  else
    prune_shader_orphans
    if [ -f "$SHADER_OUT/.sources.sha256" ] && ! shader_manifest_valid "$SHADER_OUT" "$EXPECTED_SHADER_HASH"; then
      rm -f -- "$SHADER_OUT/.sources.sha256"
    fi
    if [ -n "$SHADERS_SRC" ]; then
      if [ "$HLSL_DIRTY" -eq 1 ]; then
        echo "warning: shader sources or apps/larp/build.rs have local edits and dxc is unavailable; ignoring precompiled shaders in $SHADERS_SRC" >&2
      else
        echo "warning: precompiled shaders in $SHADERS_SRC lack a matching .sources.sha256; ignoring unverified seed" >&2
      fi
    fi
    if [ -d "$SHADER_OUT" ] && ls "$SHADER_OUT"/*.dxil >/dev/null 2>&1; then
      : # Existing locally compiled shaders are already present; stale_replacement will verify freshness.
    elif fetch_dxc; then
      DXC="$DXC_DIR/bin/dxc"
      export DXC
      echo "Using DXC: $DXC" >&2
    else
      echo "error: dxc is not installed, could not be downloaded, and no matching precompiled shader-replace directory was found." >&2
      echo "Set DXC=/path/to/dxc, SHADER_REPLACE_DIR=/path/to/shader-replace, or allow automatic fetch with DXC_FETCH=1." >&2
      exit 1
    fi
  fi
fi

# Match apps/larp/build.rs. Each replacement needs its own DXIL, and
# shared includes (including RenoDX) or apps/larp/build.rs can invalidate every replacement.
stale_replacement() {
  local src out include="" f sub rel
  while IFS= read -r -d '' f; do
    if [ -z "$include" ] || [ "$f" -nt "$include" ]; then include="$f"; fi
  done < <(
    find -L "$HERE/shaders" -type f \( -name '*.hlsli' -o -name '*.h' \) -print0
    find -L "$HERE/crates/larp-gpu/src/hdr/renodx" -type f \( -name '*.hlsli' -o -name '*.h' -o -name '*.hlsl' \) -print0
    [ -f "$HERE/apps/larp/build.rs" ] && printf '%s\0' "$HERE/apps/larp/build.rs"
  )
  for sub in "" "rr_bypass/"; do
    for src in "$HERE/shaders/replace/${sub}"*.hlsl; do
      [ -f "$src" ] || continue
      f="${src##*/}"
      rel="${sub}${f}"
      # Skip explicit .packed.hlsl siblings here; they are checked under their primary entry.
      if [[ "$rel" == *.packed.hlsl ]]; then
        continue
      fi
      out="$SHADER_OUT/${rel%.hlsl}.dxil"
      if [ ! -s "$out" ] || [ "$src" -nt "$out" ] || { [ -n "$include" ] && [ "$include" -nt "$out" ]; }; then
        printf '%s\n' "$rel"
        return 0
      fi
      if [ -z "$sub" ]; then
        out="$SHADER_OUT/${rel%.hlsl}.2m.dxil"
        if [ ! -s "$out" ] || [ "$src" -nt "$out" ] || { [ -n "$include" ] && [ "$include" -nt "$out" ]; }; then
          printf '%s\n' "$rel (2m)"
          return 0
        fi
      fi
      # A packed sibling takes precedence over the primary's #ifdef.
      # Directory changes cover switching back after deleting a sibling.
      if [[ "$rel" =~ ^[0-9a-f]{16}\.(pixel|vertex|mesh)\.hlsl$ ]]; then
        local packed_src="$src"
        if [ -f "${src%.hlsl}.packed.hlsl" ]; then
          packed_src="${src%.hlsl}.packed.hlsl"
        elif ! grep -qF LARP_PACKED_HALVES "$src"; then
          continue
        fi
        for variant in "packed" "packed.2m"; do
          out="$SHADER_OUT/${rel%.hlsl}.${variant}.dxil"
          if [ ! -s "$out" ] || [ "$packed_src" -nt "$out" ] || [ "$HERE/shaders/replace" -nt "$out" ] ||
             { [ -n "$include" ] && [ "$include" -nt "$out" ]; }; then
            printf '%s\n' "$rel ($variant)"
            return 0
          fi
        done
      fi
      if [[ "$rel" =~ ^[0-9a-f]{16}\.compute\.hlsl$ ]] && grep -qF LARP_SUN_SUPERSAMPLE "$src"; then
        for variant in "ss4x" "ss4x.2m"; do
          out="$SHADER_OUT/${rel%.hlsl}.${variant}.dxil"
          if [ ! -s "$out" ] || [ "$src" -nt "$out" ] ||
             { [ -n "$include" ] && [ "$include" -nt "$out" ]; }; then
            printf '%s\n' "$rel ($variant)"
            return 0
          fi
        done
      fi
    done
  done
  return 1
}

# Precompiled replacements can spare DXC only while they are current.
# The separate HDR present pass is always built from source.
if [ -z "${DXC:-}" ] && ! command -v dxc >/dev/null 2>&1; then
  if { dxc_usable || fetch_dxc; } && "$DXC_DIR/bin/dxc" --version >/dev/null 2>&1; then
    DXC="$DXC_DIR/bin/dxc"
    export DXC
    echo "Using DXC for the HDR present pass: $DXC" >&2
  else
    reason="the DXC download or compiler check failed (see above)"
    if [ "${DXC_FETCH:-1}" = 0 ]; then reason="DXC_FETCH=0"; fi
    if stale="$(stale_replacement)"; then
      echo "error: $stale needs recompilation but there is no working dxc ($reason). Set DXC=/path/to/dxc or enable DXC_FETCH=1." >&2
      exit 1
    fi
    if [ "${SEED_MATCHES_SOURCES:-0}" -eq 1 ] && [ "${SEED_COMPLETE:-0}" -eq 1 ] && [ -n "${EXPECTED_SHADER_HASH:-}" ]; then
      write_shader_manifest "$SHADER_OUT" "$EXPECTED_SHADER_HASH"
    fi
    echo "warning: no working dxc ($reason). Replacement shaders are current. Building without HDR output." >&2
  fi
fi

# Only certify $SHADER_OUT/.sources.sha256 after a DXC build when every output's
# provenance is guaranteed: either $SHADER_OUT had no pre-existing managed outputs
# (so build.rs writes everything fresh), a verified seed matched 1-to-1, or an
# existing .sources.sha256 already matched both $EXPECTED_SHADER_HASH and every
# managed output file currently in $SHADER_OUT.
if [ -n "${DXC:-}" ] || command -v dxc >/dev/null 2>&1; then
  if [ "${SEED_MATCHES_SOURCES:-0}" -eq 1 ] && [ "${SEED_COMPLETE:-0}" -eq 1 ]; then
    CAN_CERTIFY_SHADERS=1
  elif ! shader_out_has_managed; then
    CAN_CERTIFY_SHADERS=1
  elif shader_manifest_valid "$SHADER_OUT" "$EXPECTED_SHADER_HASH"; then
    CAN_CERTIFY_SHADERS=1
  elif [ -f "$SHADER_OUT/.sources.sha256" ]; then
    rm -f -- "$SHADER_OUT/.sources.sha256"
  fi
fi

# The F10 menu's optional run-time pieces, after the build's own dependencies.
fetch_f10_files

unset RUSTFLAGS
export CARGO_BUILD_TARGET=x86_64-pc-windows-msvc
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link
export CC_x86_64_pc_windows_msvc=clang-cl
export CXX_x86_64_pc_windows_msvc=clang-cl
export AR_x86_64_pc_windows_msvc=llvm-lib
export CC_SHELL_ESCAPED_FLAGS=1
printf -v SDK_Q '%q' "/winsysroot$SDK"
export CFLAGS_x86_64_pc_windows_msvc="--target=x86_64-pc-windows-msvc -Wno-unused-command-line-argument -fuse-ld=lld-link $SDK_Q"
export CXXFLAGS_x86_64_pc_windows_msvc="$CFLAGS_x86_64_pc_windows_msvc"

SDK_TOML="${SDK//\\/\\\\}"
SDK_TOML="${SDK_TOML//\"/\\\"}"

cd "$HERE"
CARGO_ARGS=(
  build --locked -p larp
  --config "target.x86_64-pc-windows-msvc.rustflags=[\"-C\", \"target-cpu=${TARGET_CPU}\", \"-Clink-arg=/winsysroot:${SDK_TOML}\"]"
)
case "$PROFILE" in
  release)
    CARGO_ARGS+=(--release)
    OUT_BIN="$TARGET_DIR/x86_64-pc-windows-msvc/release/larp.exe"
    ;;
  diag)
    CARGO_ARGS+=(--profile diag --features diagnostics)
    OUT_BIN="$TARGET_DIR/x86_64-pc-windows-msvc/diag/larp.exe"
    ;;
  *)
    echo "error: unknown PROFILE='$PROFILE' (expected release or diag)" >&2
    exit 1
    ;;
esac

echo "Building larp.exe (profile=$PROFILE, target_cpu=$TARGET_CPU, sdk=$SDK) ..."
cargo "${CARGO_ARGS[@]}"

if [ ! -f "$OUT_BIN" ]; then
  echo "error: expected output binary not found at $OUT_BIN" >&2
  exit 1
fi

echo "Built: $OUT_BIN ($(du -h "$OUT_BIN" | cut -f1))"
if [ -d "$SHADER_OUT" ] && [ "${CAN_CERTIFY_SHADERS:-0}" -eq 1 ] && [ -n "${EXPECTED_SHADER_HASH:-}" ] &&
   { [ -n "${DXC:-}" ] || command -v dxc >/dev/null 2>&1; }; then
  write_shader_manifest "$SHADER_OUT" "$EXPECTED_SHADER_HASH" || true
fi

# Makes folder $2 an exact copy of the compiled replacement shaders in $1.
# larp.exe reads shader-replace beside itself before target/shader-replace, so
# a set left there by an earlier build would be used instead of this one's.
deploy_shaders() {
  local src="$1" dest="$2" tmp
  [ -d "$src" ] || return 1
  if [ -d "$dest" ] && [ "$(cd "$src" && pwd -P)" = "$(cd "$dest" && pwd -P)" ]; then
    return 0
  fi
  tmp="$dest.new.$$"
  rm -rf -- "$tmp"
  mkdir -p "$tmp" || return 1
  if ! cp -Rp -- "$src"/. "$tmp"/; then
    rm -rf -- "$tmp"
    return 1
  fi
  rm -rf -- "$dest" && mv -- "$tmp" "$dest" || return 1
  echo "Deployed to: $dest"
}

if [ -n "$DEPLOY_DIR" ]; then
  mkdir -p "$DEPLOY_DIR"
  install -m 0755 "$OUT_BIN" "$DEPLOY_DIR/larp.exe"
  echo "Deployed to: $DEPLOY_DIR/larp.exe"
  deploy_shaders "$SHADER_OUT" "$DEPLOY_DIR/shader-replace" \
    || echo "warning: could not deploy the replacement shaders to $DEPLOY_DIR/shader-replace; larp.exe may use an older set" >&2
  if [ -n "${D3DCOMPILER_DLL:-}" ] && [ -f "$D3DCOMPILER_DLL" ]; then
    if [ ! "$D3DCOMPILER_DLL" -ef "$DEPLOY_DIR/d3dcompiler_47.dll" ]; then
      install -m 0644 "$D3DCOMPILER_DLL" "$DEPLOY_DIR/d3dcompiler_47.dll"
    fi
    echo "Deployed to: $DEPLOY_DIR/d3dcompiler_47.dll"
  fi
  deploy_dlls "$FSR_DIR" "$DEPLOY_DIR/fsr" || echo "warning: could not deploy the FSR files to $DEPLOY_DIR/fsr" >&2
  deploy_dlls "$DLSS_DIR" "$DEPLOY_DIR/dlss" || echo "warning: could not deploy the DLSS files to $DEPLOY_DIR/dlss" >&2
  deploy_dlls "$STREAMLINE_DIR" "$DEPLOY_DIR/streamline" \
    || echo "warning: could not deploy the Streamline files to $DEPLOY_DIR/streamline" >&2
elif [ -f "$HERE/bin/larp.exe" ] && ! cmp -s -- "$OUT_BIN" "$HERE/bin/larp.exe"; then
  # launch-linux.sh runs bin/larp.exe when there is one, not the build in target/.
  echo "note: $HERE/bin/larp.exe is another build, and it is the one launch-linux.sh runs. To run this build: ./build.sh --deploy bin, or ./launch-linux.sh --rebuild" >&2
fi

deploy_xess || echo "warning: XeSS files were not deployed beside the executable" >&2
