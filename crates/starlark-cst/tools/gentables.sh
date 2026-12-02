#!/usr/bin/env bash
# Regenerates src/tables.rs and src/tables_eaa4.rs from buildtools' grammar.
#
# Usage: gentables.sh [WORK_DIR]
#
# For each buildtools commit the crate reproduces, fetches build/ of
# github.com/bazelbuild/buildtools at that commit into WORK_DIR (default a
# temporary directory), runs goyacc v0.24.0 on build/parse.y and checks that the
# result is the commit's checked-in build/parse.y.go (but for goyacc's "Code
# generated" header, which buildtools leaves out), then rewrites the table
# file from it with gentables.py (keeping the file's header comment) and
# rustfmt. Finally it prints rules.py's mapping of the eaa4d125b423 grammar's
# rules onto 2eb4fccefb52's, which `eaa4_action` in src/parse.rs follows. Needs
# git, go and rustfmt.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
src="$here/../src"
work="${1:-$(mktemp -d)}"
goyacc_version=v0.24.0

# commit, table file
commits=(
  "2eb4fccefb52eeea5cbae46bd145afc0dc625ad5 tables.rs"
  "eaa4d125b4237660202c4c4624863e0de67a4d44 tables_eaa4.rs"
)

GOBIN="$work/bin" go install "golang.org/x/tools/cmd/goyacc@$goyacc_version"
for entry in "${commits[@]}"; do
  read -r commit file <<<"$entry"
  dir="$work/buildtools-${commit:0:12}"
  if [ ! -d "$dir" ]; then
    git init -q "$dir"
    git -C "$dir" remote add origin https://github.com/bazelbuild/buildtools
    git -C "$dir" sparse-checkout set --no-cone /build/
    git -C "$dir" fetch -q --depth=1 origin "$commit"
    git -C "$dir" -c advice.detachedHead=false checkout -q FETCH_HEAD
  fi
  out="$work/parse-${commit:0:12}.y.go"
  (cd "$dir" && "$work/bin/goyacc" -o "$out" -v /dev/null build/parse.y >/dev/null)
  # buildtools checks in the output without goyacc's "Code generated" header.
  if ! tail -n +3 "$out" | cmp -s - "$dir/build/parse.y.go"; then
    echo "gentables.sh: goyacc $goyacc_version does not reproduce build/parse.y.go at $commit" >&2
    exit 1
  fi
  {
    sed '/^$/q' "$src/$file"
    python3 -I "$here/gentables.py" "$dir/build/parse.y.go"
  } >"$work/$file"
  rustfmt --edition 2024 "$work/$file"
  cp "$work/$file" "$src/$file"
  echo "wrote $src/$file from buildtools $commit"
done
python3 -I "$here/rules.py" "$work/buildtools-2eb4fccefb52/build/parse.y" \
  "$work/buildtools-eaa4d125b423/build/parse.y"
