# A gitignored file in a subdirectory is not collected

`img/ignored.svg` is gitignored, so the walk does not list it, Orion does not
collect it, and both aspect-gazelle and Orion report `./img/ignored.svg` as an
unknown dependency, under `warn`. Settled by the reference: a boundary of
`js_subdir_assets`.
