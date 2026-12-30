#!/usr/bin/env bash
# Tier 3: a time-boxed differential fuzzing session (`orion-parity fuzz`) on the
# tier-2 repositories, against the pinned reference binaries, which
# orion/parity/reference/build.sh builds with Bazel on a cold cache. Fetches the
# selected repositories first. Its findings, each with the command that replays
# it, are in target/orion-parity/fuzz/findings.json.
#
# Usage: fuzz.sh [SELECTION...]
#
# SELECTION is passed to `orion-parity fuzz` (`--size tiny,small`, `--repo ID`,
# `--no-holdout`); with none, every repository that is not held out. The seed
# is ORION_FUZZ_SEED, else the UTC date, so each night explores new steps;
# ORION_FUZZ_TIME bounds the session (default 30m). Exits 1 when the session
# finds a difference no recorded tier-3 case has or the engine's output varies,
# and 2 when it could not run, more than half of its steps included.
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "$#" -eq 0 ]; then
    set -- --no-holdout
fi
seed="${ORION_FUZZ_SEED:-$(date -u +%Y%m%d)}"
parity=(cargo run --locked -q -p orion-parity --)
"${parity[@]}" tier2 fetch "$@"
"${parity[@]}" fuzz "$@" --seed "$seed" --time "${ORION_FUZZ_TIME:-30m}"
