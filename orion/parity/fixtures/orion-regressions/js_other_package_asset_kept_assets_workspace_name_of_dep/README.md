# A kept `assets` naming a dependency that takes the WORKSPACE name

`js_other_package_asset_kept_assets_workspace_name_beside_module` with
`bazel_dep(name = "y", repo_name = "foo")`. Bazel resolves `@foo` to dependency
`y` ahead of the WORKSPACE file's `workspace(name = "foo")`, so
`@foo//shared:s.svg` is `y`'s file, not the imported `shared/s.svg` of the main
repository; the entry does not satisfy the import, and Orion reports it, with
validation on, the default, failing the run and writing nothing. A known
difference (docs/orion/plan.md, Known differences): aspect-gazelle adds the raw
file `//shared:s.svg` to `deps`, which take no files. The expected output is
Orion's.
