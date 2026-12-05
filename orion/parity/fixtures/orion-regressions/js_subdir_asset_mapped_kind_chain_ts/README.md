# A subdirectory's file a my_ts renamed through a map_kind chain does not hold

`# gazelle:map_kind ts_project my_ts //:my.bzl` and `# gazelle:map_kind my_ts
my_ts2 //:my2.bzl`, with `imgs` a `my_ts` listing `img/logo.svg`. The merge
renames `imgs` to `my_ts2`, which the index reads as a `my_ts`, a kind no
language indexes, so `//:root`, a `ts_project` renamed `my_ts2` too, collects
`img/logo.svg` into its own `assets`. A known difference (docs/orion/plan.md,
Known differences): aspect-gazelle reads `//:root` as a `my_ts` too, which no
language resolves, so it leaves the import unresolved and `//:root` without
the file. The expected output is Orion's.
