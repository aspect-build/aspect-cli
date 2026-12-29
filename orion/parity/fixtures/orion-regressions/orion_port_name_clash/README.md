# A generated rule named as an existing rule of a kind no extension declares

`tools` adds a `tool` named `lib` in `clash`, whose BUILD file holds a `filegroup` named
`lib`. aspect-gazelle's host refused the rule and failed the run, which writes nothing:
`failed to generate target "//clash:lib" of kind "tool": a target of kind "filegroup"
with the same name already exists`. The core fails the run with `tools/name-clash` and
the same message for a language not declared with `gazelle_resolution`.
