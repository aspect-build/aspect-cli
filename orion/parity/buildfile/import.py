#!/usr/bin/env python3
"""Imports the full real-file formatter corpus from pinned sources.

Usage: python3 -I import.py [--work=DIR] [--out=DIR]

Fetches each source in SOURCES at its pinned commit into `<work>/sources`, selects
its Starlark files by name (see `is_starlark`), skipping `.git`, `vendor`,
`node_modules` and `bazel-*` directories, symlinks, files over 64 KiB and files
that are not UTF-8, keeps only the first file by path among files with identical
contents and the same file type, settles every file with the buildtools oracle at
both commits, drops files neither commit parses, and writes the set to `<out>`
(default `<work>/full/corpus`) with its manifest (see sets.py).

The committed `corpus/` is the subset of this set that `minimise.py` keeps; this
script reproduces the full set it was chosen from.
"""

import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sets  # noqa: E402

LIMIT = 64 * 1024

# (directory in the set, repository URL, commit, subdirectories or None for all)
SOURCES = [
    (
        "aspect-cli",
        "https://github.com/aspect-build/aspect-cli",
        "57717cc60e94149bf2321d3aebabdce15eaaf689",
        None,
    ),
    (
        "bazel-gazelle",
        "https://github.com/bazel-contrib/bazel-gazelle",
        "ca3f645f6e96ca8718312ab53a53d9d3bf64167e",
        None,
    ),
    (
        "gazelle_cc",
        "https://github.com/EngFlow/gazelle_cc",
        "c6f3dcaf1ee445ac9d426d2ff066214896fc9db6",
        None,
    ),
    (
        "aspect-gazelle",
        "https://github.com/aspect-build/aspect-gazelle",
        "9b634526bc1076887006336ed4f27a422d9f1687",
        ["common", "language", "runner", "treesitter"],
    ),
]

SKIP_DIRS = {".git", "node_modules", "vendor"}


def is_starlark(filename):
    b = filename.lower()
    if b.endswith(".oss"):
        b = b[:-4]
    if b in ("build", "build.bazel", "workspace", "workspace.bazel", "workspace.bzlmod", "module.bazel"):
        return True
    if b in ("build.in", "build.out", "build.old", "build.want", "build.bazel.in", "build.bazel.out"):
        return True
    return b.endswith(".bzl") or b.endswith(".module.bazel") or b.endswith(".build")


def file_type(filename):
    """The parser `build.Parse` picks at the default commit."""
    b = os.path.basename(filename).lower()
    if b.endswith(".oss"):
        b = b[:-4]
    if b == "module.bazel" or b.endswith(".module.bazel"):
        return "module"
    stem, ext = os.path.splitext(b)
    if ext == ".bzl":
        return "bzl"
    if ext == ".sky":
        return "default"
    if ext == ".build" or stem == "build" or stem.startswith("build."):
        return "build"
    if ext == ".workspace" or stem == "workspace" or stem.startswith("workspace."):
        return "workspace"
    return "default"


def walk(root):
    """Yields the relative paths of selected files under `root`, a directory's
    files before its subdirectories, both sorted."""
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(
            d for d in dirnames if d not in SKIP_DIRS and not d.startswith("bazel-")
        )
        for fn in sorted(filenames):
            p = os.path.join(dirpath, fn)
            if is_starlark(fn) and not os.path.islink(p):
                yield os.path.relpath(p, root)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--work", default=sets.DEFAULT_WORK)
    parser.add_argument("--out")
    args = parser.parse_args()
    out = args.out or os.path.join(args.work, "full", "corpus")

    files = []
    seen = set()
    for key, url, commit, paths in SOURCES:
        root = sets.fetch(os.path.join(args.work, "sources"), key, url, commit, paths)
        for rel in walk(root):
            with open(os.path.join(root, rel), "rb") as f:
                data = f.read()
            if len(data) > LIMIT:
                continue
            try:
                data.decode("utf-8")
            except UnicodeDecodeError:
                continue
            if (data, file_type(rel)) in seen:
                continue
            seen.add((data, file_type(rel)))
            files.append((key + "/" + rel, os.path.join(root, rel), data))

    settled = sets.settle_all(args.work, [(name, path) for name, path, _ in files])
    sets.reset_dir(out)
    rows = []
    kept = dropped = 0
    for name, _, data in files:
        outs = sets.outcomes({c: settled[c][name] for c in sets.COMMITS})
        if outs is None:
            dropped += 1
            continue
        kept += 1
        for row in sets.store_case(out, name, data, outs):
            row.update(seed="-", kinds="-")
            rows.append(row)
    sets.write_manifest(out, rows)
    print("imported %d cases (%d rows) into %s (%d did not parse)" % (kept, len(rows), out, dropped))


if __name__ == "__main__":
    main()
