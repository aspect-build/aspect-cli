# A deferred provider's ambiguous import fails the run

aspect-gazelle resolves an `add_symbol` with an `aspect.Import` label as it
resolves any import, and an import of one rule that two rules provide is an
error, so the run fails even though the importer takes every rule that
provides the symbol. `rep.axl` is the case's extension in Orion's API, which
Orion runs; `aspect_gazelle/rep.axl` is the same extension in
aspect-gazelle's, which the reference runs (`ORION_EXTENSIONS`).
