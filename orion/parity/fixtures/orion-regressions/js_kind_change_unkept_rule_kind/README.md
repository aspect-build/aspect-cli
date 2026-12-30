# A rule not marked `# keep` takes its target's new kind

`to_js` is a `ts_project` whose only source is now `index.d.ts`, and `to_ts`
a `js_library` beside a new `index.ts`, so each target's generated kind
changed and each rule takes it, with its sources merged. The boundary of
`js_kind_change_kept_rule_keeps_kind`, the same tree with the rules kept.
