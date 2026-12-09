#!/usr/bin/env python3
"""Imports the tier-1 parity fixtures from the reference generators' own test suites.

Run from anywhere with `python3 -I orion/parity/import/import.py`. It reads
`sources.json` next to this script, takes each repository's URL and commit from
the reference toolchain's `orion/parity/reference/versions.json` (the version the
reference binary is built from), fetches each pinned repository into a cache
(a shallow, sparse checkout of the exact commit), converts every case into
`orion/parity/fixtures/<suite>/<dest>/<case>/`, and rewrites the corpus entries
of those suites in `orion/parity/corpus.json`, `orion/parity/fixtures/NOTICE` and
the copied upstream licenses. The output depends only on `sources.json`,
`versions.json` and the pinned commits: a re-run with the same inputs writes the
same bytes.

The importer owns exactly the suites `sources.json` lists (`owned_suites`): it
replaces their fixture directories and corpus entries and leaves every other
fixture directory and corpus entry as it is. Within those suites, the files
`rewrites.json` lists are hand-written, not imported: the extensions of
aspect-gazelle's orion and runner suites, rewritten to Orion's AXL extension API
(see `load_rewrites`). An import keeps them as they are, leaves out the upstream
files they stand in for, and fails when one of those upstream files changed since
the rewrite, so the rewrite is redone rather than silently kept. A case a source
lists as `settled` keeps the expected output in its fixture, which
`orion-parity settle` wrote with the pinned reference, in place of the upstream
one (see `keep_settled`). The hand-authored suite
`orion-regressions` is not listed, so it is never rewritten; its expected output
comes from `orion-parity settle`, which runs the pinned reference.

The fixture format is the one `crates/orion-parity` loads (see its crate docs):

- `<path>.in` is the input file `<path>`, `<path>.out` the expected file `<path>`;
  every other file is an input that must be unchanged afterwards.
- A file named `.test-<name>` is the file `.<name>`, so a `.gitignore` under test
  does not apply to the repository holding the fixture.
- `arguments.txt`, `expectedStdout.txt`, `expectedStderr.txt` and
  `expectedExitCode.txt` at the case root hold the run's arguments and expected
  output; they are not part of the tree.

Converters:

- `generation_test`: Gazelle's `gazelle_generation_test` layout, which maps
  `<path>.in` to `<path minus .in>.bazel`. The converter renames `X.in` to
  `X.bazel.in` (and `.out` likewise) so the generic suffix rule gives the same
  file. `dot_test_rename` allows the `.test-` files of aspect-gazelle's test
  macro, which the fixture keeps under that name.
- `suffix_strip`: rules_python's, bazel-skylib's and rules_buf's runners, which
  already map `<path>.in` to `<path>`. Files are copied verbatim; `arguments.txt`
  is written from the runner's fixed arguments and the expected files from
  `test.yaml`. With `add_workspace`, a case without a `WORKSPACE` file gets an
  empty one, as rules_buf's runner adds it.
- `generate_rules`: Gazelle's `TestGenerateRules` over `language/<lang>/testdata`.
  Each top-level directory becomes one case whose tree is that directory under its
  own name, so relative paths match the reference walk; `BUILD.want` files stay in
  the tree, as the reference sees them, and name the expected rendering.

Bazel globs stop at package boundaries, so a directory holding a `BUILD` or
`BUILD.bazel` file is left out of a case, as the reference test's data is.
Symlinks are copied as the files they point to, as runfiles present them.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

PARITY_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REPO_ROOT = os.path.dirname(os.path.dirname(PARITY_DIR))
SOURCES = os.path.join(PARITY_DIR, "import", "sources.json")
REWRITES = os.path.join(PARITY_DIR, "import", "rewrites.json")
VERSIONS = os.path.join(PARITY_DIR, "reference", "versions.json")
FIXTURES = os.path.join(PARITY_DIR, "fixtures")
CORPUS = os.path.join(PARITY_DIR, "corpus.json")

CONFIG_FILES = (
    "arguments.txt",
    "expectedStdout.txt",
    "expectedStderr.txt",
    "expectedExitCode.txt",
)
PACKAGE_FILES = ("BUILD", "BUILD.bazel")
MARKERS = ("WORKSPACE", "MODULE.bazel")


class SourceError(Exception):
    """A source that does not match what its converter expects."""


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument(
        "--cache",
        default=os.environ.get("ORION_PARITY_CACHE")
        or os.path.join(REPO_ROOT, "target", "orion-parity", "sources"),
        help="directory holding the pinned checkouts",
    )
    parser.add_argument(
        "--offline",
        action="store_true",
        help="use only checkouts already in the cache",
    )
    args = parser.parse_args()

    with open(SOURCES) as f:
        manifest = json.load(f)
    with open(VERSIONS) as f:
        resolve_pins(manifest, json.load(f))

    checkouts = fetch_all(manifest, args.cache, args.offline)

    owned = owned_suites(manifest)
    rewrites = load_rewrites(REWRITES)
    kept = keep_rewritten(rewrites, FIXTURES)
    settled = keep_settled(manifest, FIXTURES)
    if os.path.isdir(FIXTURES):
        for name in os.listdir(FIXTURES):
            path = os.path.join(FIXTURES, name)
            if os.path.isdir(path) and (name in owned or name == "licenses"):
                shutil.rmtree(path)
    os.makedirs(FIXTURES, exist_ok=True)

    entries = []
    report = []
    for source in manifest["sources"]:
        root = os.path.join(checkouts[source["repo"]], source["subpath"])
        cases, skipped = convert(source, root, rewrites, kept, settled)
        for case in cases:
            entries.append(case)
        report.append((source, len(cases), skipped))

    unused = sorted(set(rewrites) - {c["source"]["fixture"].split("/", 1)[1] for c in entries})
    if unused:
        raise SourceError("%s: rewrites of cases the import does not have: %s" % (REWRITES, unused))

    write_licenses(manifest, checkouts)
    write_notice(manifest, report, rewrites)
    write_corpus(entries, owned)

    for source, count, skipped in report:
        where = source["suite"] + ("/" + source["dest"] if source["dest"] else "")
        print("%-40s %4d cases, %d skipped" % (where, count, len(skipped)))
    print("total %d cases" % len(entries))


def resolve_pins(manifest, versions):
    """Sets each repo's `url`, `commit` and `version` from the reference toolchain's
    versions.json, so expected outputs come from the version the reference binary
    is built from.

    A repo's `pin` names either a reference (a key of `references` with its own
    `source` and `commit`) or a component of one (by `name`). A pin that matches
    nothing, or more than one entry, is an error. A repo without a `pin` names
    its own `url`, `commit` and `version`: a generator no reference binary
    builds in at the version Orion ports, whose cases keep their upstream
    expected output.
    """
    entries = {}
    for key, ref in versions["references"].items():
        if "commit" in ref:
            entries.setdefault(key, []).append(ref)
        for component in ref.get("components", []):
            entries.setdefault(component["name"], []).append(component)
    for key, repo in sorted(manifest["repos"].items()):
        if "pin" not in repo:
            missing = [k for k in ("url", "commit", "version") if k not in repo]
            if missing:
                raise SourceError("%s: no pin, and no %s" % (key, ", ".join(missing)))
            continue
        found = entries.get(repo["pin"], [])
        if len(found) != 1:
            raise SourceError(
                "%s: pin %r matches %d entries in %s" % (key, repo["pin"], len(found), VERSIONS)
            )
        entry = found[0]
        repo["url"] = entry["source"]
        repo["commit"] = entry["commit"]
        repo["version"] = entry["version"]


def fetch_all(manifest, cache, offline):
    """Returns repo key -> checkout directory, fetching each pinned commit once.

    A checkout is sparse: only the subpaths the sources use and the license file.
    """
    paths = {}
    for source in manifest["sources"]:
        paths.setdefault(source["repo"], set()).add(source["subpath"])
    checkouts = {}
    for key, repo in sorted(manifest["repos"].items()):
        wanted = sorted(paths.get(key, set()) | {repo["license_file"]})
        checkouts[key] = fetch(key, repo, wanted, cache, offline)
    return checkouts


def fetch(key, repo, paths, cache, offline):
    """Checks out `repo` at its pinned commit under `cache`, reusing a checkout of
    the same commit and paths, and returns its directory."""
    commit = repo["commit"]
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise SourceError("%s: commit must be a full SHA, got %r" % (key, commit))
    dest = os.path.join(cache, "%s-%s" % (key, commit[:12]))
    stamp = os.path.join(dest, ".orion-parity-paths")
    want_stamp = "\n".join(paths) + "\n"
    if os.path.isfile(stamp):
        with open(stamp) as f:
            if f.read() == want_stamp and head(dest) == commit:
                return dest
    if offline:
        raise SourceError("%s: no cached checkout at %s" % (key, dest))
    if os.path.isdir(dest):
        shutil.rmtree(dest)
    os.makedirs(dest)
    git(dest, "init", "-q")
    git(dest, "remote", "add", "origin", repo["url"])
    git(dest, "sparse-checkout", "set", "--no-cone", *["/" + p for p in paths])
    git(dest, "fetch", "-q", "--depth=1", "--filter=blob:none", "origin", commit)
    git(dest, "-c", "advice.detachedHead=false", "checkout", "-q", "--detach", "FETCH_HEAD")
    if head(dest) != commit:
        raise SourceError("%s: fetched %s, wanted %s" % (key, head(dest), commit))
    with open(stamp, "w") as f:
        f.write(want_stamp)
    return dest


def head(dest):
    try:
        return git(dest, "rev-parse", "HEAD").strip()
    except subprocess.CalledProcessError:
        return None


def git(cwd, *args):
    return subprocess.run(
        ["git", *args], cwd=cwd, check=True, capture_output=True, text=True
    ).stdout


def convert(source, root, rewrites=None, kept=None, settled=None):
    """Converts one source; returns (corpus entries, [(case, reason)] skipped).

    `rewrites` and `kept` are `load_rewrites` and `keep_rewritten`: a case with
    hand-written files gets them in place of the upstream files they stand in for.
    `settled` is `keep_settled`: a settled case gets its settled expected output in
    place of the upstream one.
    """
    if not os.path.isdir(root):
        raise SourceError("%s: %s is not a directory" % (source["suite"], root))
    kind = source["converter"]
    if kind == "generation_test":
        case_dirs = discover_markers(root, source["discover"])
    elif kind in ("suffix_strip", "generate_rules"):
        case_dirs = sorted(
            name
            for name in os.listdir(root)
            if os.path.isdir(os.path.join(root, name))
            and not is_package(os.path.join(root, name))
        )
    else:
        raise SourceError("unknown converter %r" % kind)

    exclude = source.get("exclude", {})
    skew = source.get("reference_skew", {})
    retired = source.get("retired", {})
    settles = source.get("settled", {})
    stderr_skew = source.get("stderr_skew", {})
    named = set(exclude) | set(skew) | set(retired) | set(settles) | set(stderr_skew)
    unknown = sorted(named - set(case_dirs))
    if unknown:
        raise SourceError("%s: excluded, skewed, retired or settled cases not found: %s" % (source["suite"], unknown))
    both = sorted(set(skew) & set(settles))
    if both:
        raise SourceError("%s: cases both skewed and settled: %s" % (source["suite"], both))

    entries = []
    skipped = []
    for case in case_dirs:
        if case in exclude:
            skipped.append((case, exclude[case]))
            continue
        case_root = os.path.join(root, case)
        rel = "/".join(p for p in (source["suite"], source["dest"], case) if p)
        out = os.path.join(FIXTURES, *rel.split("/"))
        if kind == "generation_test":
            files, config = generation_test_files(source, case_root)
        elif kind == "suffix_strip":
            files, config = suffix_strip_files(source, case_root)
        else:
            files, config = generate_rules_files(source, case, case_root)
        if rewrites and rel in rewrites:
            files = apply_rewrite(rel, rewrites[rel], files, kept)
        if case in settles:
            files, config = apply_settled(files, config, (settled or {})[rel])
        for path, data in sorted(files.items()):
            write(os.path.join(out, *path.split("/")), data)
        for name in CONFIG_FILES:
            if name in config:
                write(os.path.join(out, name), config[name])
        entries.append(corpus_entry(source, case, rel, config, set(case_dirs)))
    return entries, skipped


def discover_markers(root, mode):
    """Case directories as the reference BUILD file's glob finds them.

    `top_markers` is `glob(["*/WORKSPACE"])`; `recursive_markers` is
    `glob(["**/WORKSPACE", "**/MODULE.bazel"])`. Both stop at subpackages.
    """
    found = set()
    if mode == "top_markers":
        for name in sorted(os.listdir(root)):
            d = os.path.join(root, name)
            if os.path.isdir(d) and not is_package(d) and os.path.isfile(os.path.join(d, "WORKSPACE")):
                found.add(name)
    elif mode == "recursive_markers":
        for rel, files in walk(root):
            if rel and any(m in files for m in MARKERS):
                found.add(rel)
    else:
        raise SourceError("unknown discover mode %r" % mode)
    return sorted(found)


def walk(root):
    """Yields (relative dir, {file name: absolute path}) in sorted order, stopping at
    subpackages below `root` and following symlinks to files."""
    stack = [""]
    while stack:
        rel = stack.pop()
        d = os.path.join(root, rel) if rel else root
        files = {}
        subdirs = []
        for name in sorted(os.listdir(d)):
            p = os.path.join(d, name)
            if os.path.isdir(p):
                if not is_package(p):
                    subdirs.append(rel + "/" + name if rel else name)
            elif os.path.isfile(p):
                files[name] = p
            else:
                raise SourceError("dangling symlink or special file: %s" % p)
        yield rel, files
        stack.extend(reversed(subdirs))


def is_package(d):
    return any(os.path.isfile(os.path.join(d, n)) for n in PACKAGE_FILES)


def case_files(case_root):
    """All files of a case as {relative path: bytes}."""
    out = {}
    for rel, files in walk(case_root):
        for name, path in files.items():
            with open(path, "rb") as f:
                out[rel + "/" + name if rel else name] = f.read()
    return out


def split_config(files):
    """Moves the case-root config files out of `files` into the returned dict."""
    config = {}
    for path in list(files):
        name = path.rsplit("/", 1)[-1]
        if name in CONFIG_FILES:
            if "/" in path:
                raise SourceError("config file below the case root: %s" % path)
            config[name] = files.pop(path)
    return config


def generation_test_files(source, case_root):
    files = case_files(case_root)
    config = split_config(files)
    out = {}
    for path, data in files.items():
        check_dot_test(source, case_root, path)
        if path.endswith(".in"):
            path = path[: -len(".in")] + ".bazel.in"
        elif path.endswith(".out"):
            path = path[: -len(".out")] + ".bazel.out"
        if path in out:
            raise SourceError("%s: two files map to %s" % (case_root, path))
        out[path] = data
    return out, config


def check_dot_test(source, case_root, path):
    """Allows `.test-` file names only where the reference renames them.

    The fixture keeps the `.test-` name, so a `.gitignore` or `.bazelignore` under
    test does not apply to this repository; the harness renames it when it builds
    the input tree.
    """
    name = path.rsplit("/", 1)[-1]
    if ".test-" in path and not (
        source.get("dot_test_rename") and name.startswith(".test-") and ".test-" not in path[: -len(name)]
    ):
        raise SourceError("%s: unsupported .test- path: %s" % (case_root, path))


def suffix_strip_files(source, case_root):
    files = case_files(case_root)
    for path in files:
        check_dot_test(source, case_root, path)
        if path.rsplit("/", 1)[-1] in CONFIG_FILES:
            raise SourceError("%s: tree file with a reserved name: %s" % (case_root, path))
    config = {"arguments.txt": arguments_txt(source["arguments"])}
    expect = source["expect"]
    if expect == "test_yaml":
        if "test.yaml" not in files:
            raise SourceError("%s: no test.yaml" % case_root)
        parsed = parse_test_yaml(files["test.yaml"].decode())
        if parsed.get("exit_code", 0) != 0:
            config["expectedExitCode.txt"] = b"%d\n" % parsed["exit_code"]
        for key, name in (("stdout", "expectedStdout.txt"), ("stderr", "expectedStderr.txt")):
            if parsed.get(key):
                config[name] = parsed[key].encode()
    elif expect != "exit_zero":
        raise SourceError("unknown expect %r" % expect)
    if source.get("add_workspace") and "WORKSPACE" not in files:
        files["WORKSPACE"] = b""
    return files, config


def generate_rules_files(source, case, case_root):
    files = case_files(case_root)
    for path in files:
        name = path.rsplit("/", 1)[-1]
        check_dot_test(source, case_root, path)
        if name in CONFIG_FILES or name.endswith(".in") or name.endswith(".out"):
            raise SourceError("%s: file the fixture format would reinterpret: %s" % (case_root, path))
    if not any(p.rsplit("/", 1)[-1] == "BUILD.want" for p in files):
        raise SourceError("%s: no BUILD.want" % case_root)
    out = {case + "/" + path: data for path, data in files.items()}
    return out, {"arguments.txt": arguments_txt(source["arguments"])}


def arguments_txt(arguments):
    return "".join(a + "\n" for a in arguments).encode()


def parse_test_yaml(text):
    """Parses the subset of YAML rules_python's test.yaml files use.

    The document is a top-level `expect:` mapping (or empty) whose keys are
    `exit_code` (an integer) and `stdout`/`stderr` (plain scalars or `|` and `>`
    block scalars with default chomping). Anything else is an error, so a format
    change upstream fails the import instead of importing wrong expectations.
    """
    lines = text.split("\n")
    result = {}
    i = 0
    in_expect = False
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        if not stripped or stripped.startswith("#") or stripped == "---":
            i += 1
            continue
        if line == "expect:":
            in_expect = True
            i += 1
            continue
        m = re.fullmatch(r"  (exit_code|stdout|stderr):\s*(.*)", line)
        if not in_expect or not m:
            raise SourceError("unsupported test.yaml line: %r" % line)
        key, value = m.group(1), m.group(2).strip()
        i += 1
        if value in ("|", ">"):
            block = []
            while i < len(lines) and (lines[i].startswith("    ") or not lines[i].strip()):
                block.append(lines[i][4:] if lines[i].strip() else "")
                i += 1
            while block and not block[-1]:
                block.pop()
            if any(b.startswith(" ") for b in block):
                raise SourceError("unsupported indentation in block scalar for %s" % key)
            if value == "|":
                result[key] = "\n".join(block) + "\n"
            else:
                folded = ""
                for b in block:
                    if not b:
                        folded += "\n"
                    elif folded and not folded.endswith("\n"):
                        folded += " " + b
                    else:
                        folded += b
                result[key] = folded + "\n"
        elif key == "exit_code":
            result[key] = int(value)
        elif value[:1] in ("'", '"', "|", ">", "[", "{"):
            raise SourceError("unsupported scalar for %s: %r" % (key, value))
        else:
            result[key] = value
    return result


def corpus_entry(source, case, rel, config, all_cases):
    """The corpus.json entry of one imported case.

    A case listed in its source's `reference_skew` gets the `reference-skew` tag and
    the reason in `reference_skew`: the reference binary pinned in versions.json
    does not reproduce the suite's expected output for it, for that reason. The
    expected output stays the upstream one.

    A case listed in its source's `settled` gets the reason in `settled`: why its
    expected output is the pinned reference's, which `orion-parity settle` writes,
    rather than the upstream suite's.

    A case listed in its source's `stderr_skew` gets that entry, the reason and
    the diagnostic classes, in `stderr_skew`: its messages may differ from the
    reference's by cause in those classes, for that reason.

    A case listed in its source's `retired` gets the reason in `retired`: it tests
    only a behaviour Orion deliberately does not have (a detail of aspect-gazelle's
    Starlark orion API that Orion's AXL API drops, a non-goal such as editing
    WORKSPACE files, or a documented difference), so the harness leaves it out. Its
    fixture is imported unchanged.

    `arguments` mirrors the fixture's arguments.txt as Gazelle's test runner reads
    it: CRLF made LF, the whole text trimmed, one argument per non-empty line.
    """
    arguments = []
    if "arguments.txt" in config:
        text = config["arguments.txt"].decode().replace("\r\n", "\n").strip()
        arguments = [a for a in text.split("\n") if a]
    languages = list(source["languages"])
    for rule in source.get("languages_by_case", []):
        if ("prefix" in rule and case.startswith(rule["prefix"])) or any(
            c in case for c in rule.get("contains", [])
        ):
            languages = list(rule["languages"])
            break
    tags = list(source.get("tags", []))
    reference = source["reference"]
    if source.get("gazelle_versions"):
        runs = gazelle_versions(case, all_cases)
        tags = sorted(set(tags) | set(runs))
        if "v2" not in runs:
            reference = "gazelle-v1"
    entry = {
        "id": rel,
        "tier": 1,
        "source": {"fixture": "fixtures/" + rel},
        "languages": languages,
        "reference": reference,
        "oracle": "generated_rules" if source["converter"] == "generate_rules" else "tree",
        "arguments": arguments,
    }
    env = dict(sorted(source.get("env", {}).items()))
    if env:
        entry["env"] = env
    reason = source.get("reference_skew", {}).get(case)
    if reason:
        tags = sorted(set(tags) | {"reference-skew"})
        entry["reference_skew"] = reason
    settled = source.get("settled", {}).get(case)
    if settled:
        entry["settled"] = settled
    entry["tags"] = tags
    stderr_skew = source.get("stderr_skew", {}).get(case)
    if stderr_skew:
        entry["stderr_skew"] = stderr_skew
    retired = source.get("retired", {}).get(case)
    if retired:
        entry["retired"] = retired
    entry["holdout"] = False
    if source["converter"] == "generate_rules" or source.get("expect") == "exit_zero":
        entry["check_stdio"] = False
    return entry


def gazelle_versions(case, all_cases):
    """The Gazelle core versions bazel-gazelle's tests/BUILD.bazel runs a case under.

    A directory ending in `_v2` runs only on v2; one with a `<dir>_v2` sibling case
    runs only on v1; every other case runs on both.
    """
    if case.endswith("_v2"):
        return ["v2"]
    if case + "_v2" in all_cases:
        return ["v1"]
    return ["v1", "v2"]


def load_rewrites(path):
    """The hand-written files of imported cases, by case (its fixture path below
    `fixtures/`), from `rewrites.json`.

    Each entry names the case, `files`, the files of the case that are written by
    hand and kept across imports (paths relative to the case root, as the fixture
    names them), and `upstream`, the upstream files they stand in for, each with
    the git blob id of its content at the pinned commit. A missing file is an
    empty dict.
    """
    if not os.path.isfile(path):
        return {}
    with open(path) as f:
        doc = json.load(f)
    out = {}
    for entry in doc["rewrites"]:
        case = entry["case"]
        if case in out:
            raise SourceError("%s: %s is listed twice" % (path, case))
        if not entry["files"]:
            raise SourceError("%s: %s lists no files" % (path, case))
        out[case] = entry
    return out


def keep_rewritten(rewrites, fixtures):
    """Reads every hand-written file `rewrites` lists from the fixture tree, before
    the import replaces it, as {case: {path: bytes}}."""
    kept = {}
    for case, entry in sorted(rewrites.items()):
        kept[case] = {}
        for path in entry["files"]:
            full = os.path.join(fixtures, *case.split("/"), *path.split("/"))
            if not os.path.isfile(full):
                raise SourceError("%s: hand-written file %s is missing" % (case, path))
            with open(full, "rb") as f:
                kept[case][path] = f.read()
    return kept


SETTLED_CONFIG = ("expectedStdout.txt", "expectedStderr.txt", "expectedExitCode.txt")


def is_expected_output(path):
    """Whether `path`, relative to a case root, is an expected output: a `.out` file
    or one of the `expected*.txt` files, the files `orion-parity settle` writes."""
    return path.endswith(".out") or path in SETTLED_CONFIG


def keep_settled(manifest, fixtures):
    """Reads the expected outputs of every case a source lists as `settled` from the
    fixture tree, before the import replaces it, as {case: {path: bytes}}.

    A settled case's expected output is the pinned reference's, which
    `orion-parity settle` writes into the fixture, rather than the upstream
    suite's; the source says why. A case marked settled for the first time keeps
    the upstream output until it is settled. The output is not checked against the
    inputs here: `orion-parity run --engine reference` holds every settled case to
    the pinned reference, and a re-pin settles them again.
    """
    kept = {}
    for source in manifest["sources"]:
        for case in sorted(source.get("settled", {})):
            rel = "/".join(p for p in (source["suite"], source["dest"], case) if p)
            d = os.path.join(fixtures, *rel.split("/"))
            if not os.path.isdir(d):
                raise SourceError(
                    "%s: a settled case needs its fixture; import it unsettled first, then settle it" % rel
                )
            files = {}
            for dirpath, _, names in os.walk(d):
                for name in names:
                    path = os.path.relpath(os.path.join(dirpath, name), d).replace(os.sep, "/")
                    if is_expected_output(path):
                        with open(os.path.join(dirpath, name), "rb") as f:
                            files[path] = f.read()
            kept[rel] = files
    return kept


def apply_settled(files, config, settled):
    """`files` and `config` with the upstream expected outputs replaced by `settled`."""
    files = {p: d for p, d in files.items() if not is_expected_output(p)}
    config = {n: d for n, d in config.items() if n not in SETTLED_CONFIG}
    for path, data in settled.items():
        if path in SETTLED_CONFIG:
            config[path] = data
        else:
            files[path] = data
    return files, config


def git_blob(data):
    """The git blob id of `data`, as `git hash-object` computes it."""
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def apply_rewrite(case, entry, files, kept):
    """`files` with the upstream files `entry` stands in for left out and its
    hand-written files added. Fails when an upstream file is gone or changed since
    the rewrite, or a hand-written file would shadow an upstream file the entry
    does not name."""
    files = dict(files)
    for path, blob in sorted(entry["upstream"].items()):
        if path not in files:
            raise SourceError("%s: upstream file %s that the rewrite stands in for is gone" % (case, path))
        actual = git_blob(files.pop(path))
        if actual != blob:
            raise SourceError(
                "%s: upstream %s changed since it was rewritten (blob %s, rewritten from %s); "
                "port the change and update %s" % (case, path, actual, blob, os.path.relpath(REWRITES, PARITY_DIR))
            )
    for path in entry["files"]:
        if path in files:
            raise SourceError("%s: hand-written %s shadows an upstream file the rewrite does not name" % (case, path))
        files[path] = kept[case][path]
    return files


def write(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)


def write_licenses(manifest, checkouts):
    d = os.path.join(FIXTURES, "licenses")
    os.makedirs(d, exist_ok=True)
    for key, repo in sorted(manifest["repos"].items()):
        with open(os.path.join(checkouts[key], repo["license_file"]), "rb") as f:
            write(os.path.join(d, "LICENSE." + key), f.read())


def write_notice(manifest, report, rewrites=None):
    out = [
        "Orion parity fixtures: third-party notices",
        "",
        "The directories below are imported from the test suites of the reference",
        "generators by orion/parity/import/import.py, as listed in",
        "orion/parity/import/sources.json. File contents, including license headers",
        "and expected outputs, are the upstream files unchanged, but for the settled",
        "cases below. The importer only renames files and adds files:",
        "",
        "- generation_test sources: Gazelle's X.in/X.out become X.bazel.in/X.bazel.out,",
        "  the file names Gazelle's test runner gives them.",
        "- suffix_strip and generate_rules sources: arguments.txt holds the fixed",
        "  arguments of the upstream test runner, and expectedStdout.txt,",
        "  expectedStderr.txt and expectedExitCode.txt are taken from each case's",
        "  test.yaml where one exists.",
        "- generate_rules sources: each case directory is nested under its own name.",
        "- suffix_strip sources with add_workspace: a case without a WORKSPACE file",
        "  gets an empty one, as the upstream runner adds it.",
        "",
        "Some cases of aspect-gazelle's orion and runner suites carry extensions",
        "written against aspect-gazelle's Starlark orion API. Orion's AXL extension",
        "API replaces that API, so those extensions are rewritten to it by hand,",
        "keeping their behaviour, with a MODULE.aspect that declares them. The",
        "rewritten files are listed under each source as `rewritten`, with the",
        "upstream files they stand in for; orion/parity/import/rewrites.json records",
        "them, and the importer keeps them. Expected outputs stay the upstream ones.",
        "A case that tests only a behaviour Orion deliberately does not have (a",
        "detail of the old API that the AXL API drops, a non-goal, a documented",
        "difference) is listed as `retired`, with the reason; its fixture stays as",
        "imported and the harness leaves it out.",
        "",
        "A case listed as `settled` has the pinned reference's expected output in",
        "place of the upstream one, written by `orion-parity settle`, because the",
        "upstream suite runs an older generator than the reference; the reason says",
        "how they differ. Its inputs are the upstream ones.",
        "",
        "The license text of each repository is in licenses/LICENSE.<repo>.",
        "",
    ]
    for source, count, skipped in report:
        repo = manifest["repos"][source["repo"]]
        where = "/".join(p for p in (source["suite"], source["dest"]) if p)
        out += [
            where + "/",
            "  repository: " + repo["url"],
            "  version:    " + repo["version"],
            "  commit:     " + repo["commit"],
            "  path:       " + source["subpath"],
            "  license:    " + repo["license"] + " (licenses/LICENSE." + source["repo"] + ")",
            "  converter:  " + source["converter"],
            "  cases:      %d" % count,
        ]
        if source.get("notes"):
            out.append("  notes:      " + source["notes"])
        for case, reason in skipped:
            out.append("  skipped:    %s: %s" % (case, reason))
        for case, reason in sorted(source.get("retired", {}).items()):
            out.append("  retired:    %s: %s" % (case, reason))
        for case, reason in sorted(source.get("settled", {}).items()):
            out.append("  settled:    %s: %s" % (case, reason))
        prefix = where + "/"
        for case, entry in sorted((rewrites or {}).items()):
            if not case.startswith(prefix) or "/" in case[len(prefix):]:
                continue
            out.append(
                "  rewritten:  %s: %s in place of %s"
                % (case[len(prefix):], ", ".join(entry["files"]), ", ".join(sorted(entry["upstream"])) or "nothing")
            )
        out.append("")
    out += ["Not imported:", ""]
    for item in manifest.get("not_imported", []):
        repo = manifest["repos"][item["repo"]]
        out.append("- %s %s @ %s: %s" % (repo["url"], item["path"], repo["commit"], item["reason"]))
    write(os.path.join(FIXTURES, "NOTICE"), ("\n".join(out) + "\n").encode())


def owned_suites(manifest):
    """The suites the importer owns: every suite `sources.json` lists."""
    return {source["suite"] for source in manifest["sources"]}


def merge_corpus(existing, entries, owned):
    """The corpus cases after an import: `entries` plus every existing case whose
    suite (the first component of its id) the importer does not own, sorted by
    tier and id."""
    kept = [c for c in existing if c["id"].split("/", 1)[0] not in owned]
    cases = sorted(entries + kept, key=lambda c: (c["tier"], c["id"]))
    ids = [c["id"] for c in cases]
    if len(ids) != len(set(ids)):
        raise SourceError("duplicate corpus ids")
    return cases


def write_corpus(entries, owned):
    """Rewrites corpus.json's cases of the `owned` suites with `entries` and keeps
    every other case.

    One case per line, sorted by tier and id, so changes diff line by line.
    """
    existing = []
    if os.path.isfile(CORPUS):
        with open(CORPUS) as f:
            existing = json.load(f).get("cases", [])
    cases = merge_corpus(existing, entries, owned)
    lines = ",\n".join("    " + json.dumps(c) for c in cases)
    with open(CORPUS, "w") as f:
        f.write('{\n  "version": 1,\n  "cases": [\n' + lines + "\n  ]\n}\n")


if __name__ == "__main__":
    try:
        main()
    except SourceError as e:
        print("import: error: %s" % e, file=sys.stderr)
        sys.exit(1)
