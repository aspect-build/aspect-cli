# A pinned `go_library` is still found by its import path

`lib`'s `srcs` is marked `# keep` and lists only `a.go`; `app` imports
`example.com/m/lib`. Gazelle indexes a Go rule by its `importpath`, which
names no file, so `app` depends on `//lib` whatever `srcs` holds.
