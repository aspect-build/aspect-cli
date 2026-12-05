# An existing rule of a later step of a `map_kind` chain

`a/` maps `ts_project` to `my_ts`, `my_ts` to `my_ts2` and `my_ts2` to
`my_ts3`, and `//a` is a `my_ts2`, as a run before the third directive wrote
it. The collision check takes an existing rule of any kind the chain renames
`ts_project` to, so the merge renames `//a` to `my_ts3`. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle takes only the first
step, `my_ts`, and fails the run with a name clash. The expected output is
Orion's.
