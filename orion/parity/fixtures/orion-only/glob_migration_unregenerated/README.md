# The migration keeps the globs of the BUILD files it does not regenerate

A whole-repository migration also gives the user, with `# keep`, every glob no
merge decided, in an attribute a loaded language's kinds merge (`srcs` for
`test_glob`), in every BUILD file Bazel reads: a directory `# gazelle:exclude`
leaves out (`excluded`, where a `filegroup`'s `srcs` is marked too and its
`data` is not), a gitignored one (`gitignored`), one where the language
generates nothing (`off`), and a rule of a regenerated file that no generated
rule matches (`unmatched`, whose `lib` the merge decides and leaves as it is).
A directory `.bazelignore` leaves out, which Bazel never reads, is left as it
is (`bazelignored`). The run then writes the directive. An Orion-only feature
(docs/orion/plan.md, Glob values); the expected output is Orion's.
