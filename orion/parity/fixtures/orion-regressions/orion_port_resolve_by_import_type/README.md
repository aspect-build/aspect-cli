# `resolve` directives match an extension's import by its type

Language `checks` generates a `foo_test` in `app` per file, each importing its file
as an import of type `js` or `gen`, which no language provides. aspect-gazelle's
orion host tried, for each import, the `resolve` directives naming `orion` as the
resolving language, then those naming the import's type, which is what the
three-argument form names; Orion matches an extension language's imports the same
way. So `a_test` takes `//lib:a` from `resolve js app/a.js //lib:a`, `b_test`
`//lib:b` from `resolve gen orion app/b.js //lib:b`, and `r1_test` `//lib:r` from a
three-argument `resolve_regexp`. A directive naming another language as the
resolving one (`resolve js other app/x.js //lib:x`) does not match, so `x_test`'s
optional import resolves to nothing and it has no `srcs`. `checks.axl` is the case's
extension in Orion's API, which Orion runs; `aspect_gazelle/` holds the same
extension in aspect-gazelle's, which the reference runs (`ORION_EXTENSIONS`).
