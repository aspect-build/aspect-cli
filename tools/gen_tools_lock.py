#!/usr/bin/env python3
"""Add new tool releases to the version table `@aspect//tools.axl` ships.

The table is crates/aspect-cli/src/builtins/aspect/private/lib/tools_lock.axl:
per tool, `{"default": version, "versions": {version: binaries}}`, each
`binaries` a rules_multitool lockfile list with one entry per platform in
PLATFORMS. This script reads each tool's own GitHub releases (TOOLS) and adds
to the table:

- every stable release newer than the newest version it lists, and
- for a tool with fewer than SEED_VERSIONS versions (one just added to TOOLS
  has none), the stable releases just older than its oldest, until it has
  SEED_VERSIONS, none older than the tool's `oldest`.

A stable release is one GitHub marks neither draft nor prerelease, whose tag is
the tool's `tag_prefix` (`v` or nothing) and a dotted run of numbers
(`v3.15.0`, `0.17.6`). Its version is the tag without that prefix, the name the
table lists it under; `tools.axl` drops a leading `v` from a version a caller
passes to match. Versions compare as numbers, not by publish date, and
`default` is the newest version listed.

A version already in the table is never changed or removed: its entry is
written back byte for byte, and the file must already be in the form this
script writes, or it stops. A run that finds nothing new leaves the file
untouched.

Every asset of a version added is downloaded and hashed, checked against the
sha256 GitHub lists for it where it lists one, and, for an archive, checked to
hold the tool's executable when read in the format `tools.axl` unpacks it in:
its `type`, else its name's extension. A zstd tar is read through the `zstd`
command on PATH when this Python's `tarfile` reads no zstd (before 3.14).

Each listed version is checked against its release without a download: an
asset whose listed sha256 is not the table's means the release was re-uploaded
with new bytes. A listed version whose release is gone, or an asset gone from
it, is a warning: the table keeps it, and a deletion must not block every
later bump. Only the RELEASES_PAGE most recent releases are read, so unless
they are the repository's whole history, a listed version older than every
stable one of them is not checked: its absence from them says nothing.

A tool fails when its latest release (the newest neither draft nor prerelease)
has a tag `tag_version` cannot read, since every later release would then be
skipped unseen; when its releases cannot be read; when a listed version's
asset was re-uploaded; when a platform lacks its asset; when an asset is still
being uploaded; when a digest does not match; or when an archive names no
format `tools.axl` unpacks, cannot be read in its format, or lacks the
executable. A tool that fails adds nothing, and the others are still bumped.

GitHub is read with `gh api` when `gh` is on PATH (authenticated as `gh` is,
for example by GH_TOKEN), else over HTTPS with GITHUB_TOKEN when it is set.

The run prints a Markdown report to stdout, for a pull request body: a list of
the changes made, then a "Not bumped" section naming each tool that failed and
why, then a "Warnings" section. Each failure and warning is also printed to
stderr as a GitHub Actions `::error::` or `::warning::` line, with progress.
The run exits non-zero when a tool failed, after writing the others' bumps.

Usage:
  python3 tools/gen_tools_lock.py [--lock PATH]
"""

import argparse
import ast
import dataclasses
import hashlib
import json
import lzma
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
import zlib

LOCK = pathlib.Path(__file__).resolve().parent.parent / "crates/aspect-cli/src/builtins/aspect/private/lib/tools_lock.axl"

# The fewest versions a tool is seeded with.
SEED_VERSIONS = 3

# How many of a repository's most recent releases a run reads.
RELEASES_PAGE = 100

# Every version of every tool has a binary for each of these (os, cpu), in
# multitool's names, listed in this order.
PLATFORMS = [
    ("linux", "arm64"),
    ("linux", "x86_64"),
    ("macos", "arm64"),
    ("macos", "x86_64"),
    ("windows", "x86_64"),
]

# The order a binary entry's keys are written in, as multitool lockfiles do.
KEY_ORDER = ["kind", "url", "file", "sha256", "os", "cpu", "type"]

# The archive formats `std.archive.extract` reads, each with the `tarfile`
# mode that reads it (None for zip). A format is named as a binary's `type`
# names it, and an asset's name ends in `.` and its format. `tarfile` reads
# zstd only from Python 3.14, so `_archive_files` reads a zstd tar through the
# `zstd` command where it cannot.
ARCHIVE_FORMATS = {
    "tar": "r:",
    "tar.gz": "r:gz",
    "tgz": "r:gz",
    "tar.xz": "r:xz",
    "txz": "r:xz",
    "tar.zst": "r:zst",
    "tzst": "r:zst",
    "zip": None,
}

try:
    from compression.zstd import ZstdError as ZSTD_ERROR
except ImportError:
    ZSTD_ERROR = None

# What reading a damaged archive raises: `tarfile` and `zipfile` let a
# decompressor's or header parser's own errors through.
_READ_ERRORS = (tarfile.TarError, zipfile.BadZipFile, lzma.LZMAError, zlib.error, EOFError, OSError, ValueError, NotImplementedError) + ((ZSTD_ERROR,) if ZSTD_ERROR else ())


@dataclasses.dataclass(frozen=True)
class Asset:
    """One platform's release asset. `name` and `file` may use `{tag}` and
    `{version}`. `file` is the executable's path inside an archive, None for
    a plain binary; `type` is an archive's format when its name has none."""

    name: str
    file: str | None = None
    type: str | None = None


@dataclasses.dataclass(frozen=True)
class Tool:
    """A tool's GitHub repository, the prefix its tags put before the version,
    its asset per platform in PLATFORMS, and the oldest version it may be
    seeded with, if any."""

    repo: str
    tag_prefix: str
    assets: dict
    oldest: str | None = None


def _astral(name):
    """The per-target archives cargo-dist publishes for astral-sh tools."""
    return {
        ("linux", "arm64"): Asset(name + "-aarch64-unknown-linux-musl.tar.gz", file=name + "-aarch64-unknown-linux-musl/" + name),
        ("linux", "x86_64"): Asset(name + "-x86_64-unknown-linux-musl.tar.gz", file=name + "-x86_64-unknown-linux-musl/" + name),
        ("macos", "arm64"): Asset(name + "-aarch64-apple-darwin.tar.gz", file=name + "-aarch64-apple-darwin/" + name),
        ("macos", "x86_64"): Asset(name + "-x86_64-apple-darwin.tar.gz", file=name + "-x86_64-apple-darwin/" + name),
        ("windows", "x86_64"): Asset(name + "-x86_64-pc-windows-msvc.zip", file=name + ".exe"),
    }


def _go(name):
    """The plain binaries mvdan's Go tools publish, `<name>_<tag>_<os>_<arch>`."""
    return {
        ("linux", "arm64"): Asset(name + "_{tag}_linux_arm64"),
        ("linux", "x86_64"): Asset(name + "_{tag}_linux_amd64"),
        ("macos", "arm64"): Asset(name + "_{tag}_darwin_arm64"),
        ("macos", "x86_64"): Asset(name + "_{tag}_darwin_amd64"),
        ("windows", "x86_64"): Asset(name + "_{tag}_windows_amd64.exe"),
    }


TOOLS = {
    "buildifier": Tool(
        repo="bazel-contrib/buildtools",
        tag_prefix="v",
        assets={
            ("linux", "arm64"): Asset("buildifier-linux-arm64"),
            ("linux", "x86_64"): Asset("buildifier-linux-amd64"),
            ("macos", "arm64"): Asset("buildifier-darwin-arm64"),
            ("macos", "x86_64"): Asset("buildifier-darwin-amd64"),
            ("windows", "x86_64"): Asset("buildifier-windows-amd64.exe"),
        },
    ),
    "gofumpt": Tool(repo="mvdan/gofumpt", tag_prefix="v", assets=_go("gofumpt")),
    "ruff": Tool(repo="astral-sh/ruff", tag_prefix="", assets=_astral("ruff")),
    "shellcheck": Tool(
        repo="koalaman/shellcheck",
        tag_prefix="v",
        assets={
            ("linux", "arm64"): Asset("shellcheck-{tag}.linux.aarch64.tar.xz", file="shellcheck-{tag}/shellcheck"),
            ("linux", "x86_64"): Asset("shellcheck-{tag}.linux.x86_64.tar.xz", file="shellcheck-{tag}/shellcheck"),
            ("macos", "arm64"): Asset("shellcheck-{tag}.darwin.aarch64.tar.xz", file="shellcheck-{tag}/shellcheck"),
            ("macos", "x86_64"): Asset("shellcheck-{tag}.darwin.x86_64.tar.xz", file="shellcheck-{tag}/shellcheck"),
            ("windows", "x86_64"): Asset("shellcheck-{tag}.zip", file="shellcheck.exe"),
        },
        # The first release with a macOS arm64 binary.
        oldest="0.10.0",
    ),
    "shfmt": Tool(repo="mvdan/sh", tag_prefix="v", assets=_go("shfmt")),
    "ty": Tool(repo="astral-sh/ty", tag_prefix="", assets=_astral("ty")),
}

_VERSION = re.compile(r"[0-9]+(\.[0-9]+)*")


class Error(Exception):
    """A tool that cannot be bumped (a failed request, a missing asset, a bad
    digest, an unreadable tag), or a table not in this script's form."""


def tag_version(tool, tag):
    """The version `tag` names for `tool`: the tag without its `tag_prefix`,
    or None when the tag lacks the prefix or the rest is not dotted numbers
    (a prerelease tag such as `v1.0.0-rc1`)."""
    if not tag.startswith(tool.tag_prefix):
        return None
    version = tag[len(tool.tag_prefix) :]
    return version if _VERSION.fullmatch(version) else None


def version_key(version):
    """`version` as a tuple of numbers, for comparing."""
    return tuple(int(n) for n in version.split("."))


def stable_releases(tool, releases):
    """`{version: release}` for each of `releases` (GitHub API objects) that
    is stable: neither draft nor prerelease, with a tag `tag_version` reads."""
    stable = {}
    for release in releases:
        if release.get("draft") or release.get("prerelease"):
            continue
        version = tag_version(tool, release.get("tag_name") or "")
        if version is not None:
            stable[version] = release
    return stable


def check_latest(tool, releases):
    """An `Error` when the latest of `releases` (GitHub API objects), the one
    neither draft nor prerelease with the newest `created_at`, as GitHub picks
    its latest release, has a tag `tag_version` cannot read. Such a tag means
    the tool changed its tag pattern, and every release after it would be
    skipped."""
    published = [r for r in releases if not r.get("draft") and not r.get("prerelease")]
    if not published:
        return
    latest = max(published, key=lambda r: r.get("created_at") or "")
    tag = latest.get("tag_name") or ""
    if tag_version(tool, tag) is None:
        raise Error("the latest release of %s is tagged %r, which is not %s<N>(.<N>)*; update the tool's tag_prefix or tag_version" % (tool.repo, tag, tool.tag_prefix))


def check_listed(name, tool, listed, releases):
    """Check tool `name`'s `listed` versions (`{version: binaries}`) against
    `releases`, its repository's most recent releases, without downloading.
    An `Error` when an asset's listed digest is not the table's sha256: the
    release was re-uploaded with new bytes. Returns a warning for each listed
    version whose release is gone and each asset gone from its release. An
    asset is matched by the last part of its URL, its name in the release, so
    a repository renamed since still matches. A version older than every
    stable release read is checked only when `releases` is the repository's
    whole history (fewer than RELEASES_PAGE)."""
    stable = stable_releases(tool, releases)
    complete = len(releases) < RELEASES_PAGE
    floor = min((version_key(v) for v in stable), default=None)
    warnings = []
    for version, binaries in listed.items():
        release = stable.get(version)
        if release is None:
            if complete or (floor is not None and version_key(version) > floor):
                warnings.append("%s %s: %s has no stable release tagged %s%s; the table keeps it" % (name, version, tool.repo, tool.tag_prefix, version))
            continue
        assets = {a.get("browser_download_url", "").rsplit("/", 1)[-1]: a for a in release.get("assets", [])}
        for binary in binaries:
            asset = assets.get(binary["url"].rsplit("/", 1)[-1])
            if asset is None:
                warnings.append("%s %s: %s is gone from its release; the table keeps it" % (name, version, binary["url"]))
            elif asset.get("digest") and asset["digest"] != "sha256:" + binary["sha256"]:
                raise Error("%s %s: GitHub lists %s for %s, the table sha256:%s; the release was re-uploaded with new bytes" % (name, version, asset["digest"], binary["url"], binary["sha256"]))
    return warnings


def versions_to_add(tool, listed, available):
    """The versions of `available` to add to a tool with `listed` versions,
    oldest first: every one newer than the newest listed and, while the tool
    would have fewer than SEED_VERSIONS, the newest of those older than its
    oldest. None is older than the tool's `oldest`."""
    floor = version_key(tool.oldest) if tool.oldest else ()
    eligible = sorted((v for v in available if version_key(v) >= floor), key=version_key)
    if listed:
        newest = max(version_key(v) for v in listed)
        oldest = min(version_key(v) for v in listed)
        newer = [v for v in eligible if version_key(v) > newest]
        older = [v for v in eligible if version_key(v) < oldest]
    else:
        newer, older = [], eligible
    room = SEED_VERSIONS - len(listed) - len(newer)
    return (older[-room:] if room > 0 else []) + newer


def binaries_for(name, tool, version, release, hasher):
    """The multitool `binaries` list of `version` of tool `name`, from its
    GitHub `release`, one entry per platform in PLATFORMS. `hasher(asset,
    file, archive_type)` downloads the asset, checks it, and returns its
    sha256. An `Error` names the tool, version and platform whose asset is
    missing."""
    tag = release["tag_name"]
    assets = {a["name"]: a for a in release.get("assets", [])}
    binaries = []
    for os_name, cpu in PLATFORMS:
        spec = tool.assets[(os_name, cpu)]
        asset_name = spec.name.format(tag=tag, version=version)
        asset = assets.get(asset_name)
        if asset is None:
            raise Error("%s %s has no %s/%s asset %s in %s %s" % (name, version, os_name, cpu, asset_name, tool.repo, tag))
        file = spec.file.format(tag=tag, version=version) if spec.file else None
        binary = {
            "kind": "archive" if file else "file",
            "url": asset["browser_download_url"],
            "sha256": hasher(asset, file, spec.type),
            "os": os_name,
            "cpu": cpu,
        }
        if file:
            binary["file"] = file
        if spec.type:
            binary["type"] = spec.type
        binaries.append(binary)
    return binaries


def add_versions(table, name, entries):
    """`table` with `entries` (`{version: binaries}`) added to tool `name`,
    its versions in version order and `default` the newest. A version the
    table already lists is never replaced."""
    tool = table.get(name, {"versions": {}})
    clash = sorted(set(entries) & set(tool["versions"]))
    if clash:
        raise Error("%s: %s already listed" % (name, ", ".join(clash)))
    versions = dict(tool["versions"], **entries)
    ordered = {v: versions[v] for v in sorted(versions, key=version_key)}
    return dict(table, **{name: {"default": max(ordered, key=version_key), "versions": ordered}})


def summary(old, new):
    """The changes from table `old` to `new` as a Markdown list, one line per
    tool that changed: its default before and after, and the versions added.
    Empty when nothing changed."""
    lines = []
    for name in sorted(new):
        before = old.get(name, {"default": None, "versions": {}})
        added = [v for v in new[name]["versions"] if v not in before["versions"]]
        if not added:
            continue
        if before["default"] == new[name]["default"]:
            default = "default stays %s" % new[name]["default"]
        elif before["default"] is None:
            default = "default %s" % new[name]["default"]
        else:
            default = "%s -> %s" % (before["default"], new[name]["default"])
        lines.append("- %s: %s (added %s)" % (name, default, ", ".join(added)))
    return "\n".join(lines) + "\n" if lines else ""


def report(changes, failed, warnings):
    """The run's Markdown report: `changes` (a `summary`), then a "Not
    bumped" section with a line per `{tool: reason}` in `failed`, then a
    "Warnings" section with a line per warning. Empty when all three are."""
    sections = [changes] if changes else []
    if failed:
        sections.append("### Not bumped\n\n" + "".join("- %s: %s\n" % (name, failed[name]) for name in sorted(failed)))
    if warnings:
        sections.append("### Warnings\n\n" + "".join("- %s\n" % w for w in warnings))
    return "\n".join(sections)


HEADER = '''"""Built-in tool versions for `tools.axl`: per tool, its default version (the
newest it lists) and each version's rules_multitool `binaries` list.

Generated by tools/gen_tools_lock.py from each tool's GitHub releases; do not
edit. Run `python3 tools/gen_tools_lock.py` from the repository root to add new
releases. A version, once listed, keeps its binaries.
"""
'''


def _s(value):
    return json.dumps(value)


def render(table):
    """`table` as tools_lock.axl's text: tools sorted by name, versions in the
    order the table holds them, a binary's keys in KEY_ORDER."""
    lines = [HEADER, "TOOLS_LOCK = {"]
    for name in sorted(table):
        tool = table[name]
        lines.append("    %s: {" % _s(name))
        lines.append('        "default": %s,' % _s(tool["default"]))
        lines.append('        "versions": {')
        for version, binaries in tool["versions"].items():
            lines.append("            %s: [" % _s(version))
            for b in binaries:
                lines.append("                {")
                for key in KEY_ORDER + sorted(set(b) - set(KEY_ORDER)):
                    if key in b:
                        lines.append("                    %s: %s," % (_s(key), _s(b[key])))
                lines.append("                },")
            lines.append("            ],")
        lines.append("        },")
        lines.append("    },")
    lines.append("}")
    return "\n".join(lines) + "\n"


def parse(text):
    """The table in tools_lock.axl's `text`. An `Error` when it is not in the
    form `render` writes, since the run would then rewrite more than it
    adds."""
    module = ast.parse(text)
    table = None
    for node in module.body:
        if isinstance(node, ast.Assign) and [getattr(t, "id", None) for t in node.targets] == ["TOOLS_LOCK"]:
            table = ast.literal_eval(node.value)
    if not isinstance(table, dict):
        raise Error("no TOOLS_LOCK dict")
    if render(table) != text:
        raise Error("not in the form tools/gen_tools_lock.py writes; regenerate it rather than edit it")
    return table


def archive_format(name, archive_type):
    """The format, a key of ARCHIVE_FORMATS, that `std.archive.extract`
    unpacks the archive asset `name` in: `archive_type` when given, read as
    `extract` reads a `type` (any case, leading dots dropped), else the one
    `name` ends in. An `Error` when that is no format `extract` reads."""
    if archive_type:
        format = archive_type.lower().lstrip(".")
        if format not in ARCHIVE_FORMATS:
            raise Error("type %r is not an archive format std.archive.extract reads (%s)" % (archive_type, ", ".join(ARCHIVE_FORMATS)))
        return format
    for format in ARCHIVE_FORMATS:
        if name.lower().endswith("." + format):
            return format
    raise Error("%s names no archive format std.archive.extract reads; give its Asset a type" % name)


def _archive_files(path, format):
    """The names of the files in the archive at `path`, read in `format`, a
    key of ARCHIVE_FORMATS, as `std.archive.extract` will read it. A zstd tar
    is read through the `zstd` command when this Python's `tarfile` has no
    zstd. An `Error` when it cannot be read so, including a corrupt stream or
    header whose error the readers let through (_READ_ERRORS)."""
    try:
        if format == "zip":
            with zipfile.ZipFile(path) as z:
                return set(z.namelist())
        mode = ARCHIVE_FORMATS[format]
        try:
            with tarfile.open(path, mode) as t:
                return _tar_files(t)
        except tarfile.CompressionError:
            if mode != "r:zst":
                raise
        return _zstd_tar_files(path, format)
    except _READ_ERRORS as e:
        raise Error("not a readable %s archive: %s" % (format, e))


def _tar_files(t):
    """The names of the files in the open tar `t`."""
    return {m.name.removeprefix("./") for m in t.getmembers() if m.isfile()}


def _zstd_tar_files(path, format):
    """The names of the files in the zstd tar at `path`, of `format`,
    decompressed by the `zstd` command on PATH. An `Error` when there is none
    or it fails."""
    zstd = shutil.which("zstd")
    if not zstd:
        raise Error("reading a %s archive needs Python 3.14 with zstd, or the zstd command on PATH" % format)
    with tempfile.TemporaryFile() as tar:
        try:
            subprocess.run([zstd, "-d", "-q", "-c", "--", str(path)], stdout=tar, stderr=subprocess.PIPE, check=True)
        except subprocess.CalledProcessError as e:
            raise Error("not a readable %s archive: zstd: %s" % (format, e.stderr.decode(errors="replace").strip()))
        tar.seek(0)
        with tarfile.open(fileobj=tar, mode="r:") as t:
            return _tar_files(t)


class GitHub:
    """GitHub's API and release downloads, through `gh` when it is on PATH,
    else urllib with GITHUB_TOKEN when it is set. A failed request is an
    `Error`."""

    def __init__(self):
        self.gh = shutil.which("gh")
        self.token = os.environ.get("GITHUB_TOKEN")

    def releases(self, repo):
        """The repository's RELEASES_PAGE most recent releases."""
        path = "repos/%s/releases?per_page=%d" % (repo, RELEASES_PAGE)
        try:
            if self.gh:
                out = subprocess.run([self.gh, "api", path], check=True, stdout=subprocess.PIPE)
                return json.loads(out.stdout)
            req = urllib.request.Request("https://api.github.com/" + path, headers={"Accept": "application/vnd.github+json", "User-Agent": "aspect-cli-gen-tools-lock"})
            if self.token:
                req.add_header("Authorization", "Bearer " + self.token)
            with urllib.request.urlopen(req) as resp:
                return json.load(resp)
        except (subprocess.CalledProcessError, OSError, ValueError) as e:
            raise Error("reading %s's releases failed: %s" % (repo, e))

    def download(self, asset, out):
        """Write `asset`'s bytes to the open binary file `out`."""
        try:
            if self.gh:
                subprocess.run([self.gh, "api", "-H", "Accept: application/octet-stream", asset["url"]], check=True, stdout=out)
                return
            req = urllib.request.Request(asset["browser_download_url"], headers={"User-Agent": "aspect-cli-gen-tools-lock"})
            with urllib.request.urlopen(req) as resp:
                shutil.copyfileobj(resp, out)
        except (subprocess.CalledProcessError, OSError) as e:
            raise Error("downloading %s failed: %s" % (asset["browser_download_url"], e))

    def hasher(self, asset, file, archive_type=None):
        """Download `asset` and return its sha256, checked against GitHub's
        listed digest, and, for an archive, checked to hold `file` when read
        in the format `archive_format` gives for `archive_type` (its `type`,
        None for none) and its name. An asset GitHub does not mark uploaded
        is still being uploaded, and is refused unread, since its bytes are
        not final; so is an archive with no format `extract` reads."""
        url = asset["browser_download_url"]
        if asset.get("state", "uploaded") != "uploaded":
            raise Error("%s is still uploading (state %s); run again once it is uploaded" % (url, asset["state"]))
        format = archive_format(asset["name"], archive_type) if file else None
        print("hashing " + url, file=sys.stderr)
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / "asset"
            with open(path, "wb") as out:
                self.download(asset, out)
            with open(path, "rb") as f:
                digest = hashlib.file_digest(f, "sha256").hexdigest()
            listed = asset.get("digest")
            if listed and listed != "sha256:" + digest:
                raise Error("%s: downloaded sha256 %s, GitHub lists %s" % (url, digest, listed))
            if file:
                try:
                    files = _archive_files(path, format)
                except Error as e:
                    raise Error("%s: %s" % (url, e))
                if file not in files:
                    raise Error("%s has no %s" % (url, file))
        return digest


def update(table, github):
    """`(table, failed, warnings)`: `table` with every tool's versions to add
    (`versions_to_add`) added, `{tool: reason}` for each tool that failed and
    so added nothing, and the warnings from checking listed versions
    (`check_listed`).

    Any exception while updating one tool fails that tool alone, so a library
    raising something this script didn't anticipate (a damaged archive, an
    API change) can't stop the other tools' bumps."""
    failed = {}
    warnings = []
    for name, tool in sorted(TOOLS.items()):
        listed = table.get(name, {}).get("versions", {})
        try:
            releases = github.releases(tool.repo)
            check_latest(tool, releases)
            warnings.extend(check_listed(name, tool, listed, releases))
            stable = stable_releases(tool, releases)
            adding = versions_to_add(tool, listed, stable)
            if adding:
                entries = {v: binaries_for(name, tool, v, stable[v], github.hasher) for v in adding}
                table = add_versions(table, name, entries)
        except Error as e:
            failed[name] = str(e)
        except Exception as e:
            failed[name] = "unexpected %s: %s" % (type(e).__name__, e)
    return table, failed, warnings


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--lock", type=pathlib.Path, default=LOCK, help="the table to update; one that does not exist starts empty")
    args = parser.parse_args()

    try:
        old = parse(args.lock.read_text()) if args.lock.exists() else {}
    except Error as e:
        sys.exit("ERROR: %s: %s" % (args.lock, e))
    new, failed, warnings = update(old, GitHub())
    for w in warnings:
        print("::warning::" + w, file=sys.stderr)
    for name in sorted(failed):
        print("::error::%s not bumped: %s" % (name, failed[name]), file=sys.stderr)
    changes = summary(old, new)
    if changes:
        tmp = args.lock.with_name(args.lock.name + ".tmp")
        tmp.write_text(render(new))
        tmp.replace(args.lock)
    elif not failed:
        print("no new releases", file=sys.stderr)
    sys.stdout.write(report(changes, failed, warnings))
    if failed:
        sys.exit(1)


if __name__ == "__main__":
    main()
