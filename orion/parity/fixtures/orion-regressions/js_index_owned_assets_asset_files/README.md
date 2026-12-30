# A generated `assets` provides every file it lists

The `js_asset_files` glob matches `lib/logo.svg`, which joins `lib`'s
`assets`, and `app`, importing `../lib/logo.svg`, depends on `//lib`, as in
aspect-gazelle. The counterpart of `js_index_kept_assets_asset_files`, where
`assets` is kept.
