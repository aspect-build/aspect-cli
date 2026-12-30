# A rule marked `# keep` keeps its kind

`to_js` is a kept `ts_project` whose only source is now `index.d.ts`, and
`to_ts` a kept `js_library` beside a new `index.ts`, so each target's
generated kind changed. Orion leaves both rules as they are. aspect-gazelle
changes their kinds anyway, as Go's `SetKind` ignores the keep:
`js_library(name = "to_js", srcs = ["index.ts"])` and
`ts_project(name = "to_ts", srcs = ["index.d.ts"])`, each under the
`# keep` with the load swapped. The expected output is Orion's, from an
Orion run; `js_kind_change_unkept_rule_kind` is the same tree without the
keeps, where both change the kinds alike.
