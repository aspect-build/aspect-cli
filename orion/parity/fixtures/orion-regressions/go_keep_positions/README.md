# What the Go merge and fixes keep

The merge replaces a name (`srcs = SRCS`) and drops one from a list plus a
name, keeps a `glob()` or a select keyed by anything but platforms and logs
it, deletes a name only the existing rule has and keeps such a glob, and
replaces a glob with a generated string. A `# keep` on its own line between
`srcs =` and the value marks the value itself, which the merge does not
honour. Gazelle's `migrateLibraryEmbed` turns `library` into `embed` unless
that value itself is marked: a `# keep` after `library = ":x",` or above
`library` marks the assignment and does not stop it.
