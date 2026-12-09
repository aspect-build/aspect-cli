#!/usr/bin/env bash
# Regenerates the parser tables src/tables_<commit>.rs from buildtools' grammar.
#
# Usage: gentables.sh [WORK_DIR]
#
# For each buildtools commit synced in tools/buildtools.json, oldest first,
# fetches build/ of github.com/bazelbuild/buildtools at that commit into WORK_DIR
# (default a temporary directory), runs goyacc (the ledger's `goyacc` version of
# golang.org/x/tools) on build/parse.y and checks that the result is the
# commit's checked-in build/parse.y.go (with or without goyacc's "Code
# generated" header), then writes src/tables_<commit12>.rs with gentables.py and
# rustfmt. A commit whose build/parse.y.go is byte-identical to an earlier
# synced commit's shares that commit's tables and gets no file of its own; the
# grammars with tables of their own, oldest first, number the grammar actions
# (see rules.py).
# Needs git, go, python3 and rustfmt.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
src="$here/../src"
work="${1:-$(mktemp -d)}"

# commit, goyacc version, comma-separated grammar features
mapfile -t entries < <(python3 -I -c '
import json, sys
for s in json.load(open(sys.argv[1]))["synced"]:
    print(s["commit"], s["goyacc"], ",".join(s["grammar"]) or "-")
' "$here/buildtools.json")

chain=()
seen=()
for entry in "${entries[@]}"; do
    read -r commit goyacc_version features <<<"$entry"
    [ "$features" = "-" ] && features=""
    dir="$work/buildtools-${commit:0:12}"
    if [ ! -d "$dir" ]; then
        git init -q "$dir"
        git -C "$dir" remote add origin https://github.com/bazelbuild/buildtools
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
    shared=""
    for prev in "${seen[@]+"${seen[@]}"}"; do
        if cmp -s "$dir/build/parse.y.go" "$work/buildtools-$prev/build/parse.y.go"; then
            shared="$prev"
        fi
    done
    if [ -n "$shared" ]; then
        echo "buildtools $commit shares the tables of $shared"
        continue
    fi
    seen+=("${commit:0:12}")
    chain+=("$dir/build/parse.y")
    file="tables_${commit:0:12}.rs"
    python3 -I "$here/gentables.py" "$dir/build/parse.y.go" "$commit" "$features" "${chain[@]}" >"$work/$file"
    rustfmt --edition 2024 "$work/$file"
    cp "$work/$file" "$src/$file"
    echo "wrote $src/$file from buildtools $commit"
done
