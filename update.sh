#!/usr/bin/env bash
# Updates this checkout to the newest published larp and builds it, switches it to a test branch,
# or packs the logs of the last play session for a bug report.
# Without arguments it shows a menu, and opens a terminal for it when started from a file manager.

usage="Updates this checkout to the newest published larp and builds it, switches it to a test branch,
or packs logs for a bug report.

Usage:
  ./update.sh                    show a menu
  ./update.sh ACTION [OPTION]    do one thing without the menu

Actions:
  --yes              update and build
  --check            only report whether an update is waiting (exit 10 if one is)
  --no-build         update without building
  --rebuild          update and build even if larp.exe is already current
  --list-branches    list the branches you can switch to, with what each is for
  --switch           choose a branch to switch to from a list
  --switch BRANCH    switch to BRANCH (main, or a published test branch), update it and
                     build it; --no-build and --rebuild go with it
  --pack-logs        pack the logs of the last play session, crash reports and a system summary
                     for a bug report, with your user name, host name and other identifiers replaced

Options of --pack-logs:
  --sessions N       include the last N play sessions (default 1)
  --dir DIR          the folder the game was started from, holding logs/, data/ and options.ini
                     (default: this folder)
  --out DIR          where to write the report (default: DIR/logs)

Examples:
  ./update.sh --yes                       update and build the checked-out branch
  ./update.sh --switch main               switch back to the released version
  ./update.sh --pack-logs --sessions 2    pack the last two play sessions"

# ----------------------------------- Branch list -----------------------------------
# The branches testers can switch to with ./update.sh --switch. update.sh reads this list from
# the update.sh of the freshly fetched main, never from the copy that runs, so edit it on main
# whenever a branch is created, updated, merged or retired. One branch per line, fields
# separated by |:
#   name | status | issue | what it is for, in plain words (for a retired branch: where its work went)
# status is one of:
#   stable       main only
#   active       a published test branch that can be switched to
#   retired      no longer tested; switching is refused and the description says where the work went
#   unpublished  announced but not published yet; switching is refused
# issue is a Radicle issue id, or empty. The description may hold | characters. Start it with
# [AMD], [NVIDIA] or [Intel] when the branch is for that maker's cards only: the list then shows
# that as a coloured label (an update.sh from before the labels shows the tag as written). Lines starting
# with # are comments. A line without a name and a |, or with another status, is left out with
# a warning naming its line. Keep the two BRANCH_LIST lines as they are.
: <<'BRANCH_LIST'
main | stable | | The released version of VIcious. Play this unless a maintainer asked you to test a branch.
BRANCH_LIST
# Optional test branch that the menu switches to in one step from main (empty when none is active).
# Anywhere else, that row of the menu goes back to main.
quick_branch=""
# --------------------------------- End of branch list ---------------------------------

# -------------------------------------- Look --------------------------------------
# Colour, symbols, the spinner and the arrow-key lists are for a terminal only. Output that goes
# to a pipe or a file, and TERM=dumb, get plain lines, so scripts and logs read it as text.
# NO_COLOR takes the colour away and keeps the rest.
ui_live=0 ui_keys=0 ui_cols=80 ui_rows=24 text_width=96 busy_pid="" cursor_hidden=0 pack_work="" menu_mode=0
pick_title="" pick_foot="" pick_typed=0 tty_saved=""
# The exit status that takes the menu back to its list: the branch list was left without a choice.
menu_again=113
bold="" dim="" off="" red="" green="" blue="" magenta="" cyan="" yellow=""
sym_ok="" sym_head="" sym_point=">" sym_arrow="->" sym_dots="..." sym_sep="-" sym_keys="Up/Down" spin='|/-\'

ui_setup() {
  if ! [ -t 1 ] || ! [ -t 2 ] || [ "${TERM:-dumb}" = dumb ]; then
    return 0
  fi
  ui_live=1
  [ ! -t 0 ] || ui_keys=1
  ui_size
  # Only the eight basic colours, which every theme, light or dark, keeps readable.
  if [ -z "${NO_COLOR:-}" ]; then
    bold=$'\e[1m' dim=$'\e[2m' off=$'\e[0m' red=$'\e[31m' green=$'\e[32m' yellow=$'\e[33m'
    blue=$'\e[34m' magenta=$'\e[35m' cyan=$'\e[36m'
  fi
  sym_head="==> "
  case "${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
    *[Uu][Tt][Ff]8*|*[Uu][Tt][Ff]-8*)
      # The kernel's own console has no font for these.
      if [ "$TERM" != linux ]; then
        sym_ok="✓ " sym_head="▸ " sym_point="▸" sym_arrow="→" sym_dots="…" sym_sep="·" sym_keys="↑↓"
        spin="⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
      fi
      ;;
  esac
}

# Measures the terminal. A terminal that does not say, or says 0 by 0, counts as 24 by 80.
ui_size() {
  local size rows="" cols=""
  size="$(stty size <&2 2>/dev/null)" || size=""
  read -r rows cols <<< "$size" || true
  case "$rows" in ''|*[!0-9]*) rows=0 ;; esac
  case "$cols" in ''|*[!0-9]*) cols=0 ;; esac
  if [ "$rows" -gt 0 ] && [ "$cols" -gt 0 ]; then
    ui_rows=$((10#$rows)) ui_cols=$((10#$cols))
  fi
  # Long text is easier to read in a column than across a wide window.
  text_width=$((ui_cols > 97 ? 96 : ui_cols - 1))
  [ "$text_width" -ge 20 ] || text_width=20
}

# Runs when the script, or the part of it the menu started, ends, however it ends.
cleanup() {
  # With the terminal gone a line here can fail to print; the rest still has to run.
  set +e
  busy_end
  tty_restore
  [ "$cursor_hidden" = 0 ] || printf '\e[?25h' >&2
  [ -z "$pack_work" ] || rm -rf -- "$pack_work"
}

# Puts the terminal back as pick found it.
tty_restore() {
  [ -z "$tty_saved" ] || stty "$tty_saved" 2>/dev/null || true
  tty_saved=""
}

# error:, warning: and note: lines, with the label coloured.
err() {
  busy_end
  printf '%s\n' "${bold}${red}error:${off} $*" >&2
}
warn() {
  busy_end
  printf '%s\n' "${bold}${yellow}warning:${off} $*" >&2
}
note() {
  busy_end
  hang "${bold}${cyan}note:${off} " 6 "$*"
}
# A result: $1 after a green tick, then $2 (where it was checked, how long it took) dim.
ok() {
  busy_end
  printf '%s\n' "${bold}${green}${sym_ok}${off}${bold}$1${off}${2:+ ${dim}$2${off}}"
}
# A line that leads into what follows: $1 bold, then $2 dim.
headline() {
  busy_end
  printf '%s\n' "${bold}$1${off}${2:+ ${dim}$2${off}}"
}
# The heading of a step.
step() {
  busy_end
  printf '\n%s\n' "${bold}${cyan}${sym_head}${off}${bold}$1${off}"
}
# A line that belongs to the one above it.
info() {
  busy_end
  hang "  " 2 "$*" "$dim"
}
# A command to run: $1 says what for, $2 is the command and $3 a remark on it.
tip() {
  printf '  %s %s%s\n' "$1" "${bold}$2${off}" "${3:+ ${dim}$3${off}}"
}

# Splits the text $2 at its spaces into lines of at most $1 characters, into the array wrapped.
wrap() {
  local width="$1" word line="" words=()
  wrapped=()
  read -ra words <<< "$2" || true
  for word in "${words[@]}"; do
    if [ -z "$line" ]; then
      line="$word"
    elif [ $((${#line} + 1 + ${#word})) -le "$width" ]; then
      line+=" $word"
    else
      wrapped+=("$line")
      line="$word"
    fi
  done
  [ -z "$line" ] || wrapped+=("$line")
}

# Prints the text $3 after the label $1, which takes $2 columns with the space that ends it. On a
# terminal the text is wrapped at its spaces, and the lines after the first start under the first.
# $4 is a colour for the text.
hang() {
  local label="$1" pad line
  printf -v pad '%*s' "$2" ''
  if [ "$ui_live" = 1 ]; then
    wrap $((text_width - $2)) "$3"
  else
    wrapped=("$3")
  fi
  for line in "${wrapped[@]}"; do
    printf '%s%s\n' "$label" "${4:-}$line${4:+$off}"
    label="$pad"
  done
}

# Prints the text $2 indented by $1 spaces, wrapped on a terminal.
prose() {
  local pad
  printf -v pad '%*s' "$1" ''
  hang "$pad" "$1" "$2"
}

# Says that something slow has started. On a terminal it is a line with a spinner and the
# seconds so far, which busy_end takes away again; elsewhere an ordinary line.
busy() {
  busy_end
  if [ "$ui_live" != 1 ] || [ "$ui_cols" -lt 20 ]; then
    printf '%s\n' "$1..."
    return 0
  fi
  # A line that wrapped could not be taken away again.
  local owner="$BASHPID" text="${1:0:$((ui_cols - 10))}"
  (
    i=0 start=$SECONDS took=""
    # Ctrl-C does not reach a background job of a script, so this ends itself once the script is gone.
    while kill -0 "$owner" 2>/dev/null; do
      [ $((SECONDS - start)) -lt 3 ] || took=" ${dim}$((SECONDS - start))s${off}"
      printf '\r\e[K%s %s%s' "${cyan}${spin:i % ${#spin}:1}${off}" "$text" "$took" >&2
      i=$((i + 1))
      sleep 0.1
    done
  ) &
  busy_pid=$!
}

busy_end() {
  [ -n "$busy_pid" ] || return 0
  kill "$busy_pid" 2>/dev/null || true
  wait "$busy_pid" 2>/dev/null || true
  busy_pid=""
  printf '\r\e[K' >&2
}

# Reads one key press into key: up, down, enter, back (q or Esc) or other.
read_key() {
  local c seq="" wait=0.05
  # Over a slow connection the rest of an arrow key can trail behind its first byte.
  [ -z "${SSH_CONNECTION:-}" ] || wait=0.3
  key=other
  if ! IFS= read -rsn1 c; then
    key=back
    return 0
  fi
  case "$c" in
    '') key=enter ;;
    q|Q) key=back ;;
    k|K) key=up ;;
    j|J) key=down ;;
    $'\e')
      if ! IFS= read -rsn1 -t "$wait" c; then
        key=back
      elif [ "$c" = '[' ] || [ "$c" = O ]; then
        # Read to the letter or ~ that ends the sequence, so no key leaves bytes behind.
        while IFS= read -rsn1 -t "$wait" c; do
          seq+="$c"
          case "$c" in [A-Za-z~]) break ;; esac
        done
        case "$seq" in A) key=up ;; B) key=down ;; esac
      fi
      ;;
  esac
}

# Shows pick_label as a list to choose from with the arrow keys, under the heading pick_title
# when it is set. Beside each label goes its pick_note (pick_plain is the same text without
# colour, for measuring), under the list the description in pick_desc of the row the pointer is
# on, when there are descriptions, and last the remark pick_foot. $1 is the row to start on, $2
# the word for what Enter does and $3 the word for what q does. Sets picked to the chosen row,
# or to -1 when the user left, and pick_typed to 0. Returns 1, with nothing drawn, when the keys
# cannot be read or the list does not fit the terminal.
pick() {
  local sel="$1" n="${#pick_label[@]}" i line key out pad drawn=0 wide=0 notes=0 tall=0 long=0 extra=2
  local keys="$sym_keys move $sym_sep Enter $2 $sym_sep q $3"
  picked=-1
  [ "$ui_keys" = 1 ] && [ "$n" -gt 0 ] || return 1
  # The window may have changed size since the script started.
  ui_size
  for i in "${!pick_label[@]}"; do
    [ "${#pick_label[i]}" -le "$wide" ] || wide="${#pick_label[i]}"
    [ "${#pick_plain[i]}" -le "$notes" ] || notes="${#pick_plain[i]}"
    wrap $((text_width - 4)) "${pick_desc[i]:-}"
    [ "${#wrapped[@]}" -le "$tall" ] || tall="${#wrapped[@]}"
    # A word longer than the line is not split.
    for line in "${wrapped[@]}"; do
      [ "${#line}" -le "$long" ] || long="${#line}"
    done
  done
  # The description area keeps the height of the longest one, so the list does not jump, and
  # has an empty line above it.
  [ "$tall" = 0 ] || tall=$((tall + 1))
  # Lines beside the rows and the descriptions: the key line and the empty one above it, the
  # heading and the empty line under it, and the remark.
  [ -z "$pick_title" ] || extra=$((extra + 2))
  [ -z "$pick_foot" ] || extra=$((extra + 1))
  # Moving the cursor back up only works while no line wraps and nothing scrolls away.
  for i in $((4 + wide + 3 + notes)) $((4 + long)) "${#pick_title}" $((${#keys} + 2)) $((${#pick_foot} + 2)); do
    [ "$i" -lt "$ui_cols" ] || return 1
  done
  [ $((n + tall + extra + 1)) -lt "$ui_rows" ] || return 1
  pick_typed=0
  # A key pressed between two reads would otherwise be echoed into the list and shift it.
  tty_saved="$(stty -g 2>/dev/null)" || tty_saved=""
  [ -z "$tty_saved" ] || stty -echo -icanon 2>/dev/null || true
  cursor_hidden=1
  printf '\e[?25l' >&2
  while true; do
    out=""
    [ -z "$pick_title" ] || out+="${bold}${pick_title}${off}"$'\e[K\n\e[K\n'
    for i in "${!pick_label[@]}"; do
      printf -v pad '%*s' $((wide - ${#pick_label[i]})) ''
      if [ "$i" = "$sel" ]; then
        out+="  ${bold}${cyan}${sym_point}${off} ${bold}${pick_label[i]}${off}"
      else
        out+="    ${pick_label[i]}"
      fi
      out+="$pad   ${pick_note[i]}"$'\e[K\n'
    done
    if [ "$tall" -gt 0 ]; then
      wrap $((text_width - 4)) "${pick_desc[sel]:-}"
      out+=$'\e[K\n'
      for ((i = 0; i < tall - 1; i++)); do
        out+="    ${wrapped[i]:-}"$'\e[K\n'
      done
    fi
    out+=$'\e[K\n'"  ${dim}${keys}${off}"$'\e[K\n'
    [ -z "$pick_foot" ] || out+="  ${dim}${pick_foot}${off}"$'\e[K\n'
    [ "$drawn" = 0 ] || printf '\e[%dA' "$drawn" >&2
    printf '%s' "$out" >&2
    drawn=$((n + tall + extra))
    read_key
    case "$key" in
      up) [ "$sel" = 0 ] || sel=$((sel - 1)) ;;
      down) [ "$sel" = $((n - 1)) ] || sel=$((sel + 1)) ;;
      enter) picked="$sel"; break ;;
      back) break ;;
    esac
  done
  # The list goes away again; what was chosen is said by what comes next.
  printf '\e[%dA\r\e[J\e[?25h' "$drawn" >&2
  cursor_hidden=0
  tty_restore
}

# The same choice where pick cannot draw: numbered rows and a typed number, with $1 saying what
# Enter alone or q does (goes back, quits). Sets pick_typed to 1. Returns 1 for a number that is
# not in the list.
pick_numbered() {
  local i reply wide=0
  picked=-1
  pick_typed=1
  for i in "${!pick_label[@]}"; do
    [ "${#pick_label[i]}" -le "$wide" ] || wide="${#pick_label[i]}"
  done
  {
    [ -z "$pick_title" ] || headline "$pick_title"
    for i in "${!pick_label[@]}"; do
      printf '%3d) %s%-*s%s  %s\n' $((i + 1)) "$bold" "$wide" "${pick_label[i]}" "$off" "${pick_plain[i]}"
      [ -z "${pick_desc[i]:-}" ] || prose 7 "${pick_desc[i]}"
    done
    [ -z "$pick_foot" ] || info "$pick_foot"
  } >&2
  read -rp "Which number? (Enter or q $1) " reply || reply=""
  case "$reply" in
    ''|q|Q) return 0 ;;
    *[!0-9]*) ;;
    *)
      if [ $((10#$reply)) -ge 1 ] && [ $((10#$reply)) -le "${#pick_label[@]}" ]; then
        picked=$((10#$reply - 1))
        return 0
      fi
      ;;
  esac
  err "there is no number $reply in the list"
  return 1
}

# Sets exe to the larp.exe that build.sh makes here, and deploy to the build.sh arguments for it.
find_exe() {
  exe="${CARGO_TARGET_DIR:-target}/x86_64-pc-windows-msvc/${PROFILE:-release}/larp.exe"
  deploy=()
  if [ -f bin/larp.exe ]; then
    exe=bin/larp.exe
    deploy=(--deploy bin)
  fi
}
# ----------------------------------- End of look -----------------------------------

# Everything runs inside functions so a pull that replaces this file cannot affect the running script.
main() {
  set -euo pipefail
  cd -- "$self_dir"
  trap cleanup EXIT

  local rid="${LARP_UPDATE_RID:-}"
  local nid="${LARP_UPDATE_NID:-}"
  local default_url="https://github.com/ligmaSec/VIcious.git"
  local url="${LARP_UPDATE_URL:-$default_url}"
  # What messages call the upstream remote: its host.
  local mirror="$url"
  case "$url" in
    *://*)
      mirror="${url#*://}"
      mirror="${mirror%%/*}"
      [ -n "$mirror" ] || mirror="$url"
      ;;
  esac
  local source_label="$url"
  [ -z "$rid" ] || source_label="Radicle or $url"

  local check=0 build=1 rebuild=0 list=0 switching=0 want="" pack=0 sessions="" pack_dir="" pack_out=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --yes) ;;
      --check) check=1 ;;
      --no-build) build=0 ;;
      --rebuild) rebuild=1 ;;
      --list-branches) list=1 ;;
      --switch)
        switching=1
        if [ $# -gt 1 ] && [ "${2#-}" = "$2" ]; then
          want="$2"
          shift
        fi
        ;;
      --pack-logs) pack=1 ;;
      --sessions|--dir|--out)
        [ $# -gt 1 ] || { echo "$usage" >&2; return 1; }
        case "$1" in --sessions) sessions="$2" ;; --dir) pack_dir="$2" ;; --out) pack_out="$2" ;; esac
        shift
        ;;
      -h|--help) echo "$usage"; return 0 ;;
      *) echo "$usage" >&2; return 1 ;;
    esac
    shift
  done
  if [ "$pack" = 1 ]; then
    if [ "$check$build$rebuild$list$switching" != 01000 ]; then
      err "--pack-logs goes alone (with --sessions, --dir and --out)"
      return 1
    fi
    pack_logs "${sessions:-1}" "${pack_dir:-$PWD}" "$pack_out"
    return
  elif [ -n "$sessions$pack_dir$pack_out" ]; then
    err "--sessions, --dir and --out go with --pack-logs"
    return 1
  fi
  if [ "$check" = 1 ] && [ "$switching" = 1 ]; then
    err "--check and --switch do not go together"
    return 1
  fi
  if [ "$list" = 1 ] && [ "$switching" = 1 ]; then
    err "--list-branches and --switch do not go together"
    return 1
  fi

  local branch=""
  branch="$(git symbolic-ref --quiet --short HEAD)" || branch=""
  if [ -z "$branch" ] && [ "$list" = 0 ] && [ "$switching" = 0 ]; then
    err "no branch is checked out; to get back on main, run: ./update.sh --switch main"
    return 1
  fi

  export GIT_TERMINAL_PROMPT=0
  # What fetch_published found for each branch, and the state of the one rad sync it runs.
  local -A published=() checked_on=() behind=()
  local synced=0 seeds=0 mirror_told=0

  # The branch list always comes from the published main, so a checkout on an old test branch
  # still sees the current list and descriptions.
  local reg_name=() reg_status=() reg_issue=() reg_desc=() reg_tag=() found=-1 listed=0
  if [ "$list" = 1 ] || [ "$switching" = 1 ] || [ "$branch" != main ]; then
    if ! fetch_published main; then
      if [ "$list" = 1 ] || [ "$switching" = 1 ]; then
        err "could not read the branch list: main could not be fetched from $source_label"
        return 1
      fi
      warn "could not read the branch list (main could not be fetched); updating $branch anyway"
    else
      if [ -n "${behind[main]}" ] && { [ "$list" = 1 ] || [ "$switching" = 1 ]; }; then
        warn "the branch list may be out of date: ${behind[main]}. If a branch is missing, run this again later."
      fi
      if read_registry "${published[main]}"; then
        listed=1
      elif [ "$list" = 1 ] || [ "$switching" = 1 ]; then
        err "the branch list is not published yet: the update.sh of the published main (${published[main]:0:7}) has none"
        return 1
      fi
    fi
  fi

  if [ "$list" = 1 ]; then
    headline "Branches" "(the list on main at ${published[main]:0:7})"
    print_branches
    echo
    tip "Switch with:" "./update.sh --switch NAME" "(the part after the last / is enough)"
    return 0
  fi

  # target is the branch to update: the checked-out one, or the one to switch to (then from is
  # the commit checked out before).
  local from="" target="$branch" retired=0
  if [ "$switching" = 1 ]; then
    if [ -z "$want" ]; then
      choose_branch || return 1
      if [ -z "$want" ]; then
        [ "$menu_mode" = 0 ] || return "$menu_again"
        info "Nothing was changed."
        return 0
      fi
    fi
    find_branch "$want" || return 1
    local name="${reg_name[found]}" status="${reg_status[found]}" desc="${reg_desc[found]}"
    case "$status" in
      retired)
        prose 0 "$name is retired: $desc"
        if [ "$branch" = main ]; then
          return 1
        elif ! [ -t 0 ] || ! confirm "Switch to main instead?"; then
          tip "To switch to main:" "./update.sh --switch main"
          return 1
        fi
        name=main
        ;;
      unpublished)
        prose 0 "$name is not available yet: $desc"
        return 1
        ;;
    esac

    if [ "$name" = "$branch" ]; then
      info "Already on $name; updating it."
    else
      if ! check_clean "switching would carry them over to $name"; then
        return 1
      fi
      if ! fetch_published "$name"; then
        err "could not fetch $name from $source_label"
        return 1
      fi
      from="$(git rev-parse HEAD)"
      target="$name"
    fi
  elif [ "$branch" != main ] && [ "$listed" = 1 ]; then
    if find_branch "$branch" exact; then
      case "${reg_status[found]}" in
        retired)
          retired=1
          note "$branch is retired: ${reg_desc[found]}"
          tip "It gets no more fixes. Switch back with:" "./update.sh --switch main"
          ;;
        *) prose 0 "On the test branch $branch${reg_tag[found]:+ (for ${reg_tag[found]} cards)}: ${reg_desc[found]}" ;;
      esac
    else
      info "On $branch, which is not in the branch list on main."
    fi
  fi

  if [ -z "${published[$target]+set}" ] && ! fetch_published "$target"; then
    if [ "$retired" = 1 ]; then
      err "$target is no longer published. Switch back with: ./update.sh --switch main"
    else
      err "could not check for updates: $target could not be fetched from $source_label"
    fi
    return 1
  fi
  local new="${published[$target]}" from_source="${checked_on[$target]}" mirror_newer="${behind[$target]}"
  local old move=create
  old="$(git rev-parse -q --verify "refs/heads/$target^{commit}")" || old=""
  # Everything is decided before anything moves, so a refusal leaves the checkout as it was.
  if [ -n "$old" ] && ! plan_update; then
    [ -z "$from" ] || info "Nothing was changed; you are still on ${branch:-the commit you had checked out}." >&2
    return 1
  fi
  if [ "$check" = 1 ]; then
    [ "$move" != none ] || return 0
    # From the menu, the update that was just found can be taken without checking again.
    if [ "$menu_mode" = 1 ] && [ -t 0 ] && confirm "Update and build now?" y; then
      check=0
    else
      return 10
    fi
  fi

  if [ "$move" != none ] || [ -n "$from" ]; then
    local before goal="$new" changed=()
    before="$(git rev-parse HEAD)"
    [ "$move" != none ] || goal="$old"
    if ! move_branch; then
      if [ -n "$from" ]; then
        err "could not switch to $target; move aside the files listed above and run it again."
        info "Nothing was changed; you are still on ${branch:-the commit you had checked out}." >&2
      else
        err "update not applied; move aside the files listed above and run it again"
      fi
      return 1
    fi
    if [ "$(git rev-parse HEAD)" != "$goal" ]; then
      err "$target is not at ${goal:0:7} after the update"
      return 1
    fi
    mapfile -d '' changed < <(git diff -z --name-only "$before" "$goal")
    if [ "${#changed[@]}" -gt 0 ] && ! git --literal-pathspecs diff --quiet "$goal" -- "${changed[@]}"; then
      err "updated files on disk do not match ${goal:0:7}"
      return 1
    fi
    [ "$move" = none ] || git update-ref "refs/larp-update/$target" "$new"
    case "$move" in
      create)
        ok "Switched to $target at ${new:0:7}" "(checked on $from_source)"
        if [ -n "$mirror_newer" ]; then
          warn "$mirror_newer; run ./update.sh again later for it."
        fi
        ;;
      none) ok "Switched to your $target" "(at ${old:0:7})" ;;
      *)
        if [ -n "$from" ]; then
          ok "Switched to $target and updated it to ${new:0:7}"
        else
          ok "Updated $target to ${new:0:7}"
        fi
        if [ "$move" = reset ]; then
          info "The commits $target had before stay reachable as ${old:0:7} (see git reflog)."
        fi
        ;;
    esac
  fi

  if [ -n "$from" ]; then
    # The shader cache is keyed on the translator's sources and the workspace version
    # (crates/larp-gpu/src/shader_cache.rs, crates/larp-shader/build.rs).
    if ! git diff --quiet "$from" HEAD -- crates/larp-shader/src crates/larp-gpu/src/shader_cache.rs \
           ':(exclude)crates/larp-shader/src/emit/buffer_tests.rs' ||
       [ "$(workspace_version "$from")" != "$(workspace_version HEAD)" ]; then
      note "$target translates shaders differently from the branch you left, so its first launch translates them again: loading takes longer and there is some stutter until the caches fill. The other branch's translations are kept for at least a week, so switching back stays fast."
    fi
    if [ "$target" = main ]; then
      :
    elif grep -q -e '--switch' update.sh; then
      tip "To go back:" "./update.sh --switch main"
    else
      tip "This branch's update.sh cannot switch branches yet. To go back:" "git checkout main && ./update.sh"
    fi
  fi
  if [ "$build" = 0 ]; then
    return 0
  fi

  local exe deploy=() head stamp
  find_exe
  head="$(git rev-parse HEAD)"
  stamp="larp-build-stamp:$head"
  if [ "$rebuild" = 0 ] && LC_ALL=C grep -aqF "$stamp" "$exe" 2>/dev/null; then
    info "$exe is already a build of ${head:0:7}."
    next_step
    return 0
  fi

  # The headings mark where build.sh's own output starts and ends.
  step "Building larp.exe"
  local began=$SECONDS took failed=0
  ./build.sh "${deploy[@]}" || failed=$?
  if [ "$failed" != 0 ]; then
    # build.sh said why. What it cannot say is where that leaves this folder.
    echo
    err "the build failed. This folder is on $target at ${head:0:7}, but larp.exe is not built from it."
    if [ "$menu_mode" = 1 ]; then
      info "When what build.sh reported above is fixed, choose Rebuild from the menu." >&2
    else
      tip "When what build.sh reported above is fixed:" "./update.sh --rebuild" >&2
    fi
    return "$failed"
  fi
  if ! LC_ALL=C grep -aqF "$stamp" "$exe"; then
    err "$exe is not a build of ${head:0:7}"
    return 1
  fi
  took=$((SECONDS - began))
  if [ "$took" -lt 60 ]; then
    took="${took}s"
  else
    took="$((took / 60))m $((took % 60))s"
  fi
  echo
  ok "Built ${head:0:7}: $exe" "($took)"
  next_step
}

# Says how to start the game, where there is a launcher beside this script.
next_step() {
  [ ! -x start.sh ] || tip "Next: start the game with" "./start.sh"
}

# Fetches the published commit of branch $1 into main's published[$1], where it was checked into
# checked_on[$1], and into behind[$1] a newer commit the mirror has that the Radicle seeds did not.
# Returns 1 when the branch could be fetched from nowhere.
fetch_published() {
  local name="$1" ref="refs/heads/$1" new="" from="" stored="" mirror_ref=""
  if [ -n "$rid" ]; then
    if have_radicle; then
      if [ "$synced" = 0 ]; then
        synced=1
        busy "Checking Radicle seeds"
        # rad sync exits 0 even when no seed answered, and it has no overall deadline,
        # so bound it and count the seeds it says it fetched from.
        local out why
        out="$(limit 45 rad sync --fetch --replicas 3 "rad:$rid" 2>&1)" || true
        busy_end
        seeds="$(LC_ALL=C grep -c '^🌱 Fetched from ' <<< "$out")" || true
        if [ "$seeds" = 0 ]; then
          # The reason is the last line rad printed, without its cross and "Error:".
          why="$(grep -v '^[[:space:]]*$' <<< "$out" | tail -n 1 | sed 's/^[^[:alnum:]]*//; s/^Error: //')" || why=""
          info "No Radicle seed answered${why:+: $why}"
        fi
      fi
      # Local Radicle storage is signed, but only as new as the seeds it last fetched from.
      if git fetch -q --no-tags "rad://$rid" "$ref" 2>/dev/null; then
        stored="$(git rev-parse FETCH_HEAD)"
        mirror_ref="$ref"
      elif [ -n "$nid" ] && git fetch -q --no-tags "rad://$rid/$nid" "$ref" 2>/dev/null; then
        stored="$(git rev-parse FETCH_HEAD)"
        mirror_ref="refs/namespaces/$nid/$ref"
      fi
      if [ "$seeds" -gt 0 ] && [ -n "$stored" ]; then
        from="Radicle, $seeds seed(s)"
        new="$stored"
      elif [ "$seeds" -gt 0 ]; then
        info "Radicle has no $name."
      fi
    elif [ "$synced" = 0 ]; then
      synced=1
      if command -v rad >/dev/null; then
        info "Radicle is not used: $(command -v rad) does not answer as the Radicle CLI."
      else
        info "Radicle (rad) is not installed."
      fi
    fi
  fi
  if [ -z "$from" ]; then
    if [ -n "$rid" ]; then
      # Unlike Radicle refs, nothing checks the mirror's signatures.
      busy "Checking $mirror for $name instead (not signature-checked)"
    else
      busy "Checking $mirror for $name"
    fi
    local rc=0 tip
    limit 120 git fetch -q --no-tags "$url" "$ref" 2>/dev/null || rc=$?
    # 124 and 137 mean the time limit ran out.
    if [ -n "$nid" ] && [ "$rc" != 0 ] && [ "$rc" != 124 ] && [ "$rc" != 137 ]; then
      rc=0
      limit 120 git fetch -q --no-tags "$url" "refs/namespaces/$nid/$ref" 2>/dev/null || rc=$?
    fi
    busy_end
    # The spinner line is gone by now; when falling back from Radicle, note what was used instead.
    if [ -n "$rid" ] && [ "$ui_live" = 1 ] && [ "$rc" = 0 ] && [ "$mirror_told" = 0 ]; then
      mirror_told=1
      info "Checked $mirror instead (not signature-checked)"
    fi
    mirror_ref=""
    tip="$(git rev-parse -q --verify "refs/heads/$name^{commit}")" || tip=""
    # A sync cut short by the time limit can still have stored a newer signed copy.
    if [ "$rc" = 0 ]; then
      from="$mirror"
      new="$(git rev-parse FETCH_HEAD)"
      if [ -n "$stored" ] && [ "$stored" != "$new" ] && git merge-base --is-ancestor "$new" "$stored"; then
        from="Radicle storage, newer than $mirror"
        new="$stored"
      fi
    elif [ -n "$stored" ] && [ "$stored" != "$tip" ] &&
         { [ -z "$tip" ] || git merge-base --is-ancestor "$tip" "$stored"; }; then
      from="Radicle storage (no seed or mirror answered, so newer commits may exist)"
      new="$stored"
    else
      return 1
    fi
  fi

  # A seed can answer with an old copy. Compare with the mirror, which only ever
  # stops the script from claiming to be current; it is never updated from here.
  local late=""
  if [ -n "$mirror_ref" ]; then
    local listing="" sha refname tip_there=""
    [ "$ui_live" = 0 ] || busy "Comparing with $mirror"
    listing="$(limit 10 git ls-remote "$url" "$mirror_ref" 2>/dev/null)" || listing=""
    busy_end
    while read -r sha refname; do
      if [ "$refname" = "$mirror_ref" ]; then
        tip_there="$sha"
      fi
    done <<< "$listing"
    if [ -n "$tip_there" ] && [ "$tip_there" != "$new" ] &&
       ! { git cat-file -e "$tip_there^{commit}" 2>/dev/null && git merge-base --is-ancestor "$tip_there" "$new"; }; then
      late="$mirror has ${tip_there:0:7}, which the Radicle seeds did not have"
    fi
  fi
  published[$name]="$new"
  checked_on[$name]="$from"
  behind[$name]="$late"
}

# Decides how main's target branch gets from old, its local commit, to new, the published one,
# and sets main's move to none, ff (fast-forward) or reset (take a test branch the maintainer
# rewrote). Prints what it found; returns 1, saying why, when the branch must stay as it is.
plan_update() {
  local own last="" allow_rewrite=0
  if [ -n "$rid" ] && [ "$target" != main ] &&
     { [ "${from_source#Radicle, }" != "$from_source" ] ||
       { [ -n "${LARP_UPDATE_URL:-}" ] && [ "$url" != "$default_url" ] &&
         [ "${from_source#Radicle storage}" = "$from_source" ]; }; }; then
    allow_rewrite=1
    last="$(git rev-parse -q --verify "refs/larp-update/$target")" || last=""
  fi
  if git merge-base --is-ancestor "$new" "$old"; then
    move=none
    # A Radicle test branch the maintainer moved back to an older commit: take it when every commit it
    # drops is one update.sh put here, and both the seeds and the mirror say so.
    if [ "$allow_rewrite" = 1 ] && [ "$new" != "$old" ] && [ -n "$last" ] && [ -z "$mirror_newer" ] &&
       [ "${from_source#Radicle storage}" = "$from_source" ]; then
      own="$(git rev-list --count "$old" --not "$new" "$last" --remotes)"
      if [ "$own" = 0 ]; then
        move=reset
      elif [ "$own" != "$(git rev-list --count "$new..$old")" ]; then
        own_commits "$own" "$last"
        return 1
      fi
    fi
    if [ "$move" = none ]; then
      if [ -n "$mirror_newer" ] && [ -z "$from" ]; then
        err "could not confirm that $target is current: $mirror_newer."
        info "The seeds may not have it yet; run ./update.sh again later." >&2
        return 1
      elif [ "$new" = "$old" ]; then
        ok "Up to date" "($target at ${old:0:7}, checked on $from_source)"
        git update-ref "refs/larp-update/$target" "$new"
      else
        ok "Nothing to update" "(local $target is $(git rev-list --count "$new..$old") commit(s) ahead of the published ${new:0:7}, checked on $from_source)"
      fi
      if [ -n "$mirror_newer" ]; then
        warn "$mirror_newer; run ./update.sh again later for it."
      fi
      return 0
    fi
  elif git merge-base --is-ancestor "$old" "$new"; then
    move=ff
  elif [ "$allow_rewrite" = 0 ]; then
    err "local $target has diverged from the published ${new:0:7}; rebase it by hand"
    return 1
  else
    # Radicle test branches get rebased and force-pushed. Commits that update.sh put here, or that a
    # remote has, are the maintainer's; any other commit is the tester's and is never dropped.
    own="$(git rev-list --count "$old" --not "$new" ${last:+"$last"} --remotes)"
    if [ "$own" != 0 ]; then
      own_commits "$own" "$last"
      return 1
    fi
    move=reset
  fi
  if [ "$move" = reset ] && [ -z "$from" ] && ! check_clean "they would be mixed into the rewritten $target"; then
    return 1
  fi
  local count where="(${old:0:7} $sym_arrow ${new:0:7}, checked on $from_source)"
  if [ "$move" = ff ]; then
    count="$(git rev-list --count "$old..$new")"
    if [ "$count" = 1 ]; then
      headline "1 new commit on $target" "$where"
    else
      headline "$count new commits on $target" "$where"
    fi
    commits "$old..$new"
  elif git merge-base --is-ancestor "$new" "$old"; then
    headline "The maintainer moved $target back" "$where, dropping:"
    commits "$new..$old"
  else
    headline "The maintainer rewrote $target" "$where"
    commits "$old..$new"
  fi
  if [ -n "$mirror_newer" ]; then
    warn "$mirror_newer; run ./update.sh again later for it."
  fi
}

# Lists the commits of the range $1, the newest 20 of them.
commits() {
  local count
  git --no-pager log -n 20 --format="    ${dim}%h${off} %s" "$1"
  count="$(git rev-list --count "$1")"
  [ "$count" -le 20 ] || printf '    %s\n' "${dim}$sym_dots and $((count - 20)) more${off}"
}

# Explains that local target has $1 commits of the tester's own that the published one lacks, given
# $2, the published commit update.sh last put there.
own_commits() {
  local what="was rewritten (now ${new:0:7})" keep="my-${target##*/}"
  if [ -n "$2" ] && git merge-base --is-ancestor "$2" "$new"; then
    what="moved on to ${new:0:7}"
  fi
  err "the published $target $what, and local $target has $1 commit(s) of its own, so it was left as it is."
  {
    info "To keep them on a branch of their own and take the published $target:"
    if [ -n "$from" ]; then
      printf '    %s\n' "${bold}git branch $keep $target && git branch -f $target ${new:0:7} && ./update.sh --switch $target${off}"
    else
      printf '    %s\n' "${bold}git branch $keep && git reset --keep ${new:0:7}${off}"
    fi
  } >&2
}

# Moves main's target branch as plan_update decided, and checks it out. git checkout rather than
# git switch, which needs git 2.23; --no-overwrite-ignore stops instead of overwriting ignored files.
move_branch() {
  case "$move" in
    create) git checkout -q --no-overwrite-ignore -b "$target" "$new" -- ;;
    none) git checkout -q --no-overwrite-ignore "$target" -- ;;
    ff)
      if [ -n "$from" ]; then
        git checkout -q --no-overwrite-ignore -B "$target" "$new" --
      else
        git merge --ff-only --no-overwrite-ignore -q "$new"
      fi
      ;;
    reset) git checkout -q --no-overwrite-ignore -B "$target" "$new" -- ;;
  esac
}

# Prints the workspace version of commit $1, which the shader cache key includes.
workspace_version() {
  git show "$1:Cargo.toml" 2>/dev/null | sed -n '/^version *=/{s/^[^"]*"\([^"]*\)".*/\1/p;q;}' || true
}

# Reads the branch list in the update.sh of commit $1 into main's reg_name, reg_status, reg_issue,
# reg_desc and reg_tag (AMD, NVIDIA or Intel, from a tag that starts the description). Lines that do not fit the format are left out with a warning that names them.
# Returns 1 when that update.sh has no list.
read_registry() {
  local text line n=0 inside=0 name status issue desc tag
  text="$(git show "$1:update.sh" 2>/dev/null)" || return 1
  while IFS= read -r line; do
    n=$((n + 1))
    # Control characters go: \r comes from an editor that saved the file with Windows line ends,
    # and a list from the mirror, which is not signature-checked, must not steer the terminal.
    line="${line//$'\t'/ }"
    line="${line//[[:cntrl:]]/}"
    if [ "$inside" = 0 ]; then
      [ "$line" != ": <<'BRANCH_LIST'" ] || inside=1
      continue
    fi
    if [ "$line" = BRANCH_LIST ]; then
      inside=2
      break
    fi
    # read with the default IFS trims the spaces and tabs around a field.
    read -r line <<< "$line" || true
    case "$line" in ''|'#'*) continue ;; esac
    name="" status="" issue="" desc=""
    IFS='|' read -r name status issue desc <<< "$line" || true
    read -r name <<< "$name" || true
    read -r status <<< "$status" || true
    read -r issue <<< "$issue" || true
    read -r desc <<< "$desc" || true
    if [[ "$line" != *'|'* ]] || [ -z "$name" ] || ! git check-ref-format "refs/heads/$name"; then
      warn "the branch list leaves out update.sh line $n: it does not start with a branch name and a |: $line"
      continue
    fi
    case "$status" in
      stable|active|retired|unpublished) ;;
      *)
        warn "the branch list leaves out update.sh line $n ($name): its status '$status' is not stable, active, retired or unpublished"
        continue
        ;;
    esac
    reg_name+=("$name")
    reg_status+=("$status")
    reg_issue+=("$issue")
    tag=""
    # Only these three are tags; any other text in brackets is part of the description.
    if [[ "$desc" =~ ^\[([A-Za-z]+)\][[:space:]]*(.*)$ ]]; then
      case "${BASH_REMATCH[1],,}" in
        amd) tag=AMD ;;
        nvidia) tag=NVIDIA ;;
        intel) tag=Intel ;;
      esac
      [ -z "$tag" ] || desc="${BASH_REMATCH[2]}"
    fi
    reg_tag+=("$tag")
    reg_desc+=("$desc")
  done <<< "$text"
  [ "$inside" = 2 ] && [ "${#reg_name[@]}" -gt 0 ]
}

# Sets main's found to the branch list entry named $1: its full name, or (unless $2 is exact)
# the part after its last /, with a leading / allowed (/xid109-rt).
find_branch() {
  local want="${1#/}" i
  found=-1
  for i in "${!reg_name[@]}"; do
    if [ "${reg_name[i]}" = "$want" ]; then
      found=$i
      return 0
    fi
  done
  [ "${2:-}" != exact ] || return 1
  for i in "${!reg_name[@]}"; do
    if [ "${reg_name[i]##*/}" = "$want" ]; then
      if [ "$found" -ge 0 ]; then
        err "'$want' could be ${reg_name[found]} or ${reg_name[i]}; give the full name"
        return 1
      fi
      found=$i
    fi
  done
  if [ "$found" -lt 0 ]; then
    err "there is no branch '$want' in the list. These are the branches:"
    print_branches >&2
    return 1
  fi
}

# Sets note_plain and note_styled (the same text, coloured) to what the list says beside branch
# $1: what kind it is, whose cards it is for, its issue, and whether it is the one checked out here.
# The cards are told apart by colour as well as by name: AMD red, NVIDIA green, Intel blue, and a
# test branch for every card magenta. They are never bold, as the red and green of errors and
# results are.
branch_note() {
  local i="$1" kind kind_colour="" cards="" cards_colour="" issue="" here=""
  case "${reg_status[i]}" in
    stable) kind=stable kind_colour="$cyan" ;;
    active) kind=test ;;
    retired) kind=retired kind_colour="$dim" ;;
    *) kind="not out" kind_colour="$dim" ;;
  esac
  case "${reg_tag[i]}" in
    AMD) cards=AMD cards_colour="$red" ;;
    NVIDIA) cards=NVIDIA cards_colour="$green" ;;
    Intel) cards=Intel cards_colour="$blue" ;;
    *) [ "${reg_status[i]}" != active ] || cards="all cards" cards_colour="$magenta" ;;
  esac
  [ -z "${reg_issue[i]}" ] || issue="issue ${reg_issue[i]}"
  [ "${reg_name[i]}" != "$branch" ] || here="you are here"
  if [ -n "$issue$here" ]; then
    printf -v note_plain '%-7s %-9s  %s' "$kind" "$cards" "$issue${issue:+${here:+ $sym_sep }}$here"
    printf -v note_styled '%s%-7s%s %s%-9s%s  %s%s%s%s' "$kind_colour" "$kind" "$off" "$cards_colour" "$cards" "$off" \
      "$dim" "$issue${issue:+${here:+ $sym_sep }}" "$off" "${bold}$here${off}"
  elif [ -n "$cards" ]; then
    printf -v note_plain '%-7s %s' "$kind" "$cards"
    printf -v note_styled '%s%-7s%s %s%s%s' "$kind_colour" "$kind" "$off" "$cards_colour" "$cards" "$off"
  else
    note_plain="$kind"
    note_styled="$kind_colour$kind$off"
  fi
}

# Prints the branch list: the branches that can be switched to, then the ones that are not
# published yet and the retired ones, each under a heading of its own.
print_branches() {
  local i group first wide=26 note_plain note_styled
  for i in "${!reg_name[@]}"; do
    [ "${#reg_name[i]}" -le "$wide" ] || wide="${#reg_name[i]}"
  done
  for group in open unpublished retired; do
    first=1
    for i in "${!reg_name[@]}"; do
      case "$group:${reg_status[i]}" in
        open:stable|open:active|unpublished:unpublished|retired:retired) ;;
        *) continue ;;
      esac
      echo
      if [ "$first" = 1 ]; then
        first=0
        case "$group" in
          unpublished) headline "Not published yet" "(cannot be switched to)"; echo ;;
          retired) headline "Retired" "(cannot be switched to; each says where its work went)"; echo ;;
        esac
      fi
      branch_note "$i"
      printf '  %s%-*s%s  %s\n' "$bold" "$wide" "${reg_name[i]}" "$off" "$note_styled"
      [ -z "${reg_desc[i]}" ] || prose 6 "${reg_desc[i]}"
    done
  done
}

# Asks which branch to switch to and sets main's want to it, or leaves it empty when cancelled.
choose_branch() {
  if ! [ -t 0 ]; then
    err "name the branch: ./update.sh --switch BRANCH (./update.sh --list-branches lists them)"
    return 1
  fi
  local i rows=() start=0 hidden=0 note_plain note_styled picked=-1
  pick_label=() pick_note=() pick_plain=() pick_desc=() pick_foot=""
  pick_title="Which branch? (the list on main at ${published[main]:0:7})"
  for i in "${!reg_name[@]}"; do
    case "${reg_status[i]}" in
      stable|active)
        [ "${reg_name[i]}" != "$branch" ] || start="${#rows[@]}"
        rows+=("$i")
        branch_note "$i"
        pick_label+=("${reg_name[i]}")
        pick_note+=("$note_styled")
        pick_plain+=("$note_plain")
        pick_desc+=("${reg_desc[i]}")
        ;;
      *) hidden=$((hidden + 1)) ;;
    esac
  done
  if [ "${#rows[@]}" = 0 ]; then
    err "the branch list on main has no branch to switch to (./update.sh --list-branches shows it)"
    return 1
  fi
  [ "$hidden" = 0 ] || pick_foot="$hidden more are retired or not published yet: ./update.sh --list-branches"
  if ! pick "$start" switch back; then
    pick_numbered "goes back" || return 1
  fi
  [ "$picked" -lt 0 ] || want="${reg_name[rows[picked]]}"
}

# Stops (returns 1) when files git tracks have changes, with $1 saying why that matters. A file
# that was only deleted here holds no changes: git keeps it deleted, or writes the other branch's
# version of it where that one differs. Such files are named, and do not stop anything.
check_clean() {
  local status line changes=() missing=() shown
  # The callers test the result, so set -e does not stop the script here: a git that cannot say
  # must not pass for a folder without changes.
  if ! status="$(git status --porcelain --untracked-files=no)"; then
    err "could not check this folder for changes of yours (git status failed), so nothing was changed"
    return 1
  fi
  while IFS= read -r line; do
    case "$line" in
      '') ;;
      ' D '*) missing+=("${line:3}") ;;
      *) changes+=("$line") ;;
    esac
  done <<< "$status"
  if [ "${#changes[@]}" = 0 ]; then
    if [ "${#missing[@]}" -gt 0 ]; then
      printf -v shown '%s, ' "${missing[@]:0:5}"
      shown="${shown%, }"
      [ "${#missing[@]}" -le 5 ] || shown+=" and $((${#missing[@]} - 5)) more"
      info "Missing from this folder: $shown"
      tip "That does not stop this. To bring one back:" "git checkout -- FILE"
    fi
    return 0
  fi
  err "these files have changes of yours, and $1:"
  {
    for line in "${changes[@]}"; do
      printf '    %s\n' "$line"
    done
    info "Nothing was changed."
    tip "To put your changes aside first:" "git stash push -m 'my changes'"
    tip "To bring them back later:" "git stash pop"
    tip "To undo them instead:" "git checkout -- FILE"
  } >&2
  return 1
}

# Asks a yes/no question on the terminal. Enter alone answers no, or yes when $2 is y.
confirm() {
  local reply choices="[y/N]"
  [ "${2:-n}" != y ] || choices="[Y/n]"
  read -rp "${bold}$1${off} ${dim}$choices${off} " reply || reply=n
  case "${reply:-${2:-n}}" in y|Y|yes|Yes) return 0 ;; *) return 1 ;; esac
}

# True when the rad on PATH answers as the Radicle CLI, with rad_version set to its version line.
# Other programs have that name too (the router advertisement daemon of ratools is one), and
# they answer rad sync with their usage text.
have_radicle() {
  rad_version=""
  command -v rad >/dev/null || return 1
  rad_version="$(limit 5 rad --version 2>/dev/null)" || rad_version=""
  rad_version="${rad_version%%$'\n'*}"
  [[ "$rad_version" == "rad "[0-9]* ]]
}

# Runs a command with a time limit in seconds, or without one when timeout is missing.
limit() {
  local seconds="$1"
  shift
  if command -v timeout >/dev/null; then
    timeout -k 5 "$seconds" "$@"
  else
    "$@"
  fi
}

# ------------------------------- Packing logs (--pack-logs) -------------------------------

# The Markdown code fence of the pasteable summary.
fence='````'

# Packs the logs of the last $1 play sessions started from folder $2, with a short system summary,
# into one archive in folder $3 (default: $2/logs), with identifiers replaced by placeholders.
pack_logs() {
  local here="$PWD" sessions="$1" dir="$2" out="$3"
  case "$sessions" in ''|*[!0-9]*) sessions=0 ;; *) sessions=$((10#$sessions)) ;; esac
  if [ "$sessions" -lt 1 ]; then
    err "--sessions takes a number of 1 or more"
    return 1
  fi
  dir="$(cd -- "$dir" && pwd)"
  out="${out:-$dir/logs}"
  mkdir -p -- "$out"
  out="$(cd -- "$out" && pwd)"

  # The newest play logs (play.log is a link to the newest one).
  local logs=()
  mapfile -t logs < <(find "$dir/logs" -maxdepth 1 -type f -name 'play-*.log' -printf '%T@ %p\n' 2>/dev/null |
                      sort -rn | head -n "$sessions" | cut -d' ' -f2-)
  if [ "${#logs[@]}" = 0 ]; then
    err "there are no play logs (play-*.log) in $dir/logs; start the game with ./start.sh first, or name its folder with --dir"
    return 1
  fi
  local newest="${logs[0]}" oldest="${logs[-1]}"
  [ "$ui_live" = 0 ] || busy "Packing the logs"

  local stamp name report
  stamp="$(date +%Y%m%d-%H%M%S)"
  name="larp-report-$stamp"
  report="$out/$name"
  if [ -e "$report" ]; then
    err "$report already exists"
    return 1
  fi
  # cleanup removes it when the script ends.
  pack_work="$(mktemp -d)"
  mkdir -p "$pack_work/raw/logs" "$pack_work/raw/crashes"

  # Copies go to raw/ first; only what the redaction writes goes into the report.
  local log
  for log in "${logs[@]}"; do
    cp -- "$log" "$pack_work/raw/logs/"
  done

  # The session window starts at the oldest log's time stamp (play-YYYYmmdd-HHMMSS).
  local since="" base="${oldest##*/}"
  if [[ "$base" =~ ([0-9]{8})-([0-9]{6}) ]]; then
    local d="${BASH_REMATCH[1]}" t="${BASH_REMATCH[2]}"
    since="${d:0:4}-${d:4:2}-${d:6:2} ${t:0:2}:${t:2:2}:${t:4:2}"
  else
    since="$(date -d "@$(stat -c %Y -- "$oldest")" '+%Y-%m-%d %H:%M:%S')"
  fi

  # The title's own text crash reports written in that window (never its .dmp memory dumps), and
  # the end of larp's crash and stall logs, which grow across sessions.
  local file dest
  while IFS= read -r file; do
    dest="$pack_work/raw/crashes/${file##*/}"
    # Two titles can write reports of the same name.
    [ ! -e "$dest" ] || dest="$pack_work/raw/crashes/$(basename -- "$(dirname -- "$(dirname -- "$file")")")-${file##*/}"
    cp -- "$file" "$dest"
  done < <(find "$dir/data" -mindepth 3 -maxdepth 3 -path '*/temp/*' -type f -name '*.crash.log' \
             -newermt "$since" -printf '%T@ %p\n' 2>/dev/null | sort -rn | head -n 20 | cut -d' ' -f2-)
  while IFS= read -r file; do
    tail -n 400 -- "$file" > "$pack_work/raw/crashes/larp-crashes-$(basename -- "$(dirname -- "$file")").log"
  done < <(find "$dir/data" -mindepth 2 -maxdepth 2 -type f -name crashes.log 2>/dev/null)
  if [ -f "$dir/data/stalls.log" ]; then
    tail -n 400 -- "$dir/data/stalls.log" > "$pack_work/raw/crashes/stalls.log"
  fi

  # Settings: the launcher's options.ini and larp's settings.ini (F10).
  [ ! -f "$dir/options.ini" ] || cp -- "$dir/options.ini" "$pack_work/raw/options.ini"
  while IFS= read -r file; do
    cp -- "$file" "$pack_work/raw/settings-$(basename -- "$(dirname -- "$file")").ini"
  done < <(find "$dir/data" -mindepth 2 -maxdepth 2 -type f -name settings.ini 2>/dev/null)

  system_summary "$newest" > "$pack_work/raw/system.txt"
  pasteable_summary "$newest" > "$pack_work/raw/summary.txt"

  # Redact everything in one pass so a value gets the same placeholder in every file.
  local srcs=() dests=()
  while IFS= read -r file; do
    srcs+=("$file")
    dests+=("$report/${file#"$pack_work/raw/"}")
    mkdir -p -- "$(dirname -- "$report/${file#"$pack_work/raw/"}")"
  done < <(find "$pack_work/raw" -type f -size +0 | sort)
  PACK_LITERALS="$(identifiers)" PACK_DESTS="$(printf '%s\n' "${dests[@]}")" PACK_SRCS="$(printf '%s\n' "${srcs[@]}")" \
    PACK_KEEP_NODE="${LARP_UPDATE_NID:-z6Mktgk3MTN39VLnQLE9cNy8kUji8gfwe364xPKrG63n8xRD}" \
    LC_ALL=C awk "$redact" "${srcs[@]}"

  # The pasteable summary sits next to the archive, cut at a line to fit in one comment, with
  # a code block it cuts into closed.
  local summary="$out/$name.txt"
  LC_ALL=C awk -v limit=60000 -v fence="$fence" '
    { n += length($0) + 1 }
    n > limit { cut = 1; exit }
    { print; if (index($0, fence) == 1) open = !open }
    END { if (cut) { if (open) print fence; printf "\n[cut at %d bytes; the archive has the full logs]\n", limit } }
  ' "$report/summary.txt" > "$summary"
  tar -C "$out" -czf "$out/$name.tar.gz" "$name"

  ok "Report packed" "(identifiers replaced)"
  printf '  %s %s %s\n' "${bold}Summary ${off}" "$summary" "${dim}($(wc -c < "$summary") bytes)${off}"
  printf '  %s %s %s\n' "${bold}Archive ${off}" "$out/$name.tar.gz" "${dim}($(du -h -- "$out/$name.tar.gz" | cut -f1))${off}"
  printf '  %s %s\n' "${bold}Unpacked${off}" "$report/"
  (cd -- "$report" && find . -type f -printf '%P (%s bytes)\n' | sort) | while IFS= read -r file; do
    printf '    %s\n' "${dim}$file${off}"
  done
  echo
  headline "Before sharing, look them over"
  prose 2 "Your user name, home folder, host name, machine id, IP and MAC addresses, e-mail addresses, Steam and Radicle ids and serial numbers found in them are replaced by placeholders such as <user> or <ip-1>, but no automatic check catches everything. Not included: saves, memory dumps (.dmp), shader caches, binaries and game files."
  echo
  share_help "$summary" "$out/$name.tar.gz"
}

# Prints the system summary: build, GPU and driver, kernel, distribution and Proton.
system_summary() {
  local log="$1" src="$here"
  echo "report made: $(date -u '+%Y-%m-%d %H:%M UTC')"
  echo "sessions: ${#logs[@]} (newest: ${log##*/})"
  local head
  if head="$(git -C "$src" rev-parse -q --verify HEAD 2>/dev/null)"; then
    local branch changed
    branch="$(git -C "$src" symbolic-ref --quiet --short HEAD || echo "(no branch)")"
    changed="$(git -C "$src" --no-optional-locks status --porcelain --untracked-files=no | wc -l)"
    echo "source: $branch at ${head:0:12}$([ "$changed" = 0 ] || echo ", $changed changed file(s)")"
    local exe stamp
    local target="${CARGO_TARGET_DIR:-target}"
    case "$target" in /*) ;; *) target="$src/$target" ;; esac
    for exe in "$dir/bin/larp.exe" "$src/bin/larp.exe" "$target/x86_64-pc-windows-msvc/release/larp.exe"; do
      [ -f "$exe" ] && break
    done
    if [ -f "$exe" ]; then
      stamp="$(LC_ALL=C grep -a -o -m 1 'larp-build-stamp:[0-9a-f]\{40\}\(-dirty\)\{0,1\};' -- "$exe" | head -n 1 || true)"
      stamp="${stamp#larp-build-stamp:}"
      stamp="${stamp%;}"
      if [ -z "$stamp" ]; then
        echo "larp.exe: $exe does not say which commit it was built from"
      elif [ "$stamp" = "$head" ]; then
        echo "larp.exe: a build of ${head:0:12} ($exe)"
      else
        echo "larp.exe: built from ${stamp:0:12}${stamp:40}, not ${head:0:12} ($exe)"
      fi
    else
      echo "larp.exe: not found"
    fi
  else
    echo "source: $src is not a git checkout with a commit"
  fi
  # What the newest session itself says it ran.
  grep -a -m 1 '^\[launcher\] larp\.exe=' -- "$log" || true
  echo "kernel: $(uname -r) $(uname -m)"
  local distro=""
  # shellcheck disable=SC1091
  [ ! -r /etc/os-release ] || distro="$(. /etc/os-release && echo "${PRETTY_NAME:-${NAME:-}}")"
  echo "distribution: ${distro:-unknown}"
  echo "cpu: $(awk -F': ' '/^model name/ { print $2; exit }' /proc/cpuinfo 2>/dev/null)"
  echo "memory: $(awk '/^MemTotal:/ { printf "%.1f GiB", $2 / 1048576; exit }' /proc/meminfo 2>/dev/null)"
  echo "session: ${XDG_SESSION_TYPE:-unknown} ${XDG_CURRENT_DESKTOP:-}"
  if command -v vulkaninfo >/dev/null; then
    echo "vulkan devices:"
    limit 20 vulkaninfo --summary 2>/dev/null |
      grep -E '^GPU[0-9]+:|^[[:space:]]+(apiVersion|vendorID|deviceID|deviceType|deviceName|driverID|driverName|driverInfo)[[:space:]]*=' |
      sed 's/^[[:space:]]*/  /' || true
  else
    echo "vulkan devices: vulkaninfo is not installed"
  fi
  if command -v lspci >/dev/null; then
    echo "display controllers:"
    lspci -nn 2>/dev/null | grep -E 'VGA|3D|Display' | sed 's/^/  /' || true
  fi
  if [ -r /proc/driver/nvidia/version ]; then
    echo "nvidia: $(head -n 1 /proc/driver/nvidia/version)"
  fi
  local proton
  proton="$(grep -a -m 1 '^\[launcher\] proton=' -- "$log" | cut -d= -f2- || true)"
  if [ -n "$proton" ]; then
    echo "proton: ${proton##*/} $(head -n 1 "$proton/version" 2>/dev/null || true)"
  fi
  echo "included:"
  (cd -- "$pack_work/raw" && find . -type f -printf '  %P\n' | sort)
}

# Prints a short report to paste into a comment: the system summary, then the newest session's
# launcher lines, its errors and warnings, how it ended, and larp's latest crash entry. A Radicle
# comment is Markdown, so the log text goes in code blocks, where <user> and the like stay visible.
pasteable_summary() {
  local log="$1" file esc=$'\033'
  echo "# larp report $stamp"
  echo
  echo "## System"
  block < "$pack_work/raw/system.txt"
  echo
  echo "## Newest session: ${log##*/}"
  echo "### Launcher"
  { grep -a -E '^(Launching larp\.exe|\[launcher\]|larp  |build  )' -- "$log" || true; } | cut -c1-400 | block
  echo "### Errors and warnings (the last 60 different ones, with how often each came)"
  { grep -a -i -E 'err:module:|err:seh:|err:vulkan:|err:ntdll:|err:winediag:|ERROR|FATAL|panic|status c000|not found|failed to|cannot open|warning:|WARN|stall:|device lost|xid' -- "$log" || true; } |
    sed "s/$esc\[[0-9;]*[A-Za-z]//g" | cut -c1-400 |
    awk '!($0 in n) { order[++k] = $0 } { n[$0]++ } END { for (i = 1; i <= k; i++) print (n[order[i]] > 1 ? "[" n[order[i]] "x] " : "") order[i] }' |
    tail -n 60 | block
  echo "### Last 40 lines"
  tail -n 40 -- "$log" | sed "s/$esc\[[0-9;]*[A-Za-z]//g" | cut -c1-400 | block
  for file in "$pack_work"/raw/crashes/larp-crashes-*.log; do
    [ -f "$file" ] || continue
    echo "### Latest entry of ${file##*/}"
    # Entries are separated by blank lines; at most 60 lines of the last one. awk reads it all,
    # so a long entry cannot end the pipe early.
    awk '/^[ \t]*$/ { gap = 1; next } gap { n = 0; gap = 0 } n < 60 { line[++n] = $0 } END { for (i = 1; i <= n; i++) print line[i] }' "$file" | block
  done
}

# Puts its input in a Markdown code block, breaking up a line that would end the block early.
block() {
  local text
  # shellcheck disable=SC2016 # the backquotes are Markdown, not a command.
  text="$(sed 's/^\( \{0,3\}\)````/\1`` ``/')"
  echo "${fence}text"
  printf '%s\n' "${text:-(none)}"
  echo "$fence"
}

# Prints the identifiers of this machine and user, one "placeholder<TAB>value" per line.
identifiers() {
  local user="${USER:-}" name="" value
  # Words that name no one but are common in logs: default user names (the Steam Deck's deck),
  # generic host names and distribution names. A user or host called so is left as it is.
  local common=" deck user users steam steamuser gamer games game player admin root home guest test linux
    localhost localhost.localdomain desktop laptop computer pc workstation server wine proton larp windows msvc
    arch archlinux cachyos fedora ubuntu debian mint linuxmint pop pop-os nixos manjaro endeavouros opensuse
    suse tumbleweed gentoo bazzite nobara steamos steamdeck void alpine zorin garuda "
  if [ -r /etc/os-release ]; then
    # shellcheck disable=SC1091
    common="$common $(. /etc/os-release && echo "${ID:-} ${ID_LIKE:-} ${VARIANT_ID:-} ${NAME:-}" | tr '[:upper:]' '[:lower:]') "
  fi
  common="$(printf '%s' "$common" | tr '\n\t' '  ') "
  user="$(id -un 2>/dev/null || echo "$user")"
  if [ -n "$HOME" ] && [ "$HOME" != / ]; then
    printf '<home>\t%s\n' "$HOME" "${HOME//\//\\}" "${HOME//\//\\\\}"
  fi
  named '<user>' "$user"
  name="$(getent passwd "$user" 2>/dev/null | cut -d: -f5 | cut -d, -f1)" || name=""
  named '<name>' "$name"
  for value in "$(uname -n 2>/dev/null)" "$(cat /etc/hostname 2>/dev/null)" "$(hostname 2>/dev/null)" "$(hostname -f 2>/dev/null)"; do
    named '<host>' "$value"
    named '<host>' "${value%%.*}"
  done
  for value in /etc/machine-id /var/lib/dbus/machine-id /proc/sys/kernel/random/boot_id; do
    [ ! -r "$value" ] || printf '<machine-id>\t%s\n' "$(head -n 1 "$value")"
  done
  for value in /sys/class/dmi/id/{product_serial,board_serial,chassis_serial,product_uuid}; do
    value="$(cat "$value" 2>/dev/null)" || continue
    case "$value" in ''|0|None|'To be filled by O.E.M.'|'Default string'|'System Serial Number'|'Not Specified') ;;
      *) [ "${#value}" -lt 4 ] || printf '<serial>\t%s\n' "$value" ;; esac
  done
  value="$(git -C "$here" config user.name 2>/dev/null)" || value=""
  named '<name>' "$value"
  if have_radicle; then
    value="$(limit 5 rad self --did 2>/dev/null)" || value=""
    [ -z "$value" ] || printf '<rad-node>\t%s\n' "${value#did:key:}"
    value="$(limit 5 rad self --alias 2>/dev/null)" || value=""
    named '<rad-alias>' "$value"
  fi
  local vdf
  for vdf in "$HOME/.steam/steam/config/loginusers.vdf" "$HOME/.local/share/Steam/config/loginusers.vdf" \
             "$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam/config/loginusers.vdf"; do
    [ -r "$vdf" ] || continue
    grep -o -E '"(AccountName|PersonaName)"[[:space:]]+"[^"]+"' "$vdf" | sed -E 's/.*"[[:space:]]+"(.*)"$/\1/' |
      while IFS= read -r value; do named '<steam-account>' "$value"; done
  done
}

# Prints placeholder $1 for the name $2, unless it is too short or too common to identify anyone.
named() {
  [ "${#2}" -ge 3 ] || return 0
  case "$common" in *" $(printf '%s' "$2" | tr '[:upper:]' '[:lower:]') "*) return 0 ;; esac
  printf '%s\t%s\n' "$1" "$2"
}

# Says how to attach the report to a GitHub issue (default VIcious mode) or a Radicle issue (when LARP_UPDATE_RID is set).
share_help() {
  local summary="$1" archive="$2"
  local can="" rad_version
  if [ -z "${LARP_UPDATE_RID:-}" ]; then
    headline "To share it on a GitHub issue (https://github.com/ligmaSec/VIcious/issues)"
    hang "  1. " 5 "Paste the text of $summary into the issue or comment (it is already formatted in Markdown code blocks)."
    hang "  2. " 5 "Attach $archive directly to the GitHub issue for the full logs and crash reports."
    return 0
  fi
  headline "To share it on a Radicle issue"
  hang "  1. " 5 "Paste the summary as a comment (it is short enough for one, and its logs are in code blocks):"
  if have_radicle; then
    local help
    help="$(limit 10 rad issue comment --help 2>/dev/null)" || help=""
    if grep -q -i -E -e '--(attach|embed|file)' <<< "$help"; then
      can=" Your rad ($rad_version) can attach files to a comment; see: rad issue comment --help"
    else
      can=" Your rad ($rad_version) cannot attach files: rad issue comment takes text only."
    fi
    printf '       %s\n' "${bold}rad issue comment ISSUE_ID -m \"\$(cat '$summary')\"${off}"
  else
    prose 5 "The Radicle CLI is not installed here: paste the text of $summary from a Radicle client or the web."
  fi
  hang "  2. " 5 "For the full logs, attach $archive if your Radicle client can attach files to a comment.$can"
  prose 5 "Otherwise put the unpacked log on https://pastebin.com (Paste Exposure: Unlisted), which takes up to 512 KB a paste (split a longer one with: split -b 500k FILE part-), and link it in the comment."
}

# Replaces identifiers with placeholders, the same value always with the same one. Literal
# identifiers come from PACK_LITERALS; IPs, MACs, e-mail addresses, Steam ids, Radicle node ids
# and serial numbers are found by their shape. Writes each file of PACK_SRCS to PACK_DESTS.
# Portable awk (no interval expressions, gensub or IGNORECASE), as the launcher uses.
# shellcheck disable=SC2016
redact='
# Replaces every case-insensitive occurrence of lit (lower case) in s with ph. A name of 5 or more
# characters goes wherever it appears (/media/aliceSSD); a shorter one only where no letter is
# next to it (bob_cache, bob2, but not kebob), or next to a / or \ (/media/bobSSD). A name made
# of hex digits is never cut out of a longer hex number.
function literal(s, lit, ph,    out, rest, i, before, after, hex, path, keep) {
  out = ""; rest = s
  hex = lit ~ /^[0-9a-f]+$/
  while ((i = index(tolower(rest), lit)) > 0) {
    before = i > 1 ? substr(rest, i - 1, 1) : (out == "" ? "" : substr(out, length(out), 1))
    after = substr(rest, i + length(lit), 1)
    path = before == "/" || before == "\\" || after == "/" || after == "\\"
    keep = hex && (before ~ /[0-9A-Fa-f]/ || after ~ /[0-9A-Fa-f]/)
    if (length(lit) < 5 && !path && ((lit ~ /^[a-z]/ && before ~ /[A-Za-z]/) || (lit ~ /[a-z]$/ && after ~ /[A-Za-z]/)))
      keep = 1
    if (keep) out = out substr(rest, 1, i + length(lit) - 1)
    else out = out substr(rest, 1, i - 1) ph
    rest = substr(rest, i + length(lit))
  }
  return out rest
}
function placeholder(kind, value,    key) {
  key = kind SUBSEP value
  if (!(key in seen)) seen[key] = "<" kind "-" (++count[kind]) ">"
  return seen[key]
}
function hexes(s) { return s ~ /^[0-9A-Fa-f]+$/ }
function ipv4(t,    p, n, i) {
  n = split(t, p, ".")
  if (n != 4) return 0
  for (i = 1; i <= 4; i++) if (p[i] !~ /^[0-9]+$/ || length(p[i]) > 3 || p[i] + 0 > 255) return 0
  return !(p[1] + 0 == 127 || p[1] + 0 == 0 || p[1] + 0 == 255)
}
# A dotted quad without a port (ctx: the lower-case text before it). Four-part version numbers
# have the same shape (title 1.0.2.1, DLSS 3.8.10.0), so a quad is kept when a version word comes
# before it, or when it reads as a version and is outside the private ranges: a first part below
# 32 and either a last part of 0 (a network, not a host) or every part below 32. That keeps about
# 0.1% of public addresses, mostly well-known ones such as 8.8.8.8; a quad after an address word
# (ip, addr, peer, host...) is always replaced.
function quad(t, ctx,    p, a, b, c, d) {
  split(t, p, "."); a = p[1] + 0; b = p[2] + 0; c = p[3] + 0; d = p[4] + 0
  if (ctx ~ /(^|[^a-z])(ip|ipv4|addr|address|inet|peer|host|server|client|remote|src|dst|gateway|gw|dns|nameserver)[ \t]*[:=]?[ \t]*$/)
    return placeholder("ip", t)
  if (a == 10 || (a == 172 && b >= 16 && b <= 31) || (a == 192 && b == 168) || (a == 169 && b == 254) || (a == 100 && b >= 64 && b <= 127))
    return placeholder("ip", t)
  if (ctx ~ /(^|[^a-z])(v|ver|version|build|driver|dll|so|exe)[ \t]*[:=]?[ \t]*["(]?$/)
    return t
  if (a < 32 && (d == 0 || (b < 32 && c < 32 && d < 32))) return t
  return placeholder("ip", t)
}
function mac(t,    p, n, i) {
  n = split(t, p, /[:-]/)
  if (n != 6 || length(t) != 17) return 0
  for (i = 1; i <= 6; i++) if (length(p[i]) != 2 || !hexes(p[i])) return 0
  return t !~ /^00[:-]00[:-]00[:-]00[:-]00[:-]00$/
}
# An IPv6 address with at least 3 groups, so that a::b in a code path is not one.
function ipv6(t,    p, n, i, groups) {
  if (t !~ /^[0-9A-Fa-f:]+$/) return 0
  n = split(t, p, ":")
  if (n < 3 || n > 8) return 0
  groups = 0
  for (i = 1; i <= n; i++) {
    if (length(p[i]) > 4) return 0
    if (p[i] != "") groups++
  }
  if (groups < 3) return 0
  if (index(t, "::") == 0) return n == 8
  return index(substr(t, index(t, "::") + 2), "::") == 0
}
function email(t,    at, local_part, domain) {
  at = index(t, "@")
  if (at < 2) return 0
  local_part = substr(t, 1, at - 1); domain = substr(t, at + 1)
  return local_part ~ /^[A-Za-z0-9._%+-]+$/ && domain ~ /^[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*\.[A-Za-z][A-Za-z]+$/
}
# Returns t replaced when all of it is an address or id, or "" when it is none.
function classify(t, ctx,    host, z) {
  if (index(t, "@") && email(t)) return placeholder("email", tolower(t))
  if (ipv4(t)) return quad(t, ctx)
  if (t ~ /^[0-9.]+:[0-9]+$/) {
    host = substr(t, 1, index(t, ":") - 1)
    if (ipv4(host)) return placeholder("ip", host) substr(t, length(host) + 1)
  }
  if (tolower(substr(t, 1, 7)) == "::ffff:" && ipv4(substr(t, 8))) return substr(t, 1, 7) placeholder("ip", substr(t, 8))
  if (mac(t)) return placeholder("mac", tolower(t))
  # A zone (fe80::1:2:3%wlan0) names only the network card.
  z = index(t, "%")
  if (z > 1 && ipv6(substr(t, 1, z - 1))) return placeholder("ip", tolower(substr(t, 1, z - 1))) substr(t, z)
  if (ipv6(t)) return placeholder("ip", tolower(t))
  if (t ~ /^7656119[0-9]+$/ && length(t) == 17) return placeholder("steam-id", t)
  return ""
}
# Classifies one token (a run of letters, digits and :.@_%+-) and returns it, replaced or not.
# A label in front (ip:, mailto:, uid:, player-) is kept and what follows it classified.
function token(t, ctx,    tail, pre, rest, r, q) {
  tail = ""
  while (t ~ /[.:_-]$/) { tail = substr(t, length(t)) tail; t = substr(t, 1, length(t) - 1) }
  pre = ""; rest = t
  while (rest != "") {
    r = classify(rest, ctx tolower(pre))
    if (r != "") return pre r tail
    # A dotted quad with something after it (192.168.1.5-eth0).
    if (match(rest, /^[0-9]+[.][0-9]+[.][0-9]+[.][0-9]+/) && substr(rest, RLENGTH + 1, 1) !~ /[0-9.]/) {
      q = substr(rest, 1, RLENGTH)
      if (ipv4(q)) return pre quad(q, ctx tolower(pre)) substr(rest, RLENGTH + 1) tail
    }
    if (!match(rest, /[:_+-]/)) break
    pre = pre substr(rest, 1, RSTART); rest = substr(rest, RSTART + 1)
  }
  if (match(t, /z6Mk[1-9A-HJ-NP-Za-km-z]+/) && RLENGTH == 48) {
    q = substr(t, RSTART, RLENGTH)
    if (q != keep_node)
      return substr(t, 1, RSTART - 1) placeholder("rad-node", q) substr(t, RSTART + RLENGTH) tail
  }
  return t tail
}
# The value after a key that names a serial number or an account (serial=X, Serial Number: X).
function keyed(s,    out, rest, v) {
  out = ""; rest = s
  while (match(tolower(rest), /(^|[^a-z0-9])(serial([ _-]?(number|no|num))?|steam_?id|shared_?id|account_?(id|name)|persona_?name)["]?[ \t]*[:=][ \t]*["]?/)) {
    out = out substr(rest, 1, RSTART + RLENGTH - 1)
    rest = substr(rest, RSTART + RLENGTH)
    if (match(rest, /^[^ \t,;)"]+/)) {
      v = substr(rest, 1, RLENGTH)
      if (v !~ /^<[a-z-]+(-[0-9]+)?>$/ && length(v) >= 4) {
        out = out placeholder("id", v)
        rest = substr(rest, RLENGTH + 1)
      }
    }
  }
  return out rest
}
# The Steam account number in a path (Steam/userdata/123456789/).
function userdata(s,    out, m, n) {
  out = ""
  while (match(s, "[Uu]serdata[/\\\\]+[0-9][0-9][0-9][0-9]+")) {
    m = substr(s, RSTART, RLENGTH); out = out substr(s, 1, RSTART - 1); s = substr(s, RSTART + RLENGTH)
    match(m, /[0-9]+$/)
    out = out substr(m, 1, RSTART - 1) placeholder("steam-account-id", substr(m, RSTART))
  }
  return out s
}
BEGIN {
  esc = sprintf("%c", 27)
  keep_node = ENVIRON["PACK_KEEP_NODE"]
  n = split(ENVIRON["PACK_LITERALS"], lines, "\n")
  for (i = 1; i <= n; i++) {
    tab = index(lines[i], "\t")
    if (tab == 0) continue
    v = tolower(substr(lines[i], tab + 1))
    if (v == "" || (v in ph)) continue
    ph[v] = substr(lines[i], 1, tab - 1)
    lits[++nlits] = v
  }
  # Longest first, so a home folder goes before the user name inside it.
  for (i = 2; i <= nlits; i++) {
    v = lits[i]
    for (j = i - 1; j >= 1 && length(lits[j]) < length(v); j--) lits[j + 1] = lits[j]
    lits[j + 1] = v
  }
  nsrc = split(ENVIRON["PACK_SRCS"], srcs, "\n")
  split(ENVIRON["PACK_DESTS"], dests, "\n")
  cur = 0
  keys = "serial|steam_?id|shared_?id|account_?(id|name)|persona_?name"
  candidate = "[0-9]+[.][0-9]+[.][0-9]+[.][0-9]+|[0-9A-Fa-f]*:[0-9A-Fa-f]*:[0-9A-Fa-f:]*|" \
              "[0-9A-Fa-f][0-9A-Fa-f]-[0-9A-Fa-f][0-9A-Fa-f]-[0-9A-Fa-f][0-9A-Fa-f]-|@[A-Za-z0-9-]+[.]|7656119[0-9]|z6Mk"
}
FNR == 1 {
  if (dest != "") close(dest)
  while (cur < nsrc && srcs[cur + 1] != FILENAME) cur++
  cur++
  dest = dests[cur]
}
{
  s = $0
  if (index(s, esc)) gsub(esc "\\[[0-9;]*[A-Za-z]", "", s)
  low = tolower(s)
  for (i = 1; i <= nlits; i++) {
    if (index(low, lits[i])) {
      s = literal(s, lits[i], ph[lits[i]])
      low = tolower(s)
    }
  }
  # Only runs that can be an address or an id are looked at, then widened to their whole token.
  out = ""
  while (match(s, candidate)) {
    a = RSTART; b = RSTART + RLENGTH
    while (a > 1 && substr(s, a - 1, 1) ~ /[A-Za-z0-9:.@_%+-]/) a--
    while (b <= length(s) && substr(s, b, 1) ~ /[A-Za-z0-9:.@_%+-]/) b++
    before = out substr(s, 1, a - 1)
    st = length(before) - 39
    out = before token(substr(s, a, b - a), tolower(substr(before, st < 1 ? 1 : st)))
    s = substr(s, b)
  }
  s = out s
  # After the tokens, so a Steam id gets the same placeholder with or without a key.
  if (tolower(s) ~ keys) s = keyed(s)
  if (index(s, "serdata")) s = userdata(s)
  print s > dest
}
'

# The line above the menu: the branch and commit checked out here, and whether larp.exe is a
# build of that commit. Nothing here asks the network.
header() {
  local head branch where="" state exe deploy=()
  head="$(git rev-parse -q --verify HEAD 2>/dev/null)" || head=""
  if [ -n "$head" ]; then
    branch="$(git symbolic-ref --quiet --short HEAD 2>/dev/null)" || branch=""
    case "$branch" in
      main) where="${cyan}main${off} ${dim}at ${head:0:7}${off}" ;;
      '') where="${yellow}no branch${off} ${dim}at ${head:0:7}${off}" ;;
      *) where="${magenta}$branch${off} ${dim}at ${head:0:7}, a test branch${off}" ;;
    esac
    find_exe
    if [ ! -f "$exe" ]; then
      state="${yellow}larp.exe is not built yet${off}"
    elif LC_ALL=C grep -aqF "larp-build-stamp:$head" "$exe" 2>/dev/null; then
      state="${green}larp.exe is up to date${off}"
    else
      state="${yellow}larp.exe is not a build of ${head:0:7}${off}"
    fi
    where="   $where ${dim}${sym_sep}${off} $state"
  fi
  printf '%s%s\n\n' "${bold}VIcious updater${off}" "$where" >&2
}

# Shows the menu and sets picked_action to the chosen action key, or "quit" for leaving, and
# menu_swap to the branch that the quick-switch row switches to.
menu() {
  local i branch swap_note="Switch to the released version and build it"
  branch="$(git symbolic-ref --quiet --short HEAD 2>/dev/null)" || branch=""
  menu_swap=main
  if [ "$branch" = main ]; then
    menu_swap="$quick_branch"
    swap_note="Switch to the newest test patches and build them"
  fi
  pick_label=("Update and build")
  pick_plain=("Get the newest version and build it")
  menu_actions=("update")
  if [ -n "$menu_swap" ]; then
    pick_label+=("Switch to $menu_swap")
    pick_plain+=("$swap_note")
    menu_actions+=("swap")
  fi
  pick_label+=("Branches" "Check for updates" "Pack logs" "Update only" "Rebuild" "Quit")
  pick_plain+=("See what each branch has and switch to one"
               "Only look; nothing is changed"
               "Logs of the last play session, for a bug report"
               "Get the newest version without building it"
               "Update, and build even if larp.exe is current"
               "")
  menu_actions+=("branches" "check" "pack" "no-build" "rebuild" "quit")
  pick_note=() pick_desc=() pick_title="" pick_foot=""
  for i in "${!pick_plain[@]}"; do
    pick_note[i]="${dim}${pick_plain[i]}${off}"
  done
  if ! pick 0 choose quit; then
    # A number that is not in the list is asked for again.
    until pick_numbered quits; do :; done
  fi
  if [ "$picked" -lt 0 ] || [ "${menu_actions[picked]}" = quit ]; then
    picked=-1
    picked_action="quit"
  else
    picked_action="${menu_actions[picked]}"
    # The list is gone from the screen; this heading says what was chosen.
    printf '%s\n' "${bold}${cyan}${sym_head}${off}${bold}${pick_label[picked]}${off}" >&2
  fi
}

# Throws away the keys pressed so far, and those of the next $1 seconds: they are not an answer
# to what is shown next.
drop_keys() {
  local key
  while IFS= read -rsn1 -t "$1" key; do :; done
}

# Waits, when an action from the menu has ended, for Enter (back to the menu) or q (leave), with
# the result of the action still on the screen. Returns 1 to leave. Where the menu was a
# numbered list, the answer is typed and ended with Enter here too.
back_to_menu() {
  local key reply
  drop_keys 0.01
  if [ "$ui_keys" = 0 ] || [ "$pick_typed" = 1 ]; then
    read -rp "Press Enter for the menu, or q and Enter to quit. " reply || return 1
    case "$reply" in q|Q) return 1 ;; esac
    return 0
  fi
  printf '  %s' "${dim}Enter menu $sym_sep q quit${off}" >&2
  while true; do
    read_key
    case "$key" in
      enter)
        printf '\r\e[K' >&2
        # A second Enter right behind the first would choose the first row of the menu.
        drop_keys 0.2
        return 0
        ;;
      back) echo >&2; return 1 ;;
    esac
  done
}

# Started without arguments from a file manager, the script opens a terminal for its menu.
start() {
  self_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)" || exit 1
  if [ $# -eq 0 ] && [ ! -t 0 ] && [ ! -t 1 ] && [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then
    local term cmd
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

  ui_setup
  if [ $# -gt 0 ] || [ ! -t 0 ]; then
    main "$@"
    return
  fi

  local picked picked_action status menu_swap menu_actions=()
  menu_mode=1
  trap cleanup EXIT
  cd -- "$self_dir" || exit 1
  while true; do
    # Every time: the branch or the build may have changed, and a long result or branch list may
    # have pushed the line off the screen.
    header
    menu
    # Each runs in a subshell, where main's set -e stays in force, and on its own line: after || or
    # in an if, set -e would be off.
    case "$picked_action" in
      update) (main) ;;
      swap) (main --switch "$menu_swap") ;;
      branches) (main --switch) ;;
      check) (main --check) ;;
      pack) (main --pack-logs) ;;
      no-build) (main --no-build) ;;
      rebuild) (main --rebuild) ;;
      *) exit 0 ;;
    esac
    status=$?
    echo >&2
    # Leaving the branch list goes straight back to the menu. Anything else stays on the screen
    # until a key is pressed, which also keeps open the window of a terminal that a file manager
    # opened: it closes when the script ends.
    if [ "$picked_action" != branches ] || [ "$status" != "$menu_again" ]; then
      back_to_menu || break
    fi
  done
  exit "$status"
}

start "$@"; exit
