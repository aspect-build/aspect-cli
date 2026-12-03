#!/usr/bin/env python3
"""Offline tests for gen_tools_lock.py: tag normalization, stable release
filtering, the latest release's tag check, the listed versions' check against
their releases, which versions a run adds, asset selection, the append-only
merge, the default, rendering and parsing, the summary and report, the
hasher's checks of a downloaded asset (an archive read in the format its
`type` or name gives, a zstd tar read through the `zstd` command, damaged
archive metadata), a failed GitHub request, and runs in which one tool fails,
with an expected error or an unexpected exception, while the others are
bumped. No network: releases are fixtures, and downloads are a stub or serve
fixed bytes.

Run: python3 tools/gen_tools_lock_test.py
"""

import contextlib
import hashlib
import io
import os
import pathlib
import random
import shutil
import struct
import sys
import tarfile
import tempfile
import unittest
import unittest.mock
import zipfile

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))

import gen_tools_lock as g  # noqa: E402

V = g.Tool(repo="o/v", tag_prefix="v", assets=g.TOOLS["shfmt"].assets)
BARE = g.Tool(repo="o/bare", tag_prefix="", assets=g.TOOLS["ruff"].assets)


def release(tag, names, draft=False, prerelease=False, created_at=None, digests=None):
    """A GitHub release object; `digests` maps an asset name to its listed
    digest."""
    rel = {
        "tag_name": tag,
        "draft": draft,
        "prerelease": prerelease,
        "assets": [{"name": n, "browser_download_url": "https://github.com/o/r/releases/download/%s/%s" % (tag, n)} for n in names],
    }
    for asset in rel["assets"]:
        if digests and asset["name"] in digests:
            asset["digest"] = digests[asset["name"]]
    if created_at:
        rel["created_at"] = created_at
    return rel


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


class CheckLatestTest(unittest.TestCase):
    def test_an_unreadable_latest_tag_names_the_tag_and_the_pattern(self):
        releases = [release("release-1.3", [], created_at="2026-03-01T00:00:00Z"), release("v1.2.0", [], created_at="2026-02-01T00:00:00Z")]
        with self.assertRaisesRegex(g.Error, r"latest release of o/v is tagged 'release-1\.3', which is not v<N>\(\.<N>\)\*"):
            g.check_latest(V, releases)

    def test_latest_is_the_newest_created_not_the_first_listed(self):
        releases = [release("v1.2.0", [], created_at="2026-02-01T00:00:00Z"), release("nightly", [], created_at="2026-03-01T00:00:00Z")]
        with self.assertRaisesRegex(g.Error, "'nightly'"):
            g.check_latest(V, releases)

    def test_drafts_prereleases_and_older_tags_are_not_the_latest(self):
        releases = [
            release("v2.0.0-rc1", [], prerelease=True, created_at="2026-04-01T00:00:00Z"),
            release("next", [], draft=True, created_at="2026-04-02T00:00:00Z"),
            release("v1.2.0", [], created_at="2026-03-01T00:00:00Z"),
            release("nightly", [], created_at="2020-01-01T00:00:00Z"),
        ]
        g.check_latest(V, releases)
        g.check_latest(V, [])


class CheckListedTest(unittest.TestCase):
    SHA = "a" * 64

    def listed(self, *versions):
        return {v: [dict(binary(self.SHA), url="https://github.com/o/r/releases/download/v%s/t" % v)] for v in versions}

    def releases(self, *versions, digest=None, count=None):
        rels = [release("v" + v, ["t"], digests={"t": digest} if digest else None) for v in versions]
        filler = [release("v0.0.%d" % i, [], prerelease=True) for i in range((count or 0) - len(rels))]
        return rels + filler

    def test_matching_and_unlisted_digests_pass(self):
        self.assertEqual(g.check_listed("t", V, self.listed("1.0.0"), self.releases("1.0.0", digest="sha256:" + self.SHA)), [])
        self.assertEqual(g.check_listed("t", V, self.listed("1.0.0"), self.releases("1.0.0")), [])

    def test_a_changed_digest_fails(self):
        with self.assertRaisesRegex(g.Error, r"t 1\.0\.0: GitHub lists sha256:b{64} for .*/v1\.0\.0/t, the table sha256:a{64}"):
            g.check_listed("t", V, self.listed("1.0.0"), self.releases("1.0.0", digest="sha256:" + "b" * 64))

    def test_an_asset_is_matched_by_name_across_a_repository_rename(self):
        listed = {"1.0.0": [dict(binary(self.SHA), url="https://github.com/old/r/releases/download/v1.0.0/t")]}
        with self.assertRaisesRegex(g.Error, "the release was re-uploaded"):
            g.check_listed("t", V, listed, self.releases("1.0.0", digest="sha256:" + "b" * 64))

    def test_a_deleted_release_warns(self):
        got = g.check_listed("t", V, self.listed("1.0.0", "1.1.0"), self.releases("1.1.0"))
        self.assertEqual(got, ["t 1.0.0: o/v has no stable release tagged v1.0.0; the table keeps it"])

    def test_a_deleted_asset_warns(self):
        rels = [release("v1.0.0", ["other"])]
        self.assertEqual(g.check_listed("t", V, self.listed("1.0.0"), rels), ["t 1.0.0: https://github.com/o/r/releases/download/v1.0.0/t is gone from its release; the table keeps it"])

    def test_a_version_older_than_a_full_page_is_not_deleted(self):
        rels = self.releases("1.1.0", "1.2.0", count=g.RELEASES_PAGE)
        self.assertEqual(g.check_listed("t", V, self.listed("1.0.0", "1.1.0"), rels), [])
        got = g.check_listed("t", V, self.listed("1.1.0", "1.1.5"), rels)
        self.assertEqual(got, ["t 1.1.5: o/v has no stable release tagged v1.1.5; the table keeps it"], "missing inside the page")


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


class ReportTest(unittest.TestCase):
    def test_changes_then_not_bumped_then_warnings(self):
        got = g.report("- a: 1 -> 2 (added 2)\n", {"c": "bad tag", "b": "no asset"}, ["a 0.9: gone"])
        self.assertEqual(got, "- a: 1 -> 2 (added 2)\n\n### Not bumped\n\n- b: no asset\n- c: bad tag\n\n### Warnings\n\n- a 0.9: gone\n")

    def test_sections_are_left_out_when_empty(self):
        self.assertEqual(g.report("", {"b": "x"}, []), "### Not bumped\n\n- b: x\n")
        self.assertEqual(g.report("", {}, []), "")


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

    def test_an_unreadable_archive_is_an_error(self):
        github = ServedGitHub(b"not an archive")
        with self.assertRaisesRegex(g.Error, "t.tar.gz: not a readable tar.gz archive"):
            github.hasher(self.asset("t.tar.gz"), "t")

    def test_a_corrupt_xz_archive_is_an_error(self):
        data = random.Random(0).randbytes(1 << 16)
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w:xz") as t:
            for name in ("a", "t"):
                info = tarfile.TarInfo(name)
                info.size = len(data)
                t.addfile(info, io.BytesIO(data))
        good = buf.getvalue()
        mid = len(good) // 2
        github = ServedGitHub(good[:mid] + bytes(64) + good[mid + 64 :])
        with self.assertRaisesRegex(g.Error, "t.tar.xz: not a readable tar.xz archive: Corrupt input data"):
            github.hasher(self.asset("t.tar.xz"), "t")

    def test_a_corrupt_gzip_archive_is_an_error(self):
        """A gzip stream that breaks inside the first file's bytes, past what
        `gzip` reads ahead to open the archive, so that `tarfile` meets it
        when it skips those bytes and lets it through as `zlib.error`. The
        deflate stream is written by hand, uncompressed blocks then one of
        the reserved type, so the break sits at the same offset whatever zlib
        the runner has."""
        tar = io.BytesIO()
        with tarfile.open(fileobj=tar, mode="w") as t:
            for name in ("a", "t"):
                info = tarfile.TarInfo(name)
                info.size = 1 << 20
                t.addfile(info, io.BytesIO(bytes(info.size)))
        head = tar.getvalue()[: 1 << 19]
        chunks = [head[i : i + 0xFFFF] for i in range(0, len(head), 0xFFFF)]
        stored = b"".join(b"\x00" + struct.pack("<HH", len(c), 0xFFFF ^ len(c)) + c for c in chunks)
        reserved_block = b"\x07"
        payload = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x00\xff" + stored + reserved_block
        with self.assertRaisesRegex(g.Error, "t.tar.gz: not a readable tar.gz archive: .*invalid block type"):
            ServedGitHub(payload).hasher(self.asset("t.tar.gz"), "t")

    def test_an_archive_is_read_in_the_format_its_name_or_type_gives(self):
        """`std.archive.extract` unpacks an archive in the format its `type`
        or its URL's extension names, not the one its bytes hold, so an xz tar
        named `.tar.gz` is refused, as is an archive whose name and type name
        no format `extract` reads."""
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w:xz") as t:
            t.addfile(tarfile.TarInfo("t"), io.BytesIO())
        github = ServedGitHub(buf.getvalue())
        self.assertEqual(github.hasher(self.asset("t.tar.xz"), "t"), hashlib.sha256(buf.getvalue()).hexdigest())
        self.assertEqual(github.hasher(self.asset("t"), "t", ".TXZ"), hashlib.sha256(buf.getvalue()).hexdigest())
        with self.assertRaisesRegex(g.Error, "t.tar.gz: not a readable tar.gz archive"):
            github.hasher(self.asset("t.tar.gz"), "t")
        with self.assertRaisesRegex(g.Error, "t: not a readable tar archive"):
            github.hasher(self.asset("t"), "t", "tar")
        with self.assertRaisesRegex(g.Error, "t.tar.bz2 names no archive format std.archive.extract reads; give its Asset a type"):
            github.hasher(self.asset("t.tar.bz2"), "t")
        with self.assertRaisesRegex(g.Error, "type 'tar.bz2' is not an archive format std.archive.extract reads"):
            github.hasher(self.asset("t"), "t", "tar.bz2")
        self.assertEqual(github.downloaded, ["t.tar.xz", "t", "t.tar.gz", "t"], "a format is checked before the download")

    def test_a_zstd_tar_is_read_by_the_zstd_command_when_tarfile_has_no_zstd(self):
        """`tarfile` reads zstd only from Python 3.14, so elsewhere the hasher
        runs the `zstd` command on PATH. A fake `zstd` serves a plain tar, so
        the test needs no real one."""
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w") as t:
            t.addfile(tarfile.TarInfo("t"), io.BytesIO())
        payload = buf.getvalue()
        with tempfile.TemporaryDirectory() as bin_dir, unittest.mock.patch.dict(tarfile.TarFile.OPEN_METH), unittest.mock.patch.dict(os.environ, {"PATH": bin_dir}):
            tarfile.TarFile.OPEN_METH.pop("zst", None)
            github = ServedGitHub(payload)
            with self.assertRaisesRegex(g.Error, "t.tzst: reading a tzst archive needs Python 3.14 with zstd, or the zstd command on PATH"):
                github.hasher(self.asset("t.tzst"), "t")
            zstd = pathlib.Path(bin_dir) / "zstd"
            zstd.write_text('#!/bin/sh\n[ "$*" = "-d -q -c -- $5" ] || exit 2\nexec /bin/cat "$5"\n')
            zstd.chmod(0o755)
            self.assertEqual(github.hasher(self.asset("t.tar.zst"), "t"), hashlib.sha256(payload).hexdigest())
            self.assertEqual(github.hasher(self.asset("t"), "t", "tar.zst"), hashlib.sha256(payload).hexdigest())
            with self.assertRaisesRegex(g.Error, "t.tar.zst has no u"):
                github.hasher(self.asset("t.tar.zst"), "u")
            zstd.write_text("#!/bin/sh\necho 'Unknown frame descriptor' >&2\nexit 1\n")
            with self.assertRaisesRegex(g.Error, "t.tar.zst: not a readable tar.zst archive: zstd: Unknown frame descriptor$"):
                github.hasher(self.asset("t.tar.zst"), "t")

    @unittest.skipUnless(g.ZSTD_ERROR, "this Python's tarfile reads no zstd")
    def test_a_corrupt_zstd_archive_is_an_error(self):
        """A zstd stream that breaks inside the first file's bytes, which
        `tarfile` lets through as `compression.zstd.ZstdError`. The frame is
        written by hand, raw blocks then one of the reserved type, so the
        break sits at the same offset whatever libzstd the runner has."""
        tar = io.BytesIO()
        with tarfile.open(fileobj=tar, mode="w") as t:
            for name in ("a", "t"):
                info = tarfile.TarInfo(name)
                info.size = 1 << 20
                t.addfile(info, io.BytesIO(bytes(info.size)))
        head = tar.getvalue()[: 1 << 19]
        chunks = [head[i : i + (1 << 16)] for i in range(0, len(head), 1 << 16)]
        raw = b"".join((len(c) << 3).to_bytes(3, "little") + c for c in chunks)
        reserved_last_block = (3 << 1 | 1).to_bytes(3, "little")
        payload = b"\x28\xb5\x2f\xfd\x00\x50" + raw + reserved_last_block
        with self.assertRaisesRegex(g.Error, "t.tar.zst: not a readable tar.zst archive"):
            ServedGitHub(payload).hasher(self.asset("t.tar.zst"), "t")

    def test_damaged_archive_metadata_is_an_error(self):
        """Damage `tarfile` and `zipfile` let through as their parsers' own
        errors rather than as a bad archive."""
        sparse = io.BytesIO()
        with tarfile.open(fileobj=sparse, mode="w", format=tarfile.PAX_FORMAT) as t:
            info = tarfile.TarInfo("t")
            info.pax_headers = {"GNU.sparse.map": "x"}
            t.addfile(info, io.BytesIO())
        utf8 = zipped("\u00fc", b"").replace("\u00fc".encode(), b"\xc3\x28")
        good = zipped("t", b"")
        central = good.index(b"PK\x01\x02")
        newer = good[: central + 6] + b"\xff" + good[central + 7 :]
        for name, payload, archive in [
            ("a pax sparse map that is not numbers", sparse.getvalue(), "t.tar"),
            ("a UTF-8 zip name that is not UTF-8", utf8, "t.zip"),
            ("a zip needing a newer version", newer, "t.zip"),
        ]:
            with self.subTest(name):
                with self.assertRaisesRegex(g.Error, archive + ": not a readable"):
                    ServedGitHub(payload).hasher(self.asset(archive), "t")

    def test_a_failed_request_is_an_error(self):
        github = g.GitHub()
        github.gh = shutil.which("false")
        with self.assertRaisesRegex(g.Error, "reading o/t's releases failed"):
            github.releases("o/t")

    def test_an_asset_still_uploading_is_refused_before_it_is_downloaded(self):
        github = ServedGitHub(b"partial")
        with self.assertRaisesRegex(g.Error, "t is still uploading"):
            github.hasher(self.asset("t", state="open"), None)
        self.assertEqual(github.downloaded, [])


SHFMT_PLATFORMS = ["linux_arm64", "linux_amd64", "darwin_arm64", "darwin_amd64", "windows_amd64.exe"]


def shfmt(tag, platforms=SHFMT_PLATFORMS, **kwargs):
    return release(tag, ["shfmt_%s_%s" % (tag, p) for p in platforms], **kwargs)


class UpdateTest(unittest.TestCase):
    def setUp(self):
        self.saved = g.TOOLS
        g.TOOLS = {"shfmt": V}

    def tearDown(self):
        g.TOOLS = self.saved

    def update(self, table, github):
        new, failed, warnings = g.update(table, github)
        self.assertEqual((failed, warnings), ({}, []))
        return new

    def test_a_run_with_nothing_new_leaves_the_file_byte_identical(self):
        github = FakeGitHub({"o/v": [shfmt("v1.2.0"), shfmt("v1.1.0"), shfmt("v1.0.0")]})
        seeded = self.update({}, github)
        self.assertEqual(list(seeded["shfmt"]["versions"]), ["1.0.0", "1.1.0", "1.2.0"])
        text = g.render(seeded)
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / "tools_lock.axl"
            path.write_text(text)
            github.hashed.clear()
            again = self.update(g.parse(path.read_text()), github)
        self.assertEqual(g.render(again), text)
        self.assertEqual(github.hashed, [], "a listed version is not downloaded again")

    def test_a_new_release_is_appended(self):
        old = self.update({}, FakeGitHub({"o/v": [shfmt("v1.1.0"), shfmt("v1.0.0"), shfmt("v0.9.0")]}))
        github = FakeGitHub({"o/v": [shfmt("v1.2.0"), shfmt("v1.1.0"), shfmt("v1.0.0")]})
        new, failed, warnings = g.update(old, github)
        self.assertEqual(list(new["shfmt"]["versions"]), ["0.9.0", "1.0.0", "1.1.0", "1.2.0"])
        self.assertEqual(new["shfmt"]["default"], "1.2.0")
        for version, binaries in old["shfmt"]["versions"].items():
            self.assertEqual(new["shfmt"]["versions"][version], binaries, version)
        self.assertEqual(len(github.hashed), 5, "only the new release is downloaded")
        self.assertEqual(failed, {})
        self.assertEqual(warnings, ["shfmt 0.9.0: o/v has no stable release tagged v0.9.0; the table keeps it"])

    def test_an_unreadable_latest_tag_fails_the_tool(self):
        old = self.update({}, FakeGitHub({"o/v": [shfmt("v1.2.0"), shfmt("v1.1.0"), shfmt("v1.0.0")]}))
        github = FakeGitHub({"o/v": [shfmt("release-1.3", created_at="2026-03-01T00:00:00Z"), shfmt("v1.2.0", created_at="2026-02-01T00:00:00Z")]})
        new, failed, _ = g.update(old, github)
        self.assertIs(new, old)
        self.assertRegex(failed["shfmt"], "tagged 'release-1.3'")

    def test_a_failed_bump_keeps_the_tool_s_warnings(self):
        old = self.update({}, FakeGitHub({"o/v": [shfmt("v1.2.0"), shfmt("v1.1.0"), shfmt("v1.0.0")]}))
        github = FakeGitHub({"o/v": [shfmt("v1.3.0", SHFMT_PLATFORMS[1:]), shfmt("v1.2.0"), shfmt("v1.1.0")]})
        _, failed, warnings = g.update(old, github)
        self.assertRegex(failed["shfmt"], "no linux/arm64 asset")
        self.assertEqual(warnings, ["shfmt 1.0.0: o/v has no stable release tagged v1.0.0; the table keeps it"])

    def test_a_reuploaded_listed_asset_fails_the_tool_and_adds_nothing(self):
        old = self.update({}, FakeGitHub({"o/v": [shfmt("v1.2.0"), shfmt("v1.1.0"), shfmt("v1.0.0")]}))
        name = "shfmt_v1.1.0_linux_amd64"
        github = FakeGitHub({"o/v": [shfmt("v1.3.0"), shfmt("v1.2.0"), shfmt("v1.1.0", digests={name: "sha256:" + "f" * 64}), shfmt("v1.0.0")]})
        new, failed, _ = g.update(old, github)
        self.assertIs(new, old)
        self.assertRegex(failed["shfmt"], "shfmt 1.1.0: GitHub lists sha256:f{64} for .*/%s" % name)
        self.assertEqual(github.hashed, [], "nothing is downloaded for a tool that fails its check")


class RunTest(unittest.TestCase):
    """`main` with one tool that fails and one that is bumped."""

    BROKEN = g.Tool(repo="o/broken", tag_prefix="v", assets=g.TOOLS["shfmt"].assets)

    def setUp(self):
        self.saved = (g.TOOLS, g.GitHub)
        g.TOOLS = {"shfmt": V, "broken": self.BROKEN}
        self.tmp = tempfile.TemporaryDirectory()
        self.lock = pathlib.Path(self.tmp.name) / "tools_lock.axl"

    def tearDown(self):
        g.TOOLS, g.GitHub = self.saved
        self.tmp.cleanup()

    def run_main(self, releases):
        g.GitHub = lambda: FakeGitHub(releases)
        out, err = io.StringIO(), io.StringIO()
        argv = sys.argv
        sys.argv = ["gen_tools_lock.py", "--lock", str(self.lock)]
        code = None
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                g.main()
        except SystemExit as e:
            code = e.code
        finally:
            sys.argv = argv
        return code, out.getvalue(), err.getvalue()

    def seed(self):
        table, failed, _ = g.update({}, FakeGitHub({"o/v": [shfmt("v1.1.0"), shfmt("v1.0.0"), shfmt("v0.9.0")], "o/broken": [shfmt("v1.0.0")]}))
        self.assertEqual(failed, {})
        self.lock.write_text(g.render(table))
        return table

    def test_one_failing_tool_does_not_block_the_others(self):
        old = self.seed()
        code, out, err = self.run_main({"o/v": [shfmt("v1.2.0"), shfmt("v1.1.0"), shfmt("v1.0.0"), shfmt("v0.9.0")], "o/broken": [shfmt("v1.1.0", SHFMT_PLATFORMS[1:]), shfmt("v1.0.0")]})
        self.assertEqual(code, 1)
        new = g.parse(self.lock.read_text())
        self.assertEqual(list(new["shfmt"]["versions"]), ["0.9.0", "1.0.0", "1.1.0", "1.2.0"])
        self.assertEqual(new["broken"], old["broken"])
        self.assertEqual(out, "- shfmt: 1.1.0 -> 1.2.0 (added 1.2.0)\n\n### Not bumped\n\n- broken: broken 1.1.0 has no linux/arm64 asset shfmt_v1.1.0_linux_arm64 in o/broken v1.1.0\n")
        self.assertIn("::error::broken not bumped: broken 1.1.0 has no linux/arm64 asset", err)

    def test_an_unexpected_exception_fails_only_its_tool(self):
        """An exception the generator doesn't anticipate, from any library it
        calls, fails that tool like an `Error`, naming the exception's type."""
        old = self.seed()

        class Raising(FakeGitHub):
            def releases(self, repo):
                if repo == "o/broken":
                    raise RuntimeError("surprise")
                return super().releases(repo)

        g.GitHub = lambda: Raising({"o/v": [shfmt("v1.2.0"), shfmt("v1.1.0"), shfmt("v1.0.0"), shfmt("v0.9.0")]})
        out, err = io.StringIO(), io.StringIO()
        argv = sys.argv
        sys.argv = ["gen_tools_lock.py", "--lock", str(self.lock)]
        code = None
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                g.main()
        except SystemExit as e:
            code = e.code
        finally:
            sys.argv = argv
        self.assertEqual(code, 1)
        new = g.parse(self.lock.read_text())
        self.assertEqual(list(new["shfmt"]["versions"]), ["0.9.0", "1.0.0", "1.1.0", "1.2.0"])
        self.assertEqual(new["broken"], old["broken"])
        self.assertIn("- broken: unexpected RuntimeError: surprise", out.getvalue())

    def test_a_failure_with_nothing_bumped_leaves_the_file_untouched(self):
        self.seed()
        text = self.lock.read_text()
        code, out, _ = self.run_main({"o/v": [shfmt("v1.1.0"), shfmt("v1.0.0"), shfmt("v0.9.0")], "o/broken": [shfmt("nightly"), shfmt("v1.0.0")]})
        self.assertEqual(code, 1)
        self.assertEqual(self.lock.read_text(), text)
        self.assertTrue(out.startswith("### Not bumped\n\n- broken: the latest release of o/broken is tagged 'nightly'"), out)

    def test_a_deleted_release_warns_and_passes(self):
        self.seed()
        text = self.lock.read_text()
        code, out, err = self.run_main({"o/v": [shfmt("v1.1.0"), shfmt("v1.0.0")], "o/broken": [shfmt("v1.0.0")]})
        self.assertIsNone(code)
        self.assertEqual(self.lock.read_text(), text)
        self.assertEqual(out, "### Warnings\n\n- shfmt 0.9.0: o/v has no stable release tagged v0.9.0; the table keeps it\n")
        self.assertIn("::warning::shfmt 0.9.0", err)


if __name__ == "__main__":
    unittest.main()
