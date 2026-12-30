# A kept `assets` naming another package's asset by the module's repo_name

`js_other_package_asset_kept_assets_module_name` with `module(name = "probe",
repo_name = "p")` and the kept entry written `@p//shared:s.svg`, by the name
the module gives its own repository. Orion adds no dep, reports nothing and
leaves the rule as it is. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle adds the raw file `//shared:s.svg` to `deps`,
which take no files. The expected output is Orion's.
