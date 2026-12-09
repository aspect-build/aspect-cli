# A relative import of a provided file gets no @types package

`app/main.ts` imports `../jquery/x`, which the `jquery` target provides, and
the root's pnpm project depends on `jquery` and `@types/jquery`. A known
difference (docs/orion/plan.md, Known differences): aspect-gazelle resolves the
path to `//jquery` and also reads its first segment as the npm package
`jquery`, so `app` depends on `//:node_modules/@types/jquery` as well; Orion
reads a path only as a file, so `app` depends on `//jquery` alone. The
expected output is Orion's. `js_package_import_types` imports the bare
`jquery`, which both resolve to the package and its `@types` package.
