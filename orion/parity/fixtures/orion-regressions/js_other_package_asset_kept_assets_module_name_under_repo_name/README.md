# A kept `assets` naming the module's name when the module sets a repo_name

`js_other_package_asset_kept_assets_repo_name` with the kept entry written
`@probe//shared:s.svg`, by the module's name. Under `module(name = "probe",
repo_name = "p")` only `@p` names the main repository, and Bazel fails on
`@probe` ("No repository visible as '@probe'"), so the entry does not satisfy
the import, and Orion reports it, with validation on, the default, failing
the run and writing nothing. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle adds the raw file `//shared:s.svg` to `deps`,
which take no files. The expected output is Orion's.
