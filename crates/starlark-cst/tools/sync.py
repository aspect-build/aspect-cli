#!/usr/bin/env python3
"""Syncs the Starlark formatter with a buildtools commit: generates its profile,
lists the upstream changes no feature covers, and measures parity.

Usage: python3 -I crates/starlark-cst/tools/sync.py REV [--profile=NAME]
           [--default] [--work=DIR] [--no-settle] [--no-test]

REV is a commit or tag of github.com/bazelbuild/buildtools (now
bazel-contrib/buildtools). The formatter splits into mechanism, Rust code with
named features (`starlark_cst::Feature`, `bazel_starlark::profile::Feature`),
and policy, an AXL profile per synced commit in
`crates/aspect-cli/src/builtins/aspect/starlark_format/`. The ledger
`crates/starlark-cst/tools/buildtools.json` lists the synced commits, oldest
first, and the review of every upstream commit that touches `build/` or
`tables/` outside tests: the grammar and other features it added, or that it
only changed policy, or why it changes nothing `build.Format` does.

Steps:

1. Fetch buildtools into `<work>/buildtools.git` and resolve REV. A commit not
   yet synced is appended to the ledger (it must descend from the last synced
   one), with its Go module path and version, and the goyacc version its
   `go.mod` pins (else the previous one's).
2. Review: list the upstream commits between the previous synced commit and
   this one that the ledger does not review, with the files they touch. Each
   synced commit's features are the previous one's plus those its reviewed
   commits added; its grammar features select the parser tables.
3. When `build/parse.y.go` differs from every synced commit's, regenerate the
   parser tables (`gentables.sh`); a new grammar also needs its actions in
   `src/parse.rs`.
4. Build the `build.Format` oracle (`orion/parity/reference/buildfmt`) at the
   commit, writing its `go.<commit>.mod` first, and read the commit's facts
   from it: the rule tables, the rewrite registrations and their file-type
   scopes, the file-name to file-type rules (checked against `build.Parse` on
   names that exercise every rule), the file types printed in the BUILD layout,
   the MODULE.bazel statement groupings and the calls printed compactly as
   written. A table, grouping or call shape no profile field covers is listed
   as uncovered.
5. Write the profile (`<profile>.axl`), the index `profiles.axl` and, with
   `--default` (or when `default.axl` is missing), `default.axl`, then
   regenerate bazel-starlark's compiled-in profiles.
6. Unless `--no-settle`: import the commit's `build/testdata` as
   `orion/parity/buildfile/buildtools/testdata-<commit>` (the oldest synced
   commit's is `testdata`) and settle every formatter set at the commit, adding
   or refreshing its manifest column (see orion/parity/buildfile/sets.py).
7. Unless `--no-test`: run the formatter corpus test and write the failures at
   the commit to `<work>/<commit>-groups.json` in the agent loop's groups
   format (area: formatter), with pass counts per set.

It exits 1 when an upstream change is uncovered or a case fails at the commit.
Needs git, go, python3 and cargo; Go downloads the toolchain a module asks for.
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

LEDGER = os.path.join(HERE, "buildtools.json")
PROFILES = os.path.join(REPO, "crates", "aspect-cli", "src", "builtins", "aspect", "starlark_format")
TESTDATA = os.path.join(REPO, "orion", "parity", "buildfile", "buildtools")
UPSTREAM = "https://github.com/bazelbuild/buildtools"
MECHANISM_PATHS = ["build", "tables"]
EXCLUDED = [":!build/*_test.go", ":!build/testdata", ":!tables/*_test.go", ":!tables/testdata", ":!build/BUILD.bazel", ":!tables/BUILD.bazel"]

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


def assign_features(repo, ledger):
    """Writes each synced commit's `grammar` and `features` into the ledger and
    returns the upstream commits no review covers, by synced commit."""
    reviews = {u["commit"]: u for u in ledger["upstream"]}
    grammar, features, uncovered = [], [], {}
    for i, s in enumerate(ledger["synced"]):
        if i > 0:
            for sha, subject in upstream_commits(repo, ledger["synced"][i - 1]["commit"], s["commit"]):
                review = reviews.get(sha)
                if review is None:
                    uncovered.setdefault(s["commit"], []).append((sha, subject))
                    continue
                grammar += [f for f in review.get("grammar", []) if f not in grammar]
                features += [f for f in review.get("features", []) if f not in features]
        s["grammar"] = list(grammar)
        s["features"] = sorted(set(grammar) | set(features))
    return uncovered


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
    """The profile fields of a synced commit, and the facts no field covers."""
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
        "name": entry["profile"],
        "buildtools": entry["commit"],
        "features": entry["features"],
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
        ("features", axl_list(p["features"], 4)),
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


def render_index(names):
    loads = {n: 'load("@aspect//starlark_format/%s.axl", _%s = "PROFILE")\n' % (n, n) for n in names}
    loads["default"] = 'load("@aspect//starlark_format/default.axl", _DEFAULT = "DEFAULT")\n'
    loads["profile"] = 'load("@aspect//starlark_format/profile.axl", _Profile = "Profile", _Tables = "Tables", _derive = "derive")\n'
    members = "".join("    %s = _%s,\n" % (n, n) for n in names)
    return (
        '"""The builtin Starlark formatting profiles, generated by crates/starlark-cst/tools/sync.py; do not edit.\n\n'
        "`DEFAULT` is the profile for user-facing formatting. Derive a profile with\n"
        "`profiles.derive` (see profile.axl).\n\n"
        "New and experimental: these profiles are not documented yet, and their schema\n"
        "(`Profile`, `Tables`, `derive`) may change until `aspect generate` ships.\n"
        '"""\n\n'
        "%s\n"
        "profiles = namespace(\n%s    DEFAULT = _DEFAULT,\n    Profile = _Profile,\n    Tables = _Tables,\n    derive = _derive,\n)\n"
    ) % ("".join(loads[k] for k in sorted(loads, key=str.lower)), members)


def render_default(name):
    return (
        '"""The default profile for user-facing formatting, written by crates/starlark-cst/tools/sync.py --default."""\n\n'
        'load("@aspect//starlark_format/%s.axl", _PROFILE = "PROFILE")\n\n'
        "DEFAULT = _PROFILE\n"
    ) % name


def write(path, text):
    with open(path, "w") as f:
        f.write(text)


def write_modfile(repo, entry):
    """Writes the oracle's module file for a non-default commit, and its sum file."""
    c = entry["commit"][:12]
    if c == sets.DEFAULT_COMMIT:
        return
    mod = os.path.join(sets.BUILDFMT_SRC, "go.%s.mod" % c)
    if os.path.exists(mod):
        return
    work = os.path.join(sets.DEFAULT_WORK, "modfile-" + c)
    if os.path.isdir(work):
        shutil.rmtree(work)
    os.makedirs(work)
    write(os.path.join(work, "go.mod"), "module github.com/aspect-build/aspect-cli/orion/parity/reference/buildfmt\n\ngo 1.25\n\nrequire %s %s\n" % (entry["module"], entry["version"]))
    sets.copy_sources(work, entry["module"])
    run(["go", "mod", "tidy"], cwd=work)
    shutil.copyfile(os.path.join(work, "go.mod"), mod)
    shutil.copyfile(os.path.join(work, "go.sum"), os.path.join(sets.BUILDFMT_SRC, "go.%s.sum" % c))


def import_testdata(repo, commit):
    c = commit[:12]
    dest = os.path.join(TESTDATA, "testdata" if c == sets.DEFAULT_COMMIT else "testdata-" + c)
    if os.path.isdir(dest):
        shutil.rmtree(dest)
    os.makedirs(dest)
    for path in git(repo, "ls-tree", "-r", "--name-only", commit, "build/testdata/").splitlines():
        data = subprocess.run(["git", "-C", repo, "show", "%s:%s" % (commit, path)], capture_output=True, check=True).stdout
        out = os.path.join(dest, os.path.relpath(path, "build/testdata"))
        os.makedirs(os.path.dirname(out), exist_ok=True)
        with open(out, "wb") as f:
            f.write(data)


def corpus_test(work, commit):
    """Runs the formatter corpus test; returns (pass counts per set, groups
    document of the failures at `commit`)."""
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
    c = commit[:12]
    mine = [x for x in doc["cases"] if looplib._buildtools_of(x["id"]) == c]
    counts = {}
    for x in mine:
        suite = x["id"].split("/", 1)[0]
        ok, total = counts.get(suite, (0, 0))
        counts[suite] = (ok + (x["status"] == "pass"), total + 1)
    cases, groups = looplib.buildfile_cases_and_groups({"cases": mine}, looplib.load_order())
    return counts, {"commit": c, "groups": groups, "cases": cases}


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("rev")
    parser.add_argument("--profile", help="profile name for a commit not yet synced")
    parser.add_argument("--default", action="store_true", help="make the profile the default")
    parser.add_argument("--work", default=os.path.join(REPO, "target", "orion-parity", "sync"))
    parser.add_argument("--no-settle", action="store_true")
    parser.add_argument("--no-test", action="store_true")
    args = parser.parse_args()
    os.makedirs(args.work, exist_ok=True)

    repo = fetch_buildtools(args.work)
    commit = git(repo, "rev-parse", args.rev + "^{commit}").strip()
    ledger = load_ledger()
    entry = next((s for s in ledger["synced"] if s["commit"] == commit), None)
    if entry is None:
        last = ledger["synced"][-1]
        if run(["git", "-C", repo, "merge-base", "--is-ancestor", last["commit"], commit], check=False).returncode != 0:
            raise SystemExit("sync.py: %s does not descend from the last synced commit %s" % (commit, last["commit"]))
        module = module_of(repo, commit)
        tag = args.rev if re.fullmatch(r"v\d+\.\d+\.\d+", args.rev) else ""
        entry = {"commit": commit}
        if tag:
            entry["tag"] = tag
        entry.update(
            module=module,
            version=module_version(module, commit),
            goyacc=goyacc_of(repo, commit, last["goyacc"]),
            profile=args.profile or ("buildifier_" + tag.replace(".", "_") if tag else "buildtools_" + commit[:12]),
        )
        ledger["synced"].append(entry)
        sets.reload_ledger_commits(ledger)
    uncovered = assign_features(repo, ledger)
    save_ledger(ledger)
    sets.reload_ledger_commits(ledger)
    problems = []
    for sha, subject in uncovered.get(commit, []):
        files = git(repo, "show", "--stat", "--format=", sha, "--", *MECHANISM_PATHS, *EXCLUDED).rstrip()
        problems.append("upstream %s %s is not reviewed in buildtools.json:\n%s" % (sha[:12], subject, files))

    i = ledger["synced"].index(entry)
    blob = git(repo, "rev-parse", "%s:build/parse.y.go" % commit).strip()
    earlier = {git(repo, "rev-parse", "%s:build/parse.y.go" % s["commit"]).strip() for s in ledger["synced"][:i]}
    tables = os.path.join(REPO, "crates", "starlark-cst", "src", "tables_%s.rs" % commit[:12])
    if blob not in earlier and not os.path.exists(tables):
        run(["bash", os.path.join(HERE, "gentables.sh"), os.path.join(args.work, "gentables")], capture=False)
        problems.append("new grammar: add tables_%s to TABLES in crates/starlark-cst/src/parse.rs, and the actions of its new rules to `reduce`" % commit[:12])

    write_modfile(repo, entry)
    oracle = sets.build_buildfmt(sets.DEFAULT_WORK, commit[:12])
    facts = json.loads(run([oracle, "-facts", sets.buildtools_dir(commit[:12])]).stdout)
    check_file_types(oracle, facts)
    profile, missing = profile_from_facts(entry, facts)
    problems += missing
    subject = "buildifier %s (buildtools %s)" % (entry["tag"], commit[:12]) if entry.get("tag") else "buildtools %s" % commit[:12]
    write(os.path.join(PROFILES, entry["profile"] + ".axl"), render_profile(profile, subject))
    default_path = os.path.join(PROFILES, "default.axl")
    if args.default or not os.path.exists(default_path):
        write(default_path, render_default(entry["profile"]))
    names = [s["profile"] for s in ledger["synced"] if os.path.exists(os.path.join(PROFILES, s["profile"] + ".axl"))] + sorted(
        n[:-4] for n in os.listdir(PROFILES)
        if n.endswith(".axl") and n[:-4] not in {s["profile"] for s in ledger["synced"]} | {"profile", "profiles", "default"}
    )
    write(os.path.join(PROFILES, "profiles.axl"), render_index(names))
    run(["cargo", "test", "-q", "-p", "bazel-starlark-profile", "generated_profiles_are_up_to_date"],
        env=dict(os.environ, ORION_UPDATE_PROFILES="1"))
    run(["cargo", "test", "-q", "-p", "bazel-starlark-profile"])
    print("wrote profile %s for %s" % (entry["profile"], subject))

    if not args.no_settle:
        import_testdata(repo, commit)
        for s in ("corpus", "mutants", "regressions"):
            n = sets.settle_column(os.path.join(sets.HERE, s), commit[:12], sets.DEFAULT_WORK)
            print("settled %d cases of %s at %s" % (n, s, commit[:12]))
    failed = 0
    if not args.no_test:
        counts, groups = corpus_test(args.work, commit)
        for suite, (ok, total) in sorted(counts.items()):
            print("%s at %s: %d/%d pass" % (suite, commit[:12], ok, total))
            failed += total - ok
        out = os.path.join(args.work, "%s-groups.json" % commit[:12])
        with open(out, "w") as f:
            json.dump(groups, f, indent=2)
        print("wrote %d failure groups to %s" % (len(groups["groups"]), out))
    for p in problems:
        print("UNCOVERED: " + p)
    sys.exit(1 if problems or failed else 0)


if __name__ == "__main__":
    main()
