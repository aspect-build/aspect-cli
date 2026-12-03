"""The deterministic parts of Orion's agent loop: group documents, loop state,
picking, progress, regressions and parked-group write-ups.

Nothing here runs git or cargo; `checks.py` runs the parity suites and
`land.py` the git side. Every function takes its inputs as values, so the
tests drive it without a repository.

The groups document (`score` writes it, `pick`, `brief` and `land` read it):

    {"version": 1, "commit": <sha scored>, "engine": <engine>,
     "groups": [<group>...],          # in pick order
     "cases": {<case id>: <case>...}, # every case that ran
     "tier2_repos": [<repo id>...]}   # the tier-2 repositories scored

    group: {"id", "source": "parity" | "buildfile", "dims", "signature",
            "size", "members", "suites", "languages", "tiers", "holdout",
            "gating", "area", "rank"}
    case:  {"source", "status": "pass" | "fail" | "error" | "skip",
            "tier", "holdout", plus, when not passing, the source's details:
            parity "fixture" (tier 1) or "recipe" (tier 2), "mismatches",
            "error", "diffs"; buildfile "input", "golden", "category",
            "detail", "kinds"}

Tier-2 cases (`orion-parity tier2 run`) are parity cases too, with the
repository id as their suite; their tier and holdout come from
`orion/parity/tier2/cases.json` and `repos.json` (`tier2_meta`), and their
groups are ranked with tier 1's, after tier 1 within a language area.

A failing parity case's `diffs` are unified diffs of the files its mismatches
name, expected against actual, and of stderr when the exit code differs, read
from the output `orion-parity run --keep-output` kept (`case_diffs`); truncated
to `MAX_DIFF_LINES` lines a file and `MAX_DIFF_FILES` files a case.

Formatter cases come from the bazel-starlark corpus test and are namespaced as
`buildfile/<id>` so they cannot collide with parity case ids. Formatter groups
use the dimensions `set,category,buildtools`, and their ids are computed with
the same FNV-1a scheme as `orion-parity groups` (`group_id`).

The loop state (`orion/parity/loop/state.json`, committed):

    {"version": 1, "groups": {<id>: {
        "dims", "signature",
        "attempts": <all attempts>,
        "no_progress": <consecutive attempts that fixed no member>,
        "last_outcome", "last_branch", "last_commit",
        "size", "members_digest",
        "parked": bool, "parked_digest", "analysis"}}}

A group with `PARK_AFTER` consecutive attempts without progress is due to be
parked; a parked group becomes eligible again only when its member set differs
from the one it was parked with (`parked_digest`).
"""

import difflib
import json
import os
import re

VERSION = 1
PARK_AFTER = 3
BUILDFILE_PREFIX = "buildfile/"
BUILDFILE_DIMS = ["set", "category", "buildtools"]
PARITY_DIMS = ["suite", "shape", "kind", "attr"]
DEFAULT_BUILDTOOLS = "2eb4fccefb52"
MAX_DIFF_FILES = 3
MAX_DIFF_LINES = 60

HERE = os.path.dirname(os.path.abspath(__file__))

# Spelled by code point: loop files carry no em dash, not even the one they look for.
EM_DASH = chr(0x2014)

# Paths the lander owns: regenerated on every land, so a fix branch's edits to
# them are dropped and their rebase conflicts resolve to the target's version.
SCOREBOARD = "orion/parity/scoreboard.json"
TIER2_SCOREBOARD = "orion/parity/tier2/scoreboard.json"
PASSING = "orion/parity/buildfile/passing.txt"
STATE = "orion/parity/loop/state.json"
BOOKKEEPING = (SCOREBOARD, TIER2_SCOREBOARD, PASSING, STATE)
PARKED_DIR = "orion/parity/parked"
CORPUS = "orion/parity/corpus.json"
# The hand-authored tier-1 suite, whose expected output `orion-parity settle`
# writes from the pinned reference.
HAND_AUTHORED_SUITE = "orion-regressions"


class LoopError(Exception):
    """A refusal or bad input, reported to the supervisor without a traceback."""


def fnv1a64(text):
    """The 64-bit FNV-1a hash of `text`'s UTF-8 bytes, as 16 lowercase hex digits."""
    h = 0xCBF29CE484222325
    for b in text.encode():
        h ^= b
        h = (h * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return "%016x" % h


def group_id(dims, signature):
    """The id `orion-parity groups` gives the group with `signature` under `dims`."""
    return fnv1a64(",".join(dims) + "\n" + "\n".join(signature))


def members_digest(members):
    """A digest of a member set, independent of order."""
    return fnv1a64("\n".join(sorted(members)))


def load_json(path):
    with open(path) as f:
        return json.load(f)


def dump_json(value):
    """Stable JSON text: sorted keys, two-space indent, trailing newline."""
    return json.dumps(value, indent=2, sort_keys=True) + "\n"


def write_json(path, value):
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(path, "w") as f:
        f.write(dump_json(value))


# Areas and ordering.


def load_order(path=None):
    """The language order, `order.json`: a list of areas, each with match rules."""
    return load_json(path or os.path.join(HERE, "order.json"))["areas"]


def _repository_tier(tier):
    """The tier an `order.json` rule names for a case of `tier`: tier-3 cases
    are recorded fuzz findings on the tier-2 repositories, and share their
    rules."""
    return min(tier, 2)


def _rule_matches(rule, case):
    if rule.get("tier", 1) != _repository_tier(case.get("tier", 1)):
        return False
    if "source" in rule and rule["source"] != case["source"]:
        return False
    if "suite" in rule and rule["suite"] != case["suite"]:
        return False
    langs = set(case["languages"])
    if "languages_any" in rule and not langs & set(rule["languages_any"]):
        return False
    if "languages_none" in rule and langs & set(rule["languages_none"]):
        return False
    return True


def area_of(areas, case):
    """The (rank, name) of the area `case` belongs to; `case` has `source`,
    `suite`, `languages` and optionally `tier` (default 1), and a rule matches
    only cases of its own `tier` (default 1; a tier-2 rule also matches tier-3
    cases). A tier-1 case belongs to the first area with a matching rule; a
    tier-2 or tier-3 case, which mixes languages, to the last, since it can pass
    only once every one of its languages is at parity. Ranks start at 1; an
    unmatched case ranks after every area as `unordered`."""
    found = [
        (i + 1, area["name"]) for i, area in enumerate(areas) if any(_rule_matches(r, case) for r in area["match"])
    ]
    if not found:
        return len(areas) + 1, "unordered"
    return found[-1] if case.get("tier", 1) >= 2 else found[0]


def sort_key(group):
    """Pick order: language area, then tier, then held-out last, then groups
    with no gating member last, then larger groups first, then id."""
    all_holdout = bool(group["members"]) and len(group["holdout"]) == len(group["members"])
    return (
        group["rank"],
        min(group["tiers"] or [1]),
        all_holdout,
        not group["gating"],
        -group["size"],
        group["id"],
    )


# Building the groups document.


def _read_text(path):
    try:
        with open(path, "rb") as f:
            return f.read().decode("utf-8", errors="replace")
    except FileNotFoundError:
        return None


def case_diffs(output_dir, case_id, mismatches):
    """Unified diffs, expected against actual, of the files `mismatches` name,
    from the output `run --keep-output=<output_dir>` kept for `case_id`, as
    `{"path", "diff"}`; see the module docstring for the limits."""
    base = os.path.join(output_dir, case_id)
    pairs = []
    if any(m["shape"] == "exit-code" for m in mismatches):
        pairs.append(("stderr", "expected_stderr.txt", "stderr.txt"))
    for m in mismatches:
        path = m.get("path")
        if path and all(p[0] != path for p in pairs):
            pairs.append((path, "expected/" + path, "actual/" + path))
    out = []
    for path, want_rel, got_rel in pairs[:MAX_DIFF_FILES]:
        want = _read_text(os.path.join(base, want_rel))
        got = _read_text(os.path.join(base, got_rel))
        lines = list(
            difflib.unified_diff(
                (want or "").splitlines(),
                (got or "").splitlines(),
                want_rel if want is not None else "/dev/null",
                got_rel if got is not None else "/dev/null",
                lineterm="",
            )
        )
        if len(lines) > MAX_DIFF_LINES:
            lines = lines[:MAX_DIFF_LINES] + ["... %d more lines" % (len(lines) - MAX_DIFF_LINES)]
        out.append({"path": path, "diff": "\n".join(lines) or "(differs only in whitespace or line endings)"})
    if len(pairs) > MAX_DIFF_FILES:
        out.append({"path": "", "diff": "... %d more files differ" % (len(pairs) - MAX_DIFF_FILES)})
    return out


def tier2_selected(repos, selection):
    """The ids of the tier-2 repositories in `repos` (`repos.json`) a
    selection scores: `pr` is the PR job's (the `size:tiny` and `size:small`
    repositories that are not held out), `all` every one, `none` none."""
    out = []
    for r in (repos or {}).get("repos", []):
        if selection == "all":
            out.append(r["id"])
        elif selection == "pr":
            if not r.get("holdout") and {"size:tiny", "size:small"} & set(r.get("tags", [])):
                out.append(r["id"])
    return sorted(out)


def tier2_meta(manifest, repos):
    """Tier and holdout of every case in `tier2/cases.json`, by id, with
    `repos.json`, and the recipe a brief shows instead of a fixture. A case of
    the mutation `fuzz` is a recorded tier-3 finding, whose recipe names its
    input patch."""
    held = {r["id"] for r in (repos or {}).get("repos", []) if r.get("holdout")}
    out = {}
    for rc in (manifest or {}).get("repos", []):
        for c in rc["cases"]:
            recipe = "%s at %s: %s" % (rc["id"], rc["commit"][:12], c["mutation"])
            tier = 2
            if c["mutation"] == "fuzz":
                tier = 3
                recipe += " input orion/parity/tier3/%s/%s.patch" % (rc["id"], c["path"])
            elif c.get("path"):
                recipe += " of %s" % c["path"]
            out[c["id"]] = {"tier": tier, "holdout": rc["id"] in held, "recipe": recipe}
    return out


def parity_cases(results, corpus, output_dir=None, meta=None):
    """Case entries for an `orion-parity run` or `tier2 run` results document;
    `meta` (`tier2_meta`) describes the cases the corpus does not list. With
    `output_dir`, failing cases carry their diffs."""
    by_id = {c["id"]: c for c in corpus.get("cases", [])}
    cases = {}
    for r in results["cases"]:
        meta_of = by_id.get(r["id"]) or (meta or {}).get(r["id"], {})
        entry = {
            "source": "parity",
            "status": r["status"],
            "suite": r["suite"],
            "languages": r["languages"],
            "tier": meta_of.get("tier", 1),
            "holdout": bool(meta_of.get("holdout", False)),
        }
        if r["status"] != "pass":
            if "recipe" in meta_of:
                entry["recipe"] = meta_of["recipe"]
            else:
                entry["fixture"] = meta_of.get("source", {}).get("fixture", "")
            entry["mismatches"] = r.get("mismatches", [])
            if r.get("error"):
                entry["error"] = r["error"]
            if output_dir:
                entry["diffs"] = case_diffs(output_dir, r["id"], entry["mismatches"])
        cases[r["id"]] = entry
    return cases


def parity_groups(groups, dims, areas):
    """Group entries for `orion-parity groups --json --limit 0` output."""
    out = []
    for g in groups:
        tier = max(g["tiers"] or [1])
        rank, area = min(
            area_of(areas, {"source": "parity", "suite": s, "languages": langs.split("+"), "tier": tier})
            for s in g["suites"]
            for langs in g["languages"]
        )
        out.append(
            {
                "id": g["id"],
                "source": "parity",
                "dims": list(dims),
                "signature": g["signature"],
                "size": g["cases"],
                "members": g["members"],
                "suites": g["suites"],
                "languages": g["languages"],
                "tiers": g["tiers"],
                "holdout": g["holdout"],
                "gating": True,
                "area": area,
                "rank": rank,
            }
        )
    return out


def _buildtools_of(case_id):
    """The buildtools commit a formatter case is settled by: the `@<commit>`
    suffix of a set case of another commit, else the default commit. Buildtools
    testdata ids end in `@<file type>`, which is not a commit."""
    tail = case_id.rsplit("@", 1)
    if len(tail) == 2 and re.fullmatch(r"[0-9a-f]{12}", tail[1]):
        return tail[1]
    return DEFAULT_BUILDTOOLS


def buildfile_cases_and_groups(results, areas):
    """Case and group entries for the formatter corpus test's results file."""
    cases = {}
    by_sig = {}
    for r in results["cases"]:
        cid = BUILDFILE_PREFIX + r["id"]
        entry = {
            "source": "buildfile",
            "status": r["status"],
            "suite": "buildfile",
            "languages": ["starlark"],
            "tier": 1,
            "holdout": False,
            "gating": r["gating"],
        }
        if r["status"] != "pass":
            for k in ("input", "golden", "category", "detail", "kinds"):
                entry[k] = r[k]
            sig = (r["id"].split("/", 1)[0], r["category"], _buildtools_of(r["id"]))
            by_sig.setdefault(sig, []).append(cid)
        cases[cid] = entry
    rank, area = area_of(areas, {"source": "buildfile", "suite": "buildfile", "languages": ["starlark"]})
    groups = []
    for sig, members in sorted(by_sig.items()):
        members = sorted(members)
        groups.append(
            {
                "id": group_id(BUILDFILE_DIMS, list(sig)),
                "source": "buildfile",
                "dims": list(BUILDFILE_DIMS),
                "signature": list(sig),
                "size": len(members),
                "members": members,
                "suites": ["buildfile"],
                "languages": ["starlark"],
                "tiers": [1],
                "holdout": [],
                "gating": any(cases[m]["gating"] for m in members),
                "area": area,
                "rank": rank,
            }
        )
    return cases, groups


def groups_document(
    commit, engine, parity_results, parity_groups_json, corpus, buildfile_results, areas, output_dir=None, tier2=None
):
    """The groups document for one scored commit; see the module docstring.
    `output_dir` is where `run --keep-output` kept the cases' output, if it did.
    `tier2`, when tier 2 ran, is a dict of its `results`, `groups` (`groups
    --json` of those results), `meta` (`tier2_meta`), `repos` (the selected
    repository ids) and `output_dir`."""
    cases = parity_cases(parity_results, corpus, output_dir)
    groups = parity_groups(parity_groups_json, PARITY_DIMS, areas)
    if tier2 is not None:
        cases.update(parity_cases(tier2["results"], {}, tier2.get("output_dir"), tier2["meta"]))
        groups.extend(parity_groups(tier2["groups"], PARITY_DIMS, areas))
    if buildfile_results is not None:
        bcases, bgroups = buildfile_cases_and_groups(buildfile_results, areas)
        cases.update(bcases)
        groups.extend(bgroups)
    groups.sort(key=sort_key)
    return {
        "version": VERSION,
        "commit": commit,
        "engine": engine,
        "groups": groups,
        "cases": cases,
        "tier2_repos": sorted(tier2["repos"]) if tier2 is not None else [],
    }


def find_group(doc, gid):
    for g in doc["groups"]:
        if g["id"] == gid:
            return g
    raise LoopError("group %s is not in the groups document of %s" % (gid, doc.get("commit", "?")))


# State.


def empty_state():
    return {"version": VERSION, "groups": {}}


def load_state(path):
    if not os.path.exists(path):
        return empty_state()
    state = load_json(path)
    if state.get("version") != VERSION:
        raise LoopError("%s: unsupported state version %r" % (path, state.get("version")))
    return state


def entry_for(state, group):
    """The state entry of `group`, created empty if missing."""
    e = state["groups"].setdefault(
        group["id"],
        {
            "attempts": 0,
            "no_progress": 0,
            "last_outcome": "",
            "last_branch": "",
            "last_commit": "",
            "parked": False,
            "parked_digest": "",
            "analysis": "",
        },
    )
    e["dims"] = group["dims"]
    e["signature"] = group["signature"]
    return e


def is_reopened(entry, group):
    """Whether a parked group's member set has changed since it was parked."""
    return entry["parked"] and entry["parked_digest"] != members_digest(group["members"])


def record_attempt(state, group, outcome, progress, branch="", commit="", members=None):
    """Records one finished attempt on `group` in `state` (in place) and returns
    the group's entry. `members` is the group's member list after the attempt
    (default: the group's own). An attempt on a parked group unparks it: picking
    it again is only allowed once its members changed."""
    e = entry_for(state, group)
    members = group["members"] if members is None else members
    e["attempts"] += 1
    e["no_progress"] = 0 if progress else e["no_progress"] + 1
    e["last_outcome"] = outcome
    e["last_branch"] = branch
    e["last_commit"] = commit
    e["size"] = len(members)
    e["members_digest"] = members_digest(members)
    if e["parked"]:
        e["parked"] = False
        e["parked_digest"] = ""
    return e


def mark_parked(state, group, analysis_path):
    e = entry_for(state, group)
    e["parked"] = True
    e["parked_digest"] = members_digest(group["members"])
    e["size"] = len(group["members"])
    e["members_digest"] = e["parked_digest"]
    e["analysis"] = analysis_path
    return e


# Picking.


def pick(doc, state, n, window=1, exclude=()):
    """The next `n` groups to attempt, as the `pick` command prints them.

    Groups are taken in document order (`sort_key`), skipping:

    - parked groups whose member set has not changed (counted in `parked`);
    - groups due to be parked (listed in `to_park`);
    - groups in `exclude` (in flight) and groups sharing a member with one;
    - groups sharing a member with an already picked group,

    so parallel agents never work on the same case. Only the first `window`
    language areas that still have an eligible group are picked from, so the
    loop follows the plan's language order; 0 lifts the limit.
    """
    by_id = {g["id"]: g for g in doc["groups"]}
    busy = set()
    for gid in exclude:
        if gid in by_id:
            busy.update(by_id[gid]["members"])
    eligible, to_park, parked = [], [], 0
    for g in doc["groups"]:
        e = state["groups"].get(g["id"])
        reopened = False
        if e:
            if e["parked"]:
                if not is_reopened(e, g):
                    parked += 1
                    continue
                reopened = True
            elif e["no_progress"] >= PARK_AFTER:
                to_park.append(
                    {"id": g["id"], "signature": g["signature"], "attempts": e["attempts"], "no_progress": e["no_progress"]}
                )
                continue
        if g["id"] in exclude or busy & set(g["members"]):
            continue
        eligible.append((g, reopened, e))
    ranks = sorted({g["rank"] for g, _, _ in eligible})
    allowed = set(ranks if window == 0 else ranks[:window])
    picked = []
    for g, reopened, e in eligible:
        if len(picked) >= n:
            break
        if g["rank"] not in allowed or busy & set(g["members"]):
            continue
        busy.update(g["members"])
        picked.append(
            {
                "id": g["id"],
                "source": g["source"],
                "area": g["area"],
                "rank": g["rank"],
                "dims": g["dims"],
                "signature": g["signature"],
                "size": g["size"],
                "suites": g["suites"],
                "languages": g["languages"],
                "tiers": g["tiers"],
                "holdout": len(g["holdout"]),
                "gating": g["gating"],
                "attempt": (e["attempts"] if e else 0) + 1,
                "reopened": reopened,
            }
        )
    areas = sorted({(g["rank"], g["area"]) for g, _, _ in eligible if g["rank"] in allowed})
    return {
        "commit": doc.get("commit", ""),
        "window": [a for _, a in areas],
        "picked": picked,
        "to_park": to_park,
        "parked": parked,
        "excluded": sorted(set(exclude)),
    }


# Ratchet and progress, from structured results.


def base_passing(scoreboard, passing_txt, tier2_scoreboard=None, tier2_repos=()):
    """Case ids the target branch records as passing: scoreboard passes, the
    formatter's `passing.txt` (namespaced), and the tier-2 scoreboard's passes
    of the repositories in `tier2_repos`, the ones a score ran."""
    ids = {cid for cid, s in scoreboard.get("cases", {}).items() if s == "pass"}
    repos = set(tier2_repos)
    ids.update(
        cid
        for cid, s in (tier2_scoreboard or {}).get("cases", {}).items()
        if s == "pass" and cid.split("/", 1)[0] in repos
    )
    for line in passing_txt.splitlines():
        line = line.strip()
        if line and not line.startswith("#"):
            ids.add(BUILDFILE_PREFIX + line)
    return ids


def regressions(passing, doc):
    """Recorded passes that did not pass in `doc`, as `{"id", "status"}`, where a
    case that did not run at all has status `missing`."""
    out = []
    for cid in sorted(passing):
        status = doc["cases"].get(cid, {}).get("status", "missing")
        if status != "pass":
            out.append({"id": cid, "status": status})
    return out


def improvements(before_doc, after_doc):
    """Cases that did not pass in `before_doc` and pass in `after_doc`."""
    return sorted(
        cid
        for cid, c in after_doc["cases"].items()
        if c["status"] == "pass" and before_doc["cases"].get(cid, {}).get("status", "pass") != "pass"
    )


def progress(group, after_doc):
    """How an attempt changed `group`: the members that pass in `after_doc`, the
    sizes before and after, and the group's members afterwards."""
    fixed = [m for m in group["members"] if after_doc["cases"].get(m, {}).get("status") == "pass"]
    after = next((g for g in after_doc["groups"] if g["id"] == group["id"]), None)
    members = after["members"] if after else []
    return {"fixed": fixed, "before": group["size"], "after": len(members), "members": members}


# Parked write-ups.

_ISSUE_REF = re.compile(r"(github\.com/[^\s/]+/[^\s/]+/(issues|pull)/\d+)|((^|[\s(])#\d+\b)")


def issue_references(text):
    """Upstream issue or PR references in `text`, which loop files and commits
    must not carry."""
    return [m.group(0).strip() for m in _ISSUE_REF.finditer(text)]


def check_text(what, text):
    """Refuses text for a loop file that carries an em dash or an upstream issue
    reference."""
    if EM_DASH in text:
        raise LoopError("the %s contains an em dash; use a plain '-'" % what)
    refs = issue_references(text)
    if refs:
        raise LoopError("the %s references upstream issues: %s" % (what, ", ".join(refs)))


def parked_markdown(group, entry, analysis):
    """The `orion/parity/parked/<id>.md` write-up of a parked group."""
    check_text("analysis", analysis)
    sig = ", ".join("%s=%s" % (d, v) for d, v in zip(group["dims"], group["signature"]))
    lines = [
        "# Parked failure group %s" % group["id"],
        "",
        "- Signature: %s" % sig,
        "- Area: %s (rank %d), tiers %s" % (group["area"], group["rank"], ", ".join(map(str, group["tiers"])) or "-"),
        "- Members: %d" % group["size"],
        "- Attempts: %d, the last %d without progress; last outcome: %s"
        % (entry["attempts"], entry["no_progress"], entry["last_outcome"] or "-"),
        "",
        "The loop retries this group when its member set changes.",
        "",
        "## Members",
        "",
    ]
    lines += ["- `%s`" % m for m in group["members"]]
    lines += ["", "## Analysis", "", analysis.strip(), ""]
    return "\n".join(lines)
