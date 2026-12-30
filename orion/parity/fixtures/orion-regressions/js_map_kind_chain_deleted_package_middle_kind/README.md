# A deleted package's rule of the chain's first step is removed

`js_map_kind_chain_deleted_package` with the rule a `my_ts`, the chain's first
step, loaded from `//:my.bzl`. `map_kind` renames the rule `my_ts2`, and JS's
empty rule follows the whole chain to it, so Orion removes the rule, and the
load fix-up, which knows the `.bzl` file of every step, both loads. A known
difference (docs/orion/plan.md, Known differences): aspect-gazelle's empty rule
takes one step, to `my_ts`, and misses the renamed rule, which it keeps as a
`my_ts2` naming a missing source. The expected output is Orion's.
