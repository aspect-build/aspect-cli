# Where a `# keep` lands decides what it keeps

A `# keep` above a ts_project or after its closing parenthesis keeps the
rule; after `ts_project(` it lands on `name` and keeps nothing else, so the
sources are updated. Above `srcs` or after its value it pins the sources;
after `srcs = [` or `assets = [` it lands on the first entry, which alone
is kept while the rest of the list is managed. On the rule and on `srcs`
at once, the sources stay pinned. A `# keep` on a line of its own between
`srcs =` and the value marks the value itself, which the merge does not
honour: the value is replaced and the mark is gone.
