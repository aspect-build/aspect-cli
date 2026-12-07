# Agent skill: migrating to `aspect configure`

Everything below the line is written **for a coding agent**, not about one. It is
the procedure of the guide "Migrating from aspect-gazelle to `aspect configure`" in
a form an agent can follow without judgement calls, and it says when to stop and
hand the work back to a person.

It tracks Orion's AXL extension API **version 0**, which may still change until
version 1 is frozen.

## Setting it up

Pick one:

- **Paste it.** Copy everything below the line into your `AGENTS.md`, `CLAUDE.md` or
  equivalent. Re-copy it when this page changes.
- **Save it as a skill file**, for harnesses that load skills on demand. Save the text
  below the line as `.claude/skills/aspect-configure-migrate/SKILL.md` (Claude Code
  and the Agent SDK) or under `.agents/skills/`, with this frontmatter first:

  ```markdown
  ---
  name: aspect-configure-migrate
  description: >
    Migrate a repository's BUILD file generation from Gazelle or aspect-gazelle
    to `aspect configure` on Orion, rewriting aspect-gazelle Starlark orion
    extensions (`aspect.orion_extension`) to Orion's AXL API. Trigger when the
    user asks to move off Gazelle or aspect-gazelle, or to port an orion
    extension.
  ---
  ```

---

## Migrating to `aspect configure`

You are moving a repository's BUILD file generation to `aspect configure`, which runs
Orion and the language extensions its `MODULE.aspect` declares. Work in small,
reviewable commits. Never edit a generated BUILD file by hand to make a check pass.

### Preconditions

Check each one. If any fails, stop and report which.

1. `git status --porcelain` prints nothing.
2. `aspect configure --help` exits 0 and lists `--mode`.
3. The current generator reports no change on the current tree, so any difference
   later comes from the migration. Use the repository's own check, for example
   `bazel run //:gazelle.check` or `bazel run //:gazelle -- -mode=diff`; it exits 0.
4. You know which extensions exist: run
   `git grep -l -e 'aspect.orion_extension' -e 'aspect.gazelle_rule_kind' -e 'aspect.register_configure_extension'`
   and record the files.

### Steps

1. **Record the baseline.** Run `aspect configure --mode=diff > /tmp/before.diff; echo $?`
   before changing anything. Keep the output; it tells formatting differences from
   your own changes later.

2. **Rewrite each extension file** in place, keeping its path, with the table below.
   For each file:
   1. Replace `aspect.orion_extension(id = "<id>", ...)` with an exported
      `<name> = orion.language(name = "<name>", api = 0, ...)`, where `<name>` is
      `<id>` with every `-` turned into `_` and that matches `[a-z][a-z0-9_]*`.
   2. Add `load("@orion//orion.axl", "orion")` at the top, plus
      `load("@orion//resolve.axl", "resolution")` and `load("@orion//paths.axl",
      "paths")` when used.
   3. Move every `aspect.gazelle_rule_kind` into `kinds = [...]`. Give a kind
      declared without `NonEmptyAttrs` `non_empty = []`.
   4. Turn the `prepare` result into static `sources` and `extract`. Move its
      `ctx.data` writes and `ctx.properties.is_local` checks into a `configure`
      callback. Move every other per-directory choice into `generate`: where
      `prepare` built globs from `ctx.rel` or a directive, declare one group that
      claims every candidate and keep the files `orion.glob.matches` accepts.
   5. Rename `declare` to a `generate` callback; fold `analyze` into it.
   6. If the extension emits any `aspect.Import`, add a `resolve` callback whose body
      is exactly
      `resolution.resolve_rule(ctx, rule, unresolved = "critical", ambiguous = "critical", main_repo = True)`.
   7. Give the file a one-line module docstring that says what it generates.

3. **Declare the extensions.** In a `MODULE.aspect` in the directory that holds the
   rewritten files (such as `tools/gazelle/MODULE.aspect`), add one line per file:
   `use_orion_language("<path from that directory>", "<exported name>", ...)`, naming
   every language the file exports. Do not declare a file that is only loaded by
   others. If the files share no directory below the repository root, move them
   into one first.

4. **Declare the other languages.** For each built-in language the old generator ran
   (`-lang`, `languages = [...]`, or the gazelle binary's languages), add the AXL
   module that provides it as a dependency in `MODULE.aspect`, with
   `auto_use_tasks = True`, in the order the old generator ran them (proto before
   the languages that read it). Then declare the extensions' directory the same
   way, last: `axl_local_dep(name = "<name>", path = "<directory>", auto_use_tasks = True)`.
   aspect-gazelle ran its orion extensions after its other languages, and the run
   order decides where new rules land in a BUILD file; the root module's own
   `use_orion_language` lines would run before every dependency. If no module provides a language the repository
   needs, stop (see Stop conditions).

   Then run `aspect setup configure <the generator target CI runs>`. It writes the
   `# aspect:` directives that replace the rule's arguments into the root BUILD
   file and prints the `aspect configure` command to use from then on (with
   `--fix` for a `fix` command). If it exits 1, fix what it names: a language not
   declared or declared out of order, or an argument with no equivalent (stop on
   the latter). It notes, for a Gazelle target, that `aspect configure` leaves out
   what `.gitignore` files match and git does not track, which Gazelle reads: if
   Verify then shows a hunk that drops only files `git check-ignore` lists, add
   `--gitignore=false` to the command wherever you use it, CI included. Without
   `--no-index`, `git check-ignore` reports a tracked file as not ignored, as
   `aspect configure` reads every file git tracks. A `.gitignore` above the
   workspace root, `.git/info/exclude` and git's global excludes file are not
   read, so a file only they match is not left out.

5. **Fix directives that name the old host language.** Run
   `git grep -n -e 'gazelle:resolve [^ ]* orion ' -e 'gazelle:lang .*orion'`.
   For each hit, replace `orion` with the extension language that should match, or,
   when exactly one extension resolves those imports, name that extension's language
   `orion` instead. For a three-argument `# gazelle:resolve <provider> <imp> <label>`
   aimed at an extension, name that extension's language `<provider>`, or stop if the
   provider contains `-`.

6. **Verify** (next section). Commit the extension rewrites, `MODULE.aspect` and any
   directive edits as one commit; commit BUILD file changes that `aspect configure`
   writes as a separate commit.

### Mapping

| aspect-gazelle | AXL API |
| --- | --- |
| `aspect.orion_extension(id = "a-b", prepare, analyze, declare, properties)` | `a_b = orion.language(name = "a_b", api = 0, configure, generate, resolve, directives, ...)` |
| `ORION_EXTENSIONS_DIR`, `ORION_EXTENSIONS`, `aspect_gazelle(extensions = ...)` | `use_orion_language("<file>", "<name>")` in `MODULE.aspect` |
| `aspect.gazelle_rule_kind(k, {From, NonEmptyAttrs, MergeableAttrs, ResolveAttrs})` | `orion.kind(name = k, loaded_from, non_empty, mergeable, resolve)` |
| a kind without `NonEmptyAttrs` | `orion.kind(..., non_empty = [])` |
| `aspect.gazelle_rule_kind("filegroup", ...)` | `orion.kind(name = "filegroup", ...)` |
| an undeclared kind the old host knew, such as `copy_to_bin` | declare it with `orion.kind` |
| a kind another language owns, such as `js_library` | emit it without declaring it |
| `aspect.SourceExtensions(...)` / `SourceFiles(...)` / `SourceGlobs(..., exclude)` | `orion.match.extensions(...)` / `files(...)` / `globs(..., exclude)` |
| `SourceFiles("a")` matching only the package's own `a` | `orion.match.files("a")`, then keep `src.path == "a"` (it also matches `sub/a` under `generation_mode update_only`) |
| sources chosen per directory in `prepare` (globs from `ctx.rel` or a directive) | one group claiming every candidate, filtered in `generate` with `orion.glob.matches(glob, src.path)` |
| `dir(ctx.sources)`, `getattr(ctx.sources, g)`, `len(ctx.sources)` over named groups | the group names `configure` kept in `ctx.data`, the files each matched; `len` counted every group's sources together |
| unnamed sources, `for f in ctx.sources` | a named group, `for f in ctx.sources.<group>` |
| `aspect.RegexQuery(expression, filter, content_filter)` | `orion.extract.regex(pattern, filter =, prefilter =)`; `.captures[n]` becomes `.named[n]` |
| `aspect.AstQuery(query, grammar, filter)` | `orion.extract.ast(grammar, query, filter =)`; `.captures[n]` becomes `.captures[n][0].text` |
| `aspect.RawQuery()` | `orion.extract.raw()` |
| `aspect.JsonQuery(q)` / `YamlQuery(q)` | `orion.extract.jsonc()` / `yaml_document()` plus the query written in AXL over `.value` |
| plain-text `content_filter` | `prefilter` |
| `file.query_results[q]` | `src.extracted.<q> or []` |
| `ctx.targets.add(name = n, kind = k, attrs = a, symbols = s)` | `ctx.targets.add(k, n, attrs = a, provides = s)` |
| `ctx.targets.remove(n)` / `remove(n, kind)` | `ctx.targets.empty(kind or <kind of rule n>, n)`, only when `ctx.build_file.rules` has a rule named `n` |
| an attribute value `[]` | `None` (aspect-gazelle left an empty list out) |
| `aspect.Symbol(id = i, provider = p)` | `orion.Symbol(p, i)` |
| `aspect.Import(id = i, provider = p, ...)` | `orion.Import(p, i, ...)` |
| `ctx.add_symbol(i, p, aspect.Label(pkg = ctx.rel, name = n))` | `ctx.targets.provide(n, [orion.Symbol(p, i)])` |
| `ctx.add_symbol(i, p, aspect.Label(pkg = other, name = n))` | `ctx.targets.provide("//other:n", [orion.Symbol(p, i)])` |
| `ctx.add_symbol(i, p, aspect.Import(...))` | `ctx.targets.provide(orion.Import(...), [orion.Symbol(p, i)])` |
| `aspect.Label(repo, pkg, name)` | `labels.relative(labels.new(repo, pkg, name), "", ctx.rel)` from `@orion//labels.axl` |
| `aspect.Property(type, default)`, `ctx.properties.p` | `directives = {"p": orion.directive.string(gazelle_prefix = True)}` (or `bool`, `list`, `enum`), `ctx.config.p` |
| `aspect.Property(type = "[]string")` | `orion.directive.string(gazelle_prefix = True)`; in `configure`, `[d.value for d in ctx.directives if d.key == "p"]` into `ctx.data` when not empty |
| `ctx.properties.is_local(p)` | in `configure`: `[d for d in ctx.directives if d.key == "p"]`, kept in `ctx.data` |
| `ctx.data[k] = v` in `prepare` | `ctx.data[k] = v` in `configure` only |
| `ctx.has_file(name)` | `ctx.has_file(paths.join(ctx.rel, name))` |
| `path.join`, `path.base` | `paths.join`, `paths.base` from `@orion//paths.axl` |
| `load("./x.star")`, `load("dir/x.star")` | `load("./x.axl")`, `load("dir/x.axl")` |
| packages not updated, indexed implicitly | an `imports(ctx, rule)` callback returning `orion.Indexed(...)` |
| lazy indexing of import ids | `ctx.index_dirs([...])` in `generate` |
| `# gazelle:<p> <value>` for an extension property | unchanged, because the directive has `gazelle_prefix = True` |

### Verify

Run each command and compare with the expected result.

| Command | Expected |
| --- | --- |
| `aspect configure --mode=diff; echo $?` | prints nothing, then `0` |
| `git grep -n 'aspect\.' -- '*.axl' '*.star'` | no hit in a rewritten file |

When the first command prints a diff, classify every hunk:

1. The same hunk is in `/tmp/before.diff`, or it only changes layout (blank lines,
   one element per line, sort order) with the same rules and values: formatting.
   Run `aspect configure`, review that only such hunks changed, and commit them
   separately.
2. A rule or attribute appears, disappears or changes value: recheck the rewritten
   extension against the mapping. Re-run. If the hunk stays, stop.

When `aspect configure` exits 1 without a diff, read the error:

- `orion.language: name ... must start with a lower-case letter`: rename per step 2.1.
- `kind ... is declared by no language of the run`: declare the kind, or add the
  module of the language that owns it.
- `no rule provides import ...` or `resolves to several rules`: the old generator
  reported the same import; check the import id and provider against the mapping.
- `gazelle:<directive>` refused as Orion-only: the directive is an extension's;
  set `gazelle_prefix = True` on its declaration.
- `needs Orion extension API`: stop.

### Stop conditions

Stop, leave the tree as the last commit left it, and hand back to a person with the
file, the construct and the command output when:

- an extension uses `ctx.add_symbol` with an `aspect.Import` label whose import
  another extension provides: a deferred provider resolves through its own
  language's index only;
- an extension uses `aspect.TomlQuery`, or an `aspect.AstQuery` over a language whose
  grammar `orion.extract.ast` refuses (`no grammar "<name>"`);
- an extension loads a file through `@<module>//`;
- a language the repository needs has no AXL module (for example Java);
- a provider name used in a three-argument `# gazelle:resolve` contains `-`;
- a diff hunk that is not formatting survives a recheck;
- `aspect configure` reports `needs Orion extension API` or any error the table above
  does not name;
- making a check pass would need a hand edit of a generated BUILD file, or of the
  expected output of a test.
