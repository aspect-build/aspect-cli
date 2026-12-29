# A package the run only indexes is indexed by its generator

Language `npm` generates an `npm_pkg` in `lib` that provides `pkg` import `lib`, and
names `//:node_modules/@x/lib` as the provider of `npm` import `@x/lib` with
`ctx.targets.provide`; in `web` it generates an `app` importing both. The run updates
`web` only. aspect-gazelle's orion host indexed a package it did not update by
running the extension's `declare` there, so it found both providers in `lib`. The
port declares `index_with_generate_rules = True`, so Orion indexes `lib` by running
`generate_rules` there: the existing `npm_pkg` takes what the generated one provides,
and the named provider is indexed; `deps` is `//:node_modules/@x/lib` and `//lib`.
`npm.axl` is the case's extension in Orion's API, which Orion runs; `aspect_gazelle/`
holds the same extension in aspect-gazelle's, which the reference runs
(`ORION_EXTENSIONS`).
