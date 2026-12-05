# A `map_kind` key that qualifies a Go kind maps from no kind

The root maps `go_library:foo` to `my_go`. Gazelle reads every `map_kind`
key as a kind, and no rule is of kind `go_library:foo`, so the directive
renames nothing, and the meta-resolver reads the hand-written `my_go` in
`ext` as a `go_library:foo`, which no language resolves. `app` imports the
path `ext/custom` declares, and gets no dependency on it. Only a kind its
language declares with `qualified_map_kind`, such as JS's `ts_project`,
takes a qualified key as its own.
