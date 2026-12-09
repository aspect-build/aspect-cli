# A deleted package's load a keyword argument still reads is kept

`js_map_kind_one_step_deleted_package` with `with_rule(name = "b", rule =
my_ts)` in `a/BUILD.bazel`. Both engines remove the `my_ts` rule, whose
`a/lib.ts` is gone, and keep the load of `my_ts`, which the keyword argument
still reads. A dict or a top-level assignment reading it instead
(`js_map_kind_one_step_deleted_package_dict_ref`,
`js_map_kind_one_step_deleted_package_assign_ref`) is a known difference. The
expected output is the reference's.
