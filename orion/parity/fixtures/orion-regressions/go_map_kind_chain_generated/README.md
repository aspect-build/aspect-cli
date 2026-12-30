# Generated Go rules two `map_kind` steps down a chain

The root maps `go_library` to `my_go` and `my_go` to `my_go2`, and `b`
imports `a`. Gazelle v2's meta-resolver hands a generated rule to the
language that generated it, with the kind one step before the end of the
chain, `my_go`: Go resolves `//b`, but its `Imports` indexes only a
`go_library`, so `//a` provides nothing and the import is unrecognized.
Orion does the same.
