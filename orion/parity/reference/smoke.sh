#!/usr/bin/env bash
# Proves each reference binary from build.sh runs: copies the smoke/ fixture (one
# package per language) into a temp repo per binary, runs the binary there in update
# mode, and checks that each language's directory gains a BUILD.bazel holding the
# expected rule kinds. The binaries run with an empty environment apart from PATH,
# HOME and the variables they are configured by, so the host's settings cannot answer.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
manifest="$("$here/build.sh")"
bin() { python3 -I -c 'import json, sys; print(json.loads(sys.argv[1])["binaries"][sys.argv[2]])' "$manifest" "$1"; }

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/home"

# Runs a binary for at most 120 seconds in a fresh copy of the fixture.
#   run <name> <env assignments...> -- <binary> <args...>
run() {
    local name="$1" repo="$tmp/$1"
    shift
    local envs=()
    while [[ "$1" != "--" ]]; do
        envs+=("$1")
        shift
    done
    shift
    cp -R "$here/smoke" "$repo"
    echo 'module(name = "smoke")' >"$repo/MODULE.bazel"
    (cd "$repo" && env -i PATH=/usr/bin:/bin HOME="$tmp/home" "${envs[@]}" \
        perl -e 'alarm shift; exec @ARGV or exit 127' 120 "$@" -repo_root="$repo")
}

run gazelle -- "$(bin gazelle)" update -go_prefix=example.com/smoke
run aspect_gazelle ENABLE_LANGUAGES=js,kotlin -- "$(bin aspect_gazelle)" update -bzlmod -mode=fix

failed=0
# <binary> <package> <rule kinds...>
expect() {
    local name="$1" pkg="$2" build="$tmp/$1/$2/BUILD.bazel"
    shift 2
    for kind in "$@"; do
        if [[ -f "$build" ]] && grep -q "^$kind(" "$build"; then
            echo "PASS $name $pkg $kind"
        else
            echo "FAIL $name $pkg $kind"
            failed=1
        fi
    done
}
expect gazelle go proto_library go_proto_library go_library
expect gazelle py py_library
expect gazelle bzl bzl_library
expect gazelle cc cc_library
expect aspect_gazelle ts ts_project
expect aspect_gazelle kt kt_jvm_library
exit "$failed"
