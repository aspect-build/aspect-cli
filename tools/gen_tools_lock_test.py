#!/usr/bin/env python3
"""Offline tests for gen_tools_lock.py: tag normalization, stable release
filtering, which versions a run adds, asset selection, the append-only merge,
the default, rendering and parsing, the summary, and the hasher's checks of a
downloaded asset. No network: releases are fixtures, and downloads are a stub
or serve fixed bytes.

Run: python3 tools/gen_tools_lock_test.py
"""

import hashlib
import io
import pathlib
import sys
import tempfile
import unittest
import zipfile

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import gen_tools_lock as g  # noqa: E402

V = g.Tool(repo="o/v", tag_prefix="v", assets=g.TOOLS["shfmt"].assets)
BARE = g.Tool(repo="o/bare", tag_prefix="", assets=g.TOOLS["ruff"].assets)


def release(tag, names, draft=False, prerelease=False):
    return {
        "tag_name": tag,
        "draft": draft,
        "prerelease": prerelease,
        "assets": [{"name": n, "browser_download_url": "https://github.com/o/r/releases/download/%s/%s" % (tag, n)} for n in names],
    }


def fake_hasher(asset, file, archive_type=None):
    return asset["name"].ljust(64, "0")[:64]


def binary(sha="a" * 64, os="linux", cpu="x86_64"):
    return {"kind": "file", "url": "https://e/t", "sha256": sha, "os": os, "cpu": cpu}


class TagVersionTest(unittest.TestCase):
    def test_strips_the_prefix(self):
        self.assertEqual(g.tag_version(V, "v3.15.0"), "3.15.0")
        self.assertEqual(g.tag_version(BARE, "0.17.6"), "0.17.6")

    def test_rejects_other_tags(self):
        self.assertIsNone(g.tag_version(V, "3.15.0"), "no prefix")
        self.assertIsNone(g.tag_version(V, "v1.0.0-rc1"), "prerelease suffix")
        self.assertIsNone(g.tag_version(BARE, "v1.0.0"), "a prefix the tool does not use")
        self.assertIsNone(g.tag_version(BARE, "nightly"))

    def test_versions_compare_as_numbers(self):
        self.assertLess(g.version_key("0.9.0"), g.version_key("0.10.0"))
        self.assertLess(g.version_key("0.0.115"), g.version_key("1.0.0"))


class StableReleasesTest(unittest.TestCase):
    def test_drops_drafts_prereleases_and_other_tags(self):
        releases = [
            release("v2.0.0", [], draft=True),
            release("v1.9.0", [], prerelease=True),
            release("v1.8.0-rc1", []),
            release("v1.7.0", []),
            release("v1.6.0", []),
        ]
        self.assertEqual(sorted(g.stable_releases(V, releases)), ["1.6.0", "1.7.0"])


class VersionsToAddTest(unittest.TestCase):
    AVAILABLE = ["0.9.0", "0.10.0", "1.0.0", "1.1.0", "1.2.0"]

    def test_seeds_an_empty_tool_with_the_newest(self):
        self.assertEqual(g.versions_to_add(V, {}, self.AVAILABLE), ["1.0.0", "1.1.0", "1.2.0"])

    def test_appends_every_newer_release(self):
        listed = {"0.9.0": [], "0.10.0": [], "1.0.0": []}
        self.assertEqual(g.versions_to_add(V, listed, self.AVAILABLE), ["1.1.0", "1.2.0"])

    def test_nothing_new(self):
        listed = {"1.0.0": [], "1.1.0": [], "1.2.0": []}
        self.assertEqual(g.versions_to_add(V, listed, self.AVAILABLE), [])

    def test_backfills_older_releases_up_to_the_seed_count(self):
        self.assertEqual(g.versions_to_add(V, {"1.1.0": []}, self.AVAILABLE), ["1.0.0", "1.2.0"], "one newer, one older")
        self.assertEqual(g.versions_to_add(V, {"1.2.0": []}, self.AVAILABLE), ["1.0.0", "1.1.0"])

    def test_never_adds_older_releases_to_a_full_tool(self):
        listed = {"1.0.0": [], "1.1.0": [], "1.2.0": []}
        self.assertEqual(g.versions_to_add(V, listed, self.AVAILABLE + ["0.1.0"]), [])

    def test_never_below_oldest(self):
        tool = g.Tool(repo="o/v", tag_prefix="v", assets={}, oldest="1.1.0")
        self.assertEqual(g.versions_to_add(tool, {}, self.AVAILABLE), ["1.1.0", "1.2.0"])
        self.assertEqual(g.versions_to_add(tool, {"1.1.0": [], "1.2.0": []}, self.AVAILABLE), [])


class BinariesForTest(unittest.TestCase):
    def test_plain_binaries(self):
        tag = "v3.15.0"
        names = ["shfmt_%s_%s" % (tag, p) for p in ["linux_arm64", "linux_amd64", "darwin_arm64", "darwin_amd64", "windows_amd64.exe", "linux_386"]]
        got = g.binaries_for("shfmt", V, "3.15.0", release(tag, names), fake_hasher)
        self.assertEqual([(b["os"], b["cpu"]) for b in got], g.PLATFORMS)
        self.assertEqual(got[0], {
            "kind": "file",
            "url": "https://github.com/o/r/releases/download/v3.15.0/shfmt_v3.15.0_linux_arm64",
            "sha256": fake_hasher({"name": names[0]}, None),
            "os": "linux",
            "cpu": "arm64",
        })
        self.assertEqual(got[4]["url"].rsplit("/", 1)[1], "shfmt_v3.15.0_windows_amd64.exe")

    def test_archives_name_their_file(self):
        names = [a.name for a in g.TOOLS["shellcheck"].assets.values()]
        tool = g.TOOLS["shellcheck"]
        got = g.binaries_for("shellcheck", tool, "0.11.0", release("v0.11.0", [n.format(tag="v0.11.0") for n in names]), fake_hasher)
        self.assertEqual(got[0]["kind"], "archive")
        self.assertEqual(got[0]["file"], "shellcheck-v0.11.0/shellcheck")
        self.assertEqual(got[0]["url"].rsplit("/", 1)[1], "shellcheck-v0.11.0.linux.aarch64.tar.xz")
        self.assertEqual(got[4]["file"], "shellcheck.exe")

    def test_a_missing_platform_names_tool_version_and_platform(self):
        tag = "v3.15.0"
        names = ["shfmt_%s_%s" % (tag, p) for p in ["linux_arm64", "linux_amd64", "darwin_amd64", "windows_amd64.exe"]]
        with self.assertRaisesRegex(g.Error, r"shfmt 3\.15\.0 has no macos/arm64 asset shfmt_v3\.15\.0_darwin_arm64"):
            g.binaries_for("shfmt", V, "3.15.0", release(tag, names), fake_hasher)

    def test_a_type_is_written(self):
        tool = g.Tool(repo="o/t", tag_prefix="", assets={p: g.Asset("t-%s-%s" % p, file="t", type="tar.gz") for p in g.PLATFORMS})
        got = g.binaries_for("t", tool, "1", release("1", ["t-%s-%s" % p for p in g.PLATFORMS]), fake_hasher)
        self.assertEqual({b["type"] for b in got}, {"tar.gz"})


class AddVersionsTest(unittest.TestCase):
    def test_appends_in_version_order_and_moves_the_default(self):
        table = {"t": {"default": "0.9.0", "versions": {"0.9.0": [binary("a" * 64)]}}}
        got = g.add_versions(table, "t", {"0.10.0": [binary("b" * 64)], "0.8.0": [binary("c" * 64)]})
        self.assertEqual(list(got["t"]["versions"]), ["0.8.0", "0.9.0", "0.10.0"])
        self.assertEqual(got["t"]["default"], "0.10.0")
        self.assertEqual(got["t"]["versions"]["0.9.0"], table["t"]["versions"]["0.9.0"])
        self.assertEqual(table["t"]["default"], "0.9.0", "the input is left alone")

    def test_adds_a_new_tool(self):
        got = g.add_versions({}, "t", {"2": [binary()], "1": [binary()]})
        self.assertEqual(got, {"t": {"default": "2", "versions": {"1": [binary()], "2": [binary()]}}})

    def test_never_replaces_a_listed_version(self):
        table = {"t": {"default": "1", "versions": {"1": [binary()]}}}
        with self.assertRaisesRegex(g.Error, "1 already listed"):
            g.add_versions(table, "t", {"1": [binary("b" * 64)]})


class RenderTest(unittest.TestCase):
    TABLE = {
        "b": {"default": "2", "versions": {"1": [binary()], "2": [dict(binary(), kind="archive", file="b/b", type="zip")]}},
        "a": {"default": "1", "versions": {"1": [binary()]}},
    }

    def test_round_trips(self):
        text = g.render(self.TABLE)
        self.assertEqual(g.parse(text), self.TABLE)
        self.assertEqual(g.render(g.parse(text)), text)

    def test_sorts_tools_and_orders_keys(self):
        text = g.render(self.TABLE)
        self.assertLess(text.index('    "a": {'), text.index('    "b": {'))
        archive = text[text.index('"kind": "archive"'):]
        keys = [line.strip().split(":")[0].strip('"') for line in archive.splitlines()[:7]]
        self.assertEqual(keys, ["kind", "url", "file", "sha256", "os", "cpu", "type"])

    def test_parse_refuses_a_hand_edit(self):
        text = g.render(self.TABLE).replace('"default": "2"', '"default":  "2"')
        with self.assertRaisesRegex(g.Error, "not in the form"):
            g.parse(text)

    def test_the_checked_in_table_is_in_canonical_form(self):
        g.parse(g.LOCK.read_text())


class SummaryTest(unittest.TestCase):
    def test_lists_each_changed_tool(self):
        old = {
            "a": {"default": "1", "versions": {"1": []}},
            "b": {"default": "1", "versions": {"1": []}},
            "c": {"default": "5", "versions": {"5": []}},
        }
        new = dict(old)
        new = g.add_versions(new, "a", {"2": [], "3": []})
        new = g.add_versions(new, "c", {"4": []})
        new = g.add_versions(new, "d", {"1": []})
        self.assertEqual(g.summary(old, new), "- a: 1 -> 3 (added 2, 3)\n- c: default stays 5 (added 4)\n- d: default 1 (added 1)\n")

    def test_empty_when_nothing_changed(self):
        table = {"a": {"default": "1", "versions": {"1": []}}}
        self.assertEqual(g.summary(table, table), "")


class FakeGitHub:
    def __init__(self, releases):
        self._releases = releases
        self.hashed = []

    def releases(self, repo):
        return self._releases.get(repo, [])

    def hasher(self, asset, file, archive_type=None):
        self.hashed.append(asset["name"])
        return fake_hasher(asset, file)


class ServedGitHub(g.GitHub):
    """`GitHub` with `download` serving `payload` for every asset, so that its
    `hasher` runs offline."""

    def __init__(self, payload):
        self.payload = payload
        self.downloaded = []

    def download(self, asset, out):
        self.downloaded.append(asset["name"])
        out.write(self.payload)


def zipped(name, data):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr(name, data)
    return buf.getvalue()


class HasherTest(unittest.TestCase):
    def asset(self, name, **fields):
        return dict({"name": name, "browser_download_url": "https://github.com/o/t/releases/download/1/" + name, "state": "uploaded"}, **fields)

    def test_an_archive_type_names_the_format_of_an_asset_without_an_extension(self):
        payload = zipped("t", b"#!/bin/sh\n")
        tool = g.Tool(repo="o/t", tag_prefix="", assets={p: g.Asset("t-%s-%s" % p, file="t", type="zip") for p in g.PLATFORMS})
        rel = {"tag_name": "1", "assets": [self.asset("t-%s-%s" % p) for p in g.PLATFORMS]}
        got = g.binaries_for("t", tool, "1", rel, ServedGitHub(payload).hasher)
        self.assertEqual({b["sha256"] for b in got}, {hashlib.sha256(payload).hexdigest()})

    def test_an_archive_without_the_executable_is_refused(self):
        github = ServedGitHub(zipped("other", b""))
        with self.assertRaisesRegex(g.Error, "has no t.exe"):
            github.hasher(self.asset("t.zip"), "t.exe")

    def test_a_digest_mismatch_is_refused(self):
        github = ServedGitHub(b"bytes")
        with self.assertRaisesRegex(g.Error, "GitHub lists sha256:" + "0" * 64):
            github.hasher(self.asset("t", digest="sha256:" + "0" * 64), None)

    def test_an_asset_still_uploading_is_refused_before_it_is_downloaded(self):
        github = ServedGitHub(b"partial")
        with self.assertRaisesRegex(g.Error, "t is still uploading"):
            github.hasher(self.asset("t", state="open"), None)
        self.assertEqual(github.downloaded, [])


class UpdateTest(unittest.TestCase):
    def setUp(self):
        self.saved = g.TOOLS
        g.TOOLS = {"shfmt": V}

    def tearDown(self):
        g.TOOLS = self.saved

    def shfmt(self, tag):
        return release(tag, ["shfmt_%s_%s" % (tag, p) for p in ["linux_arm64", "linux_amd64", "darwin_arm64", "darwin_amd64", "windows_amd64.exe"]])

    def test_a_run_with_nothing_new_leaves_the_file_byte_identical(self):
        github = FakeGitHub({"o/v": [self.shfmt("v1.2.0"), self.shfmt("v1.1.0"), self.shfmt("v1.0.0")]})
        seeded = g.update({}, github)
        self.assertEqual(list(seeded["shfmt"]["versions"]), ["1.0.0", "1.1.0", "1.2.0"])
        text = g.render(seeded)
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / "tools_lock.axl"
            path.write_text(text)
            github.hashed.clear()
            again = g.update(g.parse(path.read_text()), github)
        self.assertEqual(g.render(again), text)
        self.assertEqual(github.hashed, [], "a listed version is not downloaded again")

    def test_a_new_release_is_appended(self):
        old = g.update({}, FakeGitHub({"o/v": [self.shfmt("v1.1.0"), self.shfmt("v1.0.0"), self.shfmt("v0.9.0")]}))
        github = FakeGitHub({"o/v": [self.shfmt("v1.2.0"), self.shfmt("v1.1.0"), self.shfmt("v1.0.0")]})
        new = g.update(old, github)
        self.assertEqual(list(new["shfmt"]["versions"]), ["0.9.0", "1.0.0", "1.1.0", "1.2.0"])
        self.assertEqual(new["shfmt"]["default"], "1.2.0")
        for version, binaries in old["shfmt"]["versions"].items():
            self.assertEqual(new["shfmt"]["versions"][version], binaries, version)
        self.assertEqual(len(github.hashed), 5, "only the new release is downloaded")


if __name__ == "__main__":
    unittest.main()
