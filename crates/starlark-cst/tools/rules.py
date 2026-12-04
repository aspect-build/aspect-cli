#!/usr/bin/env python3
"""Lists the rules of goyacc grammars by number, and numbers their actions.

Usage: python3 -I rules.py PARSE_Y [OTHER_PARSE_Y...]

Numbers the rules of buildtools' `build/parse.y` as goyacc does (in order of
appearance, from 1). With one grammar it prints `number<TAB>rule`. With a chain
of grammars, oldest first, it prints for each rule of each grammar
`grammar<TAB>number<TAB>action<TAB>rule`, where `action` is the number of the
grammar action in `src/parse.rs` the rule runs (see `action_ids`).
"""

import re
import sys


def tokens(body):
    """The grammar section as (kind, text) tokens; actions are single tokens."""
    i, n, out = 0, len(body), []
    while i < n:
        c = body[i]
        if body.startswith("//", i):
            i = body.index("\n", i)
        elif body.startswith("/*", i):
            i = body.index("*/", i) + 2
        elif c == "{":
            depth, j = 0, i
            while True:
                if body.startswith("//", j):
                    j = body.index("\n", j)
                    continue
                if body[j] == "{":
                    depth += 1
                elif body[j] == "}":
                    depth -= 1
                    if depth == 0:
                        break
                elif body[j] in "\"`":
                    q, j = body[j], j + 1
                    while body[j] != q:
                        j += 2 if body[j] == "\\" else 1
                j += 1
            out.append(("action", body[i : j + 1]))
            i = j + 1
        elif c.isspace():
            i += 1
        elif c == "'":
            j = body.index("'", i + 3 if body[i + 1] == "\\" else i + 1)
            out.append(("sym", body[i : j + 1]))
            i = j + 1
        elif c in ":|;":
            out.append((c, c))
            i += 1
        elif body.startswith("%prec", i):
            m = re.match(r"%prec\s+\S+", body[i:])
            i += m.end()
        else:
            m = re.match(r"[A-Za-z_][A-Za-z_0-9]*", body[i:])
            if m is None:
                raise SystemExit("rules.py: unexpected %r" % body[i : i + 40])
            out.append(("sym", m.group(0)))
            i += m.end()
    return out


def rules(path):
    """The rules of a grammar file in goyacc's order, as (lhs, rhs, action)
    with the action's code without whitespace, or None for a rule without
    one."""
    body = open(path).read().split("\n%%\n")[1]
    toks = tokens(body)
    out, lhs, rhs, action = [], None, None, None
    for k, (kind, text) in enumerate(toks):
        if kind == "sym" and k + 1 < len(toks) and toks[k + 1][0] == ":":
            if rhs is not None:
                out.append((lhs, rhs, action))
            lhs, rhs, action = text, [], None
        elif kind == "|":
            out.append((lhs, rhs, action))
            rhs, action = [], None
        elif kind == "sym":
            if action is not None:
                raise SystemExit("rules.py: %s has an action before %s" % (lhs, text))
            rhs.append(text)
        elif kind == "action":
            action = re.sub(r"\s+", "", text)
    out.append((lhs, rhs, action))
    return out


def text(rule):
    return "%s: %s" % (rule[0], " ".join(rule[1]))


def action_ids(paths):
    """The grammar action each rule of each grammar in `paths` (oldest first)
    runs, as one list per grammar. A rule runs the action of the same rule in an
    earlier grammar; else, with the same left side, length and action code as
    an earlier grammar's rule, that rule's action; else a new action numbered
    `200 * k + rule` for the k-th grammar (the oldest grammar's rules are their
    own actions). A rule whose action changed between grammars keeps one
    number; `src/parse.rs` tells the variants apart by feature."""
    by_text, by_code, out = {}, {}, []
    for k, path in enumerate(paths):
        rs = rules(path)
        ids = []
        for i, r in enumerate(rs, 1):
            code_key = (r[0], len(r[1]), r[2])
            if text(r) in by_text:
                ids.append(by_text[text(r)])
            elif r[2] is not None and code_key in by_code:
                ids.append(by_code[code_key])
            else:
                ids.append(200 * k + i)
        for r, a in zip(rs, ids):
            by_text.setdefault(text(r), a)
            if r[2] is not None:
                by_code.setdefault((r[0], len(r[1]), r[2]), a)
        out.append(ids)
    return out


def main():
    paths = sys.argv[1:]
    if len(paths) == 1:
        for i, r in enumerate(rules(paths[0]), 1):
            print("%d\t%s" % (i, text(r)))
        return
    for k, (path, ids) in enumerate(zip(paths, action_ids(paths))):
        for i, (r, a) in enumerate(zip(rules(path), ids), 1):
            print("%d\t%d\t%d\t%s" % (k, i, a, text(r)))


if __name__ == "__main__":
    main()
