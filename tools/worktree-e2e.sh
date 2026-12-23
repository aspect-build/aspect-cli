#!/usr/bin/env bash
#
# End-to-end checks for `aspect worktree`: the command-level flows the AXL unit
# suites cannot reach, because they need several CLI processes, sessions that
# stop and resume, and clones that move.
#
# Everything runs in a scratch HOME against a local bare remote, so nothing on
# the machine is touched. Each call runs under `env -i` with an explicit Claude
# Code session (`CLAUDECODE`, `CLAUDE_CODE_SESSION_ID`, `CLAUDE_PID` pointing at
# a `sleep` this script owns), so identity is the same on a laptop, inside an
# agent, and on CI. Assertions are on exit status and the `--output=json`
# document, never on prose.
#
# Run: ./tools/worktree-e2e.sh [path-to-aspect-cli]
set -euo pipefail

CLI="${1:-aspect-cli}"
CLI="$(command -v "$CLI" || echo "$CLI")"
CLI="$(realpath "$CLI")"

ROOT="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/worktree-e2e.XXXXXX")"
ROOT="$(cd "$ROOT" && pwd -P)"
H="$ROOT/home"
SLEEPS=()
# The scratch tree is kept when the run fails, as the evidence of why.
cleanup() {
    local status=$?
    for pid in "${SLEEPS[@]}"; do kill "$pid" 2>/dev/null || true; done
    if [[ "$status" -eq 0 && "${FAILED:-0}" -eq 0 ]]; then
        rm -rf "$ROOT"
    else
        echo "kept $ROOT for inspection" >&2
    fi
}
trap cleanup EXIT
mkdir -p "$H"

FAILED=0
pass() { echo "  ok   $1"; }
fail() {
    echo "  FAIL $1" >&2
    FAILED=$((FAILED + 1))
}
check() { # label, actual, expected
    if [[ "$2" == "$3" ]]; then pass "$1"; else fail "$1: got '$2', want '$3'"; fi
}
section() { echo "--- $1"; }

git_env=(GIT_AUTHOR_NAME=e2e GIT_AUTHOR_EMAIL=e2e@example.test GIT_COMMITTER_NAME=e2e GIT_COMMITTER_EMAIL=e2e@example.test)
g() { env -i HOME="$H" PATH="$PATH" "${git_env[@]}" git "$@"; }

# A live process standing in for a session's harness, its pid in $SESSION_PID.
# Not a `$(...)`: the `sleep` would hold the substitution's pipe open, and its
# pid would never reach SLEEPS for the cleanup.
new_session() {
    sleep 3600 >/dev/null 2>&1 &
    SESSION_PID=$!
    SLEEPS+=("$SESSION_PID")
}

# Stop a session's process, as a crash or a closed terminal would.
end_session() {
    kill "$1" 2>/dev/null || true
    wait "$1" 2>/dev/null || true
}

# `aspect worktree <args>` as session $1 (process $2), in the current directory.
as() {
    local sid="$1" pid="$2"
    shift 2
    env -i HOME="$H" PATH="$PATH" DO_NOT_TRACK=1 "${git_env[@]}" \
        CLAUDECODE=1 CLAUDE_CODE_SESSION_ID="$sid" CLAUDE_PID="$pid" \
        "$CLI" worktree "$@"
}

# The `--output=json` document of a call, whatever its exit status.
json() {
    as "$@" --output=json 2>/dev/null || true
}

# The `error` token of a call, or "ok".
outcome() {
    json "$@" | jq -r '.error // "ok"'
}

# --- a repository --------------------------------------------------------
g init -q --bare -b main "$ROOT/remote.git"
g clone -q "$ROOT/remote.git" "$ROOT/repo" 2>/dev/null
cd "$ROOT/repo"
echo hi >README
printf '*.log\n' >.gitignore
g add -A
g commit -qm init
g push -q origin HEAD:main 2>/dev/null

A=sessA
new_session
A_PID="$SESSION_PID"
B=sessB
new_session
B_PID="$SESSION_PID"

section "a worktree's life: add, work, release, reuse"
doc="$(json "$A" "$A_PID" add feat/a --create=origin/main)"
slot="$(jq -r .slot <<<"$doc")"
path="$(jq -r .path <<<"$doc")"
check "add --create gives a slot" "$([[ -d "$path" ]] && echo yes)" "yes"
g -C "$path" commit -q --allow-empty -m work
g -C "$path" push -q -u origin feat/a 2>/dev/null
check "release" "$(outcome "$A" "$A_PID" release feat/a)" "ok"
check "the slot is free" "$(json "$A" "$A_PID" list | jq -r --arg s "$slot" '[.pools[].slots[] | select(.slot == $s)][0].state')" "free"
doc="$(json "$A" "$A_PID" add feat/a)"
check "the branch comes back to its slot" "$(jq -r .slot <<<"$doc")" "$slot"
check "reused_from names it" "$(jq -r .reused_from <<<"$doc")" "feat/a"

section "inspect: the slot named, or the one you are in"
doc="$(json "$A" "$A_PID" inspect feat/a)"
check "named from the clone" "$(jq -r '.slot.slot + " " + (.in_worktree | tostring)' <<<"$doc")" "$slot false"
doc="$(cd "$path" && json "$A" "$A_PID" inspect)"
check "unnamed from inside it" "$(jq -r '.branch + " " + (.in_worktree | tostring)' <<<"$doc")" "feat/a true"
check "another session may read it" "$(json "$B" "$B_PID" inspect feat/a | jq -r .held_by_this_session)" "false"
check "unnamed in the clone is an answer" "$(json "$A" "$A_PID" inspect | jq -r .location)" "clone"
check "a name nothing answers to" "$(outcome "$A" "$A_PID" inspect no/such)" "no_such_worktree"

section "release from inside the slot, naming nothing"
check "outside any slot, there is nothing to release" "$(outcome "$A" "$A_PID" release)" "no_such_worktree"
mkdir -p "$path/sub/dir"
doc="$(cd "$path/sub/dir" && json "$A" "$A_PID" release)"
check "from a subdirectory, the slot it is in" "$(jq -r '.released + " " + (.cwd_removed | tostring)' <<<"$doc")" "feat/a true"
json "$A" "$A_PID" add feat/a >/dev/null

section "work is protected; ignored files are not work"
echo wip >"$path/wip.txt"
check "uncommitted work refuses release" "$(outcome "$A" "$A_PID" release feat/a)" "worktree_dirty"
rm "$path/wip.txt"
echo log >"$path/build.log"
check "an ignored file does not" "$(outcome "$A" "$A_PID" release feat/a)" "ok"
check "a free slot inspects, with no checkout" "$(json "$A" "$A_PID" inspect "$slot" | jq -r '.slot.state + " [" + .head + "]"')" "free []"

section "commits a detached HEAD left behind"
doc="$(json "$A" "$A_PID" add main --detach)"
dslot="$(jq -r .slot <<<"$doc")"
dpath="$(jq -r .path <<<"$doc")"
g -C "$dpath" commit -q --allow-empty -m lost
tip="$(g -C "$dpath" rev-parse HEAD)"
g -C "$dpath" checkout -q --detach HEAD~1
doc="$(json "$A" "$A_PID" release "$dslot")"
check "release refuses" "$(jq -r .error <<<"$doc")" "unreferenced_commits"
check "and names the tip" "$(jq -r '.tips[0]' <<<"$doc")" "$tip"
g branch kept "$tip"
check "kept on a branch, it releases" "$(outcome "$A" "$A_PID" release "$dslot")" "ok"

section "a session and its subagents"
json "$A" "$A_PID" add t1 --create=origin/main --agent-id=sessA-t1 >/dev/null
json "$A" "$A_PID" add t2 --create=origin/main --agent-id=sessA-t2 >/dev/null
doc="$(json "$A" "$A_PID" release t1 --agent-id=sessA-t2 --force=all)"
check "a sibling cannot release, whatever the flag" "$(jq -r .error <<<"$doc")" "held_by_another_session"
check "and is told it is the same session" "$(jq -r .same_session <<<"$doc")" "true"
doc="$(json "$A" "$A_PID" path t1 --agent-id=sessA-t2)"
check "a sibling is not handed the path" "$(jq -r '.error + " " + (has("path") | tostring)' <<<"$doc")" "held_by_another_session false"
check "the session itself inspect lists both" "$(json "$A" "$A_PID" inspect | jq '[.held[] | select(.agent_id != "")] | length')" "2"
check "the session itself releases its subagent's slot" "$(outcome "$A" "$A_PID" release t1)" "ok"
check "another session cannot" "$(outcome "$B" "$B_PID" release t2)" "held_by_another_session"

section "a session that stops, resumes, or does not"
mkdir -p .aspect
printf 'load("@aspect//feature/worktree_pool.axl", "WorktreePool")\ndef config(ctx):\n    ctx.features[WorktreePool].args.abandoned_grace_hours = 0\n' >.aspect/config.axl
end_session "$A_PID"
new_session
A_PID="$SESSION_PID"
json "$A" "$A_PID" inspect >/dev/null
doc="$(json "$B" "$B_PID" add t2)"
check "a resumed session keeps its subagent's slot" "$(jq -r '.error + " " + .process' <<<"$doc")" "branch_in_use running"
end_session "$A_PID"
check "once it has stopped, the clean slot is taken back" "$(outcome "$B" "$B_PID" add t2)" "ok"
new_session
A_PID="$SESSION_PID"
check "and the session is told its lease ended" "$(json "$A" "$A_PID" inspect | jq -r '[.ended[].branch] | index("t2") != null')" "true"
check "release the taken slot" "$(outcome "$B" "$B_PID" release t2)" "ok"
rm -rf .aspect

section "a stopped session's lease, within its grace"
check "the session takes a slot" "$(outcome "$A" "$A_PID" add g1 --create=origin/main)" "ok"
end_session "$A_PID"
doc="$(json "$B" "$B_PID" release g1)"
check "another session cannot release it" "$(jq -r '.error + " " + (.grace_left_ms > 0 | tostring)' <<<"$doc")" "held_by_another_session true"
doc="$(json "$B" "$B_PID" release g1 --force=all)"
check "--force=all can, and says so" "$(jq -r '.released + " " + ([.warnings[].code] | index("overrode_another_session") != null | tostring)' <<<"$doc")" "g1 true"
new_session
A_PID="$SESSION_PID"

section "a clone moved away, and another cloned in its place"
doc="$(json "$A" "$A_PID" add mv1 --create=origin/main)"
mpath="$(jq -r .path <<<"$doc")"
echo keep >"$mpath/keep.txt"
cd "$ROOT"
mv repo repo-moved
g clone -q "$ROOT/remote.git" "$ROOT/repo" 2>/dev/null
cd "$ROOT/repo"
check "the new clone refuses the moved clone's slot" "$(outcome "$A" "$A_PID" release mv1 --force=all)" "slot_stranded"
check "and its work is untouched" "$(cat "$mpath/keep.txt")" "keep"
cd "$ROOT/repo-moved"
check "the moved clone takes it back" "$(json "$A" "$A_PID" path mv1 | jq -r .path)" "$mpath"

section "a slot whose directory is deleted"
g -C "$mpath" checkout -q --detach
g -C "$mpath" commit -q --allow-empty -m gone
g -C "$mpath" checkout -q mv1
rm -rf "$mpath"
doc="$(json "$A" "$A_PID" release mv1)"
check "release refuses what git still keeps" "$(jq -r '.error + " " + .uncommitted[0].status' <<<"$doc")" "worktree_dirty VG"
check "--force discards it" "$(outcome "$A" "$A_PID" release mv1 --force)" "ok"
check "and frees the branch in git" "$(g worktree list | grep -c "$mpath" || true)" "0"

section "a worktree nested in a slot"
doc="$(json "$A" "$A_PID" add n1 --create=origin/main)"
npath="$(jq -r .path <<<"$doc")"
printf '.claude/\n' >>"$npath/.gitignore"
g -C "$npath" commit -qam ignore
g -C "$npath" worktree add -q --detach "$npath/.claude/worktrees/nested"
check "release refuses it" "$(json "$A" "$A_PID" release n1 | jq -r '[.uncommitted[].status] | index("NW") != null')" "true"
g -C "$npath" worktree remove --force "$npath/.claude/worktrees/nested"
check "removed by hand, release goes" "$(outcome "$A" "$A_PID" release n1)" "ok"

section "something other than a checkout at a free slot's path"
nslot="$(json "$A" "$A_PID" list | jq -r '[.pools[].slots[] | select(.state == "free" and .owned_here)][0].slot')"
check "there is a free slot to use" "$([[ "$nslot" != null && -n "$nslot" ]] && echo yes)" "yes"
npath="$(json "$A" "$A_PID" list | jq -r --arg s "$nslot" '[.pools[].slots[] | select(.slot == $s)][0].path')"
[[ "$npath" == "$H"/* ]] || {
    echo "unexpected slot path '$npath'" >&2
    exit 1
}
rm -rf "$npath"
echo precious >"$npath"
check "prune refuses a file there" "$(outcome "$A" "$A_PID" prune "$nslot" --force)" "worktree_dirty"
check "and it is still there" "$(cat "$npath")" "precious"
rm -f "$npath"

section "another repository's slot, named from elsewhere"
g init -q --bare -b main "$ROOT/other.git"
g clone -q "$ROOT/other.git" "$ROOT/other" 2>/dev/null
cd "$ROOT/other"
echo other >README
g add -A
g commit -qm init
g push -q origin HEAD:main 2>/dev/null
oslot="$(json "$A" "$A_PID" add o1 --create=origin/main | jq -r .slot)"
oslot2="$(json "$A" "$A_PID" add o2 --create=origin/main | jq -r .slot)"
cd "$ROOT/repo"
check "release it from this repository's clone" "$(json "$A" "$A_PID" release "$oslot" | jq -r .released)" "o1"
check "prune it from here too" "$(outcome "$A" "$A_PID" prune "$oslot" --force)" "ok"
check "and it is gone" "$(json "$A" "$A_PID" list --all | jq --arg s "$oslot" '[.pools[].slots[] | select(.slot == $s)] | length')" "0"
cd "$ROOT"
check "release one from outside any clone" "$(json "$A" "$A_PID" release "$oslot2" | jq -r .released)" "o2"
cd "$ROOT/repo"

# A branch of this clone that looks like the start of another repository's
# slot id is still this clone's branch.
hexname="${oslot2:0:6}"
mine="$(json "$A" "$A_PID" add "$hexname" --create=origin/main | jq -r .slot)"
json "$A" "$A_PID" release "$hexname" >/dev/null
check "a hex-looking branch name means this clone's slot" "$(json "$A" "$A_PID" prune "$hexname" --dry-run | jq -r '.candidates[0].slot')" "$mine"

# Another clone of the same repository.
g clone -q "$ROOT/remote.git" "$ROOT/repo2" 2>/dev/null
cd "$ROOT/repo2"
cslot="$(json "$A" "$A_PID" add c1 --create=origin/main | jq -r .slot)"
cd "$ROOT/repo"
check "release a sibling clone's slot by id" "$(json "$A" "$A_PID" release "$cslot" | jq -r .released)" "c1"

section "release --all: every lease of this clone, each judged as by name"
g clone -q "$ROOT/remote.git" "$ROOT/repo3" 2>/dev/null
cd "$ROOT/repo3"
# The released, refused and skipped lists of `release --all`, then its exit status.
release_all() {
    local status=0
    as "$A" "$A_PID" release --all "$@" --output=json >"$ROOT/all.json" 2>/dev/null || status=$?
    jq -r '([.released[].released] | join(",")) + " | " + ([.refused[] | .branch + ":" + .error] | sort | join(",")) + " | " + (.skipped | length | tostring)' "$ROOT/all.json"
    echo "exit $status"
}
check "nothing leased, nothing to release" "$(release_all)" "$(printf ' |  | 0\nexit 0')"
json "$A" "$A_PID" add ra-clean --create=origin/main >/dev/null
rpath="$(json "$A" "$A_PID" add ra-dirty --create=origin/main | jq -r .path)"
echo wip >"$rpath/wip.txt"
json "$B" "$B_PID" add ra-other --create=origin/main >/dev/null
check "--all with a branch is a usage error" "$(outcome "$A" "$A_PID" release ra-clean --all)" "invalid_arguments"
check "the clean one goes; the dirty one and another session's are refused" "$(release_all)" \
    "$(printf 'ra-clean | ra-dirty:worktree_dirty,ra-other:held_by_another_session | 0\nexit 1')"
check "the dirty one is untouched" "$(cat "$rpath/wip.txt")" "wip"
check "--force discards the caller's own work" "$(release_all --force)" \
    "$(printf 'ra-dirty | ra-other:held_by_another_session | 0\nexit 1')"
check "--force=all ends another session's lease" "$(release_all --force=all)" "$(printf 'ra-other |  | 0\nexit 0')"
check "and says so" "$(jq -r '.released[0].warnings | map(.code) | index("overrode_another_session") != null' "$ROOT/all.json")" "true"
json "$A" "$A_PID" add ra-s1 --create=origin/main --agent-id=sessA-s1 >/dev/null
check "a sibling subagent's slot is refused, even under --force=all" "$(release_all --force=all --agent-id=sessA-s2)" \
    "$(printf ' | ra-s1:held_by_another_session | 0\nexit 1')"
check "the session itself releases it" "$(release_all)" "$(printf 'ra-s1 |  | 0\nexit 0')"
json "$A" "$A_PID" add ra-there --create=origin/main >/dev/null
hpath="$(json "$A" "$A_PID" add ra-here --create=origin/main | jq -r .path)"
doc="$(cd "$hpath" && json "$A" "$A_PID" release --all)"
check "from inside a slot, that slot goes last" "$(jq -r '[.released[].released] | join(",")' <<<"$doc")" "ra-there,ra-here"
check "and the cd advice is said once" "$(jq -r '[.released[] | select(.cwd_removed)] | length' <<<"$doc") $(jq -r '[.warnings[].code] | join(",")' <<<"$doc")" "1 cwd_removed"
cd "$ROOT"
check "outside a clone, --all refuses" "$(outcome "$A" "$A_PID" release --all)" "not_a_repository"
cd "$ROOT/repo"

section "machine output"
bidi="$(printf 'bi\xe2\x80\xaedi')"
out="$(as "$A" "$A_PID" add "$bidi" --create=origin/main --output=path 2>"$ROOT/stderr")"
check "--output=path is one line" "$(wc -l <<<"$out" | tr -d ' ')" "1"
check "and that line is the slot" "$([[ -d "$out" ]] && echo yes)" "yes"
check "the report goes to stderr" "$(grep -c 'worktree ready' "$ROOT/stderr")" "1"
doc="$(json "$B" "$B_PID" add "$bidi")"
check "another session is refused it" "$(jq -r .error <<<"$doc")" "branch_in_use"
check "and the message escapes what a terminal would act on" "$(jq -r .message <<<"$doc" | grep -c $'\xe2\x80\xae' || true)" "0"

section "a configured pool parks clean checkouts"
check "session A stays live for the reuse test" "$(kill -0 "$A_PID" 2>/dev/null && echo yes)" "yes"
g clone -q "$ROOT/remote.git" "$ROOT/reuse-repo" 2>/dev/null
cd "$ROOT/reuse-repo"
mkdir -p "$H/.aspect"
cat >"$H/.aspect/config.axl" <<'AXL'
load("@aspect//feature/worktree_pool.axl", "WorktreePool")

def config(ctx):
    ctx.features[WorktreePool].args.reuse_checkout = True
AXL

doc="$(json "$A" "$A_PID" add reuse/a --create=origin/main)"
parked_slot="$(jq -r .slot <<<"$doc")"
parked_path="$(jq -r .path <<<"$doc")"
admin="$(g -C "$parked_path" rev-parse --absolute-git-dir)"
echo parked >"$admin/pool-reuse-e2e"
doc="$(cd "$parked_path" && json "$A" "$A_PID" release reuse/a)"
check "release parks the clean checkout" "$(jq -r '.error // "ok"' <<<"$doc")" "ok"
check "release reports the current directory was kept" "$(jq -r .cwd_removed <<<"$doc")" "false"
check "the parked checkout remains" "$(test -f "$parked_path/.git" && echo yes)" "yes"
check "the Git worktree record remains" "$(test -f "$admin/pool-reuse-e2e" && echo yes)" "yes"
check "the parked slot stays free" "$(json "$A" "$A_PID" list | jq -r --arg s "$parked_slot" '[.pools[].slots[] | select(.slot == $s)][0].state')" "free"
doc="$(json "$A" "$A_PID" add reuse/b --create=origin/main)"
check "a new branch reuses the parked path" "$(jq -r .path <<<"$doc")" "$parked_path"
check "the Git worktree record is still the same" "$(test -f "$admin/pool-reuse-e2e" && echo yes)" "yes"
check "the reused checkout holds the new branch" "$(g -C "$parked_path" branch --show-current)" "reuse/b"
check "release parks it again" "$(cd "$parked_path" && json "$A" "$A_PID" release reuse/b | jq -r '.error // "ok"')" "ok"
doc="$(json "$A" "$A_PID" add reuse/b)"
check "an existing local branch reuses the parked path" "$(jq -r .path <<<"$doc")" "$parked_path"
check "release parks the local branch again" "$(cd "$parked_path" && json "$A" "$A_PID" release reuse/b | jq -r '.error // "ok"')" "ok"
remote_tip="$(g -C "$ROOT/reuse-repo" rev-parse origin/main)"
g --git-dir="$ROOT/remote.git" update-ref refs/heads/reuse/remote "$remote_tip"
g -C "$ROOT/reuse-repo" fetch -q origin
doc="$(json "$A" "$A_PID" add reuse/remote)"
check "a matching remote branch reuses the parked path" "$(jq -r .path <<<"$doc")" "$parked_path"
check "the reused remote branch keeps its upstream" "$(g -C "$parked_path" rev-parse --abbrev-ref --symbolic-full-name '@{u}')" "origin/reuse/remote"
check "release parks the remote branch again" "$(cd "$parked_path" && json "$A" "$A_PID" release reuse/remote | jq -r '.error // "ok"')" "ok"
doc="$(json "$A" "$A_PID" add origin/main --detach)"
check "a detached checkout reuses the parked path" "$(jq -r .path <<<"$doc")" "$parked_path"
check "the reused checkout stays detached" "$(g -C "$parked_path" symbolic-ref --quiet --short HEAD || echo detached)" "detached"
check "release parks the detached checkout" "$(outcome "$A" "$A_PID" release "$(jq -r .slot <<<"$doc")")" "ok"
echo SECRET=1 >"$parked_path/secret.log"
doc="$(json "$A" "$A_PID" add reuse/c --create=origin/main)"
new_path="$(jq -r .path <<<"$doc")"
check "late ignored residue stays on disk" "$(cat "$parked_path/secret.log")" "SECRET=1"
check "late ignored residue skips that path" "$([[ "$new_path" != "$parked_path" ]] && echo yes)" "yes"
check "the new checkout has no prior ignored file" "$(test ! -e "$new_path/secret.log" && echo no)" "no"
check "the fallback slot releases" "$(outcome "$A" "$A_PID" release reuse/c)" "ok"
cd "$ROOT/repo"

section "a custom backend must remove its registered path"
cat >"$H/.aspect/config.axl" <<'AXL'
load("@aspect//feature/worktree_pool.axl", "WorktreePool")
load("@aspect//traits.axl", "WorktreeBackend", "Worktrees")

def _repo(pool):
    return pool["git_common_dir"].removesuffix("/.git")

def _create(ctx, pool, path, ref):
    status = ctx.std.process.command("git").args(["worktree", "add", "--detach", path, ref]).current_dir(_repo(pool)).stdout("null").spawn().wait()
    if not status.success:
        fail("fake backend create failed")

def _remove(ctx, pool, path):
    pass

def config(ctx):
    ctx.features[WorktreePool].args.reuse_checkout = True
    ctx.traits[Worktrees].checkout_backend = WorktreeBackend(
        name = "fake",
        create = _create,
        remove = _remove,
        ignored_paths = ["fake.log"],
    )
AXL
doc="$(json "$A" "$A_PID" add backend/a --create=origin/main)"
bpath="$(jq -r .path <<<"$doc")"
bslot="$(jq -r .slot <<<"$doc")"
check "the configured backend creates a linked checkout" "$(jq -r '.error // "ok"' <<<"$doc") $(g -C "$bpath" symbolic-ref --quiet --short HEAD)" "ok backend/a"
echo kept >"$bpath/fake.log"
doc="$(json "$A" "$A_PID" release backend/a)"
check "release keeps the exact ignored path" "$(jq -r '.error // "ok"' <<<"$doc") $(jq -r .cwd_removed <<<"$doc") $(cat "$bpath/fake.log")" "ok false kept"
doc="$(json "$A" "$A_PID" add backend/b --create=origin/main)"
check "add reuses the backend checkout" "$(jq -r .path <<<"$doc")" "$bpath"
echo unlisted >"$bpath/other.log"
doc="$(json "$A" "$A_PID" release backend/b)"
check "an unrelated ignored path still defers removal" "$(jq -r .error <<<"$doc") $(json "$A" "$A_PID" list | jq -r --arg s "$bslot" '[.pools[].slots[] | select(.slot == $s)][0].state')" "checkout_failed leased"
check "a deferred remove keeps its path and Git registration" "$([[ -d "$bpath" ]] && g worktree list --porcelain | grep -F -c "worktree $bpath")" "1"
cat >"$H/.aspect/config.axl" <<'AXL'
def config(ctx):
    pass
AXL
doc="$(json "$A" "$A_PID" release backend/b)"
check "missing backend configuration refuses release" "$(jq -r .error <<<"$doc")" "checkout_backend_missing"
check "missing configuration leaves the checkout registered" "$([[ -d "$bpath" ]] && g worktree list --porcelain | grep -F -c "worktree $bpath")" "1"
cd "$ROOT/repo"

echo
if [[ "$FAILED" -ne 0 ]]; then
    echo "$FAILED check(s) failed" >&2
    exit 1
fi
echo "all worktree end-to-end checks passed"
