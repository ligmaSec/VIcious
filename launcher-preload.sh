#!/usr/bin/env bash
# Remove Steam's mixed-architecture overlay preload from this game's children.
# Preserve unrelated libraries, including GameMode and MangoHud preloads.
larp_strip_steam_overlay() {
  local library removed=0
  local -a inherited=() kept=()
  [[ -n ${LD_PRELOAD:-} ]] || return 0
  read -r -a inherited <<< "${LD_PRELOAD//:/ }"
  for library in "${inherited[@]}"; do
    case "${library##*/}" in
      gameoverlayrenderer.so|gameoverlayrenderer64.so) removed=1 ;;
      *) kept+=("$library") ;;
    esac
  done
  (( removed )) || return 0
  if ((${#kept[@]})); then
    LD_PRELOAD=$(IFS=:; printf '%s' "${kept[*]}")
    export LD_PRELOAD
  else
    unset LD_PRELOAD
  fi
  printf '%s\n' '[launcher] Steam Overlay preload disabled for this run (other preloads preserved).' >&2
}
