# A language switched off provides nothing to the shared index

Language `libs` generates a `lib` in `on`, `off` and `off/deep`, each providing its
directory's name as a `pkgname` import, and in `off` names `//on:lib` the provider of
`pkgname` import `alias`; `# gazelle:libs disabled` in `off` turns it off there and in
`off/deep`. Language `apps`, off at the root and on again in `app` (`# gazelle:apps
enabled`), generates an `app` there importing `on`, `off`, `deep`, `alias` and `ext`, all
optional; a three-argument `# gazelle:resolve pkgname ext //ext:lib` gives `ext`. The
run updates `app` only, so the other packages are indexed by running the generator.
aspect-gazelle ran only the extensions enabled in a package, so nothing in `off` or
`off/deep` is indexed: `deps` is `//ext:lib` and `//on:lib`. The port declares
`index_with_generate_rules = True`, and Orion's core reads the switch, so its index
holds the same. `libs.axl` and `apps.axl` are the case's extensions in Orion's API,
which Orion runs; `aspect_gazelle/` holds the same extensions in aspect-gazelle's, which
the reference runs (`ORION_EXTENSIONS`).
