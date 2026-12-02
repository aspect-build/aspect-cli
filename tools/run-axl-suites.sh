#!/usr/bin/env bash
#
# Run every `aspect dev test-*` suite.
#
# The suites are discovered from `aspect describe` rather than listed, so a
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
# wall time. The seconds are a suite's wall time in a CI run's log, CLI
# startup and colour rerun included, so they need refreshing when a suite
# grows; a name there that no longer exists is skipped. test-dashboard, the
# longest, gets a shard nearly to itself.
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

# `aspect dev axl-suites` (.aspect/suites.axl) reads `aspect describe` and
# prints the tasks directly in `dev` named `test-*`, one per line: the JSON is
# parsed by the CLI itself, so this needs nothing the agents may lack, and
# neither a group nor a task nested deeper can match.
"$ASPECT" dev axl-suites >"$SUITES"

# Seconds per suite on a CI runner (main, 2026-12-02), colour reruns and CLI
# startup included. A table rather than an associative array, which macOS's
# bash 3.2 lacks.
SUITE_SECONDS='
test-dashboard 360
test-dashboard-history 122
test-cache-selection 101
test-github-features 92
test-gitlab-features 74
test-worktree 67
test-dashboard-actions 64
test-failure-replay 60
test-gc 31
test-path-glob 21
test-fix-patch 20
test-github-detect 18
test-output-bases 16
test-build-metadata 15
'
DEFAULT_SECONDS=10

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
    test-dashboard
    test-failure-replay
)
for suite in "${COLOUR_SUITES[@]}"; do
    grep -Fxq -- "$suite" "$SUITES" || continue
    echo "--- CLICOLOR_FORCE=1 $ASPECT dev $suite"
    CLICOLOR_FORCE=1 "$ASPECT" dev "$suite"
done
