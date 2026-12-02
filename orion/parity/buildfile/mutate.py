#!/usr/bin/env python3
"""Generates the full mutant set of the formatter parity corpus.

Usage: python3 -I mutate.py [--work=DIR] [--corpus=DIR] [--out=DIR]
                            [--seed=N] [--count=N]

Real BUILD and Starlark files are mostly formatted already, so `build.Format`
leaves them as they are. Each mutant takes an excerpt of a file of the full real
corpus (`--corpus`, default `<work>/full/corpus`, written by import.py), picks
the file name, and so the file type, it is formatted as (TARGETS: BUILD, `.bzl`,
MODULE.bazel, WORKSPACE, REPO.bazel, VENDOR.bazel, `*.build.bazel` and other
Starlark), and applies mutations that undo what the formatter does:

- rewrite-targeted (REWRITE_KINDS, one applied first, least used kind for the
  file type first): unsorted lists, loads and load symbols, loads below rules,
  reordered call arguments and `name` not first, other label spellings, other
  quoting and escapes (including bytes that are not UTF-8), trailing commas,
  `+`-concatenated lists, `select()`, `bazel_dep` and `use_repo` order, comments
  that stop or force sorting, non-string list elements, comments in `def`
  headers and one-line blocks, and the type syntax only eaa4d125b423 parses
  (annotated parameters, assignments and return types, `type` aliases, generic
  `def`s, type applications, `...`; TYPE_SNIPPETS and `random_type`);
- layout (LAYOUT_KINDS): joined and split lines, comments in every slot
  (whole-line, end-of-line, in lists and call arguments, after any token inside
  brackets), line breaks after any token inside brackets, blank lines, spacing,
  indentation, CRLF, tabs, a missing final newline, a byte order mark, trailing
  spaces, and statements of less common shapes (SNIPPETS).

The mutations are text edits at source positions from Python's `ast` and
`tokenize`, which read the Starlark these files use; the type syntax needs
Python 3.12 or later.

Every candidate is settled with the buildtools oracle at both commits (see
sets.py). A candidate is kept when a commit that parses it changes it and no
earlier kept case has the same input and file name. The eaa4d125b423 row is
recorded only for cases where that commit's result differs from the default
commit's (including a syntax error at one of them). The set goes to `--out`
(default `<work>/full/mutants`) with its manifest; case `<n>/<file name>`
records its per-case seed and mutation kinds.

The output depends only on the corpus, `--seed` and `--count`: candidate n draws
from `random.Random(seed * 1000003 + n)` (the recorded seed) and from the counts
of kinds the candidates before it used.
"""

import argparse
import ast
import os
import random
import shutil
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sets  # noqa: E402

SORTABLE = [
    "srcs", "deps", "data", "visibility", "hdrs", "exports", "runtime_deps",
    "textual_hdrs", "resources", "tags", "exported_deps", "implementation_deps",
    "plugins", "includes", "copts", "linkopts", "env", "outs", "default_visibility",
    "packages", "test_suites", "tests", "features",
]

LABEL_ARGS = {
    "srcs", "deps", "data", "visibility", "exports", "runtime_deps", "embed", "actual",
    "implementation_deps", "plugins", "default_visibility", "src", "resources", "hdrs",
    "toolchain", "tests", "packages", "dep", "label", "target", "library",
}

# File types a mutant is formatted as: type -> (weight, file names, source types).
TARGETS = {
    "build": (30, ["BUILD", "BUILD.bazel"], ["build"]),
    "bzl": (18, ["defs.bzl"], ["bzl", "bzl", "build"]),
    "module": (14, ["MODULE.bazel", "deps.MODULE.bazel"], ["module"]),
    "workspace": (10, ["WORKSPACE", "WORKSPACE.bazel"], ["workspace", "build"]),
    "default": (8, ["rules.star"], ["bzl", "build"]),
    "repo": (8, ["REPO.bazel"], ["build"]),
    "vendor": (4, ["VENDOR.bazel"], ["build", "module"]),
    "build-bazel-suffix": (8, ["pkg.build.bazel"], ["build"]),
}

LAYOUT_KINDS = [
    "join-lines", "split-line", "split-close", "comment-line", "comment-suffix",
    "comment-in-list", "comment-in-args", "blank-lines", "spacing", "reindent",
    "bytes", "snippet", "comment-anywhere", "newline-anywhere",
]

REWRITE_KINDS = {
    "shuffle-list": {"build", "bzl", "module", "workspace", "default", "repo", "vendor", "build-bazel-suffix"},
    "shuffle-loads": {"build", "bzl", "workspace", "default", "repo", "build-bazel-suffix"},
    "load-symbols": {"build", "bzl", "workspace", "default", "repo", "build-bazel-suffix"},
    "move-load": {"build", "bzl", "workspace", "default", "build-bazel-suffix"},
    "reorder-args": {"build", "bzl", "module", "workspace", "default", "repo", "vendor", "build-bazel-suffix"},
    "name-not-first": {"build", "workspace", "module", "build-bazel-suffix", "repo"},
    "labels": {"build", "bzl", "workspace", "default", "build-bazel-suffix", "module", "repo"},
    "quotes": {"build", "bzl", "module", "workspace", "default", "repo", "vendor", "build-bazel-suffix"},
    "trailing-comma": {"build", "bzl", "module", "workspace", "default", "repo", "vendor", "build-bazel-suffix"},
    "concat-list": {"build", "bzl", "workspace", "default", "build-bazel-suffix"},
    "select": {"build", "bzl", "default", "build-bazel-suffix"},
    "bazel-dep-order": {"module", "vendor"},
    "use-repo": {"module"},
    "def-header": {"bzl", "default"},
    "one-line-block": {"bzl", "default"},
    "sort-directives": {"build", "bzl", "workspace", "default", "build-bazel-suffix", "module"},
    "mixed-list": {"build", "bzl", "workspace", "default", "build-bazel-suffix"},
    "type-syntax": {"build", "bzl", "default", "repo", "build-bazel-suffix"},
}


class Src:
    """Source bytes with `ast` positions (lines from 1, UTF-8 byte columns)."""

    def __init__(self, data):
        self.data = data
        self.starts = [0]
        for i, b in enumerate(data):
            if b == 0x0A:
                self.starts.append(i + 1)

    def off(self, line, col):
        return self.starts[line - 1] + col

    def span(self, node):
        return self.off(node.lineno, node.col_offset), self.off(node.end_lineno, node.end_col_offset)

    def seg(self, node):
        s, e = self.span(node)
        return self.data[s:e]

    def line_span(self, first, last):
        """Byte span of lines first..last including the last newline."""
        end = self.starts[last] if last < len(self.starts) else len(self.data)
        return self.starts[first - 1], end


def apply(data, edits):
    """Applies non-overlapping (start, end, bytes) edits."""
    out = data
    last = None
    for s, e, rep in sorted(edits, key=lambda x: (x[0], x[1]), reverse=True):
        if last is not None and e > last:
            return None
        out = out[:s] + rep + out[e:]
        last = s
    return out


def parse(data):
    try:
        return ast.parse(data)
    except (SyntaxError, ValueError, RecursionError):
        return None


def is_load(stmt):
    return (
        isinstance(stmt, ast.Expr)
        and isinstance(stmt.value, ast.Call)
        and isinstance(stmt.value.func, ast.Name)
        and stmt.value.func.id == "load"
    )


def call_name(call):
    if isinstance(call.func, ast.Name):
        return call.func.id
    if isinstance(call.func, ast.Attribute):
        return call.func.attr
    return ""


def calls(tree):
    return [n for n in ast.walk(tree) if isinstance(n, ast.Call)]


def permute(rnd, items):
    """A permutation of `items` that differs from it when possible."""
    for _ in range(8):
        p = list(items)
        rnd.shuffle(p)
        if p != list(items):
            return p
    return list(reversed(items))


def slot_shuffle(src, rnd, nodes):
    """Edits that permute the source texts of `nodes` among their positions."""
    texts = [src.seg(n) for n in nodes]
    order = permute(rnd, list(range(len(nodes))))
    return [(*src.span(n), texts[j]) for n, j in zip(nodes, order)]


# Excerpts.


def excerpt(data, tree, rnd, max_bytes):
    """A slice of a file: an optional header, some of its loads and a window of
    top-level statements with the comments and blank lines before each."""
    if len(data) <= max_bytes and rnd.random() < 0.25:
        return data
    src = Src(data)
    stmts = tree.body
    if not stmts:
        return None
    nlines = len(src.starts)
    lead = []
    prev = 0
    for s in stmts:
        lead.append(prev + 1)
        prev = max(prev, s.end_lineno)

    def text(i):
        s, e = src.line_span(lead[i], min(stmts[i].end_lineno, nlines))
        return data[s:e]

    loads = [i for i, s in enumerate(stmts) if is_load(s)]
    others = [i for i, s in enumerate(stmts) if not is_load(s)] or loads
    start = rnd.choice(others)
    parts = []
    if rnd.random() < 0.6:
        for i in loads:
            if i < start and rnd.random() < 0.7:
                parts.append(text(i))
    size = sum(len(p) for p in parts)
    i = start
    want = rnd.randint(1, 6)
    taken = 0
    while i < len(stmts) and taken < want:
        t = text(i)
        if taken and size + len(t) > max_bytes:
            break
        parts.append(t)
        size += len(t)
        taken += 1
        i += 1
    out = b"".join(parts).lstrip(b"\n")
    if not out.endswith(b"\n"):
        out += b"\n"
    return out


# Rewrite-targeted mutations: each returns new bytes or None when it does not
# apply.


def lists_in_args(tree, sortable_first, rnd, min_len=2):
    found = []
    for c in calls(tree):
        for k in c.keywords:
            if isinstance(k.value, ast.List) and len(k.value.elts) >= min_len:
                found.append((k.arg in SORTABLE, k.value))
        for a in c.args:
            if isinstance(a, ast.List) and len(a.elts) >= min_len:
                found.append((False, a))
    if not found:
        return None
    pref = [n for s, n in found if s]
    if sortable_first and pref and rnd.random() < 0.8:
        return rnd.choice(pref)
    return rnd.choice([n for _, n in found])


def m_shuffle_list(data, tree, rnd, ctx):
    node = lists_in_args(tree, True, rnd)
    if node is None:
        return None
    return apply(data, slot_shuffle(Src(data), rnd, node.elts))


def m_shuffle_loads(data, tree, rnd, ctx):
    loads = [s for s in tree.body if is_load(s)]
    if len(loads) < 2:
        return None
    return apply(data, slot_shuffle(Src(data), rnd, loads))


def m_load_symbols(data, tree, rnd, ctx):
    loads = [s.value for s in tree.body if is_load(s)]
    if not loads:
        return None
    call = rnd.choice(loads)
    src = Src(data)
    items = sorted(call.args[1:] + call.keywords, key=lambda n: (n.lineno, n.col_offset))
    if not items:
        return None
    if len(items) >= 2 and rnd.random() < 0.7:
        return apply(data, slot_shuffle(src, rnd, items))
    # A duplicate symbol, which the rewrite removes.
    _, e = src.span(items[-1])
    return apply(data, [(e, e, b", " + src.seg(rnd.choice(items)))])


def m_move_load(data, tree, rnd, ctx):
    body = tree.body
    loads = [i for i, s in enumerate(body) if is_load(s)]
    if not loads or len(body) < 2:
        return None
    i = rnd.choice(loads)
    later = [j for j in range(len(body)) if j > i and not is_load(body[j])]
    if not later:
        return None
    j = rnd.choice(later)
    src = Src(data)
    ls, le = src.line_span(body[i].lineno, body[i].end_lineno)
    ts, te = src.line_span(body[j].lineno, body[j].end_lineno)
    text = data[ls:le]
    if not text.endswith(b"\n"):
        text += b"\n"
    insert = te
    sep = b"" if data[:insert].endswith(b"\n") else b"\n"
    return apply(data, [(ls, le, b""), (insert, insert, sep + text)])


def rule_calls(tree, min_kw=2):
    return [c for c in calls(tree) if len([k for k in c.keywords if k.arg]) >= min_kw]


def m_reorder_args(data, tree, rnd, ctx):
    cs = rule_calls(tree)
    if not cs:
        return None
    c = rnd.choice(cs)
    kws = [k for k in c.keywords if k.arg]
    return apply(data, slot_shuffle(Src(data), rnd, kws))


def m_name_not_first(data, tree, rnd, ctx):
    cs = [c for c in rule_calls(tree) if any(k.arg == "name" for k in c.keywords)]
    if not cs:
        return None
    c = rnd.choice(cs)
    kws = [k for k in c.keywords if k.arg]
    name = next(k for k in kws if k.arg == "name")
    other = rnd.choice([k for k in kws if k is not name])
    src = Src(data)
    return apply(data, [(*src.span(name), src.seg(other)), (*src.span(other), src.seg(name))])


def simple_strings(data, tree):
    """String constants written as one plain single-line token."""
    src = Src(data)
    out = []
    for n in ast.walk(tree):
        if isinstance(n, ast.Constant) and isinstance(n.value, str) and n.lineno == n.end_lineno:
            seg = src.seg(n)
            if seg[:1] in (b'"', b"'") and not seg.startswith((b'"""', b"'''")):
                try:
                    if ast.literal_eval(seg.decode()) == n.value:
                        out.append(n)
                except (SyntaxError, ValueError):
                    pass
    return out


def quote(value, q):
    body = value.replace("\\", "\\\\").replace(q, "\\" + q).replace("\n", "\\n").replace("\t", "\\t")
    return q + body + q


def label_variants(value, ctx):
    """Other spellings of a label, as written in BUILD files."""
    out = []
    pkg = ctx["pkg"]
    if value.startswith("@") or value.startswith("//"):
        repo, sep, rest = value.partition("//")
        if not sep:
            if value.startswith("@") and "//" not in value:
                out.append(value + "//:" + value.lstrip("@"))
            return out
        path, colon, name = rest.partition(":")
        last = path.rsplit("/", 1)[-1]
        if not colon and last:
            out.append("%s//%s:%s" % (repo, path, last))
        if colon and name == last:
            out.append("%s//%s" % (repo, path))
        if colon and repo and not path and name == repo.lstrip("@"):
            out.append(repo)
        if not repo:
            out.append("@//" + rest)
            if path == pkg and colon:
                out.append(":" + name)
        if repo == "@" or repo.startswith("@@"):
            out.append("//" + rest if repo == "@" else "@" + repo.lstrip("@") + "//" + rest)
    elif value.startswith(":"):
        out.append(value[1:])
        out.append("//%s%s" % (pkg, value))
    elif value and not value.startswith(("$", "-", "/")) and " " not in value:
        out.append(":" + value)
        out.append("//%s:%s" % (pkg, value))
    return [v for v in out if v != value]


def m_labels(data, tree, rnd, ctx):
    src = Src(data)
    cands = []
    for c in calls(tree):
        for k in c.keywords:
            if k.arg not in LABEL_ARGS:
                continue
            vals = []
            if isinstance(k.value, ast.List):
                vals = k.value.elts
            elif isinstance(k.value, ast.Constant):
                vals = [k.value]
            for v in vals:
                if isinstance(v, ast.Constant) and isinstance(v.value, str) and label_variants(v.value, ctx):
                    cands.append(v)
    ok = set(map(id, simple_strings(data, tree)))
    cands = [c for c in cands if id(c) in ok]
    if not cands:
        return None
    edits = []
    for n in rnd.sample(cands, min(len(cands), rnd.randint(1, 4))):
        q = src.seg(n)[:1].decode()
        edits.append((*src.span(n), quote(rnd.choice(label_variants(n.value, ctx)), q).encode()))
    return apply(data, edits)


def requote(value, rnd):
    """A different, equivalent spelling of a string literal."""
    choice = rnd.randrange(8)
    if choice == 7:
        # Escapes of bytes that are not UTF-8 on their own.
        q = rnd.choice("'\"")
        b = rnd.randrange(0x80, 0x100)
        esc = rnd.choice(["\\x%02x" % b, "\\%03o" % b])
        i = rnd.randrange(len(value) + 1)
        return q + quote(value[:i], q)[1:-1] + esc + quote(value[i:], q)[1:-1] + q
    if choice == 0:
        return quote(value, "'")
    if choice == 1:
        return quote(value, '"')
    if choice == 2 and value and value.isascii():
        i = rnd.randrange(len(value))
        body = quote(value[:i], '"')[1:-1] + "\\x%02x" % ord(value[i]) + quote(value[i + 1 :], '"')[1:-1]
        return '"' + body + '"'
    if choice == 3 and value and value.isascii():
        i = rnd.randrange(len(value))
        body = quote(value[:i], "'")[1:-1] + "\\%03o" % ord(value[i]) + quote(value[i + 1 :], "'")[1:-1]
        return "'" + body + "'"
    if choice == 4 and "\\" not in value and '"' not in value and "\n" not in value:
        return 'r"' + value + '"'
    if choice == 5 and '"' not in value and "\\" not in value and "\n" not in value:
        return '"""' + value + '"""'
    return quote(value + rnd.choice(["'", '"', "\t", "\\", "\u00e9"]), rnd.choice("'\""))


def m_quotes(data, tree, rnd, ctx):
    strs = simple_strings(data, tree)
    if not strs:
        return None
    src = Src(data)
    edits = []
    for n in rnd.sample(strs, min(len(strs), rnd.randint(1, 5))):
        edits.append((*src.span(n), requote(n.value, rnd).encode()))
    return apply(data, edits)


def containers(tree):
    out = []
    for n in ast.walk(tree):
        if isinstance(n, (ast.List, ast.Tuple, ast.Dict)) and (n.elts if not isinstance(n, ast.Dict) else n.values):
            out.append(n)
        elif isinstance(n, ast.Call) and (n.args or n.keywords):
            out.append(n)
    return out


def last_item(n):
    if isinstance(n, ast.Dict):
        return n.values[-1]
    if isinstance(n, ast.Call):
        return max(n.args + n.keywords, key=lambda x: (x.end_lineno, x.end_col_offset))
    return n.elts[-1]


def m_trailing_comma(data, tree, rnd, ctx):
    src = Src(data)
    cs = [c for c in containers(tree) if not (isinstance(c, ast.Tuple) and len(c.elts) == 1)]
    rnd.shuffle(cs)
    for c in cs[:5]:
        _, ce = src.span(c)
        _, le = src.span(last_item(c))
        between = data[le : ce - 1]
        if b"#" in between:
            continue
        if isinstance(c, ast.Tuple) and not data[ce - 1 : ce] == b")":
            continue
        stripped = between.lstrip()
        if stripped.startswith(b","):
            k = le + (len(between) - len(stripped))
            return apply(data, [(k, k + 1, b"")])
        return apply(data, [(le, le, b",")])
    return None


def m_concat_list(data, tree, rnd, ctx):
    node = lists_in_args(tree, True, rnd)
    if node is None:
        node = lists_in_args(tree, True, rnd, min_len=1)
    if node is None:
        return None
    src = Src(data)
    items = [src.seg(e) for e in node.elts]
    form = rnd.randrange(3)
    if form == 0 and len(items) >= 2:
        i = rnd.randrange(1, len(items))
        text = b"[" + b", ".join(items[:i]) + b"] + [" + b", ".join(items[i:]) + b"]"
    elif form == 1:
        text = src.seg(node) + b' + glob(["*.%s"])' % rnd.choice([b"txt", b"h", b"py"])
    else:
        text = b"[" + items[-1] + b"] + " + src.seg(node)
    return apply(data, [(*src.span(node), text)])


def m_select(data, tree, rnd, ctx):
    src = Src(data)
    sel = [c for c in calls(tree) if call_name(c) == "select" and c.args and isinstance(c.args[0], ast.Dict)]
    if sel and rnd.random() < 0.4:
        d = rnd.choice(sel).args[0]
        if len(d.keys) >= 2 and all(k is not None for k in d.keys):
            pairs = []
            for k, v in zip(d.keys, d.values):
                s, _ = src.span(k)
                _, e = src.span(v)
                pairs.append((s, e))
            texts = [data[s:e] for s, e in pairs]
            order = permute(rnd, list(range(len(pairs))))
            return apply(data, [(s, e, texts[j]) for (s, e), j in zip(pairs, order)])
    node = lists_in_args(tree, True, rnd, min_len=1)
    if node is None:
        return None
    items = [src.seg(e) for e in node.elts]
    other = b"[" + b", ".join(permute(rnd, items)) + b"]"
    cond = rnd.choice([b'"//conditions:default"', b'":opt"', b'"@platforms//os:linux"', b"'//:debug'"])
    first, second = (cond, b'"//conditions:default"') if cond != b'"//conditions:default"' else (cond, b'":other"')
    nl = rnd.choice([b" ", b"\n        "])
    text = b"select({" + nl + first + b": " + other + b"," + nl + second + b": " + src.seg(node) + b"})"
    if rnd.random() < 0.5:
        text = src.seg(node) + b" + " + text
    return apply(data, [(*src.span(node), text)])


def top_calls(tree, name):
    return [s for s in tree.body if isinstance(s, ast.Expr) and isinstance(s.value, ast.Call) and call_name(s.value) == name]


def m_bazel_dep_order(data, tree, rnd, ctx):
    src = Src(data)
    deps = top_calls(tree, "bazel_dep")
    choice = rnd.randrange(3)
    if choice == 0 and len(deps) >= 2:
        return apply(data, slot_shuffle(src, rnd, deps))
    if choice == 1 and deps:
        d = rnd.choice(deps).value
        dev = [k for k in d.keywords if k.arg == "dev_dependency"]
        if dev:
            s, e = src.span(dev[0])
            prev = data[:s].rstrip()
            if prev.endswith(b","):
                s = len(prev) - 1
            return apply(data, [(s, e, b"")])
        _, le = src.span(last_item(d))
        return apply(data, [(le, le, b", dev_dependency = True")])
    if deps:
        d = rnd.choice(deps)
        seg = src.seg(d)
        if b"\n" in seg:
            joined = b" ".join(x.strip() for x in seg.split(b"\n") if x.strip()).replace(b"( ", b"(").replace(b", )", b")")
            return apply(data, [(*src.span(d), joined)])
        c = d.value
        parts = [src.seg(x) for x in sorted(c.args + c.keywords, key=lambda n: (n.lineno, n.col_offset))]
        if not parts:
            return None
        text = src.seg(c.func) + b"(\n    " + b",\n    ".join(parts) + b",\n)"
        return apply(data, [(*src.span(d), text)])
    return None


def m_use_repo(data, tree, rnd, ctx):
    src = Src(data)
    urs = [c for c in top_calls(tree, "use_repo") if len(c.value.args) >= 2]
    if not urs:
        return None
    c = rnd.choice(urs).value
    items = sorted(c.args[1:] + c.keywords, key=lambda n: (n.lineno, n.col_offset))
    if len(items) >= 2 and rnd.random() < 0.6:
        return apply(data, slot_shuffle(src, rnd, items))
    _, e = src.span(items[-1])
    extra = rnd.choice([b'my_alias = "some_repo"', src.seg(items[0]), b'"zz_repo"', b'"aa_repo"'])
    return apply(data, [(e, e, b", " + extra)])


def m_def_header(data, tree, rnd, ctx):
    src = Src(data)
    defs = [n for n in ast.walk(tree) if isinstance(n, ast.FunctionDef) and n.args.args and n.lineno < n.body[0].lineno]
    defs = [d for d in defs if d.args.args[-1].end_lineno == d.lineno]
    if not defs:
        return None
    d = rnd.choice(defs)
    params = d.args.args
    p = rnd.choice(params)
    _, e = src.span(p)
    if p is not params[-1]:
        after = data.index(b",", e) + 1
        return apply(data, [(after, after, b"  # %s\n        " % rnd.choice([b"param", b"note", b"keep"]))])
    close = data.index(b")", e)
    return apply(data, [(e, close, b",  # last\n")])


def m_one_line_block(data, tree, rnd, ctx):
    src = Src(data)
    blocks = []
    for n in ast.walk(tree):
        if isinstance(n, (ast.If, ast.For)) and len(n.body) == 1 and not n.orelse:
            b = n.body[0]
            if isinstance(b, (ast.Return, ast.Expr, ast.Assign, ast.Pass, ast.AugAssign)) and b.lineno == b.end_lineno and b.lineno > n.lineno:
                blocks.append((n, b))
    if not blocks:
        return None
    n, b = rnd.choice(blocks)
    colon_line_end = src.starts[b.lineno - 1]
    head = data[: colon_line_end].rstrip()
    if not head.endswith(b":"):
        return None
    bs, be = src.line_span(b.lineno, b.lineno)
    stmt = data[bs:be].strip()
    if b"#" in stmt:
        return None
    tail = rnd.choice([b"", b"  # inline"])
    return apply(data, [(len(head), be, b" " + stmt + tail + b"\n")])


# Layout mutations: text edits by lines; a result that no longer parses is dropped
# when it is settled.


def lines_of(data):
    return data.split(b"\n")


def m_join_lines(data, tree, rnd, ctx):
    ls = lines_of(data)
    if len(ls) < 3:
        return None
    for _ in range(rnd.randint(1, 3)):
        if len(ls) < 2:
            break
        i = rnd.randrange(len(ls) - 1)
        if b"#" in ls[i]:
            continue
        ls[i] = ls[i] + b" " + ls.pop(i + 1).lstrip()
    return b"\n".join(ls)


def m_split_line(data, tree, rnd, ctx):
    ls = lines_of(data)
    for _ in range(rnd.randint(1, 3)):
        i = rnd.randrange(len(ls))
        l = ls[i]
        js = [j for j, c in enumerate(l) if c in b"([{,"]
        if js and b"#" not in l and b'"""' not in l:
            j = rnd.choice(js)
            ls[i] = l[: j + 1]
            ls.insert(i + 1, b" " * rnd.choice([0, 4, 8, 3]) + l[j + 1 :].lstrip())
    return b"\n".join(ls)


def m_split_close(data, tree, rnd, ctx):
    ls = lines_of(data)
    for _ in range(rnd.randint(1, 3)):
        i = rnd.randrange(len(ls))
        l = ls[i]
        js = [j for j, c in enumerate(l) if c in b")]}"]
        if js and b"#" not in l:
            j = rnd.choice(js)
            ls[i] = l[:j]
            ls.insert(i + 1, b" " * rnd.choice([0, 4]) + l[j:])
    return b"\n".join(ls)


def comment(rnd, n):
    return b"# " + rnd.choice([b"note", b"keep", b"TODO: x", b"c%d" % n, b"", b"#"])


def m_comment_line(data, tree, rnd, ctx):
    ls = lines_of(data)
    for _ in range(rnd.randint(1, 3)):
        i = rnd.randrange(len(ls) + 1)
        ls.insert(i, b" " * rnd.choice([0, 0, 2, 4, 8]) + comment(rnd, i))
    return b"\n".join(ls)


def m_comment_suffix(data, tree, rnd, ctx):
    ls = lines_of(data)
    for _ in range(rnd.randint(1, 3)):
        i = rnd.randrange(len(ls))
        if ls[i].strip() and b"#" not in ls[i] and b'"""' not in ls[i]:
            ls[i] += b" " * rnd.choice([1, 2, 4]) + comment(rnd, i)
    return b"\n".join(ls)


def m_comment_in(data, tree, rnd, nodes, items_of):
    """Inserts a comment line before an item, after the opening bracket, or after
    an item of one of `nodes`."""
    if not nodes:
        return None
    src = Src(data)
    n = rnd.choice(nodes)
    items = items_of(n)
    where = rnd.randrange(3)
    if where == 0 and items:
        s, _ = src.span(rnd.choice(items))
        return apply(data, [(s, s, comment(rnd, s) + b"\n" + b" " * rnd.choice([0, 4, 8]))])
    if where == 1 and items:
        s, _ = src.span(items[0])
        open_at = data.rindex(b"(" if isinstance(n, ast.Call) else b"[" if isinstance(n, ast.List) else b"{", 0, s)
        return apply(data, [(open_at + 1, open_at + 1, b"  " + comment(rnd, s) + b"\n")])
    if items:
        it = rnd.choice(items)
        _, e = src.span(it)
        rest = data[e:]
        k = e + (len(rest) - len(rest.lstrip(b" ")))
        if data[k : k + 1] == b",":
            k += 1
        return apply(data, [(k, k, b"  " + comment(rnd, e) + b"\n")])
    return None


def m_comment_in_list(data, tree, rnd, ctx):
    nodes = [n for n in ast.walk(tree) if isinstance(n, (ast.List, ast.Dict)) and (n.keys if isinstance(n, ast.Dict) else n.elts)]
    return m_comment_in(data, tree, rnd, nodes, lambda n: n.elts if isinstance(n, ast.List) else [k for k in n.keys if k is not None])


def m_comment_in_args(data, tree, rnd, ctx):
    nodes = [c for c in calls(tree) if c.args or c.keywords]
    return m_comment_in(
        data, tree, rnd, nodes, lambda c: sorted(c.args + c.keywords, key=lambda n: (n.lineno, n.col_offset))
    )


def m_blank_lines(data, tree, rnd, ctx):
    ls = lines_of(data)
    for _ in range(rnd.randint(1, 4)):
        i = rnd.randrange(len(ls) + 1)
        for _ in range(rnd.randint(1, 3)):
            ls.insert(i, b" " * rnd.choice([0, 0, 4]))
    return b"\n".join(ls)


def m_spacing(data, tree, rnd, ctx):
    ls = lines_of(data)
    for _ in range(rnd.randint(1, 6)):
        i = rnd.randrange(len(ls))
        l = ls[i]
        if b"#" in l or b'"' in l.split(b"=")[0]:
            continue
        op = rnd.randrange(4)
        if op == 0:
            ls[i] = l.replace(b" = ", b"=", 1)
        elif op == 1:
            ls[i] = l.replace(b", ", b",", 1)
        elif op == 2:
            ls[i] = l.replace(b"=", b"  =  ", 1) if b"==" not in l else l
        else:
            ls[i] = l.rstrip() + b" " * rnd.randint(1, 3)
    return b"\n".join(ls)


def m_reindent(data, tree, rnd, ctx):
    src = Src(data)
    inner = set()
    for n in ast.walk(tree):
        if isinstance(n, (ast.List, ast.Call, ast.Dict)) and n.end_lineno > n.lineno:
            inner.update(range(n.lineno + 1, n.end_lineno + 1))
    if not inner:
        return None
    ls = lines_of(data)
    for i in rnd.sample(sorted(inner), min(len(inner), rnd.randint(1, 3))):
        ls[i - 1] = b" " * rnd.choice([0, 1, 2, 3, 6, 12]) + ls[i - 1].lstrip()
    return b"\n".join(ls)


def m_sort_directives(data, tree, rnd, ctx):
    """Unsorts a list and marks it, an element or its rule with a comment that
    stops or changes sorting."""
    node = lists_in_args(tree, True, rnd)
    if node is None:
        return None
    src = Src(data)
    edits = slot_shuffle(src, rnd, node.elts)
    where = rnd.randrange(4)
    if where == 0:
        _, e = src.span(rnd.choice(node.elts))
        edits.append((e, e, b"  # keep"))
    elif where == 1:
        s, _ = src.span(node)
        edits.append((s + 1, s + 1, b"  # do not sort\n"))
    elif where == 2:
        s, _ = src.span(node.elts[0])
        edits.append((s, s, b"# keep sorted\n"))
    else:
        stmt = next(st for st in tree.body if st.lineno <= node.lineno <= st.end_lineno)
        s, _ = src.line_span(stmt.lineno, stmt.lineno)
        edits.append((s, s, rnd.choice([b"# buildifier: leave-alone\n", b"# keep\n"])))
    return apply(data, edits)


def m_mixed_list(data, tree, rnd, ctx):
    """Unsorts a list and adds a non-string element, or a blank line, inside it."""
    node = lists_in_args(tree, True, rnd)
    if node is None:
        return None
    src = Src(data)
    edits = slot_shuffle(src, rnd, node.elts)
    s, _ = src.span(rnd.choice(node.elts))
    extra = rnd.choice([b"SOME_LIST", b'"//x:" + NAME', b'Label("//y:z")', b"SOME[0]", b'"zz" if X else "aa"', b"f(1)", b""])
    sep = b",\n\n" if rnd.random() < 0.5 else b", "
    edits.append((s, s, (extra + sep) if extra else b"\n\n"))
    return apply(data, edits)


def m_bytes(data, tree, rnd, ctx):
    """A whole-file byte-level change: CRLF line ends, tab indentation, no final
    newline, a byte order mark, or trailing whitespace."""
    choice = rnd.randrange(5)
    if choice == 0:
        return data.replace(b"\n", b"\r\n")
    if choice == 1:
        return b"\n".join(b"\t" + l[4:] if l.startswith(b"    ") and rnd.random() < 0.5 else l for l in data.split(b"\n"))
    if choice == 2:
        return data.rstrip(b"\n")
    if choice == 3:
        return b"\xef\xbb\xbf" + data
    return b"\n".join(l + b" " * rnd.randint(1, 3) if l and rnd.random() < 0.3 else l for l in data.split(b"\n"))


SNIPPETS = [
    b"X = 0x1F + 0o17 + 1e5 + 1.0 + 10 // 3 % 2 - -1\n",
    b"Y = [x * 2 for x in range(10) if x % 2 == 0]  # comprehension\n",
    b'Z = {k: v for k, v in {"b": 1, "a": 2}.items()}\n',
    b"F = lambda x, y = 1: x + y\n",
    b'C = "a" if True else "b"\n',
    b'S = ("implicit"\n     "concatenation")\n',
    b'T = "%s-%d" % ("x", 1)\n',
    b"U = SOME[1:2] + SOME[::2] + SOME[-1:]\n",
    b"V = not A and (B or C) and D in E and F not in G\n",
    b"W = 1 < 2 <= 3 != 4 == 4 >= 3 > 2\n",
    b"a = 1; b = 2\n",
    b"P = (1,)\nQ = ()\nR = 1, 2\n",
    b"E = []  # empty\nG = {}\nH = [  # empty with comment\n]\n",
    b"x = [\n    1,\n    # trailing comment in list\n]\n",
    b'def f(a, *args, b = 1, **kwargs):\n    """Docstring.\n\n    More.\n    """\n    if a:\n        pass\n    elif b:  # elif\n        return\n    else:\n        # else comment\n        for x in args:\n            if x:\n                continue\n            break\n    return kwargs\n',
    b"def g():\n    x = 1\n\n    # comment at end of block\n\n# comment after block\n",
    b"call(\n    1,\n    *ARGS,\n    **KWARGS\n)\n",
    b"call(a = 1, # c1\n     b = 2 # c2\n     )\n",
    b'L = ["b", "a"] + [  # tail\n    "d",\n    "c",\n]\n',
    b'D = {\n    "b": 1,  # b\n    # before a\n    "a": 2,\n}\n',
    b"x = (\n    # leading\n    1 +\n    2  # two\n)\n",
    b'x += ["c", "b"]\nx |= Y\n',
    b'"""Module docstring."""\n',
    b'x = "\\a\\b\\f\\v\\0\\101\\x7f\\u00e9\\U0001F600"\n',
    b"x = r'raw \\d \"q\"' + '''triple 'single' '''\n",
    b"#!/usr/bin/env python\n#no space comment\n#\n",
    b"x = a.b.c(d).e[f]\n",
    b"x = -1 + +2 - ~3\n",
    b"for (a, b) in c:\n    pass\n",
    b"x = [\n    a for a in b\n    # comment in comprehension\n    if a\n]\n",
]


# Statements in the type syntax of eaa4d125b423, which 2eb4fccefb52 does not parse.
TYPE_SNIPPETS = [
    b"type Pair[K, V] = dict[K, list[V]] | None\n",
    b"type T = Callable[[\n    int,\n    str,\n], int]\n",
    b'type R = struct[{\n    "name": str,\n    "data": Sequence[int] | None,\n}, ...]\n',
    b"type Long = \\\n    dict[str, int]\n",
    b"x: list[\n    # first\n    int,\n    str\n    # last\n] = [1, \"a\"]\n",
    b"y: int\nz: typing.Mapping[str, typing.Sequence[int]] = {}\n",
    b"def g[T, U](a: T, *args: U, b: (int) = 1, **kwargs: dict[str, U]) -> T | None:\n    return a\n",
    b"def h(\n    a: list[int],  # a\n    b: tuple[int, ...]\n    # before the paren\n) -> dict[str, int]:  # after the colon\n    pass\n",
    b"def k() -> None: pass\n# after a one-line def\n",
    b"for x in y: pass\n# after a one-line for\n",
    b"type E[T,] = (T, ...)\n",
    b"v: (int, str) = (1, \"a\")\n",
]


def random_type(rnd, depth=0):
    """A random type expression of the eaa4d125b423 grammar."""
    names = [b"int", b"str", b"bool", b"None", b"Any", b"typing.Sequence", b"T", b"Label"]
    r = rnd.random() if depth < 3 else 0
    if r < 0.4:
        return rnd.choice(names)
    if r < 0.6:
        args = [random_type(rnd, depth + 1) for _ in range(rnd.randint(1, 3))]
        return rnd.choice([b"list", b"dict", b"tuple", b"typing.Mapping"]) + b"[" + b", ".join(args) + b"]"
    if r < 0.7:
        return random_type(rnd, depth + 1) + b" | " + random_type(rnd, depth + 1)
    if r < 0.8:
        params = b", ".join(random_type(rnd, depth + 1) for _ in range(rnd.randint(0, 2)))
        return b"Callable[[" + params + b"], " + random_type(rnd, depth + 1) + b"]"
    if r < 0.9:
        return b'struct[{"a": ' + random_type(rnd, depth + 1) + b"}, ...]"
    return b"(" + random_type(rnd, depth + 1) + rnd.choice([b"", b", " + random_type(rnd, depth + 1)]) + b")"


def m_type_syntax(data, tree, rnd, ctx):
    """Adds type syntax that only eaa4d125b423 parses: annotations on the
    parameters and return type of a `def` (with type parameters), an annotation
    on a top-level assignment, or a statement from TYPE_SNIPPETS."""
    src = Src(data)
    defs = [n for n in ast.walk(tree) if isinstance(n, ast.FunctionDef) and n.args.args]
    assigns = [s for s in tree.body if isinstance(s, ast.Assign) and len(s.targets) == 1 and isinstance(s.targets[0], ast.Name)]
    choice = rnd.random()
    if defs and choice < 0.4:
        d = rnd.choice(defs)
        edits = []
        for a in d.args.args:
            if a.annotation is None and rnd.random() < 0.7:
                _, e = src.span(a)
                edits.append((e, e, b": " + random_type(rnd)))
        if d.returns is None and rnd.random() < 0.5:
            colon = data.rindex(b":", 0, src.span(d.body[0])[0])
            close = data.rindex(b")", 0, colon) + 1
            edits.append((close, close, b" -> " + random_type(rnd)))
        if rnd.random() < 0.3:
            name_end = data.index(b"(", src.off(d.lineno, d.col_offset))
            edits.append((name_end, name_end, b"[T]"))
        return apply(data, edits) if edits else None
    if assigns and choice < 0.7:
        a = rnd.choice(assigns)
        _, e = src.span(a.targets[0])
        return apply(data, [(e, e, b": " + random_type(rnd))])
    at = rnd.choice([0] + [src.line_span(s.lineno, s.end_lineno)[1] for s in tree.body])
    sep = b"" if at == 0 or data[:at].endswith(b"\n") else b"\n"
    return apply(data, [(at, at, sep + rnd.choice(TYPE_SNIPPETS))])


def m_snippet(data, tree, rnd, ctx):
    """Inserts a statement of a less common shape between two top-level
    statements."""
    src = Src(data)
    at = rnd.choice([0] + [src.line_span(s.lineno, s.end_lineno)[1] for s in tree.body])
    sep = b"" if at == 0 or data[:at].endswith(b"\n") else b"\n"
    return apply(data, [(at, at, sep + rnd.choice(SNIPPETS) + rnd.choice([b"", b"\n"]))])


def bracket_gaps(data):
    """Byte offsets just after a token inside brackets, where a line break or a
    comment does not change the meaning."""
    import io
    import tokenize

    src = Src(data)
    gaps = []
    depth = 0
    try:
        for tok in tokenize.tokenize(io.BytesIO(data).readline):
            if tok.type == tokenize.OP and tok.string in "([{":
                depth += 1
            elif tok.type == tokenize.OP and tok.string in ")]}":
                depth -= 1
            if depth > 0 and tok.type in (tokenize.OP, tokenize.NAME, tokenize.STRING, tokenize.NUMBER):
                line = tok.end[0]
                col = len(tok.line.split("\n")[0][: tok.end[1]].encode()) if tok.start[0] == tok.end[0] else None
                if col is not None:
                    gaps.append(src.off(line, col))
    except (tokenize.TokenError, SyntaxError, IndexError):
        return []
    return gaps


def m_comment_anywhere(data, tree, rnd, ctx):
    gaps = bracket_gaps(data)
    if not gaps:
        return None
    return apply(data, [(g, g, b"  " + comment(rnd, g) + b"\n") for g in sorted(set(rnd.sample(gaps, min(len(gaps), rnd.randint(1, 4)))))])


def m_newline_anywhere(data, tree, rnd, ctx):
    gaps = bracket_gaps(data)
    if not gaps:
        return None
    return apply(data, [(g, g, b"\n" + b" " * rnd.choice([0, 2, 4, 8])) for g in sorted(set(rnd.sample(gaps, min(len(gaps), rnd.randint(1, 6)))))])


MUTATIONS = {
    "shuffle-list": m_shuffle_list,
    "shuffle-loads": m_shuffle_loads,
    "load-symbols": m_load_symbols,
    "move-load": m_move_load,
    "reorder-args": m_reorder_args,
    "name-not-first": m_name_not_first,
    "labels": m_labels,
    "quotes": m_quotes,
    "trailing-comma": m_trailing_comma,
    "concat-list": m_concat_list,
    "select": m_select,
    "bazel-dep-order": m_bazel_dep_order,
    "use-repo": m_use_repo,
    "def-header": m_def_header,
    "one-line-block": m_one_line_block,
    "join-lines": m_join_lines,
    "split-line": m_split_line,
    "split-close": m_split_close,
    "comment-line": m_comment_line,
    "comment-suffix": m_comment_suffix,
    "comment-in-list": m_comment_in_list,
    "comment-in-args": m_comment_in_args,
    "blank-lines": m_blank_lines,
    "spacing": m_spacing,
    "reindent": m_reindent,
    "sort-directives": m_sort_directives,
    "mixed-list": m_mixed_list,
    "type-syntax": m_type_syntax,
    "bytes": m_bytes,
    "snippet": m_snippet,
    "comment-anywhere": m_comment_anywhere,
    "newline-anywhere": m_newline_anywhere,
}


def mutate(kind, data, tree, rnd, ctx):
    """Applies mutation `kind`; None when it does not apply or its edits do not
    fit the text."""
    try:
        return MUTATIONS[kind](data, tree, rnd, ctx)
    except (ValueError, IndexError):
        return None


def source_pool(corpus):
    """Corpus inputs by file type, each with its parsed tree."""
    import importlib.util

    spec = importlib.util.spec_from_file_location("orion_import", os.path.join(sets.HERE, "import.py"))
    imp = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(imp)
    pool = {}
    for row in sets.read_manifest(corpus):
        name = row["case"]
        with open(os.path.join(corpus, name + ".in"), "rb") as f:
            data = f.read()
        tree = parse(data)
        if tree is None or not tree.body:
            continue
        pool.setdefault(imp.file_type(name), []).append((name, data, tree))
    return pool


def make_case(n, seed, pool, used):
    """Builds candidate n: returns (file name, input bytes, kinds) or None."""
    rnd = random.Random(seed * 1000003 + n)
    types = sorted(TARGETS)
    target = rnd.choices(types, weights=[TARGETS[t][0] for t in types])[0]
    _, names, source_types = TARGETS[target]
    st = rnd.choice(source_types)
    if not pool.get(st):
        return None
    src_name, data, tree = rnd.choice(pool[st])
    data = excerpt(data, tree, rnd, rnd.choice([600, 1200, 2400]))
    tree = parse(data) if data else None
    if tree is None:
        return None
    pkg = os.path.dirname(src_name.split("/", 1)[1]) if "/" in src_name else ""
    ctx = {"pkg": pkg}

    rewrite = sorted(k for k, ok in REWRITE_KINDS.items() if target in ok)
    rnd.shuffle(rewrite)
    rewrite.sort(key=lambda k: used.get((target, k), 0))
    kinds = []
    for k in rewrite:
        out = mutate(k, data, tree, rnd, ctx)
        if out is not None and out != data and parse(out) is not None:
            data, tree = out, parse(out)
            kinds.append(k)
            break
    extra = rnd.choice([0, 0, 1, 1, 2, 3, 6, 10])
    if not kinds:
        extra = max(extra, 1)
    for _ in range(extra):
        pool_kinds = LAYOUT_KINDS if rnd.random() < 0.6 else rewrite
        k = rnd.choice(pool_kinds)
        out = mutate(k, data, tree, rnd, ctx)
        if out is None or out == data:
            continue
        data = out
        kinds.append(k)
        t = parse(data)
        if t is None:
            break
        tree = t
    if not kinds:
        return None
    for k in kinds:
        used[(target, k)] = used.get((target, k), 0) + 1
    if not data.endswith(b"\n") and rnd.random() < 0.8:
        data += b"\n"
    return target, rnd.choice(names), data, kinds


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--work", default=sets.DEFAULT_WORK)
    parser.add_argument("--corpus")
    parser.add_argument("--out")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--count", type=int, default=6000)
    args = parser.parse_args()
    corpus = args.corpus or os.path.join(args.work, "full", "corpus")
    out = args.out or os.path.join(args.work, "full", "mutants")

    pool = source_pool(corpus)
    used = {}
    cands = []
    for n in range(args.count):
        c = make_case(n, args.seed, pool, used)
        if c is not None:
            target, fname, data, kinds = c
            cands.append(("%05d/%s" % (n, fname), target, data, args.seed * 1000003 + n, kinds))

    sets.reset_dir(out)
    stage = os.path.join(out, ".stage")
    os.makedirs(stage)
    paths = []
    for name, _, data, _, _ in cands:
        p = os.path.join(stage, name.replace("/", "_"))
        with open(p, "wb") as f:
            f.write(data)
        paths.append((name, p))
    settled = sets.settle_all(args.work, paths)

    rows = []
    seen = set()
    stats = {"no-parse": 0, "unchanged": 0, "duplicate": 0}
    for name, target, data, seed, kinds in cands:
        results = {c: settled[c][name] for c in sets.COMMITS}
        outs = sets.outcomes(results)
        if outs is None:
            stats["no-parse"] += 1
            continue
        if all(r is None or r == data for r in results.values()):
            stats["unchanged"] += 1
            continue
        key = (data, os.path.basename(name))
        if key in seen:
            stats["duplicate"] += 1
            continue
        seen.add(key)
        for row in sets.store_case(out, name, data, outs):
            row.update(seed=str(seed), kinds=",".join(kinds))
            rows.append(row)
    shutil.rmtree(stage)
    sets.write_manifest(
        out, rows, "# mutate.py --seed=%d --count=%d; type and kinds per case.\n" % (args.seed, args.count)
    )
    print(
        "kept %d of %d candidates (%d rows) in %s; dropped %s"
        % (len(seen), len(cands), len(rows), out, ", ".join("%d %s" % (v, k) for k, v in sorted(stats.items())))
    )


if __name__ == "__main__":
    main()
