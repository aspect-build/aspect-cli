# Pinned srcs that omit a subdirectory asset in a kind change

As `js_subdir_assets_kind_change`, with `srcs = ["main.js"]` marked `# keep`.
`img/logo.svg` is one of the target's sources, which the pinned `srcs` of the
`js_library` it becomes omit, so Orion fails the run (`pinned-srcs-lack-assets`)
as it does for an asset of the package directory. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle does not count the file
among the target's sources, drops `assets` and depends on the raw file. The
expected output is Orion's.
