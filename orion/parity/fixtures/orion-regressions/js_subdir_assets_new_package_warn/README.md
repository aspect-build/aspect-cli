# A subdirectory the run makes a package

`main.ts` imports `./plain/p.svg` and `./fresh/new.svg`. `plain/` holds only
`p.svg`, so it belongs to the root package and Orion collects `plain/p.svg`
into `assets`. `fresh/` holds `f.ts` too, so the run writes `fresh/BUILD.bazel`
(`ctx.generates_rules`), `new.svg` is a file of another package, and since
`//fresh` does not hold it, the import is reported under `warn`. A known
difference (docs/orion/plan.md, Known differences): aspect-gazelle depends on
the raw files `//plain:p.svg` and `//fresh:new.svg`. The expected output is
Orion's.
