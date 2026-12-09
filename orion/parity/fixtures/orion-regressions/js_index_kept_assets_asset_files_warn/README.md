# An import of a file a kept `assets` lacks warns and gets no dep

`js_index_kept_assets_asset_files` with `js_validate_import_statements warn`:
the `js_asset_files` glob matches `lib/logo.svg`, but `lib`'s `assets` is
marked `# keep` and lists only `other.svg`, so the merged rule does not hold
`logo.svg`, which `app/main.ts` imports. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle indexes the rule by the
files it generated, so `app` depends on `//lib`, which lacks the file. Orion
warns, naming `//lib` and `logo.svg`, and gives the import no dep. The expected
output is Orion's.
