# Rules chosen and removed by which files a directory has

`aspect_gazelle/markers.axl` adds a `marker_set` only where `ctx.has_file` finds a
BUILD file, names it after the directory's depth below `apps/<name>`, and removes it
with `ctx.targets.remove(name, kind)` where the app has a `native.toml` and no
`manifest.json`. The kind declares empty `MergeableAttrs` and `ResolveAttrs` and no
`NonEmptyAttrs`: a kept rule keeps its hand-written attribute (`apps/three`), and a
removed one goes whatever it holds (`apps/two`), as aspect-gazelle deletes every
emptied rule of a kind without `NonEmptyAttrs`.

`markers.axl` is the port: `ctx.has_file` takes a path from the repository root,
removal is the same `ctx.targets.remove(name, kind)`, and the kind declares
`non_empty = []`, which deletes an emptied rule as aspect-gazelle did; without it the
rule would stay.
