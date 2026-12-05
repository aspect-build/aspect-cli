# A subdirectory's file that a glob holds, imported from another package

The root's hand-written `js_library` `imgs` lists `glob(["img/*.svg"])`, and
`app/main.ts` imports `../img/logo.svg`. The index records what the glob holds
as Bazel expands it, `img/logo.svg` included, so `//app` depends on `//:imgs`,
as aspect-gazelle's does. Settled by the reference.
