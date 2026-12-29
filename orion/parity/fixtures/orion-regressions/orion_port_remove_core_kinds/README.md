# Removing a `filegroup` or `alias` no extension declares

`aspect_gazelle/remover.axl` calls `ctx.targets.remove` on a `filegroup` named
`assets` and an `alias` named `app`, and `remover.axl` is the port, a language that
declares no kinds. aspect-gazelle's kind table held only the kinds its languages
registered, not Gazelle's generic `filegroup` and `alias`, so its merge never
emptied such a rule. The core knows both kinds without a declaration, and
`ctx.targets.remove` leaves a rule alone when no language of the run declares its
kind, so both tools keep every rule:

- `filegroup`, `alias`: removed by name alone.
- `filegroup_by_kind`, `alias_by_kind`: removed by name and kind.

`orion_port_remove_declared_core_kinds` declares both kinds, and both tools delete
the same rules.
