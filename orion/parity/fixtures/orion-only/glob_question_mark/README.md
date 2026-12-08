# A generated glob Bazel would reject fails the run

`generate.Glob` refuses an `include` pattern holding `?`, as Bazel's `glob()` does
("wildcard ? forbidden"), naming the pattern, so the language's `generate_rules`
fails and the run writes nothing. An Orion-only feature (docs/orion/plan.md,
Glob values); the expected output is Orion's. The error names the absolute path
of `test_glob.axl`, so the case records no stderr.
