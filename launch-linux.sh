#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN="$HERE/bin"
SELF="$HERE/$(basename "${BASH_SOURCE[0]}")"

usage() {
  cat <<'EOF' >&2
Usage:
  GAME_DIR="/path/to/game" ./launch-linux.sh
  ./launch-linux.sh --game-dir "/path/to/game"
  ./launch-linux.sh warm [--from-game] [--jobs N] [--limit N]   Prepare pipelines without loading the title
  ./launch-linux.sh --rebuild          Build larp.exe from the source first (build.sh), then run that build
  ./launch-linux.sh --setup            Download/verify runtime DLLs (d3dcompiler_47, FSR, DLSS, Streamline, XeSS) and exit
  ./launch-linux.sh --prompt-licenses  Ask about runtime DLL licences again (build.sh --deps-only --prompt-licenses), then launch
  ./launch-linux.sh --reinstall        Re-install pinned FSR, DLSS, Streamline and XeSS DLLs (with --setup or launch)
  ./launch-linux.sh --options /path/to/options.ini --check-config
  ./start.sh probe [help|env|dxgi|wave|copy|copy-queue|fsr|fg|controller] [args...]
  ./launch-linux.sh --gamescope        Run in gamescope with black bars (also GAMESCOPE=1, or gamescope=1 in options.ini)
  ./launch-linux.sh --no-gamescope     Run without gamescope, whatever options.ini says
  ./launch-linux.sh --safe             Safe mode: the launcher's defaults. options.ini (but for game_dir, proton,
                                       larp_exe, d3dcompiler_47, licenses and owned_durables), option variables
                                       of the environment, the other option arguments and the game's settings.ini
                                       are not used. No file is changed. Also the F10 menu's Restart/Quit page
  ./launch-linux.sh --fsr4-fg          Enable FSR 4 frame generation (also FSR4_FG=1; needs amdxcffx64.dll
                                       in fsr4/ or bin/fsr/). Sets FSR4_UPGRADE=1 and
                                       DXIL_SPIRV_CONFIG=wmma_rdna3_workaround (FP8 emulated; not
                                       on RDNA4, which has FP8; FSR4_FG_FP8_EMULATION=1|0 forces it)

options.ini supports launcher settings and Mesa/RADV/ACO/vkd3d/FSR environment
variables. Values are literal; shell expansion is not performed.
Priority: command line > environment > options.ini > defaults.
--check-config prints effective settings without launching Wine or the game.

Alternatively write the game directory into game-dir.txt next to this script.

Optional environment variables:
  PROTON=/path/to/Proton               Override Proton directory (auto-detected by default)
  GAMEMODE=1                          Wrap Wine in gamemoderun (0 by default)
  MANGOHUD=1                          Wrap Wine in mangohud (0 by default)
  GAMESCOPE=1                          Run the game in a fullscreen gamescope window that keeps its shape,
                                       with black bars where the monitor is wider or taller (also --gamescope;
                                       0 by default). GAMESCOPE_RESOLUTION=WxH (default: RESOLUTION, else 16:9
                                       at the monitor's height), GAMESCOPE_OUTPUT=WxH and GAMESCOPE_REFRESH=Hz
                                       (default: the primary monitor's), GAMESCOPE_VRR=1|0 (variable refresh, default 1),
                                       GAMESCOPE_ARGS="extra arguments"
  VKD3D_DIR=/path/to/dlls|proton       Project DLL folder, or Proton stock DLLs
  VKD3D_STRIX_HALO_UMA=1               AMD Strix Halo graphics: use the vkd3d-proton build with the
                                       UMA patch (vkd3d-proton-strix-halo/) and turn the patch on.
                                       Experimental: that build has not been run in the game
  CONSOLE=series-x|series-s            Target console profile (default: series-x)
  RESOLUTION=auto|3440x1440|...        Override output resolution (LARP_RESOLUTION; auto or even WxH, 4:3..32:9)
  FOV_SCALE=1.0                        Override camera FOV multiplier 0.5-2.0 (LARP_FOV_SCALE)
  UPSCALER=off|dlss|fsr|xess           Override upscaler selection (LARP_UPSCALER)
  FRAME_RATE=30|40|60|90|120           Override options.ini frame_rate cap
  STREAM_BUDGET=default|<MB>           Override options.ini stream_budget
  LICENSES=ultimate,vice_city         Named offline add-ons from options.ini licenses (also LARP_LICENSES)
  OWNED_DURABLES=none|ID1,ID2          Additional raw Xbox Store durable IDs (also LARP_OWNED)
  INTRO=1                              Play intro instead of -skipToIIS
  VKD3D_FORCE_WAVE32=1|0               Force Wave32 on AMD RADV (default: unset, the card's widest wave)
  VKD3D_CONFIG=...                     Default: dxr11 on NVIDIA, dxr11,no_descriptor_heap on AMD/other
  LARP_NO_NETNS=1                      Disable unshare -rn network namespace isolation
  LARP_STREAMLINE_DIR=/path/to/files   NVIDIA Streamline's files, which DLSS frame generation needs
                                       (default: bin/streamline, else the streamline folder beside larp.exe)
  WAYLAND=1|0                          Use Wine's Wayland driver instead of XWayland (default: 0;
                                       needed for HDR on a Wayland desktop)
  HDR=auto|on|off                      HDR output (default: auto, on when the display reports HDR:
                                       WAYLAND=1 with the compositor's HDR on; on, and auto with
                                       WAYLAND=1, also set DXVK_HDR=1)
  HDR_PEAK=1000                        Display peak brightness in nits
  HDR_PAPER_WHITE=203                  Paper white (game brightness) in nits
  HDR_UI_WHITE=<paper white>           Interface brightness in nits
  HDR_TONEMAP=title|psychov            Tonemapper: the title's own (told the peak), or RenoDX PsychoV (experimental)
  SDL_JOYSTICK_DISABLE_UDEV=1|0        Watch /dev/input so hotplugged pads work inside unshare -rn (default: 1)
  WINEDEBUG=...                        Wine debug channels (default: fixme-all)
  LARP_KEEP_STEAM_MESA_CACHE=1         Started from Steam: keep Steam's Mesa shader cache directory and size
  SONY_PAD=0                           Disable native DualSense/DS4 direct HID (use SDL/XInput)
  DUALSENSE_RUMBLE=0                   Disable motor rumble (pure 4-ch USB audio haptics)
  RUMBLE_GAIN=1                        Sony pad motor strength multiplier, 0.5-8 (default: 1)
  HAPTICS_GAIN_DB=8.0                  USB actuator audio haptics gain in dB (default: 8.0)
  SPEAKER=0|1                          Keep controller-speaker sounds on the TV, or force them
                                       to a DualSense before one is seen (default: auto on USB)
  SPEAKER_GAIN_DB=10.0                 DualSense speaker gain in dB (default: 10.0)
  SPEAKER_SCANNER=1                    Also play the cop scanner on the DualSense speaker
  DUALSENSE_ICONS=auto|1|0             PlayStation prompts: auto = dynamic live swap (default),
                                       1 = always PlayStation, 0 = disable PlayStation prompts
  DUALSENSE_ICONS_PATH=/path/to/icons  Custom folder with platform.ttpf + platform_ps5.input_icons.gfx
  PROMPTS=auto|xbox|playstation|keys   Live button prompt mode (default: auto)
  INPUT_METHOD=auto|controller|keyboard
                                       What the game takes input from (default: auto);
                                       the F10 menu, F9 and Alt+Enter work with any
  NATIVE_MOUSE=1|0                     Native 1:1 mouse camera look (default: 1)
  MOUSE_SENS=<rad/count>               Native mouse sensitivity (default: 0.0015)
  MOUSE_INVERT_Y=0|1                   Invert native mouse Y axis (default: 0)
  WHEEL_SENS=<step/count>              Weapon/equipment wheel mouse sensitivity (default: 0.008)
  VEHICLE_AUTO_CENTRE=auto|off|on      Vehicle camera auto-centre policy (default: auto)
  BINDINGS=/path/to/bindings.ini       Custom keyboard/mouse bindings file
  BINDINGS_ONLY=1|0                    Disable legacy hardcoded fallback keys (default: 0)
  PHONE_PHOTO_BACK=0                   Disable 960x536 phone-camera GPU->CPU copy-back
  SHOW_ALL_VENDOR_FEATURES=1           F10 offers every GPU maker's features on any card (default: 0,
                                       DLSS and Reflex on NVIDIA cards only)
  RT_COPY_SRV=1                        Experimental workaround for wrong ray tracing on AMD RDNA2
                                       (RX 6000) with RADV: read copies of positions through an SRV
                                       (default: 0; unset on such a card, the launcher names it
                                       in a note; 0 hides the note)
  BARRIER_PFP_SYNC=1|0                 AMD RDNA2 (RX 6000) Mesa 26.3+ RADV workaround: inject
                                       SYNC_INDEX_INPUT on DIRECT barriers so RADV emits PFP_SYNC_ME
                                       (LARP_BARRIER_PFP_SYNC; auto-enabled on RDNA2 + unpatched
                                       Mesa 26.3+, off elsewhere; 0 forces off and skips the prompt)
  RDNA2_MESA_FIX=rollback|patch|ignore Non-interactive choice for RDNA2 on unpatched Mesa 26.3+:
                                       rollback (build per-game RADV 26.2.6), patch (build per-game
                                       patched RADV), or ignore (save SHA-256 and silence prompt)
  HEAP_FIRST_LANE=1|0                  AMD pixel-shader heap index WaveReadLaneFirst override
                                       (default: on on AMD RDNA2, off elsewhere)
  HEAP_NONUNIFORM=default|off|<hashes> Compute shaders whose heap indices are marked non-uniform
                                       (default: 3e28ebd6128bd351 on AMD RDNA2; e.g.
                                       default,3e7c51f5a390d0f0 for indirect light)
  MESH_COUNTS=exact                    Opt-in: mesh shaders declare requested output counts instead
                                       of maxima (LARP_MESH_COUNTS=exact)
  DSP_PASS=4|0                         Phone-call audio DSP fix mode (default: 4; 0 disables)
  DSP_PASS_GAIN=5.0                    Phone-call audio DSP gain multiplier (default: 5.0)
  DSP_PASS_MAX_IR=65536                Max impulse-response length in floats for DSP_PASS=4
  DSP_PHONE=300,3400|0                 Phone speaker band-pass in Hz, or 0 for dry voice
  DSP_LOG=1                            Log audio DSP stream activations and phone block peaks
  LARP_EXE=/path/to/larp.exe           Override larp.exe path (and run it without comparing it to the source)
  LARP_SRC=/path/to/checkout           larp source checkout that larp.exe is compared with and --rebuild builds
                                       (default: this directory when it is one, else ./src)
  D3DCOMPILER_47=/path/to/dll          Native 64-bit d3dcompiler_47.dll (default: bin/, beside larp.exe, deps/)
  NVIDIA=1|0                           NVIDIA setup for DLSS and Reflex (default: 1 when NVIDIA's kernel driver is loaded)
  NVIDIA_WINE_DLL_DIR=/path/to/dir     Folder of the NVIDIA driver's nvngx.dll (default: nvidia/wine beside libGLX_nvidia.so.0)
  MESA_VK_DEVICE_SELECT=...            Optional Vulkan GPU selector (e.g. 1002:7550!)
  DXVK_FILTER_DEVICE_NAME=...          Optional DXGI GPU name filter
  VKD3D_FILTER_DEVICE_NAME=...         Optional vkd3d-proton GPU name filter
EOF
}

REBUILD=0
SETUP_ONLY=0
PROMPT_LICENSES=0
REINSTALL_DEPS=0
source "$HERE/launcher-options.sh"
if [ -f "$HERE/radv-rdna2.sh" ]; then
  source "$HERE/radv-rdna2.sh"
fi
# A restart asked for from the F10 menu starts the launcher again as it was started now.
larp_capture_launch "$@"
SAFE_MODE=0
for ARG in "$@"; do
  case "$ARG" in probe|warm) break ;; --safe) SAFE_MODE=1 ;; esac
done
LARP_CLI_OPTIONS=()
OPTIONS_INI="$HERE/options.ini"
CHECK_CONFIG=0
OPTIONS_EXPLICIT=0
PROBE_MODE=0
WARM_MODE=0
PROBE_ARGS=()

while [ $# -gt 0 ]; do
  case "$1" in
    warm) WARM_MODE=1; shift; PROBE_ARGS=("$@"); break ;;
    probe) PROBE_MODE=1; shift; PROBE_ARGS=("$@"); break ;;
    --options)
      [ $# -ge 2 ] || { echo "error: --options requires a path" >&2; exit 1; }
      OPTIONS_INI="$2"; OPTIONS_EXPLICIT=1; shift 2
      ;;
    --check-config) CHECK_CONFIG=1; shift ;;
    --game-dir)
      [ $# -ge 2 ] || { echo "error: --game-dir requires a path" >&2; exit 1; }
      GAME_DIR="$2"
      shift 2
      ;;
    --rebuild)
      REBUILD=1
      shift
      ;;
    --setup)
      SETUP_ONLY=1
      shift
      ;;
    --prompt-licenses)
      PROMPT_LICENSES=1
      shift
      ;;
    --reinstall)
      REINSTALL_DEPS=1
      shift
      ;;
    --fsr4-fg)
      LARP_CLI_OPTIONS+=("--fsr4-fg")
      if [ "$SAFE_MODE" = 0 ]; then FSR4_FG=1; fi
      shift
      ;;
    --gamescope) LARP_CLI_OPTIONS+=("--gamescope"); if [ "$SAFE_MODE" = 0 ]; then GAMESCOPE=1; fi; shift ;;
    --no-gamescope) if [ "$SAFE_MODE" = 0 ]; then GAMESCOPE=0; fi; shift ;;
    --safe) shift ;;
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

if [ "$OPTIONS_EXPLICIT" = 1 ] && [ ! -f "$OPTIONS_INI" ]; then
  echo "error: options file not found: $OPTIONS_INI" >&2
  exit 1
fi
if [ "$SAFE_MODE" = 1 ]; then
  LARP_SAFE_MODE_ON=1
  larp_safe_mode_environment
fi
larp_read_options "$OPTIONS_INI"
larp_validate_options
larp_custom_options
FSR4_FG="${FSR4_FG:-0}"
if [ "$CHECK_CONFIG" = 1 ]; then
  larp_print_options
  if [ "$SAFE_MODE" = 1 ]; then
    printf 'SAFE_MODE=1\n'
    if [ ${#LARP_CUSTOM_OPTIONS[@]} -gt 0 ]; then printf 'SAFE_MODE_NOT_USED=%s\n' "${LARP_CUSTOM_OPTIONS[@]}"; fi
  fi
  if [ "${GAMESCOPE:-0}" = 1 ] && larp_gamescope_command; then
    printf 'GAMESCOPE_COMMAND=%s\n' "${GAMESCOPE_CMD[*]}"
  fi
  exit 0
fi

run_runtime_deps_setup() {
  local setup_script=""
  if [ -x "$HERE/build.sh" ] || [ -f "$HERE/build.sh" ]; then
    setup_script="$HERE/build.sh"
  else
    echo "error: build.sh not found beside launch-linux.sh; cannot run runtime library setup" >&2
    return 1
  fi
  local setup_args=(--deps-only)
  if [ "$PROMPT_LICENSES" = 1 ]; then setup_args+=(--prompt-licenses); fi
  if [ "$REINSTALL_DEPS" = 1 ]; then setup_args+=(--reinstall); fi
  if [ -x "$setup_script" ]; then
    "$setup_script" "${setup_args[@]}"
  else
    bash "$setup_script" "${setup_args[@]}"
  fi
}

if [ "$SETUP_ONLY" = 1 ]; then
  run_runtime_deps_setup
  exit $?
fi
larp_runtime_wrappers
GAMESCOPE_CMD=()
GAMESCOPE_GAME_SIZE=
USE_GAMESCOPE=0
# Probe runs larp-probe.exe directly outside gamescope; construct the gamescope
# wrapper (and require gamescope / gamescope-session.sh) only for a game launch.
if [ "$PROBE_MODE" = 0 ] && [ "$WARM_MODE" = 0 ] && [ "${GAMESCOPE:-0}" = 1 ]; then
  larp_gamescope_command
  if [ ${#GAMESCOPE_CMD[@]} -gt 0 ]; then
    if [ ! -f "$HERE/gamescope-session.sh" ]; then
      echo "error: gamescope=1 needs gamescope-session.sh beside launch-linux.sh" >&2
      exit 1
    fi
    USE_GAMESCOPE=1
  fi
fi
VKD3D_DIR="${VKD3D_DIR:-$HERE/vkd3d-proton}"

if [ -z "${GAME_DIR:-}" ] && [ -f "$HERE/game-dir.txt" ]; then
  GAME_DIR="$(awk 'NF { sub(/\r$/, ""); print; exit }' "$HERE/game-dir.txt")"
fi

if [ -z "${GAME_DIR:-}" ] || [ ! -f "$GAME_DIR/game_scarlett_master.exe" ]; then
  echo "error: game_scarlett_master.exe not found (GAME_DIR='${GAME_DIR:-}')" >&2
  usage
  exit 1
fi
GAME_DIR="$(cd "$GAME_DIR" && pwd)"

# The source larp.exe is built from, when it is at hand: the checkout LARP_SRC names, else
# this directory when the launcher is run from a checkout, else one kept in ./src.
SRC_DIR="${LARP_SRC:-}"
if [ -n "$SRC_DIR" ]; then
  if [ ! -f "$SRC_DIR/.larp-root" ] || [ ! -f "$SRC_DIR/build.sh" ]; then
    echo "error: LARP_SRC='$SRC_DIR' is not a larp source checkout (it has no .larp-root and build.sh)" >&2
    exit 1
  fi
elif [ -f "$HERE/.larp-root" ]; then
  SRC_DIR="$HERE"
elif [ -f "$HERE/src/.larp-root" ]; then
  SRC_DIR="$HERE/src"
fi
SRC_EXE=""
if [ -n "$SRC_DIR" ]; then
  SRC_DIR="$(cd "$SRC_DIR" && pwd)"
  SRC_EXE="${CARGO_TARGET_DIR:-$SRC_DIR/target}/x86_64-pc-windows-msvc/release/larp.exe"
fi

EXE_PATH="${LARP_EXE:-}"
if [ "$REBUILD" = 1 ]; then
  if [ -n "$EXE_PATH" ]; then
    echo "error: --rebuild runs the larp.exe it builds, so it cannot be used with LARP_EXE" >&2
    exit 1
  fi
  if [ -z "$SRC_DIR" ]; then
    echo "error: --rebuild needs the larp source: run the launcher from a checkout, keep one in $HERE/src, or set LARP_SRC=/path/to/checkout" >&2
    exit 1
  fi
  REBUILD_ARGS=()
  if [ "$PROMPT_LICENSES" = 1 ]; then REBUILD_ARGS+=(--prompt-licenses); fi
  if [ "$REINSTALL_DEPS" = 1 ]; then REBUILD_ARGS+=(--reinstall); fi
  if [ -f "$BIN/larp.exe" ]; then
    # The launcher runs bin/larp.exe when there is one, so the new build takes its place.
    "$SRC_DIR/build.sh" "${REBUILD_ARGS[@]}" --deploy "$BIN"
  else
    "$SRC_DIR/build.sh" "${REBUILD_ARGS[@]}"
    EXE_PATH="${SRC_EXE%/release/larp.exe}/${PROFILE:-release}/larp.exe"
  fi
fi
if [ -z "$EXE_PATH" ]; then
  if [ -f "$BIN/larp.exe" ]; then
    EXE_PATH="$BIN/larp.exe"
  elif [ -f "$HERE/target/x86_64-pc-windows-msvc/release/larp.exe" ]; then
    EXE_PATH="$HERE/target/x86_64-pc-windows-msvc/release/larp.exe"
  elif [ -n "$SRC_EXE" ] && [ -f "$SRC_EXE" ]; then
    EXE_PATH="$SRC_EXE"
  fi
fi
if [ -z "$EXE_PATH" ] || [ ! -f "$EXE_PATH" ]; then
  echo "error: larp.exe not found (checked $BIN/larp.exe and target/x86_64-pc-windows-msvc/release/larp.exe; run ./build.sh, use --rebuild, or set LARP_EXE=...)" >&2
  exit 1
fi
EXE_PATH="$(cd "$(dirname "$EXE_PATH")" && pwd)/$(basename "$EXE_PATH")"

HAS_PATCHED_VKD3D=0
if [ "$VKD3D_DIR" = proton ]; then
  : # Explicitly use the selected Proton runner's stock DLLs.
elif [ -f "$VKD3D_DIR/d3d12.dll" ] && [ -f "$VKD3D_DIR/d3d12core.dll" ]; then
  HAS_PATCHED_VKD3D=1
elif [ -f "$VKD3D_DIR/d3d12.dll" ] || [ -f "$VKD3D_DIR/d3d12core.dll" ]; then
  echo "error: incomplete $VKD3D_DIR/ directory (need both d3d12.dll and d3d12core.dll)" >&2
  exit 1
elif [ "${VKD3D_STRIX_HALO_UMA:-0}" = 1 ] && [ "$VKD3D_DIR" = "$HERE/vkd3d-proton-strix-halo" ]; then
  echo "error: VKD3D_STRIX_HALO_UMA=1 needs d3d12.dll and d3d12core.dll in $VKD3D_DIR/ (the build with the Strix Halo UMA patch), or VKD3D_DIR=... naming a build of your own with it" >&2
  exit 1
else
  echo "warning: $VKD3D_DIR/{d3d12,d3d12core}.dll not present; using Proton's stock vkd3d-proton (AMD RADV users should apply patches/vkd3d-proton-wave32.patch + patches/dxil-spirv-typed-uav-coherence.patch)" >&2
fi

win_path() {
  if [[ $1 =~ ^[A-Za-z]: ]]; then printf '%s' "$1"; else printf 'Z:%s' "${1//\//\\}"; fi
}

# Verify a file is a 64-bit Windows PE (COFF machine 0x8664)
is_pe64() {
  local f="$1" mz off machine
  [ -f "$f" ] || return 1
  mz="$(od -An -tx2 -N2 -- "$f" 2>/dev/null | tr -d ' \n')" || return 1
  [ "$mz" = "5a4d" ] || return 1
  off="$(od -An -tu4 -j60 -N4 -- "$f" 2>/dev/null | tr -d ' \n')" || return 1
  [[ "$off" =~ ^[0-9]+$ ]] || return 1
  machine="$(od -An -tx2 -j$((off + 4)) -N2 -- "$f" 2>/dev/null | tr -d ' \n')" || return 1
  [ "$machine" = "8664" ]
}

has_native_d3dcompiler() {
  local cand
  if [ -n "${D3DCOMPILER_47:-}" ]; then
    return 0
  fi
  for cand in \
    "$BIN/d3dcompiler_47.dll" \
    "$(dirname "$EXE_PATH")/d3dcompiler_47.dll" \
    "$HERE/deps/d3dcompiler_47.dll"; do
    if is_pe64 "$cand"; then
      return 0
    fi
  done
  return 1
}

# Runtime library setup: explicit --prompt-licenses / --reinstall, or first-run
# interactive auto-setup when deps/.licenses is absent and no native d3dcompiler_47.dll
# is found yet. Never prompts on non-TTY stdin, --safe, --rebuild, probe/warm, or F10 restarts.
if [ "$REBUILD" = 0 ]; then
  if [ "$PROMPT_LICENSES" = 1 ] || [ "$REINSTALL_DEPS" = 1 ]; then
    run_runtime_deps_setup
  elif [ "$SAFE_MODE" = 0 ] && [ "$PROBE_MODE" = 0 ] && [ "$WARM_MODE" = 0 ] \
      && [ "${LARP_F10_RESTARTED:-0}" != "1" ] \
      && [ -t 0 ] \
      && [ -x "$HERE/build.sh" ] \
      && [ ! -f "${LICENSE_STATE:-$HERE/deps/.licenses}" ] \
      && ! has_native_d3dcompiler; then
    run_runtime_deps_setup
  fi
fi

# Atomically install a file if missing, a symlink, or different in content.
# Never writes through an existing destination symlink or hardlink.
install_if_changed() {
  local src="$1" dst="$2" required="${3:-0}" tmp
  if [ ! -f "$src" ]; then
    if [ "$required" = "1" ]; then
      echo "error: required file missing: $src" >&2
      return 1
    fi
    return 0
  fi
  if [ -f "$dst" ] && [ ! -L "$dst" ] && cmp -s "$src" "$dst"; then
    return 0
  fi
  tmp="$(mktemp "${dst}.tmp.XXXXXX")"
  if install -m 0644 "$src" "$tmp" && mv -fT "$tmp" "$dst"; then
    return 0
  fi
  rm -f "$tmp"
  echo "error: failed to install $src -> $dst" >&2
  return 1
}

# Whether the machine has an AMD GPU (PCI vendor 0x1002, display class)
has_amd_gpu() {
  local dev
  for dev in /sys/bus/pci/devices/*; do
    [ "$(cat "$dev/vendor" 2>/dev/null)" = "0x1002" ] || continue
    case "$(cat "$dev/class" 2>/dev/null)" in
      0x03*) return 0 ;;
    esac
  done
  return 1
}

# Whether PCI device ID $1 (as sysfs gives it, 0x73bf) is an AMD RDNA2 card: Navi 21 to
# Navi 24, the RX 6000 and Radeon PRO W6000 series. 0x73f0 is left out of Navi 23's range:
# it is a Navi 33 (RDNA3).
is_rdna2_device() {
  case "$1" in
    0x73a?|0x73bf|0x73c?|0x73d?|0x73e?|0x73ff|0x742[0-4]|0x743f) return 0 ;;
  esac
  return 1
}

# Whether the game plays on an AMD RDNA2 card. $1 is MESA_VK_DEVICE_SELECT in lower case:
# where it names a card (vendor:device) that card alone is asked, else any display-class
# AMD device of the machine counts.
has_rdna2_gpu() {
  local select="${1:-}" dev
  if [[ "$select" =~ ^0*([0-9a-f]{1,4}):0*([0-9a-f]{1,4}) ]]; then
    [ "${BASH_REMATCH[1]}" = "1002" ] && is_rdna2_device "0x${BASH_REMATCH[2]}"
    return
  fi
  for dev in /sys/bus/pci/devices/*; do
    [ "$(cat "$dev/vendor" 2>/dev/null)" = "0x1002" ] || continue
    case "$(cat "$dev/class" 2>/dev/null)" in
      0x03*)
        if is_rdna2_device "$(cat "$dev/device" 2>/dev/null)"; then
          return 0
        fi
        ;;
    esac
  done
  return 1
}

# Whether PCI device ID $1 (as sysfs gives it) is the graphics of an AMD Strix Halo chip
# (Ryzen AI Max, Radeon 8050S and 8060S): the one device the UMA patch acts on.
is_strix_halo_device() {
  [ "$1" = "0x1586" ]
}

# Whether the game plays on Strix Halo graphics. $1 as for has_rdna2_gpu. Like that check it
# reads the PCI devices, so with a second AMD card chosen by VKD3D_FILTER_DEVICE_NAME it
# still answers yes; vkd3d-proton itself tests the device the game runs on.
has_strix_halo_gpu() {
  local select="${1:-}" dev
  if [[ "$select" =~ ^0*([0-9a-f]{1,4}):0*([0-9a-f]{1,4}) ]]; then
    [ "${BASH_REMATCH[1]}" = "1002" ] && is_strix_halo_device "0x${BASH_REMATCH[2]}"
    return
  fi
  for dev in /sys/bus/pci/devices/*; do
    [ "$(cat "$dev/vendor" 2>/dev/null)" = "0x1002" ] || continue
    case "$(cat "$dev/class" 2>/dev/null)" in
      0x03*)
        if is_strix_halo_device "$(cat "$dev/device" 2>/dev/null)"; then
          return 0
        fi
        ;;
    esac
  done
  return 1
}

# Whether PCI device ID $1 (as sysfs gives it) is an AMD RDNA4 card (Navi 48 and Navi 44,
# the RX 9000 and Radeon AI PRO R9000 series), which runs FP8 matrix work natively.
is_rdna4_device() {
  case "$1" in
    0x755?|0x759?) return 0 ;;
  esac
  return 1
}

# Whether amdgpu drives PCI device $1: a card bound to vfio-pci, or to no driver, cannot run the
# game, and Vulkan does not see it.
amdgpu_bound() {
  local driver
  driver="$(readlink "$1/driver" 2>/dev/null)" || return 1
  [ "${driver##*/}" = amdgpu ]
}

# Whether the game surely plays on an AMD RDNA4 card. Here a wrong yes costs more than a wrong
# no (it takes away the FP8 emulation an RDNA3 card needs for frame generation), so it is
# stricter than has_rdna2_gpu. $1 is MESA_VK_DEVICE_SELECT in lower case. Only the
# "vendor:device!" form hides the other cards from the game, and then the card it names has to
# be an RDNA4 card of this machine that amdgpu drives. Otherwise (no "!", where Mesa only lists
# the named card first) every AMD display device amdgpu drives has to be RDNA4, as the game can
# pick any of them; a named card that is not RDNA4 is a no either way. Integrated graphics (a
# Ryzen's, beside the card) do not count, as the game does not play on them next to a card:
# amdgpu shows board_info (Linux 6.7 and later, which RDNA4 needs anyway) only for a discrete
# GPU, and hides it on an APU, the flag RADV reports as an integrated GPU.
# FSR4_FG_FP8_COUNT_IGPU=1 counts them too. Mesa's device selection layer reads DRI_PRIME
# (other than 0) before MESA_VK_DEVICE_SELECT, and it often picks integrated graphics, so with
# it set the named card does not count and integrated graphics do. The same goes for a
# MESA_VK_DEVICE_SELECT this does not read as vendor:device (integrated!, a PCI bus id, ...).
# NODEVICE_SELECT turns the layer, and both variables, off. When an RDNA4 card is found beside
# another AMD GPU that counts, RDNA4_ID is the card's device ID (7550) and RDNA4_OTHERS lists
# the others ("0000:0c:00.0 (1002:744c)"), for the warning; RDNA4_CHOOSER is the variable that
# picks among them ("DRI_PRIME=1") when one does.
RDNA4_ID=
RDNA4_OTHERS=
RDNA4_CHOOSER=
has_rdna4_gpu() {
  local select="${1:-}" dev id only="" count_igpu="${FSR4_FG_FP8_COUNT_IGPU:-0}"
  RDNA4_ID=
  RDNA4_OTHERS=
  RDNA4_CHOOSER=
  if [ -n "${NODEVICE_SELECT:-}" ]; then
    select=
  elif [ -n "${DRI_PRIME:-}" ] && [ "$DRI_PRIME" != 0 ]; then
    RDNA4_CHOOSER="DRI_PRIME=$DRI_PRIME"
    select=
    count_igpu=1
  fi
  if [[ "$select" =~ ^(0x)?0*([0-9a-f]{1,4}):(0x)?0*([0-9a-f]{1,4})(.*)$ ]]; then
    [ "${BASH_REMATCH[2]}" = "1002" ] && is_rdna4_device "0x${BASH_REMATCH[4]}" || return 1
    if [ "${BASH_REMATCH[5]}" = "!" ]; then
      only="0x${BASH_REMATCH[4]}"
    fi
  elif [ -n "$select" ]; then
    RDNA4_CHOOSER="MESA_VK_DEVICE_SELECT=${MESA_VK_DEVICE_SELECT:-$select}"
    count_igpu=1
  fi
  for dev in /sys/bus/pci/devices/*; do
    [ "$(cat "$dev/vendor" 2>/dev/null)" = "0x1002" ] || continue
    case "$(cat "$dev/class" 2>/dev/null)" in
      0x03*)
        id="$(cat "$dev/device" 2>/dev/null)"
        if [ -n "$only" ]; then
          if [ "$id" = "$only" ] && amdgpu_bound "$dev"; then
            return 0
          fi
        elif ! amdgpu_bound "$dev"; then
          :
        elif is_rdna4_device "$id"; then
          RDNA4_ID="${RDNA4_ID:-${id#0x}}"
        elif [ "$count_igpu" = 1 ] || [ -e "$dev/board_info" ]; then
          RDNA4_OTHERS="${RDNA4_OTHERS:+$RDNA4_OTHERS, }${dev##*/} (1002:${id#0x})"
        fi
        ;;
    esac
  done
  if [ -n "$only" ]; then
    return 1
  fi
  [ -n "$RDNA4_ID" ] && [ -z "$RDNA4_OTHERS" ]
}

proton_has_wine() {
  local dir="$1"
  if [ -x "$dir/files/bin/wine" ] && [ -x "$dir/files/bin/wineserver" ]; then
    return 0
  fi
  if [ -x "$dir/bin/wine" ] && [ -x "$dir/bin/wineserver" ]; then
    return 0
  fi
  return 1
}

find_proton() {
  if [ -n "${PROTON:-}" ]; then
    printf '%s\n' "$PROTON"
    return 0
  fi

  local roots=(
    "/usr/share/steam/compatibilitytools.d"
    "${HOME}/.steam/root/compatibilitytools.d"
    "${HOME}/.steam/steam/compatibilitytools.d"
    "${HOME}/.local/share/Steam/compatibilitytools.d"
    "${HOME}/.var/app/com.valvesoftware.Steam/data/Steam/compatibilitytools.d"
    "${HOME}/.steam/root/steamapps/common"
    "${HOME}/.steam/steam/steamapps/common"
    "${HOME}/.local/share/Steam/steamapps/common"
    "${HOME}/.var/app/com.valvesoftware.Steam/data/Steam/steamapps/common"
  )

  local root cand best

  pick_exact() {
    local name="$1"
    for root in "${roots[@]}"; do
      [ -d "$root" ] || continue
      if proton_has_wine "$root/$name"; then
        printf '%s\n' "$root/$name"
        return 0
      fi
    done
    return 1
  }

  # Match "$root"/"$prefix"* without word-splitting and pick the newest version basename across all roots.
  pick_newest_prefix() {
    local prefix="$1" digits_only="${2:-0}"
    local matches=()
    shopt -s nullglob
    for root in "${roots[@]}"; do
      [ -d "$root" ] || continue
      if [ "$digits_only" = "1" ]; then
        for cand in "$root"/"$prefix"[0-9]*; do
          if proton_has_wine "$cand"; then
            matches+=("$(basename "$cand")"$'\t'"$cand")
          fi
        done
      else
        for cand in "$root"/"$prefix"*; do
          if proton_has_wine "$cand"; then
            matches+=("$(basename "$cand")"$'\t'"$cand")
          fi
        done
      fi
    done
    shopt -u nullglob
    if [ ${#matches[@]} -gt 0 ]; then
      best="$(printf '%s\n' "${matches[@]}" | sort -t $'\t' -k1,1rV | head -n 1 | cut -f2-)"
      if [ -n "$best" ]; then
        printf '%s\n' "$best"
        return 0
      fi
    fi
    return 1
  }

  pick_exact "proton-cachyos-native" && return 0
  pick_exact "proton-cachyos" && return 0
  pick_newest_prefix "GE-Proton" && return 0
  pick_exact "Proton - Experimental" && return 0
  pick_newest_prefix "Proton " 1 && return 0
  pick_newest_prefix "Proton" && return 0
  return 1
}

PROTON="$(find_proton || true)"
PROTON="${PROTON%/}"
if [ -z "$PROTON" ]; then
  echo "error: could not auto-detect Proton. Set PROTON=/path/to/Proton and retry." >&2
  exit 1
fi
if [ ! -d "$PROTON" ]; then
  echo "error: PROTON='$PROTON' does not exist or is not a directory" >&2
  exit 1
fi
PROTON="$(cd "$PROTON" && pwd)"

if [ -x "$PROTON/files/bin/wine" ]; then
  WINE="$PROTON/files/bin/wine"
  WINESERVER_BIN="$PROTON/files/bin/wineserver"
  PROTON_LIB="$PROTON/files"
elif [ -x "$PROTON/bin/wine" ]; then
  WINE="$PROTON/bin/wine"
  WINESERVER_BIN="$PROTON/bin/wineserver"
  PROTON_LIB="$PROTON"
else
  echo "error: PROTON='$PROTON' does not contain an executable files/bin/wine or bin/wine" >&2
  exit 1
fi

if [ ! -x "$WINESERVER_BIN" ]; then
  echo "error: wineserver not found or not executable at $WINESERVER_BIN" >&2
  exit 1
fi

mkdir -p "$HERE/cache/mesa" "$HERE/cache/nvidia" "$HERE/data" "$HERE/logs" "$HERE/prefix"

# Run from a source checkout, keep what lands in it out of git without naming
# any of it in the repository: each directory written here ignores itself (the
# form larp.exe accepts for cache and data), and a game dump placed inside the
# checkout goes into the clone's own exclude file, which is never committed.
if [ -f "$HERE/.larp-root" ]; then
  for d in cache data logs prefix; do
    [ -e "$HERE/$d/.gitignore" ] || printf '*\n' > "$HERE/$d/.gitignore"
  done
  GAME_REAL="$(realpath "$GAME_DIR")"
  if command -v git >/dev/null 2>&1 \
      && GIT_TOP="$(git -C "$HERE" rev-parse --show-toplevel 2>/dev/null)" \
      && [ "${GAME_REAL#"$GIT_TOP"/}" != "$GAME_REAL" ] \
      && ! git -C "$GIT_TOP" check-ignore -q "$GAME_REAL"; then
    GIT_EXCLUDE="$(cd "$GIT_TOP" && realpath -m "$(git rev-parse --git-path info/exclude)")"
    {
      mkdir -p "$(dirname "$GIT_EXCLUDE")"
      if [ -s "$GIT_EXCLUDE" ] && [ -n "$(tail -c 1 "$GIT_EXCLUDE")" ]; then printf '\n' >> "$GIT_EXCLUDE"; fi
      printf '/%s/\n' "$(printf '%s' "${GAME_REAL#"$GIT_TOP"/}" | sed 's/[][\\*?]/\\&/g')" >> "$GIT_EXCLUDE"
    } 2>/dev/null || true
    if git -C "$GIT_TOP" check-ignore -q "$GAME_REAL"; then
      echo "note: added $GAME_REAL to $GIT_EXCLUDE so git ignores the game files" >&2
    else
      echo "warning: $GAME_REAL is inside this checkout and git does not ignore it; do not commit it" >&2
    fi
  fi
fi

CONSOLE="${CONSOLE:-series-x}"
STAMP="$(date +%Y%m%d-%H%M%S)"
if [ "$PROBE_MODE" = 1 ] || [ "$WARM_MODE" = 1 ]; then
  if [ "$WARM_MODE" = 1 ]; then LOG_KIND=warm; else LOG_KIND=probe; fi
  LOG="$HERE/logs/$LOG_KIND-$STAMP.log"
  if [ -e "$LOG" ]; then LOG="$(mktemp "$HERE/logs/$LOG_KIND-$STAMP.XXXXXX.log")"; else : > "$LOG"; fi
else
  if [ -f "$HERE/logs/play.log" ] && [ ! -L "$HERE/logs/play.log" ]; then
    mv "$HERE/logs/play.log" "$HERE/logs/play-prev-$STAMP.log"
  fi
  LOG="$HERE/logs/play-$STAMP.log"
  if [ -e "$LOG" ]; then
    LOG="$(mktemp "$HERE/logs/play-$STAMP.XXXXXX.log")"
  else
    : > "$LOG"
  fi
  ln -sfn "$(basename "$LOG")" "$HERE/logs/play.log"
fi

# Which build runs. larp.exe carries the commit it was built from, with -dirty after it when
# the source differed from that commit (apps/larp/src/stamp.rs), and the launcher reads that
# out of the file. With the source at hand it says when larp.exe is not the build of that
# source: bin/larp.exe is what runs when it exists, whatever was pulled or built since.
# LARP_EXE names a build on purpose, so one given that way is not compared.
# SOURCE_PATHS is what counts as source, as in apps/larp/build.rs (SOURCE).
SOURCE_PATHS=(apps crates shaders Cargo.toml Cargo.lock rust-toolchain.toml .cargo)
EXE_STAMP="$(LC_ALL=C grep -a -o -m 1 'larp-build-stamp:[0-9a-f]\{40\}\(-dirty\)\{0,1\};' -- "$EXE_PATH" 2>/dev/null | head -n 1 || true)"
EXE_STAMP="${EXE_STAMP#larp-build-stamp:}"
EXE_STAMP="${EXE_STAMP%;}"
EXE_COMMIT="${EXE_STAMP%-dirty}"
EXE_BUILD="unknown"
if [ -n "$EXE_STAMP" ]; then
  EXE_BUILD="${EXE_COMMIT:0:7}${EXE_STAMP#"$EXE_COMMIT"}"
fi
STALE=""
STALE_ADVICE="Run $0 --rebuild to build that source and run it"
if [ -z "${LARP_EXE:-}" ] && [ -n "$SRC_DIR" ] && command -v git >/dev/null 2>&1 \
    && SRC_TOP="$(git -C "$SRC_DIR" rev-parse --show-toplevel 2>/dev/null)" && [ "$SRC_TOP" -ef "$SRC_DIR" ] \
    && SRC_COMMIT="$(git -C "$SRC_DIR" rev-parse --verify HEAD 2>/dev/null)"; then
  SRC_CHANGED="$(git -C "$SRC_DIR" --no-optional-locks status --porcelain --untracked-files=normal -- "${SOURCE_PATHS[@]}" 2>/dev/null | head -n 1 || true)"
  if [ -z "$EXE_STAMP" ]; then
    STALE="does not say which commit it was built from, so it may not be a build of the source in $SRC_DIR (at ${SRC_COMMIT:0:7})"
  elif [ "$EXE_COMMIT" != "$SRC_COMMIT" ]; then
    APART=""
    if git -C "$SRC_DIR" merge-base --is-ancestor "$EXE_COMMIT" "$SRC_COMMIT" 2>/dev/null; then
      APART=", $(git -C "$SRC_DIR" rev-list --count "$EXE_COMMIT..$SRC_COMMIT") commits later"
    elif git -C "$SRC_DIR" merge-base --is-ancestor "$SRC_COMMIT" "$EXE_COMMIT" 2>/dev/null; then
      APART=", $(git -C "$SRC_DIR" rev-list --count "$SRC_COMMIT..$EXE_COMMIT") commits earlier"
      STALE_ADVICE="larp.exe is the newer of the two: $0 --rebuild would go back to that source"
    fi
    STALE="was built from commit ${EXE_COMMIT:0:7}, and the source in $SRC_DIR is at ${SRC_COMMIT:0:7}$APART"
  elif [ "$EXE_STAMP" = "$EXE_COMMIT" ] && [ -n "$SRC_CHANGED" ]; then
    STALE="was built from commit ${EXE_COMMIT:0:7} as committed, and the source in $SRC_DIR has uncommitted changes"
  elif [ "$EXE_STAMP" != "$EXE_COMMIT" ] && [ -z "$SRC_CHANGED" ]; then
    STALE="was built with uncommitted changes that the source in $SRC_DIR (at ${SRC_COMMIT:0:7}) does not have"
  elif [ -f "$SRC_EXE" ] && [ "$SRC_EXE" -nt "$EXE_PATH" ] && ! cmp -s -- "$SRC_EXE" "$EXE_PATH"; then
    STALE="is older than the build in $SRC_EXE"
  fi
fi
if [ -n "$STALE" ]; then
  echo "warning: $EXE_PATH $STALE. $STALE_ADVICE, or set LARP_EXE=$EXE_PATH to run this build without the warning." | tee -a "$LOG" >&2
fi

# NVIDIA's driver. This launcher starts Proton's wine itself, so what Proton's own `proton`
# script does for an NVIDIA card is done here: the driver's NGX core (DLSS) and Proton's
# dxvk-nvapi (Reflex, and what NGX asks the card through) go into the prefix, and DXVK
# reports the card as NVIDIA's instead of an AMD one. On only where NVIDIA's kernel driver
# is loaded: without it nothing here changes the environment or the prefix. NVIDIA=0 keeps
# it off on a machine that has the driver but plays on another card (as does a
# MESA_VK_DEVICE_SELECT that names another vendor's card); NVIDIA=1 forces it.
NVIDIA_ON=0
MESA_SELECT="${MESA_VK_DEVICE_SELECT:-}"
MESA_SELECT="${MESA_SELECT,,}"
case "${NVIDIA:-auto}" in
  1)
    NVIDIA_ON=1
    NVIDIA_WHY="NVIDIA=1"
    ;;
  0)
    NVIDIA_WHY="NVIDIA=0"
    ;;
  auto)
    _nv_icd="${VK_DRIVER_FILES:-${VK_ICD_FILENAMES:-}}"
    _nv_icd="${_nv_icd,,}"
    _nv_drv="${VK_LOADER_DRIVERS_SELECT:-}"
    _nv_drv="${_nv_drv,,}"
    if [ ! -e /proc/driver/nvidia/version ]; then
      NVIDIA_WHY="no NVIDIA kernel driver"
    elif [ -n "$_nv_icd" ] && [[ "$_nv_icd" =~ radeon|amd|intel|nouveau|nvk ]] && [[ ! "$_nv_icd" =~ nvidia ]]; then
      NVIDIA_WHY="Vulkan ICD selection excludes NVIDIA"
    elif [ -n "$_nv_drv" ] && [[ "$_nv_drv" =~ radv|radeon|amd|intel|nouveau|nvk ]] && [[ ! "$_nv_drv" =~ nvidia ]]; then
      NVIDIA_WHY="VK_LOADER_DRIVERS_SELECT excludes NVIDIA"
    elif [ -n "${VKD3D_FILTER_DEVICE_NAME:-}" ] \
      && [[ ! "${VKD3D_FILTER_DEVICE_NAME,,}" =~ nvidia|geforce|rtx|gtx|quadro|tesla|titan ]] \
      && [[ "${VKD3D_FILTER_DEVICE_NAME,,}" =~ amd|radeon|radv|rx[[:space:]_-]?[0-9]|intel|arc|uhd|iris|xe|llvmpipe|lavapipe|nvk|nouveau|apple|mali|adreno|turnip|zink|swiftshader ]]; then
      NVIDIA_WHY="VKD3D_FILTER_DEVICE_NAME names another vendor's card"
    elif [ -z "${NODEVICE_SELECT:-}" ] && [ -n "${DRI_PRIME:-}" ] && [ "$DRI_PRIME" != "0" ] \
      && [[ "${DRI_PRIME,,}" =~ ^(0x)?0*[0-9a-f]{1,4}: ]] && [[ ! "${DRI_PRIME,,}" =~ ^(0x)?0*10de: ]]; then
      NVIDIA_WHY="DRI_PRIME names another vendor's card"
    elif [ -z "${NODEVICE_SELECT:-}" ] && { [ -z "${DRI_PRIME:-}" ] || [ "$DRI_PRIME" = "0" ]; } \
      && [[ "$MESA_SELECT" =~ ^(0x)?0*[0-9a-f]{1,4}: ]] && [[ ! "$MESA_SELECT" =~ ^(0x)?0*10de: ]]; then
      NVIDIA_WHY="MESA_VK_DEVICE_SELECT names another vendor's card"
    else
      NVIDIA_ON=1
      NVIDIA_WHY="kernel driver loaded"
    fi
    ;;
  *)
    echo "error: NVIDIA must be 1, 0 or auto (got '$NVIDIA')" >&2
    exit 1
    ;;
esac

# larp.exe loads _nvngx.dll, then nvngx.dll.
has_ngx_core() { is_pe64 "$1/_nvngx.dll" || is_pe64 "$1/nvngx.dll"; }

# The folder of the driver's Wine DLLs: nvidia/wine beside the libGLX_nvidia.so.0 the
# loader would take, which is how Proton finds it, then where distributions are known to
# put it.
find_nvidia_wine_dir() {
  local cands=() ld_dirs=() ldconfig_bin lib dir
  # The loader looks in LD_LIBRARY_PATH before its cache.
  if [ -n "${LD_LIBRARY_PATH:-}" ]; then
    IFS=: read -r -a ld_dirs <<< "$LD_LIBRARY_PATH"
    for dir in "${ld_dirs[@]}"; do
      if [ -n "$dir" ] && [ -e "$dir/libGLX_nvidia.so.0" ]; then
        cands+=("$(dirname "$(readlink -f "$dir/libGLX_nvidia.so.0")")/nvidia/wine")
      fi
    done
  fi
  for ldconfig_bin in ldconfig /sbin/ldconfig /usr/sbin/ldconfig; do
    command -v "$ldconfig_bin" >/dev/null 2>&1 || continue
    while IFS= read -r lib; do
      [ -e "$lib" ] || continue
      cands+=("$(dirname "$(readlink -f "$lib")")/nvidia/wine")
    done < <("$ldconfig_bin" -p 2>/dev/null | awk '/libGLX_nvidia\.so\.0 / && /x86-64/ && sub(/^.* => /, "")')
    break
  done
  cands+=(
    /usr/lib/nvidia/wine
    /usr/lib64/nvidia/wine
    /usr/lib/x86_64-linux-gnu/nvidia/wine
    /run/opengl-driver/lib/nvidia/wine
  )
  for dir in "${cands[@]}"; do
    if has_ngx_core "$dir"; then
      (cd "$dir" && pwd)
      return 0
    fi
  done
  return 1
}

NVIDIA_NGX_DIR=""
NVAPI_DIR=""
if [ "$NVIDIA_ON" -eq 1 ]; then
  if [ -n "${NVIDIA_WINE_DLL_DIR:-}" ]; then
    # A folder asked for by name has to be usable: a typo must not fall back silently.
    if ! has_ngx_core "$NVIDIA_WINE_DLL_DIR"; then
      echo "error: NVIDIA_WINE_DLL_DIR='$NVIDIA_WINE_DLL_DIR' has no 64-bit _nvngx.dll or nvngx.dll (unset it to have the launcher look for the driver's folder)" >&2
      exit 1
    fi
    NVIDIA_NGX_DIR="$(cd "$NVIDIA_WINE_DLL_DIR" && pwd)"
  else
    NVIDIA_NGX_DIR="$(find_nvidia_wine_dir || true)"
    if [ -z "$NVIDIA_NGX_DIR" ]; then
      echo "warning: the NVIDIA driver's Wine DLLs (nvidia/wine/nvngx.dll) were not found, so DLSS will not be available. Install the driver's userspace package for your distribution, or set NVIDIA_WINE_DLL_DIR=/path/to/nvidia/wine." >&2
    fi
  fi
  for nvapi_dir in \
    "$PROTON_LIB/lib/wine/nvapi/x86_64-windows" \
    "$PROTON_LIB/lib64/wine/nvapi/x86_64-windows" \
    "$PROTON_LIB/lib64/wine/nvapi" \
    "$PROTON_LIB/lib/wine/nvapi"; do
    if is_pe64 "$nvapi_dir/nvapi64.dll"; then
      NVAPI_DIR="$nvapi_dir"
      break
    fi
  done
  if [ -z "$NVAPI_DIR" ]; then
    echo "warning: $PROTON ships no dxvk-nvapi (nvapi64.dll), so DLSS and Reflex will not be available. Use a Proton build that has it (Proton-CachyOS, GE-Proton, or Steam Proton)." >&2
  fi
fi

# Wine / Proton runtime (set WINEDLLPATH before wineboot; leave LD_LIBRARY_PATH untouched)
export WINEPREFIX="$HERE/prefix"
export WINESERVER="$WINESERVER_BIN"
export WINEDEBUG="${WINEDEBUG:-fixme-all}"
export WINEFSYNC="${WINEFSYNC:-1}"
export GLIBC_TUNABLES="glibc.pthread.rseq=0"
NVAPI_OVERRIDES=""
if [ -n "$NVAPI_DIR" ]; then
  # With dxvk-nvapi there to answer, DXVK shows the card as NVIDIA's (it hides it otherwise).
  NVAPI_OVERRIDES="nvapi64=n;nvofapi64=n;"
  export DXVK_ENABLE_NVAPI="${DXVK_ENABLE_NVAPI:-1}"
fi
if [ -n "$NVIDIA_NGX_DIR" ]; then
  # NGX reads this where it cannot ask the adapter for the driver's folder.
  export NVIDIA_WINE_DLL_DIR="$NVIDIA_NGX_DIR"
fi
# Our overrides always win: Steam (non-Steam shortcut, Game Mode) exports its own WINEDLLOVERRIDES
# (e.g. dxgi=n); an inherited d3d12=b or dxgi=b would leave Wine's builtin D3D12 without a host device.
# Inherited entries for the DLLs we own are dropped; the rest are kept. With dxvk-nvapi in the
# prefix, its two DLLs are owned as well.
larp_dll_overrides() {
  local own="d3d12=n,b;d3d12core=n,b;dxgi=n,b;d3d11=n,b;d3dcompiler_47=n,b;${NVAPI_OVERRIDES}mmdevapi=b;winemenubuilder.exe=d"
  local kept_dlls="" entry name entries=()
  # Split into an array, not by an unquoted expansion: Wine takes entries such as
  # '*dxgi=n', which the shell would otherwise match against the files in this directory.
  IFS=';' read -r -a entries <<< "${1:-}"
  for entry in "${entries[@]}"; do
    name=${entry%%=*}
    case "$name" in
      d3d12|d3d12core|dxgi|d3d11|d3dcompiler_47|mmdevapi|winemenubuilder.exe|'') ;;
      nvapi64|nvofapi64) [ -n "$NVAPI_OVERRIDES" ] || kept_dlls="${kept_dlls:+$kept_dlls;}$entry" ;;
      *) kept_dlls="${kept_dlls:+$kept_dlls;}$entry" ;;
    esac
  done
  printf '%s\n' "${kept_dlls:+$kept_dlls;}$own"
}
WINEDLLOVERRIDES="$(larp_dll_overrides "${WINEDLLOVERRIDES:-}")"; export WINEDLLOVERRIDES
export DISABLE_LSFGVK=1

DLLPATHS=()
for d in lib/vkd3d lib64/vkd3d lib/wine lib64/wine; do
  [ -d "$PROTON_LIB/$d" ] && DLLPATHS+=("$PROTON_LIB/$d")
done
if [ ${#DLLPATHS[@]} -gt 0 ]; then
  WINEDLLPATH="$(IFS=:; printf '%s' "${DLLPATHS[*]}")${WINEDLLPATH:+:$WINEDLLPATH}"
  export WINEDLLPATH
fi

# Serialize prefix initialization & DLL syncing so concurrent launches cannot race
LOCK_FD=""
if command -v flock >/dev/null 2>&1; then
  exec {LOCK_FD}>"$WINEPREFIX/.larp-setup.lock"
  flock "$LOCK_FD"
fi

SYS32="$WINEPREFIX/drive_c/windows/system32"
RUNNER_STAMP="$WINEPREFIX/.larp-proton-runner"
MANAGED_VKD3D_FILE="$WINEPREFIX/.larp-managed-vkd3d"
PROTON_REAL="$(readlink -f "$PROTON" 2>/dev/null || printf '%s' "$PROTON")"
PROTON_VER="$(head -n 1 "$PROTON/version" 2>/dev/null || true)"
PROTON_ID="${PROTON_REAL}|${PROTON_VER}"
PREV_RUNNER="$(cat "$RUNNER_STAMP" 2>/dev/null || true)"

# Initialize or update Wine prefix if missing required artifacts or Proton runner changed
if [ ! -s "$WINEPREFIX/system.reg" ] || [ ! -f "$SYS32/kernel32.dll" ] || [ "$PREV_RUNNER" != "$PROTON_ID" ]; then
  echo "Initializing/updating Wine prefix at $WINEPREFIX (proton=$(basename "$PROTON")) ..." | tee -a "$LOG"
  set +e
  "$WINE" wineboot -u >>"$LOG" 2>&1
  wb_rc=$?
  "$WINESERVER_BIN" -w >>"$LOG" 2>&1
  ws_rc=$?
  set -e
  if [ "$wb_rc" -ne 0 ] || [ "$ws_rc" -ne 0 ] || [ ! -s "$WINEPREFIX/system.reg" ] || [ ! -f "$SYS32/kernel32.dll" ]; then
    {
      echo "error: Wine prefix initialization failed (wineboot=$wb_rc, wineserver=$ws_rc)"
      echo "Proton: $PROTON"
      echo "Last 30 lines of $LOG:"
      tail -n 30 -- "$LOG"
    } >&2
    exit 1
  fi
fi

# Install patched vkd3d-proton (Wave32 cap + TypedBuffer coherence face fix) if present.
# VKD3D_PROTON_USED says which build went into the prefix; the log records it.
if [ "$HAS_PATCHED_VKD3D" -eq 1 ]; then
  for vkd_dll in d3d12.dll d3d12core.dll; do
    if ! is_pe64 "$VKD3D_DIR/$vkd_dll"; then
      echo "error: $VKD3D_DIR/$vkd_dll is missing or not a 64-bit PE DLL" >&2
      exit 1
    fi
    install_if_changed "$VKD3D_DIR/$vkd_dll" "$SYS32/$vkd_dll" 1
  done
  VKD3D_PROTON_USED="patched ($VKD3D_DIR)"
else
  VKD3D_PROTON_USED="none (the prefix's own d3d12)"
  # Fall back to Proton's 64-bit vkd3d-proton DLLs if available
  FOUND_PROTON_VKD3D=0
  for vkd_dir in \
    "$PROTON_LIB/lib/wine/vkd3d-proton/x86_64-windows" \
    "$PROTON_LIB/lib64/wine/vkd3d-proton/x86_64-windows" \
    "$PROTON_LIB/lib64/wine/vkd3d-proton" \
    "$PROTON_LIB/lib/wine/vkd3d-proton"; do
    if is_pe64 "$vkd_dir/d3d12.dll" && is_pe64 "$vkd_dir/d3d12core.dll"; then
      install_if_changed "$vkd_dir/d3d12.dll" "$SYS32/d3d12.dll" 1
      install_if_changed "$vkd_dir/d3d12core.dll" "$SYS32/d3d12core.dll" 1
      FOUND_PROTON_VKD3D=1
      VKD3D_PROTON_USED="stock ($vkd_dir)"
      break
    fi
  done
  if [ "$FOUND_PROTON_VKD3D" -eq 0 ]; then
    echo "warning: could not find 64-bit vkd3d-proton d3d12.dll/d3d12core.dll in $PROTON; falling back to prefix/Wine builtin d3d12" >&2
  fi
  # The patches are for AMD on RADV; without them VKD3D_FORCE_WAVE32 does nothing.
  if has_amd_gpu; then
    echo "warning: the patched vkd3d-proton is not in $HERE/vkd3d-proton/. On an AMD GPU the build used instead leaves VKD3D_FORCE_WAVE32 without effect and character faces broken, and larp is not tested with it. Put the patched d3d12.dll and d3d12core.dll in $HERE/vkd3d-proton/ (see docs/LINUX-GUIDE.md)." | tee -a "$LOG" >&2
  fi
fi

# Install 64-bit DXVK dxgi.dll from Proton (never fall back to default_pfx, which holds Wine's builtin dxgi)
DXGI_SRC=""
DXGI_CANDS=(
  "$PROTON_LIB/lib/wine/dxvk/x86_64-windows/dxgi.dll"
  "$PROTON_LIB/lib64/wine/dxvk/x86_64-windows/dxgi.dll"
  "$PROTON_LIB/lib64/wine/dxvk/dxgi.dll"
  "$PROTON_LIB/lib/wine/dxvk/dxgi.dll"
)
for dxgi_cand in "${DXGI_CANDS[@]}"; do
  if is_pe64 "$dxgi_cand"; then
    DXGI_SRC="$dxgi_cand"
    break
  fi
done
if [ -z "$DXGI_SRC" ]; then
  {
    echo "error: could not find a 64-bit DXVK dxgi.dll in $PROTON"
    echo "Searched:"
    printf '  %s\n' "${DXGI_CANDS[@]}"
    echo "Use a Proton build that ships DXVK (Proton-CachyOS, GE-Proton, or Steam Proton)."
  } >&2
  exit 1
fi
install_if_changed "$DXGI_SRC" "$SYS32/dxgi.dll" 1

# larp.exe compiles its host ray-tracing compute shaders with d3dcompiler_47. Wine's
# builtin compiler (libvkd3d-shader) is reported to fail on them (Load4 and InterlockedAdd
# on RWByteAddressBuffer, E5005), which turns host ray tracing off (degraded lighting). A
# native 64-bit Microsoft d3dcompiler_47.dll named by D3DCOMPILER_47, or found in bin/,
# beside larp.exe or in deps/, is installed into the prefix. The launcher keeps track of
# its own copy: what was there before comes back when the source is gone.
MANAGED_D3DCOMPILER_FILE="$WINEPREFIX/.larp-managed-d3dcompiler"
PREFIX_D3DCOMPILER="$SYS32/d3dcompiler_47.dll"
SAVED_D3DCOMPILER="$SYS32/d3dcompiler_47.dll.larp-saved"
# Wine's own DLLs carry this in their DOS stub.
is_wine_builtin() { head -c 128 -- "$1" 2>/dev/null | grep -aqE 'Wine (builtin|placeholder) DLL'; }

NATIVE_D3DCOMPILER=""
d3dcompiler_bad=""
if [ -n "${D3DCOMPILER_47:-}" ]; then
  # A path asked for by name has to be usable: a typo must not fall back silently.
  if ! is_pe64 "$D3DCOMPILER_47"; then
    echo "error: D3DCOMPILER_47='$D3DCOMPILER_47' is not a 64-bit Windows PE DLL" >&2
    exit 1
  fi
  NATIVE_D3DCOMPILER="$D3DCOMPILER_47"
else
  for d3dcompiler_cand in \
    "$BIN/d3dcompiler_47.dll" \
    "$(dirname "$EXE_PATH")/d3dcompiler_47.dll" \
    "$HERE/deps/d3dcompiler_47.dll"; do
    [ -f "$d3dcompiler_cand" ] || continue
    if is_pe64 "$d3dcompiler_cand"; then
      NATIVE_D3DCOMPILER="$d3dcompiler_cand"
      break
    fi
    # bin/ and the directory of larp.exe are usually the same place: one warning.
    [ "$d3dcompiler_cand" -ef "$d3dcompiler_bad" ] && continue
    d3dcompiler_bad="$d3dcompiler_cand"
    echo "warning: ignoring $d3dcompiler_cand: not a 64-bit Windows PE DLL (a 32-bit/SysWOW64 d3dcompiler_47.dll cannot be used by larp.exe)" >&2
  done
fi
if [ -n "$NATIVE_D3DCOMPILER" ]; then
  if [ ! -f "$MANAGED_D3DCOMPILER_FILE" ] && [ -f "$PREFIX_D3DCOMPILER" ] && [ ! -L "$PREFIX_D3DCOMPILER" ] \
      && cmp -s "$NATIVE_D3DCOMPILER" "$PREFIX_D3DCOMPILER"; then
    : # The prefix already has this very DLL, put there by the user: it stays theirs.
  else
    # What the prefix had is set aside, not lost: the user's own native copy, or Wine's
    # builtin, which Wine does not load once its file is gone from system32.
    if [ ! -f "$MANAGED_D3DCOMPILER_FILE" ] && [ ! -e "$SAVED_D3DCOMPILER" ] \
        && [ -f "$PREFIX_D3DCOMPILER" ] && [ ! -L "$PREFIX_D3DCOMPILER" ]; then
      mv -f "$PREFIX_D3DCOMPILER" "$SAVED_D3DCOMPILER"
    fi
    install_if_changed "$NATIVE_D3DCOMPILER" "$PREFIX_D3DCOMPILER" 1
    : > "$MANAGED_D3DCOMPILER_FILE"
  fi
else
  if [ -f "$MANAGED_D3DCOMPILER_FILE" ]; then
    # Our copy's source is gone: the prefix gets back what it had.
    rm -f "$PREFIX_D3DCOMPILER"
    if [ -f "$SAVED_D3DCOMPILER" ]; then
      mv -f "$SAVED_D3DCOMPILER" "$PREFIX_D3DCOMPILER"
    fi
    rm -f "$MANAGED_D3DCOMPILER_FILE"
  fi
  if ! is_pe64 "$PREFIX_D3DCOMPILER" || is_wine_builtin "$PREFIX_D3DCOMPILER"; then
    echo "warning: no native d3dcompiler_47.dll found, so Wine's builtin HLSL compiler is used and host ray tracing may be disabled (degraded lighting). Run ./start.sh --setup (or --prompt-licenses), put a 64-bit Microsoft d3dcompiler_47.dll in $BIN/, or set D3DCOMPILER_47=/path/to/d3dcompiler_47.dll." >&2
  fi
fi

# Seed/repair Proton's 64-bit libvkd3d support DLLs (needed by Wine's builtin d3dcompiler_47 -> wined3d
# chain on fresh prefixes without a native d3dcompiler_47.dll). Search 64-bit paths before flat lib/.
VKD3D_SRC=""
for vkd3d_dir in \
  "$PROTON_LIB/lib/vkd3d/x86_64-windows" \
  "$PROTON_LIB/lib64/vkd3d/x86_64-windows" \
  "$PROTON_LIB/share/default_pfx/drive_c/windows/system32" \
  "$PROTON_LIB/lib64/vkd3d" \
  "$PROTON_LIB/lib/vkd3d"; do
  if is_pe64 "$vkd3d_dir/libvkd3d-shader-1.dll"; then
    VKD3D_SRC="$vkd3d_dir"
    break
  fi
done

PREV_MANAGED_VKD3D=""
if [ -f "$MANAGED_VKD3D_FILE" ]; then
  PREV_MANAGED_VKD3D="$(cat "$MANAGED_VKD3D_FILE")"
fi
NEW_MANAGED_VKD3D=()
for vkd3d_dll in libvkd3d-1.dll libvkd3d-shader-1.dll libvkd3d-utils-1.dll; do
  if [ -n "$VKD3D_SRC" ] && is_pe64 "$VKD3D_SRC/$vkd3d_dll"; then
    install_if_changed "$VKD3D_SRC/$vkd3d_dll" "$SYS32/$vkd3d_dll" 1
    NEW_MANAGED_VKD3D+=("$vkd3d_dll")
  elif printf '%s\n' "$PREV_MANAGED_VKD3D" | grep -qxF "$vkd3d_dll"; then
    # Remove stale launcher-managed copy if user switched to a runner that no longer ships it
    rm -f "$SYS32/$vkd3d_dll"
  fi
done
if [ ${#NEW_MANAGED_VKD3D[@]} -gt 0 ]; then
  printf '%s\n' "${NEW_MANAGED_VKD3D[@]}" > "$MANAGED_VKD3D_FILE"
else
  rm -f "$MANAGED_VKD3D_FILE"
fi

# Optional: if user placed 64-bit amdxcffx64.dll for FSR 4 in fsr4/ or bin/fsr/, install it into system32
FSR4_DLL_FOUND=0
for fsr4_cand in "$HERE/fsr4/amdxcffx64.dll" "$HERE/bin/fsr/amdxcffx64.dll"; do
  if is_pe64 "$fsr4_cand"; then
    install_if_changed "$fsr4_cand" "$SYS32/amdxcffx64.dll"
    FSR4_DLL_FOUND=1
    break
  fi
done

# FSR 4 frame generation (--fsr4-fg, FSR4_FG=1). Proton's amdxc64.dll hands every FidelityFX
# request to amdxcffx64.dll only with FSR4_UPGRADE=1 (without it, frame generation stays on
# 3.1). DXIL_SPIRV_CONFIG=wmma_rdna3_workaround has it report FP8 matrix work on RDNA3 and
# vkd3d-proton emulate it in FP16 (the bundled build has extended emulation); larp hides it
# again while the upscaler is made, which keeps FSR 4's upscaler on its INT8 model. RDNA4
# runs FP8 natively and is left without it, so its upscaler keeps the FP8 model; when it is
# not clear that the game plays on RDNA4, or DXIL_SPIRV_CONFIG already asks for the
# workaround, it stays. FSR4_FG_FP8_EMULATION=1|0 forces it on or off (checked, and lowered to
# lower case, by larp_validate_options). dxil-spirv reads DXIL_SPIRV_CONFIG as one exact value.
case "$FSR4_FG" in
  1|on|yes|true)
    if [ "$FSR4_DLL_FOUND" != 1 ]; then
      echo "error: --fsr4-fg needs a 64-bit amdxcffx64.dll in $HERE/fsr4/ or $HERE/bin/fsr/ (the FSR 4 driver DLL; Proton's upscaler manifest lists it as fsr_40_drv)" >&2
      exit 1
    fi
    export FSR4_UPGRADE=1
    case "${FSR4_FG_FP8_EMULATION:-auto}" in
      1|on|yes|true) fsr4_emulate=1 ;;
      0|off|no|false) fsr4_emulate=0 ;;
      *)
        if [ "${DXIL_SPIRV_CONFIG:-}" = wmma_rdna3_workaround ]; then
          fsr4_emulate=1
        elif [ "$NVIDIA_ON" -eq 0 ] && has_rdna4_gpu "$MESA_SELECT"; then
          fsr4_emulate=0
        else
          fsr4_emulate=1
          if [ -n "$RDNA4_ID" ] && [ -n "$RDNA4_OTHERS" ]; then
            if [ -n "$RDNA4_CHOOSER" ]; then
              rdna4_fix="If $RDNA4_CHOOSER picks the RDNA4 card, set FSR4_FG_FP8_EMULATION=0"
            elif [ -n "${NODEVICE_SELECT:-}" ]; then
              rdna4_fix="If the game plays on the RDNA4 card, set FSR4_FG_FP8_EMULATION=0"
            else
              rdna4_fix="If the game plays on the RDNA4 card, set MESA_VK_DEVICE_SELECT=1002:$RDNA4_ID! (the game then sees only that card) or FSR4_FG_FP8_EMULATION=0"
            fi
            echo "warning: --fsr4-fg keeps FP8 emulated, so FSR 4's upscaler stays on its INT8 model: beside the RDNA4 card (1002:$RDNA4_ID) the game may play on another AMD GPU${RDNA4_CHOOSER:+ ($RDNA4_CHOOSER chooses)}: $RDNA4_OTHERS. $rdna4_fix. If it plays on the other GPU, FSR4_FG_FP8_EMULATION=1 keeps the emulation and hides this warning." | tee -a "$LOG" >&2
          fi
        fi
        ;;
    esac
    if [ "$fsr4_emulate" = 1 ]; then
      if [ -n "${DXIL_SPIRV_CONFIG:-}" ] && [ "$DXIL_SPIRV_CONFIG" != "wmma_rdna3_workaround" ]; then
        echo "warning: --fsr4-fg replaces DXIL_SPIRV_CONFIG=$DXIL_SPIRV_CONFIG with wmma_rdna3_workaround" >&2
      fi
      export DXIL_SPIRV_CONFIG=wmma_rdna3_workaround
      FSR4_FG_SHOWN=on
    else
      if [ "${DXIL_SPIRV_CONFIG:-}" = wmma_rdna3_workaround ]; then
        echo "warning: FSR4_FG_FP8_EMULATION=0 unsets DXIL_SPIRV_CONFIG=wmma_rdna3_workaround" >&2
        unset DXIL_SPIRV_CONFIG
      fi
      FSR4_FG_SHOWN="on (native FP8)"
    fi
    ;;
  *)
    FSR4_FG_SHOWN=off
    ;;
esac

# NVIDIA: the driver's NGX core and Proton's dxvk-nvapi, where larp.exe loads them by name.
# The launcher lists its own copies with their checksums. One that still is what it put
# there follows its source (the NGX core has to match the driver) and leaves the prefix
# when NVIDIA setup is off or the source is gone. Anything else found in their place is
# not the launcher's: it is set aside first and comes back afterwards. One put over the
# launcher's copy later is left alone, and stays listed (with the checksum it does not
# have) so that it is still known as that at the next start.
MANAGED_NVIDIA_FILE="$WINEPREFIX/.larp-managed-nvidia"
PREV_MANAGED_NVIDIA=""
if [ -f "$MANAGED_NVIDIA_FILE" ]; then
  PREV_MANAGED_NVIDIA="$(cat "$MANAGED_NVIDIA_FILE")"
fi
file_sha256() { sha256sum -- "$1" 2>/dev/null | cut -d' ' -f1; }
NEW_MANAGED_NVIDIA=()
for nv_dll in _nvngx.dll nvngx.dll nvapi64.dll nvofapi64.dll; do
  case "$nv_dll" in
    *nvngx.dll) nv_src="${NVIDIA_NGX_DIR:+$NVIDIA_NGX_DIR/$nv_dll}" ;;
    *) nv_src="${NVAPI_DIR:+$NVAPI_DIR/$nv_dll}" ;;
  esac
  nv_dst="$SYS32/$nv_dll"
  nv_saved="$nv_dst.larp-saved"
  nv_hash="$(printf '%s\n' "$PREV_MANAGED_NVIDIA" | awk -v n="$nv_dll" '$1 == n { print $2; exit }')"
  nv_ours=0
  if [ -n "$nv_hash" ] && [ -f "$nv_dst" ] && [ ! -L "$nv_dst" ] && [ "$(file_sha256 "$nv_dst")" = "$nv_hash" ]; then
    nv_ours=1
  fi
  if [ -n "$nv_src" ] && is_pe64 "$nv_src"; then
    if [ "$nv_ours" -eq 0 ] && { [ -e "$nv_dst" ] || [ -L "$nv_dst" ]; }; then
      if [ -f "$nv_dst" ] && [ ! -L "$nv_dst" ] && cmp -s "$nv_src" "$nv_dst"; then
        if [ -n "$nv_hash" ]; then
          # Where the launcher had a copy, this very DLL is its own: a start that was
          # stopped between the copy and the list leaves it like this.
          NEW_MANAGED_NVIDIA+=("$nv_dll $(file_sha256 "$nv_dst")")
        fi
        continue # Otherwise it was put there by someone else and stays theirs.
      fi
      if [ -z "$nv_hash" ] && [ ! -e "$nv_saved" ] && [ ! -L "$nv_saved" ]; then
        mv -f "$nv_dst" "$nv_saved"
      else
        if [ -n "$nv_hash" ]; then
          NEW_MANAGED_NVIDIA+=("$nv_dll $nv_hash")
        fi
        echo "warning: $nv_dst is not the launcher's copy and is left as it is; delete it to have the launcher install $nv_src" >&2
        continue
      fi
    fi
    install_if_changed "$nv_src" "$nv_dst" 1
    NEW_MANAGED_NVIDIA+=("$nv_dll $(file_sha256 "$nv_dst")")
  else
    if [ "$nv_ours" -eq 1 ]; then
      rm -f "$nv_dst"
    elif [ -n "$nv_hash" ] && { [ -e "$nv_dst" ] || [ -L "$nv_dst" ]; }; then
      NEW_MANAGED_NVIDIA+=("$nv_dll $nv_hash")
    fi
    if [ ! -e "$nv_dst" ] && [ ! -L "$nv_dst" ] && { [ -e "$nv_saved" ] || [ -L "$nv_saved" ]; }; then
      mv -f "$nv_saved" "$nv_dst"
    fi
  fi
done
if [ ${#NEW_MANAGED_NVIDIA[@]} -gt 0 ]; then
  printf '%s\n' "${NEW_MANAGED_NVIDIA[@]}" > "$MANAGED_NVIDIA_FILE"
else
  rm -f "$MANAGED_NVIDIA_FILE"
fi

printf '%s\n' "$PROTON_ID" > "$RUNNER_STAMP"

if [ -n "$LOCK_FD" ]; then
  exec {LOCK_FD}>&-
fi

# A launch via a Steam (non-Steam-game) shortcut injects its own Fossilize capture layer
# (ENABLE_VK_LAYER_VALVE_steam_fossilize_1=1, STEAM_FOSSILIZE_DUMP_PATH=...) and its
# own MESA_SHADER_CACHE_DIR/MAX_SIZE (Steam's shadercache, usually 5G), which an
# inherited ${VAR:-default} below would keep. The Fossilize layer re-records every
# one of larp's ~83,600 recreated pipelines on each boot (a ~244 MB .foz dump per
# run, Steam's own, never read back here) and costs CPU per pipeline creation for
# no benefit; Steam's cache override starves larp's own Mesa shader cache of its
# directory and size. Both are undone unless LARP_KEEP_STEAM_MESA_CACHE=1 asks to
# keep Steam's cache (the Fossilize layer is always disabled; it is never useful
# to this launcher). The cache variables are only Steam's when Steam started the
# launcher, which its own variables show: set by hand for a start from a terminal,
# they are the user's and are kept.
FROM_STEAM=0
if [ -n "${SteamGameId:-}${SteamAppId:-}${SteamEnv:-}${ENABLE_VK_LAYER_VALVE_steam_fossilize_1:-}" ] \
  || compgen -v STEAM_FOSSILIZE_ >/dev/null; then
  FROM_STEAM=1
fi
export DISABLE_VK_LAYER_VALVE_steam_fossilize_1=1
for k in $(env | grep -o '^STEAM_FOSSILIZE_[A-Z0-9_]*' || true); do unset "$k"; done
if [ "$FROM_STEAM" -eq 1 ] && [ "${LARP_KEEP_STEAM_MESA_CACHE:-0}" != "1" ]; then
  unset MESA_SHADER_CACHE_DIR MESA_SHADER_CACHE_MAX_SIZE
fi

# Vulkan / Mesa / vkd3d-proton settings
export MESA_SHADER_CACHE_DIR="${MESA_SHADER_CACHE_DIR:-$HERE/cache/mesa}"
export MESA_SHADER_CACHE_MAX_SIZE="${MESA_SHADER_CACHE_MAX_SIZE:-32G}"
# The NVIDIA driver's own shader cache, the counterpart of Mesa's above (other
# drivers ignore these). Wine is run directly, not through Proton's script, so
# without them the driver keeps its default cache: one folder for every
# program, capped at about 1 GB, while larp makes some 100,000 pipelines. That
# cache is what serves a pipeline again when larp's own blob of it is passed
# over while its code stays the same (a new vkd3d-proton build, a change in
# how larp names its blobs), so an NVIDIA card then compiled the whole set
# anew, 30 minutes to 2 hours on 8 cores. A new driver or a changed
# translation still compiles anew: neither cache has that code.
# Taken from larp-xmem's linux/run.sh, with a cap where it sets no limit.
export __GL_SHADER_DISK_CACHE="${__GL_SHADER_DISK_CACHE:-1}"
export __GL_SHADER_DISK_CACHE_PATH="${__GL_SHADER_DISK_CACHE_PATH:-$HERE/cache/nvidia}"
export __GL_SHADER_DISK_CACHE_SIZE="${__GL_SHADER_DISK_CACHE_SIZE:-34359738368}"
# A set cache path makes the driver write the older v3 file format, whose
# index holds 32-bit offsets: once a cache file passes 4 GiB, new pipelines
# are still appended to it but never indexed, so they are compiled again at
# every launch and the file keeps growing. 0 keeps the current v4 format
# (64-bit offsets), as for the driver's default path. Seen in the 620.85.02
# driver code; a cache already written in the older format is emptied once,
# so on such a cache the first start after this change compiles anew.
export __GL_SHADER_DISK_CACHE_FORMAT_COMPATIBILITY="${__GL_SHADER_DISK_CACHE_FORMAT_COMPATIBILITY:-0}"
# The driver takes its cache file with a lock that does not wait (lockf F_TLOCK, 620.85.02): a
# run started while the last one is still ending and holds it gets no cache for its whole run
# and compiles every pipeline anew. Wait (up to 60 s) for the files' locks to go. Only with
# NVIDIA's driver in use. Locks are matched by inode alone: on btrfs /proc/locks names the
# filesystem's device, not the subvolume's that stat reports, so a device match would miss.
if [ "$NVIDIA_ON" = 1 ]; then
  for (( waited = 0; waited < 60; waited++ )); do
    held=0
    while read -r ino; do
      grep -q ":$ino " /proc/locks 2>/dev/null && held=1
    done < <(find "$__GL_SHADER_DISK_CACHE_PATH" -type f \( -name '*.toc' -o -name '*.bin' \) -printf '%i\n' 2>/dev/null)
    (( held )) || break
    (( waited )) || echo "[launcher] waiting for the last run to let go of the NVIDIA shader cache" >&2
    sleep 1
  done
  (( waited < 60 )) || echo "[launcher] warning: the NVIDIA shader cache is still locked after 60 s; this run may compile its pipelines anew" >&2
fi
export VKD3D_DEBUG="${VKD3D_DEBUG:-err}"
# no_descriptor_heap avoids a black screen in-world on vkd3d-proton 3.2 + RADV by using
# VK_EXT_descriptor_buffer instead of VK_EXT_descriptor_heap. On NVIDIA, the legacy
# descriptor_buffer path triggers deterministic Xid 13 MMU faults in-world, so leave
# VK_EXT_descriptor_heap active there unless VKD3D_CONFIG is explicitly overridden.
# Resolve the selected Vulkan adapter in effective Vulkan precedence order before falling
# back to NVIDIA_ON:
#   1. Vulkan loader ICD restriction (VK_DRIVER_FILES / VK_ICD_FILENAMES / VK_LOADER_DRIVERS_SELECT)
#   2. Explicit vendor tokens in VKD3D_FILTER_DEVICE_NAME (ambiguous substrings like "5090" fall through)
#   3. Mesa device-select layer when NODEVICE_SELECT is empty: DRI_PRIME before MESA_VK_DEVICE_SELECT
#      (matching has_rdna4_gpu and Mesa's device_select_layer.c)
#   4. Fallback to NVIDIA_ON.
VKD3D_USES_NVIDIA=""
_vkd3d_icd="${VK_DRIVER_FILES:-${VK_ICD_FILENAMES:-}}"
_vkd3d_icd="${_vkd3d_icd,,}"
if [ -n "$_vkd3d_icd" ]; then
  if [[ "$_vkd3d_icd" =~ nvidia ]] && [[ ! "$_vkd3d_icd" =~ radeon|amd|intel|nouveau|nvk ]]; then
    VKD3D_USES_NVIDIA=1
  elif [[ "$_vkd3d_icd" =~ radeon|amd|intel|nouveau|nvk ]] && [[ ! "$_vkd3d_icd" =~ nvidia ]]; then
    VKD3D_USES_NVIDIA=0
  fi
fi
if [ -z "$VKD3D_USES_NVIDIA" ] && [ -n "${VK_LOADER_DRIVERS_SELECT:-}" ]; then
  _vkd3d_drv="${VK_LOADER_DRIVERS_SELECT,,}"
  if [[ "$_vkd3d_drv" =~ nvidia ]] && [[ ! "$_vkd3d_drv" =~ radv|radeon|amd|intel|nouveau|nvk ]]; then
    VKD3D_USES_NVIDIA=1
  elif [[ "$_vkd3d_drv" =~ radv|radeon|amd|intel|nouveau|nvk ]] && [[ ! "$_vkd3d_drv" =~ nvidia ]]; then
    VKD3D_USES_NVIDIA=0
  fi
fi
if [ -z "$VKD3D_USES_NVIDIA" ] && [ -n "${VKD3D_FILTER_DEVICE_NAME:-}" ]; then
  _vkd3d_filter="${VKD3D_FILTER_DEVICE_NAME,,}"
  if [[ "$_vkd3d_filter" =~ nvidia|geforce|rtx|gtx|quadro|tesla|titan ]]; then
    VKD3D_USES_NVIDIA=1
  elif [[ "$_vkd3d_filter" =~ amd|radeon|radv|rx[[:space:]_-]?[0-9]|intel|arc|uhd|iris|xe|llvmpipe|lavapipe|nvk|nouveau|apple|mali|adreno|turnip|zink|swiftshader ]]; then
    VKD3D_USES_NVIDIA=0
  fi
fi
if [ -z "$VKD3D_USES_NVIDIA" ] && [ -z "${NODEVICE_SELECT:-}" ]; then
  if [ -n "${DRI_PRIME:-}" ] && [ "${DRI_PRIME}" != "0" ]; then
    _vkd3d_prime="${DRI_PRIME,,}"
    _vkd3d_prime="${_vkd3d_prime%!}"
    if [[ "$_vkd3d_prime" =~ ^(0x)?0*([0-9a-f]{1,4}): ]]; then
      if [[ "${BASH_REMATCH[2]}" =~ ^0*10de$ ]]; then
        VKD3D_USES_NVIDIA=1
      else
        VKD3D_USES_NVIDIA=0
      fi
    elif [[ "$_vkd3d_prime" =~ ^pci-([0-9a-f]{4})_([0-9a-f]{2})_([0-9a-f]{2})_([0-9a-f])$ ]]; then
      _vkd3d_pci="${BASH_REMATCH[1]}:${BASH_REMATCH[2]}:${BASH_REMATCH[3]}.${BASH_REMATCH[4]}"
      _vkd3d_vendor_file="${_VKD3D_SYS_PCI_DIR:-/sys/bus/pci/devices}/$_vkd3d_pci/vendor"
      if [ -r "$_vkd3d_vendor_file" ]; then
        _vkd3d_vendor="$(tr -d '[:space:]' < "$_vkd3d_vendor_file")"
        if [ "${_vkd3d_vendor,,}" = "0x10de" ]; then
          VKD3D_USES_NVIDIA=1
        else
          VKD3D_USES_NVIDIA=0
        fi
      fi
    elif [[ "$_vkd3d_prime" =~ ^[1-9][0-9]*$ ]]; then
      _vkd3d_drm="${_VKD3D_SYS_DRM_DIR:-/sys/class/drm}"
      _vkd3d_idx=0
      for _vkd3d_card in "$_vkd3d_drm"/card[0-9]*/device; do
        [ -r "$_vkd3d_card/vendor" ] || continue
        [[ "$(basename "${_vkd3d_card%/device}")" =~ ^card[0-9]+$ ]] || continue
        _vkd3d_boot=0
        if [ -r "$_vkd3d_card/boot_vga" ]; then
          _vkd3d_boot="$(tr -d '[:space:]' < "$_vkd3d_card/boot_vga")"
        fi
        [ "$_vkd3d_boot" = "1" ] && continue
        _vkd3d_idx=$((_vkd3d_idx + 1))
        if [ "$_vkd3d_idx" -eq "$_vkd3d_prime" ]; then
          _vkd3d_vendor="$(tr -d '[:space:]' < "$_vkd3d_card/vendor")"
          if [ "${_vkd3d_vendor,,}" = "0x10de" ]; then
            VKD3D_USES_NVIDIA=1
          else
            VKD3D_USES_NVIDIA=0
          fi
          break
        fi
      done
    fi
  elif [ -n "${MESA_VK_DEVICE_SELECT:-}" ]; then
    _vkd3d_mesa="${MESA_VK_DEVICE_SELECT,,}"
    if [[ "$_vkd3d_mesa" =~ ^(0x)?0*([0-9a-f]{1,4}): ]]; then
      if [[ "${BASH_REMATCH[2]}" =~ ^0*10de$ ]]; then
        VKD3D_USES_NVIDIA=1
      else
        VKD3D_USES_NVIDIA=0
      fi
    fi
  fi
fi
if [ -z "$VKD3D_USES_NVIDIA" ]; then
  VKD3D_USES_NVIDIA="$NVIDIA_ON"
fi
if [ "$VKD3D_USES_NVIDIA" -eq 1 ]; then
  DEFAULT_VKD3D_CONFIG="dxr11"
else
  DEFAULT_VKD3D_CONFIG="dxr11,no_descriptor_heap"
fi
export VKD3D_CONFIG="${VKD3D_CONFIG:-$DEFAULT_VKD3D_CONFIG}"
if [ "$VKD3D_USES_NVIDIA" -eq 1 ] && [[ ",${VKD3D_CONFIG,,}," == *",no_descriptor_heap,"* ]]; then
  echo "warning: VKD3D_CONFIG includes no_descriptor_heap on NVIDIA (may cause Xid 13 MMU faults); remove VKD3D_CONFIG from options.ini to use the default (dxr11)" >&2
elif [ "$VKD3D_USES_NVIDIA" -eq 0 ] && [[ ",${VKD3D_CONFIG,,}," != *",no_descriptor_heap,"* ]]; then
  echo "warning: VKD3D_CONFIG replaces the default ($DEFAULT_VKD3D_CONFIG) and omits no_descriptor_heap. For diagnostics with the usual heap path, keep the default flags and append your options." >&2
fi
# vkd3d-proton reports the card's own wave widths and larp.exe translates for the widest:
# 64 on AMD RDNA, the console's own width, and 32 on NVIDIA. VKD3D_FORCE_WAVE32=1 forces
# 32 instead: it caps WaveLaneCountMax to 32 and forces Wave32 subgroups on RADV.
if [ -n "${VKD3D_FORCE_WAVE32:-}" ]; then export VKD3D_FORCE_WAVE32; fi
# Only the patched build reads it.
WAVE32_SHOWN="${VKD3D_FORCE_WAVE32:-auto}"
if [ "$HAS_PATCHED_VKD3D" -ne 1 ]; then
  WAVE32_SHOWN="$WAVE32_SHOWN (no effect: vkd3d-proton is not the patched build)"
fi

# Wine's Wayland driver (WAYLAND=1), as Proton's own script sets it up for PROTON_ENABLE_WAYLAND:
# a native Wayland window, which HDR output on a Wayland desktop needs (XWayland windows are
# SDR). The X11 driver is turned off, which every build obeys; WINE_GRAPHICS_DRIVER is only
# read by some (GE-Proton), and with it alone the others stay on X11.
WAYLAND_MODE="x11"
if [ "${WAYLAND:-0}" = "1" ] && [ "$USE_GAMESCOPE" = 1 ]; then
  # Inside gamescope the title must draw into gamescope's own X server; a
  # Wayland window would go to the desktop's compositor instead.
  echo "warning: WAYLAND=1 is ignored with gamescope=1; for HDR add --hdr-enabled to gamescope_args and set HDR=on" >&2
elif [ "${WAYLAND:-0}" = "1" ]; then
  if [ -z "${WAYLAND_DISPLAY:-}" ]; then
    echo "warning: WAYLAND=1 but WAYLAND_DISPLAY is not set; using X11" >&2
  elif [ ! -f "$PROTON_LIB/lib/wine/x86_64-unix/winewayland.so" ] && [ ! -f "$PROTON_LIB/lib64/wine/x86_64-unix/winewayland.so" ]; then
    echo "warning: WAYLAND=1 but $(basename "$PROTON") has no winewayland.so; using X11" >&2
  else
    WAYLAND_MODE="wayland"
    export WINE_GRAPHICS_DRIVER=wayland
    export WINEDLLOVERRIDES="$WINEDLLOVERRIDES;winex11.drv=d;winewayland.drv=b"
    export WINE_USE_EGL=1
    export WINE_DISABLE_FULLSCREEN_HACK=1
    # GE-Proton's layer that lets Wine give the driver the HDR swapchain's colour space.
    HDR_LAYER_DIR="$PROTON_LIB/share/hdr-colorspace/explicit_layer.d"
    if [ -d "$HDR_LAYER_DIR" ] && [ "${DISABLE_WINE_HDR_COLORSPACE_LAYER:-0}" = "0" ]; then
      export VK_ADD_LAYER_PATH="${VK_ADD_LAYER_PATH:+$VK_ADD_LAYER_PATH:}$HDR_LAYER_DIR"
      if [ -n "${VK_LAYER_PATH:-}" ]; then export VK_LAYER_PATH="$VK_LAYER_PATH:$HDR_LAYER_DIR"; fi
      export WINE_HDR_COLORSPACE_LAYER=1
    fi
  fi
fi

# Save supported user overrides before cleaning inherited LARP_* variables
NO_NETNS="${LARP_NO_NETNS:-0}"
USER_RESOLUTION="${RESOLUTION:-${LARP_RESOLUTION:-}}"
# In gamescope the title renders at gamescope's game size, not at the size
# saved in its settings, so gamescope adds bars rather than squeezing it.
if [ -n "${GAMESCOPE_GAME_SIZE:-}" ]; then USER_RESOLUTION="$GAMESCOPE_GAME_SIZE"; fi
USER_FOV_SCALE="${FOV_SCALE:-${LARP_FOV_SCALE:-}}"
USER_UPSCALER="${UPSCALER:-${LARP_UPSCALER:-}}"
USER_HDR="${HDR:-${LARP_HDR:-}}"
USER_HDR_PEAK="${HDR_PEAK:-${LARP_HDR_PEAK:-}}"
USER_HDR_PAPER_WHITE="${HDR_PAPER_WHITE:-${LARP_HDR_PAPER_WHITE:-}}"
USER_HDR_UI_WHITE="${HDR_UI_WHITE:-${LARP_HDR_UI_WHITE:-}}"
USER_HDR_TONEMAP="${HDR_TONEMAP:-${LARP_HDR_TONEMAP:-}}"
USER_SONY_PAD="${SONY_PAD:-${LARP_SONY_PAD:-}}"
USER_DUALSENSE_RUMBLE="${DUALSENSE_RUMBLE:-${LARP_DUALSENSE_RUMBLE:-}}"
USER_RUMBLE_GAIN="${RUMBLE_GAIN:-${LARP_RUMBLE_GAIN:-}}"
USER_FSR_FG_PROXY="${FSR_FG_PROXY:-${LARP_FSR_FG_PROXY:-}}"
USER_FSR_SWAPCHAIN_VERSION="${FSR_SWAPCHAIN_VERSION:-${LARP_FSR_SWAPCHAIN_VERSION:-}}"
USER_HAPTICS_GAIN_DB="${HAPTICS_GAIN_DB:-${LARP_HAPTICS_GAIN_DB:-}}"
USER_HAPTICS_LOG="${HAPTICS_LOG:-${LARP_HAPTICS_LOG:-}}"
USER_PAD_TRACE="${PAD_TRACE:-${LARP_PAD_TRACE:-}}"
USER_SPEAKER="${SPEAKER:-${LARP_SPEAKER:-}}"
USER_SPEAKER_GAIN_DB="${SPEAKER_GAIN_DB:-${LARP_SPEAKER_GAIN_DB:-}}"
USER_SPEAKER_SCANNER="${SPEAKER_SCANNER:-${LARP_SPEAKER_SCANNER:-}}"
USER_PAD_EFFECTS_LOG="${PAD_EFFECTS_LOG:-${LARP_PAD_EFFECTS_LOG:-}}"
USER_DUALSENSE_ICONS="${DUALSENSE_ICONS:-${LARP_DUALSENSE_ICONS:-auto}}"
USER_DUALSENSE_ICONS_PATH="${DUALSENSE_ICONS_PATH:-${LARP_DUALSENSE_ICONS_PATH:-}}"
USER_PHONE_PHOTO_BACK="${PHONE_PHOTO_BACK:-${LARP_PHONE_PHOTO_BACK:-}}"
USER_SHOW_ALL_VENDOR_FEATURES="${SHOW_ALL_VENDOR_FEATURES:-${LARP_SHOW_ALL_VENDOR_FEATURES:-}}"
USER_RT_COPY_SRV="${RT_COPY_SRV:-${LARP_RT_COPY_SRV:-}}"
USER_BARRIER_PFP_SYNC="${BARRIER_PFP_SYNC:-${LARP_BARRIER_PFP_SYNC:-}}"
RDNA2_F10_RESTARTED="${LARP_F10_RESTARTED:-0}"
USER_HEAP_FIRST_LANE="${HEAP_FIRST_LANE:-${LARP_HEAP_FIRST_LANE:-}}"
USER_HEAP_NONUNIFORM="${HEAP_NONUNIFORM:-${LARP_HEAP_NONUNIFORM:-}}"
USER_MESH_COUNTS="${MESH_COUNTS:-${LARP_MESH_COUNTS:-}}"
USER_CACHE_GC="${CACHE_GC:-${LARP_CACHE_GC:-}}"
USER_DSP_PASS="${DSP_PASS:-${LARP_DSP_PASS:-}}"
USER_DSP_PASS_GAIN="${DSP_PASS_GAIN:-${LARP_DSP_PASS_GAIN:-}}"
USER_DSP_PASS_MAX_IR="${DSP_PASS_MAX_IR:-${LARP_DSP_PASS_MAX_IR:-}}"
USER_DSP_PHONE="${DSP_PHONE:-${LARP_DSP_PHONE:-}}"
USER_DSP_LOG="${DSP_LOG:-${LARP_DSP_LOG:-}}"
USER_INPUT_METHOD="${INPUT_METHOD:-${LARP_INPUT_METHOD:-}}"
USER_NATIVE_MOUSE="${NATIVE_MOUSE:-${LARP_NATIVE_MOUSE:-}}"
USER_MENU_MOUSE="${MENU_MOUSE:-${LARP_MENU_MOUSE:-}}"
USER_MOUSE_SENS="${MOUSE_SENS:-${LARP_MOUSE_SENS:-}}"
USER_MOUSE_INVERT_Y="${MOUSE_INVERT_Y:-${LARP_MOUSE_INVERT_Y:-}}"
USER_WHEEL_SENS="${WHEEL_SENS:-${LARP_WHEEL_SENS:-}}"
USER_VEHICLE_AUTO_CENTRE="${VEHICLE_AUTO_CENTRE:-${LARP_VEHICLE_AUTO_CENTRE:-}}"
USER_PROMPTS="${PROMPTS:-${LARP_PROMPTS:-}}"
USER_BINDINGS="${BINDINGS:-${LARP_BINDINGS:-}}"
USER_BINDINGS_ONLY="${BINDINGS_ONLY:-${LARP_BINDINGS_ONLY:-}}"
USER_SDL_PATH="${SDL_PATH:-${LARP_SDL_PATH:-}}"
USER_FSR_PATH="${FSR_PATH:-${LARP_FSR_PATH:-}}"
USER_ANR_PATH="${ANR_PATH:-${LARP_ANR_PATH:-}}"
USER_DLSS_PATH="${DLSS_PATH:-${LARP_DLSS_PATH:-}}"
USER_STREAMLINE_DIR="${STREAMLINE_DIR:-${LARP_STREAMLINE_DIR:-}}"

# Clear only what the launcher sets below (paths it converts to Windows form, values it
# decides, and the internal relaunch handle), so a stale one cannot win. Every other
# LARP_* override reaches the title unless overridden by a short-name option.
unset LARP_CACHE_DIR LARP_DATA_DIR LARP_DLSS_PATH LARP_STREAMLINE_DIR LARP_FSR_PATH LARP_ANR_PATH LARP_SDL_PATH \
  LARP_FRAME_RATE LARP_OWNED_DURABLES LARP_BINDINGS LARP_DUALSENSE_ICONS LARP_DUALSENSE_ICONS_PATH \
  LARP_RELAUNCHED_FROM LARP_RELAUNCH_ARGS_FILE LARP_RELAUNCH_CWD LARP_RESTART_FILE LARP_SAFE_MODE LARP_LAUNCH_CUSTOM \
  LARP_F10_RESTARTED LARP_BARRIER_PFP_SYNC
LARP_CACHE_DIR="$(win_path "$HERE/cache")"; export LARP_CACHE_DIR
LARP_DATA_DIR="$(win_path "$HERE/data")"; export LARP_DATA_DIR
if [ -n "$USER_DLSS_PATH" ]; then LARP_DLSS_PATH="$(win_path "$USER_DLSS_PATH")"; export LARP_DLSS_PATH;
elif [ -d "$BIN/dlss" ]; then LARP_DLSS_PATH="$(win_path "$BIN/dlss")"; export LARP_DLSS_PATH; fi
# Without either, larp.exe looks in the streamline folder beside itself.
if [ -n "$USER_STREAMLINE_DIR" ]; then LARP_STREAMLINE_DIR="$(win_path "$USER_STREAMLINE_DIR")"; export LARP_STREAMLINE_DIR;
elif [ -d "$BIN/streamline" ]; then LARP_STREAMLINE_DIR="$(win_path "$BIN/streamline")"; export LARP_STREAMLINE_DIR; fi
if [ -n "$USER_FSR_PATH" ]; then LARP_FSR_PATH="$(win_path "$USER_FSR_PATH")"; export LARP_FSR_PATH;
elif [ -d "$BIN/fsr" ]; then LARP_FSR_PATH="$(win_path "$BIN/fsr")"; export LARP_FSR_PATH; fi
# Apex Neural Rendering's frame generation, installed by hand (never fetched):
# the folder of its nvngx_dlssg.dll. Without it larp.exe looks in anr/dlssg beside itself.
if [ -n "$USER_ANR_PATH" ]; then LARP_ANR_PATH="$(win_path "$USER_ANR_PATH")"; export LARP_ANR_PATH;
elif [ -d "$BIN/anr/dlssg" ]; then LARP_ANR_PATH="$(win_path "$BIN/anr/dlssg")"; export LARP_ANR_PATH; fi
if [ -n "$USER_SDL_PATH" ]; then LARP_SDL_PATH="$(win_path "$USER_SDL_PATH")"; export LARP_SDL_PATH;
elif [ -f "$BIN/SDL3.dll" ]; then LARP_SDL_PATH="$(win_path "$BIN")"; export LARP_SDL_PATH; fi
if [ -n "$USER_RESOLUTION" ]; then export LARP_RESOLUTION="$USER_RESOLUTION"; fi
if [ -n "$USER_FOV_SCALE" ]; then export LARP_FOV_SCALE="$USER_FOV_SCALE"; fi
if [ -n "$USER_UPSCALER" ]; then export LARP_UPSCALER="$USER_UPSCALER"; fi
if [ -n "$OPT_FRAME_RATE" ]; then export LARP_FRAME_RATE="$OPT_FRAME_RATE"; fi
export LARP_OWNED_DURABLES="$OPT_OWNED_DURABLES"
if [ -n "${SHADER_OPT:-}" ]; then export LARP_SHADER_OPT="$SHADER_OPT"; fi
if [ -n "${MESH_EDGE_FLAGS:-}" ]; then export LARP_MESH_EDGE_FLAGS="$MESH_EDGE_FLAGS"; fi
if [ -n "$USER_SONY_PAD" ]; then export LARP_SONY_PAD="$USER_SONY_PAD"; fi
if [ -n "$USER_DUALSENSE_RUMBLE" ]; then export LARP_DUALSENSE_RUMBLE="$USER_DUALSENSE_RUMBLE"; fi
if [ -n "$USER_RUMBLE_GAIN" ]; then export LARP_RUMBLE_GAIN="$USER_RUMBLE_GAIN"; fi
# FSR frame generation through AMD's swap chain (it presents and paces the frames): FSR_FG_PROXY=1
if [ -n "$USER_FSR_FG_PROXY" ]; then export LARP_FSR_FG_PROXY="$USER_FSR_FG_PROXY"; fi
if [ -n "$USER_FSR_SWAPCHAIN_VERSION" ]; then export LARP_FSR_SWAPCHAIN_VERSION="$USER_FSR_SWAPCHAIN_VERSION"; fi
if [ -n "$USER_HAPTICS_GAIN_DB" ]; then export LARP_HAPTICS_GAIN_DB="$USER_HAPTICS_GAIN_DB"; fi
if [ -n "$USER_HAPTICS_LOG" ]; then export LARP_HAPTICS_LOG="$USER_HAPTICS_LOG"; fi
if [ -n "$USER_PAD_TRACE" ]; then export LARP_PAD_TRACE="$USER_PAD_TRACE"; fi
if [ -n "$USER_SPEAKER" ]; then export LARP_SPEAKER="$USER_SPEAKER"; fi
if [ -n "$USER_SPEAKER_GAIN_DB" ]; then export LARP_SPEAKER_GAIN_DB="$USER_SPEAKER_GAIN_DB"; fi
if [ -n "$USER_SPEAKER_SCANNER" ]; then export LARP_SPEAKER_SCANNER="$USER_SPEAKER_SCANNER"; fi
if [ -n "$USER_PAD_EFFECTS_LOG" ]; then export LARP_PAD_EFFECTS_LOG="$USER_PAD_EFFECTS_LOG"; fi
if [ -n "$USER_PHONE_PHOTO_BACK" ]; then export LARP_PHONE_PHOTO_BACK="$USER_PHONE_PHOTO_BACK"; fi
# F10 offers every GPU maker's features (DLSS, Reflex) on any card: SHOW_ALL_VENDOR_FEATURES=1
if [ -n "$USER_SHOW_ALL_VENDOR_FEATURES" ]; then export LARP_SHOW_ALL_VENDOR_FEATURES="$USER_SHOW_ALL_VENDOR_FEATURES"; fi
if [ -n "$USER_RT_COPY_SRV" ]; then export LARP_RT_COPY_SRV="$USER_RT_COPY_SRV"; fi
if [ -n "$USER_BARRIER_PFP_SYNC" ]; then
  case "$USER_BARRIER_PFP_SYNC" in
    0|1) export LARP_BARRIER_PFP_SYNC="$USER_BARRIER_PFP_SYNC" ;;
    *)
      echo "warning: ignoring invalid BARRIER_PFP_SYNC='$USER_BARRIER_PFP_SYNC' (expected 0 or 1)" | tee -a "${LOG:-/dev/null}" >&2
      USER_BARRIER_PFP_SYNC=""
      ;;
  esac
fi
if [ -n "$USER_HEAP_FIRST_LANE" ]; then export LARP_HEAP_FIRST_LANE="$USER_HEAP_FIRST_LANE"; fi
if [ -n "$USER_HEAP_NONUNIFORM" ]; then export LARP_HEAP_NONUNIFORM="$USER_HEAP_NONUNIFORM"; fi
if [ -n "$USER_MESH_COUNTS" ]; then export LARP_MESH_COUNTS="$USER_MESH_COUNTS"; fi
if [ -n "$USER_CACHE_GC" ]; then export LARP_CACHE_GC="$USER_CACHE_GC"; fi
# Host OS, Proton, GPU driver, RAM speed, and PCIe/ReBAR metadata for the F9 overlay.
# None of it may stop the launch: under set -e and pipefail a tool that fails here (vulkaninfo
# exiting non-zero, or killed by SIGPIPE when awk stops reading) would end the launcher with
# no message. So every lookup ends in || true and keeps whatever the tool printed (empty when
# it printed nothing), and numbers read from sysfs are checked before arithmetic.
if [ -z "${LARP_HOST_OS:-}" ] && [ -r /etc/os-release ]; then
  _os_pretty=$(sed -n 's/^PRETTY_NAME=//p' /etc/os-release | head -n1 | tr -d "\"'") || true
  _os_ver=$(sed -n 's/^VERSION_ID=//p' /etc/os-release | head -n1 | tr -d "\"'") || true
  if [ -n "$_os_pretty" ]; then
    LARP_HOST_OS="$_os_pretty"
    if [ -n "$_os_ver" ] && [[ "$LARP_HOST_OS" != *"$_os_ver"* ]]; then
      LARP_HOST_OS="$LARP_HOST_OS $_os_ver"
    elif [[ ! "$LARP_HOST_OS" =~ [0-9] ]]; then
      _kver=$(uname -r 2>/dev/null | sed -E 's/^([0-9]+\.[0-9]+).*/\1/') || true
      [ -n "$_kver" ] && LARP_HOST_OS="$LARP_HOST_OS ($_kver)"
    fi
    export LARP_HOST_OS
  fi
fi
if [ -z "${LARP_HOST_PROTON:-}" ]; then
  if [ -n "${PROTON_VER:-}" ]; then
    LARP_HOST_PROTON=$(printf '%s' "$PROTON_VER" | sed -E 's/^[0-9]+[[:space:]]+//') || true
  elif [ -n "${PROTON:-}" ]; then
    LARP_HOST_PROTON="$(basename "$PROTON")" || true
  fi
  [ -n "${LARP_HOST_PROTON:-}" ] && export LARP_HOST_PROTON
fi
if [ -z "${LARP_HOST_GPU_DRIVER:-}" ]; then
  if [ "$NVIDIA_ON" -eq 1 ] && [ -r /proc/driver/nvidia/version ]; then
    _nv_ver=$(awk '/NVRM version:/{for(i=1;i<=NF;i++) if($i=="Module") {print $(i+1); exit}}' /proc/driver/nvidia/version) || true
    [ -n "$_nv_ver" ] && LARP_HOST_GPU_DRIVER="NV $_nv_ver"
  fi
  if [ -z "${LARP_HOST_GPU_DRIVER:-}" ] && command -v vulkaninfo >/dev/null 2>&1; then
    LARP_HOST_GPU_DRIVER=$(vulkaninfo --summary 2>/dev/null | awk -F= '/driverInfo[[:space:]]*=/{gsub(/^[[:space:]]+|[[:space:]]+$/, "", $2); if ($2 !~ /LLVM|llvmpipe|lavapipe/) { print $2; exit }}') || true
  fi
  if [ -z "${LARP_HOST_GPU_DRIVER:-}" ] && command -v glxinfo >/dev/null 2>&1; then
    LARP_HOST_GPU_DRIVER=$(glxinfo -B 2>/dev/null | sed -nE 's/.*(Mesa [0-9]+\.[0-9]+(\.[0-9]+)?).*/\1/p' | head -n1) || true
  fi
  [ -n "${LARP_HOST_GPU_DRIVER:-}" ] && export LARP_HOST_GPU_DRIVER
fi
if [ -z "${LARP_HOST_RAM_SPEED:-}" ] && command -v udevadm >/dev/null 2>&1; then
  LARP_HOST_RAM_SPEED=$(udevadm info -q property /sys/class/dmi/id 2>/dev/null | awk -F= '
    /^MEMORY_DEVICE_[0-9]+_TYPE=/ && $2 ~ /^(DDR|LPDDR)/ { typ[$1] = $2; sub(/_TYPE$/, "", $1); t[$1] = $2 }
    /^MEMORY_DEVICE_[0-9]+_CONFIGURED_SPEED_MTS=/ && $2+0 > 0 { k=$1; sub(/_CONFIGURED_SPEED_MTS$/, "", k); cs[k] = $2+0 }
    /^MEMORY_DEVICE_[0-9]+_SPEED_MTS=/ && $2+0 > 0 { k=$1; sub(/_SPEED_MTS$/, "", k); rs[k] = $2+0 }
    END {
      best=0; bt=""
      for (k in t) {
        s = (cs[k] > 0) ? cs[k] : rs[k]
        if (s > best) { best = s; bt = t[k] }
      }
      if (bt != "" && best > 0) printf "%s-%d", bt, best
      else if (best > 0) printf "DDR-%d", best
      else if (bt != "") printf "%s", bt
    }') || true
  [ -n "${LARP_HOST_RAM_SPEED:-}" ] && export LARP_HOST_RAM_SPEED
fi
if [ -z "${LARP_HOST_DRM_CARD:-}" ] || [ -z "${LARP_HOST_PCIE:-}" ]; then
  _want_vid="" _want_did=""
  if [ "$NVIDIA_ON" -eq 1 ]; then
    _want_vid="0x10de"
  elif [[ "${MESA_SELECT:-}" =~ ^([0-9a-fA-F]{4}):([0-9a-fA-F]{4}) ]]; then
    _want_vid="0x${BASH_REMATCH[1],,}"
    _want_did="0x${BASH_REMATCH[2],,}"
  fi
  _best_card="" _best_vram=-1
  for _c in /sys/class/drm/card[0-9]*; do
    [[ "$_c" =~ /card[0-9]+$ ]] || continue
    [ -r "$_c/device/vendor" ] || continue
    _v=$(tr '[:upper:]' '[:lower:]' < "$_c/device/vendor" 2>/dev/null | tr -d '[:space:]') || true
    _d=$(tr '[:upper:]' '[:lower:]' < "$_c/device/device" 2>/dev/null | tr -d '[:space:]') || true
    if [ -n "$_want_vid" ] && [ "$_v" = "$_want_vid" ] && { [ -z "$_want_did" ] || [ "$_d" = "$_want_did" ]; }; then
      _best_card="$_c"
      break
    fi
    _vr=0
    [ -r "$_c/device/mem_info_vram_total" ] && _vr=$(cat "$_c/device/mem_info_vram_total" 2>/dev/null || echo 0)
    if [ "${_vr:-0}" -gt "$_best_vram" ] && [ -r "$_c/device/current_link_speed" ]; then
      _best_vram="${_vr:-0}"
      _best_card="$_c"
    fi
  done
  if [ -n "$_best_card" ]; then
    [ -z "${LARP_HOST_DRM_CARD:-}" ] && export LARP_HOST_DRM_CARD="$(basename "$_best_card")"
    if [ -z "${LARP_HOST_PCIE:-}" ]; then
      # Walk the real PCIe hierarchy from the GPU up to its root port so AMD's
      # internal PCIe switch (e.g. Navi 3x/4x reporting 5.0x16 internally on an
      # x8 motherboard slot) reports the true bottleneck link instead of capability.
      _dev_real=$(readlink -f "$_best_card/device" 2>/dev/null || echo "$_best_card/device")
      _ms=$(cat "$_dev_real/max_link_speed" 2>/dev/null | awk '{print $1}') || true
      _mw=$(cat "$_dev_real/max_link_width" 2>/dev/null | tr -d '[:space:]') || true
      _cs="" _cw=""
      if [ -r "$_dev_real/pp_dpm_pcie" ]; then
        _dpm=$(awk '/\*/ {
          for (i=1; i<=NF; i++) {
            if ($i ~ /GT\/s/) { s=$i; sub(/GT\/s.*/, "", s) }
            if ($i ~ /^x[0-9]+/) { w=$i; sub(/^x/, "", w); sub(/[^0-9].*/, "", w) }
          }
          if (s != "" && w != "") { print s, w; exit }
        }' "$_dev_real/pp_dpm_pcie" 2>/dev/null) || true
        if [ -n "$_dpm" ]; then
          _cs="${_dpm%% *}"
          _cw="${_dpm##* }"
        fi
      fi
      _walk="$_dev_real"
      for _hop in 1 2 3 4 5; do
        [ -r "$_walk/current_link_speed" ] || break
        _hs=$(cat "$_walk/current_link_speed" 2>/dev/null | awk '{print $1}') || true
        _hw=$(cat "$_walk/current_link_width" 2>/dev/null | tr -d '[:space:]') || true
        if [[ "$_hs" =~ ^[0-9]+(\.[0-9]+)?$ ]] && [[ "$_hw" =~ ^[0-9]+$ ]] && [ "$_hw" -gt 0 ]; then
          if [ -z "$_cs" ] || awk -v a="$_hs" -v b="$_cs" 'BEGIN{exit !(a+0 < b+0)}'; then _cs="$_hs"; fi
          if [ -z "$_cw" ] || [ "$_hw" -lt "$_cw" ]; then _cw="$_hw"; fi
        fi
        _walk="${_walk%/*}"
      done
      _rb="?"
      if [ -r "$_best_card/device/mem_info_vram_total" ] && [ -r "$_best_card/device/mem_info_vis_vram_total" ]; then
        _vt=$(cat "$_best_card/device/mem_info_vram_total" 2>/dev/null || echo 0)
        _vv=$(cat "$_best_card/device/mem_info_vis_vram_total" 2>/dev/null || echo 0)
        if [[ "$_vt" =~ ^[0-9]+$ && "$_vv" =~ ^[0-9]+$ ]] && [ $((10#$_vt)) -gt 0 ]; then
          if [ $((10#$_vv)) -gt 536870912 ] && [ $((10#$_vv * 100 / 10#$_vt)) -ge 90 ]; then _rb="1"; else _rb="0"; fi
        fi
      fi
      if [ -n "$_cs" ] && [ -n "$_cw" ]; then
        export LARP_HOST_PCIE="${_cs}x${_cw}|${_ms:-$_cs}x${_mw:-$_cw}|${_rb}"
      fi
    fi
  fi
fi
# On an RDNA2 card with RT_COPY_SRV neither chosen nor declined: say that the RT
# workaround exists (scoped strictly to ray-tracing artifacts).
if [ -z "$USER_RT_COPY_SRV" ] && [ "$NVIDIA_ON" -eq 0 ] && has_rdna2_gpu "$MESA_SELECT"; then
  echo "note: this is an AMD RDNA2 card (RX 6000 series): for ray-tracing artifacts under RADV, try RT_COPY_SRV=1 (see docs/LINUX-GUIDE.md). RT_COPY_SRV=0 hides this note." | tee -a "$LOG" >&2
fi
# On an RDNA2 card with unpatched Mesa 26.3+ RADV: auto-enable BARRIER_PFP_SYNC=1
# (unless overridden or using a managed per-game RADV), and offer the 3-choice
# rollback/patch/ignore prompt once per driver SHA-256 on interactive terminals.
if declare -F larp_rdna2_mesa_check >/dev/null 2>&1; then
  larp_rdna2_mesa_check
fi
# The Strix Halo UMA opt-in on another GPU, an NVIDIA card beside the Strix Halo chip
# included: its patch does nothing there.
if [ "${VKD3D_STRIX_HALO_UMA:-}" = 1 ] && { [ "$NVIDIA_ON" -ne 0 ] || ! has_strix_halo_gpu "$MESA_SELECT"; }; then
  echo "warning: VKD3D_STRIX_HALO_UMA=1, but the game does not run on AMD Strix Halo graphics (PCI 1002:1586). The patch does nothing on another GPU, and the game still runs on this vkd3d-proton: $VKD3D_PROTON_USED" | tee -a "$LOG" >&2
fi
# On Strix Halo graphics with VKD3D_STRIX_HALO_UMA neither chosen nor declined: say that the
# opt-in exists. It is not turned on: it has not been run in the game.
if [ -z "${VKD3D_STRIX_HALO_UMA:-}" ] && [ "$NVIDIA_ON" -eq 0 ] && has_strix_halo_gpu "$MESA_SELECT"; then
  echo "note: this is AMD Strix Halo graphics (Radeon 8050S/8060S). VKD3D_STRIX_HALO_UMA=1 starts the game on a vkd3d-proton build that treats its memory as shared with the CPU (see docs/LINUX-UMA-MLFG.md); it is experimental and has not been run in the game. VKD3D_STRIX_HALO_UMA=0 hides this note." | tee -a "$LOG" >&2
fi
# Warn when FSR upscaling/FG would be used (explicitly requested, or default on non-NVIDIA)
# but the FidelityFX loader DLL is missing from LARP_FSR_PATH / bin/fsr/.
if [ "$PROBE_MODE" = 0 ] && [ "$WARM_MODE" = 0 ]; then
  FSR_WANTED=1
  case "${USER_UPSCALER,,}" in
    off|0|dlss|1|xess|3) FSR_WANTED=0 ;;
    fsr|2) FSR_WANTED=1 ;;
    *) if [ "$NVIDIA_ON" -ne 0 ]; then FSR_WANTED=0; fi ;;
  esac
  if [ "$FSR_WANTED" = 1 ]; then
    FSR_CHECK_DIR="${USER_FSR_PATH:-$BIN/fsr}"
    if [[ ! "$FSR_CHECK_DIR" =~ ^[A-Za-z]:\\ ]] && [ ! -f "$FSR_CHECK_DIR/amd_fidelityfx_loader_dx12.dll" ]; then
      echo "warning: FSR is off: $FSR_CHECK_DIR/amd_fidelityfx_loader_dx12.dll is missing, so the game has no FSR upscaling or frame generation. Run ./start.sh --setup (or ./start.sh --prompt-licenses if you declined it before) and accept AMD's FidelityFX SDK licence to download it, or set LARP_FSR_PATH to a folder with amd_fidelityfx_loader_dx12.dll." | tee -a "$LOG" >&2
    fi
  fi
fi
# XeSS named as the upscaler in the environment, but its runtime is not in xess/ beside the
# larp.exe that is run (the layer looks there): say where it comes from. The runtime chooses the first available fallback.
if [ "$PROBE_MODE" = 0 ] && [ "$WARM_MODE" = 0 ]; then
  case "${USER_UPSCALER:-}" in
    [Xx][Ee][Ss][Ss]|3)
      XESS_SR_CHECK_DIR="$(dirname "$EXE_PATH")/xess"
      if [ ! -f "$XESS_SR_CHECK_DIR/libxess.dll" ]; then
        echo "warning: XeSS upscaling is asked for (LARP_UPSCALER=$USER_UPSCALER), but $XESS_SR_CHECK_DIR/libxess.dll is missing, so the fallback order is FSR, DLSS, then the native renderer. Run ./start.sh --prompt-licenses (or ./build.sh --deps-only --prompt-licenses), or get XeSS_SDK_3.0.2.zip from https://github.com/intel/xess/releases/tag/v3.0.2, and copy libxess.dll from its bin folder, unchanged, with LICENSE.txt and third-party-programs.txt, to $XESS_SR_CHECK_DIR." | tee -a "$LOG" >&2
      fi
      ;;
  esac
fi
# ANR or XeSS named as the frame generator in the environment, but not installed: say where it comes from.
if [ "$PROBE_MODE" = 0 ] && [ "$WARM_MODE" = 0 ]; then
  case "${LARP_FRAME_GENERATOR:-}" in
    [Aa][Nn][Rr]|3)
      ANR_CHECK_DIR="${USER_ANR_PATH:-$BIN/anr/dlssg}"
      if [[ ! "$ANR_CHECK_DIR" =~ ^[A-Za-z]:\\ ]] && [ ! -f "$ANR_CHECK_DIR/nvngx_dlssg.dll" ]; then
        echo "warning: ANR frame generation is asked for (LARP_FRAME_GENERATOR=$LARP_FRAME_GENERATOR), but $ANR_CHECK_DIR/nvngx_dlssg.dll is missing. It is not downloaded for you: get anr-fg-V.B20-addon.zip from https://github.com/apex-compute/ANR/releases/tag/FG-V.B20 (SHA-256 750885d982b0e58e815004da698999f3b85f20c84a28c33cc15ae54e555f70ae), and copy the 'Apex Neural Rendering FG/dlssg' folder from it, unchanged, to $ANR_CHECK_DIR." | tee -a "$LOG" >&2
      fi
      ;;
    # XeSS: Intel's runtime in xess/ beside the larp.exe that is run (the
    # runtime looks there), installed by hand.
    [Xx][Ee][Ss][Ss]|4)
      XESS_CHECK_DIR="$(dirname "$EXE_PATH")/xess"
      for XESS_DLL in libxess_fg.dll libxell.dll; do
        if [ ! -f "$XESS_CHECK_DIR/$XESS_DLL" ]; then
          echo "warning: XeSS frame generation is asked for (LARP_FRAME_GENERATOR=$LARP_FRAME_GENERATOR), but $XESS_CHECK_DIR/$XESS_DLL is missing. Run ./start.sh --prompt-licenses (or ./build.sh --deps-only --prompt-licenses), or get XeSS_SDK_3.0.2.zip from https://github.com/intel/xess/releases/tag/v3.0.2, and copy libxess_fg.dll and libxell.dll from its bin folder, unchanged, with LICENSE.txt and third-party-programs.txt, to $XESS_CHECK_DIR." | tee -a "$LOG" >&2
          break
        fi
      done
      ;;
  esac
fi
if [ -n "$USER_DSP_PASS" ]; then export LARP_DSP_PASS="$USER_DSP_PASS"; fi
if [ -n "$USER_DSP_PASS_GAIN" ]; then export LARP_DSP_PASS_GAIN="$USER_DSP_PASS_GAIN"; fi
if [ -n "$USER_DSP_PASS_MAX_IR" ]; then export LARP_DSP_PASS_MAX_IR="$USER_DSP_PASS_MAX_IR"; fi
if [ -n "$USER_DSP_PHONE" ]; then export LARP_DSP_PHONE="$USER_DSP_PHONE"; fi
if [ -n "$USER_DSP_LOG" ]; then export LARP_DSP_LOG="$USER_DSP_LOG"; fi
if [ -n "$USER_INPUT_METHOD" ]; then export LARP_INPUT_METHOD="$USER_INPUT_METHOD"; fi
if [ -n "$USER_NATIVE_MOUSE" ]; then export LARP_NATIVE_MOUSE="$USER_NATIVE_MOUSE"; fi
if [ -n "$USER_MENU_MOUSE" ]; then export LARP_MENU_MOUSE="$USER_MENU_MOUSE"; fi
if [ -n "$USER_MOUSE_SENS" ]; then export LARP_MOUSE_SENS="$USER_MOUSE_SENS"; fi
if [ -n "$USER_MOUSE_INVERT_Y" ]; then export LARP_MOUSE_INVERT_Y="$USER_MOUSE_INVERT_Y"; fi
if [ -n "$USER_WHEEL_SENS" ]; then export LARP_WHEEL_SENS="$USER_WHEEL_SENS"; fi
if [ -n "$USER_VEHICLE_AUTO_CENTRE" ]; then export LARP_VEHICLE_AUTO_CENTRE="$USER_VEHICLE_AUTO_CENTRE"; fi
if [ -n "$USER_PROMPTS" ]; then export LARP_PROMPTS="$USER_PROMPTS"; fi
if [ -n "$USER_BINDINGS" ]; then
  if [[ "$USER_BINDINGS" =~ ^[A-Za-z]:\\ ]]; then
    export LARP_BINDINGS="$USER_BINDINGS"
  else
    BINDINGS_ABS="$(realpath -m "$USER_BINDINGS")"
    LARP_BINDINGS="$(win_path "$BINDINGS_ABS")"; export LARP_BINDINGS
  fi
fi
if [ -n "$USER_BINDINGS_ONLY" ]; then export LARP_BINDINGS_ONLY="$USER_BINDINGS_ONLY"; fi
if [ -n "$USER_HDR" ]; then export LARP_HDR="$USER_HDR"; fi
if [ -n "$USER_HDR_PEAK" ]; then export LARP_HDR_PEAK="$USER_HDR_PEAK"; fi
if [ -n "$USER_HDR_PAPER_WHITE" ]; then export LARP_HDR_PAPER_WHITE="$USER_HDR_PAPER_WHITE"; fi
if [ -n "$USER_HDR_UI_WHITE" ]; then export LARP_HDR_UI_WHITE="$USER_HDR_UI_WHITE"; fi
if [ -n "$USER_HDR_TONEMAP" ]; then export LARP_HDR_TONEMAP="$USER_HDR_TONEMAP"; fi
# DXVK reports an HDR display as one only with DXVK_HDR=1, and HDR=auto goes by what it
# reports: set for HDR=on, and for auto on Wine's Wayland driver. Not for auto on X11, where
# the window cannot present HDR and the title would be told HDR for nothing.
case "${USER_HDR,,}" in
  on|1|true) export DXVK_HDR="${DXVK_HDR:-1}" ;;
  off|0|false) ;;
  *) if [ "$WAYLAND_MODE" = "wayland" ]; then export DXVK_HDR="${DXVK_HDR:-1}"; fi ;;
esac
export LARP_DUALSENSE_ICONS="$USER_DUALSENSE_ICONS"
if [ "$USER_DUALSENSE_ICONS" != "0" ]; then
  if [ -n "$USER_DUALSENSE_ICONS_PATH" ]; then
    if [ -d "$USER_DUALSENSE_ICONS_PATH" ]; then
      ICONS_DIR="$(cd "$USER_DUALSENSE_ICONS_PATH" && pwd)"
      LARP_DUALSENSE_ICONS_PATH="$(win_path "$ICONS_DIR")"; export LARP_DUALSENSE_ICONS_PATH
    else
      echo "warning: DUALSENSE_ICONS_PATH='$USER_DUALSENSE_ICONS_PATH' does not exist; keeping Xbox icons" >&2
    fi
  elif [ -d "$HERE/data/dualsense-icons" ]; then
    LARP_DUALSENSE_ICONS_PATH="$(win_path "$HERE/data/dualsense-icons")"; export LARP_DUALSENSE_ICONS_PATH
  fi
fi

TITLE_WIN="$(win_path "$GAME_DIR/game_scarlett_master.exe")"
ARGS=(run "$TITLE_WIN" --execute --console "$CONSOLE")
if [ "$OPT_STREAM_BUDGET" != "default" ]; then
  ARGS+=(--stream-budget "$OPT_STREAM_BUDGET")
fi
ARGS+=(--)
if [ "${INTRO:-0}" != "1" ]; then
  ARGS+=(-skipToIIS)
fi

NETNS_MODE="host"
LAUNCH_CMD=()
if [ "$NO_NETNS" = "1" ]; then
  NETNS_MODE="host (LARP_NO_NETNS=1)"
elif command -v unshare >/dev/null 2>&1 && unshare -rn true 2>/dev/null; then
  NETNS_MODE="isolated"
  LAUNCH_CMD=(unshare -rn)
  # Inside a separate network namespace udev's netlink socket cannot reach
  # winebus/SDL; setting SDL_JOYSTICK_DISABLE_UDEV=1 makes SDL watch /dev/input
  # directly so controllers plugged in or woken mid-game are still detected.
  if [ "${SDL_JOYSTICK_DISABLE_UDEV:-1}" != "0" ]; then
    export SDL_JOYSTICK_DISABLE_UDEV=1
  else
    unset SDL_JOYSTICK_DISABLE_UDEV
  fi
else
  NETNS_MODE="host (unshare unavailable)"
fi

# Keep GameMode's D-Bus client on the host side of unshare -rn. Its
# preload must not propagate into Wine's isolated child processes.
if [ "${GAMEMODE:-0}" = 1 ] && [ "$NETNS_MODE" = isolated ]; then
  RUNTIME_WRAPPERS=("${RUNTIME_WRAPPERS[@]:1}")
  LAUNCH_CMD=(gamemoderun bash "$HERE/gamemode-session.sh" "${LAUNCH_CMD[@]}")
fi

WINE_ENV_PREFIX=()
if [ -n "${MANAGED_RADV_ICD:-}" ]; then
  WINE_ENV_PREFIX=(env "VK_DRIVER_FILES=$MANAGED_RADV_ICD")
fi
PREFIX_CMD=("${LAUNCH_CMD[@]}" "${RUNTIME_WRAPPERS[@]}" "${WINE_ENV_PREFIX[@]}" "$WINE" "$EXE_PATH")
if [ "$SAFE_MODE" = 1 ]; then export LARP_SAFE_MODE=1; fi
if [ "$WARM_MODE" = 1 ]; then
  LARP_GAME_DIR="$(win_path "$GAME_DIR")"; export LARP_GAME_DIR
  cd "$HERE"
  echo "Preparing pipelines with $(basename "$PROTON"). Log at $LOG" >&2
  set +e
  "${PREFIX_CMD[@]}" warm "${PROBE_ARGS[@]}" 2>&1 | tee -a "$LOG"
  warm_rc=${PIPESTATUS[0]}
  set -e
  exit "$warm_rc"
fi

if [ "$PROBE_MODE" = 1 ]; then
  if [ ! -f "$BIN/larp-probe.exe" ]; then
    echo "error: $BIN/larp-probe.exe not found; run bash tools/probe/build.sh" >&2
    exit 1
  fi
  CONTROLLER_SDL_DLL="$(win_path "$BIN/SDL3.dll")"; export CONTROLLER_SDL_DLL
  echo "Probe: ${PROBE_ARGS[*]:-help}; Proton=$(basename "$PROTON"); netns=$NETNS_MODE; log=$LOG" >&2
  set +e
  "${LAUNCH_CMD[@]}" "${RUNTIME_WRAPPERS[@]}" "$WINE" "$BIN/larp-probe.exe" "${PROBE_ARGS[@]}" 2>&1 | tee -a "$LOG"
  probe_rc=${PIPESTATUS[0]}
  set -e
  exit "$probe_rc"
fi

# The F10 menu's Restart/Quit page: the game leaves its request in this file and ends, and the
# launcher starts again (below). The page lists the options beyond the defaults, which are
# what safe mode leaves out.
RESTART_REQUEST="$HERE/cache/restart-request"
mkdir -p "$HERE/cache"
rm -f "$RESTART_REQUEST"
LARP_RESTART_FILE="$(win_path "$RESTART_REQUEST")"; export LARP_RESTART_FILE
larp_custom_options_line
if [ -n "$REPLY" ]; then export LARP_LAUNCH_CUSTOM="$REPLY"; fi

GAMESCOPE_SESSION_DIR=
GAMESCOPE_STATUS_FILE=
cleanup_gamescope_session() {
  if [ -n "${GAMESCOPE_SESSION_DIR:-}" ] && [ -d "$GAMESCOPE_SESSION_DIR" ]; then
    rm -rf "$GAMESCOPE_SESSION_DIR"
  fi
  GAMESCOPE_SESSION_DIR=
}
if [ "$USE_GAMESCOPE" = 1 ]; then
  GAMESCOPE_SESSION_DIR="$(mktemp -d "$HERE/cache/gamescope-session.XXXXXX")"
  trap cleanup_gamescope_session EXIT
  GAMESCOPE_STATUS_FILE="$GAMESCOPE_SESSION_DIR/exit-status"
  GAMESCOPE_RELAUNCH_FILE="$GAMESCOPE_SESSION_DIR/relaunch-args"
  GAMESCOPE_RELAUNCH_WIN_FILE="$(win_path "$GAMESCOPE_RELAUNCH_FILE")"
  GAMESCOPE_CMD+=(
    bash "$HERE/gamescope-session.sh"
    --status-file "$GAMESCOPE_STATUS_FILE"
    --relaunch-file "$GAMESCOPE_RELAUNCH_FILE"
    --relaunch-win-file "$GAMESCOPE_RELAUNCH_WIN_FILE"
    --prefix-count "${#PREFIX_CMD[@]}"
    --
  )
fi

cd "$HERE"
echo "Launching larp.exe (console=$CONSOLE, frame_rate=${OPT_FRAME_RATE:-settings.ini}, stream_budget=$OPT_STREAM_BUDGET, licenses=${LICENSES:-none}, owned_durables=$OPT_OWNED_DURABLES, proton=$(basename "$PROTON"), wave32=$WAVE32_SHOWN, netns=$NETNS_MODE, display=$WAYLAND_MODE, hdr=${USER_HDR:-auto}, ps_icons=$USER_DUALSENSE_ICONS, fsr4_fg=$FSR4_FG_SHOWN, gamescope=${GAMESCOPE_GAME_SIZE:-off})" | tee -a "$LOG"
echo "Log: $LOG (symlink: $HERE/logs/play.log)"
if [ -n "${GAMESCOPE_GAME_SIZE:-}" ]; then
  echo "gamescope: quit with F10 > Restart/Quit > Quit game; Alt+F4 closes gamescope, which kills the game without its clean shutdown"
fi
if [ "$SAFE_MODE" = 1 ]; then
  echo "Safe mode: the launcher's defaults; ${#LARP_CUSTOM_OPTIONS[@]} option(s) beyond them and the game's settings.ini are not used (F10 > Restart/Quit lists them, and its Restart leaves safe mode)" | tee -a "$LOG"
fi
{
  echo "[launcher] safe_mode=$SAFE_MODE custom_options=${LARP_CUSTOM_OPTIONS[*]:-none}"
  echo "[launcher] larp.exe=$EXE_PATH build=$EXE_BUILD"
  echo "[launcher] options_file=$OPTIONS_INI"
  echo "[launcher] wrappers=${RUNTIME_WRAPPERS[*]:-none}"
  echo "[launcher] gamescope=${GAMESCOPE_CMD[*]:-off}"
  echo "[launcher] gamemode=${GAMEMODE:-0} (host session when netns=isolated)"
  echo "[launcher] mesa_icd=${MANAGED_RADV_ICD:-${VK_DRIVER_FILES:-system default}}"
  echo "[launcher] rdna2_radv=${RDNA2_RADV_SUMMARY:-skipped} barrier_pfp_sync=${LARP_BARRIER_PFP_SYNC:-0}$([ "${RDNA2_BARRIER_PFP_AUTO:-0}" = 1 ] && printf ' (auto)' || true)"
  echo "[launcher] vkd3d_source=$VKD3D_DIR"
  echo "[launcher] proton=$PROTON"
  echo "[launcher] options frame_rate=${OPT_FRAME_RATE:-settings.ini} stream_budget=$OPT_STREAM_BUDGET licenses=${LICENSES:-none} owned_durables=$OPT_OWNED_DURABLES"
  echo "[launcher] vkd3d-proton=$VKD3D_PROTON_USED config=$VKD3D_CONFIG"
  echo "[launcher] dxgi=$DXGI_SRC"
  echo "[launcher] display=$WAYLAND_MODE hdr=${USER_HDR:-auto} peak=${USER_HDR_PEAK:-1000} paper_white=${USER_HDR_PAPER_WHITE:-203} tonemap=${USER_HDR_TONEMAP:-title} DXVK_HDR=${DXVK_HDR:-unset}"
  echo "[launcher] libvkd3d=${VKD3D_SRC:-none}"
  echo "[launcher] nvidia=$NVIDIA_ON ($NVIDIA_WHY) ngx=${NVIDIA_NGX_DIR:-none} nvapi=${NVAPI_DIR:-none}"
  echo "[launcher] WINEDLLPATH=${WINEDLLPATH:-unset}"
} >> "$LOG"

LAUNCH_LOG_LINE="$(wc -l < "$LOG")"
START_TS="$(date +%s)"

set +e
"${GAMESCOPE_CMD[@]}" "${PREFIX_CMD[@]}" "${ARGS[@]}" >> "$LOG" 2>&1
rc=$?
set -e

if [ "$USE_GAMESCOPE" = 1 ]; then
  GAMESCOPE_RC=$rc
  larp_gamescope_exit_status "$GAMESCOPE_RC" "$GAMESCOPE_STATUS_FILE"
  rc=$REPLY
  echo "[launcher] gamescope_exit_state=$GAMESCOPE_EXIT_STATE wine_rc=${GAMESCOPE_WINE_RC:-none} gamescope_rc=$GAMESCOPE_RC" >> "$LOG"
  if [ "$GAMESCOPE_EXIT_STATE" != ok ] && [ "$GAMESCOPE_RC" -eq 0 ]; then
    echo "warning: gamescope exited 0 with $GAMESCOPE_EXIT_STATE Wine exit status record" | tee -a "$LOG" >&2
  fi
  cleanup_gamescope_session
fi

# The F10 menu's Restart/Quit page asked for a restart: the launcher starts again with the
# arguments, folder and environment it was started with, and reads its options anew.
larp_restart_request "$RESTART_REQUEST"
RESTART_MODE=$REPLY
rm -f "$RESTART_REQUEST"
if [ -n "$RESTART_MODE" ]; then
  cleanup_gamescope_session
  larp_restart_args "$RESTART_MODE" "${LARP_START_ARGS[@]}"
  # --rebuild is not repeated: the build it made is the one to run again.
  if [ "$REBUILD" = 1 ]; then LARP_START_ENV+=("LARP_EXE=$EXE_PATH"); fi
  echo "Restarting from the F10 menu ($RESTART_MODE): $SELF ${LARP_RESTART_ARGS[*]}" | tee -a "$LOG"
  cd "$LARP_START_PWD"
  exec env -i "${LARP_START_ENV[@]}" "LARP_F10_RESTARTED=1" "$BASH" "$SELF" "${LARP_RESTART_ARGS[@]}"
fi

# Keep the first device-removal context even after a flood of follow-on
# failures. Compare messages without timestamps, retaining the original line.
key_error_lines() {
  awk '
    {
      key = tolower($0)
      gsub(/\033\[[0-9;]*m/, "", key)
      sub(/^[0-9-]+t[0-9:.]+z[[:space:]]+/, "", key)
      if (key ~ /larp_gpu.*(device remov|device lost|gpu fault)/) {
        if (n < 4 && !device[key]++) context[++n] = $0
      } else if (key ~ /err:(module|seh|vulkan|ntdll|winediag):|error|fatal|panic|status c000|not found|failed to|cannot open/) {
        for (i = 0; i < used; i++) if (recent[i] == key) next
        recent[count % 10] = key
        lines[count++ % 10] = $0
        if (used < 10) used++
      }
    }
    END {
      for (i = 1; i <= n; i++) print context[i]
      for (i = count - used; i < count; i++) if (i >= count - (10 - n)) print lines[i % 10]
    }'
}

ELAPSED="$(( $(date +%s) - START_TS ))"
if [ "$rc" -ne 0 ]; then
  RUN_LOG="$(tail -n +"$((LAUNCH_LOG_LINE + 1))" -- "$LOG" || true)"
  RUN_LINE_COUNT="$(printf '%s\n' "$RUN_LOG" | wc -l)"
  {
    echo ""
    echo "================================================================"
    echo "ERROR: larp.exe exited with code $rc after ${ELAPSED}s"
    echo "Proton: $(basename "$PROTON") | NetNS: $NETNS_MODE | Wave32: $WAVE32_SHOWN"
    echo "----------------------------------------------------------------"
    if [ -z "$RUN_LOG" ]; then
      echo "(no output captured from larp.exe)"
    elif [ "$RUN_LINE_COUNT" -le 20 ]; then
      printf '%s\n' "$RUN_LOG"
    else
      ERR_LINES="$(key_error_lines <<< "$RUN_LOG" || true)"
      if [ -n "$ERR_LINES" ]; then
        echo "Key error lines:"
        printf '%s\n' "$ERR_LINES"
        echo "----------------------------------------------------------------"
      fi
      echo "Last 12 lines of log:"
      printf '%s\n' "$RUN_LOG" | tail -n 12
    fi
    # larp.exe prints its "build" line first: without one, Wine did not get it running.
    # Once it runs, a missing DLL is not why it ended: Wine reports optional ones on every
    # start (nvcuda.dll for NVIDIA's nvngx_dlssg.dll), so the hints below need that line absent.
    LARP_STARTED=0
    if grep -qE '^(larp|build)[[:space:]]' <<< "$RUN_LOG"; then LARP_STARTED=1; fi
    if [ "$LARP_STARTED" = 0 ] && grep -qE 'c0000135|import_dll' <<< "$RUN_LOG"; then
      echo "----------------------------------------------------------------"
      echo "Hint: Missing Windows DLL (0xc0000135). See import_dll lines above."
    elif [ "$NETNS_MODE" = "isolated" ] && [ "$ELAPSED" -lt 10 ] && [ "$LARP_STARTED" = 0 ]; then
      # Wine not getting larp.exe running can be the namespace's doing.
      # A crash after the "build" line is not the namespace's.
      echo "----------------------------------------------------------------"
      echo "Hint: larp.exe did not start. If Wine fails inside the network namespace here, run LARP_NO_NETNS=1 ./launch-linux.sh once to check. That turns the launcher's network isolation off, so do not keep it set."
    fi
    echo "Full log: $LOG"
    echo "================================================================"
  } >&2
fi

exit "$rc"
