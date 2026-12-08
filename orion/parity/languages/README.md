# Gazelle's test languages

AXL ports of the languages Gazelle's `tests/` suite runs with
(`internal/language/` in bazel-gazelle), so the `gazelle-tests` parity cases
that exercise the core run through Orion with the languages they were
written for. Only the behaviour visible in BUILD output is ported: the Go
languages also panic when called out of order, which AXL callbacks, being
stateless, cannot check.

`test_loads_from_flag` is not ported: it reads a command-line flag of its
own, which Orion extensions do not have.

`test_glob` is no port: it is an Orion-only language that generates
`generate.Glob` values, which no reference generator has, for the `orion-only`
cases and the glob tests of orion-core (`crates/orion-core/tests/globs.rs`).
