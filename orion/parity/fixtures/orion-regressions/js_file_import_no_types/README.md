# A relative import gets no @types package from its path

`node/a.ts` imports `./b`, which `node/b.ts`, a source of the same target,
provides, and the root's pnpm project depends on `@types/node`. A known
difference (docs/orion/plan.md, Known differences): aspect-gazelle's
`resolveImportTypes` reads the first segment of the import's workspace path,
`node/b`, as a package name, so `node` depends on `//:node_modules/@types/node`;
Orion reads a path only as a file, so `node` has no deps. The expected output
is Orion's. `js_package_import_types` is the same tree importing the bare
`node:fs` and `jquery`, which both resolve to their `@types` packages.
