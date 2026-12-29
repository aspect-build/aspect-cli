# Removing a rule beside a `maybe` of a generic kind both map

The root maps `lint_test` and `filegroup` to `my_lint_test`, and holds a
`my_lint_test` named `stale`, a `lint_test`, then a `maybe(filegroup, ...)`.
`aspect_gazelle/remover.axl` registers `lint_test` and calls
`ctx.targets.remove("stale")`; `remover.axl` is the port.

Both rename the `lint_test` and delete `stale`: the mark of `my_lint_test` takes
`lint_test`'s info, the last kind aspect-gazelle mapped to it. aspect-gazelle's
kind table lacks the generic `filegroup`, so it leaves `maybe(filegroup, ...)` as
it is. Orion renames the argument, as Gazelle v2 does, without counting that
mapping for the mark, so its expected output, from an Orion run, differs only in
the argument (`docs/orion/plan.md`, Known differences).
