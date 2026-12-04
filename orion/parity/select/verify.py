#!/usr/bin/env python3
"""Select and re-verify the tier-2 parity corpus: orion/parity/repos.json.

Tier-2 repos are public repos whose CI fails when their BUILD file generator
would change a BUILD file, so the checked-in BUILD files at a commit where that
check passed are the generator's no-op output. Every recorded fact comes from a
structured source:

- the pin, from the GitHub Actions API: the candidate's job (and step, when
  GitHub still serves step records) has conclusion `success` in a run of its
  workflow, and the run's commit is on the default branch. Push, schedule and
  dispatch runs on the default branch qualify; for candidates marked
  `merge_group`, so do merge-queue runs whose commit the compare API places on
  the default branch;
- the command, found verbatim at that commit in the workflow or in the script
  it runs (`command_file`, referenced from the workflow by `workflow_ref`, with
  further hops in `call_chain`); a `gazelle_test` check must also name a
  gazelle_test target that is not tagged manual;
- languages, from the gazelle target's definition (`gazelle_files`): the labels
  in a gazelle_binary's `languages` (DEFAULT_LANGUAGES is go and proto), the
  names in aspect_gazelle's `languages` or the runner's ENABLE_LANGUAGES, or
  gazelle's default go and proto. Any other language, or Orion (AXL)
  extensions, rejects the candidate. Only languages with source files in the
  tree are kept, and the one with the most is the primary language;
- generator versions, from MODULE.bazel.lock (the highest registry version
  fetched for the module), else the bazel_dep or override in MODULE.bazel, else
  WORKSPACE's bazel_gazelle archive URL, or the aspect-gazelle release in a
  rules_multitool lockfile (`multitool`). The reference is aspect-gazelle when
  the repo runs the aspect-gazelle prebuilt, else the generator of the primary
  language; every generator version is also kept as a `dep:` tag;
- sizes, from the git tree at the commit (the trees API, or a blobless shallow
  fetch when the API truncates it).

Inputs are in candidates.json beside this script: the candidates, and the
notable rejections found by hand. `select` adds the candidates that fail
verification, with the reason, to the rejected table in repos.md.

Subcommands (all read-only toward GitHub; file contents come from
raw.githubusercontent.com to spare the API quota):

  select   For every candidate, pin the newest passing run, recompute every
           field, and write repos.json and repos.md. `--only ID...` evaluates
           just those candidates and writes nothing.
  check    Re-verify every entry of repos.json at its pinned job: conclusion,
           commit, workflow, event, step, command and default-branch
           ancestry. Exits 1 on any mismatch.
  jobs     Print the job and step names of the newest default-branch run of a
           workflow, to fill in a candidate: jobs OWNER/REPO WORKFLOW_PATH.

Holdout: see assign_holdout.
"""
import argparse
import collections
import concurrent.futures
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
PARITY = os.path.dirname(HERE)

LANG_ORDER = ["go", "proto", "visibility", "python", "bzl", "cc", "js", "kotlin"]

SOURCE_EXTS = {
    "go": (".go",),
    "proto": (".proto",),
    "python": (".py", ".pyi"),
    "bzl": (".bzl",),
    "cc": (".c", ".cc", ".cpp", ".cxx", ".c++", ".h", ".hh", ".hpp", ".hxx", ".h++", ".inc"),
    "js": (".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".mts", ".cts"),
    "kotlin": (".kt", ".kts"),
}

# Substrings of a gazelle_binary language label, and aspect_gazelle language
# names, mapped to our language ids. None marks core packages with no BUILD
# output of their own. Anything unmatched is an unsupported language.
LABEL_LANGS = [
    ("language/defaults", None),
    ("language/go", "go"),
    ("language/proto", "proto"),
    ("language/bazel/visibility", "visibility"),
    ("rules_python_gazelle_plugin//python", "python"),
    ("bazel_skylib_gazelle_plugin//bzl", "bzl"),
    ("gazelle_cc//language/cc", "cc"),
    ("aspect_gazelle_js", "js"),
    ("aspect_gazelle_kotlin", "kotlin"),
]
NAME_LANGS = {
    "go": "go",
    "proto": "proto",
    "visibility_extension": "visibility",
    "python": "python",
    "starlark": "bzl",
    "cc": "cc",
    "js": "js",
    "kotlin": "kotlin",
}

# Module names that carry each language's generator, and the reference id.
LANG_MODULE = {
    "go": ("gazelle", "gazelle"),
    "proto": ("gazelle", "gazelle"),
    "visibility": ("gazelle", "gazelle"),
    "python": ("rules_python_gazelle_plugin", "rules_python"),
    "bzl": ("bazel_skylib_gazelle_plugin", "skylib-bzl"),
    "cc": ("gazelle_cc", "gazelle_cc"),
    "js": ("aspect_gazelle_js", "aspect-gazelle"),
    "kotlin": ("aspect_gazelle_kotlin", "aspect-gazelle"),
}
PREBUILT = "aspect_gazelle_prebuilt"
GENERATOR_MODULES = ["gazelle", "rules_python_gazelle_plugin", "bazel_skylib_gazelle_plugin",
                     "gazelle_cc", PREBUILT, "aspect_gazelle_js", "aspect_gazelle_kotlin"]

PUSH_EVENTS = ("push", "schedule", "workflow_dispatch")
RUN_EVENTS = PUSH_EVENTS + ("merge_group",)


class Reject(Exception):
    """A candidate that fails verification; the message is the reason."""


def gh(path, **params):
    """GET a GitHub REST path through the gh CLI, retrying transient failures."""
    args = ["gh", "api", "-X", "GET", path]
    for k, v in params.items():
        args += ["-f", f"{k}={v}"]
    for attempt in range(5):
        proc = subprocess.run(args, capture_output=True, text=True, timeout=120)
        if proc.returncode == 0:
            return json.loads(proc.stdout) if proc.stdout.strip() else None
        err = proc.stderr
        if "HTTP 404" in err:
            return None
        if any(f"HTTP {c}" in err for c in (403, 429, 500, 502, 503, 504)):
            time.sleep(15 * (attempt + 1))
            continue
        raise RuntimeError(f"gh api {path}: {err.strip()}")
    raise RuntimeError(f"gh api {path}: retries exhausted")


def raw(repo, ref, path):
    """Return a file's text at a ref from raw.githubusercontent.com, or None."""
    url = f"https://raw.githubusercontent.com/{repo}/{ref}/{path}"
    for attempt in range(4):
        try:
            with urllib.request.urlopen(url, timeout=60) as r:
                return r.read().decode("utf-8", "replace")
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            time.sleep(5 * (attempt + 1))
        except (urllib.error.URLError, TimeoutError):
            time.sleep(5 * (attempt + 1))
    raise RuntimeError(f"fetch failed: {url}")


def run_jobs(repo, run_id):
    """Every job of a workflow run (latest attempt)."""
    jobs, page = [], 1
    while True:
        res = gh(f"repos/{repo}/actions/runs/{run_id}/jobs", per_page=100, page=page)
        jobs += res["jobs"]
        if len(jobs) >= res["total_count"] or not res["jobs"]:
            return jobs
        page += 1


def job_matches(name, cand):
    """A job's name matches the candidate's `job` exactly, as a matrix
    expansion `<job> (...)`, or in full against `job_regex` when given."""
    if cand.get("job_regex"):
        return re.fullmatch(cand["job_regex"], name) is not None
    want = cand["job"]
    return name == want or name.startswith(want + " (")


def step_ok(job, step):
    """True when the job succeeded and, if a step is named, that step succeeded.
    Jobs whose step records GitHub no longer serves are judged by the job alone."""
    if job["conclusion"] != "success":
        return False
    if not step or not job.get("steps"):
        return True
    return any(s["name"] == step and s["conclusion"] == "success" for s in job["steps"])


def on_default_branch(repo, sha, branch):
    res = gh(f"repos/{repo}/compare/{sha}...{branch}")
    return res is not None and res["status"] in ("ahead", "identical")


def check_command(repo, sha, cand):
    """Raise Reject unless the command is verbatim in its file at sha (and the
    workflow calls that file when it is a separate script)."""
    cfile = cand.get("command_file", cand["workflow"])
    text = raw(repo, sha, cfile)
    if text is None or cand["command"] not in text:
        raise Reject(f"command not found verbatim in {cfile} at {sha[:12]}")
    if cfile != cand["workflow"]:
        wf = raw(repo, sha, cand["workflow"])
        ref = cand.get("workflow_ref", cfile)
        if wf is None or ref not in wf:
            raise Reject(f"{cand['workflow']} does not reference {ref} at {sha[:12]}")
    for hop in cand.get("call_chain", []):
        text = raw(repo, sha, hop["file"])
        if text is None or hop["calls"] not in text:
            raise Reject(f"{hop['file']} does not call {hop['calls']} at {sha[:12]}")


def find_pin(repo, branch, cand, max_runs):
    """Newest run of the workflow on a default-branch commit where the check
    passed. Push, schedule and dispatch runs on the default branch qualify;
    with `"merge_group": true` so do merge-queue runs, whose tested commit is
    the one the queue then puts on the default branch (checked by compare)."""
    wf = os.path.basename(cand["workflow"])
    queries = [dict(branch=branch)]
    if cand.get("merge_group"):
        queries.append(dict(event="merge_group"))
    runs = []
    for q in queries:
        res = gh(f"repos/{repo}/actions/workflows/{wf}/runs", status="completed",
                 per_page=min(max_runs, 100), **q)
        if res is None:
            raise Reject(f"workflow {cand['workflow']} not found in Actions")
        runs += [r for r in res["workflow_runs"] if r["event"] in RUN_EVENTS
                 and r["path"].split("@")[0] == cand["workflow"]]
    if not runs:
        raise Reject("no completed default-branch runs of the workflow")
    runs.sort(key=lambda r: r["created_at"], reverse=True)
    for run in runs:
        for job in run_jobs(repo, run["id"]):
            if job_matches(job["name"], cand) and step_ok(job, cand.get("step")):
                if run["event"] in PUSH_EVENTS or on_default_branch(repo, run["head_sha"], branch):
                    return run, job
    want = cand.get("job_regex") or cand["job"]
    raise Reject(f"no passing '{want}' job in the last {len(runs)} default-branch runs")


MODULE_CALL = re.compile(r"\b(bazel_dep|single_version_override|git_override|archive_override|"
                         r"local_path_override)\s*\(([^)]*)\)", re.S)


def kwarg(body, key):
    m = re.search(rf"\b{key}\s*=\s*\"([^\"]*)\"", body)
    return m.group(1) if m else None


def module_versions(repo, sha, cand):
    """Generator versions, keyed by module name: resolved from MODULE.bazel.lock
    when present, else the bazel_dep or override in MODULE.bazel, else the
    version in the URL of WORKSPACE's bazel_gazelle http_archive. A candidate
    whose gazelle binary comes from rules_multitool names the lockfile and tool
    (`multitool`), and the aspect-gazelle release tag in its URL is recorded
    under aspect_gazelle_prebuilt."""
    out = {}
    text = raw(repo, sha, "MODULE.bazel") or ""
    for kind, body in MODULE_CALL.findall(text):
        name = kwarg(body, "name") if kind == "bazel_dep" else kwarg(body, "module_name")
        if name not in GENERATOR_MODULES:
            continue
        if kind in ("bazel_dep", "single_version_override") and kwarg(body, "version"):
            out[name] = kwarg(body, "version")
        elif kind == "git_override":
            out[name] = "git:" + (kwarg(body, "commit") or kwarg(body, "tag") or "?")
        elif kind == "archive_override":
            out[name] = "archive"
        elif kind == "local_path_override":
            out[name] = "local:" + (kwarg(body, "path") or "?")
    lock = raw(repo, sha, "MODULE.bazel.lock")
    if lock:
        try:
            keys = json.loads(lock).get("registryFileHashes", {})
        except ValueError:
            keys = {}
        resolved = collections.defaultdict(list)
        for k in keys:
            m = re.search(r"/modules/([^/]+)/([^/]+)/MODULE\.bazel$", k)
            if m and m.group(1) in GENERATOR_MODULES:
                resolved[m.group(1)].append(m.group(2))
        for name, versions in resolved.items():
            if name in out and not out[name][0].isdigit():
                continue
            out[name] = max(versions, key=version_key)
    if "gazelle" not in out:
        ws = raw(repo, sha, "WORKSPACE") or raw(repo, sha, "WORKSPACE.bazel") or ""
        for body in re.findall(r"http_archive\s*\(([^)]*)\)", ws, re.S):
            if kwarg(body, "name") == "bazel_gazelle":
                m = re.search(r"bazel-gazelle-v(\d+\.\d+\.\d+)\.tar\.gz", body)
                if m:
                    out["gazelle"] = m.group(1)
    mt = cand.get("multitool")
    if mt:
        lock = json.loads(raw(repo, sha, mt["lockfile"]) or "{}")
        urls = [b["url"] for b in lock.get(mt["tool"], {}).get("binaries", [])]
        tags = {m.group(1) for u in urls
                for m in [re.search(r"aspect-build/aspect-gazelle/releases/download/([^/]+)/", u)] if m}
        if len(tags) != 1:
            raise Reject(f"{mt['lockfile']} does not pin one aspect-gazelle release for {mt['tool']}")
        out[PREBUILT] = tags.pop()
    return out


def version_key(v):
    return [int(p) if p.isdigit() else -1 for p in re.split(r"[.\-+]", v)]


def gazelle_languages(repo, sha, files):
    """Languages enabled in the gazelle target, from its defining files, and
    whether that target is the aspect-gazelle prebuilt (`aspect_gazelle()` or
    the runner's ENABLE_LANGUAGES)."""
    langs, unsupported = set(), set()
    found = prebuilt = False
    for path in files:
        text = raw(repo, sha, path)
        if text is None:
            raise Reject(f"gazelle file {path} missing at {sha[:12]}")
        text = strip_comments(text)
        if re.search(r"\bextensions\s*=\s*\[\s*\"", text):
            raise Reject(f"aspect_gazelle loads Orion (AXL) extensions in {path}")
        prebuilt |= re.search(r"\baspect_gazelle\s*\(", text) is not None
        if "DEFAULT_LANGUAGES" in text:
            found = True
            langs |= {"go", "proto"}
        m = (re.search(r"\"ENABLE_LANGUAGES\"\s*:\s*\",\"\.join\(\s*\[([^\]]*)\]", text)
             or re.search(r"\"ENABLE_LANGUAGES\"\s*:\s*(\"[^\"]*\")", text))
        if m:
            found = prebuilt = True
            for item in re.findall(r"[A-Za-z_]+", " ".join(re.findall(r"\"([^\"]+)\"", m.group(1)))):
                lang = NAME_LANGS.get(item, False)
                if lang is False:
                    unsupported.add(item)
                elif lang:
                    langs.add(lang)
        for body in re.findall(r"\blanguages\s*=\s*(?:DEFAULT_LANGUAGES\s*\+\s*)?\[([^\]]*)\]", text):
            found = True
            for item in re.findall(r"\"([^\"]+)\"", body):
                lang = map_language(item)
                if lang is False:
                    unsupported.add(item)
                elif lang:
                    langs.add(lang)
    if not found:
        langs |= {"go", "proto"}
    if unsupported:
        raise Reject("unsupported gazelle languages: " + ", ".join(sorted(unsupported)))
    return langs, prebuilt


def strip_comments(text):
    """Drop Starlark `#` comments, leaving string literals intact."""
    return re.sub(r'("(?:[^"\\\n]|\\.)*"|\'(?:[^\'\\\n]|\\.)*\')|#[^\n]*',
                  lambda m: m.group(1) or "", text)


def check_gazelle_test(repo, sha, spec):
    """Raise Reject unless `path:name` defines a gazelle_test without the
    `manual` tag, so a `bazel test` of the package's targets runs it."""
    path, name = spec.rsplit(":", 1)
    text = strip_comments(raw(repo, sha, path) or "")
    for m in re.finditer(r"\bgazelle_test\s*\(", text):
        depth, i = 1, m.end()
        while depth and i < len(text):
            depth += {"(": 1, ")": -1}.get(text[i], 0)
            i += 1
        body = text[m.end():i]
        if kwarg(body, "name") == name:
            if re.search(r"\"manual\"", body):
                raise Reject(f"gazelle_test {spec} is tagged manual")
            return
    raise Reject(f"no gazelle_test named {name} in {path} at {sha[:12]}")


def map_language(item):
    if ":" in item or "/" in item:
        for sub, lang in LABEL_LANGS:
            if sub in item:
                return lang
        return False
    return NAME_LANGS.get(item, False)


def tree_paths(repo, sha, scratch):
    """Every blob path at sha: the trees API, or a blobless shallow fetch when
    the API response is truncated."""
    res = gh(f"repos/{repo}/git/trees/{sha}", recursive=1)
    if res and not res.get("truncated"):
        return [e["path"] for e in res["tree"] if e["type"] == "blob"]
    d = tempfile.mkdtemp(prefix=repo.replace("/", "__") + "-", dir=scratch)
    try:
        git = ["git", "-C", d, "-c", "core.hooksPath=/dev/null"]
        subprocess.run(["git", "init", "-q", d], check=True, timeout=60)
        subprocess.run(git + ["fetch", "-q", "--depth=1", "--filter=blob:none",
                              f"https://github.com/{repo}.git", sha],
                       check=True, timeout=900)
        out = subprocess.run(git + ["ls-tree", "-r", "--name-only", "FETCH_HEAD"],
                             check=True, capture_output=True, text=True, timeout=300).stdout
        return out.splitlines()
    finally:
        shutil.rmtree(d, ignore_errors=True)


def size_and_sources(paths):
    builds = sum(1 for p in paths if os.path.basename(p) in ("BUILD", "BUILD.bazel"))
    per_lang = {lang: sum(1 for p in paths if p.endswith(exts)) for lang, exts in SOURCE_EXTS.items()}
    return builds, per_lang


def size_bucket(builds):
    if builds < 10:
        return "tiny"
    if builds < 100:
        return "small"
    if builds < 1000:
        return "medium"
    return "large"


def evaluate(cand, scratch, max_runs):
    """Verify one candidate and return its repos.json entry, or raise Reject."""
    repo = cand["repo"]
    meta = gh(f"repos/{repo}")
    if meta is None:
        raise Reject("repo not found")
    if meta["visibility"] != "public":
        raise Reject("not a public repository")
    if meta["archived"]:
        raise Reject("archived")
    branch = meta["default_branch"]
    run, job = find_pin(repo, branch, cand, max_runs)
    sha = run["head_sha"]
    if not on_default_branch(repo, sha, branch):
        raise Reject(f"{sha[:12]} is not on {branch}")
    check_command(repo, sha, cand)
    if cand.get("gazelle_test"):
        check_gazelle_test(repo, sha, cand["gazelle_test"])
    enabled, prebuilt = gazelle_languages(repo, sha, cand.get("gazelle_files", ["BUILD.bazel"]))
    paths = tree_paths(repo, sha, scratch)
    builds, per_lang = size_and_sources(paths)
    langs = [l for l in LANG_ORDER if l in enabled and (l == "visibility" or per_lang.get(l, 0) > 0)]
    if not langs or langs == ["visibility"]:
        raise Reject("no source files for any enabled language")
    versions = module_versions(repo, sha, cand)
    primary = primary_language(langs, per_lang)
    ref, version = reference(prebuilt, primary, versions)
    tags = list(cand.get("tags", []))
    tags += ["size:" + size_bucket(builds), "primary:" + primary]
    step = cand.get("step") if job.get("steps") else None
    if cand.get("step") and not step:
        tags.append("evidence:job-only")
    tags += [f"dep:{m}@{v}" for m, v in sorted(versions.items())]
    return {
        "id": cand["id"],
        "url": meta["html_url"],
        "commit": sha,
        "languages": langs,
        "generator": {"reference": ref, "version": version, "command": cand["command"]},
        "evidence": {
            "workflow": cand["workflow"],
            "job": job["name"] + (f" / {step}" if step else ""),
            "run_url": job["html_url"],
            "check_conclusion": job["conclusion"],
        },
        "size": {"build_files": builds,
                 "source_files": sum(per_lang[l] for l in langs if l in per_lang)},
        "tags": sorted(set(tags)),
        "holdout": False,
    }


def reference(prebuilt, primary, versions):
    """The reference generator: aspect-gazelle when the repo runs its prebuilt
    binary (it bundles every language), otherwise the generator of the primary
    language. Every generator module's version is also in the `dep:` tags."""
    if prebuilt:
        return "aspect-gazelle", versions.get(PREBUILT, "unknown")
    module, ref = LANG_MODULE[primary]
    return ref, versions.get(module, "unknown")


def assign_holdout(entries, fraction=0.2):
    """Hold out the first round(fraction * n) entries of each primary-language
    group, ordered by sha256 of the id. Groups of one or two stay whole:
    holding out half of a scarce language would starve the fixing agents."""
    groups = collections.defaultdict(list)
    for e in entries:
        groups[primary_of(e)].append(e)
    for group in groups.values():
        group.sort(key=lambda e: hashlib.sha256(e["id"].encode()).hexdigest())
        for e in group[:round(len(group) * fraction)]:
            e["holdout"] = True


def primary_of(entry):
    """An entry's primary language, as recorded in its `primary:` tag."""
    for t in entry["tags"]:
        if t.startswith("primary:"):
            return t.split(":", 1)[1]
    return entry["languages"][0]


def cmd_select(args):
    with open(os.path.join(HERE, "candidates.json")) as f:
        spec = json.load(f)
    cands = [c for c in spec["candidates"] if not args.only or c["id"] in args.only]
    scratch = args.scratch or tempfile.gettempdir()
    entries, rejected = [], []

    def one(c):
        try:
            e = evaluate(c, scratch, args.max_runs)
            return c, e, None
        except Reject as r:
            return c, None, str(r)

    with concurrent.futures.ThreadPoolExecutor(args.jobs) as ex:
        for c, e, why in ex.map(one, cands):
            if e:
                entries.append(e)
                print(f"ok   {c['id']}: {e['commit'][:12]} {e['languages']} "
                      f"{e['size']['build_files']} BUILD", file=sys.stderr)
            else:
                rejected.append({"repo": c["repo"], "reason": why})
                print(f"FAIL {c['id']}: {why}", file=sys.stderr)
    if args.only:
        return 1 if rejected else 0
    assign_holdout(entries)
    entries.sort(key=lambda e: e["id"])
    with open(os.path.join(PARITY, "repos.json"), "w") as f:
        json.dump({"repos": entries}, f, indent=2)
        f.write("\n")
    with open(os.path.join(PARITY, "repos.md"), "w") as f:
        f.write(render_markdown(entries, spec.get("rejected", []) + rejected, spec.get("notes", [])))
    print(f"{len(entries)} kept, {len(rejected)} failed verification", file=sys.stderr)
    return 0


def primary_language(langs, per_lang):
    """The generated language with the most source files; ties resolve by
    LANG_ORDER, and the source-less visibility extension is never primary."""
    langs = [l for l in langs if l != "visibility"]
    return max(langs, key=lambda l: (per_lang.get(l, 0), -LANG_ORDER.index(l)))


def cmd_check(args):
    with open(os.path.join(PARITY, "repos.json")) as f:
        entries = json.load(f)["repos"]
    with open(os.path.join(HERE, "candidates.json")) as f:
        cands = {c["id"]: c for c in json.load(f)["candidates"]}
    failures = 0

    def one(e):
        repo = e["url"].removeprefix("https://github.com/")
        m = re.search(r"/actions/runs/(\d+)/job/(\d+)$", e["evidence"]["run_url"])
        if not m:
            return e["id"], "run_url is not a job URL"
        job = gh(f"repos/{repo}/actions/jobs/{m.group(2)}")
        if job is None:
            return e["id"], "job not found"
        run = gh(f"repos/{repo}/actions/runs/{m.group(1)}")
        cand = cands.get(e["id"])
        problems = []
        if job["head_sha"] != e["commit"]:
            problems.append(f"job ran at {job['head_sha'][:12]}, not {e['commit'][:12]}")
        if job["conclusion"] != "success" or e["evidence"]["check_conclusion"] != "success":
            problems.append(f"job conclusion {job['conclusion']}")
        if run is None or run["path"].split("@")[0] != e["evidence"]["workflow"]:
            problems.append("run is not of the recorded workflow")
        elif run["event"] not in RUN_EVENTS:
            problems.append(f"run event {run['event']} is not a default-branch event")
        if cand is None:
            problems.append("no candidate entry")
        else:
            if not step_ok(job, cand.get("step")):
                problems.append(f"step {cand.get('step')!r} did not succeed")
            if cand["command"] != e["generator"]["command"]:
                problems.append("command differs from candidates.json")
            try:
                check_command(repo, e["commit"], cand)
            except Reject as r:
                problems.append(str(r))
        meta = gh(f"repos/{repo}")
        if meta and not on_default_branch(repo, e["commit"], meta["default_branch"]):
            problems.append("commit is not on the default branch")
        return e["id"], "; ".join(problems)

    with concurrent.futures.ThreadPoolExecutor(args.jobs) as ex:
        for rid, problem in ex.map(one, entries):
            if problem:
                failures += 1
                print(f"FAIL {rid}: {problem}")
            else:
                print(f"ok   {rid}")
    print(f"{len(entries) - failures}/{len(entries)} verified", file=sys.stderr)
    return 1 if failures else 0


def cmd_jobs(args):
    meta = gh(f"repos/{args.repo}")
    wf = os.path.basename(args.workflow)
    res = gh(f"repos/{args.repo}/actions/workflows/{wf}/runs", branch=meta["default_branch"],
             status="completed", per_page=10)
    if not res or not res["workflow_runs"]:
        print("no default-branch runs")
        return 1
    run = res["workflow_runs"][0]
    print(f"run {run['html_url']} event={run['event']} sha={run['head_sha']} {run['conclusion']}")
    for job in run_jobs(args.repo, run["id"]):
        print(f"  job {job['name']!r}: {job['conclusion']}")
        for s in job.get("steps", []):
            print(f"      step {s['name']!r}: {s['conclusion']}")
    return 0


def render_markdown(entries, rejected, notes):
    lines = [
        "# Tier-2 parity corpus",
        "",
        "Generated by `orion/parity/select/verify.py select` from `select/candidates.json`;",
        "do not edit by hand. Every entry is a repo whose CI fails on BUILD file drift, pinned at",
        "a default-branch commit where the job running that check passed (`evidence.run_url`).",
        "`verify.py check` re-verifies the pins.",
        "",
        "Size buckets by BUILD file count: tiny < 10, small < 100, medium < 1000, large >= 1000.",
        "",
        "## Counts",
        "",
    ]
    buckets = ["tiny", "small", "medium", "large"]
    lines.append("| Language | " + " | ".join(buckets) + " | total | holdout |")
    lines.append("| --- | " + " | ".join("---:" for _ in buckets) + " | ---: | ---: |")
    for lang in LANG_ORDER:
        has = [e for e in entries if lang in e["languages"]]
        if not has:
            lines.append(f"| {lang} | " + " | ".join("0" for _ in buckets) + " | 0 | 0 |")
            continue
        counts = [sum(1 for e in has if size_bucket(e["size"]["build_files"]) == b) for b in buckets]
        lines.append(f"| {lang} | " + " | ".join(map(str, counts)) +
                     f" | {len(has)} | {sum(1 for e in has if e['holdout'])} |")
    lines.append("")
    lines.append(f"{len(entries)} repos, {sum(1 for e in entries if e['holdout'])} held out. "
                 "A repo counts once per language it generates.")
    lines += ["", "## Repos", "",
              "| id | languages | reference | BUILD files | sources | size | holdout |",
              "| --- | --- | --- | ---: | ---: | --- | --- |"]
    for e in sorted(entries, key=lambda e: (primary_of(e), e["size"]["build_files"])):
        g = e["generator"]
        lines.append(
            f"| [{e['id']}]({e['url']}/tree/{e['commit']}) | {', '.join(e['languages'])} | "
            f"{g['reference']} {g['version']} | {e['size']['build_files']} | "
            f"{e['size']['source_files']} | {size_bucket(e['size']['build_files'])} | "
            f"{'yes' if e['holdout'] else ''} |")
    if notes:
        lines += ["", "## Gaps and caveats", ""] + [f"- {n}" for n in notes]
    lines += ["", "## Rejected candidates", "", "| repo | reason |", "| --- | --- |"]
    for r in sorted(rejected, key=lambda r: r["repo"].lower()):
        lines.append(f"| {r['repo']} | {r['reason']} |")
    lines.append("")
    return "\n".join(lines)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("select")
    s.add_argument("--only", nargs="*", help="evaluate just these candidate ids; writes nothing")
    s.add_argument("--max-runs", type=int, default=30)
    s.add_argument("--jobs", type=int, default=6)
    s.add_argument("--scratch", help="directory for blobless fetches of large trees")
    c = sub.add_parser("check")
    c.add_argument("--jobs", type=int, default=6)
    j = sub.add_parser("jobs")
    j.add_argument("repo")
    j.add_argument("workflow")
    args = ap.parse_args()
    return {"select": cmd_select, "check": cmd_check, "jobs": cmd_jobs}[args.cmd](args)


if __name__ == "__main__":
    sys.exit(main())
