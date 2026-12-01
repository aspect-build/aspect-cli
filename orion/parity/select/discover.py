#!/usr/bin/env python3
"""Find tier-2 candidate repos with GitHub code search.

Runs each query in QUERIES through the REST code search API (read-only), paced
to stay under its limit of about 10 requests a minute and backing off on 403
and 429. Writes every hit as {query, repo, path} to the output file, deduplicated
and sorted, so a person or agent can curate candidates.json from it.

Hits are leads only: verify.py decides what is kept, from each repo's workflow
runs, MODULE.bazel and git tree.

Usage: discover.py OUT.json [--pages N]
"""
import argparse
import json
import subprocess
import sys
import time

QUERIES = [
    '"gazelle -- -mode=diff" path:.github/workflows',
    '"gazelle -- --mode=diff" path:.github/workflows',
    '"gazelle -- -mode diff" path:.github/workflows',
    '"gazelle -- --mode diff" path:.github/workflows',
    '"-mode=diff" gazelle path:.github',
    '"--mode=diff" gazelle path:.github',
    '"-mode=diff" gazelle language:Shell',
    '"--mode=diff" gazelle language:Shell',
    '"//:gazelle" "git diff --exit-code" path:.github/workflows',
    '"gazelle" "git diff --exit-code" path:.github/workflows',
    '"gazelle" "git diff --quiet" path:.github/workflows',
    '"gazelle" "git status --porcelain" path:.github/workflows',
    '"aspect configure" path:.github/workflows',
    '"gazelle_test(" language:Starlark',
    '"gazelle_cc" filename:MODULE.bazel',
    '"bazel_skylib_gazelle_plugin" filename:MODULE.bazel',
    '"rules_python_gazelle_plugin" filename:MODULE.bazel',
    '"aspect_gazelle_prebuilt" filename:MODULE.bazel',
    '"aspect_gazelle_js" filename:MODULE.bazel',
    '"aspect_gazelle_kotlin" filename:MODULE.bazel',
    '"aspect_rules_js" "gazelle" filename:MODULE.bazel',
    '"aspect configure"',
    '"aspect gazelle" path:.github/workflows',
    '"gazelle.check" path:.github/workflows',
    '"gazelle_check" path:.github/workflows',
    '"mode = \\"diff\\"" gazelle language:Starlark',
    '"language/bazel/visibility" language:Starlark',
    '"@gazelle_cc//language/cc"',
    '"//gazelle/bzl" bazel_skylib_gazelle_plugin',
    '"gazelle_python_manifest" "update" path:.github/workflows',
    '"id: gazelle" path:.pre-commit-config.yaml',
    '"bazel run //:gazelle" path:.github/workflows',
    '"bazel run gazelle" path:.github/workflows',
    '"run //:gazelle" "diff" path:Makefile',
]

PACE_SECONDS = 7


def search(query, page):
    """Return (status, items) for one page of a code search, retrying on rate limits."""
    for attempt in range(6):
        proc = subprocess.run(
            ["gh", "api", "-X", "GET", "search/code", "-f", f"q={query}",
             "-f", "per_page=100", "-f", f"page={page}"],
            capture_output=True, text=True, timeout=60)
        if proc.returncode == 0:
            return json.loads(proc.stdout).get("items", [])
        if "HTTP 403" in proc.stderr or "HTTP 429" in proc.stderr:
            wait = 60 * (attempt + 1)
            print(f"rate limited; sleeping {wait}s", file=sys.stderr)
            time.sleep(wait)
            continue
        print(f"query failed: {query}: {proc.stderr.strip()}", file=sys.stderr)
        return []
    return []


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("--pages", type=int, default=2)
    ap.add_argument("--match", default="", help="run only queries containing this text")
    args = ap.parse_args()
    hits = set()
    for q in [q for q in QUERIES if args.match in q]:
        for page in range(1, args.pages + 1):
            items = search(q, page)
            time.sleep(PACE_SECONDS)
            for it in items:
                hits.add((q, it["repository"]["full_name"], it["path"]))
            print(f"{len(items):4d} {q} (page {page})", file=sys.stderr)
            if len(items) < 100:
                break
    rows = [{"query": q, "repo": r, "path": p} for q, r, p in sorted(hits)]
    with open(args.out, "w") as f:
        json.dump(rows, f, indent=2)
        f.write("\n")
    print(f"{len(rows)} hits, {len({r['repo'] for r in rows})} repos", file=sys.stderr)


if __name__ == "__main__":
    main()
