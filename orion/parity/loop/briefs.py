"""Rendering the fix and review briefs, and scanning a fix branch's diff.

Templates are `briefs/fix.md` and `briefs/review.md`, with `{{name}}`
placeholders; rendering fails if a placeholder is left unfilled. Held-out
members of a group are only counted in a fix brief, never named or detailed,
since fixing agents see only pass or fail for them.

The scan reads `git diff -U0 <base>...<branch>` and reports, for every added
line outside the corpus data, each corpus token it mentions (a case id, a
distinctive case name, a fixture or formatter input path, a tier-2 repository)
and every em dash.
"""

import os
import re

import looplib

TEMPLATES = os.path.join(looplib.HERE, "briefs")
HAND_AUTHORED_SUITE = looplib.HAND_AUTHORED_SUITE
MAX_DETAILED = 20
MAX_MISMATCHES = 8

# Added lines under these paths are corpus data, not code, and are not scanned.
DATA_PREFIXES = (
    "orion/parity/fixtures/",
    "orion/parity/baselines/",
    "orion/parity/buildfile/buildtools/",
    "orion/parity/buildfile/corpus/",
    "orion/parity/buildfile/mutants/",
    "orion/parity/buildfile/regressions/",
    "orion/parity/parked/",
)
DATA_FILES = (
    "orion/parity/corpus.json",
    "orion/parity/repos.json",
    "orion/parity/repos.md",
    "orion/parity/select/candidates.json",
    "orion/parity/tier2/cases.json",
    "orion/parity/tier2/invocations.json",
    "orion/parity/tier2/kinds.json",
    "orion/parity/tier2/scoreboard.json",
    looplib.SCOREBOARD,
    looplib.PASSING,
    looplib.STATE,
)


def render(name, values):
    with open(os.path.join(TEMPLATES, name)) as f:
        text = f.read()
    for k, v in values.items():
        text = text.replace("{{%s}}" % k, str(v))
    left = sorted(set(re.findall(r"\{\{(\w+)\}\}", text)))
    if left:
        raise looplib.LoopError("%s: unfilled placeholders: %s" % (name, ", ".join(left)))
    return text


def signature_text(group):
    return ", ".join("%s=`%s`" % (d, v) for d, v in zip(group["dims"], group["signature"]))


def slot_names(group_id, attempt, session):
    """The branch (and slot) name and the agent id of one fix attempt."""
    branch = "orion-fix-%s-a%d" % (group_id, attempt)
    return branch, "%s-fix-%s-a%d" % (session, group_id, attempt)


def _case_lines(cid, case):
    if case["source"] == "buildfile":
        lines = [
            "- `%s`: input `%s`, expected `%s`" % (cid, case["input"], case["golden"] or "(must not parse)"),
            "  - %s: %s" % (case["category"], case["detail"] or "-"),
        ]
        if case.get("kinds"):
            lines.append("  - mutations: %s" % ", ".join(case["kinds"]))
        return lines
    if case.get("tier") == 2:
        lines = ["- `%s` (tier 2: %s)" % (cid, case.get("recipe", "?"))]
    else:
        lines = ["- `%s` (fixture `orion/parity/%s`)" % (cid, case.get("fixture", "?"))]
    if case.get("error"):
        lines.append("  - %s: %s" % (case["status"], case["error"]))
    ms = case.get("mismatches", [])
    for m in ms[:MAX_MISMATCHES]:
        parts = [m["shape"]] + ["%s=`%s`" % (k, m[k]) for k in ("path", "kind", "attr") if m.get(k)]
        lines.append("  - " + " ".join(parts))
    if len(ms) > MAX_MISMATCHES:
        lines.append("  - ... and %d more mismatches" % (len(ms) - MAX_MISMATCHES))
    for d in case.get("diffs", []):
        lines += ["", "  ```diff"] + ["  " + l for l in d["diff"].split("\n")] + ["  ```"]
    return lines


def cases_block(doc, group):
    held = set(group["holdout"])
    visible = [m for m in group["members"] if m not in held]
    out = ["### Cases", ""]
    for cid in visible[:MAX_DETAILED]:
        out += _case_lines(cid, doc["cases"].get(cid, {"source": "parity", "status": "?"}))
    if len(visible) > MAX_DETAILED:
        out += ["", "The other %d cases of the group:" % (len(visible) - MAX_DETAILED), ""]
        out += ["- `%s`" % m for m in visible[MAX_DETAILED:]]
    if held:
        out += ["", "%d held-out cases also fail in this group; they are not shown." % len(held)]
    return "\n".join(out)


def history_block(entry, reopened):
    if not entry:
        return "- Earlier attempts: none"
    lines = [
        "- Earlier attempts: %d (%d in a row without progress), last outcome `%s` on `%s`"
        % (entry["attempts"], entry["no_progress"], entry["last_outcome"] or "-", entry["last_branch"] or "-")
    ]
    if entry.get("analysis"):
        lines.append("- Parked analysis: `%s`; read it before you start" % entry["analysis"])
    if reopened:
        lines.append("- The group was parked and reopened because its cases changed")
    return "\n".join(lines)


def reproduce_block(group):
    if group["source"] == "buildfile":
        return "\n".join(
            [
                "```bash",
                "cargo test -q -p bazel-starlark --test corpus -- --nocapture",
                "```",
                "",
                "It prints failures by category with the first differing line. The",
                "golden file is `build.Format`'s output for the input; a case of another",
                "buildtools commit (`@<commit>` in its id) is checked against that",
                "commit's golden. The set format is in `orion/parity/buildfile/sets.py`.",
            ]
        )
    examples = [m for m in group["members"] if m not in set(group["holdout"])][:3]
    if 2 in group.get("tiers", []):
        return tier2_reproduce_block(examples)
    lines = ["```bash"]
    lines += ["cargo run -q -p orion-parity -- run --case %s --keep-output target/orion-parity/kept" % e for e in examples]
    lines += [
        "cargo run -q -p orion-parity -- groups --limit 0",
        "```",
        "",
        "`run` writes `target/orion-parity/results.json`, whose `mismatches` say",
        "where our output differs; with `--keep-output DIR` it also leaves each",
        "case's `expected/` and `actual/` trees and its stdout, stderr and exit code",
        "under `DIR/<case id>/`, so `diff -ru DIR/<id>/expected DIR/<id>/actual`",
        "shows every difference. The diffs above are the first few, truncated. The",
        "fixture's `*.out` files and `expected*.txt` are the reference's own expected",
        "output; every other file is input.",
    ]
    return "\n".join(lines)


def tier2_reproduce_block(examples):
    """How to rerun a tier-2 group: its visible example cases' repositories."""
    repos = sorted({e.split("/", 1)[0] for e in examples})
    lines = ["```bash"]
    lines += ["cargo run -q -p orion-parity -- tier2 fetch --repo %s" % r for r in repos]
    lines += [
        "cargo run -q -p orion-parity -- tier2 run --repo %s --keep-output target/orion-parity/kept2" % r
        for r in repos
    ]
    lines += [
        "cargo run -q -p orion-parity -- --results target/orion-parity/tier2.json groups --limit 0",
        "```",
        "",
        "Tier-2 cases run on an open-source repository pinned by commit, fetched",
        "into a cache outside this checkout, with one mutation from",
        "`orion/parity/tier2/cases.json` applied. The expected BUILD files are the",
        "checked-in ones, or the reference's output as a patch under",
        "`orion/parity/baselines/`. `--keep-output DIR` leaves each case's",
        "`expected/` and `actual/` versions of the files that differ under",
        "`DIR/<case id>/`. Fix the cause in Orion and minimise it into a tier-1",
        "case below; never edit the recipes or baselines.",
    ]
    return "\n".join(lines)


def fixture_hint(group):
    if group["source"] == "buildfile":
        return (
            "Add the minimised input to `orion/parity/buildfile/regressions/` and settle its "
            "golden and manifest row with `python3 -I orion/parity/buildfile/settle.py "
            "orion/parity/buildfile/regressions`, as the existing rows were."
        )
    return "\n".join(
        [
            "Add it as a case of the hand-authored suite, never of an imported one:",
            "",
            "   - Write the inputs (and `arguments.txt` if any) under",
            "     `orion/parity/fixtures/%s/<case>/`, as small as still shows the cause."
            % HAND_AUTHORED_SUITE,
            "   - Add its entry to `orion/parity/corpus.json`: id `%s/<case>`, tier 1,"
            % HAND_AUTHORED_SUITE,
            "     and the languages, reference, arguments and environment of the cases",
            "     it minimises, keeping the file sorted by tier and id.",
            "   - Settle its expected output with the pinned reference:",
            "     `cargo run -q -p orion-parity -- settle --case %s/<case>`" % HAND_AUTHORED_SUITE,
            "     (`--expect-exit-code N` when the reference must fail). Never write",
            "     `.out` or `expected*.txt` files yourself, and never copy them from our",
            "     own output; settle refuses if the reference cannot run the case.",
            "   - The case must fail before your fix and pass after it.",
        ]
    )


def fix_brief(doc, state, group_id, session, repo, agents_md, base="origin/orion"):
    group = looplib.find_group(doc, group_id)
    entry = state["groups"].get(group_id)
    attempt = (entry["attempts"] if entry else 0) + 1
    reopened = bool(entry) and looplib.is_reopened(entry, group)
    branch, agent_id = slot_names(group_id, attempt, session)
    values = {
        "agents_md": agents_md,
        "repo": repo,
        "branch": branch,
        "base": base,
        "agent_id": agent_id,
        "group_id": group_id,
        "attempt": attempt,
        "source": group["source"],
        "area": group["area"],
        "tiers": ", ".join(map(str, group["tiers"])) or "-",
        "signature": signature_text(group),
        "size": group["size"],
        "commit": doc.get("commit", ""),
        "history": history_block(entry, reopened),
        "cases": cases_block(doc, group),
        "reproduce": reproduce_block(group),
        "fixture_hint": fixture_hint(group),
    }
    return {"group": group_id, "branch": branch, "agent_id": agent_id, "attempt": attempt, "brief": render("fix.md", values)}


# The scan.


def corpus_tokens(corpus, repos, doc, group):
    """The tokens the scan looks for, each with why it is one: case ids and
    fixture paths of every corpus case, case names of 8 or more characters, the
    group's own case names of 4 or more, formatter inputs of the group, and the
    id, URL path and name of every tier-2 repository."""
    tokens = {}
    own = set(group["members"])
    for c in corpus.get("cases", []):
        tokens.setdefault(c["id"], "case id")
        fixture = c.get("source", {}).get("fixture")
        if fixture:
            tokens.setdefault("orion/parity/" + fixture, "fixture path")
            tokens.setdefault(fixture, "fixture path")
        name = c["id"].rsplit("/", 1)[-1]
        if len(name) >= 8 or (c["id"] in own and len(name) >= 4):
            tokens.setdefault(name, "case name" + (" (this group)" if c["id"] in own else ""))
    for m in group["members"]:
        case = doc["cases"].get(m, {})
        if case.get("source") == "buildfile":
            tokens.setdefault(m[len(looplib.BUILDFILE_PREFIX):], "formatter case id (this group)")
            if case.get("input"):
                tokens.setdefault(case["input"], "formatter input (this group)")
    for r in (repos or {}).get("repos", []):
        tokens.setdefault(r["id"], "tier-2 repository")
        path = r["url"].split("github.com/", 1)[-1]
        tokens.setdefault(path, "tier-2 repository")
        name = path.rsplit("/", 1)[-1]
        if len(name) >= 6:
            tokens.setdefault(name, "tier-2 repository")
    return tokens


def is_data(path):
    return path in DATA_FILES or path.startswith(DATA_PREFIXES) or "/testdata/" in path


def added_lines(diff):
    """(path, line number, text) of each added line of a `git diff -U0`."""
    path, line = None, 0
    for raw in diff.splitlines():
        if raw.startswith("+++ "):
            path = raw[6:] if raw.startswith("+++ b/") else None
        elif raw.startswith("@@"):
            m = re.match(r"@@ -\S+ \+(\d+)", raw)
            line = int(m.group(1)) if m else 0
        elif raw.startswith("+") and path is not None:
            yield path, line, raw[1:]
            line += 1


def scan(diff, tokens):
    """The scan of `diff` for `tokens`; see the module docstring."""
    pattern = None
    if tokens:
        alt = "|".join(re.escape(t) for t in sorted(tokens, key=len, reverse=True))
        pattern = re.compile(r"(?<![A-Za-z0-9_])(%s)(?![A-Za-z0-9_])" % alt)
    hits, dashes = [], []
    for path, line, text in added_lines(diff):
        if is_data(path):
            continue
        short = text.strip()[:160]
        if looplib.EM_DASH in text:
            dashes.append({"path": path, "line": line, "text": short})
        if pattern:
            for m in pattern.finditer(text):
                hits.append({"path": path, "line": line, "token": m.group(1), "why": tokens[m.group(1)], "text": short})
    return {"hits": hits, "em_dashes": dashes}


def scan_markdown(result):
    out = []
    if result["hits"]:
        out.append("Corpus tokens in added lines:")
        out.append("")
        for h in result["hits"]:
            out.append("- `%s:%d` %s `%s`: `%s`" % (h["path"], h["line"], h["why"], h["token"], h["text"]))
    else:
        out.append("No added line outside the corpus data mentions a corpus token.")
    out.append("")
    if result["em_dashes"]:
        out.append("Em dashes in added lines:")
        out.append("")
        for d in result["em_dashes"]:
            out.append("- `%s:%d`: `%s`" % (d["path"], d["line"], d["text"]))
    else:
        out.append("No em dashes in added lines.")
    return "\n".join(out)


def review_brief(doc, group_id, branch, scan_result, repo, agents_md, base="origin/orion"):
    group = looplib.find_group(doc, group_id)
    values = {
        "agents_md": agents_md,
        "repo": repo,
        "branch": branch,
        "base": base,
        "group_id": group_id,
        "signature": signature_text(group),
        "scan": scan_markdown(scan_result),
    }
    return {"group": group_id, "branch": branch, "brief": render("review.md", values)}
