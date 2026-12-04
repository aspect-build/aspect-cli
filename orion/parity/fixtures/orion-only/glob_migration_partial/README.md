# A run over some directories never migrates

`glob_migration`'s repository, run over `differs` and `plain` only. Marking
the globs of only those directories and writing the directive would leave the
other directories' hand-written globs to the generator, so the run treats
every glob as the user's, as a repository without the directive does: the
glob of `differs` stays and is logged, and no directive is written. The
owned list of `plain` is replaced as in any run. An Orion-only feature
(docs/orion/plan.md, Glob values); the expected output is Orion's.
