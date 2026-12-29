# AST and regex queries over TypeScript and JavaScript

`aspect_gazelle/widgets.axl` splits one source group of `.ts` and `.js` files into a
`widget_lib` and a `widget_specs` of the `.spec.ts` files, removed where there are
none (`web/forms`). Two AST queries without a grammar, which aspect-gazelle took as
TypeScript for `.js` files too, give a `class_manifest` an output per exported class
or const (a query of two patterns) and the `widget_lib` the first tag of each
`register(...)` call, a capture quantified with `+`, which aspect-gazelle gave as its
first node. A regex query captures the list inside `defineElements([...])`, which the
extension splits into the `elements` names.

`widgets.axl` is the port: both AST extractions name the `typescript` grammar and
read `m.captures["..."][0].text`, the regex one reads `m.named`, and the empty
`elements` and `registered` of `web/forms` are left out with `or None`.
