# A deleted package's load of a chain's first step a dict reads is kept

`js_map_kind_chain_deleted_package` with `RULES = {"ts": my_ts}` in
`a/BUILD.bazel`, loading `my_ts`, the chain's first step, from `//:my.bzl`.
Orion removes the `my_ts2` rule, whose `a/lib.ts` is gone, and its load, and
keeps the load of `my_ts`, which the dict still reads, though the load fix-up
knows `//:my.bzl` from the chain. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle leaves the rule, naming a missing source, and both
loads as they are. The expected output is Orion's.
