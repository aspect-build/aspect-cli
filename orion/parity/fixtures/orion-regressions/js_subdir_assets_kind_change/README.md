# A subdirectory asset in a ts_project becoming a js_library

`root` is a `ts_project` with `assets = ["img/logo.svg"]`, and its only source
is now `main.js` (`js_files **/*.js`), which imports `./img/logo.svg`. The rule
becomes a `js_library`, which has no `assets`, so Orion lists the asset in
`srcs`, as it does an asset of the package directory. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle does not collect it and
depends on the raw file `//img:logo.svg`. The expected output is Orion's.
