# A kept `assets` naming another package's asset by the WORKSPACE name

`js_other_package_asset_kept_assets` with an empty `MODULE.bazel`,
`workspace(name = "foo")` in the WORKSPACE file and the kept `assets` written
`["@foo//shared:s.svg"]`. Bazel makes the main repository visible as `@foo`
whenever the WORKSPACE file is enabled (Bazel 7's default, Bazel 8 with
`--enable_workspace`), so the kept entry names the file `app/main.ts` imports,
and Orion adds no dep, reports nothing and leaves the rule as it is. A known
difference (docs/orion/plan.md, Known differences): aspect-gazelle adds the raw
file `//shared:s.svg` to `deps`, which take no files. The expected output is
Orion's.
