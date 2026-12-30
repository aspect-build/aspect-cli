# Package file rules under update_only, removed together

The root sets `generation_mode update_only`, so the `.cfg` files of a subdirectory
without a BUILD file belong to the package above (`pkgs/a/conf`), and those of a
subpackage do not (`pkgs/a/sub`). `aspect_gazelle/files.axl` adds a `files_index` of
`BUILD.bazel` and every `.cfg` file and a `bundle_check`, a kind registered only for
its load, with no attribute; it removes both together where there is no `.cfg` file
(`pkgs/c`, whose `sh_test` stays). Where the package has a `copy.marker`, a
`copy_to_bin`, which aspect-gazelle knew without registration, copies the `.cfg`
files that are not tests; it is removed elsewhere (`pkgs/b`), and the `legacy_copy`
it replaced is removed everywhere.

`files.axl` is the port. It declares `copy_to_bin` as aspect-gazelle's built-in kind
was declared, and reads only the package's own marker: `generate.match.files` also
claims `pkgs/b/conf/copy.marker`, which the old `aspect.SourceFiles` did not.
