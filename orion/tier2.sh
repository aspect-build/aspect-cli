#!/usr/bin/env bash
# Runs the tier-2 parity cases: fetches the selected repositories into the cache
# (${ORION_CORPUS_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/aspect/orion-corpus}),
# runs their settled cases with the engine, holds them to
# orion/parity/tier2/scoreboard.json and ranks the failures.
#
# Usage: tier2.sh [--engine=NAME] [SELECTION...]
#
# SELECTION is passed to `orion-parity tier2` (`--size tiny,small`, `--repo ID`,
# `--no-holdout`); with none, every repository runs, held-out ones included.
set -euo pipefail
cd "$(dirname "$0")/.."

engine=stub
sel=()
for arg in "$@"; do
  case "$arg" in
    --engine=*) engine="${arg#--engine=}" ;;
    *) sel+=("$arg") ;;
  esac
done

parity=(cargo run --locked -q -p orion-parity --)
"${parity[@]}" tier2 fetch "${sel[@]+"${sel[@]}"}"
"${parity[@]}" tier2 run --engine="$engine" "${sel[@]+"${sel[@]}"}"
"${parity[@]}" tier2 ratchet
"${parity[@]}" --results target/orion-parity/tier2.json groups --limit 20
