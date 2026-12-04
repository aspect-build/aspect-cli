# The generator owns the globs no `# keep` keeps

The root BUILD file says `# aspect:glob_ownership generator`. A different
generated glob replaces the existing one (`differs`, and `allow_empty`,
whose `allow_empty` differs); the same glob in another order stays as written
(`same`, `allow_empty_same`); a list replaces a glob (`list`), and an empty
list does exactly what it does to a plain list (`empty_glob`,
`empty_list`); a removed rule goes (`removed`), and a rule generated without
`srcs` loses it (`dropped`); a kept glob stays (`kept`); a glob whose
arguments are not literals is replaced (`unreadable`). Kept entries a
generated glob holds go, since Bazel rejects a label listed twice, while one
naming no file or a target stays (`duplicate`). Each glob replaced logs the
files it matched that the new value drops, as Bazel expands it: files below
a subpackage are none of its files (`list/pkg`, `recursive/sub`), `*`
matches dotfiles and the BUILD file (`hidden`), a segment without `*`, or
whose one `*` is first or last, matches `(` and `)` literally while any other
drops them (`parens`), and an exclude `**/*.txt` removes dotfiles too
(`excluded_dotfiles`), each as Bazel 7.6, 8.4 and 9.3 do. An Orion-only feature
(docs/orion/plan.md, Glob values); the expected output is Orion's.
