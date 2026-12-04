# buf directives and config errors

A JSON `buf.yaml` at the root with v1 `build.excludes`, and every directive:
`buf_breaking_exclude_imports false` at the root; `buf_breaking_mode Package`
(case-insensitive) in `pkg`, which gets per-package breaking tests with
`limit_to_input_files`; an unknown mode and a non-boolean `exclude_imports` in
`bad`, which are logged and leave neither mode in effect (per-package breaking
tests without `limit_to_input_files`) and `exclude_imports` off. A `buf.yaml`
that does not parse, or whose `modules` is not a list, is logged and the
directory keeps the root's config. `third_party`, which the root config excludes,
gets no buf rules.

The expected output is from a Gazelle 0.54 binary with the proto and rules_buf
v0.6.1 languages, in that order, as rules_buf's own suite builds it; no pinned
reference binary has rules_buf v0.6.1 yet.
