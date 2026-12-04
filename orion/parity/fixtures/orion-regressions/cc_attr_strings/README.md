# A cc rule's sources are the strings of its list, whatever else it holds

gazelle_cc reads an existing rule's `srcs` with Gazelle's `AttrStrings`,
the strings of any list expression. `lib`'s list holds a name besides the
generated `gen.cc`, which therefore stays in the rule's sources.
