#!/usr/bin/env bash
# Runs every Orion test suite that CI gates the orion branch on: the unit tests of
# each workspace crate named orion-*, then every tier-1 parity case and the ratchet
# against orion/parity/scoreboard.json. Each suite is time-bounded by the calling
# CI job.
set -euo pipefail
cd "$(dirname "$0")/.."

mapfile -t crates < <(cargo metadata --no-deps --format-version 1 \
  | jq -r '.packages[].name | select(startswith("orion-"))' | sort)
if [ "${#crates[@]}" -eq 0 ]; then
  echo "No orion-* crates in the workspace."
else
  args=()
  for c in "${crates[@]}"; do args+=(-p "$c"); done
  cargo test --locked "${args[@]}"
fi

cargo run --locked -q -p orion-parity -- run
cargo run --locked -q -p orion-parity -- ratchet
cargo run --locked -q -p orion-parity -- groups --limit 20
