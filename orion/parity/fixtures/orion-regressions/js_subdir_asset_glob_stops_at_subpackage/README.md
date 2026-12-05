# A glob that stops at a subpackage

The root's hand-written `js_library` `imgs` lists `glob(["**/*.svg"])`, and
`img`, holding a BUILD file, is a package whose `js_library` `logo` lists
`logo.svg`. Bazel's glob does not enter a subpackage, so `imgs` does not hold
`img/logo.svg`, and `main.ts`'s import of `./img/logo.svg` resolves to
`//img:logo` alone, as aspect-gazelle's does. Settled by the reference.
