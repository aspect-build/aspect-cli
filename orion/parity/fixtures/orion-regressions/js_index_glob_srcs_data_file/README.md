# An import of a file a `srcs` glob does not match fails validation

`lib/index.ts` imports `./data.json`, which makes the data file one of the
target's sources, but `lib`'s `srcs` is `glob(["*.ts"])`, a value the merge
cannot merge, so the merged rule does not hold `data.json`; no `# keep` marks
the rule or the attribute, and import validation is on, the default. A known
difference (docs/orion/plan.md, Known differences): aspect-gazelle indexes the
rule by the sources it generated, so `app`, importing `../lib/data.json`,
depends on `//lib`, which lacks the file, `lib`'s own import counts as a
self-import, and the run exits 0. Orion indexes the rule by what it holds after
the merge and reports both imports, naming `//lib`, its glob and `data.json`,
and asking for the glob to match the file, so the run fails and writes nothing.
The expected output is Orion's. `js_index_pinned_srcs_data_file` is the same
tree with `srcs` a list marked `# keep`, whose message calls it kept.
