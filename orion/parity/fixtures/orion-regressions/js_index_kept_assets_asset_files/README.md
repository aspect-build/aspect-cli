# A kept `assets` provides only the files it lists

The `js_asset_files` glob matches `lib/logo.svg`, but `lib`'s `assets` is
marked `# keep` and lists only `other.svg`, so the merged rule does not hold
`logo.svg`. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle indexes the rule by the files it generated, so `app`, importing
`../lib/logo.svg`, depends on `//lib`, which lacks the file; Orion indexes the
rule by what it holds after the merge, so `app` depends on the file,
`//lib:logo.svg`. The expected output is Orion's.
`js_index_owned_assets_asset_files` is the same tree with `assets` not kept,
where `lib` lists `logo.svg` and `app` depends on `//lib`.
