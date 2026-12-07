#!/usr/bin/env bash
# gamescope's direct child (launch-linux.sh with gamescope=1): runs the game
# (handling in-session XLaunchNewGame relaunches inside the same gamescope
# window), publishes the final game exit code before teardown, and then ends
# what Wine left behind so gamescope can close its window.
#
# gamescope's reaper waits for every process the game started, not just the
# game, and Wine can leave one hung after the game has ended (a winedevice.exe
# blocked in its own critical section once the wineserver is gone). The window
# then stays open over nothing until the user kills it. Cleanup runs only when
# this script's live parent is verified to be gamescopereaper, walking its
# descendants outside this script's own subtree and using pidfds when available.
set -u

status_file=
relaunch_file=
relaunch_win_file=
prefix_count=0

while [ $# -gt 0 ]; do
  case "$1" in
    --status-file)
      [ $# -ge 2 ] || { echo "gamescope-session: --status-file requires a path" >&2; exit 2; }
      status_file=$2; shift 2 ;;
    --relaunch-file)
      [ $# -ge 2 ] || { echo "gamescope-session: --relaunch-file requires a path" >&2; exit 2; }
      relaunch_file=$2; shift 2 ;;
    --relaunch-win-file)
      [ $# -ge 2 ] || { echo "gamescope-session: --relaunch-win-file requires a path" >&2; exit 2; }
      relaunch_win_file=$2; shift 2 ;;
    --prefix-count)
      [ $# -ge 2 ] || { echo "gamescope-session: --prefix-count requires a count" >&2; exit 2; }
      prefix_count=$2; shift 2 ;;
    --)
      shift; break ;;
    *)
      break ;;
  esac
done

if [ $# -eq 0 ]; then
  echo "gamescope-session: missing command" >&2
  exit 2
fi

if [[ ! $prefix_count =~ ^[0-9]+$ ]]; then
  echo "gamescope-session: invalid --prefix-count: $prefix_count" >&2
  exit 2
fi

if [ "$prefix_count" -gt 0 ] && [ "$prefix_count" -le $# ]; then
  prefix=("${@:1:prefix_count}")
  game_args=("${@:prefix_count+1}")
else
  prefix=("$@")
  game_args=()
fi

# Optional test-only timing overrides (ms); keep them out of the child's env.
grace_ms=${GAMESCOPE_SESSION_GRACE_MS:-5000}
kill_ms=${GAMESCOPE_SESSION_KILL_MS:-3000}
[[ $grace_ms =~ ^[0-9]+$ ]] || grace_ms=5000
[[ $kill_ms =~ ^[0-9]+$ ]] || kill_ms=3000
unset GAMESCOPE_SESSION_GRACE_MS GAMESCOPE_SESSION_KILL_MS

# Parse (state, ppid, starttime) from /proc/<pid>/stat into STAT_STATE,
# STAT_PPID, STAT_START. Safe when comm contains spaces or parentheses.
read_proc_stat() {
  local raw rest
  local -a fields
  raw=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  rest=${raw##*) }
  [ "$rest" != "$raw" ] || return 1
  read -r -a fields <<< "$rest"
  [ "${#fields[@]}" -ge 20 ] || return 1
  STAT_STATE=${fields[0]}
  STAT_PPID=${fields[1]}
  STAT_START=${fields[19]}
}

# Verify at entry that our live parent (not Bash's cached $PPID) is
# gamescopereaper, and pin its start time so we never touch siblings under an
# older gamescope without a separate reaper or under an unrelated parent.
reaper=
reaper_start=
reaper_ok=0
if read_proc_stat "$$"; then
  reaper=$STAT_PPID
  if [[ $reaper =~ ^[0-9]+$ ]] && [ "$reaper" -gt 1 ]; then
    reaper_comm=$(cat "/proc/$reaper/comm" 2>/dev/null || true)
    if [ "$reaper_comm" = "gamescopereaper" ] && read_proc_stat "$reaper" && [ "$STAT_STATE" != Z ]; then
      reaper_start=$STAT_START
      reaper_ok=1
    fi
  fi
fi

# Run the game; on a clean exit (0) with a valid NUL-delimited relaunch record
# (cwd\0arg0\0arg1\0...) from XLaunchNewGame, consume it once and run the
# replacement directly in this same gamescope window.
result=0
relaunch_cwd=
unset LARP_RELAUNCH_ARGS_FILE LARP_RELAUNCH_CWD
while :; do
  if [ -n "$relaunch_file" ]; then
    rm -f "$relaunch_file"
  fi
  if [ -n "$relaunch_win_file" ] && [ -n "$relaunch_cwd" ]; then
    LARP_RELAUNCH_ARGS_FILE="$relaunch_win_file" LARP_RELAUNCH_CWD="$relaunch_cwd" "${prefix[@]}" "${game_args[@]}"
  elif [ -n "$relaunch_win_file" ]; then
    LARP_RELAUNCH_ARGS_FILE="$relaunch_win_file" "${prefix[@]}" "${game_args[@]}"
  elif [ -n "$relaunch_cwd" ]; then
    LARP_RELAUNCH_CWD="$relaunch_cwd" "${prefix[@]}" "${game_args[@]}"
  else
    "${prefix[@]}" "${game_args[@]}"
  fi
  result=$?
  relaunch_cwd=

  if [ "$result" -eq 0 ] && [ -n "$relaunch_file" ] && [ "$prefix_count" -gt 0 ] && [ -f "$relaunch_file" ]; then
    record=()
    relaunch_ok=1
    item=
    while IFS= read -r -d '' item; do
      record+=("$item")
    done < "$relaunch_file"
    # Reject a record with trailing bytes not terminated by NUL.
    if [ -n "${item-}" ]; then
      relaunch_ok=0
    fi
    rm -f "$relaunch_file"
    if [ "$relaunch_ok" = 1 ] && [ "${#record[@]}" -ge 2 ]; then
      relaunch_cwd=${record[0]}
      game_args=("${record[@]:1}")
      continue
    fi
  elif [ -n "$relaunch_file" ]; then
    rm -f "$relaunch_file"
  fi
  break
done

# Publish the final game exit code atomically before leftover cleanup so
# launch-linux.sh gets it even though gamescope/gamescopereaper exits 0.
if [ -n "$status_file" ]; then
  status_tmp="${status_file}.tmp.$$"
  if printf '%s\n' "$result" > "$status_tmp" 2>/dev/null; then
    mv -f "$status_tmp" "$status_file" 2>/dev/null || rm -f "$status_tmp"
  fi
fi

[ "$reaper_ok" = 1 ] || exit "$result"

# Prefer Python's pidfd_open + pidfd_send_signal for race-free PID-reuse safety
# when signaling leftovers in gamescopereaper's descendant tree.
if command -v python3 >/dev/null 2>&1; then
  python3 - "$$" "$reaper" "$reaper_start" "$grace_ms" "$kill_ms" <<'PY'
import errno
import os
import signal
import sys
import time

session_pid = int(sys.argv[1])
reaper_pid = int(sys.argv[2])
reaper_start = int(sys.argv[3])
grace_s = int(sys.argv[4]) / 1000.0
kill_s = int(sys.argv[5]) / 1000.0

if not (hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal")):
    sys.exit(99)

# Probe pidfd syscalls up front so ENOSYS/EPERM (older kernel or seccomp)
# triggers the shell fallback instead of silently skipping cleanup.
try:
    probe_fd = os.pidfd_open(os.getpid(), 0)
    try:
        signal.pidfd_send_signal(probe_fd, 0)
    finally:
        os.close(probe_fd)
except OSError as exc:
    if exc.errno in (errno.ENOSYS, errno.EPERM):
        sys.exit(99)

def read_stat(pid):
    try:
        with open(f"/proc/{pid}/stat", "r", encoding="utf-8", errors="replace") as f:
            raw = f.read()
    except OSError:
        return None
    idx = raw.rfind(") ")
    if idx < 0:
        return None
    fields = raw[idx + 2:].split()
    if len(fields) < 20:
        return None
    try:
        return fields[0], int(fields[1]), int(fields[19])
    except ValueError:
        return None

def read_comm(pid):
    try:
        with open(f"/proc/{pid}/comm", "r", encoding="utf-8", errors="replace") as f:
            name = f.read().strip()
            return name or None
    except OSError:
        return None

def reaper_valid():
    s = read_stat(session_pid)
    if s is None or s[1] != reaper_pid:
        return False
    r = read_stat(reaper_pid)
    if r is None or r[0] == "Z" or r[2] != reaper_start:
        return False
    return read_comm(reaper_pid) == "gamescopereaper"

def snapshot_descendants():
    if not reaper_valid():
        return None
    children = {}
    info = {}
    try:
        entries = os.listdir("/proc")
    except OSError:
        return None
    for name in entries:
        if not name.isdigit():
            continue
        pid = int(name)
        st = read_stat(pid)
        if st is None:
            continue
        info[pid] = st
        children.setdefault(st[1], []).append(pid)
    found = []
    stack = list(children.get(reaper_pid, ()))
    seen = {reaper_pid, session_pid}
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        seen.add(pid)
        st = info.get(pid)
        if st is None:
            continue
        if st[0] != "Z":
            found.append((pid, st[2]))
        stack.extend(children.get(pid, ()))
    found.sort()
    return found

def in_reaper_tree(pid):
    cur = pid
    seen = set()
    for _ in range(128):
        if cur == session_pid or cur <= 1 or cur in seen:
            return False
        seen.add(cur)
        st = read_stat(cur)
        if st is None:
            return False
        parent = st[1]
        if parent == reaper_pid:
            return True
        cur = parent
    return False

def open_verified_targets(candidates):
    verified = []
    for pid, expected_start in candidates:
        try:
            fd = os.pidfd_open(pid, 0)
        except OSError as exc:
            if exc.errno == errno.ENOSYS:
                close_all(verified)
                sys.exit(99)
            continue
        ok = False
        try:
            if reaper_valid():
                st = read_stat(pid)
                if st is not None and st[0] != "Z" and st[2] == expected_start and in_reaper_tree(pid):
                    label = read_comm(pid) or str(pid)
                    verified.append((fd, pid, label))
                    ok = True
        finally:
            if not ok:
                try:
                    os.close(fd)
                except OSError:
                    pass
    return verified

def close_all(targets):
    for fd, _, _ in targets:
        try:
            os.close(fd)
        except OSError:
            pass

def wait_for_clear(timeout_s):
    deadline = time.monotonic() + timeout_s
    while True:
        left = snapshot_descendants()
        if left is None or not left:
            return left
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return left
        time.sleep(min(0.1, remaining))

def send_verified(sig, targets):
    for fd, _, _ in targets:
        try:
            signal.pidfd_send_signal(fd, sig)
        except OSError as exc:
            if exc.errno == errno.ENOSYS:
                raise

# Give wineserver and Wine helpers a grace window to exit on their own.
left = wait_for_clear(grace_s)
if not left:
    sys.exit(0)

# If a candidate forked and exited between snapshot and pidfd_open, rescan so
# the adopted child cannot escape cleanup.
targets = []
for _ in range(5):
    targets = open_verified_targets(left)
    if targets:
        break
    left = snapshot_descendants()
    if not left:
        sys.exit(0)
if not targets:
    sys.exit(0)

try:
    names = " ".join(label for _, _, label in targets)
    sys.stderr.write(f"gamescope-session: ending what Wine left running: {names}\n")
    sys.stderr.flush()
    send_verified(signal.SIGTERM, targets)
except OSError:
    close_all(targets)
    sys.exit(99)
finally:
    close_all(targets)

# Rescan during and after the TERM window to catch reparented grandchildren,
# then run bounded KILL passes so late-forking helpers cannot survive.
left = wait_for_clear(kill_s)
if not left:
    sys.exit(0)

for _ in range(5):
    targets = open_verified_targets(left)
    if targets:
        try:
            send_verified(signal.SIGKILL, targets)
        except OSError:
            close_all(targets)
            sys.exit(99)
        finally:
            close_all(targets)
        time.sleep(0.05)
    left = snapshot_descendants()
    if not left:
        break
PY
  py_rc=$?
  [ "$py_rc" -ne 99 ] && exit "$result"
fi

# Fallback when python3 or pidfd syscalls are unavailable: verify live reaper
# and per-target start time and ancestry before signaling.
reaper_valid_sh() {
  read_proc_stat "$$" || return 1
  [ "$STAT_PPID" = "$reaper" ] || return 1
  [ "$(cat "/proc/$reaper/comm" 2>/dev/null || true)" = "gamescopereaper" ] || return 1
  read_proc_stat "$reaper" || return 1
  [ "$STAT_STATE" != Z ] && [ "$STAT_START" = "$reaper_start" ]
}

descendants_sh() {
  reaper_valid_sh || return 1
  local pid dir
  local -A ppid_of=() state_of=() start_of=()
  local -a children_queue=("$reaper") found=()
  for dir in /proc/[0-9]*; do
    pid=${dir#/proc/}
    read_proc_stat "$pid" || continue
    ppid_of[$pid]=$STAT_PPID
    state_of[$pid]=$STAT_STATE
    start_of[$pid]=$STAT_START
  done
  local -A visited=([$reaper]=1 [$$]=1)
  local i=0 cur
  while [ "$i" -lt "${#children_queue[@]}" ]; do
    cur=${children_queue[$i]}
    i=$((i + 1))
    for pid in "${!ppid_of[@]}"; do
      [ "${ppid_of[$pid]}" = "$cur" ] || continue
      [ -z "${visited[$pid]:-}" ] || continue
      visited[$pid]=1
      children_queue+=("$pid")
      [ "${state_of[$pid]}" = Z ] || found+=("$pid:${start_of[$pid]}")
    done
  done
  if [ "${#found[@]}" -gt 0 ]; then
    printf '%s\n' "${found[@]}"
  fi
}

in_reaper_tree_sh() {
  local cur=$1 steps=0
  while [ "$steps" -lt 128 ]; do
    [ "$cur" != "$$" ] && [ "$cur" -gt 1 ] || return 1
    read_proc_stat "$cur" || return 1
    [ "$STAT_PPID" = "$reaper" ] && return 0
    cur=$STAT_PPID
    steps=$((steps + 1))
  done
  return 1
}

wait_clear_sh() {
  local steps=$(( ($1 + 99) / 100 ))
  local i=0 out
  while :; do
    out=$(descendants_sh) || return 1
    [ -n "$out" ] || { REPLY=; return 0; }
    if [ "$i" -ge "$steps" ]; then
      REPLY=$out
      return 0
    fi
    sleep 0.1
    i=$((i + 1))
  done
}

signal_verified_sh() {
  local sig=$1 log_it=$2 entry pid expected comm
  local -a ready_pids=() ready_names=()
  while IFS= read -r entry; do
    [ -n "$entry" ] || continue
    pid=${entry%%:*}
    expected=${entry#*:}
    reaper_valid_sh || return 0
    read_proc_stat "$pid" || continue
    [ "$STAT_STATE" != Z ] && [ "$STAT_START" = "$expected" ] || continue
    in_reaper_tree_sh "$pid" || continue
    comm=$(cat "/proc/$pid/comm" 2>/dev/null || true)
    ready_pids+=("$pid:$expected")
    ready_names+=("${comm:-$pid}")
  done <<< "$3"
  [ "${#ready_pids[@]}" -gt 0 ] || return 0
  if [ "$log_it" = 1 ]; then
    echo "gamescope-session: ending what Wine left running: ${ready_names[*]}" >&2
  fi
  for entry in "${ready_pids[@]}"; do
    pid=${entry%%:*}
    expected=${entry#*:}
    reaper_valid_sh || return 0
    read_proc_stat "$pid" || continue
    [ "$STAT_STATE" != Z ] && [ "$STAT_START" = "$expected" ] && in_reaper_tree_sh "$pid" || continue
    kill "-$sig" "$pid" 2>/dev/null || true
  done
}

REPLY=
if wait_clear_sh "$grace_ms" && [ -n "$REPLY" ]; then
  signal_verified_sh TERM 1 "$REPLY"
  if wait_clear_sh "$kill_ms" && [ -n "$REPLY" ]; then
    for _ in 1 2 3 4 5; do
      signal_verified_sh KILL 0 "$REPLY"
      sleep 0.05
      REPLY=$(descendants_sh) || break
      [ -n "$REPLY" ] || break
    done
  fi
fi

exit "$result"
