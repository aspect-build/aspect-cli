# One index for every extension, keyed by import type

Language `libs` generates a `lib` in `libs/foo` and `libs/bar`, each providing its
directory's name as an import of type `pkgname`, and declares in `libs/alias` a
deferred provider of `pkgname` import `baz`: whatever `foo` resolves to. Language
`apps` generates an `app` in `app` that imports `foo`, `bar` and `baz` of type
`pkgname`. aspect-gazelle ran every extension as one Gazelle language with one index,
so `apps` resolves `libs`'s imports; Orion's index is one for every language, keyed by
import type, so it resolves them too, the deferred one through `libs`'s providers,
without a `find` callback: `deps` is `//libs/bar:lib` and `//libs/foo:lib`, once each
and sorted, as `order = "sorted"` writes them. `libs.axl` and `apps.axl` are the
case's extensions in Orion's API, which Orion runs; `aspect_gazelle/` holds the same
extensions in aspect-gazelle's, which the reference runs (`ORION_EXTENSIONS`).
