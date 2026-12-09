# A deleted package's rule two `map_kind` steps down a chain is removed

The root maps `ts_project` to `my_ts` and `my_ts` to `my_ts2`, and
`a/BUILD.bazel` holds `my_ts2(name = "a", srcs = ["lib.ts"])`, but `a/lib.ts`
is gone. JS marks a rule empty at any step of the chain, as its collision
check reads it, and the empty rule follows the whole chain, so Orion removes
the rule and its load. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle takes one step, so it leaves the rule, naming a
missing source, as it is. The expected output is Orion's.
