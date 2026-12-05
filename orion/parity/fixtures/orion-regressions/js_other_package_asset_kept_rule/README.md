# An asset of another package imported from a rule marked `# keep`

`app/main.ts` imports `../shared/s.svg`, which `shared` only exports, and
`app`'s `ts_project`, marked `# keep`, lists it in `assets`. The merge leaves a
kept rule as it is, so no dep resolution adds would land, and Orion does not
report the import; both leave the rule as it is and exit 0. Settled by the
reference. `js_other_package_asset_kept_deps` is the same with only `deps`
kept, and `js_other_package_asset_kept_assets` with only `assets` kept, which
already lists the file.
