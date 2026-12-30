# A non-ASCII package directory

`naïve/` holds TS sources. aspect-gazelle names and relativizes the rule's
labels as Gazelle label values, which it never parses, so a package name
that a label parser refuses still gets its `ts_project`. Orion's
`ctx.relative` and `ctx.is_self` take such labels as strings, from rules
Orion names itself, and must not refuse them either.
