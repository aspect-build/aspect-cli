# A nameless go_binary in a directory of protos only

`a/` holds only `a.proto`, so Gazelle's Go language takes the directory's
package from the proto package, a package with no directory of its own, and
names the empty `go_binary` it generates after the prefix, `m`, rather than
after the directory. No rule is named `m`, so the empty rule matches the one
`go_binary` of the file by kind (`go_binary` matches any rule of its kind),
and the merge deletes that nameless, empty `go_binary()`. Compare
`go_empty_binary_named_like_library`, where it stays.
