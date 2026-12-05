# A nameless go_binary beside a library named after the directory

The empty `go_binary` Gazelle's Go language generates in `a/` is named `a`,
after the directory, and so is the `go_library`. The empty rule's name
matches a rule of another kind, so it matches no rule, and the nameless
`go_binary()` stays, its load added. Compare
`go_empty_binary_proto_package`, where it goes.
