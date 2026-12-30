# An asset of a subpackage that no rule holds fails validation

`img/` is a package whose BUILD file holds only a comment, and `main.ts`
imports `./img/logo.svg`. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle depends on the raw file `//img:logo.svg`, which
`deps` do not take. Orion resolves an asset of another package only to a rule
there that holds it, and reports the import otherwise, so with validation on,
the default, the run fails and writes nothing. The expected output is Orion's;
`js_subpackage_asset_warn` is the case under `warn`.
