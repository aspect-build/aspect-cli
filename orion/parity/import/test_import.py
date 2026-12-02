#!/usr/bin/env python3
"""Tests of the importer's ownership of corpus entries: it rewrites the suites
`sources.json` lists and keeps every other case, such as the hand-authored
`orion-regressions` suite and tier-2 cases.

Run with `python3 -I orion/parity/import/test_import.py`; `orion/ci.sh` does.
"""

import importlib.util
import json
import os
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


if __name__ == "__main__":
    unittest.main()
