# Imports in attributes that are not resolve attributes

A `job`'s `tasks` and `next` hold an import of `cmd` `run`, which `//lib:run`
provides. The kind declares `tasks` mergeable and resolves neither attribute.

Each attribute that holds an import is resolved, whether or not the kind declares it a
resolve attribute. The new rule in `new` takes both resolved values. The existing rule
in `old` takes the resolved `tasks`, which the kind merges, and keeps its own
`next`, which the kind does not merge, as aspect-gazelle did.
