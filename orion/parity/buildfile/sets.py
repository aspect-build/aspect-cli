"""Shared helpers of the formatter parity sets in this directory: fetching pinned
sources, building and running the buildtools oracle, and reading and writing set
manifests.

The buildtools commits are those synced in `crates/starlark-cst/tools/buildtools.json`
(see `crates/starlark-cst/tools/sync.py`), named by their first 12 hex digits;
the oldest is the default commit.

A set is a directory of cases. Case `<name>` is the input `<name>.in`; the file
name in `<name>` picks the parser, as `build.Parse` of each commit picks it. Its
`manifest.tsv` starts with a header naming the columns,

    # case  seed  kinds  <commit>...

then has one row per case, with one cell per commit:

- `unchanged` when `build.Format` leaves the input as it is;
- `error` when the commit does not parse it;
- `golden` when the output is `<name>.golden`, the default commit's output;
- `golden:<commit>` when the output is `<name>.<commit>.golden`, which differs
  from the default commit's; `<commit>` is the column's own commit, or the
  earliest other commit with the same output, whose golden file it shares.

`seed` and `kinds` are the mutator's per-case seed and its comma-separated
mutation kinds, or `-` for a case that is not a mutant. At least one commit
parses every case. A commit without a column has not been settled on the set.

Every script here runs under `python3 -I`, which keeps this directory off
`sys.path`; they add it themselves to import this module. Only these scripts run
Go: the cargo test in crates/bazel-starlark reads the committed files.
"""

import json
import os
import re
import shutil
import subprocess
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
BUILDFMT_SRC = os.path.join(HERE, "..", "reference", "buildfmt")
DEFAULT_WORK = os.path.join(REPO_ROOT, "target", "orion-parity", "buildfile")
LEDGER = os.path.join(REPO_ROOT, "crates", "starlark-cst", "tools", "buildtools.json")

# The module path the oracle's sources import buildtools by.
SOURCE_MODULE = "github.com/bazelbuild/buildtools"

SYNCED = []
COMMITS = ()
DEFAULT_COMMIT = ""


def reload_ledger_commits(ledger=None):
    """Reads the synced commits from the ledger (or `ledger`, a loaded one)."""
    global SYNCED, COMMITS, DEFAULT_COMMIT
    if ledger is None:
        with open(LEDGER) as f:
            ledger = json.load(f)
    SYNCED = ledger["synced"]
    COMMITS = tuple(s["commit"][:12] for s in SYNCED)
    DEFAULT_COMMIT = COMMITS[0]


reload_ledger_commits()


def synced(commit):
    for s in SYNCED:
        if s["commit"].startswith(commit):
            return s
    raise RuntimeError("buildtools %s is not synced" % commit)


def modfile(commit):
    return "go.mod" if commit == DEFAULT_COMMIT else "go.%s.mod" % commit


def golden_path(set_dir, name, cell):
    """The golden file of a `golden` or `golden:<commit>` cell."""
    if cell == "golden":
        return os.path.join(set_dir, name + ".golden")
    return os.path.join(set_dir, "%s.%s.golden" % (name, cell.split(":", 1)[1]))


def copy_sources(dest, module):
    """Copies the oracle's Go sources to `dest`, importing buildtools as
    `module`."""
    for n in os.listdir(BUILDFMT_SRC):
        if n.endswith(".go"):
            with open(os.path.join(BUILDFMT_SRC, n)) as f:
                text = f.read()
            with open(os.path.join(dest, n), "w") as f:
                f.write(text.replace('"%s/' % SOURCE_MODULE, '"%s/' % module))


def _build_dir(work, commit):
    """The directory the oracle for `commit` builds in: its sources, and its
    module file as go.mod."""
    d = os.path.join(work, "buildfmt-src-" + commit)
    if os.path.isdir(d):
        shutil.rmtree(d)
    os.makedirs(d)
    copy_sources(d, synced(commit)["module"])
    base = modfile(commit)[: -len(".mod")]
    shutil.copyfile(os.path.join(BUILDFMT_SRC, base + ".mod"), os.path.join(d, "go.mod"))
    shutil.copyfile(os.path.join(BUILDFMT_SRC, base + ".sum"), os.path.join(d, "go.sum"))
    return d


def build_buildfmt(work, commit):
    """Builds the oracle for `commit` into `work`/bin and returns its path."""
    out = os.path.join(work, "bin", "buildfmt-" + commit)
    os.makedirs(os.path.dirname(out), exist_ok=True)
    subprocess.run(["go", "build", "-o", out, "."], cwd=_build_dir(work, commit), check=True)
    return out


def buildtools_dir(commit, work=DEFAULT_WORK):
    """The module cache directory of the buildtools source the oracle for
    `commit` links."""
    d = os.path.join(work, "buildfmt-src-" + commit)
    if not os.path.isdir(d):
        d = _build_dir(work, commit)
    return subprocess.run(
        ["go", "list", "-m", "-f", "{{.Dir}}", synced(commit)["module"]],
        cwd=d, check=True, capture_output=True, text=True,
    ).stdout.strip()


def settle(binary, cases):
    """Formats each (name, input path) with `binary` and returns name -> output
    bytes, or None for an input that does not parse."""
    results = {}
    with tempfile.TemporaryDirectory() as tmp:
        batch = []
        for i, (name, path) in enumerate(cases):
            out = os.path.join(tmp, str(i))
            batch.append("%s\t%s\t%s\n" % (name, os.path.abspath(path), out))
        subprocess.run(
            [binary, "-batch"],
            input="".join(batch).encode(),
            stderr=subprocess.DEVNULL,
            check=False,
        )
        for i, (name, _) in enumerate(cases):
            out = os.path.join(tmp, str(i))
            if os.path.exists(out):
                with open(out, "rb") as f:
                    results[name] = f.read()
            else:
                results[name] = None
    return results


def read_manifest(set_dir):
    """Returns the commits of `set_dir`/manifest.tsv's columns and its rows, as
    dicts with `case`, `seed`, `kinds` and `cells` (commit -> cell)."""
    commits, rows = None, []
    with open(os.path.join(set_dir, "manifest.tsv")) as f:
        for line in f:
            fields = line.rstrip("\n").split("\t")
            if commits is None:
                if fields[:3] != ["# case", "seed", "kinds"]:
                    raise RuntimeError("%s: manifest.tsv has no column header" % set_dir)
                commits = fields[3:]
                continue
            if line.startswith("#") or not line.strip():
                continue
            rows.append({"case": fields[0], "seed": fields[1], "kinds": fields[2], "cells": dict(zip(commits, fields[3:]))})
    return commits, rows


def write_manifest(set_dir, commits, rows, header=""):
    """Writes the manifest of `rows` (see `read_manifest`) with a column per
    commit in `commits`; `header` holds extra comment lines."""
    rows = sorted(rows, key=lambda r: r["case"])
    with open(os.path.join(set_dir, "manifest.tsv"), "w") as f:
        f.write("\t".join(["# case", "seed", "kinds"] + list(commits)) + "\n")
        f.write("# See orion/parity/buildfile/sets.py for the format.\n" + header)
        for r in rows:
            f.write("\t".join([r["case"], r["seed"], r["kinds"]] + [r["cells"][c] for c in commits]) + "\n")


def header_comments(set_dir):
    """The comment lines of a manifest after its column header and format note."""
    with open(os.path.join(set_dir, "manifest.tsv")) as f:
        lines = [l for l in f if l.startswith("#")][2:]
    return "".join(lines)


def store_cell(set_dir, name, data, commit, out, earlier):
    """The cell at `commit` of output `out` (None for a syntax error) of the
    input `data` of case `name`, writing its golden file unless it shares one;
    `earlier` maps the cells of the case's other commits, the default first, to
    their outputs."""
    if out is None:
        return "error"
    if out == data:
        return "unchanged"
    for cell, other in earlier:
        if cell.startswith("golden") and other == out:
            return cell
    cell = "golden" if commit == DEFAULT_COMMIT else "golden:" + commit
    with open(golden_path(set_dir, name, cell), "wb") as f:
        f.write(out)
    return cell


def store_case(set_dir, name, data, results):
    """Writes input `data` of case `name` and its golden files, given commit ->
    output (None for a syntax error) at every commit, and returns its manifest
    row (without seed and kinds)."""
    path = os.path.join(set_dir, name + ".in")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)
    cells, earlier = {}, []
    for commit in COMMITS:
        cells[commit] = store_cell(set_dir, name, data, commit, results[commit], earlier)
        earlier.append((cells[commit], results[commit]))
    return {"case": name, "cells": cells}


def parses_somewhere(results):
    return any(results[c] is not None for c in results)


def settle_all(work, cases):
    """Settles (name, input path) cases at every commit: commit -> name -> output
    bytes, or None for an input that does not parse."""
    return {c: settle(build_buildfmt(work, c), cases) for c in COMMITS}


def cell_output(set_dir, name, data, cell):
    """The output a cell records for the input `data` of case `name`."""
    if cell == "error":
        return None
    if cell == "unchanged":
        return data
    with open(golden_path(set_dir, name, cell), "rb") as f:
        return f.read()


def settle_column(set_dir, commit, work=DEFAULT_WORK):
    """Settles every case of `set_dir` at `commit` and writes its manifest
    column (added after the others if new), with its golden files; returns the
    number of cases. Other columns are kept, in ledger order."""
    if commit == DEFAULT_COMMIT:
        raise RuntimeError("settle_column settles a commit other than the default; use settle.py")
    commits, rows = read_manifest(set_dir)
    header = header_comments(set_dir)
    names = [(r["case"], os.path.join(set_dir, r["case"] + ".in")) for r in rows]
    out = settle(build_buildfmt(work, commit), names)
    for r in rows:
        name = r["case"]
        own = "golden:" + commit
        if r["cells"].get(commit) == own:
            os.remove(golden_path(set_dir, name, own))
        with open(os.path.join(set_dir, name + ".in"), "rb") as f:
            data = f.read()
        earlier = [
            (r["cells"][c], cell_output(set_dir, name, data, r["cells"][c]))
            for c in COMMITS
            if c in r["cells"] and c != commit and r["cells"][c] != own
        ]
        r["cells"][commit] = store_cell(set_dir, name, data, commit, out[name], earlier)
    order = [c for c in COMMITS if c in set(commits) | {commit}]
    write_manifest(set_dir, order, rows, header)
    return len(rows)


def reset_dir(path):
    if os.path.isdir(path):
        shutil.rmtree(path)
    os.makedirs(path)


def git(cwd, *args):
    return subprocess.run(
        ["git", *args], cwd=cwd, check=True, capture_output=True, text=True
    ).stdout


def fetch(cache, key, url, commit, paths=None):
    """Checks out `url` at `commit` under `cache` (sparse to `paths` if given),
    reusing an existing checkout of the same commit, and returns its directory."""
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise RuntimeError("%s: commit must be a full SHA, got %r" % (key, commit))
    dest = os.path.join(cache, "%s-%s" % (key, commit[:12]))
    stamp = os.path.join(dest, ".orion-buildfile-paths")
    want = "\n".join(paths or ["/"]) + "\n"
    if os.path.isfile(stamp):
        with open(stamp) as f:
            if f.read() == want:
                return dest
    if os.path.isdir(dest):
        shutil.rmtree(dest)
    os.makedirs(dest)
    git(dest, "init", "-q")
    git(dest, "remote", "add", "origin", url)
    if paths:
        git(dest, "sparse-checkout", "set", "--no-cone", *["/" + p + "/" for p in paths])
    git(dest, "fetch", "-q", "--depth=1", "origin", commit)
    git(dest, "-c", "advice.detachedHead=false", "checkout", "-q", "--detach", "FETCH_HEAD")
    if git(dest, "rev-parse", "HEAD").strip() != commit:
        raise RuntimeError("%s: fetched the wrong commit" % key)
    with open(stamp, "w") as f:
        f.write(want)
    return dest
