#!/usr/bin/env bash
# Regenerates the full formatter corpus sets from pinned sources and runs the
# parity test on them; with --minimise it also reselects the committed subsets.
#
# Usage: full.sh [--work=DIR] [--seed=N] [--count=N] [--minimise] [--no-test]
#
#   --work=DIR   Scratch directory for checkouts, oracle binaries and the full sets
#                (default target/orion-parity/buildfile in the repository).
#   --seed=N, --count=N
#                Passed to mutate.py (defaults 1 and 6000, the committed mutants').
#   --minimise   Rewrite corpus/ and mutants/ next to this script with minimise.py.
#   --no-test    Skip the cargo test.
#
# Steps: import.py writes <work>/full/corpus (the real files) and mutate.py
# <work>/full/mutants, both settled at every synced buildtools commit;
# minimise.py selects the committed subsets, and the cargo test runs every case
# with every builtin buildtools profile with ORION_BUILDFILE_SETS=<work>/full.
# Only this script and the Python scripts it runs need Go; the test reads
# committed files. mutate.py needs Python 3.12 or later.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../../.." && pwd)"
work="$repo/target/orion-parity/buildfile"
mutate_args=()
minimise=false
test=true
for arg in "$@"; do
    case "$arg" in
    --work=*) work="${arg#--work=}" ;;
    --seed=* | --count=*) mutate_args+=("$arg") ;;
    --minimise) minimise=true ;;
    --no-test) test=false ;;
    *)
        echo "full.sh: unknown argument $arg" >&2
        exit 2
        ;;
    esac
done

python3 -I "$here/import.py" --work="$work"
python3 -I "$here/mutate.py" --work="$work" "${mutate_args[@]+"${mutate_args[@]}"}"
if $minimise; then
    python3 -I "$here/minimise.py" --work="$work"
fi
if $test; then
    cd "$repo"
    ORION_BUILDFILE_SETS="$work/full" cargo test -p bazel-starlark --test corpus -- --nocapture
fi
