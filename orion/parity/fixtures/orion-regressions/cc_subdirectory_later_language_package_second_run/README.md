# A second run moves a later language's subdirectory's C/C++ files into it

The output of `cc_subdirectory_later_language_package` run again, with gazelle_cc
before rules_python (`ENABLE_LANGUAGES=cc,python`). The first run left
`tests/check.cc` in `lib`'s `cc_test` while rules_python wrote
`lib/tests/BUILD.bazel`, so that `cc_test` names a source of another package,
which Bazel rejects. Now `lib/tests` has a BUILD file, so gazelle_cc generates a
`cc_test` of `check.cc` there and `lib` drops its own. Settled by the reference.
