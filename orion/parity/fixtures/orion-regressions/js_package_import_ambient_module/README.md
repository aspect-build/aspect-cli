# A bare import resolves to an ambient module

`main.ts` imports the bare `lib/thing`, which no file or package provides,
and `types/m.d.ts` declares `declare module "lib/thing"`, so the root depends
on `//types`, in aspect-gazelle and Orion alike. The boundary of
`js_file_import_not_ambient_module` and
`js_file_import_not_ambient_module_error`, where the relative `./lib/thing`
names the same workspace path and Orion adds no dep.
