# A deleted package's rule one `map_kind` step from its kind is removed

The root maps `ts_project` to `my_ts`, and `a/BUILD.bazel` holds `my_ts(name =
"a", srcs = ["lib.ts"])`, but `a/lib.ts` is gone. Both engines mark the rule
empty, so both remove it and its load. Under a chain of two steps
aspect-gazelle leaves the rule (`js_map_kind_chain_deleted_package`,
`js_map_kind_chain_deleted_package_middle_kind`). The expected output is the
reference's.
