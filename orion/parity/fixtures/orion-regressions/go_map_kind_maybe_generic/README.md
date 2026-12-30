# `map_kind` renames a generic kind in a rule's first argument

The root maps `filegroup` to `my_fg` and `alias` to `my_alias`, and holds a
`maybe(filegroup, ...)` and a `maybe(alias, ...)`. Gazelle v2's kind table
holds its generic kinds, `filegroup` and `alias`, besides its languages'
kinds, and its update renames a first argument that names a kind of the
table, so both arguments are renamed and the loads added. Orion does the
same.
