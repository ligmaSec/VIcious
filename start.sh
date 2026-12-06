#!/usr/bin/env bash
# Clean inherited preloads before spawning external setup commands.
case "${BASH_SOURCE[0]}" in
  */*) PRELOAD_HELPER_DIR=${BASH_SOURCE[0]%/*} ;;
  *) PRELOAD_HELPER_DIR=. ;;
esac
source "$PRELOAD_HELPER_DIR/launcher-preload.sh"
larp_strip_steam_overlay
unset PRELOAD_HELPER_DIR

set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
exec "$root/launch-linux.sh" "$@"
