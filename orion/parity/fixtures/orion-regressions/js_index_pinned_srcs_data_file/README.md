# An import of a file a pinned `srcs` lacks fails validation

`lib/index.ts` imports `./data.json`, which makes the data file one of the
target's sources, but `lib`'s `srcs` is marked `# keep` and lists only
`index.ts`, so the merged rule does not hold `data.json`; import validation is
on, the default. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle indexes the rule by the sources it generated, so `app`,
importing `../lib/data.json`, depends on `//lib`, which lacks the file, `lib`'s
own import counts as a self-import, and the run exits 0. Orion indexes the rule
by what it holds after the merge and reports both imports, naming `//lib` and
`data.json`, so the run fails and writes nothing. The expected output is
Orion's. `js_index_pinned_srcs_data_file_warn` is the same tree with validation
set to `warn`, and `js_index_owned_srcs_data_file` the same tree with `srcs` not
pinned, where `lib` lists the file and both depend on `//lib`.
