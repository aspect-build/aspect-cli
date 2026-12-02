# proto_search drives lazy indexing

With `-r=false -index=lazy`, Gazelle updates only `use` and indexes only what
languages ask for. `use/use.proto` imports `foo/foo.proto`, which the
`proto_search` directive at the root maps into `third_party/foo`, so that
directory is visited and indexed and the import resolves to its
`proto_library`. `bar/bar.proto` maps to `third_party/bar`, which does not
exist, so it resolves to the conventional label. `other` is never visited.
