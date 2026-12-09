# An asset of a subpackage that a js_library holds

`img/`'s hand-written `js_library` named `assets` lists `logo.svg`, so the
index has it for `img/logo.svg` and both aspect-gazelle and Orion resolve
`main.ts`'s import to `//img:assets`. Settled by the reference: the boundary of
`js_subpackage_asset`.
