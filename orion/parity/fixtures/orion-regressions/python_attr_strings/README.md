# A Python rule's sources are the strings of its list, whatever else it holds

rules_python reads an existing rule's `srcs` with Gazelle's `AttrStrings`,
the strings of any list expression. `gone`'s list holds a name besides
`gone.py`, which does not exist, so the rule is emptied and goes.
