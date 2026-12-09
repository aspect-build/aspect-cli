# A kept `assets` naming another package's asset by the module's name

`js_other_package_asset_kept_assets` with `module(name = "probe")` and the
kept `assets` written `["@probe//shared:s.svg"]`, a label of the main
repository by the module's name. The kept entry names the file `app/main.ts`
imports, so Orion adds no dep, reports nothing and leaves the rule as it is. A
known difference (docs/orion/plan.md, Known differences): aspect-gazelle adds
the raw file `//shared:s.svg` to `deps`, which take no files. The expected
output is Orion's.
