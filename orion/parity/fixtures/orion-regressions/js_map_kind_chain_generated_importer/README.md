# A generated rule two `map_kind` steps down a chain is resolved

`app/` maps `ts_project` to `my_ts` and `my_ts` to `my_ts2`, so the run
writes `//app` as a `my_ts2`; its `main.ts` imports `../lib`, which the
root's `ts_project` provides. Orion resolves a generated rule through the
language that generated it, as Gazelle v2's meta-resolver does, so `//app`
depends on `//:root`. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle reads `//app` as a `my_ts`, which no language
resolves, so `//app` gets no `deps`. The expected output is Orion's.
