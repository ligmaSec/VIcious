#!/usr/bin/env bash
# Keep the registered host process alive while the isolated child runs.
set -u
preloads=()
read -r -a inherited_preloads <<< "${LD_PRELOAD//:/ }"
for library in "${inherited_preloads[@]}"; do
  case "${library##*/}" in libgamemodeauto.so*) ;; *) preloads+=("$library");; esac
done
if ((${#preloads[@]})); then
  LD_PRELOAD=$(IFS=:; printf '%s' "${preloads[*]}")
  export LD_PRELOAD
else
  unset LD_PRELOAD
fi
# Do not exec: this process owns the GameMode registration until exit.
"$@"
result=$?
exit "$result"
