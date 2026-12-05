# A deleted package's load a dict still reads is kept

`js_map_kind_one_step_deleted_package` with `RULES = {"ts": my_ts}` in
`a/BUILD.bazel`. Both engines remove the `my_ts` rule, whose `a/lib.ts` is gone.
Orion keeps the load of `my_ts`, which the dict still reads. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle's load fix-up reads a
symbol only as a call's callee, a positional argument, a `.`'s object or a
keyword argument's value, so it drops the load and the file fails to load. The
expected output is Orion's.
