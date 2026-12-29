# Resolved labels written sorted, once each, after the other values

Language `pkgs` generates a `pkg` in `b`, `b2`, `c` and `app`, each providing its name
as an `npm` import, and in `app` a `bundle` whose `inputs` hold the fixed label
`//third:extra` and the imports `c`, `local`, `b`, `b2` and `b`. aspect-gazelle's
orion host wrote a list's fixed values first, then its imports' labels as a sorted
set: labels in the rule's package first, then by repository, package and name.
`resolution.resolve_rule(..., order = "sorted")` writes them the same way, so `inputs`
is `//third:extra`, `:local`, `//b`, `//b2` and `//c`. `pkgs.axl` is the case's
extension in Orion's API, which Orion runs; `aspect_gazelle/` holds the same
extension in aspect-gazelle's, which the reference runs (`ORION_EXTENSIONS`).
