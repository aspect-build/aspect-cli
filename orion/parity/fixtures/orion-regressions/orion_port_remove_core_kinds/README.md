# Removing a `filegroup` or `alias` no extension declares

`aspect_gazelle/remover.axl` calls `ctx.targets.remove` on a `filegroup` named
`assets` and an `alias` named `app`, and `remover.axl` is the port, a language that
declares no kinds. aspect-gazelle's kind table held only the kinds its languages
registered, not Gazelle's generic `filegroup` and `alias`, so its merge cleared no
attribute of such a rule, and Gazelle's `IsEmpty` deletes a `filegroup` only without
`srcs` and an `alias` only without `actual`. Every rule here has its attribute, so
both tools keep every rule, though the core knows both kinds:

- `filegroup`, `alias`: removed by name alone.
- `filegroup_by_kind`, `alias_by_kind`: removed by name and kind.

`orion_port_remove_declared_core_kinds` declares both kinds, and both tools delete
the same rules. `orion_port_remove_matrix` holds a `filegroup` and an `alias` without
the attribute, which both tools delete.
