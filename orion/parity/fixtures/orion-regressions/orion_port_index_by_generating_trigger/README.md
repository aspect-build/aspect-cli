# Indexing by generating runs where a rule of an extension's kind is

Language `npm` names `//:node_modules/@x/<dir>` as the provider of `npm` import
`@x/<dir>` in `lib` and in `tools`, and generates an `npm_pkg` in `lib` that provides
`pkg` import `lib`; in `web` it generates an `app` importing all three, each optional.
The run updates `web` only. aspect-gazelle's orion host indexed a package it did not
update by running the extension's `declare` there when Gazelle asked it for the
imports of an existing rule of one of its kinds: `lib` holds an `npm_pkg`, but `tools`
holds only an `sh_binary`, a kind no extension declares, so `tools` was never run and
its provider is never found. `deps` is `//:node_modules/@x/lib` and `//lib`. The port
declares `index_with_generate_rules = True`, and Orion runs `generate_rules` in a
package it only indexes under the same condition. `npm.axl` is the case's extension in
Orion's API, which Orion runs; `aspect_gazelle/` holds the same extension in
aspect-gazelle's, which the reference runs (`ORION_EXTENSIONS`).
