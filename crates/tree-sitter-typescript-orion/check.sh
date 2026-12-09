#!/usr/bin/env bash
# Checks crates/tree-sitter-typescript-orion against upstream. Development
# only: it needs git, Node and tree-sitter CLI 0.24.4 (TREE_SITTER, else
# `tree-sitter` on PATH; `cargo install --locked tree-sitter-cli --version
# 0.24.4`); the build needs none of them.
#
#   check.sh [FILE_LIST]
#
# 1. upstream/ holds tree-sitter-typescript v0.23.2's files unchanged.
# 2. patches/define-grammar.js.diff applied to v0.23.2 and run through
#    tree-sitter's JSON step (`tree-sitter generate`, against
#    tree-sitter-javascript v0.23.1 as v0.23.2 pins it) gives exactly the
#    vendored grammar.json files with patches/<dialect>-grammar.json.diff
#    applied.
# 3. With FILE_LIST (one TypeScript or TSX path per line): the parsers this
#    crate generates without the patch give exactly the trees of the released
#    tree-sitter-typescript 0.23.2 (every node's kind, field, named and
#    missing flags and byte range) on every file, and the patched ones the
#    same trees except on the files listed as differing, which it prints for
#    inspection.
set -euo pipefail
crate="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$crate/../.." && pwd)"
ts="${TREE_SITTER:-tree-sitter}"
"$ts" --version | grep -q '^tree-sitter 0\.24\.4' || {
    echo "tree-sitter CLI 0.24.4 is required" >&2
    exit 1
}
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

git clone -q --depth 1 --branch v0.23.2 https://github.com/tree-sitter/tree-sitter-typescript "$work/ts" 2>/dev/null
git clone -q --depth 1 --branch v0.23.1 https://github.com/tree-sitter/tree-sitter-javascript "$work/js" 2>/dev/null

for f in LICENSE common/scanner.h typescript/src/grammar.json typescript/src/scanner.c tsx/src/grammar.json tsx/src/scanner.c; do
    cmp -s "$crate/upstream/$f" "$work/ts/$f" || {
        echo "upstream/$f differs from v0.23.2" >&2
        exit 1
    }
done
echo "1. upstream/ matches tree-sitter-typescript v0.23.2"

mkdir -p "$work/ts/node_modules"
ln -s "$work/js" "$work/ts/node_modules/tree-sitter-javascript"
(cd "$work/ts" && git apply "$crate/patches/define-grammar.js.diff")
for d in typescript tsx; do
    (cd "$work/ts/$d" && "$ts" generate >/dev/null)
    mkdir -p "$work/want/$d"
    cp "$crate/upstream/$d/src/grammar.json" "$work/want/$d/grammar.json"
    (cd "$work/want/$d" && patch -s -p3 grammar.json <"$crate/patches/$d-grammar.json.diff")
    cmp -s "$work/ts/$d/src/grammar.json" "$work/want/$d/grammar.json" || {
        echo "patches/$d-grammar.json.diff is not what define-grammar.js.diff generates" >&2
        exit 1
    }
done
echo "2. the grammar.json patches are what define-grammar.js.diff generates"

[ $# -ge 1 ] || exit 0
list="$1"
cd "$root"
cargo build -q --release -p tree-sitter-typescript-orion --example trees
target/release/examples/trees <"$list" >"$work/patched.txt"
TREE_SITTER_TYPESCRIPT_ORION_UNPATCHED=1 cargo build -q --release -p tree-sitter-typescript-orion --example trees --target-dir "$work/target-unpatched"
"$work/target-unpatched/release/examples/trees" <"$list" >"$work/unpatched.txt"
mkdir -p "$work/released/src"
cat >"$work/released/Cargo.toml" <<EOT
[package]
name = "released"
version = "0.0.0"
edition = "2021"
[dependencies]
tree-sitter = "=0.25.10"
tree-sitter-typescript = "=0.23.2"
[workspace]
EOT
{
    echo "use tree_sitter_typescript as tree_sitter_typescript_orion;"
    grep -v '^//!' "$crate/examples/trees.rs"
} >"$work/released/src/main.rs"
(cd "$work/released" && cargo build -q --release)
"$work/released/target/release/released" <"$list" >"$work/released.txt"
total=$(wc -l <"$work/released.txt" | tr -d ' ')
# `echo` cannot fail, so `A && B || C` is if-then-else here.
# shellcheck disable=SC2015
same=$(cmp -s "$work/unpatched.txt" "$work/released.txt" && echo "$total" || paste "$work/unpatched.txt" "$work/released.txt" | awk -F'\t' '$0 != "" && $1 == $5 && $2 == $6 && $3 == $7 && $4 == $8' | wc -l | tr -d ' ')
echo "3. unpatched vs released: $same/$total files with identical trees"
paste "$work/patched.txt" "$work/released.txt" | awk -F'\t' '!($2 == $6 && $3 == $7 && $4 == $8) { print "   patched differs: " $1 }'
[ "$same" = "$total" ]
