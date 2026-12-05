# A kept `assets` naming the WORKSPACE name beside a named module

`js_other_package_asset_kept_assets_workspace_name` with `module(name =
"probe")` in `MODULE.bazel`. Bazel makes the main repository visible as both
`@probe` and, whenever the WORKSPACE file is enabled, `@foo`, so the kept entry
`@foo//shared:s.svg` names the file `app/main.ts` imports, and Orion adds no
dep, reports nothing and leaves the rule as it is. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle adds the raw file
`//shared:s.svg` to `deps`, which take no files. The expected output is Orion's.
