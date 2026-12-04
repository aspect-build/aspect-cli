# a buf module at the repository root

A v2 `buf.yaml` at the root declares the module `.`: the root is the module root,
so no `strip_import_prefix` is set, the tests carry no `module`, and the root's
breaking test lists the root package's own `proto_library` relative to it.

The expected output is the pinned aspect-gazelle prebuilt's, which builds in
rules_buf v0.6.1, run with `ENABLE_LANGUAGES=proto,buf`.
