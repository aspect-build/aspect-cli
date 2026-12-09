# A second run over a subdirectory's file under a map_kind chain

`js_subdir_asset_mapped_kind_chain`'s output as input: `imgs` is a `my_lib2`
and `//:root` lists `img/logo.svg` in `assets`. `imgs` still holds nothing for
resolution, so the run changes nothing. A known difference (docs/orion/plan.md,
Known differences): aspect-gazelle replaces the `assets` with the raw
`//img:logo.svg` in `deps`, a package that does not exist. The expected output
is Orion's.
