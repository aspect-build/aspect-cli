# Removing a declared `filegroup` or `alias`, with `map_kind`

`aspect_gazelle/remover.axl` calls `ctx.targets.remove("stale")` in every directory
and registers `filegroup` and `alias`, each with its one attribute non-empty and
mergeable; `remover.axl` is the port, which declares both alike.
`orion_port_remove_matrix` holds the model and the undeclared cases. With the kinds
declared, the mark takes the declared info unless the directory last maps a rule of
another kind to the mark's kind, whose info it then takes:

| Directory | `stale` in the file | `map_kind` | Mark and info | `stale` after |
| --- | --- | --- | --- | --- |
| `filegroup` | `filegroup`, `srcs` | | `filegroup`, its own | deleted |
| `filegroup_bare` | `filegroup`, `data` | | `filegroup`, its own | deleted |
| `alias_bare` | `alias`, `tags` | | `alias`, its own | deleted |
| `to_custom` | `my_fg`, `srcs` | `filegroup` to `my_fg` | `my_fg`, none: nothing mapped | kept |
| `to_custom_mapped` | `my_fg`, `srcs`, beside a `filegroup` | the same | `my_fg`, `filegroup`'s: the other mapped | deleted |
| `to_custom_spelling` | `filegroup`, `srcs` | the same | `filegroup` to `my_fg`, `filegroup`'s | deleted |
| `from_custom` | `my_rule`, `srcs` | `my_rule` to `filegroup` | `my_rule` to `filegroup`, none | kept as `filegroup`: `srcs` is left |
| `from_custom_bare` | `my_rule`, `data` | the same | `my_rule` to `filegroup`, none | deleted |
| `from_custom_spelling` | `filegroup`, `srcs` | the same | `filegroup`, its own | deleted |
| `from_custom_spelling_mapped` | `filegroup`, `srcs`, beside a `my_rule` | the same | `filegroup`, none: the `my_rule` mapped last | kept |
