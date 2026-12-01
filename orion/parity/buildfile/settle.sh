#!/usr/bin/env bash
# Settles the goldens of the formatter corpus: for every corpus/<name>.in it writes
# corpus/<name>.golden, the output of buildtools' build.Format, and records in
# corpus/manifest.tsv which buildtools version settled it. The parser is chosen from
# <name> as build.Parse chooses it. This is the only step that runs Go; the cargo
# test in crates/bazel-starlark compares against the committed goldens.
#
# Usage: settle.sh [--commit=COMMIT] [--out=DIR] [CASE.in ...]
#
#   --commit=COMMIT  The buildtools commit to settle with: 2eb4fccefb52 (the
#                    default, linked by the Gazelle v2 reference, module go.mod) or
#                    eaa4d125b423 (linked by the aspect-gazelle reference, module
#                    go.eaa4d125b423.mod), both in ../reference/buildfmt.
#   --out=DIR        Write goldens under DIR instead of next to the inputs and leave
#                    the manifest alone, to compare commits without changing the
#                    corpus.
#   CASE.in ...      Settle only these inputs (default: every input in corpus/).
#
# A corpus input must parse; one that does not makes the script fail.
set -euo pipefail
export LC_ALL=C

here="$(cd "$(dirname "$0")" && pwd)"
corpus="$here/corpus"
buildfmt_src="$here/../reference/buildfmt"
commit=2eb4fccefb52
out=""
inputs=()
for arg in "$@"; do
  case "$arg" in
    --commit=*) commit="${arg#--commit=}" ;;
    --out=*) out="${arg#--out=}" ;;
    -*) echo "settle.sh: unknown flag $arg" >&2; exit 2 ;;
    *) inputs+=("$(cd "$(dirname "$arg")" && pwd)/$(basename "$arg")") ;;
  esac
done

case "$commit" in
  2eb4fccefb52) modfile=go.mod ;;
  *) modfile="go.$commit.mod" ;;
esac
if [ ! -f "$buildfmt_src/$modfile" ]; then
  echo "settle.sh: no module file $modfile for buildtools commit $commit" >&2
  exit 2
fi
version="$(awk '$1 == "require" && $2 == "github.com/bazelbuild/buildtools" { print $3 }' "$buildfmt_src/$modfile")"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
(cd "$buildfmt_src" && go build -modfile="$modfile" -o "$tmp/buildfmt" .)

if [ "${#inputs[@]}" -eq 0 ]; then
  while IFS= read -r -d '' f; do inputs+=("$f"); done \
    < <(find "$corpus" -name '*.in' -type f -print0 | sort -z)
fi

: > "$tmp/batch"
: > "$tmp/settled"
for in in "${inputs[@]}"; do
  name="${in#"$corpus"/}"
  name="${name%.in}"
  golden="${in%.in}.golden"
  if [ -n "$out" ]; then
    golden="$out/$name.golden"
    mkdir -p "$(dirname "$golden")"
  fi
  printf '%s\t%s\t%s\n' "$name" "$in" "$golden" >> "$tmp/batch"
  printf '%s\t%s\n' "$name" "$version" >> "$tmp/settled"
done

"$tmp/buildfmt" -batch < "$tmp/batch"

if [ -z "$out" ]; then
  manifest="$corpus/manifest.tsv"
  touch "$manifest"
  # Keep the entries of cases not settled now, replace the others.
  cut -f1 "$tmp/settled" | sort > "$tmp/names"
  grep -v '^#' "$manifest" | sort -t "$(printf '\t')" -k1,1 \
    | join -t "$(printf '\t')" -v1 - "$tmp/names" > "$tmp/kept" || true
  {
    printf '# case\tbuildtools version that settled its golden\n'
    sort -t "$(printf '\t')" -k1,1 "$tmp/kept" "$tmp/settled"
  } > "$manifest"
fi
echo "settled ${#inputs[@]} cases with buildtools $version"
