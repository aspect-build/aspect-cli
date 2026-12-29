#!/usr/bin/env bash
# Proves that `--experimental_profile_include_target_label`, which the CLI's
# ProfileInsights feature adds to `build` and `test` when the user has not
# set it either way, never discards Bazel's analysis cache: a user who
# alternates between plain `bazel build` and `aspect build` keeps a warm
# server.
#
# For each Bazel release below, in a scratch workspace with its own output
# root, one server runs four builds:
#
#   1. without the flag, to warm the analysis cache;
#   2. with it, which must not discard the cache;
#   3. without it again, which must not discard it either;
#   4. with `-c dbg`, which must discard it: the check that the message
#      this script looks for is the one Bazel prints.
#
# Needs bazelisk (as `bazel` or `bazelisk`) and network access.
#
# Run: ./tools/profile-label-e2e.sh
set -euo pipefail

VERSIONS=(${PROFILE_LABEL_E2E_VERSIONS:-7.7.1 8.9.0 9.3.3})
DISCARD="discarding analysis cache"
BAZELISK="$(command -v bazelisk || command -v bazel)"

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/profile-label.XXXXXX")"
WS="$SCRATCH/ws"
mkdir -p "$WS"
RUNNING=""
STARTUP=(--nosystem_rc --nohome_rc "--output_user_root=$SCRATCH/root")
cleanup() {
    if [ -n "$RUNNING" ]; then
        (cd "$WS" && USE_BAZEL_VERSION="$RUNNING" "$BAZELISK" "${STARTUP[@]}" shutdown) || true
    fi
    rm -rf "$SCRATCH"
}
trap cleanup EXIT

echo 'module(name = "profile_label_e2e")' >"$WS/MODULE.bazel"
cat >"$WS/BUILD.bazel" <<'EOF'
genrule(
    name = "g",
    outs = ["g.txt"],
    cmd = "echo g > $@",
)
EOF

failed=0
for version in "${VERSIONS[@]}"; do
    RUNNING="$version"
    build() {
        (cd "$WS" && USE_BAZEL_VERSION="$version" "$BAZELISK" "${STARTUP[@]}" \
            build --color=no --curses=no //:g "$@" 2>&1)
    }
    expect() {
        local want="$1" what="$2" out
        shift 2
        out="$(build "$@")"
        if grep -q "$DISCARD" <<<"$out"; then
            got=discard
        else
            got=keep
        fi
        if [ "$got" = "$want" ]; then
            echo "ok   $version: $what"
        else
            echo "FAIL $version: $what (wanted $want, got $got)"
            echo "$out" | sed 's/^/    /'
            failed=1
        fi
    }
    build >/dev/null
    expect keep "adding the flag keeps the analysis cache" --experimental_profile_include_target_label
    expect keep "dropping it again keeps the analysis cache"
    expect discard "-c dbg discards it, so the check sees a discard" -c dbg
    (cd "$WS" && USE_BAZEL_VERSION="$version" "$BAZELISK" "${STARTUP[@]}" shutdown)
    RUNNING=""
done
exit "$failed"
