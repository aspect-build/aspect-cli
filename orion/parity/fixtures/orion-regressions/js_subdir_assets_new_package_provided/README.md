# An asset of a package the run creates, which that package holds

`fresh/f.ts` imports `./new.svg`, so the `ts_project` the run writes in
`fresh/` lists it in `assets`, and the root's import of `./fresh/new.svg`
resolves to `//fresh` in both aspect-gazelle and Orion. Settled by the
reference: a boundary of `js_subdir_assets_new_package_warn`.
