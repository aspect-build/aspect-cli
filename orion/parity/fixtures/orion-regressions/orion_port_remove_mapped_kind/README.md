# Removing a rule whose kind is a `map_kind` target

`aspect_gazelle/remover.axl` calls `ctx.targets.remove` on a rule named `stale`,
mostly of kind `my_lint_test`, which `# gazelle:map_kind` maps `lint_test` to, and
`remover.axl` is the port. Both declare `lint_test` and no other kind.
aspect-gazelle's merge knew a `map_kind` target only where it mapped a rule of the
declared kind to it, so both tools delete `stale` there and keep it elsewhere:

- `generated`: the extension also adds a `lint_test`, which the merge maps, so
  `stale` goes.
- `existing`: the BUILD file also has a `lint_test`, which the merge maps, so
  `stale` goes.
- `alone`: nothing is mapped, so `stale` stays.
- `chained`: `map_kind` maps `lint_test` to `mid_lint_test` and that to
  `my_lint_test`; the merge follows the chain to map the existing `lint_test`, so
  `stale` goes.
- `intermediate`: under the same chain, `stale` is a `mid_lint_test`, which the merge
  maps on to `my_lint_test` with no declared kind's info, so `stale` stays.
- `replaced`: the extension adds a `lint_test` named `stale`, which the merge maps,
  so the old `stale` goes, its `tags` with it, and the new one takes its place.
- `to_filegroup`, `to_alias`: `map_kind` maps `lint_test` to `filegroup` or `alias`
  and nothing is mapped, so `stale` stays, though Orion knows both kinds without a
  declaration.
- `to_filegroup_mapped`: the BUILD file also has a `lint_test`, which the merge maps
  to `filegroup`, so `stale` goes.
- `by_kind`: `remove("stale", "lint_test")` names the declared kind, which the merge
  maps, so `stale` goes, and so does its load.
