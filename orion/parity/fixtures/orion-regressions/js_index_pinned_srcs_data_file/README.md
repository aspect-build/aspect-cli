# A pinned `srcs` provides only the files it lists

`lib/index.ts` imports `./data.json`, which makes the data file one of the
target's sources, but `lib`'s `srcs` is marked `# keep` and lists only
`index.ts`, so the merged rule does not hold `data.json`. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle indexes the rule by the
sources it generated, so `app`, importing `../lib/data.json`, depends on
`//lib`, which lacks the file, and `lib`'s own import counts as a self-import.
Orion indexes the rule by what it holds after the merge, so both imports
resolve to the file: `app` depends on `//lib:data.json` and `lib` on
`:data.json`. The expected output is Orion's. `js_index_owned_srcs_data_file`
is the same tree with `srcs` not pinned, where `lib` lists the file and both
depend on `//lib`.
