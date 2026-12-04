# A js_library's kept entry of a marked assets list that it does not import goes

`lib`'s `index.d.ts` imports nothing, its `srcs` are pinned, and its
`assets` value is marked `# keep` and holds a kept `other.css` and a
`gone.css`, which is no file. The merge drops the marked list whole; no file
the target imports is lost, so both aspect-gazelle and Orion remove `assets`
and exit 0. The boundary of `js_library_marked_assets_kept_entry`, where the
target imports `other.css`.
