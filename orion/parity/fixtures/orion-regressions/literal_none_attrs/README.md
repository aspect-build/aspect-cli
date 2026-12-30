# An attribute set to None is still set

Gazelle asks whether a rule has an attribute with `r.Attr(key) != nil`,
which holds for `key = None`. Under `fix`, `srcs = None` flattens to `[]`,
`library = None` moves to `embed = [None]`, and `embed = None` stops that
move; `package(default_visibility = None)` keeps the Go rules' visibility
off, and a `proto_library` with `srcs = None` is not an empty rule to
delete.
