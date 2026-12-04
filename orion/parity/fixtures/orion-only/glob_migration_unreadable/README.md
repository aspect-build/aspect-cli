# A migration that could not read every BUILD file writes no directive

The scan of the BUILD files the run does not regenerate cannot parse
`excluded/broken/BUILD.bazel`: the run still marks the globs it could read
(`excluded/ok`), harmless without the directive, but does not write the
directive into the root BUILD file, and says so, so the next run over the whole
repository finishes the switch. An Orion-only feature (docs/orion/plan.md, Glob
values); the expected output is Orion's.
