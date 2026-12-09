# An import of a file a kept `assets` lacks fails validation

The `js_asset_files` glob matches `lib/logo.svg`, but `lib`'s `assets` is
marked `# keep` and lists only `other.svg`, so the merged rule does not hold
`logo.svg`; import validation is on, the default. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle indexes the rule by the
files it generated, so `app`, importing `../lib/logo.svg`, depends on `//lib`,
which lacks the file, and the run exits 0. Orion indexes the rule by what it
holds after the merge and reports the import, naming `//lib` and `logo.svg`, so
the run fails and writes nothing. The expected output is Orion's.
`js_index_kept_assets_asset_files_warn` is the same tree with validation set to
`warn`, and `js_index_owned_assets_asset_files` the same tree with `assets` not
kept, where `lib` lists `logo.svg` and `app` depends on `//lib`.
