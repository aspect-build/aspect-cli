# Agent skill: migrating to `aspect generate`

Everything below the line is written **for a coding agent**, not about one. It is
the procedure of the guide "Migrating from aspect-gazelle to `aspect generate`" in
a form an agent can follow without judgement calls, and it says when to stop and
hand the work back to a person.

It tracks the generate language API **version 0**, which may still change until
version 1 is frozen.

## Setting it up

Pick one:

- **Paste it.** Copy everything below the line into your `AGENTS.md`, `CLAUDE.md` or
  equivalent. Re-copy it when this page changes.
- **Save it as a skill file**, for harnesses that load skills on demand. Save the text
  below the line as `.claude/skills/aspect-generate-migrate/SKILL.md` (Claude Code
  and the Agent SDK) or under `.agents/skills/`, with this frontmatter first:

  ```markdown
  ---
  name: aspect-generate-migrate
  description: >
    Migrate a repository's BUILD file generation from Gazelle or aspect-gazelle
    to `aspect generate`, rewriting aspect-gazelle Starlark orion extensions
    (`aspect.orion_extension`) to generate languages in AXL
    (`generate.language`). Trigger when the
    user asks to move off Gazelle or aspect-gazelle, or to port an orion
    extension.
  ---
  ```

---

## Migrating to `aspect generate`

You are moving a repository's BUILD file generation to `aspect generate`, which runs
the generate languages its `MODULE.aspect` files declare. Work in small,
reviewable commits. Never edit a generated BUILD file by hand to make a check pass.

### Preconditions

Check each one. If any fails, stop and report which.

1. `git status --porcelain` prints nothing.
2. `aspect generate --help` exits 0 and lists `--mode`.
3. The current generator reports no change on the current tree, so any difference
   later comes from the migration. Use the repository's own check, for example
   `bazel run //:gazelle.check` or `bazel run //:gazelle -- -mode=diff`; it exits 0.
4. You know which extensions exist: run
   `git grep -l -e 'aspect.orion_extension' -e 'aspect.gazelle_rule_kind' -e 'aspect.register_configure_extension'`
   and record the files.

### Steps

1. **Record the baseline.** Run `aspect generate --mode=diff > /tmp/before.diff; echo $?`
   before changing anything. Keep the output; it tells formatting differences from
   your own changes later.

2. **Rewrite each extension file** in place, keeping its path, with the table below.
   `aspect setup generate` (step 4) exits 1 for an extension file the generator
   runs that no module declares, so a port written to another path fails it.
   For each file:
   1. Replace `aspect.orion_extension(id = "<id>", ...)` with an exported
      `<name> = generate.language(name = "<name>", api = 0, ...)`, where `<name>` is
      `<id>` with every `-` turned into `_` and that matches `[a-z][a-z0-9_]*`.
   2. Add `load("@aspect//generate/api.axl", "generate")` at the top, plus
      `load("@aspect//generate/resolve.axl", "resolution")` and `load("@aspect//generate/paths.axl",
      "paths")` when used.
   3. Move every `aspect.gazelle_rule_kind` into `kinds = [...]`. Give a kind
      declared without `NonEmptyAttrs` `non_empty = []`.
   4. Turn the `prepare` result into static `sources` and `extract`. Move its
      `ctx.data` writes and `ctx.properties.is_local` checks into a `configure`
      callback. Move every other per-directory choice into `generate_rules`: where
      `prepare` built globs from `ctx.rel` or a directive, declare one group that
      claims every candidate and keep the files `generate.glob.matches` accepts.
   5. Rename `declare` to a `generate_rules` callback; fold `analyze` into it.
   6. If the extension emits any `aspect.Import`, add a `resolve` callback whose body
      is exactly
      `resolution.resolve_rule(ctx, rule, unresolved = "critical", ambiguous = "critical", main_repo = True, order = "sorted")`.
   7. Add `index_with_generate_rules = True` to `generate.language(...)`:
      aspect-gazelle indexed the packages a run does not update by running `declare`
      there, and so does this.
   8. Give the file a one-line module docstring that says what it generates.

3. **Declare the other languages.** `aspect setup generate` in step 4 adds each
   language built into the Aspect CLI that the old generator runs (`-lang`,
   `languages = [...]`, or the gazelle binary's languages) and no module declares:
   an `axl_archive_dep` named `generate_<folder>` on GitHub's source archive of the
   running CLI's release, with `auto_use_generate_languages = True`, and it prints a
   line for each. Add a dependency yourself only for a language no built-in folder
   provides, or when step 4 says it cannot add one: a development build of the CLI
   has no release, the download failed, or the release has no folder of the
   language. It then prints an `axl_local_dep` line per language, on a checkout of
   the Aspect CLI repository at `<aspect-cli>`: add those, with the checkout's path,
   in the order the old generator ran them (proto before the languages that read
   it). A dependency needs `auto_use_generate_languages = True` (without it the
   module's languages do not run; step 4 sets it on a dependency that lacks it and
   declares a language the generator runs, and prints a line for each). If no
   module provides a language the repository needs, stop (see Stop conditions).

4. **Declare the extensions.** In the root `MODULE.aspect`, after the dependencies
   of step 3, add one line per rewritten file:
   `use_generate_language("<path from the repository root>", "<exported name>", ...)`,
   naming every language the file exports. Do not declare a file that is only
   loaded by others. aspect-gazelle ran its orion extensions where the generator
   lists its `orion` language, or else after its other languages, and among
   themselves in the order `ORION_EXTENSIONS` lists them, then those of
   `ORION_EXTENSIONS_DIR` by file name. The run order decides where new rules land
   in a BUILD file, so they go there, in that order.

   Then run `aspect setup generate <the generator target CI runs>`. It writes the
   `# aspect:` directives that replace the rule's arguments into the root BUILD
   file the rule reads under its `-build_file_name`, listing those it added, and
   a `generate_language_order([...])` call that lists every language in the old
   generator's order, extensions included, into the root `MODULE.aspect`; it
   prints the `aspect generate` command to use from then on (with `--fix` for a
   `fix` command). Keep the call: it is the one place the run order is stated, and
   it must name every declared language once. It leaves out the rule's value of a
   key the root BUILD file already sets (Gazelle lets the root directive win) and
   prints a note naming both: where the root's is a `# aspect:` directive, which
   Gazelle never read, set it to the rule's value unless you mean to change the
   output. If it exits 1, fix what it names: a
   language not declared that it could not add (add the lines it prints, as step 3
   says; when only the download failed, run it again first), an extension file of the rule that no module declares
   (rewrite it at its own path, as step 2 says, and declare it here; a port at
   another path does not count), or an argument with no equivalent (stop on the
   latter). Stop as well when it says two dependencies declare a language, that
   setting `auto_use_generate_languages` would add a language another module
   declares too, or that a dependency sets the flag to `False` or declares it in a
   way setup cannot edit: which module runs a language is a person's choice. Stop too when it fails because the rule runs aspect-gazelle's runner
   (an `aspect_gazelle_runner`, or a `gazelle` whose `gazelle` is the runner
   binary or a binary setup cannot tell) with no `ENABLE_LANGUAGES` in its `env`,
   or an empty one: the runner then runs the defaults of its version, which only a
   person can confirm. Do not add `ENABLE_LANGUAGES` yourself. Stop too when it
   says the rule runs a generator's default languages, which change across its
   releases, and names a release it cannot confirm: do not list the languages
   yourself. Stop as well when
   `ENABLE_LANGUAGES`, `ORION_EXTENSIONS` or `ORION_EXTENSIONS_DIR` sits beside a
   `gazelle_binary`, which ignores them. One exception: an attribute that is not
   written out literally only because it names a constant (such as
   `languages = MY_LANGUAGES`) may be written out, replacing the name with the
   constant's value, but only when the constant is defined in a file you can read
   and its value there is itself a literal; then run `aspect setup generate` again.
   A failure that ends with "Nothing was written" left every file as it was; one
   while writing names the files it already wrote and the one it may have cut short:
   restore that one (from git, when git tracks it) before you run it again. It
   notes, for a Gazelle target, that `aspect generate` leaves out what `.gitignore`
   files match and git does not track, which Gazelle reads: if Verify then shows a
   hunk that drops only files `git check-ignore` lists, add `--gitignore=false` to
   the command wherever you use it, CI included. Without `--no-index`,
   `git check-ignore` reports a tracked file as not ignored, as `aspect generate`
   reads every file git tracks. A `.gitignore` above the workspace root,
   `.git/info/exclude` and git's global excludes file are not read, so a file only
   they match is not left out.

5. **Fix directives that name the old host language.** Run
   `git grep -n 'gazelle:lang .*orion'`. For each hit, replace `orion` with the
   extension languages' names. Leave `# gazelle:resolve` and `# gazelle:resolve_regexp`
   directives as they are: one naming `orion` as the resolving language, or a
   three-argument one naming a provider, matches the extension languages' imports as
   it matched the old host's.

6. **Verify** (next section). Commit the extension rewrites, `MODULE.aspect` and any
   directive edits as one commit; commit BUILD file changes that `aspect generate`
   writes as a separate commit.

### Mapping

| aspect-gazelle | Generate language API |
| --- | --- |
| `aspect.orion_extension(id = "a-b", prepare, analyze, declare, properties)` | `a_b = generate.language(name = "a_b", api = 0, configure, generate_rules, resolve, directives, ...)` |
| `ORION_EXTENSIONS_DIR`, `ORION_EXTENSIONS`, `aspect_gazelle(extensions = ...)` | `use_generate_language("<file>", "<name>")` in `MODULE.aspect` |
| `aspect.gazelle_rule_kind(k, {From, NonEmptyAttrs, MergeableAttrs, ResolveAttrs})` | `generate.kind(name = k, loaded_from, non_empty, mergeable, resolve)` |
| a kind without `NonEmptyAttrs` | `generate.kind(..., non_empty = [])` |
| `aspect.gazelle_rule_kind("filegroup", ...)` | `generate.kind(name = "filegroup", ...)` |
| an undeclared kind the old host knew, such as `copy_to_bin` | declare it with `generate.kind`; `copy_to_bin` was `generate.kind(name = "copy_to_bin", loaded_from = "@bazel_lib//lib:copy_to_bin.bzl", non_empty = ["srcs"], mergeable = ["srcs"])` |
| a kind no extension registers | emit it undeclared (no load; an existing rule keeps its values); its `generate.Import`s are resolved, where aspect-gazelle dropped them, so declare the kind or drop them |
| one kind registered by two extensions | `generate.kind` in both languages with the same `loaded_from`: attribute lists are united; different `select_merge` values fail the run; every extension finds its hand-written rules |
| a kind another language owns, such as `js_library` | emit it without declaring it |
| `aspect.SourceExtensions(...)` / `SourceFiles(...)` / `SourceGlobs(..., exclude)` | `generate.match.extensions(...)` / `paths(...)` / `globs(..., exclude)` (`generate.match.files` matches base names, `sub/a` too under `generation_mode update_only`) |
| a list of filters for one group | a list of `generate.match.*` matchers for the group |
| sources chosen per directory in `prepare` (globs from `ctx.rel` or a directive) | one group claiming every candidate, filtered in `generate_rules` with `generate.glob.matches(glob, src.path)` |
| `dir(ctx.sources)`, `getattr(ctx.sources, g)`, `len(ctx.sources)` over named groups | the group names `configure` kept in `ctx.data`, the files each matched; `len` counted every group's sources together |
| unnamed sources, `for f in ctx.sources` | a named group, `for f in ctx.sources.<group>` |
| `aspect.RegexQuery(expression, filter, content_filter)` | `generate.extract.regex(pattern, filter =, prefilter =)`; `.captures[n]` becomes `.named[n]` |
| `aspect.AstQuery(query, grammar, filter)` | `generate.extract.ast(grammar, query, filter =)`; `.captures[n]` becomes `.captures[n][0].text`, the first node a quantified capture took; without a grammar, `.js`, `.mjs` and `.cjs` files were `typescript` and `.jsx` files `tsx` |
| `aspect.RawQuery()` | `generate.extract.raw()` |
| `aspect.JsonQuery(q)` / `YamlQuery(q)` | `generate.extract.jsonc()` / `yaml_document(typed = True)` plus the query written in AXL over `.value` |
| a query `filter = "*.x"` | the same `filter`: a glob over the path from the package, so `*.x` skips subdirectories |
| plain-text `content_filter` | `prefilter` |
| `file.query_results[q]` | `src.extracted.<q> or []` |
| `ctx.targets.add(name = n, kind = k, attrs = a, symbols = s)` | `ctx.targets.add(k, n, attrs = a, provides = s)` |
| `attrs = {"name": n, ...}` repeating the rule's name | drop the `"name"` key |
| an `aspect.Import` in an attribute not in `ResolveAttrs` | the same with `generate.Import`; for a registered kind it is resolved as before |
| `ctx.targets.remove(n)` / `remove(n, kind)` | the same; the merge knows only declared kinds, as aspect-gazelle's did, so a rule of a kind no language declares stays unless it is a `filegroup` without `srcs`, an `alias` without `actual` or an `alias_kind` wrapper of a declared kind without that kind's `non_empty` attributes, and a rule of a `map_kind` target is emptied only where the directory last maps a rule of a declared kind to it; declare the kind to delete its rules |
| an attribute value `[]` | `None` (aspect-gazelle left an empty list out) |
| an attribute value `{}` | the same |
| a source as an attribute value (`ctx.sources`, one source) | the same, from `ctx.sources.<group>`; written as its path |
| `aspect.Symbol(id = i, provider = p)` | `generate.Symbol(p, i)` |
| `aspect.Import(id = i, provider = p, ...)` | `generate.Import(p, i, ...)` |
| `ctx.add_symbol(i, p, aspect.Label(pkg = ctx.rel, name = n))` | `ctx.targets.provide(n, [generate.Symbol(p, i)])` |
| `ctx.add_symbol(i, p, aspect.Label(pkg = other, name = n))` | `ctx.targets.provide("//other:n", [generate.Symbol(p, i)])` |
| `ctx.add_symbol(i, p, aspect.Import(...))` | `ctx.targets.provide(generate.Import(...), [generate.Symbol(p, i)])` |
| a symbol one extension provides and another imports | unchanged: `generate.Symbol(p, i)` and `generate.Import(p, i)`; the index is one for every language |
| `aspect.Label(repo, pkg, name)` | `labels.relative(labels.new(repo, pkg, name), "", ctx.rel)` from `@aspect//generate/labels.axl` |
| `aspect.Property(type = "string", default)`, `ctx.properties.p` | `directives = {"p": generate.directive.string(default = ..., gazelle_prefix = True)}`, `ctx.config.p` |
| one property in the `properties` of several extensions | each language declares the directive |
| `aspect.Property(type = "number")` | `generate.directive.int(default = ..., gazelle_prefix = True)` |
| `aspect.Property(type = "bool")` | `generate.directive.bool(default = ..., gazelle_prefix = True, true_values = ["true"])` |
| `aspect.Property(type = "[]string")` | `generate.directive.lines(default = [...], gazelle_prefix = True)` |
| `ctx.properties.is_local(p)` | in `configure`: `[d for d in ctx.directives if d.key == "p"]`, kept in `ctx.data` |
| `ctx.data[k] = v` in `prepare` | `ctx.data[k] = v` in `configure` only |
| `ctx.has_file(name)` | `ctx.has_file(paths.join(ctx.rel, name))` |
| `path.join`, `path.base` | `paths.join`, `paths.base` from `@aspect//generate/paths.axl` |
| `load("./x.star")`, `load("dir/x.star")` | `load("./x.axl")`, `load("dir/x.axl")` |
| `load("//dir:defs.bzl")` of a constants file | unchanged when the module's root is the repository root, else `load("dir/defs.bzl")`; it loads as AXL, and a Bazel global it calls fails where it is called |
| `# gazelle:<id> enabled\|disabled` | unchanged when the language is named `<id>`: the core reads `# aspect:<name>` and `# gazelle:<name>` `enabled\|disabled`, also `true\|false`, in any case. aspect-gazelle read every value but `enabled` as off, so write `disabled` for a switch that says `true`, `Enabled` or any other value and meant off |
| packages not updated, indexed by running `declare` | `index_with_generate_rules = True` on `generate.language` (step 2) |
| constants and imports in one list attribute, the labels sorted and once each after the constants | the same list with `generate.Import`s, and `order = "sorted"` in `resolution.resolve_rule` (step 2) |
| `# gazelle:resolve <p> orion <imp> <label>`, `# gazelle:resolve <p> <imp> <label>` | unchanged (step 5) |
| lazy indexing of import ids | `ctx.index_dirs([...])` in `generate_rules` |
| `# gazelle:<p> <value>` for an extension property | unchanged, because the directive has `gazelle_prefix = True` |

### Verify

Run each command and compare with the expected result.

| Command | Expected |
| --- | --- |
| `aspect generate --mode=diff; echo $?` | prints nothing, then `0` |
| `git grep -n 'aspect\.' -- '*.axl' '*.star'` | no hit in a rewritten file |

When the first command prints a diff, classify every hunk:

1. The same hunk is in `/tmp/before.diff`, or it only changes layout (blank lines,
   one element per line, sort order, a trailing comma after a final `**kwargs`) with
   the same rules and values: formatting. `aspect generate` formats as buildifier
   v10.3.0 does, so a repository aspect-gazelle formatted can show such hunks once.
   Run `aspect generate`, review that only such hunks changed, and commit them
   separately.
2. A `maybe(filegroup, ...)` or `maybe(alias, ...)` first argument renamed by the
   directory's `# gazelle:map_kind filegroup ...` or `alias ...`, with the load of the
   new kind added: expected, `aspect generate` renames it as Gazelle does. Commit it
   with the formatting hunks.
3. A rule or attribute appears, disappears or changes value: recheck the rewritten
   extension against the mapping. Re-run. If the hunk stays, stop.

When `aspect generate` exits 1 without a diff, read the error:

- `generate.language: name ... must start with a lower-case letter`: rename per step 2.1.
- `kind ... is declared by language ... and language ... with ...`: two languages
  declare one kind differently; declare it alike in both, or in one only.
- `no rule provides import ...` or `resolves to several rules`: the old generator
  reported the same import; check the import id and provider against the mapping.
- ``gazelle:<directive> is a directive of `aspect generate`, which Gazelle does not define``:
  the directive is an extension's; set `gazelle_prefix = True` on its declaration.
- ``a generate language can load only `@aspect//generate/...` and its own module's files``,
  or `names a file of another Bazel repository`: a load reaches another module; see
  Stop conditions.
- `names no .bzl file`: a load names a `.axl` or other file by a Bazel label, which
  names only `.bzl` files; load it by its path.
- `is not the repository's root`: the module's `.bzl` label names a file from the
  repository root, which the module's root is not; load the file by its path.
- ``is one of Bazel's globals``: the extension calls a `.bzl` function that calls a
  Bazel global, such as a macro; call only functions that need none, or stop.
- `with the same name already exists` (`<lang>/name-clash`): the old generator failed
  the same way; check the rule's name against the mapping.
- `which Bazel rejects` (`<lang>/duplicate-rule`): the extension adds two rules of
  one name to a package, which the old generator wrote without an error: stop.
- `needs generate language API`: stop.

### Stop conditions

Stop, leave the tree as the last commit left it, and hand back to a person with the
file, the construct and the command output when:

- an extension uses `aspect.TomlQuery`, or an `aspect.AstQuery` over a language whose
  grammar `generate.extract.ast` refuses (`no grammar "<name>"`);
- an extension loads a file through `@<module>//` other than `@aspect//generate/`;
- a language the repository needs has no AXL module (for example Java);
- `aspect setup generate` reports an argument with no equivalent that step 4 does
  not let you write out, stops on the rule's `ENABLE_LANGUAGES` or on its
  generator's default languages as step 4 says, or
  does not set `auto_use_generate_languages` on a dependency, as step 4 says;
- a diff hunk that is neither formatting nor a renamed `maybe` first argument (Verify,
  item 2) survives a recheck;
- `aspect generate` reports `needs generate language API` or any error the table above
  does not name;
- making a check pass would need a hand edit of a generated BUILD file, or of the
  expected output of a test.
