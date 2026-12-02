#!/usr/bin/env bash
# Runs the tier-2 parity cases: fetches the selected repositories into the cache
# (${ORION_CORPUS_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/aspect/orion-corpus}),
# runs their settled cases, holds them to orion/parity/tier2/scoreboard.json and
# ranks the failures.
#
# Usage: tier2.sh [SELECTION...]
#
# SELECTION is passed to `orion-parity tier2` (`--size tiny,small`, `--repo ID`,
# `--no-holdout`); with none, every repository runs, held-out ones included.
# The engine that scores is the branch's single setting, as in orion/ci.sh:
# `engine::DEFAULT`, which ORION_PARITY_ENGINE overrides.
set -euo pipefail
cd "$(dirname "$0")/.."

parity=(cargo run --locked -q -p orion-parity --)
"${parity[@]}" tier2 fetch "$@"
"${parity[@]}" tier2 run "$@"
"${parity[@]}" tier2 ratchet
"${parity[@]}" --results target/orion-parity/tier2.json groups --limit 20
