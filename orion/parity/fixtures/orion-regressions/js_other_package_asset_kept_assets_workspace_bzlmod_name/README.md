# A kept `assets` naming another package's asset by the WORKSPACE.bzlmod name

`js_other_package_asset_kept_assets_workspace_name` with `workspace(name =
"baz")` in `WORKSPACE.bzlmod` and the kept `assets` written
`["@baz//shared:s.svg"]`. Under Bzlmod, whenever the WORKSPACE file is enabled,
Bazel reads `WORKSPACE.bzlmod` in place of the WORKSPACE file, so it makes the
main repository visible as `@baz`, not `@foo`; the kept entry names the file
`app/main.ts` imports, and Orion adds no dep, reports nothing and leaves the
rule as it is. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle adds the raw file `//shared:s.svg` to `deps`, which take no
files. The expected output is Orion's.
