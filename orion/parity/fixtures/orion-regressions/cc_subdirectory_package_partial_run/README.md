# A subdirectory with a BUILD file is its own package in a partial run too

`lib` groups by `subdirectory`, with `tests` as a test subdirectory, and its
`cc_test` lists `tests/lib_test.cc`; `lib/tests` has an empty BUILD file, so
it is a package of its own. The run updates only `lib` (`-r=false lib`).

A known difference (docs/orion/plan.md, Known differences). gazelle_cc knows a
subdirectory is a package only when the run has configured it or generated rules
in it (`buildFileDirRels`), and a partial run visits neither `lib/tests` nor
anything below `lib`, so both references take `tests/lib_test.cc` into `lib`'s
rules and keep the `cc_test`, whose source then lies in another package, which
Bazel rejects. Orion reads the subdirectory's files, as a full run would, and
drops the `cc_test` from `lib`, as both references do in the full run of
`cc_subdirectory_package_full_run`. The expected output is Orion's.
