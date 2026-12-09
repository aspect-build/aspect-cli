#!/usr/bin/env bash
# Regenerates orion/parity/tier2/kinds.json, the rule kinds each pinned reference
# generator generates with their Gazelle KindInfo attribute sets.
#
# Shallow-fetches every source that sources.json pins, at its pinned commit, into
# WORK/src (default ${TMPDIR:-/tmp}/orion-kinds), then runs the Go program in this
# directory, which reads the fetched Go source with go/parser and evaluates each
# language's Kinds() method. A checkout already at its commit is reused. The fetched
# repositories are only read: nothing in them is built or run.
#
# Usage: gen.sh [--work=DIR]
#
# Needs git, go and network access to the pinned repositories.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
out="$(dirname "$here")/kinds.json"
tmp="${TMPDIR:-/tmp}"
work="${tmp%/}/orion-kinds"

for arg in "$@"; do
    case "$arg" in
    --work=*) work="${arg#--work=}" ;;
    -h | --help)
        sed -n '2,13s/^# \{0,1\}//p' "${BASH_SOURCE[0]}"
        exit 0
        ;;
    *)
        echo "gen.sh: unknown argument: $arg" >&2
        exit 2
        ;;
    esac
done

for tool in git go; do
    if ! command -v "$tool" >/dev/null; then
        echo "gen.sh: $tool is not on PATH" >&2
        exit 1
    fi
done

mkdir -p "$work/src"
work="$(cd "$work" && pwd)"

(cd "$here" && GOWORK=off GOFLAGS='' go build -o "$work/kinds" .)

"$work/kinds" checkouts "$here/sources.json" | while read -r dir url commit; do
    dest="$work/src/$dir"
    if [[ -d "$dest/.git" ]] && [[ "$(git -C "$dest" rev-parse HEAD)" == "$commit" ]]; then
        continue
    fi
    echo "gen.sh: fetching $url at $commit" >&2
    rm -rf "$dest"
    mkdir -p "$dest"
    git -C "$dest" init -q
    git -C "$dest" fetch -q --depth 1 "$url" "$commit"
    git -C "$dest" -c advice.detachedHead=false checkout -q FETCH_HEAD
done

trap 'rm -f "$out.tmp"' EXIT
"$work/kinds" generate -src "$work/src" "$here/sources.json" >"$out.tmp"
mv "$out.tmp" "$out"
echo "gen.sh: wrote $out" >&2
