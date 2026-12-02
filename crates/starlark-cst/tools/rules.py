#!/usr/bin/env python3
"""Lists the rules of a goyacc grammar by number, and maps one grammar's rules
onto another's.

Usage: python3 -I rules.py PARSE_Y [OTHER_PARSE_Y]

Numbers the rules of buildtools' `build/parse.y` as goyacc does (in order of
appearance, from 1) and prints `number<TAB>rule`. With a second grammar it
prints, for each rule of OTHER_PARSE_Y, its number there, the number of the same
rule in PARSE_Y (or `-`) and the rule: the table `eaa4_action` in
`src/parse.rs` is read off this listing for the 2eb4fccefb52 and eaa4d125b423
grammars (rules whose action changed keep their numbers and are told apart in
`reduce`).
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
    """The rules of a grammar file in goyacc's order, as `lhs: rhs` strings."""
    body = open(path).read().split("\n%%\n")[1]
    toks = tokens(body)
    out, lhs, rhs = [], None, None
    for k, (kind, text) in enumerate(toks):
        if kind == "sym" and k + 1 < len(toks) and toks[k + 1][0] == ":":
            if rhs is not None:
                out.append((lhs, rhs))
            lhs, rhs = text, []
        elif kind == "|":
            out.append((lhs, rhs))
            rhs = []
        elif kind == "sym":
            rhs.append(text)
    out.append((lhs, rhs))
    return ["%s: %s" % (l, " ".join(r)) for l, r in out]


def main():
    base = rules(sys.argv[1])
    if len(sys.argv) == 2:
        for i, r in enumerate(base, 1):
            print("%d\t%s" % (i, r))
        return
    index = {}
    for i, r in enumerate(base, 1):
        index.setdefault(r, i)
    for i, r in enumerate(rules(sys.argv[2]), 1):
        print("%d\t%s\t%s" % (i, index.get(r, "-"), r))


if __name__ == "__main__":
    main()
