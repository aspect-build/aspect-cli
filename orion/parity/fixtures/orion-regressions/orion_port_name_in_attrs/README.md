# A `name` key inside a rule's attributes

`tools` adds a `tool` named `lib` whose `attrs` hold `"name": "lib"` again, or in `other`
`"name": "renamed"`. The key is written as the rule's `name` attribute, as aspect-gazelle
wrote it: a repeated name changes nothing, in a new rule (`new`) or an existing one
(`same`), and another name is the name the rule is written with (`other`). A port drops
the key and passes the name as `ctx.targets.add`'s `name` argument.
