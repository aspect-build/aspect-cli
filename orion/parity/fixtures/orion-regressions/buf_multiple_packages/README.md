# a buf module with several proto packages

The v1 module `api` holds two proto packages in separate directories and a
directory with two packages, which gets no `proto_library` (logged). The module's
breaking test lists the two rules and resolves the unindexed protos to the module's
`buf_dependencies` repository, `@buf_deps_api`. The module `empty` has no
protos: its breaking test has no `targets`.

The expected output is the pinned aspect-gazelle prebuilt's, which builds in
rules_buf v0.6.1, run with `ENABLE_LANGUAGES=proto,buf`.
