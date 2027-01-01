"""Shared helpers of the formatter parity sets in this directory: fetching pinned
sources, building and running the buildtools oracle, and reading and writing set
manifests.

The buildtools release is the one synced in `crates/starlark-cst/tools/buildtools.json`
(see `crates/starlark-cst/tools/sync.py`), named by the first 12 hex digits of its
commit.

A set is a directory of cases. Case `<name>` is the input `<name>.in`; the file
name in `<name>` picks the parser, as `build.Parse` picks it. Its `manifest.tsv`
starts with a header naming the columns,

    # case  seed  kinds  <commit>

then has one row per case, whose last cell is the outcome at `<commit>`:

- `unchanged` when `build.Format` leaves the input as it is;
- `error` when buildtools does not parse it;
- `golden` when the output is `<name>.golden`.

`seed` and `kinds` are the mutator's per-case seed and its comma-separated
mutation kinds, or `-` for a case that is not a mutant. The corpus test fails a
set settled at another commit than the synced one.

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


def synced():
    """The ledger's synced release."""
    with open(LEDGER) as f:
        return json.load(f)["synced"]


def commit():
    """The first 12 hex digits of the synced commit."""
    return synced()["commit"][:12]


def golden_path(set_dir, name):
    return os.path.join(set_dir, name + ".golden")


def build_buildfmt(work):
    """Builds the oracle into `work`/bin and returns its path."""
    out = os.path.join(work, "bin", "buildfmt")
    os.makedirs(os.path.dirname(out), exist_ok=True)
    subprocess.run(["go", "build", "-o", out, "."], cwd=BUILDFMT_SRC, check=True)
    return out


def buildtools_dir():
    """The module cache directory of the buildtools source the oracle links."""
    return subprocess.run(
        ["go", "list", "-m", "-f", "{{.Dir}}", synced()["module"]],
        cwd=BUILDFMT_SRC, check=True, capture_output=True, text=True,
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
    """Returns the rows of `set_dir`/manifest.tsv, as dicts with `case`, `seed`,
    `kinds` and `cell`."""
    rows = []
    with open(os.path.join(set_dir, "manifest.tsv")) as f:
        header = f.readline().rstrip("\n").split("\t")
        if header[:3] != ["# case", "seed", "kinds"] or len(header) != 4:
            raise RuntimeError("%s: manifest.tsv has no column header" % set_dir)
        for line in f:
            if line.startswith("#") or not line.strip():
                continue
            fields = line.rstrip("\n").split("\t")
            rows.append({"case": fields[0], "seed": fields[1], "kinds": fields[2], "cell": fields[3]})
    return rows


def write_manifest(set_dir, rows, header=""):
    """Writes the manifest of `rows` (see `read_manifest`), settled at the synced
    commit; `header` holds extra comment lines."""
    rows = sorted(rows, key=lambda r: r["case"])
    with open(os.path.join(set_dir, "manifest.tsv"), "w") as f:
        f.write("\t".join(["# case", "seed", "kinds", commit()]) + "\n")
        f.write("# See orion/parity/buildfile/sets.py for the format.\n" + header)
        for r in rows:
            f.write("\t".join([r["case"], r["seed"], r["kinds"], r["cell"]]) + "\n")


def header_comments(set_dir):
    """The comment lines of a manifest after its column header and format note."""
    with open(os.path.join(set_dir, "manifest.tsv")) as f:
        lines = [l for l in f if l.startswith("#")][2:]
    return "".join(lines)


def store_case(set_dir, name, data, out):
    """Writes input `data` of case `name` and its golden file, given its output
    `out` (None for a syntax error), and returns its manifest row (without seed
    and kinds)."""
    path = os.path.join(set_dir, name + ".in")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)
    if out is None:
        cell = "error"
    elif out == data:
        cell = "unchanged"
    else:
        cell = "golden"
        with open(golden_path(set_dir, name), "wb") as f:
            f.write(out)
    return {"case": name, "cell": cell}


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
