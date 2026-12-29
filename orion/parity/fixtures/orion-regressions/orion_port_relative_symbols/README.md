# A symbol two packages provide fails the run

`aspect_gazelle/rel.axl` adds an `x_lib` per `.x` file providing the file's name
without its extension, a name relative to no package, and imports the names its
`import "<name>"` lines give. `a/util.x` and `b/util.x` both provide `util`, so
`a/main.x`'s import of it resolves to two rules and aspect-gazelle fails the run,
writing nothing.

`rel.axl` is the port: its `resolve` calls `resolution.resolve_rule` with
`ambiguous = "critical"`, which fails the run the same way.
