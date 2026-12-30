# An empty proto file in a Go package

`a/x.proto` is empty: no syntax, package or options. Gazelle still generates
its `proto_library`, and the Go language its `go_proto_library`, with the
directory's inferred import path, embedded in the package's `go_library`.
