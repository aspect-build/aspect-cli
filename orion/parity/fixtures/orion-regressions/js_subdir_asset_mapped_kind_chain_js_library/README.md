# A subdirectory's file a js_library renamed through a map_kind chain does not hold

`js_subdir_asset_mapped_kind_chain` with `imgs` a `js_library`, which the
merge renames through both steps to `my_lib2`. `imgs` holds nothing for
resolution once renamed, so `//:root` collects `img/logo.svg` into its own
`assets`. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle gives `//:root` the raw `//img:logo.svg`, a package that does
not exist. The expected output is Orion's.
