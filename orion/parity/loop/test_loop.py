#!/usr/bin/env python3
"""Tests of the agent loop tooling: groups documents, picking, state, briefs,
the diff scan, time-bounded runs, and landing and publishing against a
temporary bare repository (never a real remote).

Run with `python3 -I orion/parity/loop/test_loop.py`; `orion/ci.sh` does. The
git tests set their own git configuration and identity through the
environment, so the host's git config does not apply.
"""

import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import briefs  # noqa: E402
import checks  # noqa: E402
import land  # noqa: E402
import loop  # noqa: E402
import looplib  # noqa: E402

def read(path):
    with open(path) as f:
        return f.read()


AREAS = [
    {"name": "formatter", "match": [{"source": "buildfile"}]},
    {"name": "core", "match": [{"suite": "core", "languages_none": ["visibility"]}]},
    {"name": "visibility", "match": [{"suite": "core", "languages_any": ["visibility"]}]},
    {"name": "go", "match": [{"suite": "go"}]},
]


def pgroup(gid, suite, members, languages=("go",), tiers=(1,), holdout=()):
    """An `orion-parity groups --json` entry."""
    return {
        "id": gid,
        "signature": [suite, "rule-missing", "-", "-"],
        "cases": len(members),
        "examples": members[:3],
        "members": list(members),
        "suites": [suite],
        "languages": ["+".join(languages)],
        "tiers": list(tiers),
        "holdout": list(holdout),
    }


def presult(cid, status, languages=("go",)):
    return {
        "id": cid,
        "suite": cid.split("/")[0],
        "languages": list(languages),
        "reference": "r",
        "status": status,
        "mismatches": [] if status == "pass" else [{"shape": "rule-missing", "path": "BUILD.bazel", "kind": "go_library"}],
        "directives": [],
        "millis": 0,
    }


def sample_doc():
    results = {
        "engine": "stub",
        "filtered": False,
        "cases": [
            presult("go/a", "fail"),
            presult("go/b", "fail"),
            presult("go/c", "pass"),
            presult("core/x", "fail", ("proto", "go")),
            presult("core/v", "fail", ("visibility",)),
            presult("go/h", "fail"),
        ],
    }
    corpus = {
        "cases": [
            {"id": "go/a", "tier": 1, "source": {"fixture": "fixtures/go/a"}},
            {"id": "go/b", "tier": 1, "source": {"fixture": "fixtures/go/b"}},
            {"id": "go/c", "tier": 1, "source": {"fixture": "fixtures/go/c"}},
            {"id": "core/x", "tier": 1, "source": {"fixture": "fixtures/core/x"}},
            {"id": "core/v", "tier": 1, "source": {"fixture": "fixtures/core/v"}},
            {"id": "go/h", "tier": 1, "source": {"fixture": "fixtures/go/h"}, "holdout": True},
        ]
    }
    groups = [
        pgroup("g-go-big", "go", ["go/a", "go/b"]),
        pgroup("g-go-a", "go", ["go/a"]),
        pgroup("g-go-held", "go", ["go/h"], holdout=["go/h"]),
        pgroup("g-core", "core", ["core/x"], ("proto", "go")),
        pgroup("g-vis", "core", ["core/v"], ("visibility",)),
    ]
    buildfile = {
        "cases": [
            {"id": "mutants/1/BUILD", "gating": True, "status": "fail", "category": "output differs (build)",
             "detail": "line 1", "input": "orion/parity/buildfile/mutants/1/BUILD.in",
             "golden": "orion/parity/buildfile/mutants/1/BUILD.golden", "kinds": ["quotes"]},
            {"id": "mutants/2/x.bzl@eaa4d125b423", "gating": False, "status": "fail", "category": "output differs (bzl)",
             "detail": "line 2", "input": "i", "golden": "g", "kinds": []},
            {"id": "buildtools/golden/001.golden->001.golden@bzl", "gating": True, "status": "pass", "category": "",
             "detail": "", "input": "i", "golden": "g", "kinds": []},
        ]
    }
    return looplib.groups_document("c0ffee", "stub", results, groups, corpus, buildfile, AREAS)


def tier2_doc():
    """A groups document with tier 1 and the tier-2 cases of two repositories,
    one held out, as `Checks.score` builds it."""
    base = sample_doc()
    manifest = {
        "repos": [
            {"id": "r-open", "commit": "a" * 40, "cases": [
                {"id": "r-open/noop", "mutation": "noop"},
                {"id": "r-open/remove-rules/pkg/BUILD.bazel", "mutation": "remove-rules", "path": "pkg/BUILD.bazel"},
            ]},
            {"id": "r-held", "commit": "b" * 40, "cases": [
                {"id": "r-held/regenerate", "mutation": "regenerate"},
            ]},
        ]
    }
    repos = {"repos": [
        {"id": "r-open", "url": "https://github.com/o/r-open"},
        {"id": "r-held", "url": "https://github.com/o/r-held", "holdout": True},
    ]}
    meta = looplib.tier2_meta(manifest, repos)
    results = {"engine": "stub", "filtered": True, "cases": [
        presult("r-open/noop", "pass"),
        presult("r-open/remove-rules/pkg/BUILD.bazel", "fail"),
        presult("r-held/regenerate", "fail"),
    ]}
    groups = [pgroup("g-t2-go", "go", ["r-held/regenerate", "r-open/remove-rules/pkg/BUILD.bazel"],
                     tiers=(2,), holdout=["r-held/regenerate"])]
    groups[0]["suites"] = ["r-held", "r-open"]
    tier2 = {"results": results, "groups": groups, "meta": meta, "repos": ["r-open"], "output_dir": None}
    areas = [dict(a, match=list(a["match"])) for a in AREAS]
    areas[2]["match"].append({"tier": 2, "languages_any": ["visibility"]})
    areas[3]["match"].append({"tier": 2, "languages_any": ["go"]})
    return looplib.groups_document(
        base["commit"], "stub",
        {"engine": "stub", "filtered": False, "cases": [presult("go/a", "fail"), presult("go/b", "fail")]},
        [pgroup("g-go-big", "go", ["go/a", "go/b"])],
        {"cases": [{"id": "go/a", "tier": 1, "source": {"fixture": "fixtures/go/a"}},
                   {"id": "go/b", "tier": 1, "source": {"fixture": "fixtures/go/b"}}]},
        None, areas, tier2=tier2,
    )


class Tier2Test(unittest.TestCase):
    def test_selection_and_recorded_passes(self):
        repos = {"repos": [
            {"id": "t", "tags": ["size:tiny"]},
            {"id": "s", "tags": ["size:small"]},
            {"id": "h", "tags": ["size:small"], "holdout": True},
            {"id": "m", "tags": ["size:medium"]},
        ]}
        self.assertEqual(looplib.tier2_selected(repos, "pr"), ["s", "t"])
        self.assertEqual(looplib.tier2_selected(repos, "all"), ["h", "m", "s", "t"])
        self.assertEqual(looplib.tier2_selected(repos, "none"), [])
        passing = looplib.base_passing(
            {"cases": {"go/a": "pass", "go/b": "fail"}}, "x/1\n",
            {"cases": {"t/noop": "pass", "t/x": "fail", "m/noop": "pass"}}, ["t", "s"],
        )
        self.assertEqual(passing, {"go/a", "buildfile/x/1", "t/noop"})
        self.assertEqual(looplib.base_passing({}, "", {"cases": {"t/noop": "pass"}}), set())

    def test_tier_two_cases_rank_in_their_last_language_area(self):
        areas = [dict(a, match=list(a["match"])) for a in AREAS]
        areas[2]["match"].append({"tier": 2, "languages_any": ["visibility"]})
        areas[3]["match"].append({"tier": 2, "languages_any": ["go"]})
        case = {"source": "parity", "suite": "some-repo", "languages": ["visibility", "go"], "tier": 2}
        self.assertEqual(looplib.area_of(areas, case), (4, "go"))
        self.assertEqual(looplib.area_of(areas, dict(case, tier=1)), (5, "unordered"))
        self.assertEqual(looplib.area_of(areas, {"source": "parity", "suite": "core", "languages": ["go"]}), (2, "core"))

    def test_meta_marks_tier_holdout_and_recipe(self):
        meta = looplib.tier2_meta(
            {"repos": [{"id": "r", "commit": "c" * 40, "cases": [
                {"id": "r/blank-attributes/a/BUILD", "mutation": "blank-attributes", "path": "a/BUILD"}]}]},
            {"repos": [{"id": "r", "holdout": True}]},
        )
        self.assertEqual(meta["r/blank-attributes/a/BUILD"], {
            "tier": 2, "holdout": True, "recipe": "r at cccccccccccc: blank-attributes of a/BUILD"})
        self.assertEqual(looplib.tier2_meta(None, None), {})
        meta = looplib.tier2_meta(
            {"repos": [{"id": "r", "commit": "c" * 40, "cases": [
                {"id": "r/fuzz/s1-2", "mutation": "fuzz", "path": "s1-2"}]}]},
            {"repos": [{"id": "r"}]},
        )
        self.assertEqual(meta["r/fuzz/s1-2"], {
            "tier": 3, "holdout": False,
            "recipe": "r at cccccccccccc: fuzz input orion/parity/tier3/r/s1-2.patch"})
        areas = [{"name": "go", "match": [{"tier": 2, "languages_any": ["go"]}]}]
        self.assertEqual(looplib.area_of(areas, {"source": "parity", "suite": "r", "languages": ["go"], "tier": 3}),
                         (1, "go"))

    def test_document_carries_tier_two_cases_after_tier_one(self):
        doc = tier2_doc()
        self.assertEqual([g["id"] for g in doc["groups"]], ["g-go-big", "g-t2-go"])
        t2 = looplib.find_group(doc, "g-t2-go")
        self.assertEqual((t2["tiers"], t2["holdout"], t2["area"]), ([2], ["r-held/regenerate"], "go"))
        case = doc["cases"]["r-open/remove-rules/pkg/BUILD.bazel"]
        self.assertEqual((case["tier"], case["holdout"]), (2, False))
        self.assertEqual(case["recipe"], "r-open at " + "a" * 12 + ": remove-rules of pkg/BUILD.bazel")
        self.assertNotIn("fixture", case)
        self.assertTrue(doc["cases"]["r-held/regenerate"]["holdout"])
        self.assertEqual(doc["cases"]["r-open/noop"]["status"], "pass")
        self.assertEqual(doc["tier2_repos"], ["r-open"])
        self.assertEqual(sample_doc()["tier2_repos"], [])

    def test_pick_sees_tier_two_after_tier_one(self):
        doc = tier2_doc()
        picked = looplib.pick(doc, looplib.empty_state(), 4, window=0)["picked"]
        self.assertEqual([(g["id"], g["tiers"], g["holdout"]) for g in picked], [("g-go-big", [1], 0), ("g-t2-go", [2], 1)])

    def test_fix_brief_counts_held_out_tier_two_cases_only(self):
        doc = tier2_doc()
        b = briefs.fix_brief(doc, looplib.empty_state(), "g-t2-go", "s", "/r", "/a")["brief"]
        self.assertIn("`r-open/remove-rules/pkg/BUILD.bazel` (tier 2: r-open at", b)
        self.assertIn("tier2 run --repo r-open --keep-output", b)
        self.assertIn("1 held-out cases also fail", b)
        self.assertNotIn("r-held", b)

    def test_score_selection(self):
        self.assertEqual(checks.Checks().tier2, "pr")
        self.assertEqual(checks.TIER2_SELECTIONS["pr"], ["--size", "tiny,small", "--no-holdout"])
        self.assertIsNone(checks.Checks(tier2="none").score_tier2("/nonexistent", "/nonexistent/keep"))
        with self.assertRaises(looplib.LoopError):
            checks.Checks(tier2="some")
        args = loop.parser().parse_args(["score", "--tier2", "all"])
        self.assertEqual(loop.make_checks(args).tier2, "all")
        self.assertEqual(loop.parser().parse_args(["score"]).tier2, "pr")


class GroupsTest(unittest.TestCase):
    def test_group_id_matches_orion_parity(self):
        # The same value crates/orion-parity's group_id test expects.
        self.assertEqual(looplib.group_id(["suite", "shape"], ["go", "rule-missing"]), "f03298bafe431d1f")

    def test_document_orders_by_area_tier_holdout_gating_and_size(self):
        doc = sample_doc()
        order = [(g["area"], g["id"] if g["source"] == "parity" else g["signature"][2]) for g in doc["groups"]]
        self.assertEqual(
            order,
            [
                ("formatter", looplib.DEFAULT_BUILDTOOLS),
                ("formatter", "eaa4d125b423"),
                ("core", "g-core"),
                ("visibility", "g-vis"),
                ("go", "g-go-big"),
                ("go", "g-go-a"),
                ("go", "g-go-held"),
            ],
        )
        fmt = doc["groups"][0]
        self.assertEqual(fmt["members"], ["buildfile/mutants/1/BUILD"])
        self.assertEqual(fmt["id"], looplib.group_id(looplib.BUILDFILE_DIMS, fmt["signature"]))
        self.assertTrue(fmt["gating"])
        self.assertFalse(doc["groups"][1]["gating"])
        self.assertEqual(doc["cases"]["buildfile/buildtools/golden/001.golden->001.golden@bzl"]["status"], "pass")
        self.assertEqual(doc["cases"]["go/a"]["fixture"], "fixtures/go/a")
        self.assertNotIn("fixture", doc["cases"]["go/c"])

    def test_unmatched_cases_rank_last(self):
        self.assertEqual(looplib.area_of(AREAS, {"source": "parity", "suite": "kotlin", "languages": ["kotlin"]}), (5, "unordered"))


class PickTest(unittest.TestCase):
    def ids(self, out):
        return [p["id"] if p["source"] == "parity" else p["signature"][2] for p in out["picked"]]

    def test_window_follows_language_order(self):
        doc = sample_doc()
        state = looplib.empty_state()
        self.assertEqual(self.ids(looplib.pick(doc, state, 5)), [looplib.DEFAULT_BUILDTOOLS, "eaa4d125b423"])
        out = looplib.pick(doc, state, 10, window=0)
        self.assertEqual(self.ids(out)[2:], ["g-core", "g-vis", "g-go-big", "g-go-held"])
        self.assertEqual(out["window"], ["formatter", "core", "visibility", "go"])

    def test_overlapping_and_excluded_groups_are_skipped(self):
        doc = sample_doc()
        state = looplib.empty_state()
        out = looplib.pick(doc, state, 10, window=0, exclude=["g-go-big"])
        self.assertNotIn("g-go-big", self.ids(out))
        self.assertNotIn("g-go-a", self.ids(out), "shares go/a with an in-flight group")
        self.assertEqual(out["excluded"], ["g-go-big"])

    def test_window_skips_areas_blocked_by_in_flight_groups(self):
        doc = sample_doc()
        fmt = [g["id"] for g in doc["groups"] if g["area"] == "formatter"]
        out = looplib.pick(doc, looplib.empty_state(), 10, exclude=fmt + ["g-go-big"])
        self.assertEqual((out["window"], self.ids(out)), (["core"], ["g-core"]))

    def test_parking(self):
        doc = sample_doc()
        group = looplib.find_group(doc, "g-core")
        state = looplib.empty_state()
        for _ in range(looplib.PARK_AFTER):
            looplib.record_attempt(state, group, "no-fix", False)
        out = looplib.pick(doc, state, 10, window=0)
        self.assertNotIn("g-core", self.ids(out))
        self.assertEqual([p["id"] for p in out["to_park"]], ["g-core"])

        looplib.mark_parked(state, group, "orion/parity/parked/g-core.md")
        out = looplib.pick(doc, state, 10, window=0)
        self.assertNotIn("g-core", self.ids(out))
        self.assertEqual((out["parked"], out["to_park"]), (1, []))

        group["members"] = ["core/x", "core/y"]
        out = looplib.pick(doc, state, 10, window=0)
        picked = [p for p in out["picked"] if p["id"] == "g-core"]
        self.assertTrue(picked and picked[0]["reopened"])
        self.assertEqual(picked[0]["attempt"], looplib.PARK_AFTER + 1)

        e = looplib.record_attempt(state, group, "landed", True)
        self.assertEqual((e["parked"], e["no_progress"], e["attempts"]), (False, 0, looplib.PARK_AFTER + 1))


class RatchetTest(unittest.TestCase):
    def test_regressions_improvements_and_progress(self):
        before = sample_doc()
        after = json.loads(json.dumps(before))
        after["cases"]["go/a"]["status"] = "pass"
        after["cases"]["go/c"]["status"] = "fail"
        del after["cases"]["core/x"]
        after["groups"] = [g for g in after["groups"] if g["id"] != "g-go-a"]
        big = next(g for g in after["groups"] if g["id"] == "g-go-big")
        big["members"], big["size"] = ["go/b"], 1

        passing = looplib.base_passing(
            {"cases": {"go/c": "pass", "core/x": "pass", "go/a": "fail"}},
            "# header\nbuildtools/golden/001.golden->001.golden@bzl\n",
        )
        self.assertEqual(
            looplib.regressions(passing, after),
            [{"id": "core/x", "status": "missing"}, {"id": "go/c", "status": "fail"}],
        )
        self.assertEqual(looplib.improvements(before, after), ["go/a"])
        p = looplib.progress(looplib.find_group(before, "g-go-big"), after)
        self.assertEqual((p["fixed"], p["before"], p["after"], p["members"]), (["go/a"], 2, 1, ["go/b"]))
        p = looplib.progress(looplib.find_group(before, "g-go-a"), after)
        self.assertEqual((p["fixed"], p["after"]), (["go/a"], 0))

    def test_parked_markdown_refuses_dashes_and_issue_refs(self):
        doc = sample_doc()
        group = looplib.find_group(doc, "g-core")
        entry = looplib.entry_for(looplib.empty_state(), group)
        text = looplib.parked_markdown(group, entry, "The cause is X.")
        self.assertIn("# Parked failure group g-core", text)
        self.assertIn("- `core/x`", text)
        for bad in ("a %s b" % looplib.EM_DASH, "see #123", "https://github.com/o/r/issues/4"):
            with self.assertRaises(looplib.LoopError):
                looplib.parked_markdown(group, entry, bad)


class DiffTest(unittest.TestCase):
    def test_case_diffs(self):
        with tempfile.TemporaryDirectory() as d:
            base = os.path.join(d, "s/a")
            for rel, text in [
                ("expected/BUILD.bazel", "x(\n    name = \"a\",\n)\n"),
                ("actual/BUILD.bazel", "x(\n    name = \"b\",\n)\n"),
                ("expected/sub/BUILD", "y()\n"),
                ("expected/long/BUILD", "".join("l%d\n" % i for i in range(100))),
                ("actual/long/BUILD", ""),
                ("expected_stderr.txt", "boom\n"),
                ("stderr.txt", ""),
            ]:
                os.makedirs(os.path.dirname(os.path.join(base, rel)), exist_ok=True)
                with open(os.path.join(base, rel), "w") as f:
                    f.write(text)
            ms = [
                {"shape": "attr-differs", "path": "BUILD.bazel"},
                {"shape": "attr-extra", "path": "BUILD.bazel"},
                {"shape": "file-missing", "path": "sub/BUILD"},
                {"shape": "rule-missing", "path": "long/BUILD"},
                {"shape": "rule-missing", "path": "more/BUILD"},
            ]
            diffs = looplib.case_diffs(d, "s/a", ms)
            self.assertEqual([x["path"] for x in diffs], ["BUILD.bazel", "sub/BUILD", "long/BUILD", ""])
            self.assertIn('-    name = "a",\n+    name = "b",', diffs[0]["diff"])
            self.assertTrue(diffs[0]["diff"].startswith("--- expected/BUILD.bazel\n+++ actual/BUILD.bazel"))
            self.assertIn("+++ /dev/null", diffs[1]["diff"])
            self.assertEqual(len(diffs[2]["diff"].split("\n")), looplib.MAX_DIFF_LINES + 1)
            self.assertTrue(diffs[2]["diff"].endswith("more lines"))
            self.assertEqual(diffs[3]["diff"], "... 1 more files differ")
            diffs = looplib.case_diffs(d, "s/a", [{"shape": "exit-code", "attr": "1->0"}])
            self.assertEqual(diffs[0]["path"], "stderr")
            self.assertIn("--- expected_stderr.txt\n+++ stderr.txt", diffs[0]["diff"])
            self.assertIn("-boom", diffs[0]["diff"])

    def test_engine_setting_reaches_every_command(self):
        saved = os.environ.pop(checks.ENGINE_ENV, None)
        try:
            self.assertNotIn(checks.ENGINE_ENV, checks.Checks()._env())
            self.assertEqual(checks.Checks(engine="orion")._env(X="1")[checks.ENGINE_ENV], "orion")
        finally:
            if saved is not None:
                os.environ[checks.ENGINE_ENV] = saved


class BriefTest(unittest.TestCase):
    def test_fix_brief(self):
        doc = sample_doc()
        state = looplib.empty_state()
        out = briefs.fix_brief(doc, state, "g-go-big", "sess", "/repo", "/x/AGENTS.md")
        self.assertEqual((out["branch"], out["agent_id"], out["attempt"]), ("orion-fix-g-go-big-a1", "sess-fix-g-go-big-a1", 1))
        b = out["brief"]
        self.assertIn("aspect worktree add orion-fix-g-go-big-a1 --create=origin/orion --agent-id=sess-fix-g-go-big-a1", b)
        self.assertIn("`go/a` (fixture `orion/parity/fixtures/go/a`)", b)
        self.assertIn("rule-missing path=`BUILD.bazel` kind=`go_library`", b)
        self.assertIn("/x/AGENTS.md", b)
        self.assertIn("settle --case orion-regressions/<case>", b)
        self.assertNotIn("{{", b)

    def test_fix_brief_shows_diffs(self):
        doc = sample_doc()
        doc["cases"]["go/a"]["diffs"] = [{"path": "BUILD.bazel", "diff": "--- expected/BUILD.bazel\n+++ actual/BUILD.bazel\n-a\n+b"}]
        b = briefs.fix_brief(doc, looplib.empty_state(), "g-go-big", "s", "/r", "/a")["brief"]
        self.assertIn("  ```diff\n  --- expected/BUILD.bazel\n  +++ actual/BUILD.bazel\n  -a\n  +b\n  ```", b)

    def test_fix_brief_hides_holdout_and_shows_history(self):
        doc = sample_doc()
        state = looplib.empty_state()
        looplib.record_attempt(state, looplib.find_group(doc, "g-go-held"), "no-fix", False, "orion-fix-g-go-held-a1")
        b = briefs.fix_brief(doc, state, "g-go-held", "s", "/r", "/a")
        self.assertEqual(b["attempt"], 2)
        self.assertNotIn("go/h", b["brief"])
        self.assertIn("1 held-out cases also fail", b["brief"])
        self.assertIn("last outcome `no-fix` on `orion-fix-g-go-held-a1`", b["brief"])

    def test_unfilled_placeholders_fail(self):
        with self.assertRaises(looplib.LoopError):
            briefs.render("review.md", {"branch": "b"})

    def test_scan(self):
        doc = sample_doc()
        corpus = {"cases": [{"id": "go/a_long_case", "source": {"fixture": "fixtures/go/a_long_case"}},
                            {"id": "go/a", "source": {"fixture": "fixtures/go/a"}}]}
        repos = {"repos": [{"id": "o-rules_thing", "url": "https://github.com/o/rules_thing"}]}
        tokens = briefs.corpus_tokens(corpus, repos, doc, looplib.find_group(doc, "g-go-big"))
        diff = "\n".join([
            "diff --git a/crates/x/src/lib.rs b/crates/x/src/lib.rs",
            "+++ b/crates/x/src/lib.rs",
            "@@ -1,0 +10,3 @@",
            '+if name == "a_long_case" { skip() }',
            "+let ok = a_long_case_helper; // %s note" % looplib.EM_DASH,
            '+let repo = "o/rules_thing";',
            "+++ b/orion/parity/fixtures/go/a_long_case/BUILD.bazel.in",
            "@@ -0,0 +1 @@",
            "+# a_long_case %s" % looplib.EM_DASH,
        ])
        r = briefs.scan(diff, tokens)
        self.assertEqual(
            [(h["path"], h["line"], h["token"]) for h in r["hits"]],
            [("crates/x/src/lib.rs", 10, "a_long_case"), ("crates/x/src/lib.rs", 12, "o/rules_thing")],
        )
        self.assertEqual([(d["path"], d["line"]) for d in r["em_dashes"]], [("crates/x/src/lib.rs", 11)])
        self.assertIn("a_long_case", briefs.scan_markdown(r))


class BoundedTest(unittest.TestCase):
    def test_timeout_kills_the_process_group(self):
        with tempfile.TemporaryDirectory() as d:
            pidfile = os.path.join(d, "pid")
            start = time.monotonic()
            with self.assertRaises(checks.Timeout):
                checks.run_bounded(["sh", "-c", "sleep 60 & echo $! > %s; wait" % pidfile], d, 1, os.path.join(d, "log"))
            self.assertLess(time.monotonic() - start, 30)
            pid = int(read(pidfile))
            for _ in range(50):
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.1)
            else:
                self.fail("the grandchild %d survived" % pid)

    def test_stdout_and_log_split(self):
        with tempfile.TemporaryDirectory() as d:
            code = checks.run_bounded(["sh", "-c", "echo out; echo err >&2; exit 3"], d, 10, os.path.join(d, "log"), stdout_path=os.path.join(d, "out"))
            self.assertEqual(code, 3)
            self.assertEqual(read(os.path.join(d, "out")), "out\n")
            self.assertEqual(read(os.path.join(d, "log")), "err\n")


# Landing against a temporary bare repository.

GIT_ENV = {
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
    "GIT_AUTHOR_NAME": "Loop Test",
    "GIT_AUTHOR_EMAIL": "loop@example.com",
    "GIT_COMMITTER_NAME": "Loop Test",
    "GIT_COMMITTER_EMAIL": "loop@example.com",
    "GIT_TERMINAL_PROMPT": "0",
}

GROUPS = {"G": ["s/a", "s/b"]}


TIER2_REPOS = ("r1", "r9")


def fake_doc(statuses, commit="", tier2_repos=("r1",)):
    """A groups document from case statuses; ids of `TIER2_REPOS` are tier 2,
    and `tier2_repos` the tier-2 repositories it says were scored."""
    cases = {}
    for cid, s in statuses.items():
        tier = 2 if cid.split("/", 1)[0] in TIER2_REPOS else 1
        cases[cid] = {"source": "parity", "status": s, "tier": tier, "holdout": False}
    groups = []
    for gid, members in GROUPS.items():
        failing = [m for m in members if statuses.get(m) != "pass"]
        if failing:
            groups.append({"id": gid, "source": "parity", "dims": ["suite"], "signature": ["s"], "size": len(failing),
                           "members": failing, "suites": ["s"], "languages": ["go"], "tiers": [1], "holdout": [],
                           "gating": True, "area": "go", "rank": 1})
    return {"version": 1, "commit": commit, "engine": "fake", "groups": groups, "cases": cases,
            "tier2_repos": sorted(tier2_repos)}


class FakeChecks:
    """Scores from `status.json` in the checkout; `ci` fails when `ci_fail`
    exists there, and calls `on_ci` (with the call count) first."""

    def __init__(self, on_ci=None, tier2_repos=("r1",)):
        self.on_ci = on_ci
        self.ci_calls = 0
        self.settled = []
        self.tier2_repos = tier2_repos

    def _statuses(self, root):
        with open(os.path.join(root, "status.json")) as f:
            return json.load(f)

    def score(self, root, commit, out=None):
        return fake_doc(self._statuses(root), commit, self.tier2_repos)

    def update_ratchets(self, root):
        """Rewrites the tier-1 scoreboard, and the scored tier-2 repositories'
        cases in the tier-2 one, as `tier2 run --update-scoreboard` does."""
        statuses = self._statuses(root)
        score = lambda s: "pass" if s == "pass" else "fail"  # noqa: E731
        board = {"cases": {c: score(s) for c, s in statuses.items() if c.split("/", 1)[0] not in TIER2_REPOS}}
        looplib.write_json(os.path.join(root, looplib.SCOREBOARD), board)
        path = os.path.join(root, looplib.TIER2_SCOREBOARD)
        tier2 = looplib.load_json(path) if os.path.exists(path) else {"cases": {}}
        for c, s in statuses.items():
            if c.split("/", 1)[0] in self.tier2_repos:
                tier2["cases"][c] = score(s)
        looplib.write_json(path, tier2)

    def settle(self, root, case_id, expect_exit_code):
        """Writes `ref` as the case's expected BUILD file, as the reference
        would; fails when `settle_fail` exists in the checkout."""
        self.settled.append((case_id, expect_exit_code))
        if os.path.exists(os.path.join(root, "settle_fail")):
            return False, os.path.join(root, "settle.log")
        with open(os.path.join(root, looplib.CORPUS)) as f:
            case = next(c for c in json.load(f)["cases"] if c["id"] == case_id)
        with open(os.path.join(root, "orion/parity", case["source"]["fixture"], "BUILD.out"), "w") as f:
            f.write("ref\n")
        return True, os.path.join(root, "settle.log")

    def ci(self, root):
        self.ci_calls += 1
        if self.on_ci:
            self.on_ci(self.ci_calls)
        return not os.path.exists(os.path.join(root, "ci_fail")), os.path.join(root, "ci.log")


class LandTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        self.saved_env = {k: os.environ.get(k) for k in GIT_ENV}
        os.environ.update(GIT_ENV)
        self.remote = os.path.join(self.dir, "remote.git")
        self.sh("git", "init", "--quiet", "--bare", self.remote)
        seed = self.clone("seed")
        self.write(seed, "status.json", {"s/a": "fail", "s/b": "fail", "s/c": "pass"})
        self.write(seed, looplib.SCOREBOARD, {"cases": {"s/a": "fail", "s/b": "fail", "s/c": "pass"}})
        self.write(seed, looplib.TIER2_SCOREBOARD, {"cases": {}})
        self.write(seed, looplib.PASSING, "# passing\n")
        self.write(seed, looplib.STATE, looplib.empty_state())
        self.write(seed, "src.txt", "one\ntwo\n")
        self.write(seed, looplib.CORPUS, {"cases": [
            {"id": "orion-regressions/r", "source": {"fixture": "fixtures/orion-regressions/r"}},
            {"id": "gazelle-go/x", "source": {"fixture": "fixtures/gazelle-go/x"}},
        ]})
        self.commit(seed, "chore: seed")
        self.sh("git", "push", "--quiet", "origin", "HEAD:refs/heads/orion", cwd=seed)
        self.lander_dir = self.clone("lander")
        self.sh("git", "checkout", "--quiet", "-b", "orion-land", "--no-track", "origin/orion", cwd=self.lander_dir)
        self.before = fake_doc({"s/a": "fail", "s/b": "fail", "s/c": "pass"})

    def tearDown(self):
        for k, v in self.saved_env.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v
        self.tmp.cleanup()

    def sh(self, *cmd, cwd=None):
        return subprocess.run(cmd, cwd=cwd or self.dir, check=True, capture_output=True, text=True).stdout.strip()

    def clone(self, name):
        path = os.path.join(self.dir, name)
        self.sh("git", "clone", "--quiet", self.remote, path)
        return path

    def write(self, root, rel, value):
        path = os.path.join(root, rel)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(value if isinstance(value, str) else looplib.dump_json(value))

    def commit(self, root, message):
        self.sh("git", "add", "-A", cwd=root)
        self.sh("git", "commit", "--quiet", "-m", message, cwd=root)

    def fix_branch(self, statuses=None, src=None, extra=None, message="fix(orion): fix a"):
        """Commits a fix on branch `fix` in the lander's clone, as a fixing agent
        does in its own slot, and leaves the lander on its land branch."""
        d = self.lander_dir
        self.sh("git", "checkout", "--quiet", "-b", "fix", "origin/orion", cwd=d)
        if statuses:
            self.write(d, "status.json", statuses)
        if src:
            self.write(d, "src.txt", src)
        for rel, value in (extra or {}).items():
            self.write(d, rel, value)
        self.commit(d, message)
        self.sh("git", "checkout", "--quiet", "orion-land", cwd=d)
        return self.sh("git", "rev-parse", "fix", cwd=d)

    def push_from_elsewhere(self, rel, value, message="feat: elsewhere"):
        other = os.path.join(self.dir, "other")
        if not os.path.exists(other):
            self.sh("git", "clone", "--quiet", "--branch", "orion", self.remote, other)
        self.sh("git", "pull", "--quiet", "--ff-only", "origin", "orion", cwd=other)
        self.write(other, rel, value)
        self.commit(other, message)
        self.sh("git", "push", "--quiet", "origin", "HEAD:refs/heads/orion", cwd=other)

    def remote_show(self, path):
        return self.sh("git", "--git-dir", self.remote, "show", "orion:" + path)

    def remote_log(self):
        return self.sh("git", "--git-dir", self.remote, "log", "--format=%s", "orion").splitlines()

    def lander(self, fake=None, retries=3):
        return land.Lander(self.lander_dir, retries=retries, checks=fake or FakeChecks())

    def assert_clean_on_tip(self):
        self.assertEqual(self.sh("git", "branch", "--show-current", cwd=self.lander_dir), "orion-land")
        self.assertEqual(self.sh("git", "status", "--porcelain", cwd=self.lander_dir), "")
        self.assertEqual(
            self.sh("git", "rev-parse", "HEAD", cwd=self.lander_dir),
            self.sh("git", "--git-dir", self.remote, "rev-parse", "orion"),
        )

    def test_lands_and_records_progress(self):
        fix_sha = self.fix_branch({"s/a": "pass", "s/b": "fail", "s/c": "pass"}, src="one\nTWO\n")
        r = self.lander().land("fix", self.before, ["G"])
        self.assertEqual(r["status"], "landed", r)
        self.assertEqual(self.remote_log()[:2], ["chore(orion): record parity after fix", "fix(orion): fix a"])
        self.assertEqual(json.loads(self.remote_show(looplib.SCOREBOARD))["cases"]["s/a"], "pass")
        entry = json.loads(self.remote_show(looplib.STATE))["groups"]["G"]
        self.assertEqual((entry["attempts"], entry["no_progress"], entry["last_outcome"], entry["size"]), (1, 0, "landed", 1))
        self.assertEqual(r["groups"]["G"], {"fixed": ["s/a"], "before": 2, "after": 1, "no_progress": 0, "to_park": False})
        self.assertEqual(r["improvements"], ["s/a"])
        self.assertEqual(r["commit"], self.sh("git", "--git-dir", self.remote, "rev-parse", "orion"))
        self.assertEqual(self.sh("git", "rev-parse", "fix", cwd=self.lander_dir), fix_sha, "the fix branch is not moved")
        self.assert_clean_on_tip()

    def test_landing_without_progress_counts_towards_parking(self):
        self.fix_branch(src="one\nthree\n")
        r = self.lander().land("fix", self.before, ["G"])
        self.assertEqual(r["status"], "landed", r)
        self.assertEqual(r["groups"]["G"]["no_progress"], 1)
        entry = json.loads(self.remote_show(looplib.STATE))["groups"]["G"]
        self.assertEqual(entry["last_outcome"], "landed-no-progress")

    def test_hand_authored_cases_must_be_settled_by_the_reference(self):
        fixture = "orion/parity/fixtures/orion-regressions/r/"
        self.fix_branch(src="one\nTWO\n", extra={fixture + "BUILD.in": "", fixture + "BUILD.out": "mine\n"})
        fake = FakeChecks()
        r = self.lander(fake).land("fix")
        self.assertEqual(r["status"], "unsettled", r)
        self.assertEqual(r["problems"][0]["id"], "orion-regressions/r")
        self.assertEqual(r["problems"][0]["files"], [fixture + "BUILD.out"])
        self.assertEqual(fake.settled, [("orion-regressions/r", 0)])
        self.assert_clean_on_tip()

        self.sh("git", "branch", "-D", "fix", cwd=self.lander_dir)
        self.fix_branch(
            src="one\nTWO\n",
            extra={fixture + "BUILD.in": "", fixture + "BUILD.out": "ref\n", fixture + "expectedExitCode.txt": "1\n"},
        )
        fake = FakeChecks()
        r = self.lander(fake).land("fix")
        self.assertEqual(r["status"], "landed", r)
        self.assertEqual(fake.settled, [("orion-regressions/r", 1)])

    def test_unchanged_hand_authored_cases_and_imported_fixtures_are_not_settled(self):
        self.fix_branch(src="one\nTWO\n", extra={"orion/parity/fixtures/gazelle-go/x/BUILD.out": "x\n"})
        fake = FakeChecks()
        self.assertEqual(self.lander(fake).land("fix")["status"], "landed")
        self.assertEqual(fake.settled, [])

    def test_refuses_regressions(self):
        tip = self.sh("git", "--git-dir", self.remote, "rev-parse", "orion")
        self.fix_branch({"s/a": "pass", "s/b": "fail", "s/c": "fail"})
        r = self.lander().land("fix", self.before, ["G"])
        self.assertEqual(r["status"], "regressed")
        self.assertEqual(r["regressions"], [{"id": "s/c", "status": "fail"}])
        self.assertEqual(self.sh("git", "--git-dir", self.remote, "rev-parse", "orion"), tip)
        self.assert_clean_on_tip()

    def test_holds_scored_tier_two_repositories_to_their_ratchet(self):
        self.push_from_elsewhere(
            looplib.TIER2_SCOREBOARD, {"cases": {"r1/noop": "pass", "r1/x": "fail", "r9/noop": "pass"}}
        )
        tip = self.sh("git", "--git-dir", self.remote, "rev-parse", "orion")
        self.fix_branch({"s/a": "pass", "s/b": "fail", "s/c": "pass", "r1/noop": "fail", "r1/x": "pass"})
        r = self.lander().land("fix", self.before, ["G"])
        self.assertEqual(r["status"], "regressed")
        self.assertEqual(r["regressions"], [{"id": "r1/noop", "status": "fail"}])
        self.assertEqual(self.sh("git", "--git-dir", self.remote, "rev-parse", "orion"), tip)
        self.assert_clean_on_tip()

    def test_regenerates_the_tier_two_scoreboard_for_the_scored_repositories(self):
        self.push_from_elsewhere(
            looplib.TIER2_SCOREBOARD, {"cases": {"r1/noop": "pass", "r1/x": "fail", "r9/noop": "pass"}}
        )
        # r9 is not scored, so its recorded pass neither blocks the land nor changes.
        self.fix_branch({"s/a": "pass", "s/b": "fail", "s/c": "pass", "r1/noop": "pass", "r1/x": "pass"})
        r = self.lander().land("fix", self.before, ["G"])
        self.assertEqual(r["status"], "landed", r)
        self.assertEqual(
            json.loads(self.remote_show(looplib.TIER2_SCOREBOARD))["cases"],
            {"r1/noop": "pass", "r1/x": "pass", "r9/noop": "pass"},
        )
        self.assertNotIn("r1/x", json.loads(self.remote_show(looplib.SCOREBOARD))["cases"])
        self.assert_clean_on_tip()

    def test_refuses_ci_failures(self):
        self.fix_branch({"s/a": "pass", "s/b": "fail", "s/c": "pass"}, extra={"ci_fail": "x"})
        r = self.lander().land("fix", self.before, ["G"])
        self.assertEqual(r["status"], "ci-failed")
        self.assert_clean_on_tip()

    def test_bookkeeping_conflicts_resolve_to_the_target(self):
        self.fix_branch(
            {"s/a": "pass", "s/b": "fail", "s/c": "pass"},
            extra={looplib.SCOREBOARD: {"cases": {"s/a": "pass", "s/b": "fail", "s/c": "pass"}}},
        )
        self.push_from_elsewhere(looplib.SCOREBOARD, {"cases": {"s/a": "fail", "s/b": "fail", "s/c": "pass", "s/d": "fail"}})
        r = self.lander().land("fix", self.before, ["G"])
        self.assertEqual(r["status"], "landed", r)
        self.assertEqual(json.loads(self.remote_show(looplib.SCOREBOARD))["cases"], {"s/a": "pass", "s/b": "fail", "s/c": "pass"})
        self.assert_clean_on_tip()

    def test_refuses_real_conflicts(self):
        self.fix_branch(src="one\nmine\n")
        self.push_from_elsewhere("src.txt", "one\ntheirs\n")
        r = self.lander().land("fix", self.before, ["G"])
        self.assertEqual((r["status"], r["conflicts"]), ("conflict", ["src.txt"]))
        self.assert_clean_on_tip()

    def test_refuses_attribution_and_issue_references(self):
        self.fix_branch(src="x\n", message="fix(orion): thing (#12)\n\nCo-Authored-By: Claude <noreply@anthropic.com>")
        r = self.lander().land("fix")
        self.assertEqual(r["status"], "rejected-commits")
        self.assertEqual(len(r["problems"]), 2, r["problems"])

    def test_refuses_an_empty_branch(self):
        self.sh("git", "branch", "--no-track", "fix", "origin/orion", cwd=self.lander_dir)
        self.assertEqual(self.lander().land("fix")["status"], "empty")

    def test_retries_when_the_target_moves(self):
        self.fix_branch({"s/a": "pass", "s/b": "fail", "s/c": "pass"}, src="one\nTWO\n")

        def on_ci(n):
            if n == 1:
                self.push_from_elsewhere("other.txt", "x\n")

        fake = FakeChecks(on_ci)
        r = self.lander(fake).land("fix", self.before, ["G"])
        self.assertEqual((r["status"], r["attempts"], fake.ci_calls), ("landed", 2, 2))
        self.assertEqual(
            self.remote_log()[:3],
            ["chore(orion): record parity after fix", "fix(orion): fix a", "feat: elsewhere"],
        )
        entry = json.loads(self.remote_show(looplib.STATE))["groups"]["G"]
        self.assertEqual(entry["attempts"], 1, "a retried land records one attempt")
        self.assert_clean_on_tip()

    def test_gives_up_after_the_retries(self):
        self.fix_branch(src="one\nTWO\n")
        fake = FakeChecks(lambda n: self.push_from_elsewhere("other.txt", "%d\n" % n))
        r = self.lander(fake, retries=1).land("fix")
        self.assertEqual((r["status"], r["attempts"]), ("push-failed", 2))
        self.assert_clean_on_tip()

    def test_sync_drops_the_land_branch_upstream(self):
        self.sh("git", "branch", "--set-upstream-to=origin/orion", "orion-land", cwd=self.lander_dir)
        self.push_from_elsewhere("other.txt", "x\n")
        self.assertEqual(self.lander().sync(), self.sh("git", "--git-dir", self.remote, "rev-parse", "orion"))
        self.assertFalse(land.Git(self.lander_dir).ok("rev-parse", "--abbrev-ref", "@{upstream}"))
        self.assert_clean_on_tip()

    def test_refuses_dirty_checkouts_and_protected_land_branches(self):
        self.write(self.lander_dir, "src.txt", "dirty\n")
        with self.assertRaises(looplib.LoopError):
            self.lander().sync()
        for name in ("orion", "main", "master", "release-1"):
            with self.assertRaises(looplib.LoopError):
                land.Lander(self.lander_dir, land_branch=name)

    def test_publish_retries_on_a_moved_target(self):
        group = self.before["groups"][0]
        calls = []

        def mutate(state):
            calls.append(1)
            if len(calls) == 1:
                self.push_from_elsewhere("other.txt", "x\n")
            return dict(looplib.record_attempt(state, group, "no-fix", False, "fix"))

        entry, sha = self.lander().publish(mutate, "chore(orion): record")
        self.assertEqual(len(calls), 2)
        self.assertEqual(sha, self.sh("git", "--git-dir", self.remote, "rev-parse", "orion"))
        self.assertEqual(json.loads(self.remote_show(looplib.STATE))["groups"]["G"]["no_progress"], 1)
        self.assertEqual(self.remote_log()[:2], ["chore(orion): record", "feat: elsewhere"])

    def test_record_and_park_commands(self):
        groups_path = os.path.join(self.dir, "groups.json")
        looplib.write_json(groups_path, self.before)
        analysis = os.path.join(self.dir, "analysis.md")
        self.write(self.dir, "analysis.md", "The reference does X; we lack Y.\n")
        base = ["--root", self.lander_dir, "--groups", groups_path]
        for _ in range(looplib.PARK_AFTER):
            out = self.run_main(["record", *base, "--group", "G", "--outcome", "no-fix", "--branch", "fix"])
        self.assertTrue(out["to_park"])
        out = self.run_main(["park", *base, "--group", "G", "--analysis", analysis])
        self.assertEqual(out["analysis"], "orion/parity/parked/G.md")
        self.assertIn("The reference does X; we lack Y.", self.remote_show("orion/parity/parked/G.md"))
        entry = json.loads(self.remote_show(looplib.STATE))["groups"]["G"]
        self.assertTrue(entry["parked"])
        self.assertEqual(entry["analysis"], "orion/parity/parked/G.md")
        self.assert_clean_on_tip()

    def run_main(self, argv):
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            code = loop.main(argv)
        self.assertEqual(code, 0, buf.getvalue())
        return json.loads(buf.getvalue())


if __name__ == "__main__":
    unittest.main()
