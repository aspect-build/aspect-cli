#!/usr/bin/env bash
# Runs every Orion test suite that CI gates the orion branch on: the unit tests of
# each workspace crate named orion-*, then the parity harness's tier-1 cases once
# the harness exists. Each suite is time-bounded by the calling CI job.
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
