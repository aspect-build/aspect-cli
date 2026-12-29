# Formatter sync tools

`starlark-cst` and `bazel-starlark` reproduce buildtools' `build.Format`. The
mechanism is Rust, with each behaviour that buildtools commits disagree on as a
named feature (`starlark_cst::Feature`, `bazel_starlark::profile::Feature`); the
policy is an AXL profile per synced commit in
`crates/aspect-cli/src/builtins/aspect/starlark_format/`.

`buildtools.json` is the ledger: the synced buildtools commits, oldest first
(the oldest is the default commit of the parity sets), each with its Go module,
the goyacc version that generated its parser, its profile and the grammar and
other features it has; and the review of every upstream commit between them that
touches `build/` or `tables/` outside tests: the grammar or other features it
added, the profile fields it changed (`policy`), or why it changes nothing
`build.Format` does (`none`).

## Syncing a buildtools commit

```sh
python3 -I crates/starlark-cst/tools/sync.py v10.2.0 --default
```

generates the commit's profile from buildtools' `tables` and the policy its
`build` package keeps in code, lists the upstream changes the ledger does not
review, regenerates parser tables for a new grammar, settles the formatter sets
at the commit (a new manifest column) and runs the corpus test against the new
profile, writing its failures in the agent loop's groups format. See the
script's docstring for the steps. Review each listed upstream commit in the
ledger; one that adds mechanism needs a new feature, ported in Rust, before the
profile can name it.

`sync.py` needs the `build.Format` oracle's sources in
`orion/parity/reference/buildfmt` and the agent loop in `orion/parity/loop`,
which this repository does not have yet, so it cannot run here.

## Parser tables

`src/tables_<commit>.rs` are the LALR(1) tables of buildtools' Starlark grammar
(`build/parse.y`) at each synced commit whose grammar differs from the earlier
ones', taken from the `build/parse.y.go` goyacc generated, with each grammar's
token codes, the grammar features it implements and the grammar action each rule
runs. Regenerate them from the repository root with

```sh
crates/starlark-cst/tools/gentables.sh [WORK_DIR]
```

which needs git, go, python3 and rustfmt. For each synced commit it fetches
buildtools' `build/` into WORK_DIR (default a temporary directory), checks that
the ledger's goyacc reproduces the checked-in `build/parse.y.go`, and writes the
table file with `gentables.py` and rustfmt.

- `gentables.py PARSE_Y_GO COMMIT FEATURES PARSE_Y...` prints a generated
  parser's tables as a Rust module.
- `rules.py PARSE_Y [PARSE_Y...]` numbers a grammar's rules as goyacc does, and
  with a chain of grammars numbers the grammar actions each rule runs.

A new grammar's tables need a line in `TABLES` in `src/parse.rs`, and the
actions of the rules it adds in `reduce`.
