# A bare import gets its @types package

`node/a.ts` imports the Node.js builtin `node:fs` and `node/b.ts` the npm
package `jquery`, and the root's pnpm project depends on `jquery`,
`@types/jquery` and `@types/node`, so `node` depends on `jquery` and both
`@types` packages, in aspect-gazelle and Orion alike. The boundary of
`js_file_import_no_types`, `js_file_import_provided_no_types` and
`js_declared_file_import_no_types`, where a path's first segment names
`node` or `jquery` and Orion adds no `@types` package.
