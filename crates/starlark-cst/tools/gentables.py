#!/usr/bin/env python3
"""Prints the parser tables of a goyacc-generated parser as Rust constants.

Usage: python3 -I gentables.py PARSE_Y_GO

Reads the `yy*` tables and constants of buildtools' `build/parse.y.go` and prints
them as the `pub(crate) const` items of `src/tables.rs` and `src/tables_eaa4.rs`
(before rustfmt; see gentables.sh, which adds each file's header).
"""

import re
import sys

TABLES = [
    ("EXCA", "yyExca"), ("ACT", "yyAct"), ("PACT", "yyPact"), ("PGO", "yyPgo"),
    ("R1", "yyR1"), ("R2", "yyR2"), ("CHK", "yyChk"), ("DEF", "yyDef"),
    ("TOK1", "yyTok1"), ("TOK2", "yyTok2"),
]
CONSTANTS = [("LAST", "yyLast"), ("PRIVATE", "yyPrivate"), ("FLAG", "yyFlag")]


def table(src, name):
    m = re.search(r"var %s = \[\.\.\.\](int8|int16)\{(.*?)\n\}" % name, src, re.S)
    if m is None:
        raise SystemExit("gentables.py: no table %s" % name)
    return {"int8": "i8", "int16": "i16"}[m.group(1)], [int(x) for x in re.findall(r"-?\d+", m.group(2))]


def constant(src, name):
    return int(re.search(r"const %s = (-?\d+)" % name, src).group(1))


def main():
    src = open(sys.argv[1]).read()
    # The driver in parse.rs reads TOK1 and TOK2 only.
    if table(src, "yyTok3")[1] != [0]:
        raise SystemExit("gentables.py: yyTok3 is not empty")
    out = []
    for rust, go in TABLES:
        ty, values = table(src, go)
        out.append("pub(crate) const %s: [%s; %d] = [%s];\n" % (rust, ty, len(values), ", ".join(map(str, values))))
    out.append("".join("pub(crate) const %s: i32 = %d;\n" % (rust, constant(src, go)) for rust, go in CONSTANTS))
    sys.stdout.write("\n".join(out))


if __name__ == "__main__":
    main()
