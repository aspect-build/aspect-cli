# An asset of another package that a kept `assets` does not list

`js_other_package_asset_kept_assets` with the kept `assets` naming
`//shared:t.svg`, not the imported `s.svg`. Nothing satisfies the import, and
the dep it needs would go in `deps`, which the merge owns, so Orion reports
it, with validation on, the default, failing the run and writing nothing. A
known difference (docs/orion/plan.md, Known differences): aspect-gazelle adds
the raw file `//shared:s.svg` to `deps`, which take no files. The expected
output is Orion's.
