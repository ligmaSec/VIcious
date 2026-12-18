# AMD RDNA2 (GFX10.3) Mesa 26.3+ RADV detection, validation, and per-game
# rollback/patch helper sourced by launch-linux.sh.
#
# Mesa commit ed9f7acc (first shipped in Mesa 26.3.0) stopped unconditionally
# setting AC_BARRIER_PFP_SYNC_ME on GFX10 cache flushes, causing desktop-wide
# corruption on RDNA2 (GFX10.3) GPUs. This helper:
#   1. Resolves the active 64-bit libvulkan_radeon.so using Vulkan loader rules
#      (without requiring vulkaninfo).
#   2. Reads the Mesa version directly from the ELF (~4 ms) and checks >= 26.3.
#   3. Recognizes pre-26.3 drivers, managed per-game builds (-larp-pfpsync*),
#      future upstream-fixed versions (RADV_PFP_FIXED_IN), and saved per-SHA256
#      acknowledgments in deps/radv/state so users are never spammed twice for
#      the same driver binary.
#   4. Auto-enables LARP_BARRIER_PFP_SYNC=1 when running on an unpatched Mesa
#      26.3+ RADV (disabled automatically on <26.3, patched/managed RADV, or
#      explicit BARRIER_PFP_SYNC=0).
#   5. On interactive terminals, offers a 3-choice prompt once per driver hash:
#      (1) Roll back to Mesa 26.2.6 (per-game RADV build or rollback guide),
#      (2) Patch the driver (per-game patched RADV via radv-build.sh),
#      (3) Do nothing (keep system driver + BARRIER_PFP_SYNC=1, save SHA-256).

# First upstream Mesa version that fixes the GFX10.3 PFP_SYNC_ME regression.
# Empty until upstream Mesa ships a fix (e.g. "26.3.3").
RADV_PFP_FIXED_IN="${RADV_PFP_FIXED_IN:-}"

# Outputs set by larp_rdna2_mesa_check:
MANAGED_RADV_ICD=""
RDNA2_RADV_SUMMARY="unchecked"
RDNA2_BARRIER_PFP_AUTO=0

# Compare two X.Y.Z version triples (stripping any non-numeric suffix like -rc1).
# Returns 0 iff $1 < $2.
larp_version_lt() {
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

# Whether PCI device ID $1 is a discrete AMD GFX10.3 (RDNA2) card (Navi 21-24,
# RX 6000 / Radeon PRO W6000 series).
larp_is_gfx103_dgpu_device() {
  case "$1" in
    0x73a?|0x73bf|0x73c?|0x73d?|0x73e?|0x73ff|0x742[0-4]|0x743f) return 0 ;;
  esac
  return 1
}

# Whether PCI device ID $1 is any AMD GFX10.3 (RDNA2) GPU, matching
# crates/larp-gpu/src/host.rs::is_rdna2_device_id (Navi 21-24 discrete cards
# plus Van Gogh / Steam Deck, Rembrandt, Mendocino, Raphael, and Granite Ridge
# RDNA2 APUs).
larp_is_gfx103_device() {
  if larp_is_gfx103_dgpu_device "$1"; then
    return 0
  fi
  case "$1" in
    0x13c0|0x1435|0x1506|0x163f|0x164d|0x164e|0x1681) return 0 ;;
  esac
  return 1
}

# Whether PCI device $1 is driven by amdgpu.
larp_rdna2_amdgpu_bound() {
  local driver
  driver="$(readlink "$1/driver" 2>/dev/null)" || return 1
  [ "${driver##*/}" = amdgpu ]
}

# Classify a single Vulkan ICD manifest path ($1) as "radv", "non_radv", or "unknown"
# via its library_path when readable, else its filename (never parent directory names).
larp_rdna2_classify_icd_entry() {
  local path="$1" lib_path="" lib_base="" base=""
  REPLY="unknown"
  if [ -f "$path" ]; then
    lib_path="$(larp_icd_json_library_path "$path" || true)"
    if [ -n "$lib_path" ]; then
      lib_base="${lib_path##*/}"
      lib_base="${lib_base,,}"
      if [[ "$lib_base" == libvulkan_radeon* ]]; then
        REPLY="radv"
      else
        REPLY="non_radv"
      fi
      return 0
    fi
  fi
  base="${path##*/}"
  base="${base,,}"
  if [[ "$base" =~ radeon|radv ]]; then
    REPLY="radv"
  elif [[ "$base" =~ amdvlk|intel|anv|nvidia|nouveau|nvk|lvp|lavapipe|swiftshader|broadcom|freedreno|turnip|panfrost|virtio|venus|gfxstream|dzn ]]; then
    REPLY="non_radv"
  fi
}

# Whether VKD3D_FILTER_DEVICE_NAME ($1) positively identifies an AMD RDNA2 /
# RADV GPU rather than a bare non-RDNA2 model (e.g. "5090", "B580", "7900", "9070").
larp_rdna2_filter_names_rdna2() {
  local f="${1,,}"
  local non_rdna2_re='(^|[^0-9])(5[3-7][0-9]{2}|7[6-9][0-9]{2}|90[6-7]0)([^0-9]|$)|(^|[^a-z0-9])(rdna[[:space:]_-]?[134]|navi[[:space:]_-]?(1[0-4]|3[1-3]|4[48])|gfx(101|11|12)[0-9]?|vega|polaris)([^a-z0-9]|$)'
  local rdna2_re='(^|[^a-z0-9])(amd|radeon|radv|rdna[[:space:]_-]?2|gfx10\.?3[0-9]?|navi[[:space:]_-]?2[1-4]|van[[:space:]_-]?gogh|vangogh|steam[[:space:]_-]?deck|rembrandt|mendocino|raphael|v620|0405)([^a-z0-9]|$)|(^|[^a-z0-9])rx[[:space:]_-]?6[0-9]{3}([ms]|xt|xtx)?([^a-z0-9]|$)|(^|[^a-z0-9])w?6[3-9][0-9]{2}([ms]|xt|xtx)?([^a-z0-9]|$)|(^|[^a-z0-9])6(10|60|80)m([^a-z0-9]|$)'
  if [[ "$f" =~ $non_rdna2_re ]]; then
    return 1
  fi
  [[ "$f" =~ $rdna2_re ]]
}

# Strict GFX10.3 / RDNA2 active-GPU check for Mesa 26.3+ actions:
# respects explicit Vulkan ICD/driver filters (VK_DRIVER_FILES, VK_ICD_FILENAMES,
# VK_LOADER_DRIVERS_SELECT), VKD3D_FILTER_DEVICE_NAME, NODEVICE_SELECT, DRI_PRIME,
# MESA_VK_DEVICE_SELECT (vendor:device and strict "!" form), amdgpu driver binding,
# and non-AMD Vulkan GPUs (xe/i915/nouveau/nvidia) alongside an RDNA2 iGPU.
# Refuses to guess when DRI_PRIME is active or multiple GPUs are ambiguous without
# an explicit selector.
larp_rdna2_active_gpu() {
  local select="${1:-${MESA_VK_DEVICE_SELECT:-}}" sysfs="${LARP_TEST_SYSFS:-/sys/bus/pci/devices}"
  local dev vendor pci_class driver id only="" REPLY=""
  local gfx103_dgpu=0 gfx103_igpu=0 other_dgpu=0 non_amd_gpu=0 radv_only_icd=0
  local base_dir="${HERE:-$PWD}"

  # 1. Explicit Vulkan loader ICD / driver restrictions (highest precedence).
  local vk_icd_set=0 vk_icd_list=""
  if [ -n "${VK_DRIVER_FILES+x}" ]; then
    vk_icd_set=1
    vk_icd_list="$VK_DRIVER_FILES"
  elif [ -n "${VK_ICD_FILENAMES+x}" ]; then
    vk_icd_set=1
    vk_icd_list="$VK_ICD_FILENAMES"
  fi
  if [ "$vk_icd_set" -eq 1 ]; then
    [ -n "$vk_icd_list" ] || return 1
    local -a icd_entries=()
    local entry cand f icd_has_radv=0 icd_has_non_radv=0 icd_has_unknown=0
    local nullglob_was_set=0
    IFS=: read -r -a icd_entries <<< "$vk_icd_list"
    shopt -q nullglob && nullglob_was_set=1
    shopt -s nullglob
    for entry in "${icd_entries[@]}"; do
      [ -n "$entry" ] || continue
      if [[ "$entry" = /* ]]; then
        cand="$entry"
      else
        cand="$base_dir/$entry"
      fi
      if [ -d "$cand" ]; then
        for f in "$cand"/*.json; do
          [ -f "$f" ] || continue
          larp_rdna2_classify_icd_entry "$f"
          case "$REPLY" in
            radv) icd_has_radv=1 ;;
            non_radv) icd_has_non_radv=1 ;;
            *) icd_has_unknown=1 ;;
          esac
        done
      else
        larp_rdna2_classify_icd_entry "$cand"
        case "$REPLY" in
          radv) icd_has_radv=1 ;;
          non_radv) icd_has_non_radv=1 ;;
          *) icd_has_unknown=1 ;;
        esac
      fi
    done
    [ "$nullglob_was_set" = 1 ] || shopt -u nullglob
    if [ "$icd_has_radv" -eq 0 ] && [ "$icd_has_unknown" -eq 0 ]; then
      return 1
    fi
    if [ "$icd_has_radv" -eq 1 ] && [ "$icd_has_non_radv" -eq 0 ] && [ "$icd_has_unknown" -eq 0 ]; then
      radv_only_icd=1
    fi
  fi

  if [ -n "${VK_LOADER_DRIVERS_SELECT:-}" ]; then
    local -a drv_tokens=()
    local tok sel_has_radv=0 sel_has_amd=0 sel_has_non_radv=0 sel_has_unknown=0
    IFS=, read -r -a drv_tokens <<< "${VK_LOADER_DRIVERS_SELECT,,}"
    for tok in "${drv_tokens[@]}"; do
      tok="${tok#"${tok%%[![:space:]]*}"}"
      tok="${tok%"${tok##*[![:space:]]}"}"
      [ -n "$tok" ] || continue
      if [ "$tok" = "*" ] || [ "$tok" = "*.json" ]; then
        sel_has_radv=1
        sel_has_non_radv=1
      elif [[ "$tok" =~ radv|radeon ]]; then
        sel_has_radv=1
      elif [[ "$tok" =~ amdvlk|intel|anv|nvidia|nouveau|nvk|lvp|lavapipe|swiftshader|broadcom|freedreno|turnip|panfrost|virtio|venus|gfxstream|dzn ]]; then
        sel_has_non_radv=1
      elif [[ "$tok" =~ amd ]]; then
        sel_has_amd=1
      else
        sel_has_unknown=1
      fi
    done
    if [ "$sel_has_radv" -eq 0 ] && [ "$sel_has_amd" -eq 0 ] && [ "$sel_has_non_radv" -eq 1 ] && [ "$sel_has_unknown" -eq 0 ]; then
      return 1
    fi
    if [ "$sel_has_radv" -eq 1 ] && [ "$sel_has_amd" -eq 0 ] && [ "$sel_has_non_radv" -eq 0 ] && [ "$sel_has_unknown" -eq 0 ]; then
      radv_only_icd=1
    fi
  fi

  # 2. Explicit non-AMD VKD3D_FILTER_DEVICE_NAME (mirroring launch-linux.sh).
  local vkd3d_filter="${VKD3D_FILTER_DEVICE_NAME:-}"
  if [ -n "$vkd3d_filter" ]; then
    local vkd3d_filter_lc="${vkd3d_filter,,}"
    if [[ "$vkd3d_filter_lc" =~ nvidia|geforce|rtx|gtx|quadro|tesla|titan|intel|arc|uhd|iris|xe|anv|alchemist|battlemage|llvmpipe|lavapipe|nvk|nouveau|apple|mali|adreno|turnip|zink|swiftshader ]] \
      && [[ ! "$vkd3d_filter_lc" =~ amd|radeon|radv|rx[[:space:]_-]?[0-9] ]]; then
      return 1
    fi
  fi

  # 3. Mesa device-select layer (NODEVICE_SELECT, DRI_PRIME, MESA_VK_DEVICE_SELECT).
  select="${select,,}"
  if [ -n "${NODEVICE_SELECT:-}" ]; then
    select=""
  elif [ -n "${DRI_PRIME:-}" ] && [ "$DRI_PRIME" != 0 ]; then
    # DRI_PRIME takes precedence over MESA_VK_DEVICE_SELECT and may select a
    # non-RDNA2 GPU or iGPU; do not guess which GPU Vulkan will run on.
    return 1
  fi
  if [[ "$select" =~ ^(0x)?0*([0-9a-f]{1,4}):(0x)?0*([0-9a-f]{1,4})(.*)$ ]]; then
    [ "${BASH_REMATCH[2]}" = "1002" ] && larp_is_gfx103_device "0x${BASH_REMATCH[4]}" || return 1
    if [ "${BASH_REMATCH[5]}" = "!" ]; then
      only="0x${BASH_REMATCH[4]}"
    fi
  elif [ -n "$select" ]; then
    # Unrecognized selector (PCI bus id, "integrated!", etc.): do not guess.
    return 1
  fi

  # 4. Scan PCI display devices bound to active Vulkan kernel drivers.
  for dev in "$sysfs"/*; do
    [ -r "$dev/vendor" ] || continue
    [ -r "$dev/class" ] || continue
    pci_class="$(cat "$dev/class" 2>/dev/null || true)"
    case "${pci_class,,}" in
      0x03*) ;;
      *) continue ;;
    esac
    driver="$(readlink "$dev/driver" 2>/dev/null)" || continue
    driver="${driver##*/}"
    vendor="$(cat "$dev/vendor" 2>/dev/null || true)"
    vendor="${vendor,,}"
    if [ "$vendor" != "0x1002" ]; then
      if [ "$radv_only_icd" -eq 0 ]; then
        case "$driver" in
          xe|i915|nouveau|nvidia)
            non_amd_gpu=$((non_amd_gpu + 1))
            ;;
        esac
      fi
      continue
    fi
    [ "$driver" = "amdgpu" ] || continue
    id="$(cat "$dev/device" 2>/dev/null || true)"
    id="${id,,}"
    if [ -n "$only" ]; then
      if [ "$id" = "$only" ]; then
        return 0
      fi
      continue
    fi
    if larp_is_gfx103_device "$id"; then
      if [ -e "$dev/board_info" ] || larp_is_gfx103_dgpu_device "$id"; then
        gfx103_dgpu=$((gfx103_dgpu + 1))
      else
        gfx103_igpu=$((gfx103_igpu + 1))
      fi
    elif [ -e "$dev/board_info" ]; then
      # Another discrete AMD GPU (e.g. RDNA3/4) is bound to amdgpu.
      other_dgpu=$((other_dgpu + 1))
    fi
  done
  if [ -n "$only" ]; then
    return 1
  fi
  # When VKD3D_FILTER_DEVICE_NAME is set on a multi-GPU host, require it to
  # positively match an AMD RDNA2 / RADV name so bare non-RDNA2 model filters
  # (e.g. "5090", "4090", "B580", "A770", "7900", "9070") do not falsely select
  # the RDNA2 path.
  if [ -n "$vkd3d_filter" ] && { [ "$non_amd_gpu" -gt 0 ] || [ "$other_dgpu" -gt 0 ]; }; then
    larp_rdna2_filter_names_rdna2 "$vkd3d_filter" || return 1
  fi
  # Unambiguous GFX10.3: no other discrete AMD GPU, and either an RDNA2 dGPU
  # (RX 6000) or a standalone RDNA2 APU with no non-AMD Vulkan GPU alongside it.
  [ "$other_dgpu" -eq 0 ] && {
    [ "$gfx103_dgpu" -ge 1 ] || { [ "$gfx103_igpu" -ge 1 ] && [ "$non_amd_gpu" -eq 0 ]; }
  }
}

# Whether file $1 is a 64-bit ELF binary (\x7fELF + ELFCLASS64=0x02).
larp_is_elf64() {
  local hdr
  [ -f "$1" ] || return 1
  hdr="$(od -An -tx1 -N5 "$1" 2>/dev/null | tr -d ' \n')"
  [ "$hdr" = "7f454c4602" ]
}

# Resolve a Vulkan ICD library_path ($1) relative to its manifest JSON ($2),
# returning only a 64-bit ELF binary matching dlopen precedence:
#   1. Absolute path
#   2. Relative path containing '/' (relative to the JSON manifest's directory)
#   3. Bare soname: LD_LIBRARY_PATH first, then ldconfig -p (x86-64), then standard lib dirs
# Writes resolved canonical path to REPLY.
larp_resolve_icd_library() {
  local lib_path="$1" json_file="$2" cand dir resolved
  REPLY=""
  if [[ "$lib_path" = /* ]]; then
    larp_is_elf64 "$lib_path" || return 1
    REPLY="$(readlink -f "$lib_path" 2>/dev/null || printf '%s' "$lib_path")"
    return 0
  fi
  if [[ "$lib_path" = */* ]]; then
    cand="$(dirname "$json_file")/$lib_path"
    larp_is_elf64 "$cand" || return 1
    REPLY="$(readlink -f "$cand" 2>/dev/null || printf '%s' "$cand")"
    return 0
  fi
  # Bare soname (e.g. "libvulkan_radeon.so" on Arch/CachyOS).
  # Check LD_LIBRARY_PATH before ldconfig / system dirs (matching dlopen search order).
  if [ -n "${LD_LIBRARY_PATH:-}" ]; then
    local -a ld_dirs=()
    IFS=: read -r -a ld_dirs <<< "$LD_LIBRARY_PATH"
    for dir in "${ld_dirs[@]}"; do
      [ -n "$dir" ] || continue
      cand="$dir/$lib_path"
      if larp_is_elf64 "$cand"; then
        REPLY="$(readlink -f "$cand" 2>/dev/null || printf '%s' "$cand")"
        return 0
      fi
    done
  fi
  local -a search_dirs=()
  if [ -n "${LARP_TEST_LIB_DIRS:-}" ]; then
    IFS=: read -r -a search_dirs <<< "$LARP_TEST_LIB_DIRS"
    for dir in "${search_dirs[@]}"; do
      [ -n "$dir" ] || continue
      cand="$dir/$lib_path"
      if larp_is_elf64 "$cand"; then
        REPLY="$(readlink -f "$cand" 2>/dev/null || printf '%s' "$cand")"
        return 0
      fi
    done
    return 1
  fi
  if command -v ldconfig >/dev/null 2>&1; then
    while IFS= read -r cand; do
      if [ -n "$cand" ] && larp_is_elf64 "$cand"; then
        REPLY="$(readlink -f "$cand" 2>/dev/null || printf '%s' "$cand")"
        return 0
      fi
    done < <(ldconfig -p 2>/dev/null | awk -v name="$lib_path" '$1 == name && $0 ~ /x86-64/ { print $NF }')
  fi
  for dir in /usr/lib64 /usr/lib/x86_64-linux-gnu /usr/lib; do
    cand="$dir/$lib_path"
    if larp_is_elf64 "$cand"; then
      REPLY="$(readlink -f "$cand" 2>/dev/null || printf '%s' "$cand")"
      return 0
    fi
  done
  return 1
}

# Extract "library_path" value from a Vulkan ICD JSON manifest ($1) without jq.
larp_icd_json_library_path() {
  sed -n 's/.*"library_path"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$1" 2>/dev/null | head -n 1
}

# Collect Vulkan ICD JSON files following Vulkan Loader precedence:
#   1. If VK_DRIVER_FILES is set (even empty): use ONLY VK_DRIVER_FILES
#   2. Else if VK_ICD_FILENAMES is set (even empty): use ONLY VK_ICD_FILENAMES
#   3. Else: search XDG/system vulkan/icd.d plus VK_ADD_DRIVER_FILES (if set)
# Relative manifest paths are resolved relative to $HERE (Wine's working dir).
# Sets RADV_ICD_JSON and RADV_LIB_PATH if a unique 64-bit libvulkan_radeon* is found.
# Returns 1 if none found or if multiple distinct 64-bit RADV libraries are found.
RADV_ICD_JSON=""
RADV_LIB_PATH=""
larp_find_active_radv() {
  local -a entries=() json_files=() found_jsons=() found_libs=()
  local entry f lib_path resolved seen=0 idx dir base_dir="${HERE:-$PWD}"
  RADV_ICD_JSON=""
  RADV_LIB_PATH=""

  if [ -n "${VK_DRIVER_FILES+x}" ]; then
    [ -n "$VK_DRIVER_FILES" ] && IFS=: read -r -a entries <<< "$VK_DRIVER_FILES"
  elif [ -n "${VK_ICD_FILENAMES+x}" ]; then
    [ -n "$VK_ICD_FILENAMES" ] && IFS=: read -r -a entries <<< "$VK_ICD_FILENAMES"
  else
    if [ -n "${VK_ADD_DRIVER_FILES:-}" ]; then
      local -a add_entries=()
      IFS=: read -r -a add_entries <<< "$VK_ADD_DRIVER_FILES"
      entries+=("${add_entries[@]}")
    fi
    local -a bases=() extra=()
    bases+=("${XDG_CONFIG_HOME:-$HOME/.config}")
    IFS=: read -r -a extra <<< "${XDG_CONFIG_DIRS:-/etc/xdg}"
    bases+=("${extra[@]}")
    if [ -z "${LARP_TEST_NO_ETC_VULKAN:-}" ]; then
      bases+=("/etc")
    fi
    bases+=("${XDG_DATA_HOME:-$HOME/.local/share}")
    IFS=: read -r -a extra <<< "${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
    bases+=("${extra[@]}")
    for dir in "${bases[@]}"; do
      [ -n "$dir" ] || continue
      [ -d "$dir/vulkan/icd.d" ] && entries+=("$dir/vulkan/icd.d")
    done
  fi

  local nullglob_was_set=0
  shopt -q nullglob && nullglob_was_set=1
  shopt -s nullglob
  for entry in "${entries[@]}"; do
    [ -n "$entry" ] || continue
    if [[ "$entry" != /* ]]; then
      entry="$base_dir/$entry"
    fi
    if [ -f "$entry" ]; then
      json_files+=("$entry")
    elif [ -d "$entry" ]; then
      for f in "$entry"/*.json; do
        [ -f "$f" ] && json_files+=("$f")
      done
    fi
  done
  [ "$nullglob_was_set" = 1 ] || shopt -u nullglob

  for f in "${json_files[@]}"; do
    lib_path="$(larp_icd_json_library_path "$f")"
    [ -n "$lib_path" ] || continue
    case "$(basename "$lib_path")" in
      libvulkan_radeon*) ;;
      *) continue ;;
    esac
    larp_resolve_icd_library "$lib_path" "$f" || continue
    resolved="$REPLY"
    seen=0
    for idx in "${!found_libs[@]}"; do
      if [ "${found_libs[$idx]}" = "$resolved" ]; then
        seen=1
        break
      fi
    done
    if [ "$seen" = 0 ]; then
      found_jsons+=("$f")
      found_libs+=("$resolved")
    fi
  done

  if [ "${#found_libs[@]}" -ne 1 ]; then
    return 1
  fi
  RADV_ICD_JSON="${found_jsons[0]}"
  RADV_LIB_PATH="${found_libs[0]}"
  return 0
}

# Inspect 64-bit RADV library $1. Sets:
#   RADV_MESA_VERSION_STR (e.g. "Mesa 26.3.1-arch3.5")
#   RADV_MESA_TRIPLE      (e.g. "26.3.1")
#   RADV_LIB_SHA256
#   RADV_PFP_STATUS       ("patched" | "unpatched" | "unknown")
RADV_MESA_VERSION_STR=""
RADV_MESA_TRIPLE=""
RADV_LIB_SHA256=""
RADV_PFP_STATUS="unknown"
larp_radv_inspect() {
  local lib="$1"
  RADV_MESA_VERSION_STR=""
  RADV_MESA_TRIPLE=""
  RADV_LIB_SHA256=""
  RADV_PFP_STATUS="unknown"

  [ -f "$lib" ] || return 1
  RADV_LIB_SHA256="$(sha256sum "$lib" 2>/dev/null | awk '{print $1}')" || true
  RADV_MESA_VERSION_STR="$(LC_ALL=C grep -a -o -m1 'Mesa [0-9]\+\.[0-9]\+\.[0-9]\+[-._+A-Za-z0-9]*' "$lib" 2>/dev/null || true)"
  if [[ "$RADV_MESA_VERSION_STR" =~ ^Mesa[[:space:]]+([0-9]+\.[0-9]+\.[0-9]+) ]]; then
    RADV_MESA_TRIPLE="${BASH_REMATCH[1]}"
  else
    return 1
  fi

  # Pre-26.3 Mesa does not have commit ed9f7acc.
  if larp_version_lt "$RADV_MESA_TRIPLE" "26.3.0"; then
    RADV_PFP_STATUS="patched"
    return 0
  fi

  # Known upstream-fixed Mesa version once available.
  if [ -n "${RADV_PFP_FIXED_IN:-}" ] && ! larp_version_lt "$RADV_MESA_TRIPLE" "$RADV_PFP_FIXED_IN"; then
    RADV_PFP_STATUS="patched"
    return 0
  fi

  # Self-identifying patched build suffix (from radv-build.sh or manual Mesa build).
  if [[ "$RADV_MESA_VERSION_STR" == *-larp-pfpsync* ]]; then
    RADV_PFP_STATUS="patched"
    return 0
  fi

  RADV_PFP_STATUS="unpatched"
  return 0
}

# Atomic, flock-serialized key=value state file under $RADV_STATE_DIR/state.
# Scalar keys (managed_*) replace their previous value; set keys (ack, noted)
# remember every hash seen without duplicating lines so switching A -> B -> A
# never re-spams and the state file stays bounded.
larp_radv_state_dir() {
  printf '%s' "${LARP_RADV_STATE_DIR:-$HERE/deps/radv}"
}

larp_radv_state_get() {
  local key="$1" file val
  file="$(larp_radv_state_dir)/state"
  REPLY=""
  [ -f "$file" ] || return 1
  val="$(awk -F= -v k="$key" '$1 == k { v = substr($0, length(k) + 2) } END { print v }' "$file" 2>/dev/null || true)"
  [ -n "$val" ] || return 1
  REPLY="$val"
  return 0
}

# Whether key=$2 is already present anywhere in state (for set keys ack/noted).
larp_radv_state_has() {
  local key="$1" val="$2" file
  file="$(larp_radv_state_dir)/state"
  [ -f "$file" ] && [ -n "$val" ] || return 1
  grep -Fxq -- "${key}=${val}" "$file" 2>/dev/null
}

# Atomically add a key=value entry (deduplicated) for set keys (ack/noted).
larp_radv_state_add() {
  local key="$1" val="$2" dir file tmp
  [ -n "$val" ] || return 0
  dir="$(larp_radv_state_dir)"
  file="$dir/state"
  mkdir -p "$dir" || return 1
  _add_inner() {
    if [ -f "$file" ] && grep -Fxq -- "${key}=${val}" "$file" 2>/dev/null; then
      return 0
    fi
    tmp="$(mktemp "$dir/.state.XXXXXX")" || return 1
    if [ -f "$file" ]; then
      cp "$file" "$tmp" || { rm -f "$tmp"; return 1; }
    fi
    printf '%s=%s\n' "$key" "$val" >> "$tmp"
    mv "$tmp" "$file"
  }
  if command -v flock >/dev/null 2>&1; then
    ( flock -x 9; _add_inner ) 9>"$dir/.lock"
  else
    _add_inner
  fi
}

# Atomically replace scalar managed_* fields in state.
larp_radv_state_set_managed() {
  local icd="$1" lib="$2" mode="$3" sha="$4" ver="$5" dir file tmp
  dir="$(larp_radv_state_dir)"
  file="$dir/state"
  mkdir -p "$dir" || return 1
  _set_inner() {
    tmp="$(mktemp "$dir/.state.XXXXXX")" || return 1
    if [ -f "$file" ]; then
      grep -vE '^(managed_icd|managed_lib|managed_mode|managed_sha256|managed_version)=' "$file" > "$tmp" || true
    fi
    {
      printf 'managed_icd=%s\n' "$icd"
      printf 'managed_lib=%s\n' "$lib"
      printf 'managed_mode=%s\n' "$mode"
      printf 'managed_sha256=%s\n' "$sha"
      printf 'managed_version=%s\n' "$ver"
    } >> "$tmp"
    mv "$tmp" "$file"
  }
  if command -v flock >/dev/null 2>&1; then
    ( flock -x 9; _set_inner ) 9>"$dir/.lock"
  else
    _set_inner
  fi
}

# Verify a managed per-game RADV build is intact, its manifest JSON resolves
# to the exact managed_lib, its SHA-256 matches, and ldd succeeds cleanly.
larp_radv_managed_valid() {
  local icd="$1" lib="$2" expected_sha="$3" actual_sha json_lib resolved_json resolved_lib ldd_out
  [ -n "$icd" ] && [ -f "$icd" ] || return 1
  [ -n "$lib" ] && [ -f "$lib" ] || return 1
  [ -n "$expected_sha" ] || return 1
  larp_is_elf64 "$lib" || return 1
  json_lib="$(larp_icd_json_library_path "$icd")"
  [ -n "$json_lib" ] || return 1
  larp_resolve_icd_library "$json_lib" "$icd" || return 1
  resolved_json="$REPLY"
  resolved_lib="$(readlink -f "$lib" 2>/dev/null || printf '%s' "$lib")"
  [ "$resolved_json" = "$resolved_lib" ] || return 1
  actual_sha="$(sha256sum "$lib" 2>/dev/null | awk '{print $1}')"
  [ "$actual_sha" = "$expected_sha" ] || return 1
  if [ "${LARP_TEST_SKIP_LDD:-0}" != 1 ] && command -v ldd >/dev/null 2>&1; then
    ldd_out="$(ldd "$lib" 2>&1)" || return 1
    if printf '%s\n' "$ldd_out" | grep -q 'not found'; then
      return 1
    fi
  fi
  return 0
}

# Run radv-build.sh for $1 ("rollback" or "patch") and record the resulting
# managed driver on success. Returns 0 on success, non-zero on failure.
larp_radv_run_builder() {
  local mode="$1" target_ver="${2:-}" builder="${LARP_RADV_BUILDER:-$HERE/radv-build.sh}"
  local log="${LOG:-/dev/null}"
  local out_lines rc=0 built_icd="" built_lib="" built_sha="" built_ver=""
  local -a cmd=("$builder" "$mode" --out "$(larp_radv_state_dir)" --yes)
  if [ -n "$target_ver" ]; then
    cmd+=(--version "$target_ver")
  fi
  if [ ! -x "$builder" ]; then
    echo "warning: RADV build helper not found at $builder" | tee -a "$log" >&2
    return 1
  fi
  mkdir -p "$(larp_radv_state_dir)"
  out_lines="$("${cmd[@]}" 2> >(tee -a "$log" >&2))" || rc=$?
  if [ "$rc" -ne 0 ]; then
    return "$rc"
  fi
  while IFS= read -r line; do
    case "$line" in
      RADV_BUILT_ICD=*) built_icd="${line#RADV_BUILT_ICD=}" ;;
      RADV_BUILT_LIB=*) built_lib="${line#RADV_BUILT_LIB=}" ;;
      RADV_BUILT_SHA256=*) built_sha="${line#RADV_BUILT_SHA256=}" ;;
      RADV_BUILT_VERSION=*) built_ver="${line#RADV_BUILT_VERSION=}" ;;
    esac
  done <<< "$out_lines"
  if ! larp_radv_managed_valid "$built_icd" "$built_lib" "$built_sha"; then
    echo "warning: built per-game RADV failed validation; continuing with system driver" | tee -a "$log" >&2
    return 1
  fi
  larp_radv_state_set_managed "$built_icd" "$built_lib" "$mode" "$built_sha" "$built_ver"
  MANAGED_RADV_ICD="$built_icd"
  RDNA2_RADV_SUMMARY="managed ($mode, ${built_ver:-unknown})"
  return 0
}

# Main RDNA2 Mesa 26.3+ check called by launch-linux.sh.
# Expects: HERE, LOG, NVIDIA_ON, MESA_SELECT, SAFE_MODE, PROBE_MODE,
#          USER_BARRIER_PFP_SYNC, and optional RDNA2_MESA_FIX / LARP_F10_RESTARTED.
larp_rdna2_mesa_check() {
  local log="${LOG:-/dev/null}"
  local explicit_icd=0 managed_icd="" managed_lib="" managed_mode="" managed_sha="" managed_ver=""
  local action="" reply="" confirm="" pfp_override="" already_quiet=0

  MANAGED_RADV_ICD=""
  RDNA2_RADV_SUMMARY="skipped"
  RDNA2_BARRIER_PFP_AUTO=0

  if [ "${PROBE_MODE:-0}" = 1 ] || [ "${NVIDIA_ON:-0}" -ne 0 ]; then
    return 0
  fi
  if ! larp_rdna2_active_gpu "${MESA_SELECT:-}"; then
    return 0
  fi

  # Validate explicit BARRIER_PFP_SYNC override: larp.exe only recognizes "1".
  if [ -n "${USER_BARRIER_PFP_SYNC:-}" ]; then
    case "$USER_BARRIER_PFP_SYNC" in
      0|1) pfp_override="$USER_BARRIER_PFP_SYNC" ;;
      *)
        echo "warning: ignoring invalid BARRIER_PFP_SYNC='$USER_BARRIER_PFP_SYNC' (expected 0 or 1)" | tee -a "$log" >&2
        ;;
    esac
  fi

  # Respect explicit Vulkan driver selection (including set-but-empty overrides
  # and VK_LOADER_DRIVERS_SELECT filters that could exclude our managed ICD).
  if [ -n "${VK_DRIVER_FILES+x}" ] || [ -n "${VK_ICD_FILENAMES+x}" ] || [ -n "${VK_LOADER_DRIVERS_SELECT:-}" ]; then
    explicit_icd=1
  fi

  # Parse explicit RDNA2_MESA_FIX if provided.
  if [ -n "${RDNA2_MESA_FIX:-}" ]; then
    case "${RDNA2_MESA_FIX,,}" in
      rollback|patch|ignore) action="${RDNA2_MESA_FIX,,}" ;;
      *)
        echo "warning: ignoring unknown RDNA2_MESA_FIX='$RDNA2_MESA_FIX' (expected rollback, patch, or ignore)" | tee -a "$log" >&2
        ;;
    esac
  fi

  # Safe mode: ignore saved choices, ignore managed ICDs, never prompt — but
  # still auto-enable BARRIER_PFP_SYNC=1 on unpatched Mesa 26.3+ (the safe
  # launcher default on RDNA2, matching HEAP_FIRST_LANE).
  if [ "${SAFE_MODE:-0}" = 1 ]; then
    if larp_find_active_radv && larp_radv_inspect "$RADV_LIB_PATH"; then
      RDNA2_RADV_SUMMARY="safe-mode ($RADV_PFP_STATUS, $RADV_MESA_VERSION_STR)"
      if [ "$RADV_PFP_STATUS" = "unpatched" ]; then
        export LARP_BARRIER_PFP_SYNC=1
        RDNA2_BARRIER_PFP_AUTO=1
        echo "note: AMD RDNA2 on unpatched Mesa 26.3+ RADV ($RADV_MESA_VERSION_STR); safe mode keeps system ICD with BARRIER_PFP_SYNC=1." | tee -a "$log" >&2
      fi
    else
      RDNA2_RADV_SUMMARY="safe-mode (unknown)"
    fi
    return 0
  fi

  # Check an existing per-game managed RADV unless the user explicitly passed
  # VK_DRIVER_FILES / VK_ICD_FILENAMES / VK_LOADER_DRIVERS_SELECT or chose
  # RDNA2_MESA_FIX=ignore. If RDNA2_MESA_FIX=patch|rollback matches the already
  # installed managed_mode, reuse it instead of rebuilding on every launch!
  if [ "$explicit_icd" = 0 ] && [ "$action" != "ignore" ]; then
    if larp_radv_state_get managed_icd; then managed_icd="$REPLY"; fi
    if larp_radv_state_get managed_lib; then managed_lib="$REPLY"; fi
    if larp_radv_state_get managed_mode; then managed_mode="$REPLY"; fi
    if larp_radv_state_get managed_sha256; then managed_sha="$REPLY"; fi
    if larp_radv_state_get managed_version; then managed_ver="$REPLY"; fi
    if [ -n "$managed_icd" ] && [ -n "$managed_lib" ] && { [ -z "$action" ] || [ "$action" = "$managed_mode" ]; }; then
      if larp_radv_managed_valid "$managed_icd" "$managed_lib" "$managed_sha"; then
        MANAGED_RADV_ICD="$managed_icd"
        RDNA2_RADV_SUMMARY="managed (${managed_mode:-custom}, ${managed_ver:-unknown})"
        echo "[launcher] using managed per-game RADV for Wine ($RDNA2_RADV_SUMMARY): $managed_icd" >> "$log"
        return 0
      else
        echo "warning: managed per-game RADV at $managed_lib no longer passes validation (host library update?); falling back to system RADV." | tee -a "$log" >&2
      fi
    fi
  fi

  if ! larp_find_active_radv; then
    RDNA2_RADV_SUMMARY="unknown (no unique 64-bit RADV ICD resolved)"
    echo "[launcher] rdna2_radv=$RDNA2_RADV_SUMMARY" >> "$log"
    return 0
  fi
  if ! larp_radv_inspect "$RADV_LIB_PATH"; then
    RDNA2_RADV_SUMMARY="unknown ($RADV_LIB_PATH)"
    echo "[launcher] rdna2_radv=$RDNA2_RADV_SUMMARY" >> "$log"
    return 0
  fi

  if [ "$RADV_PFP_STATUS" = "patched" ]; then
    RDNA2_RADV_SUMMARY="ok ($RADV_MESA_VERSION_STR)"
    return 0
  fi

  # Active RADV is Mesa >= 26.3 without a verified patch marker.
  RDNA2_RADV_SUMMARY="unpatched ($RADV_MESA_VERSION_STR, sha256=${RADV_LIB_SHA256:0:12})"

  if larp_radv_state_has ack "$RADV_LIB_SHA256" || larp_radv_state_has noted "$RADV_LIB_SHA256"; then
    already_quiet=1
  fi

  # If no RDNA2_MESA_FIX override was given, offer the 3-choice prompt once per
  # driver binary SHA-256 on interactive terminals (never during F10 restarts,
  # never when BARRIER_PFP_SYNC=0|1 was explicitly set, and never when non-TTY).
  if [ -z "$action" ]; then
    if ! larp_radv_state_has ack "$RADV_LIB_SHA256" \
      && [ -z "$pfp_override" ] \
      && [ "${RDNA2_F10_RESTARTED:-${LARP_F10_RESTARTED:-0}}" != 1 ] \
      && [ -z "${LARP_RELAUNCHED_FROM:-}" ]; then
      if [ -t 0 ] && [ -t 2 ] && [ "${LARP_TEST_NON_TTY:-0}" != 1 ]; then
        cat >&2 <<EOF

AMD RDNA2 (RX 6000) detected on unpatched Mesa 26.3+ RADV ($RADV_MESA_VERSION_STR).
Mesa 26.3+ (commit ed9f7acc) can cause screen-wide corruption on RDNA2.
By default, BARRIER_PFP_SYNC=1 will be enabled for this launch as a barrier
workaround, or you can install a per-game RADV driver now (Wine-only, no root,
system Mesa untouched):
  1) Roll back to before 26.3 (build per-game RADV 26.2.6, or show rollback steps)
  2) Patch the driver (build per-game patched RADV with AC_BARRIER_PFP_SYNC_ME)
  3) Do nothing (keep system driver + BARRIER_PFP_SYNC=1; don't ask again for this build)
EOF
        printf 'Choice [1/2/3] (default 3 in 60s, no state saved on timeout): ' >&2
        reply=""
        if IFS= read -r -t 60 reply; then
          case "${reply,,}" in
            1|rollback)
              printf 'Build per-game Mesa 26.2.6 RADV now (~2-4 min, no root)? [y/N] ' >&2
              confirm=""
              if IFS= read -r -t 60 confirm && [[ "${confirm,,}" =~ ^(y|yes)$ ]]; then
                action="rollback"
              else
                if [ -x "${LARP_RADV_BUILDER:-$HERE/radv-build.sh}" ]; then
                  "${LARP_RADV_BUILDER:-$HERE/radv-build.sh}" rollback --instructions || true
                fi
              fi
              ;;
            2|patch)
              printf 'Build per-game patched Mesa %s RADV now (~2-4 min, no root)? [y/N] ' "$RADV_MESA_TRIPLE" >&2
              confirm=""
              if IFS= read -r -t 60 confirm && [[ "${confirm,,}" =~ ^(y|yes)$ ]]; then
                action="patch"
              fi
              ;;
            3|ignore|nothing)
              action="ignore"
              ;;
            *)
              echo "Continuing with system RADV and BARRIER_PFP_SYNC=1 for this launch." >&2
              ;;
          esac
        else
          echo "" >&2
          echo "No selection received; continuing with system RADV and BARRIER_PFP_SYNC=1 for this launch." >&2
        fi
      elif ! larp_radv_state_has noted "$RADV_LIB_SHA256"; then
        echo "note: AMD RDNA2 on unpatched Mesa 26.3+ RADV ($RADV_MESA_VERSION_STR): auto-enabling BARRIER_PFP_SYNC=1. For a full per-game RADV fix run './radv-build.sh patch' or './radv-build.sh rollback' (BARRIER_PFP_SYNC=0 disables the workaround; RDNA2_MESA_FIX=ignore silences this note)." | tee -a "$log" >&2
        larp_radv_state_add noted "$RADV_LIB_SHA256" || true
        already_quiet=1
      fi
    fi
  fi

  case "$action" in
    rollback)
      if [ "$explicit_icd" = 1 ]; then
        echo "note: explicit Vulkan ICD/driver filter is set; building per-game RADV 26.2.6 into $(larp_radv_state_dir) without overriding your explicit ICD." | tee -a "$log" >&2
        larp_radv_run_builder rollback "26.2.6" || true
        MANAGED_RADV_ICD=""
      elif larp_radv_run_builder rollback "26.2.6"; then
        echo "note: using newly built per-game RADV 26.2.6 for Wine: $MANAGED_RADV_ICD" | tee -a "$log" >&2
        return 0
      else
        echo "warning: per-game RADV 26.2.6 build did not complete; continuing with BARRIER_PFP_SYNC=1." | tee -a "$log" >&2
      fi
      ;;
    patch)
      local patch_ver="$RADV_MESA_TRIPLE"
      if [[ "$RADV_MESA_VERSION_STR" == *-devel* ]]; then
        patch_ver="26.3.1"
      fi
      if [ "$explicit_icd" = 1 ]; then
        echo "note: explicit Vulkan ICD/driver filter is set; building patched per-game RADV into $(larp_radv_state_dir) without overriding your explicit ICD." | tee -a "$log" >&2
        larp_radv_run_builder patch "$patch_ver" || true
        MANAGED_RADV_ICD=""
      elif larp_radv_run_builder patch "$patch_ver"; then
        echo "note: using newly built patched per-game RADV for Wine: $MANAGED_RADV_ICD" | tee -a "$log" >&2
        return 0
      else
        echo "warning: per-game patched RADV build did not complete; continuing with BARRIER_PFP_SYNC=1." | tee -a "$log" >&2
      fi
      ;;
    ignore)
      larp_radv_state_add ack "$RADV_LIB_SHA256" || true
      already_quiet=1
      ;;
  esac

  # Still on an unpatched Mesa 26.3+ RADV: auto-enable BARRIER_PFP_SYNC=1
  # unless the user explicitly opted out with BARRIER_PFP_SYNC=0.
  if [ -z "$pfp_override" ]; then
    export LARP_BARRIER_PFP_SYNC=1
    RDNA2_BARRIER_PFP_AUTO=1
    if [ "$already_quiet" = 0 ]; then
      echo "note: auto-enabled LARP_BARRIER_PFP_SYNC=1 for RDNA2 on $RADV_MESA_VERSION_STR (set BARRIER_PFP_SYNC=0 to disable)." | tee -a "$log" >&2
    fi
  fi
  return 0
}
