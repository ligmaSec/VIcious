#!/usr/bin/env bash
LARP_DLC_ULTIMATE_ID=9PN4LLBR8RCH
LARP_DLC_VICE_CITY_ID=9PLVSSH8849X

# Friendly names for the two durable add-ons the F10 DLC page and
# `options.ini` `licenses` know, as their Xbox Store IDs.
normalize_licenses() {
  local LC_ALL=C
  local raw="$1"
  raw="${raw#"${raw%%[![:space:]]*}"}"
  raw="${raw%"${raw##*[![:space:]]}"}"
  local low="${raw,,}"
  case "$low" in
    ""|none|off|false|0)
      printf 'none'
      return 0
      ;;
  esac
  local words="${raw//[,[:space:]]/ }"
  local -a tokens=()
  read -r -a tokens <<< "$words"
  if [ "${#tokens[@]}" -eq 0 ]; then
    return 1
  fi
  local out="" tok name id
  for tok in "${tokens[@]}"; do
    name="${tok,,}"
    case "$name" in
      ultimate|ultimate_edition|ultimate-edition|ultimate_upgrade|ultimate-upgrade|upgrade)
        id=$LARP_DLC_ULTIMATE_ID
        ;;
      vice|vice_city|vice-city|vicecity|vice_city_pack|vice-city-pack|vintage_vice_city|vintage-vice-city|vintage_vice_city_pack|vintage-vice-city-pack)
        id=$LARP_DLC_VICE_CITY_ID
        ;;
      *)
        return 1
        ;;
    esac
    case ",$out," in
      *",$id,"*) ;;
      *) out="${out:+$out,}$id" ;;
    esac
  done
  printf '%s' "$out"
}

normalize_owned_durables() {
  local LC_ALL=C
  local raw="$1"
  raw="${raw#"${raw%%[![:space:]]*}"}"
  raw="${raw%"${raw##*[![:space:]]}"}"
  local low="${raw,,}"
  case "$low" in
    ""|none|off|false|0)
      printf 'none'
      return 0
      ;;
  esac
  local words="${raw//[,[:space:]]/ }"
  local -a tokens=()
  read -r -a tokens <<< "$words"
  if [ "${#tokens[@]}" -eq 0 ]; then
    return 1
  fi
  local out="" tok up
  for tok in "${tokens[@]}"; do
    if ! [[ "$tok" =~ ^[A-Za-z0-9]+$ ]]; then
      return 1
    fi
    up="${tok^^}"
    case ",$out," in
      *",$up,"*) ;;
      *) out="${out:+$out,}$up" ;;
    esac
  done
  printf '%s' "$out"
}


#!/usr/bin/env bash
# options.ini parsing for launch-linux.sh. Values are data, never shell code.
# The options whose value came from options.ini (larp_read_options fills it).
declare -gA LARP_INI_VALUES=()
# In safe mode (LARP_SAFE_MODE_ON=1): the options options.ini set that were not read.
declare -gA LARP_INI_SKIPPED=()
# Short-name options that launch-linux.sh hands to the title as LARP_<name>.
LARP_FORWARDED_OPTIONS=(SHADER_OPT MESH_EDGE_FLAGS SONY_PAD DUALSENSE_RUMBLE HAPTICS_GAIN_DB HAPTICS_LOG PAD_TRACE PAD_EFFECTS_LOG DUALSENSE_ICONS DUALSENSE_ICONS_PATH PHONE_PHOTO_BACK DSP_PASS DSP_PASS_GAIN DSP_PASS_MAX_IR DSP_PHONE DSP_LOG SHOW_ALL_VENDOR_FEATURES)
larp_option_error() { printf 'error: %s\n' "$*" >&2; return 1; }
larp_trim() {
  REPLY="${1#"${1%%[![:space:]]*}"}"
  REPLY="${REPLY%"${REPLY##*[![:space:]]}"}"
}
larp_option_target() {
  local key=${1^^} IFS=' '
  case "$key" in
    LARP_FRAME_RATE) REPLY=FRAME_RATE ;;
    OWNED_DURABLES|LARP_OWNED_DURABLES|LARP_OWNED) REPLY=OWNED_DURABLES ;;
    LICENSES|LARP_LICENSES) REPLY=LICENSES ;;
    PERF_OVERLAY|LARP_PERF_OVERLAY) REPLY=LARP_PERF_OVERLAY ;;
    VRAM_LOG|LARP_VRAM_LOG) REPLY=LARP_VRAM_LOG ;;
    LARP_TRANSFER_STATS) REPLY=LARP_TRANSFER_STATS ;;
    LARP_PERF_LOWS) REPLY=LARP_PERF_LOWS ;;
    GAME_DIR|PROTON|CONSOLE|FRAME_RATE|STREAM_BUDGET|INTRO|D3DCOMPILER_47|LARP_EXE|WINEDEBUG|WINEFSYNC|WINEDLLOVERRIDES|WINEDLLPATH|FSR_WATERMARK|FSR_FG_WATERMARK|MLFG_UPGRADE|LOW_LATENCY_LAYER|ENABLE_VKBASALT|MANGOHUD|MANGOHUD_CONFIG|MANGOHUD_CONFIGFILE) REPLY=$key ;;
    GAMEMODE|GAMEMODERUN) REPLY=GAMEMODE ;;
    GAMESCOPE|GAMESCOPE_RESOLUTION|GAMESCOPE_OUTPUT|GAMESCOPE_REFRESH|GAMESCOPE_VRR|GAMESCOPE_ARGS) REPLY=$key ;;
    MESA_ICD) REPLY=VK_DRIVER_FILES ;;
    VK_DRIVER_FILES|VK_ICD_FILENAMES|VK_LAYER_PATH|VK_INSTANCE_LAYERS|VK_LOADER_DEBUG|VKD3D_DIR) REPLY=$key ;;
    NO_NETNS|LARP_NO_NETNS) REPLY=LARP_NO_NETNS ;;
    SDL_PATH|LARP_SDL_PATH) REPLY=LARP_SDL_PATH ;;
    FSR_PATH|LARP_FSR_PATH) REPLY=LARP_FSR_PATH ;;
    ANR_PATH|LARP_ANR_PATH) REPLY=LARP_ANR_PATH ;;
    DLSS_PATH|LARP_DLSS_PATH) REPLY=LARP_DLSS_PATH ;;
    STREAMLINE_DIR|LARP_STREAMLINE_DIR) REPLY=LARP_STREAMLINE_DIR ;;
    *)
      if [[ " ${LARP_FORWARDED_OPTIONS[*]} " == *" $key "* ]]; then REPLY=$key
      elif [[ $key =~ ^(MESA|RADV|ACO|VKD3D|DXVK|DXIL_SPIRV|FSR4|PROTON_FSR4|LOW_LATENCY_LAYER|SDL)_[A-Z0-9_]+$ ]]; then REPLY=$key
      else larp_option_error "unknown option '$1'"; return 1; fi ;;
  esac
}
larp_option_value() {
  local raw=$1 double='^"([^"]*)"([[:space:]]*([#;].*)?)$' single="^'([^']*)'([[:space:]]*([#;].*)?)$"
  larp_trim "$raw"; raw=$REPLY
  if [[ $raw == \"* ]]; then
    [[ $raw =~ $double ]] || { larp_option_error 'malformed double-quoted value'; return 1; }
    REPLY=${BASH_REMATCH[1]}
  elif [[ $raw == \'* ]]; then
    [[ $raw =~ $single ]] || { larp_option_error 'malformed single-quoted value'; return 1; }
    REPLY=${BASH_REMATCH[1]}
  else
    # A comment starts after whitespace. # or ; inside quotes are literal.
    local i ch
    for ((i=0; i<${#raw}; i++)); do
      ch=${raw:i:1}
      if [[ $ch == \# || $ch == \; ]] && { (( i == 0 )) || [[ ${raw:i-1:1} == [[:space:]] ]]; }; then raw=${raw:0:i}; break; fi
    done
    larp_trim "$raw"
  fi
}
larp_read_options() {
  local file=$1 line key value target section=launcher number=0 safe=${LARP_SAFE_MODE_ON:-0}
  declare -gA LARP_CONFIG_KEYS=() LARP_INI_VALUES=() LARP_INI_SKIPPED=()
  if [[ ! -v FRAME_RATE && -v LARP_FRAME_RATE ]]; then export FRAME_RATE="$LARP_FRAME_RATE"; fi
  if [[ ! -v LICENSES && -v LARP_LICENSES ]]; then export LICENSES="$LARP_LICENSES"; fi
  # Same order as the game reads them: LARP_OWNED_DURABLES, then the upstream LARP_OWNED.
  if [[ ! -v OWNED_DURABLES ]]; then
    if [[ -v LARP_OWNED_DURABLES ]]; then export OWNED_DURABLES="$LARP_OWNED_DURABLES"
    elif [[ -v LARP_OWNED ]]; then export OWNED_DURABLES="$LARP_OWNED"; fi
  fi
  # Options launch-linux.sh passes to the title as LARP_<name>: an inherited LARP_<name> is
  # the environment setting the option, so options.ini cannot override it. The short name in
  # the environment still wins over it, as in launch-linux.sh.
  local name larp_name
  for name in "${LARP_FORWARDED_OPTIONS[@]}"; do
    larp_name=LARP_$name
    if [[ ! -v $name && -v $larp_name ]]; then export "$name=${!larp_name}"; fi
  done
  [[ -f $file ]] || return 0
  while IFS= read -r line || [[ -n $line ]]; do
    number=$((number+1)); line=${line%$'\r'}
    (( number != 1 )) || line=${line#$'\xef\xbb\xbf'}
    larp_trim "$line"; line=$REPLY
    [[ -n $line && $line != \#* && $line != \;* ]] || continue
    if [[ $line == \[* ]]; then
      # Safe mode reads only the kept options: a line that is none of them cannot stop it.
      [[ $line =~ ^\[([a-zA-Z0-9_]+)\]([[:space:]]*([#\;].*)?)$ ]] || { [[ $safe != 1 ]] || continue; larp_option_error "$file:$number: invalid section"; return 1; }
      section=${BASH_REMATCH[1],,}
      case "$section" in launcher|environment|mesa|proton|vkd3d|fsr|controller|overlay|gamemode) ;; *) [[ $safe != 1 ]] || continue; larp_option_error "$file:$number: unknown section '$section'"; return 1;; esac
      continue
    fi
    [[ $line == *=* ]] || { [[ $safe != 1 ]] || continue; larp_option_error "$file:$number: expected key=value"; return 1; }
    larp_trim "${line%%=*}"; key=$REPLY
    [[ $key =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || { [[ $safe != 1 ]] || continue; larp_option_error "$file:$number: invalid key '$key'"; return 1; }
    if [[ $safe == 1 ]]; then
      larp_option_target "$key" 2>/dev/null || continue; target=$REPLY
      if ! larp_safe_mode_keeps "$target"; then
        if [[ ! -v LARP_CONFIG_KEYS[$target] ]] && larp_option_value "${line#*=}" 2>/dev/null && [[ -n $REPLY ]]; then
          LARP_CONFIG_KEYS[$target]=$number; LARP_INI_SKIPPED[$target]=$REPLY
        fi
        continue
      fi
    fi
    larp_option_target "$key" || return 1; target=$REPLY
    [[ ! -v LARP_CONFIG_KEYS[$target] ]] || { larp_option_error "$file:$number: duplicate option '$key'"; return 1; }
    LARP_CONFIG_KEYS[$target]=$number
    larp_option_value "${line#*=}" || { larp_option_error "$file:$number: invalid value for '$key'"; return 1; }; value=$REPLY
    # Empty entries leave the default. External environment values take priority.
    [[ -n $value ]] || continue
    if [[ ! -v $target ]]; then export "$target=$value"; LARP_INI_VALUES[$target]=1; fi
  done < "$file"
}
larp_validate_options() {
  local variable value
  CONSOLE=${CONSOLE:-series-x}; CONSOLE=${CONSOLE,,}
  case "$CONSOLE" in series-x|series-s) ;; *) larp_option_error 'console must be series-x or series-s'; return 1;; esac
  case "${FRAME_RATE:-}" in ''|30|40|60|90|120) ;; *) larp_option_error 'frame_rate must be 30, 40, 60, 90 or 120 (or unset)'; return 1;; esac
  STREAM_BUDGET=${STREAM_BUDGET:-default}
  [[ $STREAM_BUDGET == default || $STREAM_BUDGET =~ ^[1-9][0-9]{0,6}$ ]] || { larp_option_error 'stream_budget must be default or a positive MB count'; return 1; }
  for variable in LARP_PERF_LOWS GAMEMODE GAMESCOPE GAMESCOPE_VRR MANGOHUD INTRO FSR4_FG LARP_VRAM_LOG LARP_TRANSFER_STATS LARP_NO_NETNS VKD3D_FORCE_WAVE32 VKD3D_STRIX_HALO_UMA FSR4_FG_FP8_COUNT_IGPU WINEFSYNC FSR_WATERMARK FSR_FG_WATERMARK FSR4_UPGRADE MLFG_UPGRADE LOW_LATENCY_LAYER LOW_LATENCY_LAYER_REFLEX LOW_LATENCY_LAYER_FORCE_DECOUPLED LOW_LATENCY_LAYER_SPOOF_NVIDIA SDL_JOYSTICK_DISABLE_UDEV SONY_PAD DUALSENSE_RUMBLE PHONE_PHOTO_BACK HAPTICS_LOG PAD_TRACE PAD_EFFECTS_LOG DSP_LOG SHOW_ALL_VENDOR_FEATURES; do
    value=${!variable-}; [[ -n $value ]] || continue
    case "${value,,}" in 1|true|yes|on) printf -v "$variable" '%s' 1;; 0|false|no|off) printf -v "$variable" '%s' 0;; *) larp_option_error "$variable must be 0 or 1 (or true/false)"; return 1;; esac
    export "${variable?}"
  done
  if [[ -n ${LARP_PERF_OVERLAY-} ]]; then
    case "${LARP_PERF_OVERLAY,,}" in
      0|false|no|off) LARP_PERF_OVERLAY=0;;
      1|true|yes|on) LARP_PERF_OVERLAY=1;;
      bar|compact|standard|full) LARP_PERF_OVERLAY=${LARP_PERF_OVERLAY,,};;
      *) larp_option_error 'LARP_PERF_OVERLAY must be 0, 1, bar, standard, or full'; return 1;;
    esac
    export LARP_PERF_OVERLAY
  fi
  # Three states: auto swaps the prompts with the pad in use, 1 and 0 force them on or off.
  if [[ -n ${DUALSENSE_ICONS-} ]]; then
    case "${DUALSENSE_ICONS,,}" in
      auto) DUALSENSE_ICONS=auto;; 1|true|yes|on) DUALSENSE_ICONS=1;; 0|false|no|off) DUALSENSE_ICONS=0;;
      *) larp_option_error 'DUALSENSE_ICONS must be auto, 0 or 1 (or true/false)'; return 1;;
    esac
    export DUALSENSE_ICONS
  fi
  for variable in GAMESCOPE_RESOLUTION GAMESCOPE_OUTPUT; do
    value=${!variable-}; [[ -n $value ]] || continue
    [[ $value =~ ^[1-9][0-9]{2,4}[xX][1-9][0-9]{2,4}$ ]] || { larp_option_error "$variable must be WxH, e.g. 2560x1440"; return 1; }
    printf -v "$variable" '%s' "${value,,}"; export "${variable?}"
  done
  if [[ -n ${GAMESCOPE_REFRESH-} && ! $GAMESCOPE_REFRESH =~ ^[1-9][0-9]{1,2}$ ]]; then
    larp_option_error 'GAMESCOPE_REFRESH must be a whole refresh rate in Hz, e.g. 165'; return 1
  fi
  for variable in FSR4_MODEL PROTON_FSR4_MODEL; do
    value=${!variable-}; [[ -n $value ]] || continue; value=${value,,}
    case "$value" in fp8|int8|int8_lite|int8_rdna2) printf -v "$variable" '%s' "$value"; export "${variable?}";; *) larp_option_error "$variable must be fp8, int8, int8_lite or int8_rdna2"; return 1;; esac
  done
  if [[ -n ${FSR4_FG_FP8_EMULATION-} ]]; then
    FSR4_FG_FP8_EMULATION=${FSR4_FG_FP8_EMULATION,,}
    case "$FSR4_FG_FP8_EMULATION" in
      auto|1|0|on|off|yes|no|true|false) export FSR4_FG_FP8_EMULATION;;
      *) larp_option_error 'FSR4_FG_FP8_EMULATION must be 1, 0 or auto'; return 1;;
    esac
  fi
  # Match xstore.rs presence precedence even if larp_validate_options is called directly.
  local raw_owned="${OWNED_DURABLES-${LARP_OWNED_DURABLES-${LARP_OWNED-none}}}"
  # larp_read_options has copied LARP_LICENSES into LICENSES when only it was set.
  local raw_licenses="${LICENSES:-none}"
  local license_ids
  if license_ids="$(normalize_licenses "$raw_licenses")"; then :
  else
    larp_option_error 'licenses must be none or a comma-separated list of: ultimate, vice_city'
    return 1
  fi
  # Each list is checked on its own (so `none`, `0`, `,,,` mean the same with
  # or without the other), then the two are merged without duplicates.
  local owned_ids
  if owned_ids="$(normalize_owned_durables "$raw_owned")"; then :
  else larp_option_error 'owned_durables must be none or alphanumeric Store IDs'; return 1; fi
  local combined_owned=none
  [[ $owned_ids == none ]] || combined_owned="$owned_ids"
  if [[ $license_ids != none ]]; then
    if [[ $combined_owned == none ]]; then combined_owned="$license_ids"
    else combined_owned="$combined_owned,$license_ids"; fi
  fi
  # shellcheck disable=SC2034 # Consumed by the sourcing launcher.
  OPT_OWNED_DURABLES="$(normalize_owned_durables "$combined_owned")"
  # Expand paths only as data. $HOME, $() and backticks are never evaluated. A relative path
  # from options.ini is relative to the launcher's folder; one from the command line or the
  # environment is relative to the folder the launcher was started in, as a shell reads it.
  local base
  for variable in GAME_DIR PROTON D3DCOMPILER_47 LARP_EXE SDL_PATH LARP_SDL_PATH FSR_PATH LARP_FSR_PATH ANR_PATH LARP_ANR_PATH DLSS_PATH LARP_DLSS_PATH STREAMLINE_DIR LARP_STREAMLINE_DIR DUALSENSE_ICONS_PATH; do
    value=${!variable-}; [[ -n $value ]] || continue
    if [[ -v LARP_INI_VALUES[$variable] ]]; then base=$HERE; else base=$PWD; fi
    if [[ $value == \~/* ]]; then value=$HOME/${value:2};
    elif [[ $value != /* && ! $value =~ ^[A-Za-z]: ]]; then value=$base/$value; fi
    printf -v "$variable" '%s' "$value"; export "${variable?}"
  done
  if [[ -n ${VKD3D_DIR:-} && $VKD3D_DIR != proton && $VKD3D_DIR != /* ]]; then
    if [[ -v LARP_INI_VALUES[VKD3D_DIR] ]]; then base=$HERE; else base=$PWD; fi
    if [[ $VKD3D_DIR == \~/* ]]; then VKD3D_DIR=$HOME/${VKD3D_DIR:2}; else VKD3D_DIR=$base/$VKD3D_DIR; fi
  fi
  # The Strix Halo UMA opt-in needs the DLLs built with its patch: they take the place of
  # the usual pair, which is built without it, however that folder is named (options.ini.example
  # names it). Another folder chosen with vkd3d_dir or VKD3D_DIR is left alone: a build of
  # the user's own.
  if [[ ${VKD3D_STRIX_HALO_UMA:-0} == 1 ]]; then
    value=${VKD3D_DIR:-}; while [[ $value == */ && $value != / ]]; do value=${value%/}; done
    if [[ -z $value || $value == "$HERE/vkd3d-proton" || $value -ef $HERE/vkd3d-proton ]]; then
      VKD3D_DIR=$HERE/vkd3d-proton-strix-halo
    fi
  fi
  # shellcheck disable=SC2034 # The sourcing launcher consumes these globals.
  OPT_FRAME_RATE=${FRAME_RATE:-}
  # shellcheck disable=SC2034
  OPT_STREAM_BUDGET=$STREAM_BUDGET
}
larp_print_options() {
  local variable
  printf 'Configuration: INI defaults < environment < command-line arguments\n'
  printf 'GAME_DIR=%s\nPROTON=%s\nCONSOLE=%s\nFRAME_RATE=%s\nSTREAM_BUDGET=%s\nGAMEMODE=%s\nGAMESCOPE=%s\nMANGOHUD=%s\nVKD3D_DIR=%s\nLICENSES=%s\nOWNED_DURABLES=%s\n' "${GAME_DIR:-(auto)}" "${PROTON:-(auto)}" "$CONSOLE" "${FRAME_RATE:-(game settings)}" "$STREAM_BUDGET" "${GAMEMODE:-0}" "${GAMESCOPE:-0}" "${MANGOHUD:-0}" "${VKD3D_DIR:-$HERE/vkd3d-proton}" "${LICENSES:-none}" "${OPT_OWNED_DURABLES:-none}"
  while IFS= read -r variable; do
    [[ -n $variable ]] || continue
    case "$variable" in GAME_DIR|PROTON|CONSOLE|FRAME_RATE|STREAM_BUDGET|GAMEMODE|GAMESCOPE|MANGOHUD|VKD3D_DIR|LICENSES|OWNED_DURABLES) continue;; esac
    printf '%s=%s\n' "$variable" "${!variable-}"
  done < <(printf '%s\n' "${!LARP_CONFIG_KEYS[@]}" | sort)
}
larp_runtime_wrappers() {
  RUNTIME_WRAPPERS=()
  if [[ ${GAMEMODE:-0} == 1 ]]; then
    command -v gamemoderun >/dev/null || { larp_option_error 'gamemode=1 requires gamemoderun'; return 1; }
    RUNTIME_WRAPPERS+=(gamemoderun)
  fi
  if [[ ${MANGOHUD:-0} == 1 ]]; then
    command -v mangohud >/dev/null || { larp_option_error 'mangohud=1 requires mangohud'; return 1; }
    RUNTIME_WRAPPERS+=(mangohud)
  fi
}
# The primary monitor's current size and whole refresh rate (the first
# connected one when none is primary), as XWayland or X reports them:
# REPLY="W H Hz", or empty when xrandr is absent or reports nothing.
larp_primary_monitor() {
  REPLY=
  command -v xrandr >/dev/null || return 0
  REPLY=$(xrandr --query 2>/dev/null | awk '
    /^[^ ]/ { in_output = 0 }
    / connected/ { in_output = 1; is_primary = ($3 == "primary"); next }
    in_output && /\*/ {
      split($1, size, "x")
      for (i = 2; i <= NF; i++) if ($i ~ /\*/) { rate = $i; gsub(/[*+]/, "", rate); break }
      line = size[1] " " size[2] " " int(rate + 0.5)
      if (is_primary) primary = line; else if (first == "") first = line
      in_output = 0
    }
    END { print (primary != "" ? primary : first) }') || REPLY=
}
# GAMESCOPE=1: fills GAMESCOPE_CMD with gamescope and its arguments, ending in
# `--`, and GAMESCOPE_GAME_SIZE with the size the title renders at. The title
# renders at gamescope_resolution (else RESOLUTION, else 16:9 at the output's
# height) in a fullscreen gamescope window at gamescope_output (else the
# primary monitor), which fits it there keeping its shape: black bars at the
# sides on a wider screen, at the top and bottom on a taller one. With
# variable refresh unless gamescope_vrr=0.
larp_gamescope_command() {
  GAMESCOPE_CMD=(); GAMESCOPE_GAME_SIZE=
  [[ ${GAMESCOPE:-0} == 1 ]] || return 0
  command -v gamescope >/dev/null || { larp_option_error 'gamescope=1 requires gamescope'; return 1; }
  local out_w= out_h= rate=${GAMESCOPE_REFRESH:-} game=${GAMESCOPE_RESOLUTION:-} monitor_w monitor_h monitor_rate
  larp_primary_monitor
  if [[ -n $REPLY ]]; then
    read -r monitor_w monitor_h monitor_rate <<< "$REPLY"
    out_w=$monitor_w; out_h=$monitor_h; rate=${rate:-$monitor_rate}
  fi
  if [[ -n ${GAMESCOPE_OUTPUT:-} ]]; then out_w=${GAMESCOPE_OUTPUT%x*}; out_h=${GAMESCOPE_OUTPUT#*x}; fi
  if [[ -z $game ]]; then
    local resolution=${RESOLUTION:-${LARP_RESOLUTION:-}}
    if [[ ${resolution,,} =~ ^[0-9]+x[0-9]+$ ]]; then game=${resolution,,}
    elif [[ -n $out_h ]]; then
      # 16:9 at the output's height, even and within the title's 4K pixel cap.
      local h=$out_h
      (( h <= 2160 )) || h=2160
      game="$(( (h * 16 / 9) / 2 * 2 ))x$(( h / 2 * 2 ))"
    else game=1920x1080
    fi
  fi
  GAMESCOPE_GAME_SIZE=$game
  GAMESCOPE_CMD=(gamescope -w "${game%x*}" -h "${game#*x}")
  [[ -z $out_w ]] || GAMESCOPE_CMD+=(-W "$out_w" -H "$out_h")
  [[ -z $rate ]] || GAMESCOPE_CMD+=(-r "$rate")
  GAMESCOPE_CMD+=(-S fit -f)
  # Variable refresh (on by default): gamescope asks for it, and the desktop
  # gives it to the fullscreen window where the monitor and its settings allow
  # (KDE: Adaptive sync = Automatic or Always).
  [[ ${GAMESCOPE_VRR:-1} == 0 ]] || GAMESCOPE_CMD+=(--adaptive-sync)
  if [[ -n ${GAMESCOPE_ARGS:-} ]]; then
    # Split on whitespace only: no quotes, globs or expansions.
    local -a extra=()
    read -r -a extra <<< "$GAMESCOPE_ARGS"
    GAMESCOPE_CMD+=("${extra[@]}")
  fi
  GAMESCOPE_CMD+=(--)
}
# The options safe mode keeps: where the game, Proton and larp.exe are, and
# which add-ons are owned. Everything else goes back to its default.
larp_safe_mode_keeps() {
  case "$1" in
    GAME_DIR|PROTON|LARP_EXE|LARP_SRC|D3DCOMPILER_47|LICENSES|LARP_LICENSES|OWNED_DURABLES|LARP_OWNED_DURABLES|LARP_OWNED) return 0 ;;
  esac
  return 1
}
# Whether the environment variable $1 is an option of the launcher or of the
# game: one safe mode clears and the F10 menu lists. A short name the launcher
# reads (RESOLUTION for LARP_RESOLUTION) has to be named here.
larp_is_option_variable() {
  if larp_safe_mode_keeps "$1"; then return 1; fi
  case "$1" in
    LARP_F10_RESTARTED) return 1 ;;
    LARP_*|MESA_*|RADV_*|ACO_*|VKD3D_*|DXVK_*|DXIL_SPIRV_*|FSR4_*|PROTON_FSR4_*|LOW_LATENCY_LAYER|LOW_LATENCY_LAYER_*|SDL_*|GAMESCOPE|GAMESCOPE_*|MANGOHUD|MANGOHUD_*|HDR|HDR_*|DSP_*|FSR_*) return 0 ;;
    CONSOLE|FRAME_RATE|STREAM_BUDGET|INTRO|GAMEMODE|GAMEMODERUN|WAYLAND|RESOLUTION|FOV_SCALE|UPSCALER|NVIDIA|NVIDIA_WINE_DLL_DIR|NVIDIA_NGX_DIR|NVAPI_DIR) return 0 ;;
    WINEDEBUG|WINEFSYNC|WINEDLLOVERRIDES|WINEDLLPATH|MLFG_UPGRADE|ENABLE_VKBASALT|DISABLE_WINE_HDR_COLORSPACE_LAYER) return 0 ;;
    MESA_ICD|VK_DRIVER_FILES|VK_ICD_FILENAMES|VK_ADD_DRIVER_FILES|VK_LOADER_DRIVERS_SELECT|VK_LAYER_PATH|VK_ADD_LAYER_PATH|VK_INSTANCE_LAYERS|VK_LOADER_DEBUG) return 0 ;;
    SHADER_OPT|MESH_EDGE_FLAGS|MESH_COUNTS|RT_COPY_SRV|BARRIER_PFP_SYNC|RDNA2_MESA_FIX|HEAP_FIRST_LANE|HEAP_NONUNIFORM|CACHE_GC|PHONE_PHOTO_BACK|SHOW_ALL_VENDOR_FEATURES) return 0 ;;
    SONY_PAD|DUALSENSE_RUMBLE|DUALSENSE_ICONS|DUALSENSE_ICONS_PATH|RUMBLE_GAIN|HAPTICS_GAIN_DB|HAPTICS_LOG|PAD_TRACE|SPEAKER|SPEAKER_GAIN_DB|SPEAKER_SCANNER|PAD_EFFECTS_LOG) return 0 ;;
    INPUT_METHOD|NATIVE_MOUSE|MENU_MOUSE|MOUSE_SENS|MOUSE_INVERT_Y|WHEEL_SENS|VEHICLE_AUTO_CENTRE|PROMPTS|BINDINGS|BINDINGS_ONLY|SDL_PATH|DLSS_PATH|STREAMLINE_DIR|ANR_PATH) return 0 ;;
  esac
  return 1
}
# Whether option $1 with value $2 is at the default options.ini.example gives it.
larp_option_is_default() {
  local value=${2,,}
  case "$1" in
    CONSOLE) [[ $value == series-x ]] ;;
    STREAM_BUDGET) [[ $value == default ]] ;;
    INTRO|GAMEMODE|MANGOHUD|GAMESCOPE|VKD3D_FORCE_WAVE32|LARP_VRAM_LOG) [[ $value =~ ^(0|false|no|off)$ ]] ;;
    GAMESCOPE_VRR) [[ $value =~ ^(1|true|yes|on)$ ]] ;;
    VKD3D_DIR) [[ $2 == vkd3d-proton || $2 == "$HERE/vkd3d-proton" ]] ;;
    LARP_FSR_PATH) [[ $2 == bin/fsr || $2 == "$HERE/bin/fsr" ]] ;;
    *) return 1 ;;
  esac
}
# The launcher's own start: its arguments, folder and environment, so that a
# restart asked for from the F10 menu starts it the same way. Call before
# anything changes them. Builtins only: nothing is run.
larp_capture_launch() {
  local name
  LARP_START_ARGS=("$@"); LARP_START_PWD=$PWD; LARP_START_ENV=()
  while IFS= read -r name; do
    LARP_START_ENV+=("$name=${!name}")
  done < <(compgen -e)
}
# Safe mode: the option variables of the environment are cleared, so every
# option but the kept ones is at the launcher's default.
larp_safe_mode_environment() {
  local name
  while IFS= read -r name; do
    if larp_is_option_variable "$name"; then unset "$name"; fi
  done < <(compgen -e)
}
# The options this launch was given beyond the defaults, as name=value in
# LARP_CUSTOM_OPTIONS: options.ini's in the file's order, then the
# environment's by name, then the command line's (LARP_CLI_OPTIONS). They
# are what safe mode leaves out, and the F10 menu's last page lists them.
larp_custom_options() {
  local target value entry name
  LARP_CUSTOM_OPTIONS=()
  while IFS=' ' read -r _ target; do
    [[ -n $target ]] || continue
    if [[ -v LARP_INI_SKIPPED[$target] ]]; then value=${LARP_INI_SKIPPED[$target]}
    elif [[ -v LARP_INI_VALUES[$target] ]]; then value=${!target-}
    else continue; fi
    if larp_safe_mode_keeps "$target" || larp_option_is_default "$target" "$value"; then continue; fi
    LARP_CUSTOM_OPTIONS+=("${target,,}=$value")
  done < <(for target in "${!LARP_CONFIG_KEYS[@]}"; do printf '%s %s\n' "${LARP_CONFIG_KEYS[$target]}" "$target"; done | sort -n)
  while IFS= read -r -d '' entry; do
    name=${entry%%=*}
    if ! larp_is_option_variable "$name" || larp_option_is_default "$name" "${entry#*=}"; then continue; fi
    LARP_CUSTOM_OPTIONS+=("$entry")
  done < <(if ((${#LARP_START_ENV[@]})); then printf '%s\0' "${LARP_START_ENV[@]}" | sort -z; fi)
  LARP_CUSTOM_OPTIONS+=("${LARP_CLI_OPTIONS[@]}")
}
# The same list as one line for the game (LARP_LAUNCH_CUSTOM): a tab between
# the entries, none inside one.
larp_custom_options_line() {
  local entry out=
  for entry in "${LARP_CUSTOM_OPTIONS[@]}"; do
    entry=${entry//[$'\t\r\n']/ }
    out+="${out:+$'\t'}${entry:0:160}"
  done
  REPLY=${out:0:8000}
}
# The launcher's arguments for a restart of mode $1 (restart or safe) from
# its own ($2...): without --safe, --rebuild, or one-shot setup flags (the build
# or setup is already done), with --safe first for safe mode. In LARP_RESTART_ARGS.
larp_restart_args() {
  local mode=$1; shift
  LARP_RESTART_ARGS=()
  if [[ $mode == safe ]]; then LARP_RESTART_ARGS+=(--safe); fi
  while (($#)); do
    case "$1" in
      --safe|--rebuild|--setup|--prompt-licenses|--reinstall) ;;
      --options|--game-dir)
        LARP_RESTART_ARGS+=("$1")
        if (($# > 1)); then LARP_RESTART_ARGS+=("$2"); shift; fi ;;
      *) LARP_RESTART_ARGS+=("$1") ;;
    esac
    shift
  done
}
# What the game left in the restart file $1: restart, safe, or nothing.
larp_restart_request() {
  local word=
  REPLY=
  [[ -f $1 ]] || return 0
  IFS= read -r word < "$1" || true
  word=${word%$'\r'}
  case "$word" in restart|safe) REPLY=$word ;; esac
}
# Resolve the final exit code of a gamescope-wrapped launch:
#   $1 = gamescope's own exit code
#   $2 = exit-status file written atomically by gamescope-session.sh
# Sets REPLY (final exit code), GAMESCOPE_EXIT_STATE (ok|missing|malformed),
# and GAMESCOPE_WINE_RC (parsed integer when ok, else empty). When gamescope
# exited 0 (masking its child's status), a valid non-zero Wine status replaces
# it; otherwise gamescope's own status is kept, and missing/malformed records
# are distinguished from a confirmed Wine exit of 0.
larp_gamescope_exit_status() {
  local gamescope_rc=$1 file=$2 raw= bad_bytes=0
  local -a lines=()
  REPLY=$gamescope_rc
  GAMESCOPE_WINE_RC=
  if [[ -z $file || ! -f $file ]]; then
    GAMESCOPE_EXIT_STATE=missing
    return 0
  fi
  # Reject NUL bytes or any non-digit / non-newline characters before mapfile,
  # because Bash strips/truncates at NUL and wraps integers past 64 bits.
  bad_bytes=$(LC_ALL=C tr -d '0-9\r\n' < "$file" 2>/dev/null | wc -c) || bad_bytes=1
  if (( bad_bytes == 0 )); then
    mapfile -t lines < "$file" 2>/dev/null || true
    if (( ${#lines[@]} == 1 )); then
      raw=${lines[0]%$'\r'}
      if [[ $raw =~ ^[0-9]{1,3}$ ]] && (( 10#$raw >= 0 && 10#$raw <= 255 )); then
        GAMESCOPE_EXIT_STATE=ok
        GAMESCOPE_WINE_RC=$((10#$raw))
        if (( gamescope_rc == 0 && GAMESCOPE_WINE_RC != 0 )); then
          REPLY=$GAMESCOPE_WINE_RC
        fi
        return 0
      fi
    fi
  fi
  GAMESCOPE_EXIT_STATE=malformed
}
