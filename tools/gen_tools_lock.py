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
hold the tool's executable. A platform without its asset, an asset still being
uploaded, a digest that does not match, or an archive without the executable
stops the run, and nothing is written.

GitHub is read with `gh api` when `gh` is on PATH (authenticated as `gh` is,
for example by GH_TOKEN), else over HTTPS with GITHUB_TOKEN when it is set.

The changes made are printed to stdout as a Markdown list, for a pull request
body; progress goes to stderr.

Usage:
  python3 tools/gen_tools_lock.py [--lock PATH]
"""

import argparse
import ast
import dataclasses
import hashlib
import json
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

LOCK = pathlib.Path(__file__).resolve().parent.parent / "crates/aspect-cli/src/builtins/aspect/private/lib/tools_lock.axl"

# The fewest versions a tool is seeded with.
SEED_VERSIONS = 3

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
    """A run that cannot go on: a missing asset, a bad digest, a table not in
    this script's form."""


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


def _archive_files(path, archive_type):
    """The names of the files in the archive at `path`, of `archive_type`
    (`zip`, `tar.gz`, ...); any tar compression is read from the content."""
    if archive_type == "zip":
        with zipfile.ZipFile(path) as z:
            return set(z.namelist())
    with tarfile.open(path) as t:
        return {m.name.removeprefix("./") for m in t.getmembers() if m.isfile()}


class GitHub:
    """GitHub's API and release downloads, through `gh` when it is on PATH,
    else urllib with GITHUB_TOKEN when it is set."""

    def __init__(self):
        self.gh = shutil.which("gh")
        self.token = os.environ.get("GITHUB_TOKEN")

    def releases(self, repo):
        """The repository's 100 most recent releases."""
        path = "repos/%s/releases?per_page=100" % repo
        if self.gh:
            out = subprocess.run([self.gh, "api", path], check=True, stdout=subprocess.PIPE)
            return json.loads(out.stdout)
        req = urllib.request.Request("https://api.github.com/" + path, headers={"Accept": "application/vnd.github+json", "User-Agent": "aspect-cli-gen-tools-lock"})
        if self.token:
            req.add_header("Authorization", "Bearer " + self.token)
        with urllib.request.urlopen(req) as resp:
            return json.load(resp)

    def download(self, asset, out):
        """Write `asset`'s bytes to the open binary file `out`."""
        if self.gh:
            subprocess.run([self.gh, "api", "-H", "Accept: application/octet-stream", asset["url"]], check=True, stdout=out)
            return
        req = urllib.request.Request(asset["browser_download_url"], headers={"User-Agent": "aspect-cli-gen-tools-lock"})
        with urllib.request.urlopen(req) as resp:
            shutil.copyfileobj(resp, out)

    def hasher(self, asset, file, archive_type=None):
        """Download `asset` and return its sha256, checked against GitHub's
        listed digest, and, for an archive, checked to hold `file`.
        `archive_type` is the archive's format, None to read it from the
        asset's name. An asset GitHub does not mark uploaded is still being
        uploaded, and is refused unread, since its bytes are not final."""
        url = asset["browser_download_url"]
        if asset.get("state", "uploaded") != "uploaded":
            raise Error("%s is still uploading (state %s); run again once it is uploaded" % (url, asset["state"]))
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
            if file and file not in _archive_files(path, archive_type or ("zip" if asset["name"].endswith(".zip") else "tar")):
                raise Error("%s has no %s" % (url, file))
        return digest


def update(table, github):
    """`table` with every tool's versions to add (`versions_to_add`) added."""
    for name, tool in sorted(TOOLS.items()):
        listed = table.get(name, {}).get("versions", {})
        stable = stable_releases(tool, github.releases(tool.repo))
        adding = versions_to_add(tool, listed, stable)
        if adding:
            entries = {v: binaries_for(name, tool, v, stable[v], github.hasher) for v in adding}
            table = add_versions(table, name, entries)
    return table


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--lock", type=pathlib.Path, default=LOCK, help="the table to update; one that does not exist starts empty")
    args = parser.parse_args()

    try:
        old = parse(args.lock.read_text()) if args.lock.exists() else {}
        new = update(old, GitHub())
    except Error as e:
        sys.exit("ERROR: %s: %s" % (args.lock, e))
    changes = summary(old, new)
    if not changes:
        print("no new releases", file=sys.stderr)
        return
    args.lock.write_text(render(new))
    sys.stdout.write(changes)


if __name__ == "__main__":
    main()
