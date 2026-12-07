#!/usr/bin/env bash
# gamescope's direct child (launch-linux.sh with gamescope=1): runs the game,
# then ends what Wine left behind so gamescope can close its window.
#
# gamescope's reaper waits for every process the game started, not just the
# game, and Wine can leave one hung after the game has ended (a winedevice.exe
# blocked in its own critical section once the wineserver is gone). The window
# then stays open over nothing until the user kills it. Orphans are re-parented
# to the reaper, so they are the reaper's children other than this script.
set -u
"$@"
result=$?
reaper=$PPID
leftovers() {
  local pid stat
  for pid in $(pgrep -P "$reaper" 2>/dev/null); do
    [ "$pid" != "$$" ] || continue
    # An ended one the reaper has not collected yet is not left running.
    stat=$(cat "/proc/$pid/stat" 2>/dev/null) || continue
    # The state follows the name in parentheses, which may hold spaces.
    stat=${stat##*) }
    [ "${stat%% *}" = Z ] || printf '%s\n' "$pid"
  done
}
# A wineserver that outlives the game saves the registry as it goes: give
# everything a few seconds to end on its own first.
for _ in $(seq 50); do
  [ -n "$(leftovers)" ] || exit "$result"
  sleep 0.1
done
pids=$(leftovers)
echo "gamescope-session: ending what Wine left running: $(ps -o comm= -p "${pids//$'\n'/,}" 2>/dev/null | paste -sd ' ')" >&2
# shellcheck disable=SC2086 # One PID a word.
kill -TERM $pids 2>/dev/null
for _ in $(seq 30); do
  [ -n "$(leftovers)" ] || exit "$result"
  sleep 0.1
done
pids=$(leftovers)
# shellcheck disable=SC2086
[ -z "$pids" ] || kill -KILL $pids 2>/dev/null
exit "$result"
