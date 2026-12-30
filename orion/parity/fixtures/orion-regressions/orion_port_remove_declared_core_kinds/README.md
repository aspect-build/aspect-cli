# Removing a `filegroup` or `alias` an extension declares

`aspect_gazelle/remover.axl` registers `filegroup` and `alias`, each with its one
attribute as non-empty and mergeable, and calls `ctx.targets.remove` on a
`filegroup` named `assets` and an `alias` named `app`; `remover.axl` is the port,
which declares the two kinds alike with `generate.kind`. The merge empties each rule
and both tools delete it, whether it is removed by name alone (`filegroup`, `alias`)
or by name and kind (`filegroup_by_kind`, `alias_by_kind`).

`orion_port_remove_core_kinds` declares neither kind, and both tools keep the rules.
