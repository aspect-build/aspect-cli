# An asset of another package imported by a rule whose `deps` are kept

`js_other_package_asset_kept_rule` with the rule not kept and `deps = []`
marked `# keep`. The merge leaves kept `deps` as they are, so Orion does not
report the import; both drop the `assets` the target does not generate, keep
`deps` and exit 0. Settled by the reference.
