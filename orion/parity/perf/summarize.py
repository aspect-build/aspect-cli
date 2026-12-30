#!/usr/bin/env python3
"""Summarizes `orion-parity tier2 bench` runs as Markdown tables.

Usage: python3 -I summarize.py RUNS.jsonl...

Prints, per repository and scenario, each tool's median wall time with its
minimum and maximum, median user and system time, median peak resident set
size, whether every run wrote the expected BUILD files, and the range of the
1-minute load average over the runs; then the reference's median wall time
over each Orion state's: above 1 Orion is faster, below 1 slower. Runs that wrote other BUILD files are
left out of every number and counted in the `identical` column.
"""

import json
import statistics
import sys

STATES = [("reference", "-"), ("orion", "cold"), ("orion", "warm"), ("orion", "rerun")]


def load(paths):
    runs = []
    for path in paths:
        with open(path) as f:
            runs.extend(json.loads(line) for line in f if line.strip())
    return runs


def fmt_s(v):
    return "%.2f" % v


def summarize(runs):
    groups = {}
    order = []
    for r in runs:
        key = (r["repo"], r["scenario"])
        if key not in groups:
            groups[key] = {}
            order.append(key)
        groups[key].setdefault((r["tool"], r["state"]), []).append(r)
    out = []
    out.append("| repository | scenario | tool | n | wall s, median (min-max) | user s | sys s | peak RSS MB | identical | load (1 min) |")
    out.append("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |")
    medians = {}
    for key in order:
        for tool, state in STATES:
            rs = groups[key].get((tool, state))
            if not rs:
                continue
            good = [r for r in rs if r["identical"]]
            loads = [float(r["load"].split()[0]) for r in rs if r["load"]]
            name = tool if state == "-" else "%s %s" % (tool, state)
            if not good:
                out.append("| %s | %s | %s | 0 | | | | | 0/%d | |" % (key[0], key[1], name, len(rs)))
                continue
            wall = [r["wall_s"] for r in good]
            med = statistics.median(wall)
            medians[(key, tool, state)] = med

            def median_of(field, scale=1.0):
                vals = [r[field] for r in good if r.get(field) is not None]
                return statistics.median(vals) / scale if vals else None

            user = median_of("user_s")
            sys_s = median_of("sys_s")
            rss = median_of("max_rss_bytes", 1e6)
            out.append(
                "| %s | %s | %s | %d | %s (%s-%s) | %s | %s | %s | %d/%d | %s |"
                % (
                    key[0],
                    key[1],
                    name,
                    len(good),
                    fmt_s(med),
                    fmt_s(min(wall)),
                    fmt_s(max(wall)),
                    fmt_s(user) if user is not None else "",
                    fmt_s(sys_s) if sys_s is not None else "",
                    "%.0f" % rss if rss is not None else "",
                    len(good),
                    len(rs),
                    "%.1f-%.1f" % (min(loads), max(loads)) if loads else "",
                )
            )
    out.append("")
    out.append("| repository | scenario | reference s | orion cold s | orion warm s | orion rerun s | ref/orion cold | ref/orion warm | ref/orion rerun |")
    out.append("| --- | --- | --- | --- | --- | --- | --- | --- | --- |")
    for key in order:
        ref = medians.get((key, "reference", "-"))
        cells = []
        ratios = []
        for state in ("cold", "warm", "rerun"):
            m = medians.get((key, "orion", state))
            cells.append(fmt_s(m) if m is not None else "")
            ratios.append("%.2fx" % (ref / m) if ref and m else "")
        out.append(
            "| %s | %s | %s | %s | %s |"
            % (key[0], key[1], fmt_s(ref) if ref else "", " | ".join(cells), " | ".join(ratios))
        )
    return "\n".join(out)


def main(argv):
    if len(argv) < 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    print(summarize(load(argv[1:])))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
