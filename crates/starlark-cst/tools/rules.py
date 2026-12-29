#!/usr/bin/env python3
"""Lists the rules of a goyacc grammar by number, or how a new grammar
renumbers them.

Usage: python3 -I rules.py PARSE_Y
       python3 -I rules.py OLD_PARSE_Y NEW_PARSE_Y

Numbers the rules of buildtools' `build/parse.y` as goyacc does (in order of
appearance, from 1), the numbers `reduce` in `src/parse.rs` matches on. With one
grammar it prints `number<TAB>rule`. With two, the synced grammar and a new
one, it prints `old<TAB>new<TAB>rule` for each rule of the new grammar, `old`
being the number of the same rule in the old grammar or `-` for a rule the new
grammar adds, then `old<TAB>-<TAB>rule` for each rule it drops: the
renumbering a new grammar's `reduce` needs.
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


def main():
    paths = sys.argv[1:]
    if len(paths) == 1:
        for i, r in enumerate(rules(paths[0]), 1):
            print("%d\t%s" % (i, text(r)))
        return
    if len(paths) != 2:
        raise SystemExit(__doc__.split("\n\n")[1])
    old = {text(r): i for i, r in enumerate(rules(paths[0]), 1)}
    kept = set()
    for i, r in enumerate(rules(paths[1]), 1):
        n = old.get(text(r))
        kept.add(text(r))
        print("%s\t%d\t%s" % ("-" if n is None else n, i, text(r)))
    for t, n in sorted(old.items(), key=lambda kv: kv[1]):
        if t not in kept:
            print("%d\t-\t%s" % (n, t))


if __name__ == "__main__":
    main()
