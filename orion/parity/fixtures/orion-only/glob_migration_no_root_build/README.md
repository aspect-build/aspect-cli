# The migration creates a root BUILD file for the directive

A repository with no root BUILD file: the migration marks the glob of
`differs` `# keep` and creates `BUILD.bazel` at the root holding only
`# aspect:glob_ownership generator`. An Orion-only feature
(docs/orion/plan.md, Glob values); the expected output is Orion's.
