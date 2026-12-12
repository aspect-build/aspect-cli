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
#
# Then the expected summaries are rewritten from the new profiles:
#
#   crates/bazel/src/profile/testdata/regenerate.sh
#   UPDATE_PROFILE_SNAPSHOTS=1 cargo test -p bazel profile::summary
#
# Needs bazelisk and network access for the Bazel releases. Everything runs in
# a temp folder with its own output root, and each server is shut down before
# the next starts.
set -euo pipefail

VERSIONS=(7.7.1 8.9.0 9.3.3)
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/profile-fixture.XXXXXX")"
RUNNING=""
cleanup() {
    if [ -n "$RUNNING" ]; then
        (cd "$WS" && USE_BAZEL_VERSION="$RUNNING" bazelisk "${STARTUP[@]}" shutdown) || true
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

for version in "${VERSIONS[@]}"; do
    short="${version%.*}"
    short="${short//./_}"
    bazel() { (cd "$WS" && USE_BAZEL_VERSION="$version" bazelisk "${STARTUP[@]}" "$@"); }
    out() { echo "$HERE/bazel_${short}_$1.profile.gz"; }

    RUNNING="$version"
    bazel clean --expunge >/dev/null 2>&1 || true
    bazel build "${COMMON[@]}" //:all --profile="$(out labels)" "$LABELS"
    bazel clean
    bazel build "${COMMON[@]}" //:all --profile="$(out nolabels)"
    bazel clean
    cache="$SCRATCH/disk_cache_$short"
    bazel build "${COMMON[@]}" //:all --disk_cache="$cache" --profile="$SCRATCH/warm.profile.gz"
    bazel clean
    bazel build "${COMMON[@]}" //:all --disk_cache="$cache" --profile="$(out disk_cache)" "$LABELS"
    bazel clean --expunge
    bazel build "${COMMON[@]}" //... --profile="$(out slim)" "$LABELS" \
        "${EXTRA_TASKS[@]}"
    bazel shutdown
    RUNNING=""
done
