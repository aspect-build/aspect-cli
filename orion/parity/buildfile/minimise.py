#!/usr/bin/env python3
"""Selects the committed formatter corpus sets from the full sets.

Usage: python3 -I minimise.py [--work=DIR] [--full=DIR] [--set=NAME]... [--no-write]

The full sets (`<full>/corpus` from import.py and `<full>/mutants` from
mutate.py, default `<work>/full`) are too large to commit and most of their
cases exercise nothing the others do not. This script keeps, for each set, the
smallest set of cases it finds whose features cover the features of the whole
set, and writes it to `corpus/` and `mutants/` next to this script (unless
`--no-write`). `--set` limits it to the named sets, so each can run on its own.

A case's features come from `crates/bazel-starlark/examples/corpus_features.rs`,
built with `-C instrument-coverage` (and branch coverage) in `<work>/cov`, which
formats it with every builtin buildtools profile: its file type, node kinds in
context, comment slots, printer and rewrite decisions with each profile, and
every coverage counter of starlark-cst and bazel-starlark that formatting it
increments. Mutants add `kind <file name> <mutation kind>`, so every mutation
kind stays represented for every file name it was applied to, and `<commit>
<file name> <mutation kind>` for each other synced commit whose result for the
case differs from the default commit's. The cover is greedy: repeatedly the case adding the most uncovered features, ties
going to the smaller input. Every case whose features include one no other case
has is kept.

Coverage counters are not the coverage itself: a region's count can be an
expression over counters (`a - b`), so cases that increment the same counters as
the whole set can still miss a line. The script therefore measures with llvm-cov
the lines, regions and branches of starlark-cst and bazel-starlark that the whole
set and the kept cases cover; for each item only the whole set covers it bisects
the remaining cases for one that covers it (counts only add up, so the search is
exact) and keeps that case too, until both cover the same. It prints case counts,
coverage and sizes.

It needs the `llvm-tools` rustup component; branch coverage uses the unstable
`-Zcoverage-options=branch`, enabled with RUSTC_BOOTSTRAP=1. It is an offline tool:
CI never runs it.
"""

import argparse
import heapq
import json
import os
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sets  # noqa: E402

SETS = ("corpus", "mutants")
CRATES = ("crates/starlark-cst/src/", "crates/bazel-starlark/src/")


def build_tool(work):
    target = os.path.join(work, "cov")
    env = dict(os.environ)
    env.update(
        CARGO_TARGET_DIR=target,
        RUSTC_BOOTSTRAP="1",
        RUSTFLAGS="-C instrument-coverage -Zcoverage-options=branch --cfg orion_coverage",
    )
    subprocess.run(
        ["cargo", "build", "-q", "-p", "bazel-starlark", "--example", "corpus_features", "--features", "trace"],
        cwd=sets.REPO_ROOT,
        env=env,
        check=True,
    )
    return os.path.join(target, "debug", "examples", "corpus_features")


def llvm_tool(name):
    sysroot = subprocess.run(["rustc", "--print", "sysroot"], capture_output=True, text=True, check=True).stdout.strip()
    host = subprocess.run(["rustc", "-vV"], capture_output=True, text=True, check=True).stdout
    host = next(l.split()[1] for l in host.splitlines() if l.startswith("host:"))
    return os.path.join(sysroot, "lib", "rustlib", host, "bin", name)


def case_features(tool, full, names):
    out = subprocess.run(
        [tool, "features"] + [os.path.join(full, s) for s in names],
        env=dict(os.environ, LLVM_PROFILE_FILE=os.devnull),
        capture_output=True,
        check=True,
    ).stdout.decode()
    feats = {}
    for line in out.splitlines():
        parts = line.split("\t")
        feats[parts[0]] = set(parts[1:])
    return feats


def mutant_features(full, feats):
    _, rows = sets.read_manifest(os.path.join(full, "mutants"))
    for r in rows:
        cid = "mutants/" + r["case"]
        base = os.path.basename(r["case"])
        default = r["cells"][sets.DEFAULT_COMMIT]
        for k in r["kinds"].split(","):
            feats[cid].add("kind %s %s" % (base, k))
            for c, cell in r["cells"].items():
                if c != sets.DEFAULT_COMMIT and cell != default:
                    feats[cid].add("%s %s %s" % (c, base, k))


def greedy(cases, feats, size):
    """The greedy set cover of the union of `feats` over `cases`."""
    uncovered = set().union(*(feats[c] for c in cases))
    total = len(uncovered)
    heap = [(-len(feats[c]), size[c], c) for c in cases]
    heapq.heapify(heap)
    chosen = []
    while uncovered:
        _, sz, c = heapq.heappop(heap)
        gain = len(feats[c] & uncovered)
        if gain == 0:
            continue
        if heap and (-gain, sz, c) > heap[0]:
            heapq.heappush(heap, (-gain, sz, c))
            continue
        chosen.append(c)
        uncovered -= feats[c]
    return sorted(chosen), total


def coverage(tool, set_dir, names, work):
    """The lines, regions and branches of the two crates that formatting `names`
    covers, and all of them: two dicts of metric -> set of items. A line or region
    that any instantiation covers is covered."""
    prof = tempfile.mkdtemp(dir=work)
    try:
        lst = os.path.join(prof, "list")
        with open(lst, "w") as f:
            f.write("".join(n + "\n" for n in names))
        raw = os.path.join(prof, "run.profraw")
        subprocess.run([tool, "run", set_dir, lst], env=dict(os.environ, LLVM_PROFILE_FILE=raw), check=True)
        data = os.path.join(prof, "run.profdata")
        subprocess.run([llvm_tool("llvm-profdata"), "merge", "-sparse", raw, "-o", data], check=True)

        def export(fmt):
            return subprocess.run(
                [llvm_tool("llvm-cov"), "export", "--format=" + fmt, "--instr-profile=" + data, tool],
                capture_output=True,
                check=True,
            ).stdout.decode()

        lcov, exported = export("lcov"), json.loads(export("text"))
    finally:
        shutil.rmtree(prof)
    covered = {"lines": set(), "regions": set(), "branches": set()}
    totals = {"lines": set(), "regions": set(), "branches": set()}
    path = None
    for line in lcov.splitlines():
        if line.startswith("SF:"):
            path = os.path.relpath(line[3:], sets.REPO_ROOT)
            if not path.startswith(CRATES):
                path = None
        elif path and line.startswith("DA:"):
            ln, count = line[3:].split(",")[:2]
            totals["lines"].add((path, ln))
            if int(count):
                covered["lines"].add((path, ln))
        elif path and line.startswith("BRDA:"):
            ln, block, branch, taken = line[5:].split(",")
            totals["branches"].add((path, ln, block, branch))
            if taken not in ("-", "0"):
                covered["branches"].add((path, ln, block, branch))
    for fn in exported["data"][0]["functions"]:
        for r in fn["regions"]:
            fpath = os.path.relpath(fn["filenames"][r[5]], sets.REPO_ROOT)
            if not fpath.startswith(CRATES) or r[7] != 0:
                continue
            key = (fpath, r[0], r[1], r[2], r[3])
            totals["regions"].add(key)
            if r[4]:
                covered["regions"].add(key)
    return covered, totals


def tree_size(d):
    n = 0
    for root, _, files in os.walk(d):
        for f in files:
            n += os.path.getsize(os.path.join(root, f))
    return n


def write_set(full_dir, out_dir, keep):
    commits, rows = sets.read_manifest(full_dir)
    rows = [r for r in rows if r["case"] in keep]
    header = sets.header_comments(full_dir).replace("# Selected by minimise.py from the full set; see sets.py.\n", "")
    sets.reset_dir(out_dir)
    for r in rows:
        files = [r["case"] + ".in"]
        for cell in sorted(set(r["cells"].values())):
            if cell.startswith("golden"):
                files.append(os.path.relpath(sets.golden_path(full_dir, r["case"], cell), full_dir))
        for rel in files:
            dst = os.path.join(out_dir, rel)
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            shutil.copyfile(os.path.join(full_dir, rel), dst)
    header += "# Selected by minimise.py from the full set; see sets.py.\n"
    sets.write_manifest(out_dir, commits, rows, header)


def missing(cov_all, cov_kept):
    return {(m, k) for m in cov_all for k in cov_all[m] - cov_kept[m]}


def repair(tool, set_dir, all_names, names, cov_all, work):
    """Adds cases to `names` until they cover everything `all_names` covers."""
    names = list(names)
    cov_kept, _ = coverage(tool, set_dir, names, work)
    while True:
        gap = missing(cov_all, cov_kept)
        if not gap:
            return names, cov_kept
        item = min(gap)
        pool = [n for n in all_names if n not in set(names)]
        while len(pool) > 1:
            half = pool[: len(pool) // 2]
            cov, _ = coverage(tool, set_dir, names + half, work)
            pool = half if item[1] in cov[item[0]] else pool[len(pool) // 2 :]
        names.append(pool[0])
        print("  added %s for %s %s" % (pool[0], item[0], item[1]))
        cov_kept, _ = coverage(tool, set_dir, names, work)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--work", default=sets.DEFAULT_WORK)
    parser.add_argument("--full")
    parser.add_argument("--set", action="append", choices=SETS, dest="sets")
    parser.add_argument("--no-write", action="store_true")
    args = parser.parse_args()
    full = args.full or os.path.join(args.work, "full")
    names = args.sets or list(SETS)

    tool = build_tool(args.work)
    feats = case_features(tool, full, names)
    if "mutants" in names:
        mutant_features(full, feats)
    for s in names:
        set_dir = os.path.join(full, s)
        cases = sorted(c for c in feats if c.startswith(s + "/"))
        size = {c: os.path.getsize(os.path.join(full, c + ".in")) for c in cases}
        chosen, total = greedy(cases, feats, size)
        names = [c[len(s) + 1 :] for c in chosen]
        kept_feats = set().union(*(feats[c] for c in chosen))
        assert len(kept_feats) == total
        all_names = [c[len(s) + 1 :] for c in cases]
        cov_all, totals = coverage(tool, set_dir, all_names, args.work)
        greedy_count = len(names)
        names, cov_kept = repair(tool, set_dir, all_names, names, cov_all, args.work)
        print(
            "%s: kept %d of %d cases (%d by features, %d for coverage); features %d of %d"
            % (s, len(names), len(cases), greedy_count, len(names) - greedy_count, len(kept_feats), total)
        )
        for m in ("lines", "regions", "branches"):
            print("  %s covered: full %d, kept %d (of %d)" % (m, len(cov_all[m]), len(cov_kept[m]), len(totals[m])))
        if not args.no_write:
            out = os.path.join(sets.HERE, s)
            write_set(set_dir, out, set(names))
            print("  wrote %s: %d bytes (full set %d bytes)" % (out, tree_size(out), tree_size(set_dir)))


if __name__ == "__main__":
    main()
