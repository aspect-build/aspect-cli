#!/usr/bin/env bash
# Runs the `aspect generate` task itself on the tier-2 repositories, as a user
# runs it (`orion-parity tier2 generate`): builds the CLI, fetches the selected
# repositories into the cache, and in a copy of each declares its languages in
# MODULE.aspect, runs `aspect setup generate` on its Gazelle target, then
# `aspect generate --mode=diff`, which must find nothing to change, or only
# the recorded baseline's changes.
#
# Usage: generate.sh [SELECTION...]
#
# SELECTION is passed to `orion-parity tier2` (`--size tiny,small`, `--repo ID`,
# `--no-holdout`); with none, every repository runs, held-out ones included.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --locked -q -p aspect-cli
parity=(cargo run --locked -q -p orion-parity --)
"${parity[@]}" tier2 fetch "$@"
"${parity[@]}" tier2 generate "$@" --cli target/debug/aspect-cli
