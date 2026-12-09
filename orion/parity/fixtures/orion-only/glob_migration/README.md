# The one-hop migration to generator-owned globs

A run over the whole repository, without `# aspect:glob_ownership generator`
in the root BUILD file, with `test_glob`, a language that generates globs.
Every existing glob whose value the merge would change at all is marked
`# keep` and otherwise left as written: one a different glob would replace
(`differs`), a list would replace (`list`), a removed rule would lose
(`removed`), a rule without `srcs` would drop (`dropped`), and the same glob
beside an entry not marked `# keep`, which the merge would drop
(`same_list`). The glob the generator generates the same, its patterns in
another order, gets no mark (`same`), nor does the same glob beside entries
all marked `# keep` (`same_kept_list`); a glob already
kept stays (`kept`); a glob plus a `select()`, a value the merge cannot
merge, stays and is logged (`select`). A generated glob replaces an owned
list whatever the ownership, keeping the entries marked `# keep` it does not
hold (`plain`). The run writes the directive into the root BUILD file, after
its header. An Orion-only feature (docs/orion/plan.md, Glob values); the
expected output is Orion's.
