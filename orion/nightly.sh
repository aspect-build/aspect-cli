#!/usr/bin/env bash
# The Orion nightly: every suite the orion PR job runs (orion/ci.sh), then every
# tier-2 repository including the large and held-out ones, with watch mode held
# to fresh runs on each (`tier2 watch`) and the `aspect configure` task itself
# run on each as a user runs it (orion/configure.sh), then the full
# formatter sets regenerated from their pinned sources, so the minimised
# committed sets cannot drift unnoticed, and last a time-boxed tier-3 fuzzing
# session against the pinned reference (orion/fuzz.sh), which fails the
# nightly when it finds a difference no recorded tier-3 case has or the
# engine's output varies, and exits 2 when more than half of its steps could
# not run. Needs Go on PATH for the formatter oracle
# (orion/parity/buildfile/full.sh), and Bazel to build the reference binaries
# on a cold cache.
#
# The performance comparison joins this script once it exists.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"

"$here/ci.sh"
"$here/tier2.sh"
(cd "$here/.." && cargo run --locked -q -p orion-parity -- tier2 watch)
"$here/configure.sh"
"$here/parity/buildfile/full.sh"
"$here/fuzz.sh"
