#!/usr/bin/env python3
"""Tests of the importer's ownership of corpus entries and files: it rewrites the
suites `sources.json` lists and keeps every other case, such as the hand-authored
`orion-regressions` suite and tier-2 cases, and within its suites it keeps the
hand-written files `rewrites.json` lists.

Run with `python3 -I orion/parity/import/test_import.py`; `orion/ci.sh` does.
"""

import importlib.util
import json
import os
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("orion_import", os.path.join(HERE, "import.py"))
importer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(importer)


def case(cid, tier=1):
    return {"id": cid, "tier": tier}


class OwnershipTest(unittest.TestCase):
    def test_owned_suites_are_the_listed_ones(self):
        manifest = {"sources": [{"suite": "gazelle-go"}, {"suite": "rules_python"}, {"suite": "gazelle-go"}]}
        self.assertEqual(importer.owned_suites(manifest), {"gazelle-go", "rules_python"})

    def test_merge_keeps_unowned_cases(self):
        existing = [
            case("gazelle-go/old"),
            case("orion-regressions/a"),
            case("some-repo/noop", tier=2),
        ]
        merged = importer.merge_corpus(existing, [case("gazelle-go/new")], {"gazelle-go"})
        self.assertEqual(
            [c["id"] for c in merged],
            ["gazelle-go/new", "orion-regressions/a", "some-repo/noop"],
        )

    def test_merge_refuses_duplicates(self):
        with self.assertRaises(importer.SourceError):
            importer.merge_corpus([case("orion-regressions/a")], [case("orion-regressions/a")], {"gazelle-go"})

    def test_the_hand_authored_suite_is_not_imported(self):
        with open(os.path.join(HERE, "sources.json")) as f:
            owned = importer.owned_suites(json.load(f))
        self.assertNotIn("orion-regressions", owned)


class RewriteTest(unittest.TestCase):
    ENTRY = {
        "case": "suite/c",
        "files": ["ext.axl", "MODULE.aspect"],
        "upstream": {"ext.axl": importer.git_blob(b"old\n")},
    }

    def test_git_blob_is_git_hash_object(self):
        self.assertEqual(importer.git_blob(b"hello\n"), "ce013625030ba8dba906f756967f9e9ca394464a")

    def test_rewritten_files_stand_in_for_upstream_ones(self):
        files = {"ext.axl": b"old\n", "BUILD.bazel.in": b""}
        kept = {"suite/c": {"ext.axl": b"new\n", "MODULE.aspect": b"m\n"}}
        out = importer.apply_rewrite("suite/c", self.ENTRY, files, kept)
        self.assertEqual(out, {"ext.axl": b"new\n", "MODULE.aspect": b"m\n", "BUILD.bazel.in": b""})

    def test_a_changed_or_missing_upstream_file_fails(self):
        kept = {"suite/c": {"ext.axl": b"new\n", "MODULE.aspect": b"m\n"}}
        with self.assertRaisesRegex(importer.SourceError, "changed since"):
            importer.apply_rewrite("suite/c", self.ENTRY, {"ext.axl": b"changed\n"}, kept)
        with self.assertRaisesRegex(importer.SourceError, "is gone"):
            importer.apply_rewrite("suite/c", self.ENTRY, {}, kept)

    def test_a_hand_written_file_may_not_shadow_an_unnamed_upstream_file(self):
        kept = {"suite/c": {"ext.axl": b"new\n", "MODULE.aspect": b"m\n"}}
        files = {"ext.axl": b"old\n", "MODULE.aspect": b"upstream\n"}
        with self.assertRaisesRegex(importer.SourceError, "shadows"):
            importer.apply_rewrite("suite/c", self.ENTRY, files, kept)

    def test_kept_files_are_read_before_the_import_replaces_them(self):
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "suite", "c"))
            for name, data in (("ext.axl", b"new\n"), ("MODULE.aspect", b"m\n")):
                with open(os.path.join(d, "suite", "c", name), "wb") as f:
                    f.write(data)
            kept = importer.keep_rewritten({"suite/c": self.ENTRY}, d)
            self.assertEqual(kept, {"suite/c": {"ext.axl": b"new\n", "MODULE.aspect": b"m\n"}})
            os.remove(os.path.join(d, "suite", "c", "MODULE.aspect"))
            with self.assertRaisesRegex(importer.SourceError, "missing"):
                importer.keep_rewritten({"suite/c": self.ENTRY}, d)

    def test_the_committed_rewrites_match_the_fixture_tree(self):
        """Every hand-written file rewrites.json lists exists, and no upstream file
        it stands in for is left beside it under another name."""
        rewrites = importer.load_rewrites(importer.REWRITES)
        kept = importer.keep_rewritten(rewrites, importer.FIXTURES)
        for case, entry in rewrites.items():
            for path in entry["upstream"]:
                if path not in entry["files"]:
                    self.assertFalse(
                        os.path.exists(os.path.join(importer.FIXTURES, case, path)),
                        "%s: %s is replaced but still present" % (case, path),
                    )
            self.assertIn("MODULE.aspect", kept[case], case)

    def test_retired_cases_carry_their_reason(self):
        source = {
            "suite": "s",
            "dest": "",
            "converter": "generation_test",
            "languages": ["orion"],
            "reference": "aspect-gazelle",
            "retired": {"c": "why"},
        }
        entry = importer.corpus_entry(source, "c", "s/c", {}, {"c"})
        self.assertEqual(entry["retired"], "why")
        self.assertNotIn("retired", importer.corpus_entry(source, "d", "s/d", {}, {"d"}))

    def test_stderr_skewed_cases_carry_their_skew(self):
        skew = {"reason": "why", "classes": ["extract"]}
        source = {
            "suite": "s",
            "dest": "",
            "converter": "generation_test",
            "languages": ["orion"],
            "reference": "aspect-gazelle",
            "stderr_skew": {"c": skew},
        }
        entry = importer.corpus_entry(source, "c", "s/c", {}, {"c"})
        self.assertEqual(entry["stderr_skew"], skew)
        self.assertNotIn("stderr_skew", importer.corpus_entry(source, "d", "s/d", {}, {"d"}))

    def test_settled_cases_keep_their_fixture_expected_output(self):
        source = {
            "suite": "s",
            "dest": "",
            "converter": "suffix_strip",
            "languages": ["python"],
            "reference": "gazelle-v2",
            "settled": {"c": "why"},
        }
        entry = importer.corpus_entry(source, "c", "s/c", {}, {"c"})
        self.assertEqual(entry["settled"], "why")
        self.assertNotIn("reference_skew", entry)
        self.assertNotIn("settled", importer.corpus_entry(source, "d", "s/d", {}, {"d"}))
        files = {"BUILD.in": b"in", "BUILD.out": b"upstream", "a/BUILD.out": b"gone", "x.py": b""}
        config = {"arguments.txt": b"-a", "expectedExitCode.txt": b"1"}
        settled = {"BUILD.out": b"reference", "expectedStderr.txt": b"err"}
        files, config = importer.apply_settled(files, config, settled)
        self.assertEqual(files, {"BUILD.in": b"in", "BUILD.out": b"reference", "x.py": b""})
        self.assertEqual(config, {"arguments.txt": b"-a", "expectedStderr.txt": b"err"})

    def test_settled_cases_exist_in_the_fixtures(self):
        """Every settled case has a fixture to keep its expected output from."""
        with open(importer.SOURCES) as f:
            manifest = json.load(f)
        kept = importer.keep_settled(manifest, importer.FIXTURES)
        for case, files in kept.items():
            self.assertTrue(any(p.endswith(".out") for p in files), case)


if __name__ == "__main__":
    unittest.main()
