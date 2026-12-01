#!/usr/bin/env bash
#
# Run every `aspect dev test-*` suite.
#
# The suites are discovered from `aspect dev --help` rather than listed, so a
# newly registered suite is covered the moment it exists. Both CI pipelines
# call this; it replaced a pair of hand-maintained allowlists that had drifted
# to the point where 30 of 44 suites ran nowhere.
#
# An optional SHARD/TOTAL (1-based, e.g. `2/3`) runs one of TOTAL shards of
# the discovered suites, so CI can fan them out across parallel jobs without
# keeping a list of which suite runs where. Every suite lands in exactly one
# shard. Omit it to run them all.
#
# The suites are dealt longest first, each to the shard with the least time so
# far, by the seconds in SUITE_SECONDS (a suite not listed counts as
# DEFAULT_SECONDS). A handful take a minute or more where most take seconds,
# so dealing them by count alone lets two land in one shard and decide CI's
# wall time. The seconds are rough, from CI runs, and need only rank the slow
# suites; a name there that no longer exists is skipped.
#
# The suites whose assertions on what is lit only mean something in colour
# (`COLOUR_SUITES`) run a second time with CLICOLOR_FORCE=1, in the shard that
# runs them, since CI's output is no terminal.
#
# Run: ./tools/run-axl-suites.sh [path-to-aspect] [SHARD/TOTAL]
set -euo pipefail

ASPECT="${1:-aspect}"
SHARD_SPEC="${2:-1/1}"

if [[ ! "$SHARD_SPEC" =~ ^([1-9][0-9]*)/([1-9][0-9]*)$ ]] || ((BASH_REMATCH[1] > BASH_REMATCH[2])); then
    echo "ERROR: shard must be SHARD/TOTAL with 1 <= SHARD <= TOTAL, got '$SHARD_SPEC'." >&2
    exit 1
fi
SHARD="${BASH_REMATCH[1]}"
TOTAL="${BASH_REMATCH[2]}"

SUITES="$(mktemp)"
trap 'rm -f "$SUITES"' EXIT

# `dev --help` is plain when stdout is not a TTY, but CLICOLOR_FORCE=1 makes it
# emit SGR escapes that would hide the `Tasks:` header from the match below.
# There is no machine-readable task listing to use instead.
"$ASPECT" dev --help |
    sed $'s/\x1b\[[0-9;]*[a-zA-Z]//g' |
    awk '/^Tasks:/ { in_tasks = 1; next } in_tasks && /^  test-/ { print $1 }' >"$SUITES"

# Rough seconds per suite on a CI runner, colour reruns included. A table
# rather than an associative array, which macOS's bash 3.2 lacks.
SUITE_SECONDS='
test-tui 260
test-tui-prompt 210
test-tui-runs 205
test-cache-selection 140
test-github-features 100
test-gitlab-features 86
test-tui-actions 76
test-worktree 70
test-failure-replay 46
test-gc 27
test-fix-patch 19
test-output-bases 16
'
DEFAULT_SECONDS=8

count="$(wc -l <"$SUITES" | tr -d ' ')"
if [[ "$count" -eq 0 ]]; then
    echo "ERROR: no 'dev test-*' suites discovered — refusing to pass having tested nothing." >&2
    exit 1
fi
echo "Discovered $count AXL test suites."

# Longest first, then by name, so every shard's job deals the same way: each
# suite to the shard with the least time so far, the lowest on a tie. A shard
# keeps its suites in the order dealt.
awk -v fallback="$DEFAULT_SECONDS" 'NR == FNR { if (NF == 2) secs[$1] = $2; next } { print (($1 in secs) ? secs[$1] : fallback) "\t" $1 }' \
    <(printf '%s\n' "$SUITE_SECONDS") "$SUITES" |
    LC_ALL=C sort -t "$(printf '\t')" -k1,1nr -k2,2 |
    awk -F '\t' -v shard="$SHARD" -v total="$TOTAL" '
        {
            best = 1
            for (s = 2; s <= total; s++) if (load[s] < load[best]) best = s
            load[best] += $1
            if (best == shard) print $2
        }' >"$SUITES.shard"
mv "$SUITES.shard" "$SUITES"
if [[ ! -s "$SUITES" ]]; then
    echo "ERROR: shard $SHARD_SPEC of $count suites is empty — refusing to pass having tested nothing." >&2
    exit 1
fi
echo "Running shard $SHARD_SPEC: $(wc -l <"$SUITES" | tr -d ' ') suites."

while read -r suite; do
    echo "--- $ASPECT dev $suite"
    "$ASPECT" dev "$suite"
done <"$SUITES"

COLOUR_SUITES=(
    test-tui
    test-failure-replay
)
for suite in "${COLOUR_SUITES[@]}"; do
    grep -Fxq -- "$suite" "$SUITES" || continue
    echo "--- CLICOLOR_FORCE=1 $ASPECT dev $suite"
    CLICOLOR_FORCE=1 "$ASPECT" dev "$suite"
done
