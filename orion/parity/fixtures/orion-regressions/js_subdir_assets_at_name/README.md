# A subdirectory file whose path Bazel reads as a label is not collected

`main.ts` imports `./@icons/x.svg`, from a subdirectory with no BUILD file.
Its path from the package, `@icons/x.svg`, would read as a repository label in
`assets` and break the package, so Orion does not collect it, and both
aspect-gazelle and Orion depend on the raw file `//@icons:x.svg`. Settled by the
reference: a boundary of `js_subdir_assets`.
