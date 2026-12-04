# A second run after the migration changes nothing

`glob_migration`'s output as input: the directive is there, so the generator
owns the globs no `# keep` keeps, and every glob it would change is kept. The
run writes nothing, adds no second mark and no second directive. An
Orion-only feature (docs/orion/plan.md, Glob values); the expected output is
Orion's.
