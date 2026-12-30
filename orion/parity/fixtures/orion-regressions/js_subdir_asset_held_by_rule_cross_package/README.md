# A subdirectory's file that a hand-written rule holds, imported from two packages

`js_subdir_asset_held_by_rule` with `app/main.ts` importing `../img/logo.svg`
as well. The root's target leaves the file to `:imgs`, its only provider, so
both `//:root` and `//app` depend on it, as aspect-gazelle's do. Settled by the
reference.
