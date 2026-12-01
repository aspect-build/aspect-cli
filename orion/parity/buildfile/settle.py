#!/usr/bin/env python3
"""Settles the goldens of a formatter corpus set in place.

Usage: python3 -I settle.py [--work=DIR] [--eaa4] SET_DIR

Formats every input `SET_DIR/<case>.in` with the buildtools oracle at the default
commit and rewrites its golden and manifest row (see sets.py): `golden` with
`<case>.golden` when the output differs from the input, `unchanged` with no golden
otherwise. A case keeps its eaa4d125b423 row, re-settled, if it had one; with
`--eaa4` every case gets one where that commit's output differs from the default
commit's. Seeds and mutation kinds are kept. Every input must parse.

The corpus and mutants sets are generated whole by import.py, mutate.py and
minimise.py (see full.sh); this script settles hand-written sets such as
`regressions/`, whose inputs are minimised reproductions of fixed port bugs.
"""

import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sets  # noqa: E402


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--work", default=sets.DEFAULT_WORK)
    parser.add_argument("--eaa4", action="store_true")
    parser.add_argument("set_dir")
    args = parser.parse_args()
    set_dir = os.path.abspath(args.set_dir)

    old = {}
    if os.path.exists(os.path.join(set_dir, "manifest.tsv")):
        for r in sets.read_manifest(set_dir):
            old.setdefault(r["case"], []).append(r)
    names = []
    for root, _, files in os.walk(set_dir):
        for f in files:
            path = os.path.join(root, f)
            if f.endswith(".golden"):
                os.remove(path)
            elif f.endswith(".in"):
                names.append(os.path.relpath(path, set_dir)[: -len(".in")])
    names.sort()

    cases = [(n, os.path.join(set_dir, n + ".in")) for n in names]
    settled = {c: sets.settle(sets.build_buildfmt(args.work, c), cases) for c in sets.COMMITS}
    rows = []
    for name, path in cases:
        default = settled[sets.DEFAULT_COMMIT][name]
        if default is None:
            raise SystemExit("settle.py: %s does not parse" % path)
        outs = {sets.DEFAULT_COMMIT: default}
        prev = old.get(name, [])
        eaa4 = settled[sets.EAA4_COMMIT][name]
        had_eaa4 = any(sets.commit_of_version(r["buildtools"]) == sets.EAA4_COMMIT for r in prev)
        if eaa4 is not None and (had_eaa4 or (args.eaa4 and eaa4 != default)):
            outs[sets.EAA4_COMMIT] = eaa4
        with open(path, "rb") as f:
            data = f.read()
        seed, kinds = (prev[0]["seed"], prev[0]["kinds"]) if prev else ("-", "-")
        for row in sets.store_case(set_dir, name, data, outs):
            row.update(seed=seed, kinds=kinds)
            rows.append(row)
    sets.write_manifest(set_dir, rows)
    print("settled %d cases in %s" % (len(cases), set_dir))


if __name__ == "__main__":
    main()
