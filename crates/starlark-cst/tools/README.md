# Parser table tools

`src/tables.rs` and `src/tables_eaa4.rs` are the LALR(1) tables of buildtools'
Starlark grammar (`build/parse.y`) at buildtools 2eb4fccefb52 and eaa4d125b423,
taken from the `build/parse.y.go` goyacc generated at each commit. Regenerate
both from the repository root with

```sh
crates/starlark-cst/tools/gentables.sh [WORK_DIR]
```

which needs git, go and rustfmt. For each commit it fetches buildtools' `build/`
into WORK_DIR (default a temporary directory), checks that goyacc v0.24.0
(`golang.org/x/tools/cmd/goyacc@v0.24.0`) run on `build/parse.y` reproduces the
checked-in `build/parse.y.go`, and writes the table file with `gentables.py`
and rustfmt, keeping its header comment. It ends by printing the rules of the
eaa4d125b423 grammar, each with the number of the same rule in the 2eb4fccefb52
grammar or `-`; `eaa4_action` in `src/parse.rs` maps rules by that listing.

- `gentables.py PARSE_Y_GO` prints a generated parser's tables as Rust
  constants.
- `rules.py PARSE_Y [OTHER_PARSE_Y]` numbers a grammar's rules as goyacc does,
  and with a second grammar maps its rules onto the first's.

The commits are pinned in `gentables.sh`; supporting another commit means adding
it there with a table file, its grammar actions in `src/parse.rs` and a
`Buildtools` variant.
