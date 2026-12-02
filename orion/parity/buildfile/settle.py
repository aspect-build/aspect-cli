#!/usr/bin/env python3
"""Settles the goldens of a formatter corpus set in place.

Usage: python3 -I settle.py [--work=DIR] [--commit=COMMIT] SET_DIR

Formats every input `SET_DIR/<case>.in` with the buildtools oracle at every
synced commit and rewrites its goldens and manifest (see sets.py), keeping seeds
and mutation kinds. One commit at least must parse every input. With
`--commit`, only that commit's column is settled (added if missing), which is
how crates/starlark-cst/tools/sync.py settles every set at a newly synced
commit; it cannot be the default commit, whose outputs the other columns'
`golden` cells share.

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
    parser.add_argument("--commit")
    parser.add_argument("set_dir")
    args = parser.parse_args()
    set_dir = os.path.abspath(args.set_dir)

    if args.commit:
        n = sets.settle_column(set_dir, args.commit[:12], args.work)
        print("settled %d cases in %s at %s" % (n, set_dir, args.commit[:12]))
        return

    old, header = {}, ""
    if os.path.exists(os.path.join(set_dir, "manifest.tsv")):
        old = {r["case"]: r for r in sets.read_manifest(set_dir)[1]}
        header = sets.header_comments(set_dir)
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
    settled = sets.settle_all(args.work, cases)
    rows = []
    for name, path in cases:
        results = {c: settled[c][name] for c in sets.COMMITS}
        if not sets.parses_somewhere(results):
            raise SystemExit("settle.py: %s does not parse" % path)
        with open(path, "rb") as f:
            data = f.read()
        row = sets.store_case(set_dir, name, data, results)
        prev = old.get(name)
        row.update(seed=prev["seed"] if prev else "-", kinds=prev["kinds"] if prev else "-")
        rows.append(row)
    sets.write_manifest(set_dir, sets.COMMITS, rows, header)
    print("settled %d cases in %s" % (len(cases), set_dir))


if __name__ == "__main__":
    main()
