#!/usr/bin/env bash
# Regenerates the golden profiles `profile::summary`'s snapshot tests read:
# real JSON trace profiles of one small fixture workspace (about 200 actions),
# written by each Bazel release below, in four variants each:
#
#   labels      --experimental_profile_include_target_label, a clean build
#   nolabels    the same build without it
#   disk_cache  labels, built twice against one --disk_cache with a clean
#               between, so the profile is the second build's: cache checks
#               and downloads, few local actions
#   slim        labels plus --experimental_profile_additional_tasks after an
#               expunge, and 300 more actions, enough events to pass the
#               writer's 10,000-event threshold, so later short events are
#               merged into `Nx <name>` rows
#   remote_cache
#               labels, built twice against one gRPC --remote_cache (a local
#               bazel-remote) with a clean between, so the profile is the
#               second build's: remote cache checks and downloads, whose
#               `Remote.download` rows sit inside `remote output download`
#
# `VARIANTS` picks some (`VARIANTS=remote_cache`), all by default. Then the
# expected summaries are rewritten from the new profiles:
#
#   crates/bazel/src/profile/testdata/regenerate.sh
#   UPDATE_PROFILE_SNAPSHOTS=1 cargo test -p bazel profile::summary
#
# Needs bazelisk, and network access for the Bazel releases and bazel-remote.
# Everything runs in a temp folder with its own output root, and each server
# is shut down before the next starts.
set -euo pipefail

VERSIONS=(7.7.1 8.9.0 9.3.3)
VARIANTS="${VARIANTS:-labels nolabels disk_cache slim remote_cache}"
BAZEL_REMOTE_VERSION=2.6.4
bazel_remote_sha256() {
    case "$1" in
    darwin-amd64) echo e67468c004d0bd727371e9aed39b529518f483d635fc62bddbe468d4e125d80f ;;
    darwin-arm64) echo ebde44a9dd6fd645b1ee36b6bf5fe141c3e5aa193ae59f031b50cc390cd1a0a2 ;;
    linux-amd64) echo 6a6b64666c2238ec6b49b7b29f5e41e4149de09417a0028897c9bffe40376876 ;;
    linux-arm64) echo 295e54fd58841211b00fb204cafc13affc6a13d8946a4520c0ecdce22626ef93 ;;
    *) echo "no bazel-remote for $1" >&2 && return 1 ;;
    esac
}
wants() { [[ " $VARIANTS " == *" $1 "* ]]; }
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/profile-fixture.XXXXXX")"
RUNNING=""
CACHE_PID=""
cleanup() {
    if [ -n "$RUNNING" ]; then
        (cd "$WS" && USE_BAZEL_VERSION="$RUNNING" bazelisk "${STARTUP[@]}" shutdown) || true
    fi
    if [ -n "$CACHE_PID" ]; then
        kill "$CACHE_PID" 2>/dev/null || true
    fi
    rm -rf "$SCRATCH"
}
trap cleanup EXIT
WS="$SCRATCH/ws"
mkdir -p "$WS"

cat >"$WS/MODULE.bazel" <<'EOF'
module(name = "profile_fixture")
EOF

cat >"$WS/defs.bzl" <<'EOF'
def _step_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".out")
    ins = ctx.files.srcs
    ctx.actions.run_shell(
        inputs = ins,
        outputs = [out],
        command = "sleep {sleep}; for f in {ins}; do cat $f; done > {out}; echo {name} >> {out}".format(
            sleep = ctx.attr.sleep,
            ins = " ".join([f.path for f in ins]) or "/dev/null",
            out = out.path,
            name = ctx.label.name,
        ),
        mnemonic = ctx.attr.mnemonic,
        progress_message = ctx.attr.mnemonic + " %{label}",
    )
    return [DefaultInfo(files = depset([out]))]

step = rule(
    implementation = _step_impl,
    attrs = {
        "srcs": attr.label_list(allow_files = True),
        "mnemonic": attr.string(default = "FakeCompile"),
        "sleep": attr.string(default = "0"),
    },
)
EOF

{
    echo 'load(":defs.bzl", "step")'
    # 150 leaves, 30 archives of 5 leaves each, 10 genrules and a chain of 10
    # links: the chain is the critical path.
    for i in $(seq 0 149); do
        echo "step(name = \"lib_$i\", mnemonic = \"FakeCompile\", sleep = \"0.0$((i % 9 + 1))\")"
    done
    for a in $(seq 0 29); do
        deps=""
        for j in 0 1 2 3 4; do deps="$deps\":lib_$((a * 5 + j))\", "; done
        echo "step(name = \"archive_$a\", mnemonic = \"FakeArchive\", sleep = \"0.05\", srcs = [$deps])"
    done
    for g in $(seq 0 9); do
        echo "genrule(name = \"gen_$g\", outs = [\"gen_$g.txt\"], cmd = \"sleep 0.1; echo $g > \$@\")"
    done
    all=""
    for a in $(seq 0 29); do all="$all\":archive_$a\", "; done
    echo "step(name = \"link_0\", mnemonic = \"FakeLink\", sleep = \"0.3\", srcs = [$all])"
    for c in $(seq 1 9); do
        echo "step(name = \"link_$c\", mnemonic = \"FakeLink\", sleep = \"0.3\", srcs = [\":link_$((c - 1))\"])"
    done
} >"$WS/BUILD.bazel"

# 300 more actions, built only for the slim variant, to take it past the
# writer's threshold.
mkdir -p "$WS/more"
{
    echo 'load("//:defs.bzl", "step")'
    for i in $(seq 0 299); do
        echo "step(name = \"more_$i\", sleep = \"0.01\")"
    done
} >"$WS/more/BUILD.bazel"

LABELS=--experimental_profile_include_target_label
STARTUP=(--nosystem_rc --nohome_rc "--output_user_root=$SCRATCH/root")
COMMON=(--jobs=4 --color=no --curses=no --noshow_progress)
EXTRA_TASKS=()
for task in vfs_stat vfs_dir vfs_readlink vfs_open vfs_read vfs_write vfs_glob vfs_xattr vfs_md5 \
    skyframe_eval skyfunction starlark_parser starlark_user_fn starlark_builtin_fn \
    action_check action_lock action_update info; do
    EXTRA_TASKS+=("--experimental_profile_additional_tasks=$task")
done

# A local gRPC cache for the remote_cache variant, on a port of its own.
CACHE_URL=""
if wants remote_cache; then
    os="$(uname -s | tr '[:upper:]' '[:lower:]')"
    arch="$(uname -m)"
    case "$arch" in x86_64) arch=amd64 ;; aarch64) arch=arm64 ;; esac
    platform="$os-$arch"
    remote="$SCRATCH/bazel-remote"
    curl -fsSL -o "$remote" \
        "https://github.com/buchgr/bazel-remote/releases/download/v$BAZEL_REMOTE_VERSION/bazel-remote-$BAZEL_REMOTE_VERSION-$platform"
    echo "$(bazel_remote_sha256 "$platform")  $remote" | shasum -a 256 -c -
    chmod +x "$remote"
    port="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
    "$remote" --dir "$SCRATCH/remote_cache" --max_size 1 --grpc_address "127.0.0.1:$port" \
        --http_address 127.0.0.1:0 >"$SCRATCH/bazel-remote.log" 2>&1 &
    CACHE_PID=$!
    CACHE_URL="grpc://127.0.0.1:$port"
    for _ in $(seq 50); do
        nc -z 127.0.0.1 "$port" 2>/dev/null && break
        sleep 0.2
    done
fi

for version in "${VERSIONS[@]}"; do
    short="${version%.*}"
    short="${short//./_}"
    bazel() { (cd "$WS" && USE_BAZEL_VERSION="$version" bazelisk "${STARTUP[@]}" "$@"); }
    out() { echo "$HERE/bazel_${short}_$1.profile.gz"; }

    RUNNING="$version"
    bazel clean --expunge >/dev/null 2>&1 || true
    if wants labels; then
        bazel build "${COMMON[@]}" //:all --profile="$(out labels)" "$LABELS"
        bazel clean
    fi
    if wants nolabels; then
        bazel build "${COMMON[@]}" //:all --profile="$(out nolabels)"
        bazel clean
    fi
    if wants disk_cache; then
        cache="$SCRATCH/disk_cache_$short"
        bazel build "${COMMON[@]}" //:all --disk_cache="$cache" --profile="$SCRATCH/warm.profile.gz"
        bazel clean
        bazel build "${COMMON[@]}" //:all --disk_cache="$cache" --profile="$(out disk_cache)" "$LABELS"
        bazel clean
    fi
    if wants remote_cache; then
        # The cache's keys differ per Bazel release, so each warms its own.
        bazel build "${COMMON[@]}" //:all --remote_cache="$CACHE_URL" --profile="$SCRATCH/warm.profile.gz"
        bazel clean
        bazel build "${COMMON[@]}" //:all --remote_cache="$CACHE_URL" --profile="$(out remote_cache)" "$LABELS"
        bazel clean
    fi
    if wants slim; then
        bazel clean --expunge
        bazel build "${COMMON[@]}" //... --profile="$(out slim)" "$LABELS" \
            "${EXTRA_TASKS[@]}"
    fi
    bazel shutdown
    RUNNING=""
done
