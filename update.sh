#!/usr/bin/env bash
# Updates this checkout to the newest published larp and builds it.
# Without arguments it shows a menu, and opens a terminal for it when started from a file manager.

usage="usage: ./update.sh [--yes | --check | --no-build | --rebuild]
  --yes       update and build without the menu
  --check     only report whether an update is waiting (exit 10 if one is)
  --no-build  update without building
  --rebuild   update and build even if larp.exe is already current"

# Everything runs inside main so a pull that replaces this file cannot affect the running script.
main() {
  set -euo pipefail
  cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

  local rid="${LARP_UPDATE_RID:-z2tadPKSM3uTodtWFW6Fxwco7aksS}"
  local nid="${LARP_UPDATE_NID:-z6Mktgk3MTN39VLnQLE9cNy8kUji8gfwe364xPKrG63n8xRD}"
  local url="${LARP_UPDATE_URL:-https://iris.radicle.network/$rid.git}"

  local check=0 build=1 rebuild=0
  for arg in "$@"; do
    case "$arg" in
      --yes) ;;
      --check) check=1 ;;
      --no-build) build=0 ;;
      --rebuild) rebuild=1 ;;
      -h|--help) echo "$usage"; return 0 ;;
      *) echo "$usage" >&2; return 1 ;;
    esac
  done

  local branch
  if ! branch="$(git symbolic-ref --quiet --short HEAD)"; then
    echo "error: no branch is checked out; run: git switch main" >&2
    return 1
  fi

  local source=""
  if command -v rad >/dev/null; then
    echo "Checking Radicle..."
    if rad sync --fetch --replicas 1 --timeout 60sec "rad:$rid" >/dev/null 2>&1 &&
       { git fetch -q --no-tags "rad://$rid" "refs/heads/$branch" 2>/dev/null ||
         git fetch -q --no-tags "rad://$rid/$nid" "refs/heads/$branch" 2>/dev/null; }; then
      source="Radicle"
    fi
  fi
  if [ -z "$source" ]; then
    echo "Checking $url..."
    if git fetch -q --no-tags "$url" "refs/heads/$branch" 2>/dev/null ||
       git fetch -q --no-tags "$url" "refs/namespaces/$nid/refs/heads/$branch"; then
      source="git"
    else
      echo "error: could not fetch $branch from Radicle or $url" >&2
      return 1
    fi
  fi

  local old new
  old="$(git rev-parse HEAD)"
  new="$(git rev-parse FETCH_HEAD)"

  if git merge-base --is-ancestor "$new" "$old"; then
    echo "Up to date ($branch at ${old:0:7}, checked on $source)."
  elif ! git merge-base --is-ancestor "$old" "$new"; then
    echo "error: local $branch has diverged from the published ${new:0:7}; rebase it by hand" >&2
    return 1
  else
    echo "Update on $source: ${old:0:7} -> ${new:0:7}"
    git --no-pager log -n 20 --format='  %h %s' "$old..$new"
    [ "$check" = 0 ] || return 10

    if ! git merge --ff-only --no-overwrite-ignore -q "$new"; then
      echo "error: update not applied; move aside the files listed above and run it again" >&2
      return 1
    fi
    if [ "$(git rev-parse HEAD)" != "$new" ]; then
      echo "error: $branch is not at ${new:0:7} after the update" >&2
      return 1
    fi
    local changed=()
    mapfile -d '' changed < <(git diff -z --name-only "$old" "$new")
    if [ "${#changed[@]}" -gt 0 ] && ! git --literal-pathspecs diff --quiet "$new" -- "${changed[@]}"; then
      echo "error: updated files on disk do not match ${new:0:7}" >&2
      return 1
    fi
    echo "Updated $branch to ${new:0:7}."
  fi
  if [ "$check" = 1 ] || [ "$build" = 0 ]; then
    return 0
  fi

  local exe="${CARGO_TARGET_DIR:-target}/x86_64-pc-windows-msvc/${PROFILE:-release}/larp.exe" deploy=()
  if [ -f bin/larp.exe ]; then
    exe=bin/larp.exe
    deploy=(--deploy bin)
  fi
  local head stamp
  head="$(git rev-parse HEAD)"
  stamp="larp-build-stamp:$head"
  if [ "$rebuild" = 0 ] && LC_ALL=C grep -aqF "$stamp" "$exe" 2>/dev/null; then
    echo "$exe is already a build of ${head:0:7}."
    return 0
  fi

  ./build.sh "${deploy[@]}"
  if ! LC_ALL=C grep -aqF "$stamp" "$exe"; then
    echo "error: $exe is not a build of ${head:0:7}" >&2
    return 1
  fi
  echo "Built ${head:0:7}: $exe"
}

menu() {
  local options=("Update and build" "Check for updates" "Update without building" "Rebuild" "Quit")
  local selected=0 key i
  echo "Choose with the arrow keys and Enter (q quits):" >&2
  while true; do
    for i in "${!options[@]}"; do
      if [ "$i" = "$selected" ]; then
        printf '\e[7m> %s\e[0m\n' "${options[i]}" >&2
      else
        printf '  %s\n' "${options[i]}" >&2
      fi
    done
    IFS= read -rsn1 key || key=q
    if [ "$key" = $'\e' ]; then
      IFS= read -rsn2 -t 0.1 key || key=q
    fi
    case "$key" in
      '[A'|OA) [ "$selected" = 0 ] || selected=$((selected - 1)) ;;
      '[B'|OB) [ "$selected" = $((${#options[@]} - 1)) ] || selected=$((selected + 1)) ;;
      '') break ;;
      q) selected=$((${#options[@]} - 1)); break ;;
    esac
    printf '\e[%dA' "${#options[@]}" >&2
  done
  echo "$selected"
}

if [ $# -eq 0 ] && [ ! -t 0 ] && [ ! -t 1 ] && [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then
  for term in "xdg-terminal-exec" "konsole -e" "gnome-terminal --" "ptyxis --" "kgx -e" "xfce4-terminal -x" \
              "ghostty -e" "kitty" "alacritty -e" "foot" "xterm -e"; do
    read -ra cmd <<< "$term"
    if command -v "${cmd[0]}" >/dev/null; then
      exec "${cmd[@]}" "$(realpath "$0")"
    fi
  done
  echo "error: no terminal program found; run ./update.sh from a terminal" >&2
  exit 1
fi

if [ $# -gt 0 ] || [ ! -t 0 ]; then
  main "$@"
else
  case "$(menu)" in
    0) (main) ;;
    1) (main --check) ;;
    2) (main --no-build) ;;
    3) (main --rebuild) ;;
    *) exit 0 ;;
  esac
  status=$?
  read -rp "Press Enter to close. "
  exit "$status"
fi
