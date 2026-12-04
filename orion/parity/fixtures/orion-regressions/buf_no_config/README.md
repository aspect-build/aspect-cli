# buf without a buf.yaml

No directory has a `buf.yaml`, so no directory is a buf module root: each
`proto_library` gets a `buf_lint_test` without `config`, and the
`buf_breaking_against` image makes no module breaking test. An existing
`buf_breaking_test` is removed in module mode; existing lint tests that name a
missing target, or two targets, stay, as their `targets` are not mergeable. A proto
import nothing provides resolves to the `@buf_deps` repository.

The expected output is the pinned aspect-gazelle prebuilt's, which builds in
rules_buf v0.6.1, run with `ENABLE_LANGUAGES=proto,buf`.
