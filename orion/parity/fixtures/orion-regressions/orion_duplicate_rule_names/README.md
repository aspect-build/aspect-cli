# Two generated rules of one name, each merged into its own rule

A Gazelle language may generate two rules of one name, as rules_python does for two
test files of one base name in different subdirectories of a package. Each matches
an existing rule on its own: here, by `srcs`, the rules renamed by hand and marked
`# keep`, so nothing changes, as the reference finds. `aspect_gazelle/runners.axl` is
the extension the reference runs, `runners.axl` its port.
`orion_duplicate_rule_names_fresh` is the package where neither matches.
