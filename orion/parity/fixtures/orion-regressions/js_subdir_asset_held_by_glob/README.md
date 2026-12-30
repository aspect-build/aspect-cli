# A subdirectory's file that a hand-written rule's glob holds

`js_subdir_asset_held_by_rule` with the root's `js_library` `imgs` listing its
files as `glob(["img/*.svg"])`. A glob holds what Bazel's would, across the
package's subdirectories with no BUILD file, so `//:root` leaves
`img/logo.svg` to `:imgs` and depends on it, as aspect-gazelle's does.
Settled by the reference. `js_subdir_asset_held_by_glob_cross_package` adds an
importer in another package.
