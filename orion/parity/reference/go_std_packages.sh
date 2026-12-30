#!/usr/bin/env bash
# Writes orion/extensions/go/std_packages.axl from the standard library package list the
# pinned reference Gazelle is built with. In a Bazel build, Gazelle's checked-in
# language/go/std_package_list.go is not used: @bazel_gazelle//language/go:std_package_list
# generates it from the packages.txt of the Go SDK that versions.json pins (go_sdk), and
# this script builds that target and copies its keys. Rerun it after a re-pin.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
out="$here/../../extensions/go/std_packages.axl"
bazel=(bazel --nosystem_rc --nohome_rc)
flags=(--compilation_mode=opt --symlink_prefix=/)
quiet=(--noshow_progress --ui_event_filters=-info)
target=@bazel_gazelle//language/go:std_package_list

cd "$here"
trap '"${bazel[@]}" shutdown >/dev/null 2>&1 || true' EXIT
"${bazel[@]}" build "${flags[@]}" "$target" >&2
execroot="$("${bazel[@]}" info "${flags[@]}" "${quiet[@]}" execution_root)"
generated="$execroot/$("${bazel[@]}" cquery "${flags[@]}" "${quiet[@]}" --output=files "$target")"

python3 -I - "$here/versions.json" "$generated" "$out" <<'EOF'
import json
import re
import sys

versions_path, generated, out = sys.argv[1:]
gazelle = json.load(open(versions_path))["references"]["gazelle"]
commit = next(c["commit"] for c in gazelle["components"] if c["name"] == "gazelle")
packages = re.findall(r'^\t"([^"]+)": true,$', open(generated).read(), re.M)
if not packages:
    sys.exit(f"go_std_packages.sh: no packages in {generated}")
with open(out, "w") as f:
    f.write(
        '"""The Go standard library\'s packages, which need no dependency: Gazelle\'s '
        "`stdPackages` as the pinned reference builds it (`@bazel_gazelle//language/go:std_package_list` "
        f"at gazelle {commit}, from the packages of Go {gazelle['go_sdk']}). "
        'Written by `orion/parity/reference/go_std_packages.sh`."""\n\n'
    )
    f.write("STD_PACKAGES = {\n")
    for p in packages:
        f.write(f'    "{p}": True,\n')
    f.write("}\n")
print(f"{out}: {len(packages)} packages", file=sys.stderr)
EOF
