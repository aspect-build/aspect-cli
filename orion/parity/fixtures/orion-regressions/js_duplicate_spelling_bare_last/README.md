# Two spellings of one name are two imports

The root's tsconfig maps `foo` to `lib/foo`, and `main.ts` imports `./foo`,
which no file provides, then `foo`. A known difference (docs/orion/plan.md,
Known differences): aspect-gazelle keys a target's imports by workspace path,
`foo` for both, and keeps the last statement, so it resolves `foo` to `//lib`
and exits 0; Orion keeps both imports and fails on the unresolved `./foo`,
which writes nothing. The expected output is Orion's.
`js_duplicate_spelling_bare_first`, the statements in the other order, fails
in both; `js_tsconfig_paths_bare_import`, `foo` alone, resolves to `//lib` in
both.
