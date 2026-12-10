#!/usr/bin/env bash
# Updates this checkout to the newest published larp and builds it, switches it to a test branch,
# or packs the logs of the last play session for a bug report.
# Without arguments it shows a menu, and opens a terminal for it when started from a file manager.

usage="usage: ./update.sh [--yes | --check | --no-build | --rebuild] [--switch [BRANCH] | --list-branches]
       ./update.sh --pack-logs [--sessions N] [--dir DIR] [--out DIR]
  --yes            update and build without the menu
  --check          only report whether an update is waiting (exit 10 if one is)
  --no-build       update without building
  --rebuild        update and build even if larp.exe is already current
  --list-branches  list the branches you can switch to, with what each is for
  --switch         choose a branch to switch to from a numbered list
  --switch BRANCH  switch to BRANCH (main, or a test branch such as xid109-rt), update it and build it
  --pack-logs      pack the logs of the last play session, crash reports and a system summary for a bug
                   report, with your user name, host name and other identifiers replaced
    --sessions N   include the last N play sessions (default 1)
    --dir DIR      the folder the game was started from, holding logs/, data/ and options.ini
                   (default: this folder)
    --out DIR      where to write the report (default: DIR/logs)"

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
# issue is a Radicle issue id, or empty. The description may hold | characters. Lines starting
# with # are comments. A line without a name and a |, or with another status, is left out with
# a warning naming its line. Keep the two BRANCH_LIST lines as they are.
: <<'BRANCH_LIST'
main | stable | | The released version. Play this unless a maintainer asked you to test a branch.
experimental | active | | A community performance and fidelity patch (Radicle patch 8818936), minus the four changes its review held back: faster GPU barriers, shader translation and ray-traced replacement shaders, an HDR fix for DLSS frame generation, steadier play on cards with little VRAM. Run in game by its author on NVIDIA only; AMD and Intel reports wanted.
experimental-plus | active | | experimental plus the four held-back changes of patch 8818936 (VRAM ticket counter and narrower barriers for card copy checks, fast-trace ray-tracing structure builds, cached ray-tracing heap checks, DLSS reactive mask). Review found possible GPU faults and stale reads in these; try it only if experimental runs well for you.
fix/chapter3-gpu-faults | active | | AMD cards: GPU faults in a Chapter 3 mission. Pixel shaders read descriptor heap indices from the first live lane on every AMD card, not only RDNA 2, and the translator recognises more waterfall loops.
fix/xid109-rt | active | 4248f7b | NVIDIA under Wine: the Xid 109 hang at a mission stage. Ray-tracing structures that take updates are kept whole, and one barrier separates the position copies from the builds.
nvidia-test | retired | 7ff20a8 | Merged into main: its exact wave32 forms of the shadow and reflection passes are on main.
fix/nvidia-cache-v4 | retired | | Merged into main (025212c): NVIDIA's shader cache is kept in the format that indexes past 4 GiB.
BRANCH_LIST
# --------------------------------- End of branch list ---------------------------------

# Everything runs inside main so a pull that replaces this file cannot affect the running script.
main() {
  set -euo pipefail
  cd -- "$(dirname -- "${BASH_SOURCE[0]}")"

  local rid="${LARP_UPDATE_RID:-z2tadPKSM3uTodtWFW6Fxwco7aksS}"
  local nid="${LARP_UPDATE_NID:-z6Mktgk3MTN39VLnQLE9cNy8kUji8gfwe364xPKrG63n8xRD}"
  local url="${LARP_UPDATE_URL:-https://iris.radicle.network/$rid.git}"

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
      echo "error: --pack-logs goes alone (with --sessions, --dir and --out)" >&2
      return 1
    fi
    pack_logs "${sessions:-1}" "${pack_dir:-$PWD}" "$pack_out"
    return
  elif [ -n "$sessions$pack_dir$pack_out" ]; then
    echo "error: --sessions, --dir and --out go with --pack-logs" >&2
    return 1
  fi
  if [ "$check" = 1 ] && [ "$switching" = 1 ]; then
    echo "error: --check and --switch do not go together" >&2
    return 1
  fi
  if [ "$list" = 1 ] && [ "$switching" = 1 ]; then
    echo "error: --list-branches and --switch do not go together" >&2
    return 1
  fi

  local branch=""
  branch="$(git symbolic-ref --quiet --short HEAD)" || branch=""
  if [ -z "$branch" ] && [ "$list" = 0 ] && [ "$switching" = 0 ]; then
    echo "error: no branch is checked out; to get back on main, run: ./update.sh --switch main" >&2
    return 1
  fi

  export GIT_TERMINAL_PROMPT=0
  # What fetch_published found for each branch, and the state of the one rad sync it runs.
  local -A published=() checked_on=() behind=()
  local synced=0 seeds=0

  # The branch list always comes from the published main, so a checkout on an old test branch
  # still sees the current list and descriptions.
  local reg_name=() reg_status=() reg_issue=() reg_desc=() found=-1 listed=0
  if [ "$list" = 1 ] || [ "$switching" = 1 ] || [ "$branch" != main ]; then
    if ! fetch_published main; then
      if [ "$list" = 1 ] || [ "$switching" = 1 ]; then
        echo "error: could not read the branch list: main could not be fetched from Radicle or $url" >&2
        return 1
      fi
      echo "warning: could not read the branch list (main could not be fetched); updating $branch anyway" >&2
    else
      if [ -n "${behind[main]}" ] && { [ "$list" = 1 ] || [ "$switching" = 1 ]; }; then
        echo "warning: the branch list may be out of date: ${behind[main]}. If a branch is missing, run this again later." >&2
      fi
      if read_registry "${published[main]}"; then
        listed=1
      elif [ "$list" = 1 ] || [ "$switching" = 1 ]; then
        echo "error: the branch list is not published yet: the update.sh of the published main (${published[main]:0:7}) has none" >&2
        return 1
      fi
    fi
  fi

  if [ "$list" = 1 ]; then
    echo "Branches on main at ${published[main]:0:7} (* = checked out here):"
    print_branches 0
    echo "Switch with: ./update.sh --switch NAME (the part after the last / is enough)"
    return 0
  fi

  # target is the branch to update: the checked-out one, or the one to switch to (then from is
  # the commit checked out before).
  local from="" target="$branch" retired=0
  if [ "$switching" = 1 ]; then
    if [ -z "$want" ]; then
      choose_branch || return 1
      if [ -z "$want" ]; then
        echo "Nothing was changed."
        return 0
      fi
    fi
    find_branch "$want" || return 1
    local name="${reg_name[found]}" status="${reg_status[found]}" desc="${reg_desc[found]}"
    case "$status" in
      retired)
        echo "$name is retired: $desc"
        if [ "$branch" = main ]; then
          return 1
        elif ! [ -t 0 ] || ! confirm "Switch to main instead?"; then
          echo "To switch to main: ./update.sh --switch main"
          return 1
        fi
        name=main
        ;;
      unpublished)
        echo "$name is not available yet: $desc"
        return 1
        ;;
    esac

    if [ "$name" = "$branch" ]; then
      echo "Already on $name; updating it."
    else
      if ! check_clean "switching would carry them over to $name"; then
        return 1
      fi
      if ! fetch_published "$name"; then
        echo "error: could not fetch $name from Radicle or $url" >&2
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
          echo "note: $branch is retired: ${reg_desc[found]}"
          echo "note: it gets no more fixes. Switch back with: ./update.sh --switch main"
          ;;
        *) echo "On the test branch $branch: ${reg_desc[found]}" ;;
      esac
    else
      echo "On $branch, which is not in the branch list on main."
    fi
  fi

  if [ -z "${published[$target]+set}" ] && ! fetch_published "$target"; then
    if [ "$retired" = 1 ]; then
      echo "error: $target is no longer published. Switch back with: ./update.sh --switch main" >&2
    else
      echo "error: could not check for updates: $target could not be fetched from Radicle or $url" >&2
    fi
    return 1
  fi
  local new="${published[$target]}" from_source="${checked_on[$target]}" mirror_newer="${behind[$target]}"
  local old move=create
  old="$(git rev-parse -q --verify "refs/heads/$target^{commit}")" || old=""
  # Everything is decided before anything moves, so a refusal leaves the checkout as it was.
  if [ -n "$old" ] && ! plan_update; then
    [ -z "$from" ] || echo "Nothing was changed; you are still on ${branch:-the commit you had checked out}." >&2
    return 1
  fi
  if [ "$check" = 1 ]; then
    [ "$move" = none ] || return 10
    return 0
  fi

  if [ "$move" != none ] || [ -n "$from" ]; then
    local before goal="$new" changed=()
    before="$(git rev-parse HEAD)"
    [ "$move" != none ] || goal="$old"
    if ! move_branch; then
      if [ -n "$from" ]; then
        echo "error: could not switch to $target; move aside the files listed above and run it again." >&2
        echo "Nothing was changed; you are still on ${branch:-the commit you had checked out}." >&2
      else
        echo "error: update not applied; move aside the files listed above and run it again" >&2
      fi
      return 1
    fi
    if [ "$(git rev-parse HEAD)" != "$goal" ]; then
      echo "error: $target is not at ${goal:0:7} after the update" >&2
      return 1
    fi
    mapfile -d '' changed < <(git diff -z --name-only "$before" "$goal")
    if [ "${#changed[@]}" -gt 0 ] && ! git --literal-pathspecs diff --quiet "$goal" -- "${changed[@]}"; then
      echo "error: updated files on disk do not match ${goal:0:7}" >&2
      return 1
    fi
    [ "$move" = none ] || git update-ref "refs/larp-update/$target" "$new"
    case "$move" in
      create)
        echo "Switched to $target at ${new:0:7} (checked on $from_source)."
        if [ -n "$mirror_newer" ]; then
          echo "warning: $mirror_newer; run ./update.sh again later for it." >&2
        fi
        ;;
      none) echo "Switched to your $target (at ${old:0:7})." ;;
      *)
        if [ -n "$from" ]; then
          echo "Switched to $target and updated it to ${new:0:7}."
        else
          echo "Updated $target to ${new:0:7}."
        fi
        if [ "$move" = reset ]; then
          echo "The commits $target had before stay reachable as ${old:0:7} (see git reflog)."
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
      echo "note: $target translates shaders differently from the branch you left, so its first launch translates them again: loading takes longer and there is some stutter until the caches fill. The other branch's translations are kept for at least a week, so switching back stays fast."
    fi
    if [ "$target" = main ]; then
      :
    elif grep -q -e '--switch' update.sh; then
      echo "To go back: ./update.sh --switch main"
    else
      echo "This branch's update.sh cannot switch branches yet. To go back: git checkout main && ./update.sh"
    fi
  fi
  if [ "$build" = 0 ]; then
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

# Fetches the published commit of branch $1 into main's published[$1], where it was checked into
# checked_on[$1], and into behind[$1] a newer commit the mirror has that the Radicle seeds did not.
# Returns 1 when the branch could be fetched from nowhere.
fetch_published() {
  local name="$1" ref="refs/heads/$1" new="" from="" stored="" mirror_ref=""
  if command -v rad >/dev/null; then
    if [ "$synced" = 0 ]; then
      synced=1
      echo "Checking Radicle seeds..."
      # rad sync exits 0 even when no seed answered, and it has no overall deadline,
      # so bound it and count the seeds it says it fetched from.
      local out
      out="$(limit 45 rad sync --fetch --replicas 3 "rad:$rid" 2>&1)" || true
      seeds="$(LC_ALL=C grep -c '^🌱 Fetched from ' <<< "$out")" || true
      if [ "$seeds" -gt 0 ]; then
        :
      elif [ -n "$out" ]; then
        echo "No Radicle seed answered. rad sync said:"
        tail -n 3 <<< "$out" | sed 's/^/  /'
      else
        echo "No Radicle seed answered."
      fi
    fi
    # Local Radicle storage is signed, but only as new as the seeds it last fetched from.
    if git fetch -q --no-tags "rad://$rid" "$ref" 2>/dev/null; then
      stored="$(git rev-parse FETCH_HEAD)"
      mirror_ref="$ref"
    elif git fetch -q --no-tags "rad://$rid/$nid" "$ref" 2>/dev/null; then
      stored="$(git rev-parse FETCH_HEAD)"
      mirror_ref="refs/namespaces/$nid/$ref"
    fi
    if [ "$seeds" -gt 0 ] && [ -n "$stored" ]; then
      from="Radicle, $seeds seed(s)"
      new="$stored"
    elif [ "$seeds" -gt 0 ]; then
      echo "Radicle has no $name."
    fi
  elif [ "$synced" = 0 ]; then
    synced=1
    echo "rad is not installed."
  fi
  if [ -z "$from" ]; then
    # Unlike Radicle refs, nothing checks the mirror's signatures.
    echo "Checking $url for $name instead (not signature-checked)..."
    local rc=0 tip
    limit 120 git fetch -q --no-tags "$url" "$ref" 2>/dev/null || rc=$?
    # 124 and 137 mean the time limit ran out.
    if [ "$rc" != 0 ] && [ "$rc" != 124 ] && [ "$rc" != 137 ]; then
      rc=0
      limit 120 git fetch -q --no-tags "$url" "refs/namespaces/$nid/$ref" 2>/dev/null || rc=$?
    fi
    mirror_ref=""
    tip="$(git rev-parse -q --verify "refs/heads/$name^{commit}")" || tip=""
    # A sync cut short by the time limit can still have stored a newer signed copy.
    if [ "$rc" = 0 ]; then
      from="$url"
      new="$(git rev-parse FETCH_HEAD)"
      if [ -n "$stored" ] && [ "$stored" != "$new" ] && git merge-base --is-ancestor "$new" "$stored"; then
        from="Radicle storage, newer than $url"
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
    local listing="" sha refname mirror=""
    listing="$(limit 10 git ls-remote "$url" "$mirror_ref" 2>/dev/null)" || listing=""
    while read -r sha refname; do
      if [ "$refname" = "$mirror_ref" ]; then
        mirror="$sha"
      fi
    done <<< "$listing"
    if [ -n "$mirror" ] && [ "$mirror" != "$new" ] &&
       ! { git cat-file -e "$mirror^{commit}" 2>/dev/null && git merge-base --is-ancestor "$mirror" "$new"; }; then
      late="$url has ${mirror:0:7}, which the Radicle seeds did not have"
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
  local own last=""
  if [ "$target" != main ]; then
    last="$(git rev-parse -q --verify "refs/larp-update/$target")" || last=""
  fi
  if git merge-base --is-ancestor "$new" "$old"; then
    move=none
    # A test branch the maintainer moved back to an older commit: take it when every commit it
    # drops is one update.sh put here, and both the seeds and the mirror say so.
    if [ "$new" != "$old" ] && [ -n "$last" ] && [ -z "$mirror_newer" ] &&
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
        echo "error: could not confirm that $target is current: $mirror_newer." >&2
        echo "The seeds may not have it yet; run ./update.sh again later." >&2
        return 1
      elif [ "$new" = "$old" ]; then
        echo "Up to date ($target at ${old:0:7}, checked on $from_source)."
        git update-ref "refs/larp-update/$target" "$new"
      else
        echo "Local $target is $(git rev-list --count "$new..$old") commit(s) ahead of the published ${new:0:7} (checked on $from_source); nothing to update."
      fi
      if [ -n "$mirror_newer" ]; then
        echo "warning: $mirror_newer; run ./update.sh again later for it." >&2
      fi
      return 0
    fi
  elif git merge-base --is-ancestor "$old" "$new"; then
    move=ff
  elif [ "$target" = main ]; then
    echo "error: local main has diverged from the published ${new:0:7}; rebase it by hand" >&2
    return 1
  else
    # Test branches get rebased and force-pushed. Commits that update.sh put here, or that a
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
  if [ "$move" = ff ]; then
    echo "Update on $from_source: ${old:0:7} -> ${new:0:7}"
    git --no-pager log -n 20 --format='  %h %s' "$old..$new"
  elif git merge-base --is-ancestor "$new" "$old"; then
    echo "Update on $from_source: the maintainer moved $target back, ${old:0:7} -> ${new:0:7}, dropping:"
    git --no-pager log -n 20 --format='  %h %s' "$new..$old"
  else
    echo "Update on $from_source: the maintainer rewrote $target, ${old:0:7} -> ${new:0:7}"
    git --no-pager log -n 20 --format='  %h %s' "$old..$new"
  fi
  if [ -n "$mirror_newer" ]; then
    echo "warning: $mirror_newer; run ./update.sh again later for it." >&2
  fi
}

# Explains that local target has $1 commits of the tester's own that the published one lacks, given
# $2, the published commit update.sh last put there.
own_commits() {
  local what="was rewritten (now ${new:0:7})" keep="my-${target##*/}"
  if [ -n "$2" ] && git merge-base --is-ancestor "$2" "$new"; then
    what="moved on to ${new:0:7}"
  fi
  echo "error: the published $target $what, and local $target has $1 commit(s) of its own, so it was left as it is." >&2
  echo "To keep them on a branch of their own and take the published $target:" >&2
  if [ -n "$from" ]; then
    echo "  git branch $keep $target && git branch -f $target ${new:0:7} && ./update.sh --switch $target" >&2
  else
    echo "  git branch $keep && git reset --keep ${new:0:7}" >&2
  fi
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

# Reads the branch list in the update.sh of commit $1 into main's reg_name, reg_status, reg_issue
# and reg_desc. Lines that do not fit the format are left out with a warning that names them.
# Returns 1 when that update.sh has no list.
read_registry() {
  local text line n=0 inside=0 name status issue desc
  text="$(git show "$1:update.sh" 2>/dev/null)" || return 1
  while IFS= read -r line; do
    n=$((n + 1))
    # \r comes from an editor that saved the file with Windows line ends.
    line="${line//$'\r'/}"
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
      echo "warning: the branch list leaves out update.sh line $n: it does not start with a branch name and a |: $line" >&2
      continue
    fi
    case "$status" in
      stable|active|retired|unpublished) ;;
      *)
        echo "warning: the branch list leaves out update.sh line $n ($name): its status '$status' is not stable, active, retired or unpublished" >&2
        continue
        ;;
    esac
    reg_name+=("$name")
    reg_status+=("$status")
    reg_issue+=("$issue")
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
        echo "error: '$want' could be ${reg_name[found]} or ${reg_name[i]}; give the full name" >&2
        return 1
      fi
      found=$i
    fi
  done
  if [ "$found" -lt 0 ]; then
    echo "error: there is no branch '$want' in the list. These are the branches:" >&2
    print_branches 0 >&2
    return 1
  fi
}

# Prints the branch list; with $1 = 1 the branches that can be switched to are numbered.
print_branches() {
  local i n=0 mark label status
  for i in "${!reg_name[@]}"; do
    mark=" "
    [ "${reg_name[i]}" != "$branch" ] || mark="*"
    case "${reg_status[i]}" in
      unpublished) status="not published yet" ;;
      *) status="${reg_status[i]}" ;;
    esac
    [ -z "${reg_issue[i]}" ] || status="$status, issue ${reg_issue[i]}"
    label="   "
    if [ "$1" = 1 ]; then
      case "${reg_status[i]}" in
        stable|active) n=$((n + 1)); label="$(printf '%2d)' "$n")" ;;
      esac
    fi
    printf '%s %s %-26s %s\n' "$mark" "$label" "${reg_name[i]}" "$status"
    printf '       %s\n' "${reg_desc[i]}"
  done
}

# Asks which branch to switch to and sets main's want to it, or leaves it empty when cancelled.
choose_branch() {
  if ! [ -t 0 ]; then
    echo "error: name the branch: ./update.sh --switch BRANCH (./update.sh --list-branches lists them)" >&2
    return 1
  fi
  echo "Branches on main at ${published[main]:0:7} (* = checked out here):"
  print_branches 1
  local choice i n=0
  read -rp "Switch to which number? (Enter cancels) " choice || choice=""
  [ -n "$choice" ] || return 0
  for i in "${!reg_name[@]}"; do
    case "${reg_status[i]}" in
      stable|active)
        n=$((n + 1))
        if [ "$choice" = "$n" ]; then
          want="${reg_name[i]}"
          return 0
        fi
        ;;
    esac
  done
  echo "error: there is no number $choice in the list" >&2
  return 1
}

# Stops (returns 1) when files git tracks have changes, with $1 saying why that matters.
check_clean() {
  local changes line
  changes="$(git status --porcelain --untracked-files=no)"
  [ -n "$changes" ] || return 0
  echo "error: these files have changes of yours, and $1:" >&2
  while IFS= read -r line; do
    echo "  $line" >&2
  done <<< "$changes"
  echo "Nothing was changed. Put your changes aside first with: git stash push -m 'my changes'" >&2
  echo "(and bring them back later with: git stash pop), or undo them with: git checkout -- FILE" >&2
  return 1
}

# Asks a yes/no question on the terminal.
confirm() {
  local reply
  read -rp "$1 [y/N] " reply || reply=""
  case "$reply" in y|Y|yes|Yes) return 0 ;; *) return 1 ;; esac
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
    echo "error: --sessions takes a number of 1 or more" >&2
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
    echo "error: there are no play logs (play-*.log) in $dir/logs; start the game with ./start.sh first, or name its folder with --dir" >&2
    return 1
  fi
  local newest="${logs[0]}" oldest="${logs[-1]}"

  local stamp name report
  stamp="$(date +%Y%m%d-%H%M%S)"
  name="larp-report-$stamp"
  report="$out/$name"
  if [ -e "$report" ]; then
    echo "error: $report already exists" >&2
    return 1
  fi
  # Not local: the trap runs after the function has returned.
  pack_work="$(mktemp -d)"
  trap 'rm -rf -- "$pack_work"' EXIT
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

  echo "Included (pseudonymised):"
  (cd -- "$report" && find . -type f -printf '  %P (%s bytes)\n' | sort)
  echo "Archive: $out/$name.tar.gz ($(du -h -- "$out/$name.tar.gz" | cut -f1))"
  echo "Summary to paste: $summary ($(wc -c < "$summary") bytes)"
  echo "The same files, unpacked: $report/"
  echo
  echo "Before sharing, look them over. Your user name, home folder, host name, machine id, IP and MAC"
  echo "addresses, e-mail addresses, Steam and Radicle ids and serial numbers found in them are replaced by"
  echo "placeholders such as <user> or <ip-1>, but no automatic check catches everything. Not included:"
  echo "saves, memory dumps (.dmp), shader caches, binaries and game files."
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
  if command -v rad >/dev/null; then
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

# Says how to get the report onto a Radicle issue, from what the installed rad can do.
share_help() {
  local summary="$1" archive="$2"
  echo "To share it on a Radicle issue:"
  if command -v rad >/dev/null; then
    local help
    help="$(limit 10 rad issue comment --help 2>/dev/null)" || help=""
    if grep -q -i -E -e '--(attach|embed|file)' <<< "$help"; then
      echo "  - Your rad ($(rad --version 2>/dev/null | head -n 1)) can attach files to a comment; see: rad issue comment --help"
    else
      echo "  - Your rad ($(rad --version 2>/dev/null | head -n 1)) cannot attach files: rad issue comment takes text only."
    fi
  else
    echo "  - The Radicle CLI is not installed here; comment from a Radicle client or the web."
  fi
  echo "  - Paste the summary as a comment (it is short enough for one, and its logs are in code blocks):"
  echo "      rad issue comment ISSUE_ID -m \"\$(cat '$summary')\""
  echo "  - For the full logs: attach $archive if your Radicle client can attach files to a comment."
  echo "    Otherwise put the unpacked log on https://pastebin.com (Paste Exposure: Unlisted), which takes up to"
  echo "    512 KB a paste (split a longer one with: split -b 500k FILE part-), and link it in the comment."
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

menu() {
  local options=("Update and build" "Check for updates" "Update without building" "Rebuild"
                 "Switch to another branch" "Pack logs for a bug report" "Quit")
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
    4) (main --switch) ;;
    5) (main --pack-logs) ;;
    *) exit 0 ;;
  esac
  status=$?
  read -rp "Press Enter to close. "
  exit "$status"
fi
