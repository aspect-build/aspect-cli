# A subdirectory's file another group's rule holds is a dependency, not an asset

Under `generation_mode update_only`, `stories/` has no BUILD file, so its files are
the root package's. `js_asset_files **/*.scss` makes `stories/Card.stories.module.scss`
an asset of the root group's `ts_project`, which holds it; the `stories` group's
`Card.stories.tsx` imports it, so the `stories` rule depends on `:root`, as for a
file of the package directory, rather than listing the file in its own `assets`.
