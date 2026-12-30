# An import of a file a pinned `srcs` lacks warns and gets no dep

`js_index_pinned_srcs_data_file` with `js_validate_import_statements warn`:
`lib`'s `srcs` is marked `# keep` and lists only `index.ts`, so the merged rule
does not hold `data.json`, which `lib/index.ts` and `app/main.ts` import. A
known difference (docs/orion/plan.md, Known differences): aspect-gazelle
indexes the rule by the sources it generated, so `app` depends on `//lib`,
which lacks the file. Orion warns for both imports, naming `//lib` and
`data.json`, and gives neither a dep. The module is named `app_repo`, which
the validated targets' labels carry, as aspect-gazelle prints them, while
Orion's own text names the rule `//lib`. The expected output is Orion's.
