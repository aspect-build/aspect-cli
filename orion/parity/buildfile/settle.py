#!/usr/bin/env python3
"""Settles the goldens of a formatter corpus set in place.

Usage: python3 -I settle.py [--work=DIR] SET_DIR

Formats every input `SET_DIR/<case>.in` with the buildtools oracle at the synced
release and rewrites its goldens and manifest (see sets.py), keeping seeds and
mutation kinds. An input the oracle does not parse becomes an `error` case.

The corpus and mutants sets are generated whole by import.py, mutate.py and
minimise.py (see full.sh); this script settles hand-written sets such as
`regressions/`, whose inputs are minimised reproductions of fixed port bugs, and
every set when crates/starlark-cst/tools/sync.py syncs a new release.
"""

import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sets  # noqa: E402


def settle_set(set_dir, work=sets.DEFAULT_WORK):
    """Settles every case of `set_dir` at the synced release; returns the number
    of cases."""
    old, header = {}, ""
    if os.path.exists(os.path.join(set_dir, "manifest.tsv")):
        old = {r["case"]: r for r in sets.read_manifest(set_dir)}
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
    settled = sets.settle(sets.build_buildfmt(work), cases)
    rows = []
    for name, path in cases:
        with open(path, "rb") as f:
            data = f.read()
        row = sets.store_case(set_dir, name, data, settled[name])
        prev = old.get(name)
        row.update(seed=prev["seed"] if prev else "-", kinds=prev["kinds"] if prev else "-")
        rows.append(row)
    sets.write_manifest(set_dir, rows, header)
    return len(rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--work", default=sets.DEFAULT_WORK)
    parser.add_argument("set_dir")
    args = parser.parse_args()
    set_dir = os.path.abspath(args.set_dir)
    n = settle_set(set_dir, args.work)
    print("settled %d cases in %s at %s" % (n, set_dir, sets.commit()))


if __name__ == "__main__":
    main()
