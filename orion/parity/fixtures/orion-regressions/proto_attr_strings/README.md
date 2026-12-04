# A proto_library's sources are the strings of its list, whatever else it holds

The proto language reads `srcs` with Gazelle's `AttrStrings`, the strings
of any list expression. `gone_proto`'s list holds a name besides
`gone.proto`, which does not exist, so the rule is emptied and goes.
