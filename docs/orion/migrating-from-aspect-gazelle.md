# Migrating from aspect-gazelle to `aspect generate`

`aspect generate` generates and updates BUILD files with generate languages:
language extensions written in AXL against the generate language API, which they
load with `load("@aspect//generate/api.axl", "generate")`.

This guide tracks that API at **version 0**, which may still change until version 1
is frozen. Re-read it when you move to a newer Aspect CLI. The API itself is
specified in the Aspect CLI repository, in
[docs/orion/plan.md](https://github.com/aspect-build/aspect-cli/blob/orion/docs/orion/plan.md),
section "Generate language API, version 0".

It has two parts:

1. [Extensions](#part-1-extensions): rewriting extensions written against
   aspect-gazelle's Starlark orion API (`aspect.orion_extension`,
   `aspect.gazelle_rule_kind` and the rest) to the generate language API.
2. [Repositories](#part-2-repositories): moving a repository from Gazelle or
   aspect-gazelle (including earlier Aspect CLI releases, whose `aspect configure`
   ran aspect-gazelle) to `aspect generate`.

Every mapping below was exercised by rewriting the extensions of aspect-gazelle's own
orion and runner test suites, which now run as parity cases of `aspect generate` in
the Aspect CLI repository (`orion/parity/fixtures/aspect-gazelle-orion/` and
`orion/parity/fixtures/aspect-gazelle-runner/`), or by the `orion_port_*` cases of
`orion/parity/fixtures/orion-regressions/`, each an extension written against
aspect-gazelle's API (under `aspect_gazelle/`, which the reference runs) beside its
port. Each row names a case that uses it. A row marked **untested** was not
exercised by those cases.

An agent skill that carries out this migration step by step is published alongside
this guide ("Agent skill: migrating to `aspect generate`").

## Part 1: extensions

### How the two models differ

- **Static declaration.** aspect-gazelle called `prepare` in each directory to learn
  the sources and queries. A generate language declares its source groups and
  extractions once, in `generate.language(...)`. Logic that chose sources per
  directory moves into `generate_rules`, which filters the static groups, and into
  `configure`, which derives per-directory values into `ctx.data`.
- **One language per extension, one index for all.** aspect-gazelle hosted every
  plugin inside one Gazelle language named `orion`. Each extension is a generate
  language of its own, with its own name, kinds and directives, but the index is
  still one for every language, keyed by import type, so an extension finds what
  another provides, and `resolve` directives naming `orion` or an import type match
  as they did.
- **Explicit registration.** Extensions are not found by a directory glob
  (`ORION_EXTENSIONS_DIR`) or a list (`ORION_EXTENSIONS`, `aspect_gazelle(extensions
  = [...])`). A module's `MODULE.aspect` names each file and language with
  `use_generate_language`, and the root `MODULE.aspect`'s `generate_language_order`
  lists the order they run in.
- **Resolution is the extension's policy.** aspect-gazelle failed the run on an
  import nothing provides and on one several rules provide. The default chain
  (`@aspect//generate/resolve.axl`) ignores both; an extension that wants the old behaviour
  says so in its `resolve` callback.
- **A broken extension fails the run.** aspect-gazelle logged a plugin that did not
  load and went on without it. `aspect generate` stops and writes nothing.

### Mapping

| aspect-gazelle | Generate language API | Notes | Case |
| --- | --- | --- | --- |
| `aspect.orion_extension(id = "my-ext", ...)` | `my_ext = generate.language(name = "my_ext", api = 0, ...)`, exported | A language name matches `[a-z][a-z0-9_]*`, so `-` becomes `_`. | every case |
| `ORION_EXTENSIONS_DIR`, `ORION_EXTENSIONS`, `aspect_gazelle(extensions = [...])` | `use_generate_language("<file>.axl", "<exported name>", ...)` in `MODULE.aspect` | One line per file, naming every language the file exports: a file that called `aspect.orion_extension` twice exports two. A file only loaded by others is not declared. aspect-gazelle ran the extensions where the rule lists its `orion` language, or else after its other languages: declare them there, or list the order with `generate_language_order` (see [Declare the languages](#declare-the-languages)). Among themselves they ran in the order `ORION_EXTENSIONS` lists them, then those of `ORION_EXTENSIONS_DIR` by file name, and their new rules land in a BUILD file in that order: keep it. | every case, orion_port_glob_groups, orion_port_extension_order, orion_port_extension_order_listed |
| `aspect.gazelle_rule_kind(k, {"From": ..., "NonEmptyAttrs": ..., "MergeableAttrs": ..., "ResolveAttrs": ...})` | `generate.kind(name = k, loaded_from = ..., non_empty = ..., mergeable = ..., resolve = ...)` in `kinds = [...]` | | query-regex |
| A kind with no `NonEmptyAttrs` | `generate.kind(..., non_empty = [])` | aspect-gazelle deletes a rule of such a kind whenever a removal matches it, whatever attributes it keeps. Leaving `non_empty` out keeps the rule, as for a Gazelle kind with none. | orion_port_marker_sets, orion_port_suite_configs, orion_port_package_files |
| Kinds the old host knew without registration, such as `copy_to_bin` | Declare them with `generate.kind` | `filegroup` and `alias` merge as Gazelle's generic kinds without a declaration, but `ctx.targets.remove` empties one only when a language declares its kind, and otherwise deletes only a `filegroup` without `srcs` or an `alias` without `actual` (see the `ctx.targets.remove` row). aspect-gazelle's `copy_to_bin` was `generate.kind(name = "copy_to_bin", loaded_from = "@bazel_lib//lib:copy_to_bin.bzl", non_empty = ["srcs"], mergeable = ["srcs"])`. Left undeclared, another kind gets no load and merges nothing, as the next row says. | rule-removal, source-collecting, orion_port_package_files |
| Emitting a kind no extension registers | `ctx.targets.add(k, ...)` with the kind undeclared | Both merge it as Gazelle merges a kind it knows nothing of: no load is added, and an existing rule keeps every value it has and gains the attributes it lacks. An import in such a rule's attributes differs: aspect-gazelle dropped the attribute's imports without a word, so a new rule lacked them, where `aspect generate` resolves them as for a declared kind. Declare the kind, or drop the imports, to get one result from both. | orion_port_undeclared_kind |
| `aspect.gazelle_rule_kind("filegroup", {...})`, redeclaring a generic kind | `generate.kind(name = "filegroup", ...)` | Its attribute sets replace the generic kind's for the rules the run merges. | orion_port_doc_collector |
| `aspect.gazelle_rule_kind(k, ...)` in two extensions | `generate.kind(name = k, ...)` in both languages, with the same `loaded_from` | aspect-gazelle kept the last registration and warned. `aspect generate` merges every rule of the kind by both declarations: their attribute lists are united, `match_any` and `qualified_map_kind` hold when either sets them, and a `non_empty` only one gives applies. Each language loads the kind from its own `loaded_from`, where aspect-gazelle took the last one's. Two different `select_merge` values fail the run, naming both languages and their modules. The last language to declare the kind indexes its hand-written rules, once, and every extension language finds them through the one index; where that language does not run, the last one before it that runs there indexes them. | orion_port_shared_kind |
| Emitting a kind another language owns, such as `js_library` | `ctx.targets.add("js_library", ...)` without declaring it | It merges and loads as the owning language declares it. | jest-targets, js_binary-main |
| `prepare(ctx)` returning `aspect.PrepareResult(sources, queries)` | `sources = {...}` and `extract = {...}` on `generate.language` | Per-directory choices move to `configure` and `generate_rules`. | has-file |
| `aspect.SourceExtensions(".x", ...)` | `generate.match.extensions(".x", ...)` | | query-regex |
| `aspect.SourceFiles("a", "sub/b", ...)` | `generate.match.paths("a", "sub/b", ...)` | Both match the exact path from the package. `generate.match.files("a")` matches the base name `a` in the subdirectories a package holds too (`generation_mode update_only`). | orion_port_source_paths, jest-targets, orion_port_suite_configs, orion_port_package_files |
| A list of filters for one group, `{"g": [aspect.SourceFiles(...), aspect.SourceExtensions(...)]}` | A list of matchers, `{"g": [generate.match.paths(...), generate.match.extensions(...)]}` | The group claims the files any of them matches. | orion_port_source_paths |
| `aspect.SourceGlobs(patterns, exclude = [...])` | `generate.match.globs(*patterns, exclude = [...])` | Patterns are checked when the extension loads. | source-collecting-excludes, bad-sourceglob |
| An unnamed list of sources; iterating `ctx.sources` | A named group, read as `ctx.sources.<group>` | To walk several groups, concatenate them. | query-js, orion_port_ts_queries |
| Sources chosen per directory: `prepare` returning globs built from `ctx.rel`, or groups named by a directive | A static group that claims every candidate (`generate.match.globs("**")`, or the extensions), filtered in `generate_rules` with `generate.glob.matches(glob, src.path)`; groups a directive names go into `ctx.data` in `configure` | | orion_port_glob_groups, orion_port_doc_collector |
| `dir(ctx.sources)` and `getattr(ctx.sources, g)` over named groups; `len(ctx.sources)` or `if ctx.sources` | The groups' names, kept by `configure`, and the files each one matched; `len(ctx.sources)` counted the sources of every group together, so it is 0 only when no group matched a file | | orion_port_glob_groups |
| `aspect.RegexQuery(expression, filter, content_filter)` | `generate.extract.regex(pattern, filter = ..., prefilter = ...)` | `m.captures["n"]` becomes `m.named["n"]`. | query-regex, orion_port_ts_queries |
| A query's `filter = "*.test.js"` | `filter = "*.test.js"` on the extraction | Both are globs over the path from the package: `*.test.js` matches the package's own files only, not those of a subdirectory without a BUILD file that `generation_mode update_only` folds in; write `**/*.test.js` for those. | orion_port_source_paths |
| `aspect.AstQuery(query, grammar, filter)` | `generate.extract.ast(grammar, query, filter = ...)` | The grammar is required; declare one extraction per grammar with a `filter` where the old one was guessed from the file name, which took `typescript` for `.js`, `.mjs` and `.cjs` files too and `tsx` for `.jsx`. `m.captures["n"]` (a string) becomes `m.captures["n"][0].text`: `captures` lists every node a capture took, and aspect-gazelle gave the first of a quantified one. | query-java, query-ast-no-grammar, orion_port_ts_queries |
| `aspect.RawQuery()` | `generate.extract.raw()` | | query-raw |
| `aspect.JsonQuery("<jq>")` | `generate.extract.jsonc()`, then compute the query over `.value` in AXL | There is no jq kind. `jsonc` accepts comments and trailing commas. | query-json, crossresolve-pnpm-names, orion_port_package_scripts, orion_port_workspace_packages |
| `aspect.YamlQuery("<yq>")` | `generate.extract.yaml_document(typed = True)`, then compute the query over `.value` | `typed = True` gives scalars the types yq gave them: ints (`0x1F` is 31), floats (written as Gazelle writes them, `1e+06`, `2` for `2.0`), bools for `true`/`True`/`TRUE`, None for `null`, strings for the rest (`yes`, quoted scalars, dates, and what yq could not read back, such as `0b101` and `.inf`). Without it every scalar is its text, `"true"` included. yq's `keys` is the dict's keys, `select(test("<re>"))` a filter written in AXL. | orion_port_typed_yaml, query-yaml, orion_port_glob_groups, orion_port_yaml_metadata, orion_port_workspace_packages |
| `aspect.TomlQuery("<yq>")` | No equivalent | Parse it another way or wait for a TOML document extractor. | query-toml (fails) |
| `content_filter = "import"` (plain text) | `prefilter = "import"` | | content-filter |
| `content_filter` with a regex | An extra `generate.extract.regex(...)` whose result gates the others in `generate_rules` | `prefilter` is plain text. | content-filter |
| `file.query_results["q"]` | `src.extracted.q` | `None` when the filter or prefilter left the file out, so read it as `src.extracted.q or []`. Computed when first read: a source whose `.extracted` no callback reads is never parsed. | content-filter-empty-results |
| `declare(ctx)` | `generate_rules(ctx)` | | every case |
| `analyze(ctx)`, once per source | A loop over the sources in `generate_rules` | | data-analyze-read |
| `ctx.targets.add(name = n, kind = k, attrs = a, symbols = s)` | `ctx.targets.add(k, n, attrs = a, provides = s)` | The kind comes first. | every case |
| `ctx.targets.remove(n)`, `ctx.targets.remove(n, kind)` | The same | It does nothing unless the BUILD file has a rule named `n`. The first rule of the name is emptied as a rule of `kind`, or of its own kind as the file spells it without one, which takes one `map_kind` step; a rule whose kind, its `map_kind` chain applied, is another stays. The merge uses the kind info aspect-gazelle's did, whose kind table held only declared kinds: that of the kind the directory last maps to the removed kind, by a generated, existing or removed rule, else that of the removed kind, and none for a kind no extension declares, `filegroup` and `alias` included. The rule goes unless it is marked `# keep` or keeps one of that info's `non_empty` attributes once its `mergeable` ones, and after resolution its `resolve` ones, are cleared; without info it stays, but for a `filegroup` without `srcs` or an `alias` without `actual`, which goes. A rule of an `alias_kind` wrapper is left empty or not by that info of the kind it wraps, so removed by its own kind it goes when it lacks that info's `non_empty` attributes, and stays when the wrapped kind has none: a wrapper of a `filegroup` or `alias` no extension declares stays whatever it holds, as does a wrapper of a `map_kind` target the directory maps no rule of a declared kind to. So declare a kind with `generate.kind` to empty its rules, and a rule of a `map_kind` target of a declared kind is emptied only where the last rule the directory maps to the target is of the declared kind. A rule the callback then adds under `n` replaces it, unless the removed rule's kind is one no extension declares and the new rule's another: that is still a name clash, as it was for aspect-gazelle. `ctx.targets.empty(kind, n)` empties the name whether or not the file has the rule, which also deletes a rule of that name the run adds when nothing keeps it. | orion_port_rule_removal, orion_port_remove_matrix, orion_port_remove_matrix_declared, orion_port_remove_core_kinds, orion_port_remove_declared_core_kinds, orion_port_remove_mapped_kind, rule-removal, jest-targets, orion_port_glob_groups |
| `# gazelle:map_kind filegroup my_fg ...` over a `maybe(filegroup, ...)` | The same | aspect-gazelle left a first argument of a kind no extension declares alone. `aspect generate` renames it, as Gazelle does for `filegroup` and `alias`, so `maybe(filegroup, ...)` becomes `maybe(my_fg, ...)` and the file gains the load of `my_fg`. Expect that diff on migration. It changes nothing a removal deletes. | orion_port_remove_maybe_generic, go_map_kind_maybe_generic |
| `ctx.targets.add(..., attrs = {"a": []})`, an empty list | `attrs = {"a": value or None}` | aspect-gazelle left an attribute whose list is empty out of the rule; `aspect generate` writes `a = []`. | orion_port_glob_groups, orion_port_ts_queries, orion_port_empty_dict |
| `ctx.targets.add(..., attrs = {"a": {}})`, an empty dict | The same | Both write it over two lines, `{` and `}`. | orion_port_empty_dict |
| `None` as a value in a dict attribute value, such as `attrs = {"env": {"A": "1", "B": None}}` | The same | aspect-gazelle panicked (`type not supported: <nil>`) and exited 2; `aspect generate` leaves the entry out and writes the rest of the dict. | |
| A source as an attribute value, such as `attrs = {"srcs": ctx.sources}` | `attrs = {"srcs": ctx.sources.<group>}`, or one source | Each source is written as its path from the package, in a list or a dict value too. | orion_port_source_attrs, orion_port_glob_groups |
| An existing rule of the name `ctx.targets.add` gives, of another kind an extension declares | The same: the merge leaves the existing rule as it is and adds nothing | A property choosing between two kinds for one name does not change an existing rule's kind, as Gazelle's merge did not; `change_kind = True` on `ctx.targets.add` replaces it. | orion_port_kind_by_property |
| An existing rule of the name `ctx.targets.add` gives, of a kind no extension declares, such as `filegroup`: `Source rule generation error: failed to generate target ... a target of kind ... with the same name already exists.` | The same | The run fails with `<lang>/name-clash` and writes nothing, as aspect-gazelle's did. Rename one of the rules. | orion_port_name_clash |
| Two rules of one name in one package, from `ctx.targets.add` twice | The same | aspect-gazelle wrote both and exited 0, logging `multiple rules found with label`; Bazel rejects the package. `aspect generate` writes both too and exits 1 with `<lang>/duplicate-rule`. Give each rule its own name. | orion_duplicate_rule_names_fresh, orion_duplicate_rule_names |
| `attrs = {"name": n, ...}`, the name repeated | `attrs = {...}` | Drop the key: the name is `ctx.targets.add`'s argument. Both write the key as the rule's name, so another name in it renames the rule. | orion_port_name_in_attrs |
| An import in an attribute the kind does not list in `ResolveAttrs`, such as `attrs = {"tasks": [aspect.Import(...)]}` | The same, with `generate.Import(...)` | For a kind an extension registers, both resolve every attribute that holds an import; for a kind none registers, see the row on emitting such a kind. A new rule takes the labels; an existing rule takes them where the kind merges the attribute (`MergeableAttrs`, `mergeable`) and keeps its own value where it does not. List the attribute in `resolve = [...]` to merge it as a resolve attribute. | orion_port_imports_in_plain_attr |
| `aspect.Symbol(id = i, provider = p)` | `generate.Symbol(p, i)` | | query-regex |
| `aspect.Import(id = i, provider = p, optional, multiple, ancestor, src)` | `generate.Import(p, i, optional = ..., multiple = ..., ancestor = ..., src = ...)` | `multiple` and `ancestor` together are refused when the import is built. | imports-multiple, ancestor-import, orion_port_doc_collector |
| Failing on an unresolved or ambiguous import (the old default) | `resolve` calling `resolution.resolve_rule(ctx, rule, unresolved = "critical", ambiguous = "critical", main_repo = True)` | `main_repo` writes labels of the repository relative, as aspect-gazelle did. | imports-missing, imports-multiple-singleton, imports-resolve-override, orion_port_relative_symbols |
| An attribute mixing constants and imports, such as `["//x:base"] + [aspect.Import(...) for p in paths]`, its labels written after the constants, sorted and once each (the old default) | The same list with `generate.Import` placeholders, and `order = "sorted"` in the `resolution.resolve_rule` call of the row above | `order = "sorted"` writes a list's labels after its other values, once each: labels of the rule's package (`:name`) first, then by repository, package and name. Without it, a list keeps its labels where its imports stand, in resolution order. | orion_port_sorted_labels, orion_port_shared_symbols, orion_port_workspace_packages |
| `ctx.add_symbol(id, type, aspect.Label(pkg = ctx.rel, name = n))` | `ctx.targets.provide(n, [generate.Symbol(type, id)])` | Indexes the label `:n` of the directory. A single import no rule provides ranks these providers with deferred ones, nearest package first. | imports-symbol-db, imports-multiple-union, imports-symbol-nearest |
| `ctx.add_symbol(id, type, aspect.Label(pkg = p, name = n))` with `p` another package | `ctx.targets.provide("//p:n", [generate.Symbol(type, id)])` | Any absolute label; `@repo//p:n` for another repository. | imports-symbol-import |
| `ctx.add_symbol(id, type, aspect.Import(...))`, a symbol provided by whatever the import resolves to | `ctx.targets.provide(generate.Import(...), [generate.Symbol(type, id)])` | A deferred provider: `ctx.find` resolves it in the declaring directory, its `resolve` directives applying, through the index as the declaring language reads it, which holds every extension's providers. A single import no rule provides ranks deferred providers and those named by label nearest first and passes over those that resolve to nothing; an import cycle, or a deferred import of one rule that several rules provide, fails the run. | imports-symbol-import, imports-symbol-import-cycle, imports-symbol-import-unresolved |
| A symbol one extension provides and another imports, through the one symbol database | Nothing to change: `generate.Symbol(type, id)` in one language, `generate.Import(type, id)` in the other | `ctx.find` reads every extension language's index records, deferred providers included. | orion_port_shared_symbols |
| `ctx.add_symbol(..., label = aspect.Import(...))` collecting a subtree at an anchor directory | `ctx.contribute(anchor, key, value)` below and `ctx.contributions(key)` at the anchor | | crossresolve-js-symbol-import |
| `aspect.Label(repo, pkg, name)` as an attribute value | A label string, for example `labels.relative(labels.new(repo, pkg, name), "", ctx.rel)` from `@aspect//generate/labels.axl` | `labels.relative` takes any character, so a label of a non-ASCII package is written relative to it too. | attr-types, orion_port_label_attrs_non_ascii |
| `properties = {"p": aspect.Property(type, default)}`, `ctx.properties.p` | `directives = {"p": generate.directive.string/int/bool/lines/list/enum(default = ..., gazelle_prefix = True)}`, `ctx.config.p` | `gazelle_prefix = True` keeps `# gazelle:p` lines working. A string takes the last line's value. | property-types, is-local, orion_port_typed_directives, orion_port_property_types |
| The same property in the `properties` of several extensions, each reading the one directive | Each language declares the directive | Each reads it with its own type and default, as each extension did. | orion_port_extension_order |
| `aspect.Property(type = "number")` | `generate.directive.int(default = n, gazelle_prefix = True)` | A base-10 integer that fits in 64 bits, with an optional sign. A value that is not one is an error that leaves the value inherited; aspect-gazelle logged it and used the default. | orion_port_typed_directives |
| `aspect.Property(type = "bool")` | `generate.directive.bool(default = b, gazelle_prefix = True, true_values = ["true"])` | aspect-gazelle's bool was true for the value `true` alone, so `True`, `1` and `yes` were false; `true_values = ["true"]` reads it that way. Without `true_values` the directive takes Go's `strconv.ParseBool` spellings (`1`, `t`, `T`, `true`, `TRUE`, `True` and the false ones), where `True` is true, and any other value is an error. | orion_port_typed_directives |
| `aspect.Property(type = "[]string")`, one value per directive line, a directory's own lines replacing those it inherits | `generate.directive.lines(default = [...], gazelle_prefix = True)` | Each line's whole value is one item, spaces kept, and a line with no value is `""`. `generate.directive.list` splits each line on whitespace instead, and with `repeated = True` adds a directory's lines to its parent's. | orion_port_typed_directives, orion_port_glob_groups, orion_port_property_types |
| `ctx.properties.is_local(p)` | In `configure`, whether `ctx.directives` holds `p`; keep the answer in `ctx.data` | `ctx.directives` exists only in `configure`. | is-local, imports-multiple |
| `ctx.data[k] = v` in `prepare` | `ctx.data[k] = v` in `configure` | Every other callback gets `ctx.data` frozen. In `configure`, values inherited from the parent directory are frozen too: assign a changed copy (`ctx.data[k] = ctx.data[k] + [x]`) instead of changing one in place. | data-inherit, data-readonly, orion_port_property_types |
| `ctx.has_file(name)` | `ctx.has_file(paths.join(ctx.rel, name))` | The path is relative to the repository root. A BUILD file counts, as it did. | has-file, orion-gentypes, orion_port_marker_sets, orion_port_property_types |
| `path.join`, `path.base`, ... | `paths.join`, `paths.base`, ... from `@aspect//generate/paths.axl` | | query-js |
| `load("tools/x.star", ...)`, `load("./x.star", ...)` | `load("tools/x.axl", ...)` (from the module root) or `load("./x.axl", ...)` | Loads reach `@aspect//generate/` and the extension's own module only. | starlark_load, orion_port_extension_order |
| `load("//tools:defs.bzl", ...)`, a constants file the repository's Bazel code loads too | The same, when the extension's module root is the repository root; else `load("tools/defs.bzl", ...)` (from the module root) or `load("./defs.bzl", ...)` | A `.bzl` file loads as AXL. Bazel's globals (`rule`, `native`, `select`, `provider`, ...) are stand-ins that fail only when called, naming the file, the line and the global, so a file whose macros call `native` loads for its constants, which aspect-gazelle refused (`undefined: native`). A `.bzl` file loads others by path or by label too: `//pkg:x.bzl` as above, `:x.bzl` from its own package. A label of another repository (`@repo//...`) is refused. Watch mode reloads the languages when the file changes. | orion_port_bzl_constants, bzl_macros |
| `load("@my_module//plugins:x.star", ...)` through runfiles | No equivalent | **Untested.** Make the shared file part of the module that loads it; a `.bzl` file of that module loads as above. | none |
| Existing rules of packages the run does not update, indexed by re-running `declare` | `index_with_generate_rules = True` on `generate.language`, or an `imports(ctx, rule)` callback returning `generate.Indexed(...)` | The flag runs `generate_rules` in each such package whose BUILD file has a rule of an extension language's kind, as aspect-gazelle ran `declare` there only for such a rule: an existing rule takes what the generated rule of its name and kind provides, and what `ctx.targets.provide` declares there is indexed, which `imports` cannot see. A rule `generate_rules` removes there and an update would delete is not indexed, and a language switched off there runs nothing. It costs a generation per such package; `imports` reads only the rule. | orion_port_index_by_generating, orion_port_index_by_generating_trigger, orion_port_switch_index, ancestor-import-lazy, incremental-0, crossresolve-pnpm-names-lazy |
| Every import id treated as a directory to index lazily | `ctx.index_dirs(rels)` in `generate_rules` | | incremental_lazy-0 |
| An import of provider `js` from an extension | `generate.Import("js", ...)`; the default chain finds it through the JS language's `find` callback | | crossresolve-orion-imports-js, crossresolve-pnpm |
| A symbol of an extension that JS imports | `generate.Symbol("js", ...)` in the extension's `provides`; nothing else | JS reads the extension languages' index records, as it read the orion host's through its `CrossResolve`. | crossresolve-js-imports-orion, crossresolve-js |
| `# gazelle:resolve <type> orion <imp> <label>` | Unchanged | A directive naming `orion` as the resolving language matches the imports of every extension language, as it matched every extension; one naming the extension's own language name matches too. | orion_port_resolve_by_import_type, ancestor-import, imports-multiple-resolve |
| `# gazelle:resolve <provider> <imp> <label>` (three arguments) | Unchanged | It matches an extension language's import of type `<provider>`, after any directive naming the language or `orion`, as aspect-gazelle tried them. | orion_port_resolve_by_import_type, imports-resolve-override |
| `# gazelle:lang js,orion` | List the extensions' own names | | npm_bin_wrapper |
| `# gazelle:<id> enabled\|disabled` | `# aspect:<name> enabled\|disabled`, or `# gazelle:<name> ...` | The core reads it for every language whose name is no directive a language of the run declares, nor a core directive (`lang`, `exclude`, ...): `disabled` turns the language off in the directory and those below, leaving its existing rules as they are, until `enabled`. It also takes `false` and `true`, and the four values in any case. Any other value is an error that leaves the language as it was and fails the run under `--strict`, as every invalid directive does; aspect-gazelle turned the extension off for any value but `enabled`, so a switch written `true` or `Enabled` turned it off there and turns it on here. aspect-gazelle also read `# gazelle:<id>.opt x` as this switch set to `.opt x`, turning the extension off; `aspect generate` reads it as the switch too and reports the line as an error that explains this. `# aspect:lang` and `--lang` choose the languages a run runs, above any switch: a language runs in a directory only when both allow it. | orion_port_language_switch, orion_port_switch_values |
| `fail(...)` in `prepare` | `fail(...)` in `configure` | | fail |
| `print(...)` in an extension | The same | aspect-gazelle wrote each line to standard output prefixed with `AspectConfigure-<id>: `; `aspect generate` writes it to standard error as it is, without the prefix. | |

### Examples

Each example is a fixture as aspect-gazelle's suite has it and as `aspect generate` runs it now.
Every rewritten extension also has a `MODULE.aspect` beside it.

#### A regex query (query-regex)

Before:

```python
aspect.gazelle_rule_kind("x_lib", {
    "From": "@deps-test//my:rules.bzl",
    "MergeableAttrs": ["srcs"],
    "ResolveAttrs": ["deps"],
})

def prepare(_):
    return aspect.PrepareResult(
        sources = [aspect.SourceExtensions(".x")],
        queries = {
            "imports": aspect.RegexQuery(
                filter = "*.x",
                expression = """import\\s+"(?P<import>[^"]+)\"""",
            ),
            "is_test": aspect.RegexQuery(
                filter = "*.x",
                expression = """testonly:\\s*(?P<test_flag>true|false)""",
            ),
        },
    )

def declare(ctx):
    for file in ctx.sources:
        ctx.targets.add(
            name = file.path[:file.path.rindex(".")] + "_lib",
            kind = "x_lib",
            attrs = {
                "srcs": [file.path],
                "testonly": file.query_results["is_test"][0].captures["test_flag"] == "true" if len(file.query_results["is_test"]) else None,
                "deps": [
                    aspect.Import(id = i.captures["import"], provider = "x", src = file.path)
                    for i in file.query_results["imports"]
                ],
            },
            symbols = [aspect.Symbol(
                id = "/".join([ctx.rel, file.path.removesuffix(".x")]) if ctx.rel else file.path.removesuffix(".x"),
                provider = "x",
            )],
        )

aspect.orion_extension(
    id = "re-test",
    prepare = prepare,
    declare = declare,
)
```

After, `imports.axl`:

```python
"""An `x_lib` per `.x` file, with `deps` from its `import "..."` lines and `testonly` from its `testonly:` line."""

load("@aspect//generate/api.axl", "generate")
load("@aspect//generate/resolve.axl", "resolution")

def _generate_rules(ctx: generate.GenerateRulesContext) -> None:
    for src in ctx.sources.x:
        is_test = src.extracted.is_test
        ctx.targets.add(
            "x_lib",
            src.path.removesuffix(".x") + "_lib",
            attrs = {
                "srcs": [src.path],
                "testonly": is_test[0].named["test_flag"] == "true" if is_test else None,
                "deps": [generate.Import("x", m.named["import"], src = src.path) for m in src.extracted.imports],
            },
            provides = [generate.Symbol("x", "/".join([ctx.rel, src.path.removesuffix(".x")]) if ctx.rel else src.path.removesuffix(".x"))],
        )

def _resolve(ctx: generate.RuleContext, rule: generate.Rule) -> None:
    resolution.resolve_rule(ctx, rule, unresolved = "critical", ambiguous = "critical", main_repo = True)

re_test = generate.language(
    name = "re_test",
    api = 0,
    kinds = [
        generate.kind(
            name = "x_lib",
            loaded_from = "@deps-test//my:rules.bzl",
            mergeable = ["srcs"],
            resolve = ["deps"],
        ),
    ],
    sources = {"x": generate.match.extensions(".x")},
    extract = {
        "imports": generate.extract.regex("import\\s+\"(?P<import>[^\"]+)\"", filter = "*.x"),
        "is_test": generate.extract.regex("testonly:\\s*(?P<test_flag>true|false)", filter = "*.x"),
    },
    generate_rules = _generate_rules,
    resolve = _resolve,
)
```

`MODULE.aspect`:

```python
use_generate_language("imports.axl", "re_test")
```

#### A directive, inherited data and a `multiple` import (imports-multiple)

A directory with a `collect_root` directive collects every widget below it.

Before:

```python
aspect.gazelle_rule_kind("widget_library", {"From": "@multiple-test//:rules.bzl"})
aspect.gazelle_rule_kind("collect_all", {
    "From": "@multiple-test//:rules.bzl",
    "ResolveAttrs": ["srcs", "extras"],
})

PROVIDER = "demo"
ANCHOR = "collect_root"

def prepare(ctx):
    if ctx.properties.is_local(ANCHOR):
        ctx.data[ANCHOR] = ctx.rel
    return aspect.PrepareResult(sources = [aspect.SourceExtensions(".widget")])

def declare(ctx):
    rootdir = ctx.data.get(ANCHOR)
    if rootdir == None:
        return
    if ctx.sources:
        ctx.targets.add(
            name = "widget",
            kind = "widget_library",
            symbols = [aspect.Symbol(id = path.join(rootdir, "widget"), provider = PROVIDER)],
        )
    if rootdir == ctx.rel:
        ctx.targets.add(
            name = "all-widgets",
            kind = "collect_all",
            attrs = {
                "srcs": [aspect.Import(id = path.join(ctx.rel, "widget"), provider = PROVIDER, multiple = True)],
                "extras": [aspect.Import(id = "no-such-symbol", provider = PROVIDER, multiple = True, optional = True)],
            },
        )

aspect.orion_extension(
    id = "multiple-import",
    properties = {ANCHOR: aspect.Property(type = "bool", default = False)},
    prepare = prepare,
    declare = declare,
)
```

After, `multiple.axl`:

```python
"""A `widget_library` where `.widget` files are, providing `widget` scoped to the nearest directory with a `collect_root` directive, and there a `collect_all` of every widget in its scope."""

load("@aspect//generate/api.axl", "generate")
load("@aspect//generate/paths.axl", "paths")
load("@aspect//generate/resolve.axl", "resolution")

_PROVIDER = "demo"
_ANCHOR = "collect_root"

def _configure(ctx: generate.ConfigureContext) -> None:
    """Records this directory as the scope anchor when its own BUILD file holds the anchor directive."""
    if [d for d in ctx.directives if d.key == _ANCHOR]:
        ctx.data[_ANCHOR] = ctx.rel

def _generate_rules(ctx: generate.GenerateRulesContext) -> None:
    rootdir = ctx.data.get(_ANCHOR)
    if rootdir == None:
        return
    if ctx.sources.widget:
        ctx.targets.add(
            "widget_library",
            "widget",
            attrs = {},
            provides = [generate.Symbol(_PROVIDER, paths.join(rootdir, "widget"))],
        )
    if rootdir == ctx.rel:
        ctx.targets.add(
            "collect_all",
            "all-widgets",
            attrs = {
                "srcs": [generate.Import(_PROVIDER, paths.join(ctx.rel, "widget"), multiple = True)],
                "extras": [generate.Import(_PROVIDER, "no-such-symbol", multiple = True, optional = True)],
            },
        )

def _resolve(ctx: generate.RuleContext, rule: generate.Rule) -> None:
    resolution.resolve_rule(ctx, rule, unresolved = "critical", ambiguous = "critical", main_repo = True)

multiple_import = generate.language(
    name = "multiple_import",
    api = 0,
    kinds = [
        generate.kind(name = "widget_library", loaded_from = "@multiple-test//:rules.bzl"),
        generate.kind(name = "collect_all", loaded_from = "@multiple-test//:rules.bzl", resolve = ["srcs", "extras"]),
    ],
    directives = {_ANCHOR: generate.directive.string(gazelle_prefix = True)},
    sources = {"widget": generate.match.extensions(".widget")},
    configure = _configure,
    generate_rules = _generate_rules,
    resolve = _resolve,
)
```

The directive is a string because `# gazelle:collect_root` carries no value, which
`generate.directive.bool` would refuse.

#### Rules of another language, removals and an ancestor import (jest-targets)

A `jest_test` per directory with spec files. A local `jest.config.js` gets a
`js_library`, a kind the JS language owns, and each test takes the nearest config
above it.

Before:

```python
JEST_CONFIG = "jest.config.js"
CONFIG_TARGET = "jest_config"
CONFIG_IMPORT = JEST_CONFIG[:JEST_CONFIG.rindex(".")]
SPEC_EXTENSIONS = [".test.ts", ".test.tsx", ".spec.ts", ".spec.tsx"]

aspect.gazelle_rule_kind("jest_test", {
    "From": "@aspect_rules_jest//jest:defs.bzl",
    "NonEmptyAttrs": ["data"],
    "ResolveAttrs": ["config", "data"],
})

def prepare(_):
    return aspect.PrepareResult(
        sources = [
            aspect.SourceExtensions(*SPEC_EXTENSIONS),
            aspect.SourceExtensions(JEST_CONFIG),
        ],
    )

def declare(ctx):
    config = None
    specs = []
    for file in ctx.sources:
        if file.path.endswith(JEST_CONFIG):
            if "/" not in file.path:
                config = file.path
        else:
            specs.append(file)
    if config:
        ctx.targets.add(name = CONFIG_TARGET, kind = "js_library", attrs = {"srcs": [config]})
    else:
        ctx.targets.remove(CONFIG_TARGET)
    if len(specs) == 0:
        ctx.targets.remove("jest_test")
        return
    ctx.targets.add(
        name = "jest_test",
        kind = "jest_test",
        attrs = {
            "node_modules": "//:node_modules",
            "config": aspect.Import(id = CONFIG_IMPORT, provider = "js", ancestor = True, optional = True),
            "data": [
                aspect.Import(
                    id = "/".join([ctx.rel, spec.path[:spec.path.rindex(".")]]) if ctx.rel else spec.path[:spec.path.rindex(".")],
                    provider = "js",
                    src = spec.path,
                )
                for spec in specs
            ],
        },
    )

aspect.orion_extension(id = "jest", prepare = prepare, declare = declare)
```

After, `jest.axl`:

```python
"""A `jest_test` per directory with spec files, its `data` the js rules compiling them and its `config` the nearest `jest.config.js`, which gets a `js_library`."""

load("@aspect//generate/api.axl", "generate")
load("@aspect//generate/paths.axl", "paths")
load("@aspect//generate/resolve.axl", "resolution")

JEST_CONFIG = "jest.config.js"
CONFIG_TARGET = "jest_config"
CONFIG_IMPORT = JEST_CONFIG.removesuffix(".js")
SPEC_EXTENSIONS = [".test.ts", ".test.tsx", ".spec.ts", ".spec.tsx"]

def _generate_rules(ctx: generate.GenerateRulesContext) -> None:
    """The config's `js_library` provides the config's extensionless path as a `js` import, as the js language indexes a `js_library`'s sources."""
    local = [s.path for s in ctx.sources.config if "/" not in s.path]
    if local:
        ctx.targets.add(
            "js_library",
            CONFIG_TARGET,
            attrs = {"srcs": [local[0]]},
            provides = [generate.Symbol("js", paths.join(ctx.rel, CONFIG_IMPORT))],
        )
    else:
        ctx.targets.remove(CONFIG_TARGET)
    specs = ctx.sources.specs
    if not specs:
        ctx.targets.remove("jest_test")
        return
    ctx.targets.add(
        "jest_test",
        "jest_test",
        attrs = {
            "node_modules": "//:node_modules",
            "config": generate.Import("js", CONFIG_IMPORT, ancestor = True, optional = True),
            "data": [
                generate.Import("js", paths.join(ctx.rel, spec.path[:spec.path.rindex(".")]), src = spec.path)
                for spec in specs
            ],
        },
    )

def _resolve(ctx: generate.RuleContext, rule: generate.Rule) -> None:
    resolution.resolve_rule(ctx, rule, unresolved = "critical", ambiguous = "critical", main_repo = True)

jest = generate.language(
    name = "jest",
    api = 0,
    kinds = [
        generate.kind(
            name = "jest_test",
            loaded_from = "@aspect_rules_jest//jest:defs.bzl",
            non_empty = ["data"],
            resolve = ["config", "data"],
        ),
    ],
    sources = {
        "specs": generate.match.extensions(*SPEC_EXTENSIONS),
        "config": generate.match.files(JEST_CONFIG),
    },
    generate_rules = _generate_rules,
    resolve = _resolve,
)
```

The `data` imports resolve to the JS language's `ts_project` rules through the JS
language's `find` callback, which the default chain consults; the extension needs
no JS-specific code for that.

### No direct equivalent

| aspect-gazelle | What to do instead |
| --- | --- |
| `aspect.TomlQuery` | No TOML document extractor yet. |
| An `aspect.AstQuery` over a language `aspect generate` has no grammar for, such as Ruby | No equivalent: the grammar registry is fixed per API version. The registry is listed in the API specification, "Grammars". |
| jq and yq expressions | Compute them in AXL over `generate.extract.jsonc` or `generate.extract.yaml_document`. |
| A JSON or YAML file that does not parse | A YAML file failed the whole run: aspect-gazelle exited 1 with `Plugin source query error: Querying source file "<path>": go-yaml load error ...` and wrote nothing. A JSON file was logged (`ignoring unparseable JSON file`), its queries returned nothing, and the directory was still generated. `generate.extract.jsonc` and `yaml_document` give `.value` None and the reason in `.error`, which is empty for a file that parses, and the run goes on; the extension decides what the directory gets. To keep the old YAML failure, `fail()` when `.error` is set: `if doc and doc.error: fail("%s: %s" % (src.path, doc.error))`, with `doc = src.extracted.<name>`. |
| A quantified AST capture, `(string)+ @x` | aspect-gazelle's `captures["x"]` was the first node; `generate.extract.ast` gives every node the match captured, so read `m.captures["x"][0].text` for the old value. |
| Sources chosen per directory in `prepare` | Source groups are static: claim every candidate and filter in `generate_rules` with `generate.glob.matches` (see Mapping). Listing the wider set costs little, as nothing is read until a callback reads `.extracted`; a group that claims every file of a large tree makes each directory's lists longer. |
| A regex `content_filter` | `prefilter` is plain text. Drop it when the extraction's own pattern implies it, or gate on an extra `generate.extract.regex` (see Mapping); either way the extraction reads every file its `filter` passes, which a regex prefilter could skip. |
| Picking the AST grammar from the file extension | One `generate.extract.ast` per grammar with a `filter`. |
| An extension file that does not parse, skipped with a log line | Fix the file: the run fails. |
| The deprecated aliases `register_rule_kind` and `register_configure_extension` | `generate.kind` and `generate.language`. |
| `dir(ctx)` of the old contexts | The AXL contexts are documented in the API specification, "Callbacks". |

## Part 2: repositories

### Steps for a Gazelle repository

Starting from a clean tree where the repository's own Gazelle check passes:

1. **Declare the languages** your Gazelle binary runs in the root
   `MODULE.aspect` (see [Declare the languages](#declare-the-languages)), or let
   step 2 do it: `aspect setup generate` adds each language built into the Aspect
   CLI (visibility, proto, Go, C++, Python, JS, Kotlin, buf and bzl, the folders
   of `orion/extensions/` in the Aspect CLI repository) that the rule runs and no
   module declares, as an `axl_archive_dep` on GitHub's source archive of the
   running CLI's release. For `gazelle_binary(languages = DEFAULT_LANGUAGES)` of
   bazel-gazelle 0.46.0 or later it adds visibility, proto and Go, each like this:

   ```python
   axl_archive_dep(
       name = "generate_go",
       urls = ["https://github.com/aspect-build/aspect-cli/archive/refs/tags/v<version>.tar.gz"],
       integrity = "sha512-...",
       strip_prefix = "aspect-cli-<version>/orion/extensions/go",
       auto_use_generate_languages = True,
       dev = True,
   )
   ```

   A development build of the CLI has no release to take them from, so setup
   stops and prints the lines that declare them from a checkout of the Aspect CLI
   repository at `<aspect-cli>` instead; add them yourself:

   ```python
   axl_local_dep(name = "generate_visibility", path = "<aspect-cli>/orion/extensions/visibility", auto_use_generate_languages = True)
   axl_local_dep(name = "generate_proto", path = "<aspect-cli>/orion/extensions/proto", auto_use_generate_languages = True)
   axl_local_dep(name = "generate_go", path = "<aspect-cli>/orion/extensions/go", auto_use_generate_languages = True)
   ```

2. **Move the Gazelle target's arguments** to directives, once:

   ```sh
   aspect setup generate //:gazelle
   ```

   Name the target your CI runs. It reads the rule (`gazelle`, `gazelle_test`,
   `aspect_gazelle`, or the `aspect_gazelle_runner` it creates) and writes the
   `# aspect:` directives that replace what the rule passes Gazelle (see
   [Gazelle rule arguments](#gazelle-rule-arguments))
   into the root BUILD file the rule reads, and a `generate_language_order` call
   that runs the languages in the rule's order into the root `MODULE.aspect`,
   setting `auto_use_generate_languages = True` on a dependency of step 1 that
   lacks it and declares a language the rule runs, and adding a built-in
   language the rule runs that no module declares (see step 1); it prints a
   line for each dependency it adds. It
   lists the directives it added (none when the root BUILD file has them all),
   then prints the `aspect generate` command to use, such as
   `aspect generate --fix` for a rule whose `command` is `fix`. A language a
   module declares from a file an `aspect_gazelle` rule's `extensions` lists
   (or another rule's `ORION_EXTENSIONS` in its `env`: paths, or
   `$(rootpath <label>)` and the like
   in the prebuilt module's `aspect_gazelle_runner`, which alone expands its `env`),
   rewritten in place, counts as one the rule
   runs, where the rule lists aspect-gazelle's `orion` language or else after its
   other languages, as aspect-gazelle runs it. It writes nothing and exits 1 when a
   language the rule runs is not declared and it cannot add it (the CLI is a
   development build, the download fails, or the release has no folder of the
   language: it prints the `axl_local_dep` lines to add), when an argument has
   no equivalent,
   or when no module declares a language from one of those files: rewrite each
   at its own path (a port at another path does not count) and declare it with
   `use_generate_language`, or remove it from the rule's `extensions` or
   `ORION_EXTENSIONS`. An attribute it reads that is not written out
   literally, such as a list constant loaded from a `.bzl` file of the
   repository, is one with no equivalent: write its value out in the rule.

3. **Check**: run the printed command with `--mode=diff` (see [Verify](#verify)).
   Bzlmod and the Go repositories come from `MODULE.bazel` with no further step
   (see [What `aspect generate` derives](#what-aspect-generate-derives)).

4. **Commit** `MODULE.aspect` and the root BUILD file, and replace the Gazelle
   check in CI with the printed command plus `--mode=diff`.

### Declare the languages

A repository runs the languages of its root `MODULE.aspect` and of each AXL module
dependency it declares with `auto_use_generate_languages = True`:

```python
# MODULE.aspect at the repository root
axl_local_dep(name = "generate_js", path = "third_party/generate/js", auto_use_generate_languages = True)
use_generate_language("tools/generate/jest.axl", "jest")

generate_language_order([
    "js",
    "jest",
])
```

- Your own extensions: one `use_generate_language` line per file, in the root
  `MODULE.aspect`. A module of their own works too, declared with `axl_local_dep`
  and `auto_use_generate_languages = True`.
- A language that lives in another module (Go, proto, Python, JS and the rest, which
  are AXL modules under `orion/extensions/` of the Aspect CLI repository until they
  move to their rulesets): an AXL module dependency with
  `auto_use_generate_languages = True`, whose own `MODULE.aspect` declares its
  languages. Without the flag its languages do not run, and a
  `generate_language_order` or `--lang` that names one fails, saying to set it.
  `aspect setup generate` sets it itself on the dependency that declares a
  language your Gazelle target runs, and says so; it adds a built-in language
  your target runs that no module declares, as step 1 of
  [the steps](#steps-for-a-gazelle-repository) says. It stops instead, and writes
  nothing, when two dependencies without the flag declare that language, when
  the flag would add a language another module in use declares too, when the
  dependency's `axl_local_dep` or `axl_archive_dep` is not a top-level call with
  its `name` written out (a macro or a loop makes it) or takes arguments not
  passed by keyword, and when the call sets the flag to `False` or to a value
  that is not written out: setup does not overturn an explicit `False`.
  The flag takes all of a module's languages; `--lang` and `# aspect:lang` choose
  what a run runs. Both `axl_local_dep` and `axl_archive_dep`, the latter on a
  folder nested in an archive as setup adds it, are exercised by the CLI's tests
  for generate languages.
- The run order matters, as in Gazelle: new rules land in a BUILD file in run
  order, and a language sees only the rules of those before it. Run them in your
  Gazelle binary's order: proto before Go, C++, JS and Python. buf writes
  `buf_lint_test` rules only for the `proto_library` rules of languages before it:
  rules_buf's own binary runs it after proto, and aspect-gazelle's runner in its
  `ENABLE_LANGUAGES` order, where buf before proto writes none. aspect-gazelle runs
  its orion extensions where its languages list `orion`, or else after every other
  language, so a new rule of an extension lands among the other languages' new
  rules at that place.
- `generate_language_order([...])` in the root `MODULE.aspect` is the run order, and
  the one place to read it. It names every language that runs, yours and those of
  the dependencies with `auto_use_generate_languages = True`, exactly once; a
  missing, unknown or repeated name fails the run, naming each, and only the root
  `MODULE.aspect` may call it. `aspect setup
  generate` writes it in your Gazelle target's order, so keep it, and add each new
  language to it.
- Without it, languages run in declaration order: the root `MODULE.aspect` from top
  to bottom, each `use_generate_language` line where it stands and the languages of
  each module dependency with `auto_use_generate_languages = True`, in that module's
  order, where the dependency is declared.
  So extensions declared after the languages run after them, as aspect-gazelle ran
  them.
- `aspect generate --mode=languages` prints the run order, with the module and file
  that declare each language, and whether it comes from `generate_language_order` or
  from declaration order.
- `--lang` restricts a run to named languages and fails on a name no module
  declares; the languages it names run in the run order.
- A language whose Gazelle binary you do not run still affects files it never
  generates rules for: Gazelle's load fixer adds the `load` of any of its kinds a
  BUILD file uses unloaded. Declare only the languages your binary has.

### What `aspect generate` derives

What a Bazel build hands Gazelle through `bazel run //:gazelle`, `aspect generate`
reads from the files that produce it:

- **Bzlmod** (Gazelle's `-bzlmod`): on when the repository root has a
  `MODULE.bazel`, as with Bazel 8's defaults. Languages read it as `ctx.bzlmod`.
- **The Go repositories** (Gazelle's `-repo_config`): under Bzlmod, the
  configuration bazel-gazelle's `go_deps` extension writes, rebuilt from the
  `go_deps` declarations of `MODULE.bazel` and the files it `include()`s: every
  module the `go.mod` of `go_deps.from_file(go_mod = ...)` or the modules of
  `go_deps.from_file(go_work = ...)` require, every `go_deps.module(...)`, named
  as `go_deps` names them, with the `go_naming_convention` of a
  `go_deps.gazelle_override`. The Go modules rules_go, bazel-gazelle and
  grpc-gateway provide as Bazel modules are named by the root module's
  `bazel_dep` on them. Without a `MODULE.bazel`, the WORKSPACE file, with its
  `# gazelle:repository` and `# gazelle:repository_macro` directives.

`update-repos` stays out of scope: `go_deps` in `MODULE.bazel` remains how external
Go modules are declared.

### Gazelle rule arguments

`aspect generate` reads directives, never a `gazelle` rule's attributes. `aspect
setup generate` writes the directive for each argument; to migrate by hand, use
the same table. Values join the way Gazelle joins them (`build_tags` with commas;
repeated `-go_proto_compiler` into one comma-separated `go_proto_compilers`).

| In the `gazelle` rule | Root directive or `aspect generate` flag |
| --- | --- |
| `prefix = "x"`, `-go_prefix x` | `# aspect:go_prefix x` |
| `external = "x"`, `-external x` | `# aspect:external x` |
| `build_tags = [...]`, `-build_tags a,b` | `# aspect:build_tags a,b` |
| `-proto`, `-proto_group`, `-proto_import_prefix` | `# aspect:proto`, `# aspect:proto_group`, `# aspect:proto_import_prefix` |
| `-go_naming_convention`, `-go_naming_convention_external` | the directives of the same names |
| `-go_proto_compiler`, `-go_grpc_compiler` | `# aspect:go_proto_compilers`, `# aspect:go_grpc_compilers` |
| `-go_repository_mode`, `-go_repository_module_mode` | `# aspect:go_repository_mode true`, `# aspect:go_repository_module_mode true` |
| `-exclude x`, `-build_file_name a,b`, `-lang a,b` | `# aspect:exclude x`, `# aspect:build_file_name a,b`, `# aspect:lang a,b` |
| `command = "fix"`, `-fix` | `--fix` |
| `-index=false`, `-index`, `-r=false`, `-strict` | `--index=none`, `--index=all`, `--recursive=false`, `--strict` |
| `-r` beside directories | `--recursive=true` (the default, `auto`, recurses only when no directories are given) |
| aspect-gazelle's `-gitignore=false` | `--gitignore=false` (see [Ignored files](#ignored-files)) |
| `-mode`, `-bzlmod`, `-cpuprofile`, `-memprofile` | nothing: the mode is a flag of each run, Bzlmod is derived |
| aspect-gazelle's `-progress`, `-cache` | nothing in a rule that runs aspect-gazelle's runner: the runner reads them, and neither changes what it generates |
| `-repo_root`, `-repo_config`, `-known_import`, `-patch`, `-print0`, `-remove_noop_keep_comments`, `-version`, `-experimental_read_build_files_dir`, `-experimental_write_build_files_dir`, `env` other than `ENABLE_LANGUAGES` and `ORION_EXTENSIONS`, an `aspect_gazelle` rule's `repo_config` other than `@bazel_gazelle_go_repository_config//:WORKSPACE` (the configuration `aspect generate` derives under Bzlmod) | no equivalent |

A flag given twice keeps its last value, as in Gazelle, except `-exclude` and
`-build_tags`, whose values add up; that holds for the flags that stay on the
command line too, so `-index=false -index=lazy` leaves `--index` at its
default. A flag with no equivalent set to Gazelle's default, such as `-print0=false`,
`-version=false` or `-patch=`, does nothing in Gazelle, and setup leaves it out;
`-h`, `-help` and `-known_import` have no default. `-repo_config=` is no default
after a repository configuration the runner passes ahead of the rule's arguments
(an aspect-gazelle rule's `repo_config`, or under Bzlmod the one bazel-gazelle's
runner passes, though aspect-gazelle's prebuilt runner does not): it sets that back
to the WORKSPACE file, and setup stops. `-proto=default` becomes no directive: unlike a `proto` directive, the flag leaves the mode to be inferred in each directory, as
no flag does. An empty value is a value: `-go_prefix=` becomes
`# aspect:go_prefix`, so no prefix is read from `go.mod`.

In Gazelle a root directive replaces the value a flag gives its key, so
`aspect setup generate` leaves out the rule's value of a key the root BUILD file
sets already, with `# gazelle:` or `# aspect:` (or in a `directive_file` it
names), and prints a note naming the key, the root's value and the rule's. That
holds for every key in the table but `exclude` and `build_tags`, whose root
directives add to the flag's values, so setup writes them as well. A root
directive Gazelle does not accept, such as `# gazelle:proto nonesuch`, does not
count, nor does one in a BUILD file below the root. A `# aspect:` directive
counts too, as does a line of a `directive_file` a `# aspect:` line names,
though Gazelle never read either, so the target ran with the rule's
value: the note says so, and to set the directive to the rule's value to keep
that. A root `# gazelle:prefix` does not replace `-go_prefix`: Gazelle still
reads the flag's prefix for which repositories hold packages of the main module,
so setup writes `# aspect:go_prefix` beside it. Nor does a `# gazelle:` line of a
key `aspect generate` reads only as `# aspect:`, such as `# gazelle:go_prefix`,
which neither tool reads.

`aspect setup generate` also stops, and writes nothing, where it cannot read the
rule exactly as Bazel and the generator do:

- an attribute it reads (`languages`, `extensions`, `env`, `gazelle`, `command`,
  `args`, `extra_args`, `prefix`, `external`, `build_tags`, `repo_config`) not
  written out literally, such as a constant or `**kwargs`. bazel-gazelle's
  `DEFAULT_LANGUAGES` in a `gazelle_binary`'s `languages`, and aspect-gazelle's in
  an `aspect_gazelle` rule's, loaded from the `def.bzl` that defines it, are read;
- a rule that runs a generator's default languages, unless the root
  `MODULE.bazel` takes a release whose defaults setup knows. Setup reads them as
  the latest release's, and they changed: an `aspect_gazelle` rule with no
  `languages`, empty ones, or ones naming `DEFAULT_LANGUAGES` needs
  `aspect_gazelle_prebuilt` 0.0.9 or later (before it, no or empty `languages`
  ran the runner's own defaults, Go among them, and 0.0.8's `DEFAULT_LANGUAGES`
  were visibility, proto and Go); bazel-gazelle's own binary (a `gazelle` rule with no `gazelle`
  attribute) or a `gazelle_binary` naming bazel-gazelle's `DEFAULT_LANGUAGES`
  needs `gazelle` 0.46.0 or later (earlier releases ran proto and Go, without
  visibility). The `bazel_dep` version counts, since Bazel can only raise it; a
  `single_version_override` version replaces it, and a `git_override`,
  `local_path_override` or `archive_override`, a missing `bazel_dep`, one on
  another module (the macro loaded from the source `aspect_gazelle_runner`, say)
  or a WORKSPACE setup stops setup. List the languages your release runs in the
  rule instead: in the `aspect_gazelle` rule's `languages`, in the
  `gazelle_binary`'s `languages` in place of `DEFAULT_LANGUAGES`, or in a
  `gazelle_binary` the rule names;
- an argument with a `$(...)` that Bazel expands, such as `$(location ...)`;
- an `args` element of an `aspect_gazelle_runner` loaded from
  `@aspect_gazelle_prebuilt//:rules.bzl` that is empty or holds a space, a tab,
  a quote, a backslash or a `$`: Bazel splits that rule's `args` into words at
  spaces and tabs, reading quotes and backslashes as a shell does. Pass them
  in `extra_args`, which it passes as written, as bazel-gazelle's `gazelle`
  passes its `args`;
- aspect-gazelle's runner options, `-progress` and `-cache`, in a rule that runs
  another binary, which does not read them, or one setup cannot tell; and in a
  rule that runs aspect-gazelle's runner, a second of either, or `-progress`
  with a value, which the runner passes on to Gazelle, or a `-cache` value
  other than `disk` or `watchman`, on which the runner fails. The runner reads
  the first `-mode` of the arguments too when the rule passes it none, so a
  `-mode` among them stops setup in a `gazelle` that names the runner binary
  and whose `mode` is not written out literally, and in a `gazelle` of a binary
  setup cannot tell whose arguments the runner and Gazelle would read otherwise,
  such as a `-mode` after a directory. Pass the mode in the rule's `mode`,
  written out, instead;
- a flag value Gazelle fails on, such as `-r=auto`, `-strict=yes` or `-index=1`:
  a boolean flag takes the spellings of Go's `strconv.ParseBool` (`true`, `True`,
  `TRUE`, `t`, `T`, `1` and their `false` counterparts), and `-index` only `true`,
  `false`, `all`, `lazy` and `none`;
- a value no directive line holds as the rule gives it: one with space around
  it, such as `prefix = "example.com/m "`, or a line break in it, since a
  directive's value is the rest of its line, trimmed;
- a `-build_file_name` under which the rule reads another root BUILD file than
  `aspect generate`, which reads the first of a root `BUILD.bazel` and `BUILD`,
  or creates `BUILD.bazel`. Gazelle reads the first of the names the flag lists
  that the root holds, or creates the first name, and setup writes the
  directives there; `-build_file_name=BUILD` with a root `BUILD.bazel` only, or
  `-build_file_name=BUILD.in` with a root `BUILD.in`, stops. Keep one root BUILD
  file, `BUILD.bazel` or `BUILD`, and list its name first in the flag;
- a root file that only the file system takes for that root BUILD file, such
  as a `build.bazel` that macOS opens as `BUILD.bazel`: Gazelle and `aspect
  generate` match BUILD file names exactly, so neither reads it. Rename it;
- a root BUILD file setup would create that Bazel reads in place of the one it
  reads now, which would leave the root package without its targets: Bazel
  reads a root `BUILD.bazel`, else `BUILD`, as the file system opens them, so a
  root `BUILD` with `-build_file_name=BUILD.bazel`, or a `build` file that macOS
  opens as `BUILD`, stops. Rename it to `BUILD.bazel`;
- `ENABLE_LANGUAGES`, `ORION_EXTENSIONS` or `ORION_EXTENSIONS_DIR` in the `env` of
  a rule whose `gazelle` is a `gazelle_binary` (loaded from any file of
  bazel-gazelle) or bazel-gazelle's own binary, which runs the languages it is
  built with and ignores them;
- no `ENABLE_LANGUAGES` in the `env` of a rule that runs aspect-gazelle's
  runner, or an empty one, on which the runner runs the defaults of its
  version: an `aspect_gazelle_runner`, or a `gazelle` whose `gazelle` is the
  runner binary, `@aspect_gazelle_runner//bin/gazelle` or
  `@aspect_gazelle_runner//:gazelle_prebuilt_bin` (the prebuilt module's
  `:gazelle_prebuilt_bin` is an `aspect_gazelle_runner`, not the binary).
  Setup reads such a `gazelle` as an aspect-gazelle rule: its
  `ENABLE_LANGUAGES` and `ORION_EXTENSIONS`, and the runner's options, though
  bazel-gazelle's `gazelle` passes its `env` without expanding `$(...)`. Of
  another binary it cannot tell, setup reads `ENABLE_LANGUAGES` as the
  runner does, and stops without it;
- a `gazelle_binary` language other than bazel-gazelle's `language/go`,
  `language/proto` and `language/bazel/visibility` (or `language/defaults`),
  `@gazelle_cc//language/cc`, `@bazel_skylib_gazelle_plugin//bzl` and
  `@rules_python_gazelle_plugin//python`;
- an extension file of another repository (`@repo//...`), or an extension label
  of a rule other than an `alias` or a one-source `filegroup`;
- an `ORION_EXTENSIONS` entry aspect-gazelle's runner reads as no file: an empty
  one, one with spaces around it, or a `$(...)` that the rule passes unexpanded
  (all but the prebuilt module's `aspect_gazelle_runner` do). In that rule, an
  entry with a `$(...)` must be all one `$(rootpath <label>)`,
  `$(execpath <label>)` or `$(location <label>)`;
- `extensions` of an `aspect_gazelle` loaded from
  `@aspect_gazelle_runner//:def.bzl`, which never loads them: aspect-gazelle's
  source runner module passes them on as unexpanded `$(rootpath ...)` text, a
  limitation its prebuilt module does not have. Remove `extensions`, or load
  `aspect_gazelle` from `@aspect_gazelle_prebuilt//:def.bzl`;
- `ORION_EXTENSIONS_DIR` in a rule's `env`, which runs every `.axl` file of a
  directory: list the files in `extensions` or `ORION_EXTENSIONS` instead;
- a target that is not bazel-gazelle's `gazelle` or `gazelle_test`, or
  aspect-gazelle's `aspect_gazelle` or `aspect_gazelle_runner`.

Write each attribute out, list each extension file itself, and port a file of
another repository into this one.

Every stop before setup writes a file, these and a file it cannot read, parse or
open for writing among them, ends with "Nothing was written", as does a failure
while writing the first file when setup created it. Any other failure while
writing, such as a full disk, says instead which files were already written
and, when the file it failed on existed, that it may be cut short.

### Ignored files

`aspect generate` leaves out the files and directories that `.gitignore` files
match and git does not track, as git itself ignores files. **This differs from
Gazelle**, which reads them, and from aspect-gazelle, which leaves out tracked files
a `.gitignore` matches too. A file git tracks is always read, and so is each
directory on the way to it; the other files of a directory a `.gitignore` matches
stay left out. Each directory's `.gitignore` adds to the patterns of the directories
above it, from the workspace root down: a `.gitignore` above the workspace root (in
a repository whose workspace is a subdirectory) is not read, nor are
`.git/info/exclude` and git's global excludes file. Which files git tracks comes
from `git ls-files --recurse-submodules`, so a file an initialised submodule tracks
counts as tracked too; outside a git work tree, or when git is not installed or
fails, everything a `.gitignore` matches is left out. On a case-insensitive file
system, a tracked path whose case differs from the file's on disk does not count. `git check-ignore <path>`
names an ignored path as `aspect generate` sees it, tracked files counting as not
ignored, except that it also reads `.git/info/exclude`, the global excludes file and
the `.gitignore` files above the workspace root. With `--watch`, a `git add -f` or
`git rm --cached` of an ignored file, in the repository or a submodule, takes effect
at the next cycle or rescan, as the file watcher does not watch `.git`. To generate for ignored files too, as Gazelle
does, pass `--gitignore=false` on every run (CI included). `aspect setup generate` prints a note saying so for a Gazelle target,
and keeps the `-gitignore=false` of a target that runs aspect-gazelle's runner as `--gitignore=false`.

`.bazelignore` and the `ignore_directories` of `REPO.bazel` always leave out what
they name, with or without `--gitignore`, as in Gazelle.

### Formatting

`aspect generate` formats BUILD files with the latest buildifier release it knows
(`buildifier_v10_2_0`), while Gazelle formats with the buildtools version it was
built with, so a file Gazelle left alone can change layout on the first run. To keep
Gazelle's formatting, pin the profile in the root BUILD file:

```python
# aspect:format_profile buildtools_2eb4fccefb52
```

The builtin profiles are `buildifier_v10_2_0` (the default),
`buildtools_2eb4fccefb52` (the buildtools Gazelle v2 vendors) and
`buildtools_eaa4d125b423` (the one aspect-gazelle vendors); the directive is read
from the root BUILD file only, and an unknown name fails the run with the list.
Another buildtools version, such as an older Gazelle's, formats like whichever of
these is closest; run `aspect generate` (fix mode) once and commit the layout
changes on their own.

### Directives

- `# aspect:` is the canonical prefix; every directive is read under it.
- `# gazelle:` is read only for directives a reference generator defines (Gazelle,
  its languages, rules_python, bazel-skylib, gazelle_cc, aspect-gazelle), with their
  names and meanings, so a Gazelle repository runs unchanged.
- A directive only `aspect generate` defines is refused under `# gazelle:` with an error that
  points at `# aspect:`.
- An extension's own directives are read under `# aspect:` alone unless declared with
  `gazelle_prefix = True`. Rewritten aspect-gazelle extensions set it, so existing
  `# gazelle:<property>` lines keep working; once Gazelle no longer runs on the
  repository, the lines can move to `# aspect:` and the flag can go.
- `# gazelle:lang js,orion` names the extension languages instead of `orion`. A
  `# gazelle:resolve x orion ...` keeps working: `orion` as the resolving language
  matches every extension language's imports.
- `aspect generate` never writes `# gazelle:`.

### Flags

| Gazelle / aspect-gazelle | `aspect generate` |
| --- | --- |
| `update` (default) | the default |
| `fix` | `--fix`, which also drops a `# keep` on a value the run generates anyway, as Gazelle v2's `fix` does; aspect-gazelle's runner keeps it |
| `-mode=fix\|print\|diff` | `--mode=fix\|print\|diff` |
| `-r=false` | `--recursive=false` (`auto`, the default, recurses only when no directories are given) |
| `-index=true\|false`; v2 `-index=lazy` | `--index=all\|none\|lazy` (default `lazy`) |
| `-lang=a,b` | `--lang=a --lang=b` |
| `-strict` | `--strict` |
| Gazelle reads `.gitignore`d files; aspect-gazelle's `-gitignore=true\|false` (default `true`) | `--gitignore=true\|false` (default `true`; see [Ignored files](#ignored-files)) |
| positional directories | positional directories |
| language and walk flags such as `-go_prefix`, `-exclude`, `-build_file_name` | root directives (see [Gazelle rule arguments](#gazelle-rule-arguments)) |
| `-bzlmod`, `-repo_config` | derived from `MODULE.bazel` (see [What `aspect generate` derives](#what-aspect-generate-derives)) |
| `-repo_root`, `-known_import`, `-patch`, `-print0` | no flag; run from the repository (**untested** beyond that) |

### What stays and what goes

- `go_deps` in `MODULE.bazel` stays the way external Go modules are declared.
- There is no `update-repos`, and no GOPATH mode. A repository without a
  `MODULE.bazel` reads its Go repositories from its WORKSPACE file.
- `gazelle` and `aspect_gazelle` targets in BUILD files are no longer needed to
  generate BUILD files once `aspect generate` replaces them.

### Verify

1. Start from a clean tree where the current generator reports no change (for
   example `bazel run //:gazelle.check`, or `bazel run //:gazelle -- -mode=diff`).
2. Run `aspect generate --mode=diff`.
   - Exit code 0 and no output: `aspect generate` generates the BUILD files the repository has.
   - Exit code 1 and a unified diff on stdout: `aspect generate` would change those files.
3. Read the diff before changing anything:
   - **Formatting only** (blank lines, list layout, sorting of load symbols):
     `aspect generate` formats with the latest buildifier release, which may
     differ from the buildtools version your Gazelle binary vendors. Pin a profile
     (see [Formatting](#formatting)), or run `aspect generate` (fix mode) and
     commit the result as its own change.
   - **Load statements reordered across many files**: your Gazelle is older than
     the Gazelle v2 that `aspect generate` matches, which sorts them. Run `aspect generate`
     (fix mode) and commit the result as its own change.
   - **A `load` added for a kind no rule of yours generates** (such as
     `cc_library`): a declared language your Gazelle binary does not have; remove
     its declaration.
   - **Files that `.gitignore` matches left out of rules** (a Gazelle repository
     whose untracked files, such as generated ones, are ignored): pass `--gitignore=false`
     (see [Ignored files](#ignored-files)).
   - **Missing rules of a language**: the language is not declared (see Declare the
     languages), or there is no generate language for it yet (Java, for example).
   - **Directives that stopped applying**: a directive only `aspect generate` defines, under
     `# gazelle:`, or a `# gazelle:lang` naming `orion` (see Directives).
   - **Other rule changes**: check your extensions against the mapping in Part 1,
     especially resolution (`unresolved`, `ambiguous`, `main_repo`). If the change
     is not explained there, report it at
     https://github.com/aspect-build/aspect-cli/issues with the diff and a minimal
     reproduction.
4. Once the diff is empty, replace the Gazelle check in CI with the command
   `aspect setup generate` printed plus `--mode=diff`, which exits 1 when a BUILD
   file is out of date.
