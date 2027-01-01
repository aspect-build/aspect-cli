# Formatter sync tools

`starlark-cst` and `bazel-starlark` reproduce `build.Format` of one buildtools
release. The mechanism is Rust; the policy is the generated AXL profile
`buildifier.axl` in `crates/aspect-cli/src/builtins/aspect/starlark_format/`.

`buildtools.json` is the ledger: the synced release (its commit, tag, Go module
and version, the goyacc version that generated its parser, the commit whose
grammar the parser implements as `grammar`, and the release synced before it as
`previous`), and the review of every upstream commit since `previous` that
touches `build/`, `labels/` or `tables/` outside tests: what was ported in Rust
(`ported`), the profile fields it changed (`policy`), or why it changes nothing
`build.Format` does (`none`).

## Syncing a buildtools release

```sh
python3 -I crates/starlark-cst/tools/sync.py v10.3.0
```

replaces the synced release in the ledger, lists the upstream changes the
ledger does not review, regenerates the parser tables for a new grammar, pins
the `build.Format` oracle (`orion/parity/reference/buildfmt`) to the release,
in its `go.mod` and in the reference toolchain's `versions.json` (the parity
harness also formats aspect-gazelle's output with it), generates
`buildifier.axl` from it, imports the release's `build/testdata`,
settles the formatter sets at the release and runs the corpus test, writing its
failures in the agent loop's groups format. See the script's docstring for the
steps. Port each listed upstream commit's mechanism changes in Rust and review
it in the ledger, port a new grammar (below) and set `grammar` to the synced
commit, then rerun until nothing is listed and every case passes.

`sync.py` needs the `build.Format` oracle's sources in
`orion/parity/reference/buildfmt` and the agent loop in `orion/parity/loop`,
which this repository does not have yet, so it cannot run here.

## Parser tables

`src/tables.rs` holds the LALR(1) tables of buildtools' Starlark grammar
(`build/parse.y`) at the synced release, taken from the `build/parse.y.go`
goyacc generated, with the grammar's token codes. Regenerate it from the
repository root with

```sh
crates/starlark-cst/tools/gentables.sh [WORK_DIR]
```

which needs git, go, python3 and rustfmt. It fetches buildtools' `build/` into
WORK_DIR (default a temporary directory), checks that the ledger's goyacc
reproduces the checked-in `build/parse.y.go`, and writes the table file with
`gentables.py` and rustfmt.

- `gentables.py PARSE_Y_GO COMMIT` prints a generated parser's tables as a Rust
  module.
- `rules.py PARSE_Y` numbers a grammar's rules as goyacc does; `rules.py OLD NEW`
  maps the rule numbers of one grammar to those of the next.

`reduce` in `src/parse.rs` matches goyacc's rule numbers, so a new grammar needs
its arms renumbered with `rules.py OLD NEW` and the actions of the rules it adds.
`sync.py` regenerates the tables and lists the grammar as not ported until the
ledger's `grammar` names a commit with the synced release's `build/parse.y.go`.
