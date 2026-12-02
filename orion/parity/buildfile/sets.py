"""Shared helpers of the formatter parity sets in this directory: fetching pinned
sources, building and running the buildtools oracle, and reading and writing set
manifests.

A set is a directory of cases. Case `<name>` is the input `<name>.in`; the file
name in `<name>` picks the parser, as `build.Parse` of each commit picks it. Its
`manifest.tsv` has rows of the form

    case  expect  buildtools  seed  kinds

- `expect` is `golden` when `build.Format` changes the input, whose output is then
  `<name>.golden` (default commit) or `<name>.<commit>.golden` (other commits,
  12-digit commit), `unchanged` when it leaves the input as it is, in which case
  no golden is stored, or `error` when the input does not parse.
- `buildtools` is the module version of the buildtools commit that settled it.
- `seed` and `kinds` are the mutator's per-case seed and its comma-separated
  mutation kinds, or `-` for a case that is not a mutant.

Every case has a row for the default commit and is settled at both commits; it
has a row for eaa4d125b423 only where that commit's result differs from the
default commit's (see `outcomes`), so a case without one formats the same at
both. At least one commit parses every case.

Every script here runs under `python3 -I`, which keeps this directory off
`sys.path`; they add it themselves to import this module. Only these scripts run
Go: the cargo test in crates/bazel-starlark reads the committed files.
"""

import os
import re
import shutil
import subprocess
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
BUILDFMT_SRC = os.path.join(HERE, "..", "reference", "buildfmt")
DEFAULT_WORK = os.path.join(REPO_ROOT, "target", "orion-parity", "buildfile")

DEFAULT_COMMIT = "2eb4fccefb52"
EAA4_COMMIT = "eaa4d125b423"
COMMITS = (DEFAULT_COMMIT, EAA4_COMMIT)

MANIFEST_HEADER = (
    "# case\texpect\tbuildtools\tseed\tkinds\n"
    "# See orion/parity/buildfile/sets.py for the format.\n"
)


def modfile(commit):
    return "go.mod" if commit == DEFAULT_COMMIT else "go.%s.mod" % commit


def buildtools_version(commit):
    """The buildtools module version that `commit`'s module file requires."""
    with open(os.path.join(BUILDFMT_SRC, modfile(commit))) as f:
        for line in f:
            parts = line.split()
            if parts[:2] == ["require", "github.com/bazelbuild/buildtools"]:
                return parts[2]
    raise RuntimeError("no buildtools requirement in %s" % modfile(commit))


def commit_of_version(version):
    for c in COMMITS:
        if version.endswith("-" + c):
            return c
    raise RuntimeError("unknown buildtools version %s" % version)


def golden_path(set_dir, name, commit):
    if commit == DEFAULT_COMMIT:
        return os.path.join(set_dir, name + ".golden")
    return os.path.join(set_dir, "%s.%s.golden" % (name, commit))


def build_buildfmt(work, commit):
    """Builds the oracle for `commit` into `work`/bin and returns its path."""
    out = os.path.join(work, "bin", "buildfmt-" + commit)
    os.makedirs(os.path.dirname(out), exist_ok=True)
    subprocess.run(
        ["go", "build", "-modfile=" + modfile(commit), "-o", out, "."],
        cwd=BUILDFMT_SRC,
        check=True,
    )
    return out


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
    """Returns the rows of `set_dir`/manifest.tsv as dicts."""
    rows = []
    with open(os.path.join(set_dir, "manifest.tsv")) as f:
        for line in f:
            if line.startswith("#") or not line.strip():
                continue
            case, expect, version, seed, kinds = line.rstrip("\n").split("\t")
            rows.append(
                {"case": case, "expect": expect, "buildtools": version, "seed": seed, "kinds": kinds}
            )
    return rows


def write_manifest(set_dir, rows, header=""):
    rows = sorted(rows, key=lambda r: (r["case"], r["buildtools"]))
    with open(os.path.join(set_dir, "manifest.tsv"), "w") as f:
        f.write(MANIFEST_HEADER + header)
        for r in rows:
            f.write("\t".join([r["case"], r["expect"], r["buildtools"], r["seed"], r["kinds"]]) + "\n")


def outcomes(results):
    """The results of a case to store, given commit -> output bytes (None for a
    syntax error) at every commit: the default commit's, and another commit's
    where it differs. None if no commit parses the case."""
    if all(results[c] is None for c in COMMITS):
        return None
    out = {DEFAULT_COMMIT: results[DEFAULT_COMMIT]}
    for c in COMMITS:
        if results[c] != results[DEFAULT_COMMIT]:
            out[c] = results[c]
    return out


def store_case(set_dir, name, data, settled):
    """Writes input `data` of case `name` and its goldens, given commit -> output
    (None for a syntax error, see `outcomes`), and returns its manifest rows
    (without seed and kinds)."""
    path = os.path.join(set_dir, name + ".in")
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)
    rows = []
    for commit, out in sorted(settled.items()):
        if out is None:
            expect = "error"
        elif out == data:
            expect = "unchanged"
        else:
            expect = "golden"
            with open(golden_path(set_dir, name, commit), "wb") as f:
                f.write(out)
        rows.append({"case": name, "expect": expect, "buildtools": buildtools_version(commit)})
    return rows


def settle_all(work, cases):
    """Settles (name, input path) cases at every commit: commit -> name -> output
    bytes, or None for an input that does not parse."""
    return {c: settle(build_buildfmt(work, c), cases) for c in COMMITS}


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
