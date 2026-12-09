# A kept entry of a marked assets list that the target does not import goes

`lib`'s `index.d.ts` imports nothing, its `srcs` are pinned and its `assets`
value is marked `# keep` and holds a kept `other.css`. The target becomes a
`js_library`, whose merge drops the marked list whole; no file the target
imports is lost, so both aspect-gazelle and Orion remove `assets` and exit 0.
The boundary of `js_kind_change_marked_assets_kept_entry`, where the target
imports `other.css`.
