# A deleted package's load a top-level assignment still reads is kept

`js_map_kind_one_step_deleted_package` with `RULE = my_ts` in `a/BUILD.bazel`.
Both engines remove the `my_ts` rule, whose `a/lib.ts` is gone. Orion keeps the
load of `my_ts`, which the assignment still reads. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle's load fix-up does not
read the right-hand side of a top-level assignment, so it drops the load and the
file fails to load. The expected output is Orion's.
