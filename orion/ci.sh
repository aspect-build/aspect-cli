#!/usr/bin/env bash
# Runs every Orion test suite that CI gates the orion branch on: the tests of the
# agent loop's tooling in orion/parity/loop, the tests of each workspace crate
# named orion-* or marked `[package.metadata.orion] ci = true` in its Cargo.toml
# (the Starlark crates starlark-cst and bazel-starlark, whose tests include the
# formatter parity corpus), then every tier-1 parity case and the ratchet against
# orion/parity/scoreboard.json. Each suite is time-bounded by the calling CI job.
set -euo pipefail
cd "$(dirname "$0")/.."

python3 -I orion/parity/loop/test_loop.py

mapfile -t crates < <(cargo metadata --no-deps --format-version 1 \
  | jq -r '.packages[] | select((.name | startswith("orion-")) or (.metadata.orion.ci == true)) | .name' | sort)
if [ "${#crates[@]}" -eq 0 ]; then
  echo "No Orion crates in the workspace."
else
  args=()
  for c in "${crates[@]}"; do args+=(-p "$c"); done
  cargo test --locked "${args[@]}"
fi

cargo run --locked -q -p orion-parity -- run
cargo run --locked -q -p orion-parity -- ratchet
cargo run --locked -q -p orion-parity -- groups --limit 20
