#!/usr/bin/env python3
"""Settles the goldens of a formatter corpus set in place.

Usage: python3 -I settle.py [--work=DIR] SET_DIR

Formats every input `SET_DIR/<case>.in` with the buildtools oracle at both
commits and rewrites its goldens and manifest rows (see sets.py): a row for the
default commit, and one for eaa4d125b423 where its result differs; each `golden`
with its golden file when the output differs from the input, `unchanged` with
none otherwise, or `error` when the commit does not parse the input. Seeds and
mutation kinds are kept. One commit at least must parse every input.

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
    settled = sets.settle_all(args.work, cases)
    rows = []
    for name, path in cases:
        outs = sets.outcomes({c: settled[c][name] for c in sets.COMMITS})
        if outs is None:
            raise SystemExit("settle.py: %s does not parse" % path)
        with open(path, "rb") as f:
            data = f.read()
        prev = old.get(name, [])
        seed, kinds = (prev[0]["seed"], prev[0]["kinds"]) if prev else ("-", "-")
        for row in sets.store_case(set_dir, name, data, outs):
            row.update(seed=seed, kinds=kinds)
            rows.append(row)
    sets.write_manifest(set_dir, rows)
    print("settled %d cases in %s" % (len(cases), set_dir))


if __name__ == "__main__":
    main()
