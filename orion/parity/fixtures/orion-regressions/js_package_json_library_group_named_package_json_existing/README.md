# A js_files group named like a needed package_json library fails the run, with an existing library

As `js_package_json_library_group_named_package_json`, with an existing
`js_library(name = "package_json")` in the root BUILD file, into which
aspect-gazelle merges both generated rules. A known difference
(docs/orion/plan.md, Known differences); the expected output is Orion's.
