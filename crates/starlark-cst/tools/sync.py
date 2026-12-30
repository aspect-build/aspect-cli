#!/usr/bin/env python3
"""Syncs the Starlark formatter with a buildtools release: generates its profile,
lists the upstream changes not yet reviewed, and measures parity.

Usage: python3 -I crates/starlark-cst/tools/sync.py REV [--work=DIR]
           [--no-settle] [--no-test]

REV is a commit or tag of github.com/bazel-contrib/buildtools. The formatter
reproduces one buildtools release, the one the ledger
`crates/starlark-cst/tools/buildtools.json` names as `synced`. It splits into
mechanism, the Rust code of starlark-cst and bazel-starlark, and policy, the
generated AXL profile `buildifier.axl` in
`crates/aspect-cli/src/builtins/aspect/starlark_format/`. The ledger also names
the buildtools commit whose grammar the parser implements (`grammar`), and
holds the review of every upstream commit since the release synced before
(`previous`) that touches `build/`, `labels/` or `tables/` outside tests: what
was ported in Rust (`ported`), the profile fields it changed (`policy`), or why
it changes nothing `build.Format` does (`none`).

Steps:

1. Fetch buildtools into `<work>/buildtools.git` and resolve REV. A commit other
   than the synced one replaces it in the ledger (it must descend from it, which
   becomes `previous`), with its Go module path and version, and the goyacc
   version its `go.mod` pins (else the previous one's); the reviews start over
   and `grammar` carries over.
2. Review: list the upstream commits in previous..REV that the ledger does not
   review, with the files they touch. Port each one's mechanism changes in Rust
   and record its review.
3. When `build/parse.y.go` differs from the one at the ledger's `grammar`,
   regenerate the parser tables (`gentables.sh`); renumber the rules in
   `reduce` in `src/parse.rs` (`rules.py OLD_PARSE_Y NEW_PARSE_Y`), port the
   actions of the rules the grammar adds, and set `grammar` to the synced
   commit.
4. Pin the `build.Format` oracle (`orion/parity/reference/buildfmt`) to the
   release, in its `go.mod` and in the `buildfmt` entry of the reference
   toolchain's `versions.json`, and read its facts from it: the rule tables, the rewrite
   registrations and their file-type scopes, the file-name to file-type rules
   (checked against `build.Parse` on names that exercise every rule), the file
   types printed in the BUILD layout, the MODULE.bazel statement groupings and
   the calls printed compactly as written. A table, grouping or call shape no
   profile field covers is listed as uncovered.
5. Write `buildifier.axl` and regenerate bazel-starlark's compiled-in profiles.
6. Unless `--no-settle`: import the release's `build/testdata` as
   `orion/parity/buildfile/buildtools/testdata` and settle every formatter set
   at the release (see orion/parity/buildfile/settle.py).
7. Unless `--no-test`: run the formatter corpus test and write its failures to
   `<work>/<commit>-groups.json` in the agent loop's groups format (area:
   formatter), with pass counts per set.

It exits 1 when an upstream change is not reviewed, the grammar is not ported
or a case fails. Needs git, go, python3 and cargo; Go downloads the toolchain a
module asks for.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
sys.path.insert(0, os.path.join(REPO, "orion", "parity", "buildfile"))
import sets  # noqa: E402
import settle  # noqa: E402

LEDGER = os.path.join(HERE, "buildtools.json")
PROFILES = os.path.join(REPO, "crates", "aspect-cli", "src", "builtins", "aspect", "starlark_format")
PROFILE = "buildifier"
TESTDATA = os.path.join(REPO, "orion", "parity", "buildfile", "buildtools", "testdata")
UPSTREAM = "https://github.com/bazel-contrib/buildtools"
MECHANISM_PATHS = ["build", "labels", "tables"]
EXCLUDED = [":!%s/%s" % (d, x) for d in MECHANISM_PATHS for x in ("*_test.go", "testdata", "BUILD.bazel")]

# The `tables` values profiles carry; build.Format reading another is uncovered.
KNOWN_TABLES = {
    "IsLabelArg", "LabelDenylist", "IsSortableListArg", "SortableDenylist", "SortableAllowlist",
    "NamePriority", "StripLabelLeadingSlashes", "ShortenAbsoluteLabelsToRelative", "IsModuleOverride",
}

# compactStmt's conditions, as Go source, by the grouping that implements each.
KNOWN_GROUPINGS = {
    "areBazelDepsOfSameType(s1, s2)": "bazel_deps_of_same_type",
    "isBazelDepWithOverride(s1, s2)": "bazel_dep_with_override",
    "useSameModuleExtensionProxy(s1, s2)": "same_extension_proxy",
    "isInclude(s1) && isInclude(s2)": "consecutive_includes",
}


def run(cmd, cwd=REPO, env=None, check=True, capture=True, stdin=None):
    r = subprocess.run(cmd, cwd=cwd, env=env, input=stdin, capture_output=capture, text=True)
    if check and r.returncode != 0:
        raise SystemExit("sync.py: %s failed (exit %d):\n%s%s" % (" ".join(cmd), r.returncode, r.stdout or "", r.stderr or ""))
    return r


def git(repo, *args):
    return run(["git", "-C", repo, *args]).stdout


def load_ledger():
    with open(LEDGER) as f:
        return json.load(f)


def save_ledger(ledger):
    with open(LEDGER, "w") as f:
        json.dump(ledger, f, indent=2)
        f.write("\n")


def fetch_buildtools(work):
    repo = os.path.join(work, "buildtools.git")
    if not os.path.isdir(repo):
        run(["git", "clone", "-q", "--bare", UPSTREAM, repo])
    else:
        run(["git", "-C", repo, "fetch", "-q", "--tags", "origin", "+refs/heads/*:refs/heads/*"])
    return repo


def show(repo, commit, path):
    return git(repo, "show", "%s:%s" % (commit, path))


def module_of(repo, commit):
    for line in show(repo, commit, "go.mod").splitlines():
        if line.startswith("module "):
            return line.split()[1]
    raise SystemExit("sync.py: no module line in go.mod at %s" % commit)


def goyacc_of(repo, commit, previous):
    """The golang.org/x/tools version go.mod pins when it lists goyacc as a
    tool, else `previous`."""
    gomod = show(repo, commit, "go.mod")
    if not re.search(r"^tool\s+golang.org/x/tools/cmd/goyacc\s*$", gomod, re.M):
        return previous
    m = re.search(r"golang.org/x/tools\s+(v\S+)", gomod)
    return m.group(1) if m else previous


def module_version(module, commit):
    out = run(["go", "list", "-m", "-json", "%s@%s" % (module, commit)], cwd=os.path.expanduser("~"),
              env=dict(os.environ, GO111MODULE="on", GOFLAGS="-mod=mod")).stdout
    return json.loads(out)["Version"]


def upstream_commits(repo, old, new):
    """The commits in old..new touching the mechanism paths, oldest first, as
    (sha, subject)."""
    out = git(repo, "log", "--reverse", "--format=%H %s", "%s..%s" % (old, new), "--", *MECHANISM_PATHS, *EXCLUDED)
    return [tuple(line.split(" ", 1)) for line in out.splitlines() if line]


def name_matches(kind, value, name):
    """Profile file-type rule semantics (see bazel_starlark::profile::NameMatch)."""
    base = name.rsplit("/", 1)[-1].lower()
    if base.endswith(".oss"):
        base = base[:-4]
    i = base.rfind(".")
    ext = base[i:] if i >= 0 else ""
    stem = base[: len(base) - len(ext)]
    return {
        "name": base == value,
        "suffix": base.endswith(value),
        "ext": ext == value,
        "stem": stem == value,
        "stem_prefix": stem.startswith(value),
    }[kind]


def classify(rules, name):
    if name == "":
        return "default"
    for kind, value, ty in rules:
        if name_matches(kind, value, name):
            return ty
    return "default"


def probe_names(rules):
    """File names that exercise every rule, and their near misses."""
    names = {"BUILD", "BUILD.bazel", "x.star", "x.axl", "MODULE", "README"}
    for kind, value, _ in rules:
        v = value
        names |= {v, v.upper(), "a/" + v, v + ".oss", "x" + v, v + "x", "x." + v.lstrip("."), v + ".x", v + ".bzl", "x" + v + ".bazel"}
    return sorted(n for n in names if n and "\n" not in n)


def check_file_types(oracle, facts):
    rules = facts["file_types"]
    names = probe_names(rules)
    out = run([oracle, "-classify"], stdin="".join(n + "\n" for n in names)).stdout
    type_names = facts["file_type_names"]
    bad = []
    for line in out.splitlines():
        name, value = line.split("\t")
        want = type_names[int(value).bit_length() - 1]
        got = classify(rules, name)
        if got != want:
            bad.append("%s: rules say %s, build.Parse says %s" % (name, got, want))
    if bad:
        raise SystemExit("sync.py: the file-type rules read from getFileType disagree with build.Parse:\n  " + "\n  ".join(bad))


def profile_from_facts(entry, facts):
    """The profile fields of the synced release, and the facts no field
    covers."""
    uncovered = []
    for ref in facts["table_refs"]:
        if ref not in KNOWN_TABLES:
            uncovered.append("build.Format reads tables.%s, which profiles do not carry" % ref)
    keep = {}
    for ty, conds in sorted(facts["keep_together"].items()):
        for cond in conds:
            if cond in KNOWN_GROUPINGS:
                keep.setdefault(ty, []).append(KNOWN_GROUPINGS[cond])
            else:
                uncovered.append("compactStmt keeps %s statements together when %s, which no grouping implements" % (ty, cond))
    layouts = {ty: "declarative" for ty in facts["layouts"]["declarative"]}
    return {
        "name": PROFILE,
        "buildtools": entry["commit"],
        "file_types": [tuple(r) for r in facts["file_types"]],
        "layouts": layouts,
        "rewrites": [(r["name"], r["scope"]) for r in facts["rewrites"]],
        "keep_together": keep,
        "compact_calls": {ty: names for ty, names in sorted(facts["compact_calls"].items())},
        "tables": facts["tables"],
    }, uncovered


def axl_str(s):
    return json.dumps(s)


def axl_list(items, indent, render=axl_str):
    if not items:
        return "[]"
    pad = " " * (indent + 4)
    return "[\n" + "".join("%s%s,\n" % (pad, render(x)) for x in items) + " " * indent + "]"


def axl_dict(items, indent, render=axl_str):
    if not items:
        return "{}"
    pad = " " * (indent + 4)
    return "{\n" + "".join("%s%s: %s,\n" % (pad, axl_str(k), render(v)) for k, v in items) + " " * indent + "}"


def render_profile(p, subject):
    """The AXL file of a generated profile."""
    t = p["tables"]
    tables = [
        ("label_args", axl_list(t["label_args"], 8)),
        ("label_denylist", axl_list(t["label_denylist"], 8)),
        ("sortable_list_args", axl_list(t["sortable_list_args"], 8)),
        ("sortable_denylist", axl_list(t["sortable_denylist"], 8)),
        ("sortable_allowlist", axl_list(t["sortable_allowlist"], 8)),
        ("name_priority", axl_dict(sorted(t["name_priority"].items(), key=lambda kv: (kv[1], kv[0])), 8, str)),
        ("strip_label_leading_slashes", "True" if t["strip_label_leading_slashes"] else "False"),
        ("shorten_absolute_labels_to_relative", "True" if t["shorten_absolute_labels_to_relative"] else "False"),
        ("module_overrides", axl_list(t["module_overrides"], 8)),
    ]
    fields = [
        ("name", axl_str(p["name"])),
        ("buildtools", axl_str(p["buildtools"])),
        ("file_types", axl_list(p["file_types"], 4, lambda r: "(%s)" % ", ".join(map(axl_str, r)))),
        ("layouts", axl_dict(sorted(p["layouts"].items()), 4)),
        ("rewrites", axl_list(p["rewrites"], 4, lambda r: "(%s, [%s])" % (axl_str(r[0]), ", ".join(map(axl_str, r[1]))))),
        ("keep_together", axl_dict(sorted(p["keep_together"].items()), 4, lambda v: "[%s]" % ", ".join(map(axl_str, v)))),
        ("compact_calls", axl_dict(sorted(p["compact_calls"].items()), 4, lambda v: "[%s]" % ", ".join(map(axl_str, v)))),
        ("tables", "Tables(\n%s    )" % "".join("        %s = %s,\n" % kv for kv in tables)),
    ]
    return (
        '"""The formatting profile of %s, generated by crates/starlark-cst/tools/sync.py; do not edit."""\n\n'
        'load("@aspect//starlark_format/profile.axl", "Profile", "Tables")\n\n'
        "PROFILE = Profile(\n%s)\n" % (subject, "".join("    %s = %s,\n" % kv for kv in fields))
    )


def write(path, text):
    with open(path, "w") as f:
        f.write(text)


def pin_oracle(entry):
    """Points the oracle's go.mod at the synced release, rewriting its imports
    when the module path changed."""
    gomod = os.path.join(sets.BUILDFMT_SRC, "go.mod")
    with open(gomod) as f:
        text = f.read()
    m = re.search(r"^require (\S+) (\S+)$", text, re.M)
    if not m:
        raise SystemExit("sync.py: %s has no single-line require" % gomod)
    old_module = m.group(1)
    if (old_module, m.group(2)) == (entry["module"], entry["version"]):
        return
    if old_module != entry["module"]:
        for n in os.listdir(sets.BUILDFMT_SRC):
            if n.endswith(".go"):
                path = os.path.join(sets.BUILDFMT_SRC, n)
                with open(path) as f:
                    src = f.read()
                write(path, src.replace('"%s/' % old_module, '"%s/' % entry["module"]))
    write(gomod, text[: m.start()] + "require %s %s" % (entry["module"], entry["version"]) + text[m.end():])
    run(["go", "mod", "tidy"], cwd=sets.BUILDFMT_SRC)


def pin_versions(entry):
    """Records the release as the buildtools of the `buildfmt` entry of the
    reference toolchain's versions.json, which its build.sh checks the build
    against."""
    path = os.path.join(sets.BUILDFMT_SRC, "..", "versions.json")
    with open(path) as f:
        text = f.read()
    start = text.index('"buildfmt": {')
    end = text.index("\n    }", start)
    block = text[start:end]
    for key in ("module", "version", "commit"):
        block = re.sub(r'("%s": )"[^"]*"' % key, lambda m: m.group(1) + json.dumps(entry[key]), block, count=1)
    write(path, text[:start] + block + text[end:])


def import_testdata(repo, commit):
    if os.path.isdir(TESTDATA):
        shutil.rmtree(TESTDATA)
    os.makedirs(TESTDATA)
    for path in git(repo, "ls-tree", "-r", "--name-only", commit, "build/testdata/").splitlines():
        data = subprocess.run(["git", "-C", repo, "show", "%s:%s" % (commit, path)], capture_output=True, check=True).stdout
        out = os.path.join(TESTDATA, os.path.relpath(path, "build/testdata"))
        os.makedirs(os.path.dirname(out), exist_ok=True)
        with open(out, "wb") as f:
            f.write(data)


def corpus_test(work):
    """Runs the formatter corpus test; returns (pass counts per set, groups
    document of its failures)."""
    results = os.path.join(work, "results.json")
    if os.path.exists(results):
        os.remove(results)
    env = dict(os.environ, ORION_BUILDFILE_RESULTS=results)
    env.pop("ORION_BUILDFILE_SETS", None)
    env.pop("ORION_UPDATE_PASSING", None)
    r = run(["cargo", "test", "-q", "-p", "bazel-starlark", "--test", "corpus", "--", "--nocapture"], env=env, check=False)
    if not os.path.exists(results):
        raise SystemExit("sync.py: the corpus test wrote no results:\n%s" % r.stderr[-4000:])
    sys.path.insert(0, os.path.join(REPO, "orion", "parity", "loop"))
    import looplib  # noqa: E402

    with open(results) as f:
        doc = json.load(f)
    counts = {}
    for x in doc["cases"]:
        suite = x["id"].split("/", 1)[0]
        ok, total = counts.get(suite, (0, 0))
        counts[suite] = (ok + (x["status"] == "pass"), total + 1)
    cases, groups = looplib.buildfile_cases_and_groups(doc, looplib.load_order())
    return counts, {"groups": groups, "cases": cases}


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("rev")
    parser.add_argument("--work", default=os.path.join(REPO, "target", "orion-parity", "sync"))
    parser.add_argument("--no-settle", action="store_true")
    parser.add_argument("--no-test", action="store_true")
    args = parser.parse_args()
    os.makedirs(args.work, exist_ok=True)

    repo = fetch_buildtools(args.work)
    commit = git(repo, "rev-parse", args.rev + "^{commit}").strip()
    ledger = load_ledger()
    entry = ledger["synced"]
    if entry["commit"] != commit:
        if run(["git", "-C", repo, "merge-base", "--is-ancestor", entry["commit"], commit], check=False).returncode != 0:
            raise SystemExit("sync.py: %s does not descend from the synced commit %s" % (commit, entry["commit"]))
        module = module_of(repo, commit)
        tag = args.rev if re.fullmatch(r"v\d+\.\d+\.\d+", args.rev) else ""
        entry = {"commit": commit}
        if tag:
            entry["tag"] = tag
        entry.update(
            module=module,
            version=module_version(module, commit),
            goyacc=goyacc_of(repo, commit, ledger["synced"]["goyacc"]),
            grammar=ledger["synced"]["grammar"],
            previous=ledger["synced"]["commit"],
        )
        ledger = {"synced": entry, "upstream": []}
        save_ledger(ledger)
    reviewed = {u["commit"] for u in ledger["upstream"]}
    problems = []
    for sha, subject in upstream_commits(repo, entry["previous"], commit):
        if sha not in reviewed:
            files = git(repo, "show", "--stat", "--format=", sha, "--", *MECHANISM_PATHS, *EXCLUDED).rstrip()
            problems.append("upstream %s %s is not reviewed in buildtools.json:\n%s" % (sha[:12], subject, files))

    ported = entry["grammar"]
    grammar = git(repo, "rev-parse", "%s:build/parse.y.go" % commit).strip()
    if grammar != git(repo, "rev-parse", "%s:build/parse.y.go" % ported).strip():
        gentables = os.path.join(args.work, "gentables")
        run(["bash", os.path.join(HERE, "gentables.sh"), gentables], capture=False)
        old = os.path.join(args.work, "parse-%s.y" % ported[:12])
        write(old, show(repo, ported, "build/parse.y"))
        problems.append(
            "new grammar: renumber `reduce` in crates/starlark-cst/src/parse.rs with "
            "`python3 -I crates/starlark-cst/tools/rules.py %s %s/buildtools-%s/build/parse.y`, "
            "port the actions of the rules it adds, then set `grammar` in buildtools.json to %s"
            % (old, gentables, commit[:12], commit)
        )

    pin_oracle(entry)
    pin_versions(entry)
    oracle = sets.build_buildfmt(sets.DEFAULT_WORK)
    facts = json.loads(run([oracle, "-facts", sets.buildtools_dir()]).stdout)
    check_file_types(oracle, facts)
    profile, missing = profile_from_facts(entry, facts)
    problems += missing
    subject = "buildifier %s (buildtools %s)" % (entry["tag"], commit[:12]) if entry.get("tag") else "buildtools %s" % commit[:12]
    write(os.path.join(PROFILES, PROFILE + ".axl"), render_profile(profile, subject))
    run(["cargo", "test", "-q", "-p", "bazel-starlark-profile", "generated_profiles_are_up_to_date"],
        env=dict(os.environ, ORION_UPDATE_PROFILES="1"))
    run(["cargo", "test", "-q", "-p", "bazel-starlark-profile"])
    print("wrote profile %s for %s" % (PROFILE, subject))

    if not args.no_settle:
        import_testdata(repo, commit)
        for s in ("corpus", "mutants", "regressions"):
            n = settle.settle_set(os.path.join(sets.HERE, s))
            print("settled %d cases of %s at %s" % (n, s, commit[:12]))
    failed = 0
    if not args.no_test:
        counts, groups = corpus_test(args.work)
        for suite, (ok, total) in sorted(counts.items()):
            print("%s at %s: %d/%d pass" % (suite, commit[:12], ok, total))
            failed += total - ok
        out = os.path.join(args.work, "%s-groups.json" % commit[:12])
        groups["commit"] = commit[:12]
        with open(out, "w") as f:
            json.dump(groups, f, indent=2)
        print("wrote %d failure groups to %s" % (len(groups["groups"]), out))
    for p in problems:
        print("UNCOVERED: " + p)
    sys.exit(1 if problems or failed else 0)


if __name__ == "__main__":
    main()
