#!/usr/bin/env bash
# Updates this checkout to the newest published larp and builds it, or switches it to a test branch.
# Without arguments it shows a menu, and opens a terminal for it when started from a file manager.

usage="usage: ./update.sh [--yes | --check | --no-build | --rebuild] [--switch [BRANCH] | --list-branches]
  --yes            update and build without the menu
  --check          only report whether an update is waiting (exit 10 if one is)
  --no-build       update without building
  --rebuild        update and build even if larp.exe is already current
  --list-branches  list the branches you can switch to, with what each is for
  --switch         choose a branch to switch to from a numbered list
  --switch BRANCH  switch to BRANCH (main, or a test branch such as xid109-rt), update it and build it"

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

  local check=0 build=1 rebuild=0 list=0 switching=0 want=""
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
      -h|--help) echo "$usage"; return 0 ;;
      *) echo "$usage" >&2; return 1 ;;
    esac
    shift
  done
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

menu() {
  local options=("Update and build" "Check for updates" "Update without building" "Rebuild"
                 "Switch to another branch" "Quit")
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
    *) exit 0 ;;
  esac
  status=$?
  read -rp "Press Enter to close. "
  exit "$status"
fi
