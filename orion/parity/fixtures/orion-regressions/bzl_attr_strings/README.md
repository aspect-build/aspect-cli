# A bzl_library's sources are the strings of its list, whatever else it holds

The plugin reads `srcs` with Gazelle's `AttrStrings`, the strings of any
list expression. `a`'s list holds a name besides `a.bzl`, which exists, so
the rule is not emptied: the generated rule merges into it, the name goes
and the hand-written `tags` stay.
