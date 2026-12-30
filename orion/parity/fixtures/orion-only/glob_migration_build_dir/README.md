# The migration creates a root BUILD file beside a `build` directory

As `glob_migration_no_root_build`, with a `build` directory at the root, which
on a case-insensitive file system answers for a `BUILD` file: the run still
sees no root BUILD file and creates one for the directive. An Orion-only
feature (docs/orion/plan.md, Glob values); the expected output is Orion's.
