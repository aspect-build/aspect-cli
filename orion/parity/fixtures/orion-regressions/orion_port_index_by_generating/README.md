# A package the run only indexes is indexed by its generator

Language `npm` generates an `npm_pkg` in `lib` that provides `pkg` import `lib`, and
names `//:node_modules/@x/lib` as the provider of `npm` import `@x/lib` with
`ctx.targets.provide`; in `web` it generates an `app` importing both. The run updates
`web` only. aspect-gazelle's orion host indexed a package it did not update by
running the extension's `declare` there, so it found both providers in `lib`. The
port declares `index_with_generate_rules = True`, so Orion indexes `lib` by running
`generate_rules` there: the existing `npm_pkg` takes what the generated one provides,
and the named provider is indexed. In `mapped`, `map_kind` maps `npm_pkg` to
`my_pkg`; the existing `my_pkg` is matched as the `npm_pkg` it was mapped from, as
Gazelle's resolver undid the mapping before asking the host for its imports, so it
takes what the generated `npm_pkg` provides. `deps` is `//:node_modules/@x/lib`,
`//lib` and `//mapped`.
`npm.axl` is the case's extension in Orion's API, which Orion runs; `aspect_gazelle/`
holds the same extension in aspect-gazelle's, which the reference runs
(`ORION_EXTENSIONS`).
