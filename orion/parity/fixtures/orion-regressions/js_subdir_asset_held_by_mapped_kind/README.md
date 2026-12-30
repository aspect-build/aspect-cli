# A subdirectory's file that a rule of a mapped kind holds

`js_subdir_asset_held_by_rule` with `# gazelle:map_kind js_library my_lib
//:my.bzl` and `imgs` a `my_lib`. The index reads a `my_lib` as a
`js_library`, so `imgs` holds `img/logo.svg` and `//:root` depends on `:imgs`
rather than collecting the file, as aspect-gazelle's does. Settled by the
reference.
