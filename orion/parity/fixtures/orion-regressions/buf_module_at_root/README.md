# a buf module at the repository root

A v2 `buf.yaml` at the root declares the module `.`: the root is the module root,
so no `strip_import_prefix` is set, the tests carry no `module`, and the root's
breaking test lists the root package's own `proto_library` relative to it.

The expected output is from a Gazelle 0.54 binary with the proto and rules_buf
v0.6.1 languages, in that order, as rules_buf's own suite builds it; no pinned
reference binary has rules_buf v0.6.1 yet.
