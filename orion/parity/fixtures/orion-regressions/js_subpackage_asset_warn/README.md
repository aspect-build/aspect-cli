# Assets of other packages under warn

`main.ts` imports `./img/logo.svg` (a package of assets only),
`./widgets/star.svg` (exported with `exports_files` beside a `ts_project` that
does not list it) and `./gen/g.svg` (a `genrule`'s output). No rule of those
packages holds the file, so Orion warns for each and writes no `deps`; an
exported file is no provider (docs/orion/plan.md, Known differences).
aspect-gazelle depends on the three raw files. The expected output is Orion's.
