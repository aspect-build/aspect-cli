# Symbols rank by nearness, named by label or deferred alike

aspect-gazelle looks up an import of one rule in the rule index, then in the
symbols `add_symbol` registered, whether with a label or an `aspect.Import`,
nearest enclosing package first. The deferred symbol in `n` encloses the
importer in `n/c`, so it wins over the label in `far`. `rep.axl` is the
case's extension in Orion's API, which Orion runs; `aspect_gazelle/rep.axl`
is the same extension in aspect-gazelle's, which the reference runs
(`ORION_EXTENSIONS`).
