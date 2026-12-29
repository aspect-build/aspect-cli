# Three extensions adding rules to one package, in their declared order

`ORION_EXTENSIONS` lists `zeta.axl`, `alpha.axl` and `mid.axl`, and aspect-gazelle
writes their new rules in that order, after the existing ones (`mixed`) or into a new
file (`fresh`). The three load one helper file, two with a `./` path and one with a
path from the root. `zeta` and `alpha` each declare the property `item_tier`, with
the same default, and read the value a directive sets (`mixed`). `mid` never removes its
rule, so `gone` keeps its stale `mid_rule` while `alpha`'s goes.

The ports declare the languages in `MODULE.aspect` in the same order, which is the
run order without `generate_language_order`; both `zeta.axl` and `alpha.axl` declare
the `item_tier` directive, which each reads with its own type and default; the
helper is `lib/common.axl`, loaded with `./lib/common.axl` and from the module root
as `lib/common.axl`.
