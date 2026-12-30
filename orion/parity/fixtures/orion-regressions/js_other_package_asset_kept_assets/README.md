# An asset of another package that a kept `assets` already lists

`js_other_package_asset_kept_rule` with the rule not kept and `assets =
["//shared:s.svg"]` marked `# keep`. The kept `assets` already names the file
`app/main.ts` imports, so the import is satisfied: Orion adds no dep, reports
nothing and leaves the rule as it is. A known difference (docs/orion/plan.md,
Known differences): aspect-gazelle adds the raw file `//shared:s.svg` to
`deps`, which take no files. The expected output is Orion's.
`js_other_package_asset_kept_assets_other_file` keeps an `assets` naming
another file.
