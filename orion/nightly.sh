#!/usr/bin/env bash
# The Orion nightly: every suite the orion PR job runs (orion/ci.sh), then every
# tier-2 repository including the large and held-out ones, with watch mode held
# to fresh runs on each (`tier2 watch`), then the full
# formatter sets regenerated from their pinned sources, so the minimised
# committed sets cannot drift unnoticed. Needs Go on PATH for the formatter
# oracle (orion/parity/buildfile/full.sh).
#
# Tier 3 and the performance comparison join this script once they exist.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"

"$here/ci.sh"
"$here/tier2.sh"
(cd "$here/.." && cargo run --locked -q -p orion-parity -- tier2 watch)
"$here/parity/buildfile/full.sh"
