# Kept assets that lack a collected subdirectory asset

`root`'s `assets` is marked `# keep` and lists only `local.svg`; `main.ts` also
imports `./img/logo.svg`, which Orion collects into the generated `assets`. The
merged rule lacks it, so the rule's own import is reported as an import of a
file its provider lacks, under `warn`. A known difference (docs/orion/plan.md,
Known differences): aspect-gazelle does not collect the file, depends on the raw
`//img:logo.svg` and reports nothing. The expected output is Orion's.
