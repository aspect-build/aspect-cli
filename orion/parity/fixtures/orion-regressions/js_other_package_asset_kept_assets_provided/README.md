# An asset of another package that a rule provides and a kept `assets` lists

`js_other_package_asset_kept_assets` with `shared`'s hand-written `js_library`
`s` listing `s.svg`. The import resolves to `//shared:s`, so `//app` depends on
it whatever its kept `assets` list, as aspect-gazelle's does. Settled by the
reference.
