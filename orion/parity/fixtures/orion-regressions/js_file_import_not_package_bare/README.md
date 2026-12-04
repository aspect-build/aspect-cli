# A bare import of a package subpath resolves to the package

`app/main.ts` imports the bare `jquery/l10n.json`, and the root's pnpm
project depends on `jquery` and `@types/jquery`, so `app` depends on both
packages, as in aspect-gazelle. The boundary of
`js_file_import_not_package`, where the same file imported by a relative path
resolves to the file.
