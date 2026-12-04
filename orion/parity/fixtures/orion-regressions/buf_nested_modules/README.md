# buf modules nested in buf modules

The root v2 `buf.yaml` declares modules `a` and `a/b`, and `a/c` has a v1
`buf.yaml` of its own. Each is a module root with a breaking test. Tests name
the nearest v2 module, so `a/c`'s name `a`. The inner roots keep the `strip_import_prefix` `/a`
inherited from `a`, which is logged. A module's breaking test lists every proto
below its root, `a`'s those of the inner modules too; an import path that the
inherited prefix does not index resolves to the nearest config's
`buf_dependencies` repository. `a/b`'s `excludes` entry `a/b/skip` is
matched against repository paths when generating, so `a/b/skip` gets no lint
test, and against paths below the module root when listing its protos, so `a/b`'s
breaking test still lists `skip/s.proto`. `a/c`'s v1 `build.excludes` entry
`gen` matches both ways.

The expected output is from a Gazelle 0.54 binary with the proto and rules_buf
v0.6.1 languages, in that order, as rules_buf's own suite builds it; no pinned
reference binary has rules_buf v0.6.1 yet.
