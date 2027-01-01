#!/usr/bin/env bash
# Regenerates the parser tables src/tables.rs from buildtools' grammar.
#
# Usage: gentables.sh [WORK_DIR]
#
# Fetches build/ of github.com/bazel-contrib/buildtools at the commit synced in
# tools/buildtools.json into WORK_DIR (default a temporary directory), runs
# goyacc (the ledger's `goyacc` version of golang.org/x/tools) on
# build/parse.y and checks that the result is the commit's checked-in
# build/parse.y.go (with or without goyacc's "Code generated" header), then
# writes src/tables.rs with gentables.py and rustfmt. It prints the path of the
# fetched build/parse.y, which rules.py compares with another grammar.
# Needs git, go, python3 and rustfmt.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
src="$here/../src"
work="${1:-$(mktemp -d)}"

read -r commit goyacc_version < <(python3 -I -c '
import json, sys
s = json.load(open(sys.argv[1]))["synced"]
print(s["commit"], s["goyacc"])
' "$here/buildtools.json")

dir="$work/buildtools-${commit:0:12}"
if [ ! -d "$dir" ]; then
    git init -q "$dir"
    git -C "$dir" remote add origin https://github.com/bazel-contrib/buildtools
    git -C "$dir" sparse-checkout set --no-cone /build/
    git -C "$dir" fetch -q --depth=1 origin "$commit"
    git -C "$dir" -c advice.detachedHead=false checkout -q FETCH_HEAD
fi
bin="$work/goyacc-$goyacc_version"
if [ ! -x "$bin/goyacc" ]; then
    GOBIN="$bin" go install "golang.org/x/tools/cmd/goyacc@$goyacc_version"
fi
out="$work/parse-${commit:0:12}.y.go"
(cd "$dir" && "$bin/goyacc" -o "$out" -v /dev/null build/parse.y >/dev/null)
if ! cmp -s "$out" "$dir/build/parse.y.go" && ! tail -n +3 "$out" | cmp -s - "$dir/build/parse.y.go"; then
    echo "gentables.sh: goyacc $goyacc_version does not reproduce build/parse.y.go at $commit" >&2
    exit 1
fi
python3 -I "$here/gentables.py" "$dir/build/parse.y.go" "$commit" >"$work/tables.rs"
rustfmt --edition 2024 "$work/tables.rs"
cp "$work/tables.rs" "$src/tables.rs"
echo "wrote $src/tables.rs from buildtools $commit"
echo "grammar: $dir/build/parse.y"
