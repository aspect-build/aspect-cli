# A provider named by label beside another language's rule of that label

Language `ra` generates `//c:lib` and `//d:lib`, providing `x` imports `t` and
`u`; language `rb` names the same labels as providers of the same imports with
`ctx.targets.provide`, from `b` (walked before `c`) and `e` (walked after `d`), so
both orders of rule and provider are covered. Each language resolves its own
importers: `ra`'s in `m` to the rules, `rb`'s in `n` to its providers, as
aspect-gazelle resolves both to `//c:lib` and `//d:lib`. Lookups read every
extension language's records, so the index keeps one of a provider named by label
and another language's rule of its label: each label is found once. `ra.axl` and `rb.axl` are the case's extensions in
Orion's API, which Orion runs; `aspect_gazelle/` holds the same extensions in
aspect-gazelle's, which the reference runs (`ORION_EXTENSIONS`).
