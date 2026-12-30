# A generated file in a subdirectory of the package

A `genrule` of the root package writes `img/gen.svg`, which `main.ts` imports,
so the file is a generated file of the package and both aspect-gazelle and
Orion list it in `assets`. Settled by the reference: a boundary of
`js_subdir_assets`.
