# A subdirectory's file a rule renamed through a map_kind chain does not hold

`js_subdir_asset_held_by_mapped_kind` with a second step, `# gazelle:map_kind
my_lib my_lib2 //:my2.bzl`. The merge renames `imgs`, a `my_lib`, to the end
of the chain, `my_lib2`, which the index reads as a `my_lib`, a kind no
language indexes, so `imgs` holds nothing for resolution and `//:root`
collects `img/logo.svg` into its own `assets`, as it does on the next run with
`imgs` a `my_lib2` (`js_subdir_asset_mapped_kind_chain_rerun`). A known
difference (docs/orion/plan.md, Known differences): aspect-gazelle gives
`//:root` the raw `//img:logo.svg`, a package that does not exist. The
expected output is Orion's.
