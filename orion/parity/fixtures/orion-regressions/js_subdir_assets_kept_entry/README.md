# A collected subdirectory asset beside a kept entry

`root`'s `assets` lists `img/old.svg` marked `# keep`, and `main.ts` imports
`./img/logo.svg` from a subdirectory of the package. Orion collects it and
merges it beside the kept entry. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle does not collect it and depends on the raw file
`//img:logo.svg`. The expected output is Orion's.
