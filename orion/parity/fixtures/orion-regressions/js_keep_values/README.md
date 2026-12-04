# What a ts_project's existing value pins

`srcs` that is not a list expression pins the sources, kept or not: a
`glob()` (also with a `# keep` after it, or one after `glob(`, which lands
on its first argument), a name such as `SRCS`, a list plus a name and a
`select()`. That is stricter than the merge, which replaces a name and
merges a select keyed by platforms; `assets = ASSETS` shows the merge
replacing a name, and `assets = glob(...)` one it cannot merge. In a
managed list, entries marked `# keep` or `# keep: <reason>`, on their line
or the line above, stay whatever they are (a name, an index expression, a
label), while unmarked ones and one marked `# keeper` go. Pinned sources
that hold an expression are read for their strings, so the rule still
gets its dependencies.
