# A subdirectory with a BUILD file is its own package

The tree of `cc_subdirectory_package_partial_run`, run over the whole
repository: `lib/tests` has a BUILD file, so gazelle_cc's `subdirectory`
grouping leaves its files to it. `lib`'s `cc_test` loses its only source and is
removed, and `lib/tests` gets a `cc_test` of its own. Settled by the reference.
