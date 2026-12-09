# A pinned `js_library` refuses `js_asset_files` matches

aspect-gazelle's #491 shape: a `js_library` whose `srcs` is marked `# keep`,
a `js_asset_files` match `logo.svg` it does not list, and `app` importing
`../lib/logo.svg`. Both fail the run rather than index `//lib` as providing
a file it lacks.
