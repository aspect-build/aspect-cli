# Under update_only, subdirectory grouping takes a subdirectory's files once

`# gazelle:generation_mode update_only` with `# gazelle:cc_group subdirectory`
and `# gazelle:cc_group_subdirectory_test tests` at the root, and a `tests/`
with no BUILD file. `tests/check.cc` reaches the root's rules twice, among the
root's files by its path (update_only lists a subdirectory without a BUILD file
in its parent's) and through the grouping of `tests`; it lands only in the
`cc_test`, although its name is not a test file's. Settled by the reference.
