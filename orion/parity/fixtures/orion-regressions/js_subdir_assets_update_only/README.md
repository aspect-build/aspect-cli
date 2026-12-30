# Subdirectory assets under generation_mode update_only

The root sets `generation_mode update_only`, so the walk lists `img/`'s files
in the root's, and both aspect-gazelle and Orion collect `img/logo.svg` into
`assets` and `img/data.json` into `srcs`. Settled by the reference: the
boundary of `js_subdir_assets`, where Orion collects the same files without
the directive.
