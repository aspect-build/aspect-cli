# A declared relative import gets no @types package from its path

The root declares `# gazelle:js_import ./jquery/x`, which every package below
imports, `jquery/x.ts` provides `jquery/x`, and the root's pnpm project
depends on `jquery` and `@types/jquery`. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle reads the first
segment of the declared path as the npm package `jquery`, so both `app` and
`jquery` depend on `//:node_modules/@types/jquery`; Orion reads a path only as
a file, so `app` depends on `//jquery` alone and `jquery`, which provides the
path itself, has no deps. The expected output is Orion's.
`js_package_import_types` imports the bare `jquery`, which both resolve to the
package and its `@types` package.
