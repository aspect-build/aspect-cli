# A subdirectory's file that a rule of a mapped ts_project kind holds

`js_subdir_asset_held_by_mapped_kind` with `# gazelle:map_kind ts_project
my_ts //:my.bzl` and `imgs` a `my_ts`. The index reads a `my_ts` as a
`ts_project`, so `imgs` holds `img/logo.svg` and `//:root`, a `my_ts` too,
depends on `:imgs` rather than collecting the file, as aspect-gazelle's does.
Settled by the reference.
