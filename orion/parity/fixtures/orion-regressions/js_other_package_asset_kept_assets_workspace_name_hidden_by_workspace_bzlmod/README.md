# A kept `assets` naming a WORKSPACE name that WORKSPACE.bzlmod hides

`js_other_package_asset_kept_assets_workspace_name` with an empty
`WORKSPACE.bzlmod`. Under Bzlmod Bazel reads `WORKSPACE.bzlmod` in place of the
WORKSPACE file, so `workspace(name = "foo")` names nothing and Bazel finds no
repository visible as `@foo`; the kept entry `@foo//shared:s.svg` does not
satisfy the import, and Orion reports it, with validation on, the default,
failing the run and writing nothing. A known difference (docs/orion/plan.md,
Known differences): aspect-gazelle adds the raw file `//shared:s.svg` to
`deps`, which take no files. The expected output is Orion's.
