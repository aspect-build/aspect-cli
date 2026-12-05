# A generated rule two `map_kind` steps down a chain provides its sources

`a/` maps `ts_project` to `my_ts` and `my_ts` to `my_ts2`, so the run writes
`//a` as a `my_ts2`, and the root's `main.ts` imports `./a/lib`. Orion
indexes a generated rule through the language that generated it, as Gazelle
v2's meta-resolver does, so `//a` provides `a/lib` and `//:root` depends on
it. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle reads `//a` as a `my_ts`, the kind one step before the end of
the chain, which no language indexes, so `//:root` depends on the raw file
`//a:lib.ts`, which Bazel rejects. The expected output is Orion's.
