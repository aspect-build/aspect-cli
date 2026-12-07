# Two generated rules of one name

A Gazelle language may generate two rules of one name, as rules_python does for two
test files of one base name in different subdirectories of a package. Each matches
an existing rule on its own: in `kept`, by `srcs`, the rules renamed by hand and
marked `# keep`, so nothing changes; in `fresh`, neither matches, and both are
appended, which Bazel rejects, as the reference writes them, and the index
warns that it found two rules with the label `//fresh:run`. `aspect_gazelle/runners.axl`
is the extension the reference runs, `runners.axl` its port.
