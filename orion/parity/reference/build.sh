#!/usr/bin/env bash
# Builds every reference generator pinned in versions.json and prints their paths as
# JSON on stdout:
#
#   {"key": ..., "platform": ..., "dir": ..., "binaries": {"gazelle": ..., "aspect_gazelle": ..., "buildfmt": ...}}
#
# Binaries are copied into a content-addressed cache,
# ${XDG_CACHE_HOME:-$HOME/.cache}/aspect/orion-reference/<key>/<platform>/, where the
# key is a sha256 over versions.json and every file under buildfmt/, the sources the
# buildfmt binary builds from, so a re-pin or a buildfmt change builds into a fresh
# directory and a warm cache returns without starting Bazel. A cold run checks that the build resolves exactly the pins in versions.json
# (Bazel release, module versions, the buildtools version Go MVS selects, and the
# prebuilt binaries' URLs and sha256) before filling the cache, then shuts its Bazel
# server down. Bazel ignores the system and home rc files, so the host's Bazel
# settings cannot change the build. Progress goes to stderr.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
versions="$here/versions.json"

case "$(uname -s)" in
Darwin) os=darwin ;;
Linux) os=linux ;;
*)
    echo "build.sh: unsupported OS $(uname -s)" >&2
    exit 1
    ;;
esac
case "$(uname -m)" in
arm64 | aarch64) arch=arm64 ;;
x86_64 | amd64) arch=amd64 ;;
*)
    echo "build.sh: unsupported CPU $(uname -m)" >&2
    exit 1
    ;;
esac
platform="${os}_${arch}"

key="$(cd "$here" && { echo versions.json; find buildfmt -type f | LC_ALL=C sort; } |
    tr '\n' '\0' | xargs -0 shasum -a 256 | shasum -a 256 | cut -d' ' -f1)"
dir="${XDG_CACHE_HOME:-$HOME/.cache}/aspect/orion-reference/$key/$platform"
manifest="$dir/manifest.json"

if [[ -f "$manifest" ]]; then
    cat "$manifest"
    exit 0
fi

bazel=(bazel --nosystem_rc --nohome_rc)
flags=(--compilation_mode=opt --symlink_prefix=/)
quiet=(--noshow_progress --ui_event_filters=-info)
mkdir -p "${dir%/*}"
staging="$(mktemp -d "$dir.staging.XXXXXX")"
cleanup() {
    rm -rf "$staging"
    rmdir "${dir%/*}" 2>/dev/null || true
    (cd "$here" && "${bazel[@]}" shutdown >/dev/null 2>&1) || true
}
trap cleanup EXIT
cd "$here"

"${bazel[@]}" build "${flags[@]}" //:gazelle //:aspect_gazelle //buildfmt >&2
info="$("${bazel[@]}" info "${flags[@]}" "${quiet[@]}" execution_root release)"
files="$("${bazel[@]}" cquery "${flags[@]}" "${quiet[@]}" --output=files '//:gazelle + //:aspect_gazelle + //buildfmt')"
graph="$("${bazel[@]}" mod graph "${quiet[@]}" --output=json --depth=1)"
buildtools="$("${bazel[@]}" mod show_repo "${quiet[@]}" --base_module=gazelle \
    --output=streamed_jsonproto @com_github_bazel_contrib_buildtools_v10)"
prebuilts="$("${bazel[@]}" mod show_repo "${quiet[@]}" --output=streamed_jsonproto \
    @aspect_gazelle_darwin_amd64 @aspect_gazelle_darwin_arm64 \
    @aspect_gazelle_linux_amd64 @aspect_gazelle_linux_arm64)"

python3 -I - "$versions" "$platform" "$info" "$files" "$graph" "$buildtools" "$prebuilts" \
    "$staging" "$dir" "$key" <<'EOF'
"""Checks the resolved build against versions.json and stages the binaries."""

import hashlib
import json
import os
import shutil
import sys

(versions_path, platform, info, files, graph, buildtools, prebuilts, staging, final_dir,
 key) = sys.argv[1:]
versions = json.load(open(versions_path))
refs = versions["references"]
errors = []


def check(what, want, got):
    if want != got:
        errors.append(f"{what}: versions.json pins {want!r}, the build resolves {got!r}")


info = dict(line.split(": ", 1) for line in info.splitlines())
execroot = info["execution_root"]
check("bazel", versions["bazel"], info["release"].removeprefix("release "))

resolved = {d["name"]: d["version"] for d in json.loads(graph)["dependencies"]}
check("rules_go", refs["gazelle"]["rules_go"], resolved.get("rules_go"))
for c in refs["gazelle"]["components"]:
    check(c["bcr_module"], c["version"], resolved.get(c["bcr_module"]))


def repo_attrs(line):
    repo = json.loads(line)
    attrs = {a["name"]: a.get("stringValue", a.get("stringListValue")) for a in repo["attribute"]}
    return repo["originalName"], attrs


_, attrs = repo_attrs(buildtools.splitlines()[0])
check("gazelle buildtools", refs["gazelle"]["buildtools"]["version"], attrs.get("version"))
check("buildfmt buildtools", refs["buildfmt"]["buildtools"]["version"], attrs.get("version"))

for line in prebuilts.splitlines():
    name, attrs = repo_attrs(line)
    pin = refs["aspect_gazelle"]["binaries"][name.removeprefix("aspect_gazelle_")]
    check(name, (pin["sha256"], [pin["url"]]), (attrs.get("sha256"), attrs.get("urls")))

outputs = files.split()
gazelle = os.path.join(execroot, next(f for f in outputs if f.endswith("/gazelle")))
buildfmt = os.path.join(execroot, next(f for f in outputs if f.endswith("/buildfmt")))
aspect_gazelle = os.path.join(
    execroot, next(f for f in outputs if not f.endswith(("/gazelle", "/buildfmt"))))
digest = hashlib.sha256(open(aspect_gazelle, "rb").read()).hexdigest()
check(f"aspect_gazelle {platform} sha256", refs["aspect_gazelle"]["binaries"][platform]["sha256"], digest)

if errors:
    sys.exit("build.sh: the build does not match versions.json:\n  " + "\n  ".join(errors))

binaries = {}
for name, src in (("gazelle", gazelle), ("aspect_gazelle", aspect_gazelle), ("buildfmt", buildfmt)):
    dst = os.path.join(staging, name)
    shutil.copyfile(src, dst)
    os.chmod(dst, 0o555)
    binaries[name] = os.path.join(final_dir, name)
manifest = {"key": key, "platform": platform, "dir": final_dir, "binaries": binaries}
with open(os.path.join(staging, "manifest.json"), "w") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
os.chmod(staging, 0o755)
try:
    os.rename(staging, final_dir)
except OSError:
    # A concurrent run filled the cache first; its copy is identical.
    if not os.path.isfile(os.path.join(final_dir, "manifest.json")):
        raise
EOF

cat "$manifest"
