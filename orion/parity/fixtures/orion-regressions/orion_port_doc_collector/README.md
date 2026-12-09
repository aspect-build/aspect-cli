# Per-directory globs, copy_to_bin with a symbol, and a multiple-import collector

`aspect_gazelle/docs.axl` chooses each directory's source glob from its path in
`prepare`, adds a `copy_to_bin` of the matches that provides a symbol, removes a
stale one, and in `svc/schema` adds an `all_query_docs` filegroup whose `srcs` is an
`aspect.Import(..., multiple = True)` of that symbol, resolved to the rule of every
package that provides it. It redeclares `filegroup` with `visibility` mergeable and
`srcs` resolved, so the existing collector loses its hand-written visibility.
`docs.axl` is the port: one static group claims every `.gql` file and `generate_rules`
keeps those the directory's glob matches; `copy_to_bin` and `filegroup` are declared
with `generate.kind`.
