#!/usr/bin/env bash
# Times Orion against the pinned reference generators on tier-2 repositories
# and prints the results tables (orion/parity/perf/results.md records a run).
#
# Usage: bench.sh [--runs N] [--out FILE] [REPO...]
#
# With no REPO, times the repositories results.md reports. Builds the
# harness with the `profiling` profile, the shipped release settings (opt-level
# 3, fat LTO, one codegen unit, panic=abort, mimalloc in secure mode), fetches the repositories into the corpus cache, then runs
# `orion-parity tier2 bench` on each repository, appending to FILE (default
# target/orion-parity/bench.jsonl, emptied first). Exits 1 when a run wrote
# other BUILD files than the expected ones.
#
# Every run records the load averages it started under. Other work on the
# machine skews wall times, so compare medians taken under similar load.
set -euo pipefail
cd "$(dirname "$0")/../../.."

runs=5
out=target/orion-parity/bench.jsonl
repos=()
while [[ $# -gt 0 ]]; do
    case "$1" in
    --runs)
        runs="$2"
        shift 2
        ;;
    --out)
        out="$2"
        shift 2
        ;;
    *)
        repos+=("$1")
        shift
        ;;
    esac
done
if [[ ${#repos[@]} -eq 0 ]]; then
    repos=(
        cockroachdb-cockroach
        vitruviansoftware-vitruvian-core
        michelangelo-ai-michelangelo
        pflow-xyz-go-pflow
        bazel-contrib-publish-to-bcr
    )
fi

cargo build --profile profiling --locked -q -p orion-parity
parity=target/profiling/orion-parity
repo_args=()
for r in "${repos[@]}"; do repo_args+=(--repo "$r"); done
"$parity" tier2 fetch "${repo_args[@]}" >/dev/null

mkdir -p "$(dirname "$out")"
: >"$out"
status=0
for r in "${repos[@]}"; do
    "$parity" tier2 bench --repo "$r" --runs "$runs" --out "$out" || status=1
done
python3 -I orion/parity/perf/summarize.py "$out"
exit "$status"
