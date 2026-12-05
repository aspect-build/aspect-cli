# An asset of another package imported by a rule whose `assets` are kept

`js_other_package_asset_kept_rule` with the rule not kept and `assets =
["//shared:s.svg"]` marked `# keep`. The dep the import needs would go in
`deps`, which the merge owns, so Orion reports the import, with validation on,
the default, failing the run and writing nothing. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle adds the raw file
`//shared:s.svg` to `deps`, which take no files. The expected output is
Orion's.
