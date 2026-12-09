# A kept `assets` naming a dependency that takes the module's name

`js_other_package_asset_kept_assets_module_name_under_repo_name` with
`bazel_dep(name = "y", repo_name = "probe")`: `@probe//shared:s.svg` is a file
of dependency `y`, not the imported `shared/s.svg` of the main repository, so
the entry does not satisfy the import, and Orion reports it, with validation
on, the default, failing the run and writing nothing. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle adds the raw file
`//shared:s.svg` to `deps`, which take no files. The expected output is
Orion's.
