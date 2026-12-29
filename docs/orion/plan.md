# Orion: native BUILD file generation

Status: design draft for Phase 0 and Phase 1. Owner: Greg.

Orion generates and updates Bazel BUILD files from source code. It is built into the
Aspect CLI as `aspect generate`:

- A Rust core does the language-agnostic work: walk, configuration, extraction, cache,
  index, resolve, merge, format.
- Language extensions written in AXL do the language-specific work.

Extensions live with the ruleset they describe and load as Aspect CLI modules, so the
generate language API is a public, versioned contract.

The extension model follows the decomposed interface of Gazelle v2: a required name
and optional configure, generate_rules, fix, index, resolve and find hooks. It adds:

- the declarative source matchers and queries of aspect-gazelle's orion language;
- import placeholders;
- parallel evaluation;
- a persistent cache.

## Goals

1. **Byte-identical BUILD output** to the reference generators on every case in the
   parity corpus, for the launch languages:

   | Language | Reference |
   | --- | --- |
   | Go | Gazelle |
   | proto | Gazelle |
   | visibility | Gazelle |
   | Python | rules_python's plugin |
   | `bzl_library` | bazel-skylib's plugin |
   | C/C++ | gazelle_cc |
   | JS/TS | aspect-gazelle |
   | Kotlin | aspect-gazelle |

   Stretch: buf, Java. buf is ported: `orion/extensions/buf` is rules_buf v0.6.1's
   plugin (see Reference toolchain for its pin).

   Orion matches the latest upstream release of each generator, not an older copy a
   reference binary happens to build in. Where the pinned binary lags a release, the
   ported release's own test suite is the source of truth until the binary is
   re-pinned.

2. **A stable generate language API** that ships independently of the CLI and tolerates
   version skew between the CLI and the rulesets that carry extensions.

3. **Faster than the references.** Extraction, generation, indexing and resolution run
   in parallel, with a content-keyed cache that persists across runs and watch cycles.

4. **Built by an autonomous agent loop** driven by a parity harness. Humans set the
   architecture and the API; the loop drives every case to parity.

## Non-goals for launch

- Interop with an out-of-process extension protocol, in either direction.
- Running Go-written Gazelle extensions.
- `update-repos`, WORKSPACE and GOPATH.
- Improving on reference behaviour. Parity first; deliberate divergence comes later, as
  explicit, versioned changes.

## Naming

- **Decided: the command is `aspect generate`**, and its one-time setup
  `aspect setup generate`. "configure" collides with `aspect auth configure`, with
  a language's `configure` callback, with autotools' `./configure`, and with what
  Bazel means by a configuration. Released CLIs ran aspect-gazelle as
  `aspect configure`; that spelling is gone, with no alias.
- **Decided: a language's rule callback is `generate_rules`**, Gazelle's own
  `GenerateRules`, and its ctx is `generate.GenerateRulesContext`. Each ctx type is
  named after its callback: `ConfigureContext`, `FixContext`, and the shared
  `RuleContext` and `LifecycleContext`.
- **Decided: no brand.** The feature is "generate": the command `aspect generate`,
  the API `@aspect//generate/` with its namespace `generate`, the `MODULE.aspect`
  calls `use_generate_language` and `generate_language_order`, and
  `ctx.aspect.generate` for the task. Every other AXL feature is named for what it
  does (`build`, `test`, `lint`, `format`, `delivery`), and "Orion" was coined
  before AXL existed. Help, errors, warnings, `--mode=languages` output and the user
  docs say "language `js`", "generate language" or "`aspect generate`", never
  "Orion"; logged lines start with `generate: `, and the opt-in timings are
  `ASPECT_GENERATE_TIMINGS`.
- **Orion is the internal code name.** It stays for the crates (`orion-*`), the
  repository directories (`orion/`, `docs/orion/`), internal Rust identifiers, the
  parity harness and its developer-only environment variables (`ORION_PARITY_ENGINE`,
  `ORION_UPDATE_PROFILES`, ...), and this design document. aspect-gazelle's own
  names (its `orion` language and plugin host, `aspect.orion_extension`,
  `ORION_EXTENSIONS`, `ORION_EXTENSIONS_DIR`) are aspect-gazelle's and keep them.
- **Decided: one AXL, two evaluation contexts.** Users see one AXL: one dialect and
  set of base globals (`axl_types::base`, which task files, `config.axl`,
  `MODULE.aspect` files, generate languages and formatting profiles all start from),
  one load syntax, the API under `@aspect//`, and one declaration path for
  `use_task`, `use_feature` and `use_generate_language` (`Mod::declare`). The
  generate engine keeps its own evaluation internally: the parallel loader,
  reloading in watch mode, frozen modules called from worker threads, and callbacks
  that reach only what their context offers, which keeps them pure.
- **Decided: a language is a third kind of thing beside tasks and features**, with
  its own context types, qualified by the namespace: `generate.ConfigureContext`,
  `generate.GenerateRulesContext`, `generate.FixContext`, `generate.RuleContext`,
  `generate.LifecycleContext`. Callback names are Gazelle v1/v2's: `configure`,
  `generate_rules`, `fix`, `imports`, `resolve`, `find`, `on_start`, `on_finish`.
- **Decided: the `MODULE.aspect` calls keep a prefix**, `use_generate_language` and
  `generate_language_order`, because "language" alone is ambiguous across Bazel and
  the CLI.
- **Decided: the two contexts load apart.** A language loads only
  `@aspect//generate/...` and its own module's files (see
  [Registration](#registration)); task files and `config.axl` cannot load anything
  under `@aspect//generate/`, and reach the engine through `ctx.aspect.generate`. No
  task code needs a helper of the library today. A library area both may load is
  open (item 14 of [Before freezing version 1](#before-freezing-version-1)).

## Repository layout

All work happens on the `orion` branch in one draft PR. Each extension is a
self-contained AXL module from the start, so moving it to its ruleset later is a move
plus a publish.

```
crates/starlark-cst/      lossless Starlark parser, concrete syntax tree, printer;
                          no Bazel knowledge
crates/bazel-starlark/    Bazel file types, rewrite pass, labels, formatting profiles,
                          format(); byte-identical to buildtools' build.Format
crates/bazel-starlark-profile/  evaluates AXL formatting profiles into
                          bazel-starlark's Profile; generates its builtin copies
crates/orion-extract/     extraction engine: tree-sitter, oxc, regex, json/yaml/toml,
                          native extractors (go, c preprocessor, js), content cache
crates/orion-core/        walk, config, directives, scheduler, index, resolve, merge,
                          map_kind/alias_kind, load fixing, modes (fix/print/diff)
crates/orion-axl/         AXL bindings: the `generate` namespace, ctx types,
                          callback invocation on worker threads, drivers; embeds
                          the @aspect//generate/ library
crates/aspect-cli/src/builtins/aspect/generate/   the @aspect//generate/ library
                          (paths, labels, naming, resolve, driver), at the path a
                          language loads it by
orion/extensions/<lang>/  one AXL module per language: MODULE.aspect, *.axl, testdata/
orion/parity/             harness, corpus manifest, imported fixtures, baselines,
                          reference toolchain, loop driver and agent briefs
crates/aspect-cli/src/builtins/aspect/generate.axl    the `aspect generate` task
crates/aspect-cli/src/builtins/aspect/starlark_format/   the formatting profiles
```

Why separate crates:

- `axl-runtime` already dominates compile time, and tree-sitter grammars and oxc are
  heavy.
- `starlark-cst`, `bazel-starlark` and `orion-core` have no starlark-rust dependency, so they test fast and
  in isolation. `bazel-starlark-profile` is the one formatter crate that evaluates
  AXL.

## The `aspect generate` task

It mirrors `aspect gazelle`:

- Same reporting surface: diff/patch handling, check-only and severity,
  `--scope=changed`, CI status surfaces.
- The reporting moves out of `gazelle.axl` into a shared lib, so both tasks use it.

Flags:

| Flag | Values / meaning |
| --- | --- |
| `--mode` | `fix`, `diff`, `print`, or `languages`, which prints the run order and generates nothing |
| `--index` | `all`, `lazy` (the default, as in v2) or `none` |
| `--recursive` | `auto`, `true` or `false`. `auto` means recursive only when no directories are given, as in v2. |
| `--lang` | restrict to these languages |
| `--strict` | treat errors as failures |
| `--fix` | allow destructive fixes |
| `--gitignore` | leave out what `.gitignore` files match: on by default, `--gitignore=false` turns it off (see Discover below) |
| `--watch` | watch mode: `true` (bare), `false`, `no-rescan`, or a rescan interval in seconds (see Watch mode) |
| positional | directories |

Rules:

- No flag may only mean something together with another flag.
- Configuration otherwise lives in directives, as in v2.
- Directives use the canonical prefix `# aspect:`, which aspect-gazelle already
  accepts. Every Orion directive works under it, including Orion-only ones and those
  that extensions declare.
- `# gazelle:` is read for compatibility, so a Gazelle repo runs unchanged and parity
  holds. It accepts only directives some reference generator defines, with their
  existing names and semantics. Orion-only directives are refused under it, because
  Gazelle itself rejects directives it doesn't know and the two tools may run side by
  side during a migration.
- Orion never writes `# gazelle:`. When one file has the same directive under both
  prefixes, they apply in file order, as in Gazelle. An opt-in fix later rewrites a
  repo's `# gazelle:` directives to `# aspect:` once it no longer runs Gazelle.

**Inputs a repository declares.** A run reads its configuration from the repository,
so `aspect generate` on a checkout needs no input a Bazel build would supply:

- Bzlmod (Gazelle's `-bzlmod`) is on when the root has a `MODULE.bazel`, Bazel 8's
  default; languages read it as `ctx.bzlmod`.
- The repository configuration (Gazelle's `-repo_config`, `ctx.repos`) is, under
  Bzlmod, what bazel-gazelle's `go_deps` extension would write, rebuilt from the
  `go_deps` calls of `MODULE.bazel` and its `include()`s and the `go.mod` and
  `go.work` files they name (`orion_core::go_deps`); without a `MODULE.bazel`, the
  WORKSPACE file. Its files join the watch session's setup inputs.
- Languages run in the run order (see [Registration](#registration)): the root
  `MODULE.aspect`'s `generate_language_order` when it has one, and declaration order
  otherwise. `aspect generate --mode=languages` prints it.
- `Options::bzlmod` and `Options::repo_config` override both; the parity harness sets
  them to Gazelle's defaults (no Bzlmod without `-bzlmod`, the WORKSPACE file without
  `-repo_config`), and writes the `-repo_config` its reference reads with the same
  `orion_core::go_deps`.

**Gazelle rule arguments.** Orion reads directives, never a `gazelle` rule's
attributes. A repository moves them once with `aspect setup generate <target>`
(`orion_core::gazelle`): it reads the target's rule as the harness does (a `gazelle`
or `gazelle_test` rule of bazel-gazelle, an `aspect_gazelle` macro of aspect-gazelle
or the `aspect_gazelle_runner` it creates, known by the file each is loaded from,
through a local `alias`), builds its arguments as bazel-gazelle's runner does (a
rule's `args` are its `extra_args`), and writes the root `# aspect:` directive each
language or walk flag sets (`-go_prefix` and `prefix` become `go_prefix`,
`-build_tags` `build_tags`, `-exclude` `exclude`, and so on, from the one flag table
`orion_core::gazelle::FLAGS` the harness also translates with), then prints the
`aspect generate` flags that stay on the command line (`--fix` for a `fix` command,
`--index`, `--recursive`, `--strict`, directories). It also writes the root
`MODULE.aspect`'s `generate_language_order` in the rule's language order
(`aspect_gazelle`'s `languages` with the languages ported in place from its
`extensions` at the place of its `orion` language, or after the rest when it lists
none, a `gazelle_binary`'s `languages`, or `ENABLE_LANGUAGES` for a binary that
reads it: aspect-gazelle's runner, which a `gazelle` rule may name as
`@aspect_gazelle_runner//bin/gazelle` or `//:gazelle_prebuilt_bin`, or one setup
cannot tell), the languages the rule does not run keeping their places, so a migrated
repository states its order in one place. It writes nothing and exits 1 when:

- an argument has no equivalent:
  - a flag such as `-repo_root`, `-known_import`, `-version` or `-repo_config`, but
    for one set to Gazelle's default, which does nothing and is left out (a
    `-repo_config=` that sets one the runner passes back to the WORKSPACE file is
    no such default);
  - a value Gazelle fails on, such as `-r=auto` or `-index=1`;
  - aspect-gazelle's runner options `-progress` and `-cache` for a binary that may
    not read them (aspect-gazelle's runner reads one of each, which setup leaves
    out, as it leaves out `-mode`), or a `-cache` value that runner fails on,
    and a `-mode` where the runner may read it or not (a `gazelle` naming the
    runner binary with a `mode` not written out literally, or naming a binary
    setup cannot tell, when the runner and Gazelle would read the arguments
    otherwise, as for a `-mode` after a directory);
  - an aspect-gazelle `repo_config` other than the one `go_deps` writes;
  - environment other than `ENABLE_LANGUAGES` and `ORION_EXTENSIONS`;
  - an argument with a `$(...)` Bazel expands, or an `args` element of the prebuilt
    `aspect_gazelle_runner` that Bazel would split into other words;
  - a value with space around it or a line break, which no directive line holds;
  - an attribute it reads that is not written out literally, which it never reads
    as its default, though it reads bazel-gazelle's and aspect-gazelle's
    `DEFAULT_LANGUAGES` where each is the default;
  - the `extensions` of an `aspect_gazelle` of aspect-gazelle's source runner
    module, which passes them on unexpanded and so never loads them;
  - and the rest the migration guide lists;
- `ENABLE_LANGUAGES`, `ORION_EXTENSIONS` or `ORION_EXTENSIONS_DIR` sits beside a
  binary built with its languages (bazel-gazelle's own, or a `gazelle_binary`
  loaded from any of its files), which ignores them;
- aspect-gazelle's runner, or a binary setup cannot tell, runs the rule without
  `ENABLE_LANGUAGES`, or with it empty, which runs the defaults of the runner's
  version;
- a `gazelle_binary` language is not one setup knows by its repository and package;
- the rule runs a generator's default languages, which setup reads as the latest
  release's, and the root module may take an older release
  (`orion_core::gazelle::defaults_problem`): an `aspect_gazelle` rule that sets
  no `languages`, empty ones or ones that name aspect-gazelle's
  `DEFAULT_LANGUAGES` needs the prebuilt module it loads the macro from
  (`aspect_gazelle_prebuilt`) at v0.0.9 or later, since v0.0.8's
  `DEFAULT_LANGUAGES` were visibility, proto and Go and before v0.0.9 the macro
  left the choice to the runner, whose own defaults included Go, Starlark,
  Python, JS and its orion host; bazel-gazelle's own binary, or a
  `gazelle_binary` that names its `DEFAULT_LANGUAGES`, needs bazel-gazelle
  (module `gazelle`) at v0.46.0 or later, since earlier releases ran proto and
  Go without visibility. Setup reads the root `MODULE.bazel`, and the files it
  includes, for the `bazel_dep` on the module of the repository the BUILD file
  loads the rule from, which must be the generator's module (`gazelle` or
  `aspect_gazelle_prebuilt`, not the source `aspect_gazelle_runner`, whose
  releases setup does not know). A version there at or above the release holds,
  since minimal version selection can only raise it; a `single_version_override`
  pins the version compared; it stops on a version below the release, one it
  cannot read, a `git_override`, `local_path_override` or `archive_override`, a
  missing `bazel_dep`, or no `MODULE.bazel` (a WORKSPACE setup). The error names
  what it found and says to list the languages;
- a language the rule runs is not declared by a module in use, and setup cannot
  use it by setting `auto_use_generate_languages` on the one dependency that
  declares it (see [Registration](#registration));
- an extension file the rule runs is not declared in place (a port at another
  path does not count), which would otherwise quietly drop the file's languages
  from the order written, and from the run when the file was never ported.

A separate setup task, rather than a flag of
`aspect generate`, keeps every flag of the run meaningful on its own. A flag
directive is the root value of the same directive, except that it is not in
`ctx.directives`; the Go language reads its naming-convention and compiler flags
only where no directive sets them, which at the root makes the two the same. The
proto mode is the exception: a `proto` directive makes it explicit and the flag
does not, which matters only for `default`, so setup writes no directive for
`-proto=default`. A flag given twice keeps its last value, but for `-exclude` and
`-build_tags`, which add up, the flags that stay on the command line among them,
and an empty value is written (`-go_prefix=` sets the prefix). The directives go to
the root BUILD file Gazelle reads under the rule's `-build_file_name` (the first of
its names the root holds, or else the first name, which Gazelle creates;
`orion_core::gazelle::root_build_file`), and setup prints those it adds. `aspect
generate` reads the root BUILD file by the default names only, since it takes
`build_file_name` from that file's directives, so a `-build_file_name` under which
the two read different root files has no equivalent. Both match the names
exactly, so a root file only a case-insensitive file system opens by the name
(`build.bazel` for `BUILD.bazel`) stops setup too, as does a root BUILD file setup
would create that Bazel, which opens `BUILD.bazel`, else `BUILD`, by the file
system's matching, reads in place of the one it reads now (a `BUILD` the rule's
names leave out, or a `build` opened as `BUILD`), which would leave the root
package without its targets. In Gazelle a root directive
replaces the flag's value of a key that holds one, so setup leaves out the rule's value of such a key when the root BUILD file
sets it, with `# gazelle:` or `# aspect:` or in a `directive_file` it names, with
a value Gazelle accepts, and prints a note naming the key and both values;
`orion_core::gazelle::ROOT_DIRECTIVES` says which keys replace and which add up,
from bazel-gazelle's configurers, and a key not in it stops setup. A root
`prefix` does not replace `-go_prefix`, whose value Gazelle's `CheckFlags` still
reads for the repositories under the main module, so `go_prefix` is written beside
it.

## Rust core

### Where Rust ends and AXL begins

Rust holds what runs per file, per byte or per import, what must match Gazelle byte for
byte with no reason for users to change it, and all concurrency and caching: the walk,
directive parsing and config inheritance, extraction and its cache, index storage and
lookup, merge, `# keep`, `map_kind`, load fixing, and parsing, formatting and editing.

AXL holds policy:

- **Languages**, as extensions.
- **The pipeline driver.** Rust exposes each stage below as a primitive of a
  `generate.Run` (walk, configure, extract, generate, merge, index, lazy visits,
  resolve, emit, and the lifecycle callbacks), each parallel inside. One AXL
  function composes them: `fix_update` of `@aspect//generate/driver.axl`, so the whole flow
  reads in one file. `orion_core::run` evaluates it with orion-axl's own evaluator,
  so the parity harness and `aspect generate` run the same driver. A driver of one's
  own (`ctx.aspect.generate.run(driver = "<file>.axl:<function>")`) can add stages,
  such as post-processing or custom reports, without Rust.
- **The default resolution chain**, as an AXL library, `@aspect//generate/resolve.axl`.
  Languages call it and replace any step.
- **Shared language helpers** (label construction, import-path mapping, naming
  conventions), as an AXL standard library under `@aspect//generate/`, not Rust builtins:
  `@aspect//generate/paths.axl`, `@aspect//generate/labels.axl` and `@aspect//generate/naming.axl`.
- **Formatting policy**, as AXL formatting profiles (see
  [`starlark-cst` and `bazel-starlark`](#starlark-cst-and-bazel-starlark)): Rust keeps
  the formatter's mechanism, and the `aspect generate` task passes the profile it formats
  with.

### Pipeline

Each step is a stage of `generate.Run`, the run the driver gets; the default driver
calls them in this order.

| Stage | Steps |
| --- | --- |
| `run.on_start()` | every language's `on_start` |
| `run.walk()` | 1 to 4, the core's directives; returns the directories visited, in post-order, as `generate.Dir`s (`.rel`, `.update`) |
| `run.configure(dirs)` | 4, the languages' directives and `configure` |
| `run.extract(dirs)` | 5 |
| `run.generate(dirs)` | 6 and `map_kind`; returns the directories languages asked to index |
| `run.merge(dirs)` | the pre-resolve merge |
| `run.index(dirs)` | indexing |
| `run.visit(rels)` | the lazy visits of step 7; the driver configures and indexes them |
| `run.on_resolve()` | every language's `on_resolve` |
| `run.resolve(dirs)` | 8; the first call finishes the index |
| `run.emit(dirs)` | 9; nothing once the run has failed |
| `run.on_finish()` | every language's `on_finish` |

`run.failed`, `run.report(...)` and `run.build_file(dir)` (the directory's file as
the run has it now) serve stages of a driver's own. A stage that cannot go on, such
as a walk that meets an unknown generation mode, fails the driver and the run.

1. **Discover.**
   - Repo root, `MODULE.bazel` (module name, `bazel_dep` apparent names), `REPO.bazel`
     `ignore_directories`, `.bazelignore`.
   - `.gitignore` files. **Decided: `aspect generate` honours them by default**,
     as aspect-gazelle does (its `-gitignore` flag) and Gazelle does not, because a
     file git ignores is not part of the repository; `--gitignore=false` turns it
     off. The core honours them under `Options::gitignore` as aspect-gazelle does
     (`orion_core::gitignore`: each directory's `.gitignore` adds to its parent's
     patterns, matched as go-git matches them, and an entry they exclude is not
     listed); the option's own default stays off, Gazelle's. The harness sets it
     per reference, so parity is unchanged: on for aspect-gazelle's cases (unless
     `-gitignore=false`), off for Gazelle's. `aspect setup generate` turns it off
     (`--gitignore=false`) for a target whose arguments pass `-gitignore=false`, and
     otherwise notes the difference unless the target runs aspect-gazelle's runner,
     which honours `.gitignore` files too. In a watch session a change to a
     `.gitignore` lists its directory again, and the directories below it when the
     patterns in effect changed; a rescan finds a new one (`crates/orion-core/tests/watch.rs`).
   - **Decided: `.gitignore` applies only to files git does not track**, as git
     itself reads it, though aspect-gazelle's walk leaves out tracked files too (a
     known difference, "A file git tracks is never left out for a `.gitignore`").
     See that entry for how, the fallback and watch mode.
   - `.bazelignore` and `REPO.bazel`'s `ignore_directories` are always honoured,
     with or without `--gitignore`, as in Gazelle.
2. **Walk.**
   - A parallel directory listing that honours `exclude`, `ignore`, `follow`,
     `build_file_name` and `generation_mode`.
   - It computes which directories are *updated* and which are only *indexed*, from
     `--recursive`, `--index` and the positional directories, with v2's four walk modes.
3. **Parse** the existing BUILD files with `bazel-starlark`.
4. **Configure,** top-down. Each directory's config is its parent's, plus its own
   directives, interpreted by each language's directive schema and optional
   `configure` hook. A config is immutable once built.
5. **Extract,** lazily: the stage lists the files each language claims, and a source's
   extractions run through the cache when a `generate_rules` callback first reads it.
6. **Fix, then generate**, run by a dependency scheduler. Each language's `fix`
   runs on the directory's BUILD file first, in run order, and generation sees the
   fixed file.
   - A directory runs once all of its descendants have run, the same post-order
     contract Gazelle has, but directories with no ordering constraint between them run
     concurrently.
   - Within a directory, languages run in the run order (see
     [Registration](#registration)), so proto runs before Go, C++, JS and Python
     and they see its rules as `other_gen`.
7. **Map, merge and index.**
   - Run the kind-change step for the rules that ask for it (see
     [Kind change](#kind-change)).
   - Apply `map_kind` and `alias_kind`.
   - Run the pre-resolve merge into the existing file.
   - Index every rule in updated and indexed directories.
   - Visit the directories languages asked for with `ctx.index_dirs`, as v2 visits
     `RelsToIndex`: each with its unvisited parents, configured from its parent and
     only indexed; a directory its parent's walk excludes, or that does not exist,
     ends its chain. The default driver visits once, since an indexed-only
     directory generates nothing and so asks for nothing; a driver may loop.
8. **Resolve,** in parallel, since the index is read-only by now. Then run the
   post-resolve merge.
9. **Emit.** Fix loads, format, and write, print or diff.

### Determinism

- Every collection that reaches output is sorted by a total order, defined in the core
  rather than left to each extension.
- Callbacks cannot observe scheduling order:
  - module globals are frozen;
  - `ctx.data` flows only top-down;
  - contributions to ancestors are merged in sorted contributor order.
- Callbacks run on per-thread workers, each one `Module` heap and `Evaluator`
  serving a bounded batch of calls; no Starlark value crosses a call, and
  `print()` output is captured per call. See `spikes/parallel-axl.md`.

### Watch mode

`aspect generate --watch` keeps one `orion_core::Watch` session for the process and
runs a cycle per settled batch of file events from the CLI's existing watcher
(`fswatch` through `private/lib/watch.axl`; Ctrl-C ends the session as the watch
supervisor does). The invariant, which tests enforce: after every cycle the BUILD
files, the exit code and the messages are what a fresh one-shot run on the same tree
gives.

- **Kept warm across cycles:** the loaded languages (frozen AXL modules), the
  extraction cache, the directory cache (listings and parsed BUILD files) and each
  directory's results of each stage.
- **Invalidation:** each changed path drops the listing of its directory, its own
  and those below it, and of directories whose `directive_file` it is; a directory
  listed again whose walk configuration changed drops its subtree too. Its stat
  entry goes from the extraction cache. A change to `MODULE.bazel`, `REPO.bazel`,
  `.bazelignore`, the WORKSPACE files (`WORKSPACE.bzlmod` included), the repository
  configuration or a directory to update sets the session up again; a change to a `MODULE.aspect`, a loaded
  extension file or a directory above one also loads the languages again, from the
  declarations and run order the CLI read from the `MODULE.aspect` files when the
  session started. Reloading the `MODULE.aspect` declarations or the run order
  mid-session is out of scope by design, as too much added complexity for a rare
  use case: after changing them, the user restarts `aspect generate --watch`. A
  watcher rescan sets up again too.
- **Incremental stages:** every cycle runs the AXL driver as a run does, so custom
  drivers keep working, but each stage reuses a directory's previous result when
  what it was computed from is the same:
  - configure: same listing (by identity) and same parent configuration; a
    directory configured again to the same values keeps its previous configuration,
    so its `ctx.data` layer, which compares by identity, stays the one below it saw;
  - extract: same listings and enabled languages;
  - generate: same listings, configuration, sources, contributions from below and
    directories below in which a language generated a rule;
  - merge: the same generation; index: the same merge, configuration and listings;
  - resolve: the same merge, and each recorded index lookup (`ctx.find`) finding the
    same rules in the new index, which is how a change of providers reaches the
    directories that import them. An index of the same records is the previous
    cycle's and is not asked again; otherwise only lookups of the imports the
    changed records provide are, unless a changed record embeds, is embedded or
    shares its label;
  - emit: the same resolution, so only files whose bytes change are written.

  Paths a callback reads through its host (`ctx.extract`, `ctx.has_file`,
  `ctx.dir`, `ctx.glob`, `ctx.list_dir`, `ctx.read_build_file`) are recorded, and
  a result whose callbacks read a changed path, a directory above it or a listing
  it is an entry of is computed again. Configuration changes propagate by value: a BUILD
  edit that leaves the directives' meaning alone regenerates only its directory.
- **Own writes:** a cycle's writes are read again by the next cycle. A batch whose
  paths are all files the session wrote, still as written, gets a cycle of its own
  that reads them back, which changes nothing unless a language is not idempotent,
  and once read back, they start no cycle at all.
- **Writes made before watching:** FSEvents delivers each change that reaches it
  after its stream starts, and a write made just before can reach it later, more so
  on a busy machine. So on macOS the first cycle's listings record, before the cycle
  reads anything listed, each directory with its entries and each file kept with its
  status (device, inode, mode, size, modification and change times) and, when those
  times are within a timestamp granule (100 ms, or 2 s for times in whole seconds)
  of the session's start, its content hash. For 60 seconds after that cycle, a
  reported path counts as no change only when the cycle listed it and its status is
  the same with settled times, or the file's hash is the same, or the directory
  lists the same entries but for files the session wrote; a batch of only such paths
  starts no cycle. A path the cycle read before listing it (the setup's and the
  languages' files, `ctx.extract`, `ctx.list_dir`, `ctx.glob`,
  `ctx.read_build_file`, a `directive_file`) keeps no hash; a path it did not list,
  or that a later cycle read again (a rename back), always counts; setting the
  session up again ends the rule. inotify (Linux) reports no write made before its
  watch, so there every reported path counts.
- **Rescans:** a watcher can lose events without saying so (macOS FSEvents does
  under heavy I/O). While idle (no cycle running and no change pending in the
  watcher), the task calls `Watch::rescan` every 60 seconds (`--watch=<seconds>`,
  `--watch=no-rescan` for none) and after the machine wakes from sleep, seen as the
  wall clock moving more than two seconds further than the monotonic clock across a
  tick. A rescan reads no file: `DirCache::changed_since` stats each listed directory
  and file (and each `directive_file`), and reports those whose status change time
  (`ctime`, which no tool sets back) is at or after the session's last look at the
  whole tree, less 100 ms for file systems stamping with a coarse clock, or 2 s for a
  time in whole seconds (HFS+, ext3, FAT), plus the entries a changed directory gained or lost
  against its listing; the rescan runs an ordinary cycle with those paths, or
  nothing. Directories the walk leaves out are not looked at, so a file outside the
  listings that a callback reads (`ctx.list_dir` of an excluded directory) is only
  caught by an event. The task reports a rescan's cycle only when it writes files or
  ends otherwise than the cycle before. A rescan is one parallel stat walk:
  with the profiling build, a quiet one takes 0.3 ms on publish-to-bcr (96
  directories) and 20 ms on cockroach (2,804), where a fresh run takes 11 ms and
  468 ms (`orion-parity tier2 watch --bench`).
- **The git index:** the watcher leaves `.git` out, so a cycle and a rescan each stat
  the index and, when it changed, ask git again which files it tracks, as a `git add
  -f` or `git rm --cached` of a file a `.gitignore` matches changes what the walk
  lists (Known differences, "A file git tracks is never left out for a
  `.gitignore`").
- **Modes:** `fix`, `diff` and `print` all mean per cycle what they mean for one
  run, so none is refused with `--watch`. The task prints a line per cycle
  (directories regenerated out of those updated, files written, time) and the
  messages and output that differ from the cycle before.
- **Checks:** `crates/orion-core/tests/watch.rs` drives scripted edits through a
  session and compares each cycle with a fresh run; `orion-parity watch` (in
  `orion/ci.sh`) and `orion-parity tier2 watch` (in the nightly) do the same over
  the tier-1 cases and tier-2 repositories with edits derived from each tree, and
  `tier2 watch --bench N` times a one-file change against a fresh run.

### Merge

Gazelle's `KindInfo` semantics, reimplemented:

- **Matching:** by name and kind, then `match_attrs`, then `match_any`.
- **Attribute sets:** `substitute` attributes; `mergeable` attributes (pre-resolve) and
  `resolve` attributes (post-resolve); `non_empty` for deletion.
- **`# keep`:** on rules, attributes and list entries. One verdict per existing
  attribute decides what the merge does with it, and the same verdict answers the
  ownership query languages ask (`rule.ownership(key, phase)`; see
  [Views of BUILD files](#callbacks)), so the merge and the languages cannot disagree.
- **Edge cases:** `select()` and `list + select` values; empty-rule deletion; squashing.
- **A rule with no name** is matched and judged empty as any other rule of its kind,
  with no special case on its name or on where its kind is loaded from: an empty rule
  of a `match_any` kind whose own name no rule has matches it by kind and deletes it
  when it is empty, and one whose name another rule has matches nothing and leaves it
  (a user whose same-named macro is not the generated kind opts out with `map_kind`
  or `# keep`). Which applies follows the language's name for its empty rule: Go
  names the empty `go_binary` of a directory whose package comes from a proto
  package after the prefix, as Gazelle's package from a proto package has no
  directory (`orion-regressions/go_empty_binary_proto_package`, and its boundary
  `orion-regressions/go_empty_binary_named_like_library`).
- **Selects of resolved values:** a kind's `select_merge` says how the value of a
  `resolve` attribute merges into the existing one after resolution. `"platforms"`
  (the default) is Gazelle's platform-string merge: a list plus selects keyed by OS,
  by architecture and by OS and architecture, a key of no known platform failing
  the merge with a "could not merge expression" error (see Unmergeable values).
  `"any"` is gazelle_cc's
  `ccPlatformStringsExprs` merge: a list plus one select with keys of any kind, each
  merged with its counterpart; an existing value of another shape stays as it is,
  unlogged. Before resolution, and for an attribute only the existing rule has,
  values merge as platform strings whatever the kind says, as in Gazelle, where only
  a value `Resolve` sets carries its own merge.
- **Loads:** fixed from each kind's `loaded_from` plus `map_kind` loads, mapped to
  apparent repo names through `MODULE.bazel`.
- **Kind change:** a step before the merge (`orion_core::kind_change`), for a rule a
  language emits with `change_kind` or `lacks` (see `ctx.targets.add`). Gazelle's merge
  refuses a generated rule whose name an existing rule of another kind has; JS turns
  a `ts_project` with no transpiled sources into a `js_library`, so the core changes
  the existing rule's kind first and reconciles what the new kind does not have.

#### Kind change

For a generated rule with `change_kind` or `lacks`, or an empty rule with
`change_kind`, and the one existing rule of its name, before `map_kind` renames
either:

1. **Does the kind change?** With `change_kind`, when the two merge as different
   kinds: each kind is followed to the end of its `map_kind` chain (the generated
   or empty rule's from its `map_kind_key` when a directive maps the key, a rule
   whose kind changes taking the key too, and an empty rule renamed by that chain
   afterwards; see [Group map_kind](#group-map_kind)), and an existing
   `alias_kind` wrapper is read as the kind it wraps, as the merge matches rules. The
   old kind's merge info is the one the ownership query answers with (the declared
   kind whose chain ends at the existing rule's kind).
2. **Which attributes does the new kind lack?** Those in `lacks`, and on a kind
   change those the old kind merges (before or after resolution) and the new kind
   does not. The core has no rule schemas, so the kinds' merge info stands in for
   them.
3. **Remove what the generator owns.** Each such attribute fares as the ownership
   query's `"kind_change"` answer says, which is what the merge before resolution
   does with an attribute it merges and the generated rule lacks
   (`orion_core::merge::ownership`; a test holds the two together). An owned value
   goes: a list with no entry marked `# keep`, a value marked `# keep` itself (a
   `# keep` line between `=` and the value, which the merge drops with its entries),
   a scalar, a name, a tuple or a dict.
4. **Fail on what the user owns.** A value under an attribute `# keep`, a list with a
   kept entry, or a value the merge can't merge (a `glob()`, a `select()` not keyed
   by platform, a list plus either, two lists) survives; the run fails with an error
   from the generating language naming the rule, the attribute and the reason. The
   step works on a copy of the rule and keeps it only when every value could go, so
   nothing is half-changed, and a failed run writes nothing.
5. **Change the kind.** Then the merge runs as usual with the new kind, and
   `map_kind` renames the rule as it renames every rule.

A rule marked `# keep` skips every step, as the merge skips it: it keeps its kind and
every attribute, nothing is refused, and the generated rule then meets a rule of its
name and another kind, which the merge leaves alone.

Decisions, each taken where the reference and the right result part:

- **A kept rule keeps its kind.** Go's `SetKind` ignores a rule's `# keep`, so
  aspect-gazelle turns a kept `ts_project` into a `js_library` and deletes its
  tsconfig attributes. Parity does not need it (the tier-1 cases with a kept rule
  have `assets`, which both fail on), so Orion respects the keep; a known difference.
- **A kept rule is left alone, values the new kind lacks included.** It keeps its
  kind, so it is no rule of the new kind, and nothing is refused: a kept
  `ts_project` with `declaration` stays as it is (an orion-core e2e test, since
  aspect-gazelle turns it into a `js_library`; see the known differences). JS still
  fails on a kept rule's `assets`, below, as aspect-gazelle does, since tier-1
  parity holds it to that error (`bad_js_library_kept_rule_assets`,
  `orion-regressions/js_kind_change_kept_rule`).
- **The step removes what the merge removes.** One answer, the ownership query's
  `"kind_change"` phase, decides what goes, so the step, the merge and the
  languages that ask cannot disagree: a name such as `tsconfig = TS` goes, as the
  merge drops it (`orion-regressions/js_kind_change_name_tsconfig`).
- **Survivors fail rather than vanish.** aspect-gazelle deletes the tsconfig
  attributes of a former `ts_project` whatever their `# keep` and shape, and leaves
  `isolated_typecheck`, which no `js_library` has, on the rule. Orion treats every
  attribute the new kind lacks alike: owned values go, kept or unmergeable values
  fail the run. Known differences.
- **The unused mapped load stays.** After a mapped `ts_project` becomes a
  `js_library`, its `load` of the mapped kind is left unused, as in Gazelle, whose
  load fixing only touches the files of the kinds in use. Output parity needs it
  (`js_library_mapped_ts_project` expects the load), and an unused load is not an
  error, so Orion matches the reference here rather than recording a difference.
- **Which rules lose `assets` is JS policy.** The core removes what `lacks` names
  from any rule; JS asks for `assets` unless the existing rule is of the kind a
  `map_kind` maps `js_library` to, itself included, which may accept them, as
  aspect-gazelle decides with one `map_kind` step
  (`orion-regressions/js_kind_change_identity_map_kind`). `ctx.map_kind` returns
  `None` for a kind no directive maps, so a kind mapped to itself is told from one
  not mapped. (An `alias_kind` wrapper never gets this far: it collides with the
  target's name, `orion-regressions/js_kind_change_alias_kind`.)
- **JS removes only a plain list of `assets`, and checks it first.** Before the core
  step, JS asks the core whether `assets` survives (`rule.ownership("assets", phase
  = "kind_change")`) and fails with aspect-gazelle's error when it does, or when the
  value is not a plain list: a name, a tuple, a string, a number or `None` could
  hold a file the target still needs, or is a mistake, and the pinned-`srcs` check
  can't read it, so the run fails rather than drop it, as aspect-gazelle does
  (`orion-regressions/js_kind_change_name_assets`, `_scalar_assets`). The merge
  would drop such a value, so this is stricter than the step, never looser. Then the
  pinned-`srcs` check: pinned `srcs` must hold every entry of the removed list
  still one of the target's files (the strict "held" of `pinnedSrcFiles`, read
  structurally), as in aspect-gazelle
  (`orion-regressions/js_kind_change_marked_assets_pinned`). Orion counts the kept
  entries of a list marked `# keep` itself too, since the merge drops them with
  the list; aspect-gazelle counts only the entries not kept, so it drops an
  imported kept entry without an error, where Orion fails: a known difference
  (`orion-regressions/js_kind_change_marked_assets_kept_entry`,
  `js_library_marked_assets_kept_entry`). Last, `js_asset_files` matches on a rule
  that is kept, pins `srcs` or keeps `assets`. The errors come in aspect-gazelle's
  order (`orion-regressions/js_kind_change_glob_assets_asset_files`).

#### Glob values

An extension may generate a `glob()` as an attribute value, which no reference
generator does (aspect-gazelle's Go orion attempted it in aspect-gazelle#471; this
design is the one agreed there): `generate.Glob(include, exclude = [], allow_empty =
False)`, a whole attribute value, written with its patterns sorted and
`allow_empty = True` only when set, so a new rule and a merged one look the same.
`include` must have a pattern, every pattern must be one Bazel accepts (an
`include` pattern holding `?` is not: "wildcard ? forbidden"), and a glob nested in
a list, dict or select fails the callback.

**Ownership.** The question is who owns an existing glob, which the merge reads as
`glob(...)`, `glob(...) + [...]` or `[...] + glob(...)` (any other value holding a
glob, such as a glob plus a `select()`, is one it cannot merge, in every mode). The
root BUILD file's `# aspect:glob_ownership generator` records that a repository has
switched; the core reads it as it reads `format_profile`: from the root BUILD file
only, `# aspect:` only, `generator` its only value, an error elsewhere.

- **Without the directive** an existing glob is the user's: the merge leaves it as
  it is and reports that it could not merge it, as Gazelle does (see Unmergeable
  values), and the ownership query says `kept_by = "value"`.
- **With it**, a glob no `# keep` keeps is the generator's (owned, or partial when
  its list has kept entries). A generated glob the same as the
  existing one (the same `include` and `exclude` in any order, the same
  `exclude_directories`, the same `allow_empty`, a missing one read as `False`)
  keeps the existing call as written, comments and order included; a different one
  replaces it. A generated list, a scalar, no generated value (the attribute not
  generated, or the rule emptied with `ctx.targets.empty`) drops the glob, and the
  rest merges as a list does, so an empty and a non-empty generated list behave the
  same, and an emptied rule whose globs go is deleted. The list part keeps only its
  entries marked `# keep`, in the order the parts had. `# keep` on the attribute is
  how a user claims a glob.
- **The one-hop migration.** The first run over the whole repository with a
  language declared `generates_globs = True`, without the directive, switches it:
  every existing glob value without `# keep` whose value the merge would change at
  all (a different generated glob; the same glob beside a list entry not marked
  `# keep`, or one the glob expands to; a generated list, a dropped attribute or an
  emptied rule) gets `# keep` on its attribute and is otherwise left as written; a
  value the merge leaves as it is (the same glob, alone or beside entries all
  marked `# keep`) gets no mark. Every such value no merge decides gets `# keep`
  too, in an attribute a loaded language's kinds merge: in a rule of a regenerated
  file that no generated or empty rule matched, and in every BUILD file Bazel reads
  that the run does not regenerate (one `# gazelle:exclude` or `.gitignore` leaves
  out of the walk among them). Then the run writes the directive into the root
  BUILD file, after its leading comment blocks, creating the file when there is
  none, in the same emission as every other file. A run over the whole repository
  is one over the root, recursive, with no `--lang` and no `--exclude`; a run over
  some directories never migrates, as marking only some globs and writing the
  directive would hand the others to the generator. A repository never run with
  such a language never gets the directive. The ownership query of a migration
  run answers as without the directive, which is what the run does with every glob
  value it would change or does not decide; the kind-change step does the same, so
  a kept glob fails it as before.

**Correctness the merge holds to.**

- **No duplicate labels.** A kept list entry naming a file the glob part expands to
  goes, since Bazel rejects a label listed twice; an entry naming a missing file, a
  file below a subpackage or a target stays.
- **Lost files are reported.** When the merge changes or removes an owned glob, it
  logs the files the existing glob expands to that the merged value does not hold
  (or, for a glob whose arguments are not literals, that it may lose files), naming
  the position and how to keep the glob.
- **One matcher, Bazel's semantics** (`orion_extract::bazel_glob`), as Bazel's
  `UnixGlob` and `GlobValue` read patterns, checked against Bazel 7.6, 8.4 and
  9.3: `**` a whole segment of zero or more directories; an `include` segment
  without `*` a literal name; any other segment as `UnixGlob.matches` reads it (`*`
  alone matches every name, a name starting with `.` only a segment starting with
  `.`, a segment whose one `*` is first or last a literal suffix or prefix, and any
  other a regular expression in which `*` is a run of bytes and `?` one byte,
  other than a line terminator, `(` and `)` are dropped and every other character,
  `[`, `{` and `\` included, is literal); an `exclude` pattern without a wildcard
  removes that path, and one of the form `<head>**/*<tail>`, with no wildcard in
  either part, every path with that prefix and suffix, names starting with `.`
  included; Bazel's pattern errors, `?` among them in an `include` pattern only
  (an `exclude` pattern is checked only when matched segment by segment). A glob
  expands over the raw directory listing (files `.gitignore` leaves out included,
  as Bazel sees them), stopping at subpackages (a `BUILD` or `BUILD.bazel` file)
  and at directories `.bazelignore` or `REPO.bazel` leave out, following links to
  directories and leaving out dangling links, directories only with
  `exclude_directories = 0`.
  The merge uses the expansion (dropping kept entries, lost files); the index reads
  a glob by path alone, the safe direction ([Index and resolve](#index-and-resolve)).

Decisions, taken without a reference to follow:

- **A language declares that it generates globs** (`generate.language(...,
  generates_globs = True)`), and only such a language may set an attribute its kind
  merges to a `generate.Glob`; the run fails otherwise. The declaration, not what one
  run happens to generate, triggers the migration, so whether a run migrates is
  known before any merge, whatever the driver's stage order and in watch mode.
  Gazelle's Go `data = glob(["testdata/**"])` is in an attribute `go_test` does not
  merge, so Go does not declare it and its output is unchanged.
- **The directive is written only by a run that read every BUILD file, could mark
  every value it had to, and wrote every other file**: one whose walk could not
  list a directory or parse its BUILD file, whose scan of the BUILD files it does
  not regenerate could not read one or found a value to mark in a file it does not
  write (below), or that could not write a file, writes the `# keep` marks it can,
  harmless without the directive, but not the directive. It logs each reason with
  what to do, and a later run over the whole repository writes the directive only
  once none is left:

  ```
  not writing # aspect:glob_ownership generator, so every glob stays the user's:
    the run could not read every BUILD file: fix the errors logged above
    sdk/pkg/BUILD.bazel is /x/sdk/pkg/BUILD.bazel, and the run writes no file outside the repository: add # keep to srcs (line 3) there yourself, or add sdk to .bazelignore
    ro/BUILD.bazel cannot be written (Permission denied (os error 13)): make it writable, add # keep to srcs (line 3) there yourself, or add ro to .bazelignore
  then run again over the whole repository
  ```

  The root BUILD file is emitted last for this.
- **The scan writes no file outside the repository, and none it cannot write.** A
  file whose path, with every link resolved, is outside the repository root, or
  one the run cannot open for writing (checked in every mode, so a diff shows what
  a fix would do), is left as it is; when it holds a value to mark, the run names
  it with the attributes and their lines, withholds the directive, and says to add
  `# keep` there by hand or to add the link that leads out of the repository (for
  a file inside it, its directory) to `.bazelignore`, after which Bazel does not
  read it either. Writing `# keep` into another tree, such as a vendored SDK a
  link points at, would change files the repository does not own, and writing
  the directive without the mark would hand that glob to the generator the next
  time a run regenerates its package. A package the walk itself regenerates through a link `# gazelle:follow`
  names is written as Gazelle writes it.
- **The migration's scan sees the repository as Bazel does**: every directory
  `.bazelignore` and `REPO.bazel` do not leave out, its `BUILD.bazel`, else its
  `BUILD`, whatever `# gazelle:exclude`, `.gitignore` or the languages enabled say,
  since Bazel builds those packages and a later run may regenerate them. It enters
  links to directories, as Bazel reads packages through them (`# gazelle:follow`
  may later give one to the walk), except one that would enter a directory already
  on its path, which Bazel reports as an infinite symlink expansion, and one into a
  Bazel output base (a directory above it holding Bazel's `DO_NOT_BUILD_HERE`).
  Bazel itself skips only links into its execroot, which the `bazel-*` convenience
  links are; it reads a package through a link to anywhere else in an output base
  (checked against Bazel 8.4.2: `//obfoo/q` through a link to
  `<output_base>/foo`, and a link to the output base itself is entered), so the
  scan leaves out a superset of what Bazel does. That is harmless: what Bazel
  keeps there, such as `external/`, is its own and rewritten by it, so a `# keep`
  there would not last, and no run regenerates such a package unless
  `# gazelle:follow` names the link. A file read through links is marked once, at
  its resolved path, and not at all when the run regenerates it. A file Bazel never
  reads is left as it is.
- **A file the scan marks is not reformatted**: it gains only the `# keep`
  comments, each at the end of the value's line, as the formatter prints it, when
  the value ends its line, else on a line of its own above the attribute. A file
  whose marks would not read back as marking the attribute is formatted instead.
- **The scan marks by attribute name**, in a rule of any kind: a value no merge
  decided is marked in every attribute any loaded language's kinds merge, since a
  `map_kind` the run cannot see in a skipped directory may give the rule to a
  language later. A mark the generator never needed is harmless.
- **`?` follows Bazel**: an `include` pattern holding it is an error (the reader
  takes such a glob as one whose expansion is unknown, and `generate.Glob` fails),
  while in an `exclude` pattern it matches one byte, as Bazel's `removeExcludes`
  reads it.
- **A generated glob replaces an owned list in every mode**, keeping the list's
  kept entries it does not hold: the list was the generator's already.
- **Lost files are logged, not refused**: the directive says the generator owns
  the glob; the log names the files so a user can claim it with `# keep`.
- **Watch mode** sets the session up again when the root BUILD file gains or loses
  the directive, so the cycle after a migration runs as the generator's.
- **Bazel's output base, `--deleted_packages` and case-insensitive file systems
  are not modelled** by the expansion; it is exact otherwise.

The `orion-only` parity suite pins these cases (`glob_migration`,
`glob_migration_partial`, `glob_migration_idempotent`,
`glob_migration_no_root_build`, `glob_migration_build_dir`,
`glob_migration_unregenerated`, `glob_migration_unreadable`, `glob_generator`,
`glob_question_mark`) with `test_glob`, a test language
in `orion/parity/languages`; `crates/orion-core/tests/globs.rs` and the merge's unit
tests cover the rest, among them that the merge agrees with the ownership query in
every mode.

#### Group map_kind

A JS source group may map to a kind of its own, which aspect-gazelle's JS does not
do (aspect-gazelle#443, open, proposes it; aspect-gazelle#222, open, proposes a
`js_rule_kind` directive for the same need). JS generates a test group as
`ts_project(testonly = True)`, which compiles the tests but runs nothing, and a
repository's test runner is one of many rules (`jest_test`, a vitest rule, `js_test`
with an `entry_point`), each with its own attributes, so the generator names none.
A plain `map_kind ts_project ...` maps every group at once. With a group mapping, a
repository's own macro, which wraps `ts_project` and its runner, replaces the test
group's rule:

```
# gazelle:map_kind ts_project:{dirname}_tests jest_test //tools:jest.bzl
```

**The core** knows no groups. A `map_kind` key may qualify a kind, `<kind>:<qualifier>`,
when the kind's language declares it with `generate.kind(..., qualified_map_kind = True)`,
as JS declares `ts_project`. The core stores the key as written, with the kind before
the `:` as the replacement's from-kind, so a rule of the replacement kind in a
directory only indexed is read as that kind by the meta-resolver (and so indexed by
its language). A language emits a rule with `map_kind_key = "<kind>:<qualifier>"`
(`ctx.targets.add` and `ctx.targets.empty`), and the core renames it by the key's
chain instead of its kind's, records the replacement for load fixing and the
meta-resolver (the rule's own kind as the from-kind, ahead of the directory's
qualified mappings), and compares kinds with it in the kind-change step. An existing
rule the step changes takes the generated rule's key, so `map_kind` renames the two
alike. A key no directive in effect maps leaves the rule to its kind's mapping. Any
other key, a qualified one of a kind declared without `qualified_map_kind` included,
maps from itself as in Gazelle, so a repository without opted-in keys runs as
before.

**JS** reads `map_kind` directives (it declares the directive besides the core) and
takes those whose key is `ts_project:<group>`, after the directory's own JS
directives, so a group or a naming convention declared below the directive in the
same file counts:

- **The group** is named by its target name where the directive is declared, as
  every JS directive naming a group (`js_visibility`, `js_files`, `js_import`): the
  default groups as `{dirname}` and `{dirname}_tests`, or their names under
  `js_project_naming_convention` and `js_tests_naming_convention`, a custom group by
  its name. The mapping belongs to the group, not the name: it is inherited down the
  tree, a rename below keeps it, and the nearest mapping of the group wins
  (`inherit_renamed`, `renamed_group`). A name no group has where the directive is
  declared fails the run, as for those directives.
- **The `ts_project:<group>` key covers the whole group**, generated as `ts_project`
  or, without transpiled sources, as `js_library` (`js_group`); the macro gets the
  attributes JS generates for either. `js_library:<group>` fails the run, naming the
  key to use.
- **The target** is any kind but one JS generates, which would give a rule another
  kind's shape, except `ts_project`, which resets the group to the plain mappings for
  the subtree (`reset`).
- **Group mapping beats plain mapping** for the group's rules; the plain mapping of
  `ts_project` still applies to the other groups (`combo`), and a plain `map_kind`
  of the group's kind chains on from it, renaming existing rules as for any mapped
  kind (`chain`).
- **The group's rules** are those of its name whose kind is a source kind, as
  before, or one the group's mappings here or above named (an overridden or reset
  one included), or one `map_kind` chains such a kind to. JS takes over their
  `srcs`, kept entries and pinned values included (`keep_attr`), and a group with
  no sources deletes its rule (`now_empty`, `regrouped_all`).
- **Kind changes in both directions** go through the core's kind-change step,
  transactionally: an existing `ts_project`, `js_library` or plainly mapped rule
  becomes the group's kind when a mapping is added (`added`, `from_js_library`), and
  a rule of the kind an overridden or reset mapping named takes the new kind
  (`override`, `reset`), or is deleted when the group has no sources there, through
  `ctx.targets.empty(..., change_kind = True)` (`reset/empty`).
- **`# keep`:** a kept rule keeps its kind and every attribute, as for any kind
  change; the generated rule then meets a rule of its name and another kind, which
  the merge leaves alone (`keep_rule`).
- **Loads** follow the mapping as `map_kind`'s do: the macro's load is added where a
  rule uses it and dropped when the group's rule goes and nothing else uses it
  (`now_empty`, `regrouped_all`), and a load of a source kind no rule uses any more
  goes (`from_js_library`).

Decisions, each taken where #443's design and Orion's core part:

- **`map_kind` syntax, not a JS directive.** #443's syntax, so a repository that
  adopts it in aspect-gazelle runs unchanged, and the rename is what `map_kind` does:
  the core's chain, load fixing, kind info, meta-resolver and kind-change step apply
  as to any mapping. #222's `js_rule_kind` would add a JS kind (`js_test`) whose
  rules_js shape (`entry_point`, `data`) is not the generated one and still need a
  `map_kind`, and would make aspect-gazelle delete hand-written `js_test` rules.
- **No `alias_kind`.** #443 requires (and defaults) `alias_kind <macro> ts_project`,
  so Gazelle merges, indexes and resolves the macro's rules as `ts_project`. Orion's
  core maps the rule by its key, so the merge matches the renamed rule, the
  meta-resolver reads the macro as the generated kind, and an indexed-only directory
  reads it as the key's kind; the directive is neither required nor checked, and one
  a user declares is harmless.
- **No pseudo-kind.** #443 emits a rule of kind `ts_project:<group>` for a new rule
  so Gazelle adds the load, and `ts_project` with the macro's `alias_kind` for an
  existing one. Orion's rule is always the generated kind, renamed by its key.
- **A key naming no group fails where it is declared**, as other JS group
  directives do, where #443 warns at the end of the run about groups no visited
  directory defined; a run of some directories then cannot warn wrongly, and a typo
  fails at once. A mapping for a custom group is declared where the group is.
- **A key that maps two groups fails.** The core keys mappings by the key as
  written, so a directory whose key names another group than the same key does
  above (`{dirname}_unit` as the renamed tests group at the root and a custom group
  below) would replace the mapping of the first group; JS fails the run
  (`js_group_map_kind_key_conflict`).
- **`ts_project` resets** where #443 refuses every built-in kind, so a subtree can
  turn a group mapping off; the other kinds JS generates fail
  (`js_group_map_kind_generated_kind`).
- **Rules of a former group kind are the group's.** A rule of the kind an
  overridden or reset mapping named changes kind rather than failing as a name
  clash (#443 fails), since the directives name that kind as the group's here or
  above. A rule of a kind no mapping of the group here or above names, such as one
  left after its directive is deleted, still fails as a name clash, as a rule of
  any unknown kind of the target's name does. So a repository switches a group's
  kind in place by adding the new mapping after the old one, in the same file
  (`switch`), or by mapping the old kind on with a plain `map_kind` (`chain`), and
  drops the old line once no rule of the old kind is left.
- **The unused load of a former group kind stays**, as the load of a kind
  `map_kind` renamed away does ([Kind change](#kind-change), "The unused mapped load
  stays"): load fixing touches the files of the kinds in use, and no mapping in
  effect names the old macro's file (`override`, `reset`, `chain`).
- **A kind opts in to qualified keys.** Gazelle reads every `map_kind` key as a kind,
  so `map_kind go_library:foo my_go //:go.bzl` maps from a kind no rule has: it
  renames nothing, and the meta-resolver reads a hand-written `my_go` as that kind,
  which no language resolves. Taking the kind before the `:` for every key would
  make such a rule resolve as a `go_library`, which changes reference-matched
  output. A key qualifies a kind only when its language declares the kind with
  `qualified_map_kind = True`, and `ctx.targets` refuses a `map_kind_key` of any
  other kind (`orion-regressions/go_map_kind_qualified_key`).
- **An empty rule that asks for the kind-change step follows the whole chain.**
  Gazelle maps an empty rule by one `map_kind` step, and a generated or existing
  rule by its whole chain. The kind-change step compares the empty rule's kind at
  the end of its chain, and the existing rule it changes is then renamed by the
  whole chain, so an empty rule marked with `change_kind`, or with a key a
  directive maps, follows the whole chain too and matches the rule it is to
  delete; under a plain chain of two steps, one step would leave the emptied rule
  in place, renamed (`js_group_map_kind_plain_chain`). An empty rule marked
  without either takes one step, as in Gazelle.

The `orion-only` suite pins the feature (`js_group_map_kind` and its
`_generated_kind`, `_index`, `_js_library_key`, `_key_conflict`, `_plain_chain` and
`_unknown_group` cases), with JS; `crates/orion-core/tests/e2e.rs`
(`a_map_kind_key_renames_a_rule_by_the_keys_mapping`) holds the core's key handling
with a test language.

### Index and resolve

**The index** maps `(lang, import)` to records carrying:

- a label;
- the transitive closure of embeds;
- an importable flag;
- the providing language.

**One index for every language, keyed by import type.** An import's `lang`
(`generate.Symbol`'s and `generate.Import`'s first argument, Gazelle's
`ImportSpec.Lang`) is a namespace of imports, not the language that indexed the
rule: any language may provide imports of any type, and an import of type `p` finds
the rule of every language that provides `(p, id)`. This is the model of
aspect-gazelle's orion host, which ran every extension as one Gazelle language over
one index and one symbol database, so one extension resolved another's symbols with
no bridge. Gazelle's own languages instead each read only the rules they indexed
(`FindRulesByImport(imp, lang)`), plus what other languages' `CrossResolve` answer.
Orion keeps both models with one flag:

- `ctx.find(lang, imp)` reads the records of every language, but those of another
  language declared with `gazelle_resolution = True`;
- such a language's records are its own: only its own lookups, or one naming it as
  `provider`, read them. The built-in ports of Gazelle and aspect-gazelle languages
  (Go, proto, JS, Python, Kotlin, C/C++, bzl, buf, visibility) declare it, so the
  proto language finds `proto_library` rules and not the `go_proto_library` rules Go
  indexes under the same `proto` imports, as in Gazelle, while every language still
  finds what extension languages provide, as Gazelle's languages found the orion
  host's symbols through its `CrossResolve`;
- `ctx.find(lang, imp, provider = "x")` reads only the records language `x` indexed,
  Gazelle's `FindRulesByImport(imp, "x")`; `ctx.finders` still asks the `find`
  callbacks, which a Gazelle language's `CrossResolve` ports to.

A deferred provider resolves its import through the records its declaring language
reads, so an extension's provider may name another extension's import. A provider
named by label provides an import once beside another language's rule of its label
when lookups read both (`orion-regressions/orion_named_provider_other_language`).
`orion-regressions/orion_port_shared_symbols` is one extension resolving another's
symbols, one through a deferred provider, with no `find` callback.

**Sources of records**, in precedence order:

1. rules in this repo, from `provides` declared at generate time, as the merged rule
   backs them (below), or a language's `imports` hook for existing rules, or, for a
   language declared with `index_with_generate_rules = True`, what its
   `generate_rules` provides in a package the run does not update (below);
2. offline index files, in an Orion format of our own;
3. `find` hooks.

**Indexing a package by running its generator.** aspect-gazelle's orion host indexed
a package it did not update by running the extension's `declare` there and taking,
for each existing rule of an extension's kind, the symbols of the generated rule of
its name and kind; the symbols `add_symbol` declared on the way entered its database
too. An extension ported to `imports` can describe an existing rule, but not what
`ctx.targets.provide` declares, which exists only while generating. A language
declared with `index_with_generate_rules = True` (which needs `generate_rules`) gets
the reference's behaviour: in each package the run indexes but does not update, with
a BUILD file holding a rule of a kind a language not declared with
`gazelle_resolution` indexes (the reference ran `declare` there only when Gazelle
asked it for the imports of a rule of an extension's kind,
`orion-regressions/orion_port_index_by_generating_trigger`), the core calls
`generate_rules` of every such language enabled there,
in run order, each seeing the rules the ones before it generated and no
contributions from below. What they declare with `ctx.targets.provide` is indexed;
an existing rule that a generated rule matches by name and kind (its `map_kind`
undone) is indexed with everything the generated rule provides, as the reference
indexed the generated declaration; the generated rules are dropped, and their
`index_dirs` ignored. An existing rule a language removes or empties there
(`ctx.targets.remove`, `ctx.targets.empty`), that no generated rule matches and that
the merge of an update would delete, `map_kind` applied as there, is not indexed,
since an update would leave no such rule; one `# keep` keeps, or a `non_empty` attribute, still is. Any other
existing rule is indexed through `imports`. A language switched off in the package
is not called (`orion-regressions/orion_port_switch_index`). The cost is a generation in every such package: each call runs
`generate_rules` and whatever extractions it reads, in a run that otherwise only
reads the package's BUILD file, so a partial run over a large repository costs about
what a full one does for those languages. What the callbacks read is recorded, so a
watch cycle generates such a package again only when something it read changed.
`orion-regressions/orion_port_index_by_generating` is a run updating one package
whose output depends on a provider named by label in a package it does not update.

**The index records what a rule holds after the merge**, not what its generator
chose for it. Gazelle indexes each rule of the merged file by calling the language's
`Imports` on it, and its languages read the merged attributes (Go's `importpath`,
Python's `srcs`), so a `# keep` on `srcs` decides what the rule provides. Orion's
`imports` hooks see the merged rule the same way. aspect-gazelle's JS reads the
sources its generator chose, kept in the rule's private data, so a rule whose
`srcs` or `assets` the merge pins is indexed as providing files it lacks, and an
importer depends on a target without the file. Orion's core holds a generated
rule's `provides` to the same standard (`orion_core::provides`):

- A symbol may name the file it comes from, `generate.Symbol(lang, imp, file = ...)`,
  a path relative to the package. Before the merge, the core records the attributes
  of the generated rule that list each such file. After it, the symbol is indexed
  only while one of those attributes of the merged rule may hold the file.
- An attribute the merged rule lacks, or whose value the merge after resolution
  owns (the ownership query's `resolve` state is owned or partial), ends up the
  generated value, so it holds every file listed in it.
- Otherwise the merged value decides. A string or a list holds the files its
  strings name in the package that are regular files the walk lists there: a plain
  path, `:name`, or `//pkg:name` and `//pkg` of this package in the main
  repository, through `+` of lists, parentheses and the branches of a `select()`.
  A `glob()` of string lists holds the files its patterns match and its excludes do
  not. Any other value may hold any file, so its symbols stay: a string naming no
  regular file of the package (a `filegroup` or `js_library`, or a target a macro
  creates under a name of its own, any of which may hold the file) or a label of
  another package or repository, a `+` with a string operand (`"da" + "ta.json"`),
  a name (`SRCS`), another call, or a list entry that is not a string.
- A symbol of no file (a Go import path, a Kotlin package, an orion symbol), or of
  a file the generated rule lists in no attribute, is always indexed. A rule
  marked `# keep` takes no private data from the generated rule, as in Gazelle, so
  it has no `provides` and its `imports` hook indexes it.
- An import none of whose symbols the merged rule backs is recorded as the rule's
  lacking import, with the file and the attributes of the generated rule that list
  it, each with why the merge left its value as it is (the ownership query's
  `kept_by`, or none for an attribute the kind does not merge) and the value. It
  is not indexed; `ctx.find_lacking` finds it, so a language can say which rule
  lacks the file, and what to change, rather than resolve the import elsewhere.

JS names the file of each import path, `declare module` name, `ts_config` source,
`package.json` library and `ts_proto_library` output it declares. Decisions:

- **Index from the merged rule, not the generator.** Where aspect-gazelle's JS
  over-claims, Orion indexes only what the rule holds; known differences.
- **A file only a lacking rule was generated to provide fails validation.** JS
  never falls back to the raw file for it: a `ts_project` or `js_library` `deps`
  is a label list that takes no files, so `//lib:data.json` there fails analysis
  (and loading, when no rule of `lib` references the file), where aspect-gazelle's
  `//lib` at least loads. The import is reported at the importer's
  `js_validate_import_statements` severity, naming the rule and the file:
  `Import "../lib/data.json" from "app/main.ts": //lib's kept srcs don't hold
  data.json; add it to //lib's srcs`. "kept" is said only of an attribute or rule
  marked `# keep`; an attribute kept by a value the merge cannot merge, or that the
  kind does not merge, is named with its value, `[...]` for a list and `glob(...)`
  for a glob: `//lib's srcs glob(...) doesn't hold data.json; make it match
  data.json`. Under `error`, the default, the run fails and
  writes nothing; under `warn` or `off` the import gets no dep. The rule's own
  import of the file is reported the same way, as its source does not build
  without it either. The raw-file fallback for a file no rule was generated to
  provide is the reference's and unchanged, except for an asset or `.json` file of
  another package (see "An asset of another package" in Known differences).
- **A value the core cannot read keeps the generator's symbols.** Dropping them
  for a name or a macro call would leave an import the rule does satisfy
  unresolved, a false negative; keeping them is what the reference does. A
  `glob()` of literal arguments is read, its patterns matched as Bazel matches them
  (see [Glob values](#glob-values)), by the file's path alone: a file below a
  subpackage counts as held, the safe direction, though Bazel's glob stops there.
- **Only an entry naming a regular file is a file.** `:more` in a pinned `srcs`
  may be a `filegroup` holding the file, and `:jsons_files` a target a macro
  creates under a name no rule of the BUILD file has, so an entry naming no regular
  file the walk lists in the package keeps the generator's symbols, as does a label
  of another package or repository. Reading it as a file would drop an import the
  rule does satisfy (`orion-regressions/js_index_pinned_srcs_filegroup` and
  `orion-regressions/js_index_pinned_srcs_macro_target`, which agree with the
  reference).
- **Watch mode and lazy indexing need nothing new.** Which symbols a rule backs is
  a function of the merged rule, its kind and the package's files, all part of what
  the index stage reuses a directory's records by, so an edit of a kept `srcs`, or
  a file added or removed, merges and indexes the directory again; a directory only
  indexed has no generated rules.

**Default resolution chain** for an import placeholder: `resolution` of
`@aspect//generate/resolve.axl`, AXL over Rust's index lookup. Each step is a function a
language may call or replace; a step returns absolute labels, `[]` when the rule
itself provides the import, or None when it does not know the import and the chain
goes on:

1. `resolution.skip`: the language's `skip` callback (e.g. Go's standard library);
2. `resolution.override`: `resolve` and `resolve_regexp` overrides (`ctx.override`).
   A directive matches when it names the import's type (its import language) and
   the resolving language: a language declared with `gazelle_resolution = True`
   answers to its own name only, as a Gazelle language does; any other answers to
   its own name or `orion` first, then to the import's type, which is what the
   three-argument form names, as aspect-gazelle's orion host tried `orion` and then
   the import's provider (`orion-regressions/orion_port_resolve_by_import_type`).
   Gazelle's four-argument form is `resolve <import-lang> <resolving-lang> <imp>
   <label>`;
3. `resolution.index`: the index (`ctx.find`), less self-imports;
4. `resolution.offline`: offline indexes; none are read yet, so it knows nothing;
5. `resolution.finders`: the `find` callbacks of the languages enabled in the
   directory (`ctx.finders`), less self-imports;
6. `resolution.fallback`: the language's `fallback` callback;
7. `resolution.unresolved(ctx, imp, severity)`: reports what nothing resolved as
   `"ignore"` (the default chain's choice), `"info"`, `"warning"`, `"error"`,
   `"failing"` or `"critical"`, which fails the run as a callback's `fail()` does; an
   optional import is never reported.

`resolution.resolve_import(ctx, imp, unresolved = "ignore", ambiguous = "first")`
runs the chain for one placeholder and writes the labels as in the rule's package.
A `multiple` placeholder takes every label of the step that knows it; a single one
takes one, and when that step gives several, `ambiguous` decides: `"first"` (the
default chain's choice) takes the first, a severity reports them and resolves to
nothing. An `ancestor` placeholder tries `<package>/<imp>` for the rule's package
and each of its ancestors, nearest first, then `<imp>` alone, and resolves as the
first candidate a step resolves to a label; `generate.Import` refuses `ancestor`
together with `multiple`. `resolve_value` replaces the placeholders of an attribute
value (inside a list by every label, elsewhere by its one label, a `multiple`
placeholder there resolving to several labels being ambiguous);
`resolve_rule(ctx, rule, unresolved = "ignore", ambiguous = "first")` is the
`resolve` of a language without one, and the core calls it only for rules holding
placeholders. `resolve_value` and `resolve_rule` take `order`: `"resolved"`, the
default, keeps a list's labels where its placeholders stand, in the order the chain
gives them; `"sorted"` writes the list's other values first, as they are, then its
placeholders' labels once each, labels in the rule's package (`:name`) first, then by
repository, package and name, as aspect-gazelle's orion host wrote an extension's
(`orion-regressions/orion_port_sorted_labels`). A language that fails its run on an import nothing or several rules
provide, as aspect-gazelle's orion does, resolves with
`resolution.resolve_rule(ctx, rule, unresolved = "critical", ambiguous = "critical")`.
A language that needs full control supplies `resolve`, and can still call the
library's steps it wants to keep; placeholders left in what its `resolve` sets are
replaced by `resolve_value`.

**A provider that yields to the package's other rules.** With
`js_tsconfig_package_deps`, a package generates a `js_library` named `package_json`
(or `<dir>_package_json`) carrying a `package.json` for the `ts_config` rules of the
packages below it. aspect-gazelle's `Imports` leaves such a library out of the index
when another `ts_project` or `js_library` of its BUILD file lists the same file, so
that `import pkg from "../package.json"` is not ambiguous, and indexes it otherwise.
An `imports` hook sees no other rule of the file, and in a package the run only
indexes, the library is an existing rule indexed through that hook. So JS indexes
every such library under a lookup namespace of its own, `js_package_json`, and its
index lookups try that namespace only when no rule provides the import under `js`.
Only rules of the package list its files, so the answer is aspect-gazelle's
(`orion-regressions/js_package_json_library_partial`, a run that updates only the
packages below).

Whether a BUILD file below that the run does not regenerate already depends on the
library is read from the file the walk found in that directory, as aspect-gazelle's
`fileDependsOn` reads it: `ctx.dir(rel).build_file_name` names it by the
`build_file_name` directives in effect there, which may differ from those of the
package holding the library (`orion-regressions/js_package_json_library_custom_build_name`,
a run with `-r=false` below a `# gazelle:build_file_name BUILD.custom`, and
`js_package_json_library_custom_build_name_js_disabled`, where the directory below
disables JS).

A hand-written library in a package that disables JS or the directive is read from
that package's BUILD file the same way, except at the root, which aspect-gazelle
looks up again by the root's own `build_file_name` directives: a root `BUILD.bazel`
that renames the build file holds no library it can find
(`orion-regressions/js_package_json_library_custom_build_name_root`, and
`..._nonroot` for the same file below the root, which is found).

**JS specifier classes and import identity.** JS classifies each import by its
spelling before any lookup (`_specifier_class` in `js.axl`), and each class has a
resolver chain and lazy-index paths of its own:

- a **file** (`./x`, `../x`, `/x`, a `url()` reference, a relative `js_import`, a
  tsconfig or `package.json` file reference): an override of the path, or of the
  emitted spelling of a relative `./x.ts`, then the index and other languages'
  `find` callbacks, then the tsconfig mappings of the spelling, then the raw file.
  It is never read as an npm package, a Node.js builtin or an ambient module, and
  has no `@types`. Lazy indexing asks for the path and its mappings.
- a **package** (a bare specifier): an override, then the index, then the `find`
  callbacks (npm packages and self-references), then the tsconfig mappings, each a
  file, then a raw file of that name, then a builtin; and its `@types` package or
  `declare module`. Lazy indexing adds the `exports` targets of a self-reference.
- a **subpath import** (`#x`): as a package, through the importing package's
  `imports` field, whose targets lazy indexing asks for.
- a **`nearest`** `js_import`, in each directory from the rule's package up to the
  root: an override of the candidate, checked per candidate, then the index, then
  the raw file.

A tsconfig-mapped or a proto-generated module is not a class: whether a specifier is
mapped or generated is known only by trying, and tsc tries a mapping inside the
resolution of a relative or bare specifier. So each chain includes the tsconfig step
explicitly, and the file and package chains include the proto step (`js_proto
aspect`), the file chain through `find`, the `nearest` one directly, as
aspect-gazelle consults no `find` callback for a `nearest` candidate.

An import's identity is its class, mode, origin and name (`_add_import`), not its
name alone, so a parsed `./jquery` at the root and a parsed `jquery`, or a declared
and a parsed import of one name, stay two imports, each resolved by its own chain.
The statements of one identity merge into one import whatever their order: it comes
from every statement kind any of them is (an import, JSX or a `url()` reference), so
a data file it names is an asset when `js_assets` collects any of those kinds, and it
is optional or types-only only when every statement is. aspect-gazelle keeps the
later statement of one name instead; see the known differences.
Its origin says whether it was parsed from the target's own sources, declared by
`js_import`, or read from a configuration file; only one parsed from the target's own
sources may make a file of the package one of the target's sources: a target that
depends on a file does not contain it.

### `starlark-cst` and `bazel-starlark`

A port of `bazelbuild/buildtools/build` and `tables` (Apache 2.0) to Rust, split in two
crates so the Starlark part stays free of Bazel knowledge. Neither is Orion-specific:
they also serve a buildifier-style formatter and any other tool that reads or rewrites
Starlark without losing comments or layout.

**`starlark-cst`: generic Starlark.**

- Lossless parser: comments as before, suffix and after; line breaks preserved where
  `build.Format` preserves them; source positions kept.
- Concrete syntax tree and generic edits: statements, call arguments, list entries,
  comments.
- Printer with two layout styles, the two that buildtools' printer has: a declarative
  style (one list element per line, as in BUILD files) and the default style (as in
  `.bzl` files). The caller picks the style and may supply print rules for blank lines
  between adjacent statements and for calls printed as written.
- No file names, tables, labels or rewrites.
- Later users outside Orion: a native AXL formatter (`.axl` files in the default style,
  replacing buildifier for AXL) and in-process formatting in `axl-lsp`. buildtools'
  parser already covers AXL's typed parameters and return types.

**`bazel-starlark`: Bazel's dialect.**

- File types (BUILD, WORKSPACE, `MODULE.bazel`, REPO, VENDOR, `.bzl`, other), the
  rewrite pass, labels, and the `MODULE.bazel` statement groupings.
- `format(file)`: rewrite, then print, byte-identical to `build.Format` at the
  profile's buildtools commit.

The references link buildtools' `build` and `tables` packages as a library and call
`build.Format`; none of them runs the buildifier binary, so its lint fixes (`warn`) and
`.buildifier.json` table overrides are out of scope. Gazelle's own attribute ordering
(by `tables.NamePriority`) happens in its rule sync, before `build.Format`. That layer
(rules, attributes, loads, `# keep`, attribute ordering on sync), the counterpart of
Gazelle's `rule` package, lives in `orion-core` on top of `bazel-starlark`.

**Mechanism and policy.** Rust holds the mechanism: the lexer, the parser, comment
attachment, the printer's layout, and each rewrite and statement grouping as a tree
algorithm. Everything `build.Format` keeps as data is policy, in a profile. Keeping up
with buildifier should mostly mean generating a new profile.

- **Mechanism features.** Every behaviour that some synced buildtools commit has and
  another lacks is a named feature, selected independently: `starlark_cst::Feature`
  for the lexer, parser, walk and printer (`type_annotations`, `ellipsis_values`,
  `cast_isinstance`, `walk_type_annotations`, `def_header_comments`,
  `block_trailing_comments`, `clamp_negative_padding`, `header_suffix_comments`,
  `final_param_comments`, `flush_comments_before_dedent`) and
  `bazel_starlark::profile::Feature` for the rewrite pass (`bzl_visibility_sort`).
  Grammar features select generated parser tables: each synced commit whose
  `build/parse.y` differs from the earlier ones' has its own `tables_<commit>.rs`, and
  a combination of grammar features no commit has does not load. No features is
  buildtools 2eb4fccefb52.
- **Profiles.** A profile names its features and holds, as data: the file-name to
  file-type rules (first match wins, on the lowercased base name), each file type's
  layout, the rewrites in order with the file types each runs on, the statement
  groupings each file type keeps together, the calls each file type prints on one line
  exactly when the source did, and buildtools' `tables` values (`IsLabelArg`,
  `LabelDenylist`, `IsSortableListArg`, `SortableDenylist`, `SortableAllowlist`,
  `NamePriority`, `StripLabelLeadingSlashes`, `ShortenAbsoluteLabelsToRelative`,
  `IsModuleOverride`). The schema is the AXL `Profile` and `Tables` records in
  `@aspect//starlark_format/profile.axl`, documented there; `derive(base, name, ...)`
  adapts a profile, for example declaring a macro's attributes sortable or label-typed,
  or replacing a field.
- **Where profiles live.** The formatter is not Orion's, so its profiles are a builtin
  AXL module, `@aspect//starlark_format/`, in the CLI's builtins
  (`crates/aspect-cli/src/builtins/aspect/starlark_format/`): one generated file per
  synced commit, the hand-written `axl` profile, `default.axl` and the index
  `profiles.axl`, which exports them as `profiles` with `DEFAULT`, `derive` and the
  schema. They are the one source of truth.
  `bazel-starlark-profile` evaluates them with starlark-rust and converts a profile
  value into `bazel_starlark::Profile`, checked and frozen once, so formatting a file
  costs no AXL. It also generates `bazel-starlark`'s compiled-in copies
  (`profiles_generated.rs`) from the same files, and its tests fail when they drift;
  that is how `bazel-starlark` stays free of starlark-rust and how the `Buildtools`
  values keep naming their profiles.

**Who gets which profile.**

| User | Profile |
| --- | --- |
| `aspect generate` and other user-facing BUILD formatting | `DEFAULT`: the latest synced buildifier release, `buildifier_v10_2_0` |
| `aspect generate` on a repository whose root BUILD file says `# aspect:format_profile <name>` | that builtin profile, such as `buildtools_2eb4fccefb52` to keep Gazelle v2's formatting; the Orion-only directive is read from the root BUILD file before anything is parsed (`orion_core::config::pinned_profile`), is an error elsewhere, and an unknown name fails the run |
| Orion parity cases | the reference's pinned commit: `buildtools_2eb4fccefb52` for Gazelle v2, `buildtools_eaa4d125b423` for aspect-gazelle |
| The native AXL formatter | `axl`: `DEFAULT`'s generic Starlark formatting, every file the `default` type, no BUILD-file rewrites |
| Rust callers that name no profile | `buildtools_2eb4fccefb52`, the functions without `_with` |

**Syncing a buildtools commit.** `crates/starlark-cst/tools/sync.py <commit or tag>`
(see `crates/starlark-cst/tools/README.md`):

1. records the commit in the ledger `crates/starlark-cst/tools/buildtools.json`, which
   also reviews every upstream commit that touches `build/` or `tables/`: the features
   it added, the profile fields it changed, or why it changes nothing `build.Format`
   does;
2. lists the upstream commits since the last synced one that the ledger does not
   review, with the files they touch;
3. regenerates the parser tables when the grammar changed;
4. builds the `build.Format` oracle at the commit and reads its facts: the `tables`
   values from the linked package, and the policy `build` keeps in code (the rewrite
   registrations, `getFileType`, `formattingMode`, `compactStmt` and the compact calls)
   with `go/ast`, checking the file-type rules against `build.Parse`. A table or
   grouping no profile field covers is listed as uncovered;
5. writes the profile and regenerates the compiled-in copies;
6. settles every formatter set at the commit, a new manifest column, and imports its
   `build/testdata`;
7. runs the corpus test with the new profile and writes its failures in the agent
   loop's groups format (area: formatter).

An upstream commit that adds mechanism needs a new feature, ported in Rust and named
in the ledger, before the profile can enable it. buildifier v10.2.0 (82285db8e1af)
changed mechanism only: `ellipsis_values`, `cast_isinstance`,
`header_suffix_comments`, `final_param_comments` and
`flush_comments_before_dedent`; its policy is eaa4d125's.

**Oracle.**

- Tier 1 is buildtools' own `build/testdata` pairs at each synced commit.
- For every BUILD and `.bzl` file in the corpus, `format(parse(x))` must equal
  `build.Format` of `x`, settled once with a small Go program linking each synced
  buildtools commit. Buildifier with lint off is equivalent at the same commit.
- The references vendor two buildtools commits: `2eb4fcc` (the Gazelle v2 build) and
  `eaa4d125` (aspect-gazelle). They format differently in a few places: REPO, VENDOR
  and `*.build.bazel` files get BUILD layout only at `eaa4d125`, which also adds newer
  syntax (annotated assignments, `type` aliases, generic `def`), moves comments after
  one-line blocks and in multi-line `def` headers, and sorts `visibility([...])` in
  `.bzl` files. Each case uses its reference's profile, and the parity sets run every
  case with every synced commit's profile.
- Real files are mostly formatted already, so seeded mutants of them (layout changes
  and changes the rewrite pass reverts) exercise the rewrite pass and the printer's
  decisions. Both full sets regenerate from pinned sources
  (`orion/parity/buildfile/full.sh`); CI runs the subsets that cover the same
  features, lines, regions and branches of the two crates as the full sets
  (`minimise.py`), plus minimised regressions.
- This is the first target for the agent loop, because the oracle is cheap and exact.

### `orion-extract`

**Registry.** Every kind of extraction has an id and a result schema version, and
`generate.extract.*` names it. A native extractor takes no arguments, but `yaml_document`
takes `strings` or `typed`; a query kind takes
its query (`ast` also its grammar). Adding one is a `Kind` implementation and a line in `Registry::builtin`; the
engine, the cache and the AXL bindings need no change. An extension that declares a
kind this CLI lacks fails to load, naming the kinds it has.

**Query kinds:**

- implemented: `regex` (every match, each with `text`, `groups` and `named`; `^` and
  `$` match at line boundaries), `raw` (the content as a string), and
  `ast(grammar, query)`, a tree-sitter query over the file parsed with a shared
  grammar (below): every match, each with `pattern` (the query pattern's index) and
  `captures` (capture name to the nodes captured, each with `kind`, `text`, `line`,
  `column`, `end_line` and `end_column`, 1-based, columns in bytes), filtered by the
  query's text predicates (`#eq?`, `#match?`, `#any-of?` and their negations);
- planned behind the same interface: JSON (jq), YAML and TOML (yq) queries; until
  then an extension reads the whole document with `jsonc`, `json_document`,
  `yaml_document` or `toml_document` and walks it in AXL;
- each extraction takes a `filter` glob over the file's path relative to its package,
  as orion's query filter is (`*.json` matches the package's own files only, where
  `generation_mode update_only` folds in the files of subdirectories without a BUILD
  file; `**/*.json` matches those too), and a query kind also a `prefilter`, text the
  content must contain, checked first because it is cheap, as in orion.

**Native extractors**, with schemas versioned as part of the API:

| Extractor | Parses | Status |
| --- | --- | --- |
| `go_file` | package clause, imports, build constraints, cgo directives, `go:embed`, `main` | version 1, over the Go grammar, Gazelle's `goFileInfo` ported; checked against Gazelle's own code on 48,000 files |
| `c_preprocess` | includes (quoted or `<...>`, with their lines), the `#include`/`#define`/`#undef`/`#if` tree with conditions as expression records, `main` detection and parse errors, as gazelle_cc's parser reads them; evaluating conditions for a platform's macros is the extension's | version 1, gazelle_cc's own lexer and parser ported byte for byte rather than the shared `cpp` grammar, because gazelle_cc's lexer has quirks a grammar does not reproduce (an unanchored integer pattern reads `#define X -128` as `-12`). Checked against gazelle_cc's own parser (`examples/dump.rs`) on 7,623 files (the gazelle_cc fixtures, the cc tier-2 repositories and the C/C++ files under 256 KB of Go modules): equal on every file, includes, `main`, the tree, macro bodies and error messages alike |
| `js_module` | imports, JSX asset references, `new URL` imports, `declare module` names and syntax errors | version 1, aspect-gazelle's oxc visitor, lifted (see Grammars) |
| `jsonc` | a JSON document with comments and trailing commas, as `goexlib/jsonc` strips them (tsconfig, `package.json`) | version 1, `goexlib/jsonc`'s strip and a strict JSON parser (see Grammars) |
| `json_document` | a strict JSON document, as Go's `encoding/json` accepts one, each object a record of its `[key, value]` entries in file order, a repeated key's every occurrence included, so a reader can decode the keys in turn and fold their case as Go's decoder does, and each number that is not a 64-bit signed integer a record of its text, so a reader tells it from a string (rules_buf's `buf.yaml` in JSON form) | version 3, serde_json with an order-keeping visitor |
| `pnpm_lock` | each project's dependencies of a pnpm lockfile of version 5, 6 or 9 | version 2, reading YAML as `yaml_document` does (every document for version 9) |
| `yaml_document` | a YAML file's first document: dicts, lists, and scalars as their text (None for a null), as Go's `yaml.v2` decodes into string fields (`gazelle_python.yaml`); with `typed = True` (the argument `typed`), scalars with the YAML 1.2 core types aspect-gazelle's `YamlQuery` gave them: yq over `go.yaml.in/yaml/v4` resolves a plain scalar to None, a bool (`true`, `True`, `TRUE` and the `false` spellings), an int or a float and reads the number again from its text (ints in base 10, or hex after `0x`, octal after `0o`, `_` ignored; floats as Go parses them), so a number it cannot read back (`0b101`, `.inf`, `1_0.5`) stays a string, as do quoted and block scalars; `!!str`, `!!int`, `!!float`, `!!bool` and `!!null` tags read the scalar as that type, and a mapping key is its value as Go's `fmt.Sprint` prints it. A float is a Starlark float, and written as an attribute value as Gazelle writes one, `strconv.FormatFloat(f, 'g', -1, 64)` (`1e+06`, `2`) | version 2 on yaml-rust's event parser |
| `toml_document` | a TOML file, untyped: tables as dicts (keys sorted), arrays as lists, strings, integers and booleans typed, floats and dates as their text | version 1 on the `toml` crate (TOML 1.1) |
| `proto_file` | package, imports, string options, services, messages, enums | version 1, Gazelle's scanner ported exactly |
| `python_module` | imports (with `from_module` and whether they sit in an `if TYPE_CHECKING:` block), the plugins module-level `pytest_plugins` assignments declare (string literals evaluated as the plugin evaluates them, without running Python), `if __name__ == "__main__"` detection, comments and whether the tree holds a syntax error, as rules_python's `FileParser` walks the tree | version 2 over the shared `python` grammar (tree-sitter-python 0.25.0, the version rules_python 2.6.0-rc1 pins) |
| `kotlin_file` | package, imports (with `.*` and `as` aliases), top-level `main` detection, top-level declaration names and identifier and syntax errors, as aspect-gazelle's Kotlin parser reads them with its own tree-sitter query | version 2 over the shared `kotlin` grammar (fwcd `6b97885`, the commit aspect-gazelle pins) |
| `starlark_loads` | the top-level `load` statements (`module`, the `symbols` loaded and the `names` bound) and the parse error, as skylib's plugin reads them with buildtools' `ParseBuild` and `WalkOnce` | version 1, on `starlark-cst`; parses with the features of the run's formatting profile, which join the cache key |

A kind's result depends on the content alone unless the kind names the part of the
path it also depends on (`js_module` parses a `.tsx` file differently from a `.ts`
one); that part then joins the cache key.
A file that cannot be read because it is a directory, as a symbolic link the walk
does not follow may be (Bazel's `bazel-<workspace>` link in a workspace named
`foo.go`), is a read error, except for a kind that skips directories: `go_file`
gives no result for one, and the Go extension, which checks with `ctx.list_dir`
only when a source has no result, takes a `.go` directory for no source and logs
a directory with another source extension as unreadable, as Gazelle 2.0.0-beta.3's
`goFileInfo` and `otherFileInfo` do. The aspect-gazelle runner's older core still
takes a `.go` directory for a Go source it cannot read; Orion does not follow it
there.

**Pipeline.** After configuration, the core lists the files each language's source
groups claim in the directories it updates. `ctx.sources.<group>[i].extracted` is
computed when a `generate_rules` callback first reads it, on that callback's worker thread,
through the cache: a struct of the language's results by extract key, each `None`
where the filter or prefilter left the file out or the extraction failed. Listing
`ctx.sources` reads nothing, so a file no callback reads is never read or parsed, as
the references parse only the files they use; generation runs in parallel across
directories, so extraction does too. A failure is an error reported with its
directory when a callback first reads that result, once per file and extraction. In
watch mode each read counts as a read of the file, as `ctx.extract`'s does, so a
change to the file runs again exactly the directories that read it.

**Cache.**

- A result is keyed by blake3 of the file's content (blake3) and the extraction's
  key, which covers the kind's id and version, its arguments and its prefilter. Errors
  and prefilter misses are cached too. A result never goes stale.
- A stat table maps each path to its content hash with its size, modification time
  and inode, so a warm run reads no file whose stat is unchanged. A file modified
  less than two seconds before it was read gets no stat entry (git's "racily clean"
  rule).
- In memory, the tables are split over 64 locks; a cache can serve any number of
  runs, as a watch session does. The CLI keeps one per checkout per process.
- On disk it is one bincode file per checkout:
  `${ASPECT_CLI_CACHE}/orion/extract/<sha256 of the root>/extract.bin`, else under
  `<cache dir>/aspect/orion/extract`, written atomically when a run changed it.
  Saving drops results unused for 30 days and stat entries of deleted files.
- A watch cycle drops the stat entries of the paths that changed, so a write inside
  one timestamp tick cannot hide behind an unchanged stat; otherwise the stat table
  and the content hash decide.

**Grammars: one per language, shared by AST queries.**

- The AXL API sees an extraction's result schema and nothing of how it parses. What
  extensions parse with directly is `generate.extract.ast`, tree-sitter queries over a
  registry of grammars in orion-extract (Go, Python, Kotlin, Java, TypeScript, TSX,
  JavaScript, C, C++, Ruby, Rust, Starlark, JSON and HCL), the same grammars for
  built-in extensions and users' extensions. A file is parsed at most once per
  grammar per run, and the tree is shared by every extraction that reads it.
- A native extractor (`go_file`, `js_module`, `python_module`, `c_preprocess`, ...)
  uses the parser that matches its reference: the shared tree where it does (`go_file`,
  `python_module`), else the reference's own parser or a port of it. `js_module` uses
  oxc, aspect-gazelle's parser; `proto_file` ports Gazelle's regex scanner, quirks
  included; `c_preprocess` ports gazelle_cc's lexer and parser, quirks included; Starlark `load` extraction uses `starlark-cst`, the formatter's own
  lossless parser; `jsonc` keeps `goexlib/jsonc`'s strip in front of a strict JSON
  parser, because the JSON grammar rejects what aspect-gazelle accepts (trailing
  commas, common in `tsconfig.json`; whitespace inside a value that the strip deletes,
  so `[1 2]` reads as `[12]`; a stray `/`, which the strip drops).
- Patched grammars. `typescript` and `tsx` (`0.23.2+orion.1`) are tree-sitter-typescript
  0.23.2, the latest release and unchanged upstream since, with a grammar patch, built
  by `crates/tree-sitter-typescript-orion`. The release cannot parse two constructs
  TypeScript accepts: an import type as a call's or an instantiation's type argument
  (`x<typeof import("a")>()`, `x<import("a").T>()`; elsewhere, such as
  `x<Array<typeof import("a")>>()` or a type annotation, it can), because a static
  precedence picks the expression reading of `import(...)` before the type reading can
  finish; and TypeScript 5's `export type * from "a"` and `export type * as A from
  "a"`. For AST queries the release leaves an `ERROR` node there or, for some
  multi-line type arguments, reads them as comparisons; `js_module` parses with oxc and
  never depended on them.
  - The repository holds the upstream inputs unchanged (each dialect's `grammar.json`
    and `scanner.c`, `common/scanner.h`, the license) and the patch:
    `patches/define-grammar.js.diff` (20 lines of `common/define-grammar.js`: the
    precedences become parse-time conflicts, and `export type` takes `*` and
    `* as`), the source of truth, and the `<dialect>-grammar.json.diff` it yields.
  - The build script applies the `grammar.json` patches and generates both parsers
    with the `tree-sitter-generate` crate matching the runtime (0.25.10, ABI 14), with
    no Node and no committed `parser.c`, then compiles them with the scanners. Cargo
    and Bazel cache the result, so the cost falls on clean builds: about 40 s of
    generation for both dialects, with the generator optimized (a
    `profile.dev.package` override and a `crate.annotation`) and its dependencies not.
  - `check.sh` (development only; git, Node and tree-sitter CLI 0.24.4) checks that
    the vendored files are v0.23.2's, that the JSON patches are what the grammar.js
    diff generates, and that the generated parsers give the released parser's trees
    (every node's kind, field, flags and byte range). Unpatched, they do on all 5,796
    TypeScript and TSX files of the JS fixtures, the tier-2 repositories and a
    `node_modules` of public packages. Patched, on all but 10, each containing one of
    the two constructs where the release leaves an `ERROR` node; the patched parsers
    add no error anywhere.
- Grammars are pinned per API version. A grammar upgrade that changes node types needs
  a new API version. An extraction's cache key covers the versions of the grammars it
  parses with, so an upgrade invalidates its cached results.
- The registry (`orion_extract::grammar`), with the pins, which follow aspect-gazelle's
  tree-sitter module where it has the grammar: `c` 0.24.2, `cpp` 0.23.4, `go` 0.25.0,
  `hcl` 1.2.0, `java` 0.23.5, `javascript` 0.25.0, `json` 0.24.8, `kotlin` (fwcd,
  commit `6b97885`), `python` 0.25.0, `ruby` 0.23.1, `rust` 0.24.2, `starlark` 1.3.0, `tsx` and
  `typescript` 0.23.2 patched (see above), on the tree-sitter 0.25 runtime.
- A file's extractions run over one `Source`, which parses it with a grammar the first
  time one asks for that grammar's tree; native extractors read the same tree
  (`source.tree(grammar)`). Results are cached by content, so a warm run parses nothing.
- Binary size: the grammars' compiled parse tables add about 17 MB to a release binary
  (Kotlin 5.4 MB, C++ 3.5 MB, TypeScript and TSX 2.9 MB, Ruby about 2.1 MB, Rust
  1.1 MB, the rest under 1 MB each, the runtime 0.2 MB).

## Generate language API, version 0

API version 0 is unstable and may change in any commit on the branch. Version 1 is
frozen by Greg before extensions move to their rulesets; that is the one human
checkpoint in the plan.

### Before freezing version 1

Porting the aspect-gazelle orion fixtures surfaced friction in version 0 that should be
fixed before the freeze, since version 1 is add-only:

1. Language names must be identifiers, so extension ids containing `-` cannot carry
   over. Providers do: an import's type is any string, and a `resolve` directive
   matches an extension language's import by its type or by `orion`, as
   aspect-gazelle's did (see [Index and resolve](#index-and-resolve)).
2. Every extension repeats the same strict resolution policy (`resolve_rule` with
   `unresolved`, `ambiguous` and `main_repo`); a language-level policy should replace it.
3. Critical failures print a traceback through library internals, and the prefix runs
   the language name into the message.
4. Indexing existing rules in packages the run does not update needs a hand-written
   `imports` hook; it should have a default. Partly done:
   `generate.language(..., index_with_generate_rules = True)` indexes such a package
   by running `generate_rules` there, as aspect-gazelle did, at the cost of a
   generation in each.
5. `ctx.directives` exists only in `configure`, so "set in this directory" needs a
   `ctx.data` handoff.
6. `ctx.has_file` takes a repository-relative path while `ctx.files` is
   directory-relative.
7. There is no number directive; `generate.directive.bool` is strict and
   `generate.directive.list` splits on whitespace. Done: `generate.directive.int`,
   `generate.directive.lines`, and `generate.directive.bool(true_values = [...])` for
   aspect-gazelle's bool (see Registration).
8. Reading extraction results is awkward: a filtered-out extraction is `None`, AST
   captures need `[0].text`, and `yaml_document` returns scalars as strings. The last
   is done: `yaml_document(typed = True)`.
9. `ctx.targets.add` takes the kind first, unlike the old API; easy to get wrong.
10. `ctx.targets.provide` is documented for files but works for any name. Done: it is
    documented for names of files and targets, labels and deferred imports (item 12).
11. `generate.extract.json`, `yaml` and `toml` constructors exist without registered kinds.
12. Symbols with a concrete label in another package, and deferred symbols resolved in
    the declaring directory's scope, as aspect-gazelle's `add_symbol` with a label or
    an `aspect.Import`. Done: `ctx.targets.provide(provider, symbols)` takes, besides a
    file or target name of the directory, an absolute label or a `generate.Import`, and
    `ctx.find` resolves the deferred providers it meets, so it keeps returning labels
    (see `ctx.find` below; `crates/orion-core/src/lookup.rs`). Decided: a deferred
    provider resolves through the core's fixed chain (a `resolve` directive in the
    declaring directory, then the index as the declaring language reads it, deferred
    providers again), as aspect-gazelle does, not the declaring language's own `resolve` chain;
    a per-language chain can be added later without breaking the API. As in
    aspect-gazelle, an import of one rule takes the rules that provide it, else ranks
    the providers named by label and the deferred ones together, nearest first, and a
    deferred provider's import of one rule that several rules provide fails the run
    (`orion-regressions/orion_deferred_import_nearest` and
    `orion_deferred_import_ambiguous`). Where Orion differs from aspect-gazelle:
    - The single-import fallback to another import language is the language's
      `fallback` callback, as for symbols named by label; aspect-gazelle's resolver
      falls back to any provider type itself.
    - An import whose only providers are deferred ones that resolve to nothing is
      unknown to the index step, so the default chain goes on and, unless optional,
      reports the import itself after the deferred imports; aspect-gazelle reports
      only the deferred imports. A faithful port never shows the difference:
      aspect-gazelle's import errors are fatal, so the ports pass
      `unresolved = "critical"`, under which `ctx.find` fails at the deferred import
      before the chain goes on.
13. `ctx.targets.edit_existing(name, kind, remove)` changed an existing rule's kind and
    deleted attributes whatever their `# keep`, so each language reconciled the rule
    itself. Done: `ctx.targets.add` takes `change_kind` and `lacks`, and the core
    reconciles the rule (see [Kind change](#kind-change)).
14. A library area both evaluation contexts may load. Task code cannot load
    `@aspect//generate/` and a language can load nothing else of `@aspect//`, so a
    helper both want (label and path handling, say) has no shared home. Settle,
    before the freeze, whether to mark an area of pure files (no `ctx`, no state)
    that both resolvers accept, and what checks it to stay pure.

### Stability rules from version 1

- Add-only within a major API version:
  - new keyword arguments get defaults;
  - new ctx fields and result fields may appear;
  - nothing is removed or changes meaning.
- An extension declares `api = N`. The CLI runs the current and previous API versions,
  and refuses newer ones with a clear message.
- `generate.has(feature)` lets an extension probe for optional capabilities.
- `generate.experimental.*` is outside the contract.

### Registration

A module declares its languages in its `MODULE.aspect`, and `aspect generate` runs
those of the root module and of each dependency module the root declares with
`auto_use_generate_languages = True`:

```python
use_generate_language("tools/go.axl", "go", "proto")
```

They run in the **run order**, which decides where new rules land in a BUILD file,
what each language sees as `ctx.other_gen` and `ctx.other_empty`, which
`ctx.set_other_config` values reach it, the order of `fix`, of `ctx.finders` and of
the reports, as Gazelle's language order does:

- **`generate_language_order([...])`** in the root `MODULE.aspect` sets it, by language
  name, and is the recommended single place to state it:

  ```python
  generate_language_order([
      "visibility",
      "proto",
      "go",
      "jest",
  ])
  ```

  It is strict: it names every language the run loads, those of the root and of
  every dependency module whose languages the root uses, exactly once. A language
  it leaves out, a name no such module declares and a name listed twice fail the
  run, which names each and the module and file of each one left out, so Orion
  never guesses where a language runs. Only the root `MODULE.aspect` may call it,
  once; a dependency module's call fails at load.
  A dependency that adds a language therefore fails the run until the root lists it.
  `aspect setup generate` writes it in the Gazelle target's order.
- **Declaration order**, without that call: the root `MODULE.aspect` from top to
  bottom, each `use_generate_language` line where it stands among the `axl_local_dep`
  and `axl_archive_dep` lines, and the languages of each dependency module that sets
  `auto_use_generate_languages`, in its own declaration order, where the dependency
  is declared. The CLI loads only the root's
  dependencies, so a dependency's own dependencies add nothing. A dependency that
  adds a language later runs it at that dependency's place, with no change to the
  root.
- `--lang` and `# aspect:lang` choose which languages run; those chosen run in the
  run order.
- `aspect generate --mode=languages` prints the run order, each language with the
  module and file that declare it, and whether it comes from `generate_language_order`
  or from declaration order. A watch session loads the order with the languages;
  it reads `MODULE.aspect` files once, when it starts.

`use_generate_language` is one of the three `use_*` declarations of a
`MODULE.aspect`, beside `use_task` and `use_feature`, and takes the same path: each
line is a `Use` of the module (`Mod::declare`), its file confined to the module
root, with its place among the module's deps; `Mod::generate_languages` reads the
language declarations from there in declaration order.

A dependency's languages are used only when the root declares it with
`auto_use_generate_languages = True`, the third of the `auto_use_*` flags of
`axl_local_dep` and `axl_archive_dep` beside `auto_use_tasks` and
`auto_use_features` (`AutoUse`), and like them `False` by default:

- The flag takes all of a dependency's languages or none. The root cannot pick one
  language of a dependency instead, as it cannot pick one task: a root
  `use_generate_language` names a file of the root module, and a language file
  cannot load another module's file to re-export it. `--lang` and `# aspect:lang`
  choose what a run runs.
- An auto-used language takes the dependency's place in declaration order. With
  `generate_language_order`, turning the flag on adds languages the call must name,
  and turning it off removes some it must not: either fails the run until the call
  is fixed, as any dependency that adds or removes a language does.
- Without the flag, a dependency's `MODULE.aspect` is not read for its languages: a
  debug line names them when another flag reads the file. A run that fails over a
  name no used module declares, in `generate_language_order` or `--lang`, then
  reads the `MODULE.aspect` of each dependency without the flag and loads its
  languages; for one that declares the name, the error names that dependency and
  says to set the flag. A name none of them declares gets no such hint.
- `aspect setup generate` reads them the same way for a language its target runs
  that no used module declares, and sets the flag itself on the one dependency
  that declares it: `auto_use_generate_languages = True` goes into that
  dependency's `axl_local_dep` or `axl_archive_dep` call in the root
  `MODULE.aspect`, an edit of that call alone
  (`orion_core::gazelle::with_auto_use_generate_languages`), setup reports each
  flag it sets, and the `generate_language_order` it writes counts the
  dependency's languages at its place in declaration order. It never guesses,
  and writes nothing, when two such dependencies declare the language, when the
  flag would add a language another module in use declares too, or when it
  cannot edit the call exactly: no top-level call names the dependency with a
  literal `name` (a macro or loop makes it), arguments not passed by keyword may
  set the flag, the call sets it to a value that is not written out, or the
  edited `MODULE.aspect`, evaluated as the CLI loads it (the module evaluator's
  parser and dialect, stricter than the syntax tree the edit is made on), would
  not load or would change more than that flag. An
  explicit `auto_use_generate_languages = False` stops it too: that is the
  root's choice not to run the dependency's languages, which setup does not
  overturn.
- A language its target runs that no module declares, used or not, `aspect setup
  generate` adds from the languages built into the CLI, the folders of
  `orion/extensions/` (`engine::aspect::generate::release`): it downloads GitHub's
  source archive of the running CLI's release tag once, `v<version>` or, failing
  that, `v<version>-pre`, computes its SHA-512 integrity, reads its top directory
  from its own entries, and appends to the root `MODULE.aspect` one
  `axl_archive_dep(name = "generate_<folder>", urls = [...], integrity = ...,
  strip_prefix = "<top>/orion/extensions/<folder>", auto_use_generate_languages =
  True, dev = True)` per language, in the target's order and spelt as `aspect axl
  add` spells one. `strip_prefix` matches whole path components, so a nested folder
  unpacks alone, under the same confinement as any archive
  (`module::disk_store::unpack`). Setup unpacks each folder that way to load its
  languages, checks the edit as the CLI loads the file (only the appended
  dependencies may change), and the order it writes counts their languages at the
  end of declaration order. It writes nothing, and prints an `axl_local_dep` line
  per language on a checkout at `<aspect-cli>` to add by hand, when the CLI is a
  development build (`0.0.0-dev`, for which it asks GitHub for nothing), when GitHub
  has no archive of either tag, when the download fails, or when the release has no
  folder of the language; it stops too when a folder does not load, does not declare
  its language, or would add one another module declares. The download follows
  HTTPS redirects alone and stops past 256 MiB.
  `ASPECT_TEST_CLI_ARCHIVES_URL` replaces the archives' base URL, for tests that
  serve archives of their own; it must name `localhost` or a loopback address, so
  the variable cannot point setup at code from elsewhere.
- Every line setup adds to the root `MODULE.aspect` or BUILD file ends as the
  file's lines do (`\r\n` when its first line ends so), and setup writes nothing
  to a root `MODULE.aspect` that does not load: it evaluates the file again
  before it plans an edit, since a task may have changed it after the CLI loaded
  it.
- `aspect axl add` writes the flag when the added module's `MODULE.aspect` calls
  `use_generate_language`, and, when the root `MODULE.aspect` has a
  `generate_language_order`, says to add the module's languages to it.
- The builtin `@aspect` module takes everything, as for tasks and features.

Language files are evaluated by the generate engine, not the task runtime: they
get AXL's dialect and base globals, the ones task files start from
(`axl_types::base`), with a `fail` that takes failure codes, but no `ctx.std`,
tasks, traits or features. Their loads reach only `@aspect//generate/api.axl`, the
rest of the `@aspect//generate/` library and `.axl` and `.bzl` files of their own
module (see `.bzl` files below). Any other
`@aspect//` path, `@std//` and `@bazel//` fail as task code, and another module's
file fails naming the module. The task runtime refuses the other way: a task file
or `config.axl` that loads anything under `@aspect//generate/` fails, saying to use
`ctx.aspect.generate`.

```python
load("@aspect//generate/api.axl", "generate")

go = generate.language(
    name = "go",
    api = 0,
    kinds = [
        generate.kind(
            name = "go_library",
            loaded_from = "@rules_go//go:def.bzl",
            match_attrs = ["importpath"],
            non_empty = ["srcs", "deps", "embed"],
            mergeable = ["srcs", "importpath", "embedsrcs", "cgo", "clinkopts", "copts"],
            resolve = ["deps"],
            substitute = ["embed"],
            qualified_map_kind = False,  # True: a map_kind key may qualify the kind
        ),
    ],
    directives = {
        "go_prefix": generate.directive.string(gazelle_prefix = True),
        "go_search": generate.directive.list(args = 2, repeated = True),
        "go_naming_convention": generate.directive.enum(
            ["import", "go_default_library", "import_alias"],
            gazelle_prefix = True,
        ),
    },
    sources = {"go": generate.match.extensions(".go"), "c": generate.match.extensions(".c", ".h", ".s")},
    extract = {"info": generate.extract.go_file(filter = "*.go")},
    configure = _configure,     # optional: derive values into ctx.data
    fix = _fix,                 # optional
    generate_rules = _generate_rules,  # optional
    imports = _imports,         # optional: index existing (hand-written) rules
    resolve = _resolve,         # optional: replaces resolution.resolve_rule
    skip = _is_std,             # optional: imports that need no label
    find = _find,               # optional: cross-language or out-of-index lookup
    fallback = _fallback,       # optional: last resort before "unresolved"
    on_start = None, on_resolve = None, on_finish = None,
    generates_globs = False,    # True: generate_rules may set merged attributes to generate.Glob
    gazelle_resolution = True,  # resolve as a Gazelle language (below)
    index_with_generate_rules = False,  # True: index packages the run does not update with generate_rules
)
```

**Kinds shared across languages.** Several languages of a run may declare one kind,
as several Gazelle languages (`gazelle-tests/same_kind`) and several aspect-gazelle
extensions may. Every rule of the kind, generated or hand-written, merges by the
declarations combined (`KindSpec::combine`), in run order: `match_attrs`,
`non_empty`, `mergeable`, `resolve` and `substitute` are united, a `non_empty` that
one declaration leaves out takes the other's, and `match_any` and
`qualified_map_kind` hold when either sets them. Each language loads the kind from
its own `loaded_from` and `workspace_repo` (the combination's when it gives none),
and a rule no language generated from the last declaration's, as Gazelle loads a
kind from the language that declares it. Two different `select_merge` values are a
conflict, which fails the run when the languages load, naming the kind, both
languages and the file and module of each: ``kind `k` is declared by language `a`
(a.axl of module m) and language `b` (b.axl of module m) with select_merge
"platforms" and "any"; declare it alike in both, or in one of them only``.
aspect-gazelle kept the last registration and warned instead, and Gazelle merges a
generated rule by its own language's declaration alone; the combination writes what
aspect-gazelle writes wherever the later declaration holds the earlier's attributes
(`orion-regressions/orion_port_shared_kind`), and what Gazelle writes where the
declarations share no attribute. A generated rule is indexed and resolved by the
language that generated it, and a hand-written rule of the kind by the last
language to declare it, as Gazelle's resolver maps a kind to one language, or,
in a directory where that language does not run (`lang`, or its switch), by the
last one before it that declares the kind and runs there, when neither is declared
with `gazelle_resolution`, as aspect-gazelle's host indexed it through any
extension enabled in its package. The rule
is indexed once, under that language, and the shared index (see
[Index and resolve](#index-and-resolve)) lets every other language find it, but one
declared with `gazelle_resolution = True`.

`gazelle_resolution = True` makes a language resolve as a Gazelle language does: a
`resolve` or `resolve_regexp` directive matches its imports only when it names the
language as the resolving one, and other languages' `ctx.find` reads its index
records only when it names it as `provider`. The built-in ports of Gazelle and
aspect-gazelle languages set it. Left False, the default for an extension, a
directive also matches when it names `orion` or the import's own type (the
three-argument form), and every language's `ctx.find` reads the language's records,
as aspect-gazelle's orion host ran its extensions (see
[Index and resolve](#index-and-resolve)); as that host did, a rule it generates over
an existing rule of its name and of a kind no such language declares fails the run
with `<lang>/name-clash` (see `ctx.targets.add` under [Callbacks](#callbacks)), and
`# gazelle:` spells its switch too (see The language switch below).
`index_with_generate_rules = True` indexes
each package the run does not update, whose BUILD file has a rule of an extension
language's kind, by running `generate_rules` there; it needs
`generate_rules`, and costs a generation per such package (see
[Index and resolve](#index-and-resolve)).

**Data files.** A table an extension ships, such as cc's index of the headers BCR
modules provide, is a data file rather than a literal in AXL, so a run that never
consults it does not pay to parse and hold it:

```python
_INDEX = generate.data_file("./bzldep_index.json")    # when the module loads

def _resolve(ctx, rule):
    label = _INDEX.json().get(header)            # read and decoded on first call
```

`generate.data_file(path)` is called when the module loads; the path resolves as a load
path does (`./x` and `../x` from the loading file's directory, anything else from the
module root, never outside it), and the file must exist then, though nothing reads it.
The returned `generate.DataFile` is frozen with the module and shared by every worker:
`json()` reads the file and decodes it as `json.decode` does on the first call, from
whichever thread makes it, and every later call in the run returns that frozen value.
The file is listed with the extension files, so watch mode loads the languages again
when it changes.

**Directive types.** `directives = {name: generate.directive.<type>(...)}` declares a
language's directives; `ctx.config.<name>` is the typed value in a directory, its
parent's until a line of the directory sets it, and a value the type refuses is an
`core/invalid-directive` error that leaves the value as it was:

| Constructor | Value |
| --- | --- |
| `string(default = None)` | the last line's value |
| `enum(values, default = None)` | the last line's value, one of `values` |
| `bool(default = False, true_values = None)` | the last line's value read as Go's `strconv.ParseBool` reads one (`1`, `t`, `T`, `true`, `TRUE`, `True` and the false spellings), any other value an error; with `true_values`, true for exactly those values and false for any other, never an error (`true_values = ["true"]` reads aspect-gazelle's bool property, for which `True` is false) |
| `int(default = None)` | the last line's value, a base-10 integer with an optional sign that fits in 64 bits (aspect-gazelle's number property) |
| `list(args = None, repeated = False)` | the last line's value split on whitespace (with `args`, exactly that many items); with `repeated`, every line's list, the parent's first |
| `lines(default = [])` | every line's whole value, one item per line in file order, spaces kept and `""` for a line without a value; a directory's own lines replace the list it inherits (aspect-gazelle's `[]string` property) |

**The language switch.** For every language whose name is not a directive a
language of the run declares (so one that declares a directive of its own name keeps
it), nor one of the core's or the walk's directives (`lang`, `exclude`, ...), the core
reads `# aspect:<name> enabled|disabled`, also under
`# gazelle:` for a language declared without `gazelle_resolution`, as aspect-gazelle
read an extension's switch (Gazelle's own languages define no such directive, so
`# gazelle:go disabled` is reported as one `aspect generate` defines, and ignored): `disabled` turns the
language off in the directory and the directories below, until `enabled` turns it on
again. It reads `true` as `enabled` and `false` as `disabled`, and the four values in
any case (`orion-regressions/orion_port_switch_values`). Where it is off, the language's `configure` does not run (`ctx.data` stays its
parent's) and nor do its `fix`, `generate_rules`, `imports` and `find`: its existing
rules stay as they are. It provides nothing to the index there: no language finds
what it would generate or `ctx.targets.provide` there, nor the existing rules of a
kind it is the last to declare, which it alone indexes where it runs. The exception
is a language declared without `gazelle_resolution`: an existing rule of such a kind
is then indexed by the last language before it that declares the kind, is also
declared without `gazelle_resolution` and runs there (see Kinds shared across
languages). This holds whether the run updates the directory or only indexes it,
with `imports` or with `index_with_generate_rules`, as aspect-gazelle's host indexed
only the extensions enabled in a package (`orion-regressions/orion_port_switch_index`).
The last valid line of a directory wins; any other value is a
`core/invalid-directive` error that leaves the switch as it was and, as every invalid
directive, fails the run only under `--strict` (aspect-gazelle turned the extension
off for any value but `enabled`, `true` and `Enabled` included). A line that continues the name
with a character a directive key cannot hold, `# aspect:<name>.opt x`, is the switch
set to `.opt x` (a key ends at the first such character, as in Gazelle), which
aspect-gazelle read as `disabled`; it is the same error, with a message that says so.
`# aspect:lang` and `--lang` choose the languages a run runs; a language runs in a
directory only when they allow it and its switch is not off there. Languages that
declare their own switch, such as JS, Kotlin and proto, keep its meaning.

**Source groups.** `sources = {group: matcher}` names the groups a language's
`generate_rules` reads as `ctx.sources.<group>`; a matcher claims a directory's files,
by their path relative to the directory, which holds a subdirectory under
`generation_mode update_only`:

| Matcher | Claims |
| --- | --- |
| `generate.match.extensions(".x", ...)` | files whose name ends with one of them |
| `generate.match.files("a", ...)` | files with one of these base names, at any depth |
| `generate.match.paths("a", "sub/b", ...)` | files at exactly one of these paths (aspect-gazelle's `SourceFiles`) |
| `generate.match.globs(*patterns, exclude = [])` | files matching a pattern and no exclude |
| a non-empty list of matchers | files any of them claims (aspect-gazelle's list of filters for a group) |

**`.bzl` files.** A language file may load a `.bzl` file of its own module, by the same
paths as a `.axl` file (`x/y.bzl` from the module root, `./y.bzl` and `../y.bzl` from
the loading file), so constants a repository's Bazel code shares need no copy. It is
evaluated as AXL, with the same dialect and globals, and may load files the same way.
A `.bzl` file may also be named by a Bazel label, as the repository's Bazel code names
it, from a `.axl` file or another `.bzl` file: `//pkg:x.bzl` is `pkg/x.bzl` from the
module root when the module's root is the Bazel repository's (it holds `MODULE.bazel`,
`REPO.bazel`, `WORKSPACE` or `WORKSPACE.bazel`), and `:x.bzl` is `x.bzl` of the loading
file's Bazel package, the nearest directory up to the module root with a BUILD file.
`//pkg:x.bzl` from a module whose root is not the repository's, a label of another
repository (`@repo//...`, `@//...`), and a label of a `.axl` file are refused, saying
why and naming the path form to use (`orion-regressions/orion_port_bzl_constants`).
In a `.bzl` file each of Bazel's own globals AXL lacks (`rule`, `native`, `select`,
`provider`, `attr`, `depset`, `Label`, ...; `orion_axl::loader::BAZEL_GLOBALS`) is a
stand-in that fails only when called, at load time or in a callback, with an error
that names the file, line and column of the call and the global; reading an attribute
gives the stand-in of that attribute (`native.glob`), which fails the same way when
called. So a constants file whose macros call `native` loads for its constants
(`orion-only/bzl_macros`), where aspect-gazelle refused the whole file. Like any file
a language loads, it is listed with the extension files, so watch mode loads the
languages again when it changes.

### Callbacks

**General rules:**

- Every callback is pure with respect to module state, which is frozen.
- State flows only through:
  - `ctx.data`, inherited top-down and writable only in `configure`;
  - generated rules and `provides` declarations, to the index;
  - ancestor contributions, read by ancestors.

- Every callback takes a `ctx`; `imports` and `resolve` take the rule too, `skip`
  and `fallback` the `generate.Import`, and `find` the language asking and a
  `generate.ImportSpec`.
- A callback that fails is a critical error: the run fails and writes nothing.

**`configure(ctx)`**

- Runs in every configured directory, a directory after its parent.
- Reads: `ctx.rel`, `ctx.config` (typed directive values, inherited),
  `ctx.directives` (this directory's directives the language declares, each with
  `.key` and `.value`, in file order), `ctx.bzlmod` (whether the repository builds
  with Bzlmod: Gazelle's `-bzlmod`, by default whether the root has a
  `MODULE.bazel`), `ctx.build_file` (read-only, or `None`),
  `ctx.should_fix` (whether destructive fixes are allowed), `ctx.repos` (the
  repository rules of the repository configuration: Gazelle's `-repo_config` file,
  under Bzlmod by default the `go_deps` configuration rebuilt from `MODULE.bazel`,
  else the WORKSPACE file, with its `# gazelle:repository` directives and the repositories
  of the macros its `# gazelle:repository_macro` directives name, as `generate.Rule`s),
  `ctx.build_file_names` (the names
  a BUILD file may have in the directory, the first naming new ones), `ctx.index`
  (`all`, `lazy` or `none`) and `ctx.repo_root` (the root's absolute path).
- Writes: `ctx.data[...]`, which starts as the parent directory's. What it holds when
  the callback returns is what the directory's other callbacks and its subdirectories
  see. Every other callback gets it frozen, so a write there fails the callback.
- Another language's configuration, as a Gazelle language reads and sets another's
  (rules_buf's sets proto's `strip_import_prefix` at a buf module's root):
  `ctx.other_config(lang)` is language `lang`'s typed directive values as a struct
  (this directory's when `lang` runs earlier, else the values it starts from here),
  or `None` when the run has no language `lang`; `ctx.set_other_config(lang, key,
  value)` sets one of its directives for this directory and those below, as if the
  BUILD file set it before its own lines of `lang`, so they still win. Unlike
  Gazelle, where a language running before the one it sets writes into the parent
  directory's configuration (and so reaches the parent and its later
  subdirectories), a write never leaves the directory's subtree (see
  [Known differences](#known-differences)).
- A directory's data is a frozen layer over its parent's: the core freezes it once
  after `configure`, and every callback of the directory and every directory below it
  shares the values it did not replace, so a large table set at the root exists once
  per run. In `configure` the keys are writable, but an inherited value is frozen:
  replace it (`ctx.data["k"] = ctx.data["k"] + [x]`) rather than change it in place
  (`ctx.data["k"].append(x)` fails at that line).

**Views of BUILD files**

- `ctx.build_file` is a `generate.BuildFile`: `.path`, `.rules` (in file order),
  `.stmt_count` and `.loads` (each `load` with `.name` and `.symbols`).
- A `generate.Rule` has `.kind`, `.name` (empty for a rule without one), `.index` (its
  statement index), `.keep` (whether the rule is marked `# keep`), `.args` (its
  positional arguments, each a plain value or a `generate.Expr` as `rule.attr` gives
  them, such as `go_prefix("example.com/m")`'s) and `.attrs` (attribute names).
  - `rule.attr(key, default = None)` is the plain value of a literal attribute (a
    string, int, `True`, `False`, `None`, or a list, tuple or string-keyed dict of
    literals), and a `generate.Expr` otherwise.
  - `rule.expr(key)` is the attribute's expression verbatim, a `generate.Expr`. Used as an
    attribute value of a generated rule, a `generate.Expr` is copied into the BUILD file
    unchanged, comments included.
  - `rule.private(key, default = None)` is the rule's private data (see below).
  - `rule.ownership(key, phase = "generate")` is the ownership query (see below), or
    `None` when the rule has no attribute `key`.

**The ownership query.** `rule.ownership(key, phase = "generate")` says what one
merge does with an attribute of an existing rule: `phase = "generate"`, the merge
before resolution, of the kind's `mergeable` attributes, `phase = "resolve"`, the
merge after it, of its `resolve` attributes as its `select_merge` says, or
`phase = "kind_change"`, the [kind-change step](#kind-change), which merges an
attribute the new kind lacks as the merge before resolution merges one the generated
rule lacks, whatever the rule's kind merges (never `"unmanaged"`). The core
computes it from the rule's kind info and the same verdict its merge acts on
(`orion_core::merge::ownership`), so no language reads `# keep` comments or works out
from a value's shape or the kind what the merge will do. The kind info is the one the
merge uses: a generated rule's own, else that of the generated rules the merge matches
the rule with. The merge renames every rule to the end of its chain of `map_kind`
replacements and matches an `alias_kind` wrapper with rules of the kind it wraps,
renamed the same way, so a rule answers as the declared kind whose chain ends at the
kind it merges as: with `map_kind ts_project my_ts` and `map_kind my_ts my_ts2`, a
`my_ts` or `my_ts2` rule answers as `ts_project`. A chain that loops renames nothing.
A rule whose kind no declared kind merges as has every attribute unmanaged. In
`configure` and through `ctx.read_build_file`, the directory's `map_kind` and
`alias_kind` are not applied, so a kind is looked up as written. It is a struct of:

- `state`: `"owned"` when the generator manages the value (a generated value replaces
  it, and without one it goes), `"partial"` when it manages the value except its
  entries marked `# keep`, which survive, `"kept"` when the merge leaves the value as
  it is, and `"unmanaged"` when the kind does not merge the attribute in that phase,
  so the merge leaves it as it is whatever it holds: a hand-written `assets` on a
  `js_library`, `deps` before resolution.
- `kept_by`, for a kept value: `"attr"` when the assignment is marked `# keep` (even
  when the rule is too, or the phase does not merge the attribute), `"rule"` when the
  rule is, and `"value"` when neither is but the merge cannot merge the value with a
  generated list. Merging platform strings, that is a `glob()` the user owns (see
  [Glob values](#glob-values)) or another call, a
  `select()` keyed by anything but platforms, a list plus either, or two lists; with
  `select_merge = "any"`, anything but a list plus at most one `select()`, such as a
  name or a list plus a name. `None` otherwise.
- `kept_entries`: the entries marked `# keep` of the value's list and of its
  `select()` branches, in file order, each a plain value or a `generate.Expr` (a label,
  a name or an index expression counts as an entry), whatever the state.

The state is what the merge does when the generated rule has the attribute. Without a
generated value, the merge reads the existing value as `"platforms"` does in either
phase, so only a `resolve` attribute of a `select_merge = "any"` kind can tell the two
apart. Scalars and names such as `SRCS` are owned where the merge merges platform
strings: it replaces them, and drops a name from `[...] + SRCS`. A generated scalar
replaces any value no `# keep` keeps, so a value kept for its shape is kept from
generated lists and selects only. A language may pin more than the merge keeps: JS
pins `srcs` that is not a list expression, as aspect-gazelle's `srcsArePinned` does,
though the merge would replace a name.

Where a `# keep` comment lands follows buildtools, so its position decides what it
marks:

| Written | Marks |
| --- | --- |
| `# keep` on the line above a rule, or `)  # keep` | the rule |
| `x(  # keep` | the first argument (buildtools moves the comment onto it), not the rule |
| `# keep` on the line above `srcs = ...`, `srcs = [...],  # keep`, `srcs = glob([...]),  # keep` | the attribute |
| `srcs = [  # keep` | the list's first entry, not the attribute |
| `"a",  # keep`, `"a",  # keep: <reason>`, `# keep` on the line above an entry | that entry |
| `srcs =`, then `# keep` on a line of its own, then the value | the value itself, which the merge does not honour: the attribute is owned and the merge drops it; for a `mergeable` attribute the generated value comes back without the mark after resolution, and a `resolve` attribute stays out even when a value is generated |

`# keeper` or `# keep it` is no mark. A `generate.Expr`'s `.keep` is whether the
expression itself is marked, Gazelle's `rule.ShouldKeep` on it: Gazelle's Go fix
`migrateLibraryEmbed` reads `rule.expr("library").keep`, the mark on the value, and
moves `library = ":x",  # keep` to `embed` all the same.

**Methods every ctx has.**

- `ctx.apparent_name(module)` is the apparent name `MODULE.bazel` gives a module, or
  `""` when it has no `bazel_dep` on it.
- `ctx.extract(key, path)` (in `configure`, `generate_rules` and the callbacks of a rule)
  runs the language's extraction `key` on any repository file
  through the extraction cache, whatever its filter: the result, or `None` when the
  file does not exist. It is how a language reads files outside its source groups,
  such as JS's `tsconfig.json` chain, `package.json` files and pnpm lockfile.
- `ctx.has_file(path)` (in the same callbacks) is whether the walk lists the regular
  file `path`, listing the directories on the way when the walk has not (as
  aspect-gazelle's `WalkHasPath`), so a file the walk leaves out does not count,
  nor one below a directory whose listing failed (a BUILD file that does not parse).
- `ctx.report(severity, message, path = None, code = None, plain = False)` reports a message (see
  Errors). `path`, relative to the repository root (`""` for the root), names the
  file or directory it is about; the message is printed after that path made
  absolute, as Gazelle prints a file's path. `code` names the message's cause with
  a failure code, or a list of them for a message that joins several; a coded
  `info` or `warning` message is a diagnostic (see Errors), so a line that mirrors
  one a reference logs, such as gazelle_cc's `could not find a library providing
  header` under `cc_unresolved_deps warn`, carries the code of its cause.
  `plain = True` writes an `info` message as `print()` writes a line, the message
  alone, with no log prefix and no path before it, for a line the reference writes
  straight to stderr rather than through its logger (aspect-gazelle's `Warning:
  Failed to validate dependencies`, a JS file's `syntax error`), while it keeps its
  code and what it is about. What a callback prints and reports keeps its order.
- In `configure` and `generate_rules`, `ctx.list_dir(rel)` (a directory's `files` and
  `dirs`, sorted, a symbolic link counting as a file, or `None`) and
  `ctx.read_build_file(path)` (a BUILD file as a `generate.BuildFile`, or `None`) read
  the file system as it is, without the walk's exclusions, for references that read
  it that way. Unlike `ctx.dir`, they see what `exclude` leaves out: Gazelle's Go
  language embeds an excluded directory's files that `//go:embed` patterns match,
  and detects the naming convention from the BUILD files below the root, and
  rules_python's `os.Stat` checks for `.pyi`, `__init__.py` and `conftest.py`
  files see them however the walk fares.

**Helpers.** `generate.glob.matches(pattern, path)` and `generate.glob.valid(pattern)` match
doublestar globs as Gazelle does. A `generate.Expr` has `.source`, `.literal` (its plain
value when it is a literal), `.list` (the entries of a list expression, each a plain
value or a `generate.Expr`, as Gazelle reads a `*bzl.ListExpr` whatever its entries),
`.glob` (`patterns` and `excludes` of a `glob(...)` call, as Gazelle's
`rule.ParseGlobExpr` reads them), `.concat` (the operands of a `+`), `.paren` (the
expression inside parentheses) and `.keep`
(whether the expression itself is marked `# keep`; see the ownership query).

**`generate_rules(ctx)`**

- Reads:
  - `ctx.rel`, `ctx.repo_name` (the `module` or `workspace` name, or `""`),
    `ctx.main_repo_names` (the names a label may give the main repository after a
    single `@`: the root module's `repo_name`, else its `name`, and the `workspace`
    name of `WORKSPACE.bzlmod` when it exists, else of the WORKSPACE file, unless a
    repository of the `MODULE.bazel` files takes it),
    `ctx.dir_name` (the directory's base name, and the repository root directory's
    own name at the root, as Gazelle languages name rules after `filepath.Base(args.Dir)`),
    `ctx.config`, `ctx.data`;
  - `ctx.files` (`regular`, `subdirs`, `generated`, and `build_file_name`: the name
    of the directory's BUILD file as the walk found it, or `None`);
  - `ctx.sources.<group>`, each a source with `.path` and `.extracted`, computed
    when first read (see `orion-extract`);
  - `ctx.build_file` (read-only);
  - `ctx.other_gen` and `ctx.other_empty`: the rules languages earlier in the run
    generated and marked empty in this directory, as `generate.Rule`s with their private
    data;
  - `ctx.match(kind, name, attrs = {})`: the rule of `ctx.build_file` a generated rule
    would merge into, as the merge matches (name and kind, then `match_attrs`, then
    `match_any`), or `None`. A language that names its rule after the existing one,
    as Gazelle's proto does, makes the name other languages see the final one;
  - `ctx.map_kind(kind)`: the kind a `map_kind` directive in effect maps a kind to,
    or `None` when none maps it; `kind` may be a qualified key such as
    `ts_project:{dirname}_tests` (see [Group map_kind](#group-map_kind));
  - `ctx.alias_kind(kind)`: the kind an `alias_kind` directive in effect declares
    `kind` a wrapper of, or `None`, for a language that checks an existing rule's
    kind itself, as rules_python's `kindMatches` does;
  - `ctx.dir(rel, ignore_errors = False)`: another directory's files as the walk
    lists them, listing the directories on the way when the walk has not (as
    `ctx.has_file` does): a struct with `regular`, `subdirs`, `generated` and
    `build_file_name` like `ctx.files`, or `None` for a directory the walk leaves out or that does not
    exist, and, as Gazelle's `GetDirInfo` fails, for one whose listing or whose
    ancestor's listing hit an error (a BUILD file that does not parse) unless
    `ignore_errors`. Its files' extraction results come through `ctx.extract`. Go
    reads whether `testdata` is empty with it; rules_python's `project` generation
    mode walks the subdirectories of a package with `ignore_errors`, as its
    `filepath.WalkDir` does;
  - `ctx.glob(include, exclude = [])`: the files Bazel's `glob()` with these
    patterns expands to in the directory's package, by path from it, sorted, as
    Bazel expands it (`orion_extract::bazel_glob`): the file system as it is, a
    gitignored or excluded file included, through subdirectories with no `BUILD`
    or `BUILD.bazel` file, not entering a subpackage or a directory
    `.bazelignore` leaves out; `None` when a pattern is one Bazel rejects. The
    callbacks of a rule have it too, for the rule's package. JS reads what a
    hand-written rule's `glob()` holds with it. A cycle of a watch session counts
    each directory the expansion read;
  - `ctx.contributions(key)`: what the language's `generate_rules` contributed under `key`
    in directories below, as structs with `rel` (the contributing directory) and
    `value`, ordered by `rel`, then by call;
  - `ctx.generates_rules(rel)`: whether a language generated a rule in directory
    `rel`, which must be below this one. Directories generate after every directory
    below them, so the answer is final. Such a directory is a package once the run
    writes, as is one with a BUILD file (`ctx.dir(rel).build_file_name`), since the
    run writes a BUILD file wherever it generates a rule; JS asks both to tell the
    subdirectories of a package from subpackages. A cycle of a watch session that
    reads back a BUILD file it created answers alike, where whether the run creates
    the file would not.
- Emits:
  - `ctx.targets.add(kind, name, attrs, provides = [...], insert_at = None, private = {}, change_kind = False, lacks = [], map_kind_key = None)`.
    - `name` may be empty, for a rule without one, such as `package`.
    - `kind` is any kind. One the language or another language of the run declares
      merges and loads as declared (as a Gazelle language may generate any kind of
      the binary; see [Kinds shared across languages](#registration)); a generic
      kind of the core (`alias`, `filegroup`) as Gazelle's generic kinds; any other
      as Gazelle and aspect-gazelle merge a kind they have no information for: no
      load is added, no attribute is mergeable, so an existing rule keeps its
      values and gains the attributes it lacks, and no merge deletes it
      (`orion-regressions/orion_port_undeclared_kind`). The emitting language
      resolves the rule, whatever its kind; aspect-gazelle dropped the imports of a
      rule of a kind no extension registered without a word. It is indexed by its
      `provides`, a symbol naming a `file` only while the merged rule holds the
      file (see [Index and resolve](#index-and-resolve)), or without them through the
      `imports` hook of the emitting language when it declares the kind, else of
      the last language that declares it, as Gazelle indexes a rule by its kind.
    - Attribute values are bools, ints, floats (written as Gazelle writes a float;
      an infinite or NaN one fails), strings, lists, string-keyed dicts,
      `generate.Expr` values, `generate.Import(...)` placeholders, `generate.Select(branches)`
      (a `select`; `+` concatenates it with lists and other selects, written as
      Gazelle writes its platform-specific values: keys sorted, `//conditions:default`
      last, a leading list one entry per line) and
      `generate.Glob(include, exclude = [], allow_empty = False)`, a whole attribute
      value only, for an attribute the kind merges only from a language declared with
      `generates_globs = True` (see [Glob values](#glob-values)).
      A `generate.Source` (from `ctx.sources`), alone, in a list or as a dict value,
      is written as its path from the package, as aspect-gazelle writes a source
      (`orion-regressions/orion_port_source_attrs`); in `private` data too, though
      not as a `ctx.contribute` value.
      `None` leaves the attribute out, and a `None` value in a dict leaves its
      entry out, where aspect-gazelle panicked (`type not supported: <nil>`). An
      empty list is written `[]`, where aspect-gazelle left the attribute out, and
      an empty dict over two lines, `{` and `}`, as both write it
      (`orion-regressions/orion_port_empty_dict`).
      An attribute holding `generate.Import` placeholders is resolved whether or not
      the kind declares it a resolve attribute; a new rule takes the resolved value,
      and an existing rule takes it where the kind merges the attribute and keeps
      its own value where it does not, as aspect-gazelle wrote them for a kind an
      extension registered (`orion-regressions/orion_port_imports_in_plain_attr`).
      A `name` key in `attrs` is written as the rule's `name`, as aspect-gazelle
      wrote it: the same name changes nothing, another one renames the rule
      (`orion-regressions/orion_port_name_in_attrs`).
    - A rule whose name the first existing rule of that name in the BUILD file holds
      with a kind the merge does not match it with (`map_kind` and `alias_kind`
      applied) and that no language declared without `gazelle_resolution` declares
      fails the run: a critical `<lang>/name-clash` error, ``failed to generate
      target "//p:lib" of kind "tool": a target of kind "filegroup" with the same
      name already exists; rename one of them``, as aspect-gazelle's host refused an
      extension's rule (`orion-regressions/orion_port_name_clash`), also when
      `index_with_generate_rules` runs `generate_rules` only to index. Where a
      language declared without `gazelle_resolution` declares the kind, and for a
      language declared with it, the merge leaves the existing rule as it is and
      drops the generated one, as Gazelle's merge does; `change_kind` and `lacks`
      take the rule to the kind-change step instead. Two generated rules of one name
      that the merge appends are `<lang>/duplicate-rule` (see
      [Known differences](#known-differences)).
    - `insert_at` places a rule that matches no existing rule before that statement of
      the BUILD file instead of at its end.
    - `private` is the rule's private data.
    - `change_kind`: an existing rule of the same name that merges as another kind
      takes `kind` instead of the merge refusing it, and loses the values of the
      attributes the old kind merges and `kind` does not; see
      [Kind change](#kind-change). A rule marked `# keep` is left as it is.
    - `lacks`: attributes `kind` does not have, whose values the existing rule of the
      same name loses before the merge, with or without a kind change. A value the
      merge would keep (`rule.ownership(key, phase = "kind_change")` is not
      `"owned"`) fails the run instead.
    - `map_kind_key`: the `map_kind` key the core renames the rule by in place of
      its kind, such as `ts_project:{dirname}_tests`, its chain followed as a
      kind's. The key must qualify a kind the language declares with
      `qualified_map_kind`; a key no directive in effect maps leaves the rule to its
      kind's mapping. The kind-change step compares kinds with the rule renamed so, and an
      existing rule whose kind it changes takes the key too. See
      [Group map_kind](#group-map_kind).
  - `ctx.targets.empty(kind, name, map_kind_key = None, change_kind = False)`. A rule
    may be both emitted and marked empty: the existing rule is emptied first, then
    the emitted one merges, as in Gazelle. `map_kind_key` renames the empty rule as
    it renames an emitted one; with `change_kind`, an existing rule of the name that
    merges as another kind takes the empty rule's kind and key first, through the
    kind-change step, so the merge can empty it. An empty rule marked with
    `change_kind`, or with a key a directive maps, follows its whole `map_kind`
    chain, as an emitted one does; any other takes one step, as in Gazelle.
    The kind may be any kind, as for `ctx.targets.add`. An empty rule of an
    `alias_kind` wrapper's kind decides whether the rule it empties is left empty
    by the info of the kind the wrapper wraps, as Gazelle's merge does.
  - `ctx.targets.remove(name, kind = None)`: aspect-gazelle's removal, by the model
    of its merge, Gazelle's on a kind table that held only the kinds its languages
    declared. When the directory's BUILD file has a rule named `name`, the first one
    is marked empty (`ctx.targets.empty`) as a rule of `kind`, or of its own kind as
    the file spells it when `kind` is `None`; without a BUILD file or such a rule it
    does nothing. The mark takes one `map_kind` step, as Gazelle maps an empty rule,
    and matches the file's rule of the name only when that rule's kind, its whole
    chain applied, or the kind its `alias_kind` wrapper wraps, is the mark's: a rule
    of another kind stays, and so does a rule of a kind the chain maps past the
    mark's. The merge then uses the kind info
    aspect-gazelle's merge used: that of the kind the directory last mapped to the
    mark's kind, by a generated, existing or marked rule, when it mapped one there,
    else that of the mark's kind, and none for a kind no language declares,
    `filegroup` and `alias` included, though the core knows both. It clears the
    info's `mergeable` attributes, and after resolution its `resolve` ones, and
    deletes the rule unless it is marked `# keep` or keeps one of the info's
    `non_empty` attributes. Without info nothing is cleared, and without info or
    with info that leaves `non_empty` unset the rule stays, but for a `filegroup`
    without `srcs` or an `alias` without `actual`, which goes, as Gazelle's
    `IsEmpty` falls back to its generic kinds by the rule's kind, `map_kind`
    applied. Whether a rule of an `alias_kind` wrapper is left empty is decided by
    that info of the kind it wraps, as in Gazelle's merge, so a removal by the
    wrapper's own kind deletes a wrapper without that info's `non_empty`
    attributes and keeps one of a wrapped kind with no info, such as a `filegroup`
    no language declares. So a rule of a kind none declares stays unless it is such
    a `filegroup`, `alias` or wrapper; a rule of a `map_kind` target is emptied only
    where the directory last maps a rule of a declared kind to that target; and a
    declared kind with `non_empty = []` loses every rule it removes, as
    aspect-gazelle's did for a kind registered without `NonEmptyAttrs`
    (`orion-regressions/orion_port_remove_matrix` crosses the kinds, attributes,
    `map_kind` and `alias_kind` shapes and both forms;
    `orion-regressions/orion_port_remove_matrix_declared` declares `filegroup` and
    `alias`; `orion-regressions/orion_port_remove_core_kinds`,
    `orion-regressions/orion_port_remove_declared_core_kinds` and
    `orion-regressions/orion_port_remove_mapped_kind` pin earlier cases). A rule
    the merge keeps carries no trace of the removal: Gazelle's merge gives it the
    empty rule's private attributes, which are none, so it is indexed, and marked
    in a glob migration, as a rule nothing touched. A rule the callback adds under
    the name after removing it replaces the old one, at the end of the file, but
    for a rule of another kind over one whose kind only languages declared with
    `gazelle_resolution`, or none, declare, which is a name clash as for
    `ctx.targets.add`: the removal does not change what the check sees. An empty
    name fails (`orion-regressions/orion_port_rule_removal`). In a package indexed
    by generating (`index_with_generate_rules`), a rule the merge of an update would
    delete so is not indexed: the marks go through the same `map_kind` step and
    merge on a copy of the BUILD file.
  - `ctx.targets.provide(provider, provides)`: indexes `provider` as providing
    `provides`. Nothing reaches the BUILD file. `provider` is the name of a file or
    target of the directory (a name starting with `@` but holding no `//`, such as
    `@icons/logo.svg`, is a file), an absolute label (`//pkg:name`,
    `@repo//pkg:name`) of a target in any package, or a `generate.Import`: a deferred
    provider, which provides whatever that import resolves to, resolved once in the
    declaring directory's scope and the same for every importer (see `ctx.find`). An
    import of one rule takes the rules that provide it before any provider declared
    so. A provider named by label is found once with a rule of its label, as the
    rule, and neither replaces the other's imports. JS indexes every file by the paths
    it can be imported as, under its own import language, so a raw file reference
    resolves to the file's label.
  - `ctx.index_dirs(rels)`: directories, relative to the repository root, whose
    rules resolution needs indexed, as Gazelle's `RelsToIndex`. When the run indexes
    (`--index=lazy` or `all`), each one not visited is visited with its parents and
    indexed; its subdirectories are not. Proto's `proto_search` asks this way, and JS
    for its imports, as aspect-gazelle's `RelsToIndex`.
  - `ctx.contribute(ancestor_rel, key, value)`: a value for directory `ancestor_rel`,
    above this one, whose `generate_rules` reads it with `ctx.contributions(key)`; Go
    records its packages this way, for `testdata` and `//go:embed` in the directories
    above.

**`fix(ctx)`**

- Runs in each updated directory with a BUILD file, every language in run order,
  before any language generates there; generation sees the fixed file. Only
  destructive fixes need `ctx.should_fix`.
- Reads `ctx.rel`, `ctx.config`, `ctx.data` and `ctx.should_fix`; `ctx.build_file`
  is editable:
  - its rules: `rule.delete()`, `rule.set_kind(kind)`, `rule.set_attr(key, value)`
    and `rule.del_attr(key)`, and the expression-level fixes of Gazelle's `rule`
    package: `rule.flatten_attr(key)` (`FlattenExpr`: a list plus platform
    `select()`s of strings made one sorted list, comments merged) and
    `rule.squash_into(dst)` (`SquashRules`: the rule merged into `dst`, another rule
    of the file, and deleted; when a value cannot be squashed the run logs it and
    neither rule changes);
  - its loads, each a `generate.Load` (`.name`, `.symbols`, `.index`):
    `load.delete()`, `load.add(symbol)` and `load.remove(symbol)`;
  - `ctx.build_file.add_load(name, symbols, index = ...)` inserts a load before
    statement `index`.
- Edits apply as Gazelle's `rule.File` applies them: a deleted statement goes and
  an inserted one goes before the statement at its index. Outside `fix`, a BUILD
  file and its rules and loads are read-only.
- A deleted statement, whether a fix, the merge (an empty rule) or load fixing (a
  load nothing uses) deletes it, leaves the directive comments before and after it
  in its place as a comment block, as Gazelle 2.0.0-beta.3 does, since they still
  apply to the file; its other comments go with it. `# aspect:` directives stay too,
  which Gazelle does not read. Under `aspect_gazelle` the directives go with the
  statement, as in Gazelle v1 (`orion-regressions/go_delete_keeps_directives`).

**`imports(ctx, rule)`**

- Returns `generate.Indexed(imports = [generate.ImportSpec(lang, imp)], embeds = [...],
  importable = ...)` for a rule of one of the language's kinds, or `None` when the rule
  cannot be imported.
- `ctx` has `.rel`, `.config`, `.data`, `.label` (the rule's label) and `.files` (the
  regular files of its package, so a `glob()` in `srcs` can be expanded), and
  `ctx.dir(rel)` and `ctx.glob(include, exclude = [])` as `generate_rules` has them, which
  gazelle_cc's expansion of a `glob()` in `hdrs` and JS's of one in `srcs` read the
  package's subdirectories with. A generated rule that declares
  `provides` is indexed by them, without a call, and so is an existing rule a
  language declared with `index_with_generate_rules` matches by generating (see
  [Index and resolve](#index-and-resolve)).

**`resolve(ctx, rule)`**

- Sets resolve attributes on a generated rule with `rule.set_attr(key, value)`; `rule`
  holds the attributes `generate_rules` gave it, placeholders included, and its private
  data. Without the callback, the default chain replaces the rule's placeholders.
  Setting an attribute to `None` or `[]` removes it.
- `ctx` is a `generate.RuleContext`: `.rel`, `.config`, `.data`, `.label`, `.files`,
  `ctx.dir(rel)` and `.language` (the language's `.name` and its `.skip` and
  `.fallback` callbacks, or None), with the primitives the chain's steps are built
  on as methods, so a
  language can put its own steps between them (Gazelle's proto checks its known
  imports after the overrides and before the index):
  - `ctx.override(lang, imp)`: the label a `resolve` or `resolve_regexp` directive in
    effect gives import `imp` of type `lang` from this language's rules, or `None`: one
    naming this language as the resolving one, or, unless the language declares
    `gazelle_resolution`, one naming `orion`, then one naming `lang` (the
    three-argument form);
  - `ctx.find(lang, imp, provider = None, multiple = True, unresolved = "ignore")`:
    the indexed rules that provide import `imp` of type `lang`: those of every
    language but another language declaring `gazelle_resolution`, or those language
    `provider` indexed (see [Index and resolve](#index-and-resolve)), as
    `generate.FindResult`s with `.label`, `.embeds` and `.self_import` (the rule being
    resolved, or one embedding it). JS finds `proto_library` rules with
    `provider = "proto"`. A deferred provider it meets is replaced by the rules its
    import resolves to, resolved by the core's fixed chain in the declaring
    directory: a `resolve` directive in effect there, as the declaring language
    matches them, then the index as the declaring language reads it, where deferred
    providers are resolved again (an `ancestor` import walks
    up from the declaring directory). With `multiple`, every provider counts, each
    label once. Without, the rules that provide the import win when there are any;
    otherwise the providers `ctx.targets.provide` declared, by label or deferred,
    rank nearest first, as aspect-gazelle ranks its `add_symbol` entries: those in the
    rule's package or above (a deferred provider's declaring package, or the package
    of the label named), deepest first, then the rest, each rank in index order. The
    first that gives any rule gives the result: a label gives itself, a deferred
    provider every rule it resolves to; one that resolves to nothing is passed over,
    and one that resolves only to the rule being resolved gives it, so the import
    resolves to nothing. A deferred provider's import that nothing provides, unless
    optional, is reported with severity `unresolved` (for a lookup of one rule only
    when no provider gives a rule; `"critical"` fails the call). An import cycle
    through deferred providers fails the call, naming the chain, and so does a
    deferred provider's import of one rule that several rules provide, naming them,
    whatever the importer does with several rules. The default chain's
    index step passes the import's `multiple` and the caller's `unresolved`, or
    `"ignore"` for an optional import;
  - `ctx.find_lacking(lang, imp, provider = None)`: the generated rules, of the
    languages `ctx.find` reads or of `provider`, declared to provide the import through a file
    (`generate.Symbol(..., file = ...)`) that the rule, as merged, lacks in every
    attribute the generated rule lists it in (see
    [Index and resolve](#index-and-resolve)), as `generate.FindResult`s with `.lacks`,
    the file, and `.lacks_in`, those attributes, each a struct of `attr`, `kept_by`
    (`"attr"`, `"rule"` or `"value"`, as `rule.ownership` says, or None when the
    kind does not merge the attribute) and `value`, the merged value as a
    `generate.Expr`. JS reports an import of such a file, saying why the rule lacks
    it, rather than resolving it to the raw file;
  - `ctx.finders(lang, imp, provider = None)`: what the `find` callbacks of the
    languages enabled in the directory report, in run order, with `.self_import` set
    the same way, each told this language, or `provider`, is asking, as Gazelle's
    `FindRulesByImportWithConfig` asks them for the language whose rules it looks
    up (buf resolves its breaking test's protos as proto does);
  - `ctx.is_self(label)`: whether a label names the rule being resolved;
  - `ctx.relative(label)`: the label as written in the rule's package.

  These are primitives (an override lookup, an index lookup, label arithmetic); the
  policy that orders them, the default chain and proto's known imports and
  conventional label alike, is AXL.

**`skip(ctx, imp)`** and **`fallback(ctx, imp)`**

- Steps 1 and 6 of the default chain, called by `resolution.skip` and
  `resolution.fallback` with the `resolve` ctx and the `generate.Import`. `skip`
  returns whether the import needs no label; `fallback` returns a label, a list of
  labels, or None.

**`on_start(ctx)`, `on_resolve(ctx)` and `on_finish(ctx)`**

- Run once per run, every language's in run order: before the walk, before
  resolution, and after the files are emitted (not when the run failed). `ctx` is a
  `generate.LifecycleContext` with `.config`, the language's root directive values, and
  `.failing`, the messages of the errors of severity `failing` the language has
  reported so far, in run order (see [Errors](#errors)).

**Private rule data.** Gazelle's languages hand each other data on generated rules as
private attributes: proto puts its `Package` on each `proto_library`, and Go,
Python and C++ read it to generate their `*_proto_library` rules. In Orion:

- `ctx.targets.add(..., private = {...})` attaches data with the value types of
  attributes. It never reaches the BUILD file and is not indexed.
- Within a directory, languages run in run order, and each later language sees the
  rules (with their private data) as `ctx.other_gen` and `ctx.other_empty`. Run order
  is the one [Registration](#registration) describes, `generate_language_order` or
  declaration order, so proto goes before the languages that read it.
- The generating language's own `resolve` reads it from `rule.private(key)`; that is
  where Gazelle's `GenerateResult.Imports` goes, under `_gazelle_imports`.
- The proto extension publishes `_package` (the package: `name`, `rule_name`,
  `files` by name each with its `proto_file` fields, `imports` as a dict,
  `options`, `has_services`), `_gazelle_imports` (the sorted imports to resolve),
  and each file option under its own name, as Gazelle does.
- Private data lives for one run and one directory; a language that needs another
  directory's data reads that directory through the index or `ctx.dir`.

**Loads.** A kind with `loaded_from` is loaded from that file, the module name mapped to
its apparent name in `MODULE.bazel`. Where `MODULE.bazel` gives the module no apparent
name, the kind's `workspace_repo` names the repository instead, as aspect-gazelle's
Kotlin `ApparentLoads` falls back to `io_bazel_rules_kotlin`
(`generate.kind(..., loaded_from = "@rules_kotlin//kotlin:jvm.bzl", workspace_repo =
"io_bazel_rules_kotlin")`); without one, Gazelle's own WORKSPACE names for `gazelle`,
`protobuf` and `rules_go` apply, and any other module keeps its name. The symbol loaded
is the kind's name up to its first `.`, so `selects.config_setting_group` loads
`selects`.

**Selects.** `generate.kind(..., select_merge = "any")` merges the kind's resolved
`select()` values as gazelle_cc does, on any constraint labels; the default,
`"platforms"`, merges them as Gazelle's platform strings (see Merge).

**Directives.** Every `generate.directive.*` constructor takes `gazelle_prefix` (default
`False`). Set it to `True` only for a directive a reference generator defines, with that
generator's name and meaning: the directive is then read under `# gazelle:` as well as
`# aspect:`. Without it the directive is Orion-only, and `# gazelle:` spelling it is an
error that points at `# aspect:`. The core's and the walk's directives are all Gazelle's.

**Not implemented yet** in API version 0: offline index files (`resolution.offline`
knows nothing yet). Nor does a `resolve`
ctx say whether indexing is on, so the bzl extension cannot take skylib's
`-index=false` path, which guesses each loaded file's label instead of finding it in
the index. Extensions have no
command-line flags of their own; the parity harness turns a reference language's
flags that set a directive's root value, such as Gazelle's `-proto`, into that root
value (`Options::flag_directives`), which `ctx.config` sees but `ctx.directives` does
not. Go's flags that no Gazelle directive matches (`-go_prefix`, `-external`,
`-go_repository_mode` and `-go_repository_module_mode`) set Orion-only directives of
the same name, and its repeatable `-go_proto_compiler` and `-go_grpc_compiler` join
into `go_proto_compilers` and `go_grpc_compilers`; the table is
`orion_core::gazelle::FLAGS`. The core's `-bzlmod` is `ctx.bzlmod`.

**`find(ctx, lang, imp)`**

- Gazelle's `Finder`: `lang` is the language resolving, `imp` a `generate.ImportSpec`.
  Returns a list of `generate.FindResult(label, embeds = [...])`, labels absolute.
- `ctx` is a `generate.RuleContext` of the rule being resolved, with the finding
  language's own `.config` and `.data` in its directory; its `ctx.override` looks up
  directives for the finding language's rules.
- Called through `ctx.finders`, never by the core directly. Proto's finds the Go
  packages of the well-known protos for Go; buf's maps a proto import nothing indexes
  to the `buf_dependencies` repository of the nearest `buf.yaml`.

### The `@aspect//generate/` library

AXL, compiled into the CLI, and loaded by languages and drivers alike. The sources
live in the builtin `@aspect//` tree (`crates/aspect-cli/src/builtins/aspect/generate/`),
at the path a language loads them by:

| File | Exports |
| --- | --- |
| `@aspect//generate/paths.axl` | `paths`: Go's `path` semantics (`clean`, `join`, `dir`, `base`, `ext`, `split_dir`), `filepath.Rel` (`rel`), `join_pkg`, `pathtools`' `has_prefix` and `trim_prefix`, and `import_path(rel, name, strip_import_prefix, import_prefix)`, Bazel's import-path mapping |
| `@aspect//generate/labels.axl` | `labels`: Gazelle's `label` package (`Label`, `parse`, `parse_error`, `format`, `new`, `absolute`, `relative`, `same`), as of 2.0.0-beta.3, whose target names may hold any non-ASCII character; `ascii_names = True` keeps the v1 core's ASCII-only names, which the aspect-gazelle languages (JS, Kotlin) and the shared resolution chain's aspect-gazelle parts pass. `parse_unchecked` splits a label the core makes, such as `ctx.label` or a `generate.FindResult`'s, without the character checks and with a rule's empty name (`//pkg:`), since Gazelle holds those as label values it never parses. `absolute`, `relative` and `same` write and compare labels without checking them, as Gazelle's `Label` methods work on a value they never parse: they take any character in the repository, package and name, but not an empty name: `absolute` and `relative` give `//pkg:` back unchanged, and `same` compares it as text. Checking a label's characters is for `parse` and `parse_error` |
| `@aspect//generate/naming.axl` | `naming`: `identifier` and `rule_name(candidates, suffix)`, Gazelle's rule naming |
| `@aspect//generate/resolve.axl` | `resolution`: the default chain, step by step (see Index and resolve) |
| `@aspect//generate/driver.axl` | `fix_update(run)`: the pipeline `aspect generate` runs |

### Drivers

A driver is an AXL function of a `generate.Run`, evaluated with the globals and load
rules of extension files. `fix_update` of `@aspect//generate/driver.axl` is the default; a task
runs another with `ctx.aspect.generate.run(..., driver = "<file>.axl:<function>")`, the
file relative to the repository root. The stages are in Pipeline.

### Placeholders

`generate.Import(lang, imp, optional = False, multiple = False, ancestor = False, src = None)`

- Used in attribute values. The default chain replaces it with labels as written in
  the rule's package.
- `lang` is the import's type, a namespace of imports every language shares: a rule
  of any language that provides `(lang, imp)` resolves it (see
  [Index and resolve](#index-and-resolve)).
- Self-imports are dropped.
- `optional` leaves an import nothing provides unreported, `multiple` takes every
  rule that provides it, and `ancestor` the nearest of `imp` below the rule's
  package and its ancestors (see Index and resolve); `multiple` and `ancestor`
  exclude each other.

`generate.Symbol(lang, imp, file = None)`

- Used in `provides`.
- `file`, a path relative to the package, is the file `imp` names the rule by: the
  rule provides `imp` only while it holds the file after the merge (see
  [Index and resolve](#index-and-resolve)). `ctx.targets.provide` refuses it, as no
  rule holds the files of a provider declared there.

### Errors

Severity follows v2:

| Severity | How it's raised | Gazelle's counterpart | Effect |
| --- | --- | --- | --- |
| info | `ctx.report` | a line `log.Print` writes: `gazelle: <message>` | none |
| warning | `ctx.report` | severity Warning: `gazelle: : warning: <lang><message>` | the run continues, even under `--strict` |
| error | `ctx.report` | severity Error: `gazelle: : <lang><message>` | best-effort output; non-zero exit under `--strict` |
| failing | `ctx.report` | an error gazelle_cc collects and exits 1 for in its `AfterResolvingDeps`, which Gazelle v2 calls after it writes every file: a line `log.Print` writes | best-effort output, every file written, printed or diffed; then a non-zero exit, with or without `--strict` |
| critical | `fail()` | severity Critical: ``gazelle: : critical: language `<lang>`: <callback> failed: <message>`` for a failed callback, `gazelle: : critical: <lang>: <message>` for an error the core raises for a language | the run fails, writes nothing and exits non-zero; nothing resolves after it, so it is the last error reported, as a fatal error ends Gazelle |

The prefixes are the Gazelle error handler's, byte for byte; the log prefix is the
run's (`gazelle: ` in the parity harness).

The core holds a language's `failing` errors back and logs them together, in run
order, right after the language's `on_finish` (or at the end of a run that never
calls it), as gazelle_cc logs the errors it collected across the whole run in one
block. `on_finish` sees them as `ctx.failing`, so the C/C++ language puts
gazelle_cc's `Found N error(s):` line before them. A run that stops (a critical
error, such as an `on_finish` that fails) or fails before it writes (an error under
`--strict` such as a BUILD file's syntax error) logs none of them, as Gazelle
prints none of the errors a language collected when it returns before `OnFinish`:
`on_finish` then sees an empty `ctx.failing`, and after one language's `on_finish`
fails, what later languages' `on_finish` says is not reported. An error under
`--strict` once the run writes (a file it cannot write, or an `error` an
`on_finish` reports) fails the run but stops neither: Gazelle's error handler goes
on, writes the other files and calls every language's `OnFinish`, so each language
logs its held errors. Their failure codes stay in the run's output in every case,
so a tier-3 key, which names the engine's failure codes, is the same either way.

**`failing`, decided.** A language matches its reference: where the reference writes
its output and then exits non-zero, the language reports `failing`, so a local run
generates as much as it can and reports what it could not. What the rule holds is the
language's: the C/C++ language leaves an unresolved include out of `deps` and keeps
every other dependency, and keeps a source that does not parse, as gazelle_cc does. A
watch cycle with such an error writes its files and the session goes on; a diff run
(`--mode=diff`) prints every diff and exits non-zero. gazelle_cc's errors under
`cc_unresolved_deps error` (`cc/unresolved-include`) and `cc_parsing_errors error`
(`cc/source-parse-error`) use it, checked against the pinned reference binary, which
writes every BUILD file and then exits 1. aspect-gazelle's runner, on Gazelle's v1
core, calls `AfterResolvingDeps` before it writes, so there gazelle_cc exits 1 having
written nothing; under `aspect_gazelle` (the parity harness's setting for that
reference) a run holding an error of severity failing that a language reported calls
every language's `on_finish` before it emits, logs the held errors and fails, writing
nothing (`orion-regressions/cc_failing_errors_aspect_gazelle`). The core's own error
of that severity, `duplicate-rule`, has no v1 counterpart and fails only the exit
code there too. The other languages' validation errors stay
critical, as their references write nothing: aspect-gazelle's JS and Kotlin import
validation cancels the run before it writes, and rules_python's
`python_validate_import_statements` exits from `Resolve`, before Gazelle writes (both
checked with the pinned binaries). Gazelle v2's Go and proto languages report no error
that fails a run.

**Failure codes.** Every error names its cause with a stable failure code,
`<owner>/<name>`, so a caller tells two causes of one failed run apart without
reading its messages, whose wording follows the reference's. The owner is `core`
for the core's own errors and the language's name for an extension's; the name is
lowercase words joined by `-`. An extension gives the name: `fail(*args, code =
"unknown-dependency")`, or a list of names for a failure that joins several errors,
and `ctx.report(..., code = ...)` for an error it reports; the core prefixes the
language (`js/unknown-dependency`). Extension files get this `fail` in place of
Starlark's; it reads the same. A callback that fails without a code, or with a
Starlark error, is `<lang>/callback-error`, and an error it reports without one
`<lang>/report-error`. `ctx.find` gives codes of its own: it reports a deferred
provider's import that nothing provides with `unresolved-import`, at the severity its
`unresolved` names, and fails the callback with `ambiguous-import` when a deferred
provider's import of one rule resolves to several, and with `import-cycle` when
deferred providers form an import cycle. A run's output carries the codes of the
errors of severity error, failing or critical it reported and of whatever else failed
it (`orion_core::Output::failure_codes`, `crates/orion-core/src/failure.rs`); the parity
harness reads them from the run, never from its messages, and a tier-3 finding's key
names them (see Tier 3).

**Diagnostics.** `orion_core::Output::diagnostics` lists every coded message a run
reported, one per code of each message, a message reported twice listed twice: its
level (error, for severity error, failing or critical; warning; or info, for a coded
`info` message or core log line), its code and, where the reporter knew it, the
directory it is about (a report's `path`, or its file's directory; for a report
without one, the directory its callback runs for: the directory a `configure`,
`fix` or `generate_rules` call is for, the package of the rule an `imports` or `resolve`
call is for, none for a lifecycle or driver callback; the directory of a BUILD
file, directive or label the core reports on). A `failing` error's diagnostics are
listed when its held message is logged, so a run that stops before it logs them
lists none of them, as it prints none. A message that joins several errors carries
a code per error (the JS language's `Failed to validate dependencies` names
`unknown-dependency` once per import), so the count matches the reference's lines.
The core codes its own messages that mirror a reference's:
`core/unmergeable-expression` (Gazelle's `could not merge expression`, an error
since Gazelle 2.0.0-beta.3 and a log line under `aspect_gazelle`) and
`core/duplicate-label` (`multiple rules found with label`), and under
`aspect_gazelle` the directive errors it logs rather than reports
(`core/unknown-directive`, `core/invalid-directive`).

**Unmergeable values.** An existing value the merge cannot merge (not a list, a
platform `select()` or a list plus such selects, or a select whose keys are not
strings naming known platforms, or whose values are not lists) stays as it is,
and the merge reports it as Gazelle 2.0.0-beta.3 does: an error of severity
error, `<file>:<span>: could not merge expression: <reason>` with Gazelle's
reason, returned once the whole file is merged, which fails the run under
`strict` so that nothing is written. A rule's errors make one message, a line
each, as Gazelle joins them; the order of a rule's attributes in it is the
merge's, where Gazelle's follows Go map order. For a select entry that is not a
key and a list, Gazelle's reason ends in a dump of the Go value, which Orion's
leaves out. Under `aspect_gazelle` the merge logs Gazelle v1's line, without a
reason, and goes on under `strict`. The parity harness holds them to
the reference's messages by cause (see Gates).

| Code | Cause |
| --- | --- |
| `core/setup` | an option, `MODULE.bazel` or a directory to update is invalid |
| `core/load` | an extension does not load |
| `core/invalid-flag` | a command-line flag is unknown or malformed |
| `core/unreadable-dir` | a directory cannot be listed |
| `core/build-file` | a BUILD file cannot be read or parsed |
| `core/directive-file` | a `directive_file` cannot be read or parsed, or names another |
| `core/unknown-directive` | a directive no language reads |
| `core/invalid-directive` | a core or typed language directive's value, or a language switch's, is refused, or it is set where it does not apply |
| `core/removed-directive` | `# gazelle:gitignore`, which aspect-gazelle's runner removed |
| `core/map-kind` | a `map_kind` or `alias_kind` chain cannot be followed |
| `core/extract` | an extraction fails on a file |
| `core/fix-edit` | a `fix` callback's edit cannot be applied |
| `core/undeclared-glob` | a `generate.Glob` value from a language not declared with `generates_globs` |
| `core/invalid-label` | a callback names an invalid label |
| `core/kind-change-refused` | an existing rule cannot take a generated rule's kind (see Kind change) |
| `core/emit` | a file cannot be written |
| `core/diff` | diff mode found a BUILD file to change |
| `core/driver` | the driver failed |
| `core/unmergeable-expression` | an existing attribute value the merge cannot merge, which it leaves as it is: an error, which fails the run under `strict`; under `aspect_gazelle` a diagnostic only, never a failure (see Unmergeable values) |
| `core/duplicate-label` | a second rule of a label the index holds: a diagnostic only, never a failure |
| `<lang>/callback-error` | a callback failed without a code |
| `<lang>/report-error` | a callback reported an error without a code |
| `<lang>/name-clash` | a generated rule's name is an existing rule's of a kind no language declared without `gazelle_resolution` declares (see `ctx.targets.add`) |
| `<lang>/duplicate-rule` | the merge appended a rule of the language beside another rule of its name, which Bazel rejects, at severity failing; for proto, two proto packages of a directory (in file mode, two files) would generate one rule name, a critical error (see [Known differences](#known-differences)) |
| `<lang>/unresolved-import`, `<lang>/ambiguous-import` | the resolution chain (`@aspect//generate/resolve.axl`) or `ctx.find` met an import nothing provides, or one several rules provide, at severity error, failing or critical; `ctx.find`'s ambiguous deferred import always fails the callback |
| `<lang>/import-cycle` | `ctx.find` met deferred providers that form an import cycle |
| `js/unknown-dependency` | an import resolves to nothing (`js_validate_import_statements error`) |
| `js/provider-lacks-file` | an import's provider, as merged, lacks the imported file |
| `js/file-in-other-package` | an asset or `.json` file of another package that no rule there holds is imported |
| `js/ambiguous-import` | an import resolves to several rules |
| `js/name-clash` | a target of another kind has the generated target's name |
| `js/package-library-name-clash` | a source group's target has the name of the `package.json` library a package below depends on |
| `js/asset-files-not-addable`, `js/assets-not-removable`, `js/pinned-srcs-lack-assets` | a `ts_project` becoming a `js_library` cannot take its `js_asset_files` matches, lose its `assets`, or keep the assets its pinned `srcs` omit |
| `js/invalid-directive`, `js/unknown-group`, `js/testonly-group-clash`, `js/deprecated-directive` | a JS directive's value is refused, names a group that does not exist, mixes test and non-test sources in one group, or is deprecated |
| `js/lockfile-unreadable`, `js/package-json-unparsable`, `js/proto-file-missing`, `js/tsconfig-extends-too-long` | the pnpm lockfile, a `package.json`, a `proto_library`'s source or a `tsconfig.json` chain cannot be read |
| `js/duplicate-file-label` | two declaration files can be imported by one path |
| `js/no-package`, `js/too-many-directories` | a directory belongs to no package; a package's subtree has more than a million directories |
| `kotlin/unknown-dependency`, `kotlin/ambiguous-import`, `kotlin/name-clash`, `kotlin/invalid-directive`, `kotlin/maven-lockfile-unparsable` | as JS's; a Maven coordinate of the lock file does not parse |
| `py/unknown-dependency`, `py/ambiguous-import`, `py/name-clash`, `py/invalid-directive` | as JS's, under `python_validate_import_statements` |
| `py/invalid-annotation`, `py/source-missing`, `py/manifest-unparsable` | a `# gazelle:` annotation lacks its value; a source cannot be read; `gazelle_python.yaml` does not parse |
| `cc/source-parse-error`, `cc/unresolved-include` | a source does not parse, or an include resolves to nothing, as `cc_parsing_errors` and `cc_unresolved_deps` make errors |

### Relationship to aspect-gazelle's orion

aspect-gazelle's Starlark orion API (`aspect.orion_extension`,
`aspect.gazelle_rule_kind`, its query and placeholder types) is inspiration, not a
contract. It has very few users, so the AXL API breaks from it wherever a better
design exists, and there is no compatibility shim.

The orion and runner fixtures (`aspect-gazelle-orion`, `aspect-gazelle-runner`) stay as
behaviour tests: their extension `.axl` files are rewritten to the AXL API, and their
expected BUILD output still comes from the reference. A case whose expected output
depends only on a detail of the old API that the new design drops is retired with a
recorded reason, rather than bending the API to match it.

- Each rewritten case declares its extensions in a `MODULE.aspect` beside them, as a
  repository's root module does; the harness runs them for the case's `orion`
  language, after its other languages.
- `orion/parity/import/rewrites.json` lists each case's hand-written files and the
  upstream files they stand in for, with each upstream file's git blob id. The
  importer keeps the hand-written files, leaves out the upstream ones, and fails
  when an upstream file changed since its rewrite; `fixtures/NOTICE` lists them.
- A retired case is listed with its reason under `retired` in `sources.json`; the
  importer copies the reason into the case's corpus entry, and the harness leaves
  the case out. Its fixture stays as imported.
- Migrating extensions and repositories is described in
  [`migrating-from-aspect-gazelle.md`](migrating-from-aspect-gazelle.md). Byte parity still holds for
every Go-implemented reference language (Gazelle's, rules_python's, skylib's,
gazelle_cc's, and aspect-gazelle's JS and Kotlin).

## Parity harness

### Fixture format

Gazelle's `gazelle_generation_test` layout:

- `BUILD.in` and `BUILD.out` per directory;
- `arguments.txt`;
- `expectedStdout.txt`, `expectedStderr.txt` and `expectedExitCode.txt`;
- marker files for the repo root;
- Orion's addition, `gitTracked.txt` at the case root: the case's copy becomes a git
  work tree whose index holds every file `.gitignore` files do not match and the
  ignored files it lists, one per line (empty for none), for the cases of
  `.gitignore` applying only to untracked files.

How the runner works:

- It translates Gazelle-style arguments into `aspect generate` options. Flags of reference
  languages Orion has no extension for yet are dropped.
- It runs each case with the Orion languages the case names that exist, plus
  `visibility` for Gazelle v2 cases, as v2's `gazelle_binary` always includes it.
  Gazelle's own test languages (`internal/language/`) are ported to AXL in
  `orion/parity/languages/`. For a case's `orion` language, aspect-gazelle's host
  for extensions in `ORION_EXTENSIONS_DIR`, it runs the languages the
  `MODULE.aspect` in that directory declares.
- It runs the engine in-process, with no subprocess and no Bazel, so tier-1 cases take
  milliseconds each.
- Gazelle's Go and proto testdata compare each directory's generated rules alone with
  its `BUILD.want` (`TestGenerateRules`). Those `generated_rules` cases run
  `orion_core::run::generate_rules`: the walk and configuration of a run, then each
  language's `generate_rules` alone in every directory holding a `BUILD.want`, rendered with
  the `_gazelle_imports` private data as an attribute and loads fixed.
- It writes one structured result per case.

### Gates

- **Gating:** BUILD file bytes, exit code, and the messages by cause (below).
- **Tracked but not gating:** stdout and stderr bytes.

**Messages by cause, decided.** A case fails when Orion and the reference disagree
on which errors and warnings a run reports, by cause, never by wording: byte parity
of stderr is not a goal, erroring on the same cases is (`crates/orion-parity/src/stderr.rs`,
tables in `orion/parity/stderr.json`).

- Each side's stderr becomes a list of diagnostics, one per message: severity (`error` or `warning`),
  class (a cause such as `unresolved-import`, `ambiguous-import`, `name-clash`,
  `unmergeable-expression`, `build-file`, `unknown-directive`, `invalid-directive`)
  and subject (the directory the message is about, where it names one).
- The reference's come from its stderr through small recogniser tables, one per
  reference generator (`gazelle`, `gazelle_cc`, `rules_python`, `skylib`,
  `aspect-gazelle`, `rules_buf`), whose patterns are the formats in those generators'
  Go sources; a binary (`gazelle-v2`, `gazelle-v1`, `aspect-gazelle`) reads with the
  tables of the generators it holds. A pattern gives the severity a line has (a
  Gazelle `log.Print` line that never fails a run is a warning; a line of an error
  that fails the run, or would under `-strict`, an error) or, for a validation
  block, takes it from the block's header (aspect-gazelle's `Failed to validate
  dependencies` and `Warning: Failed to validate dependencies`). A block is its
  header and its items: `context` lines, blank lines and indented continuation
  lines; the first other line ends it, so a later `Error running gazelle: ...
  unknown dependency` line is read as the error it is, not as an item of the block
  before it. Items carry no logger prefix; a prefixed line has a pattern of its own.
- A reference line no pattern reads is not compared only when the table's
  `unclassified` list names it: a pattern, an example line and why (free-form logs
  and advice with no failure behind them, such as Go's `finding module path for
  import`, which depends on the host's `go`, and gazelle_cc's cycle advice;
  continuation lines of a message a pattern reads; and causes Orion prints alike
  but does not code yet, such as gazelle_cc's and rules_buf's directive messages).
  Any other line fails the case as `stderr-unclassified`, so the list only grows on
  purpose: a new kind of reference line is classified or listed with its reason.
  The list holds 21 patterns; tier 1's compared cases have 72 lines they match.
  Not listed, as no compared case prints them: the asset lines under aspect-gazelle's
  `Warning: Failed to validate dependencies` (`... a file of another package` and
  `...'s kept srcs don't hold ...`), which are Orion's own messages in the
  `orion-regressions` cases whose expected output is Orion's (a `reference_skew`),
  and Gazelle's `bazel_gazelle is not declared in WORKSPACE`, whose only case is
  retired (Orion never edits WORKSPACE files).
- Orion's come from `Output::diagnostics`, never its text: a code's class from the
  table (`*/<name>` for any language), error for severity error, failing or
  critical, warning for a warning or a coded `info` line. A code without a class is
  not compared.
- A case fails on a severity and class one side reports and the other does not
  (`stderr-missing`, `stderr-extra` mismatches), and, where both sides name
  subjects for one, on each message about a directory that one side has more of
  than the other, so a missing second message about one directory is caught.
  Messages without a subject are not counted: a reference line that names no
  directory cannot be told from another about a different one.
- gazelle_cc's `Found N error(s):` line before the errors it collects is coded
  (`cc/collected-errors`, class `collected-errors`), so a run that drops the line, or
  logs none of its held errors, fails the cases that hold them
  (`gazelle_cc/cc_parsing_errors_error`, `gazelle_cc/cc_unresolved_deps_error`,
  `orion-regressions/cc_failing_errors_*`).
- Exceptions are recorded: per case, a `stderr_skew` (`reason`, `classes`) in
  `corpus.json` (from `import/sources.json` for an imported case) or
  `tier2/cases.json`; per known difference, `known_differences` in the table.
- Tier 1 reads the reference's stderr from the fixture's `expectedStderr.txt` for
  cases that check stdio, other than `orion_only` cases and known differences'
  (whose expected output is Orion's). Tiers 2 and 3 read it from
  `stderr_diagnostics` and `stderr_unread` (the lines no pattern reads, held to the
  `unclassified` list), which `tier2 settle` records from the pinned reference's
  run; changing the reference tables means `tier2 settle --resettle`, and a
  recorded unread line a pattern now reads fails the run until it is.
- `--stderr=enforce`, the default, fails the case, and the scoreboards' ratchet holds
  every passing case to it; `--stderr=report` lists the mismatches without failing a
  case, for diagnosing them, as the rollout did first.

### Corpus

`orion/parity/corpus.json` lists every case:

- id and tier;
- source: a fixture path, or a repo URL plus commit;
- languages;
- reference id;
- arguments;
- tags;
- `holdout`;
- `retired`: why a case no longer runs: it tests only a behaviour Orion deliberately does
  not have, such as a detail of the old orion API (see Relationship to aspect-gazelle's
  orion), a non-goal or a documented difference.

**Tier 1: ported fixtures.**

- Imported by an importer script into `orion/parity/fixtures/<suite>/<case>/`, keeping
  license headers and recording provenance in `NOTICE`.

| Suite | Size |
| --- | --- |
| Gazelle `tests/` | 81 cases |
| Go testdata | 33 |
| proto testdata | 7 |
| Gazelle Go table tests | about 180 cases, converted to fixtures by the loop |
| rules_python | 84 |
| bazel-skylib bzl | 13 |
| gazelle_cc | 130 `BUILD.out` files |
| aspect-gazelle JS | 719 |
| aspect-gazelle orion | 185 |
| aspect-gazelle runner | 62 |
| aspect-gazelle Kotlin | 42 |

- Expected outputs are the references' own and are committed. Where an upstream suite
  runs an older generator than the pinned reference, so the reference does not
  reproduce a case's expected output, the case is either recorded as a reference skew
  (it keeps the upstream output and runs with its own languages only) or listed as
  `settled` in `sources.json`: `orion-parity settle` writes the pinned reference's
  output into the fixture, the importer keeps it, and the reference self-test holds
  it to the reference. rules_python's cases that its suite runs with Gazelle 0.47
  are settled.
- Unit tests of a reference's internal Go APIs are not ported; only behaviour visible in
  the BUILD output is.
- One more tier-1 suite is hand-authored, not imported: `orion-regressions`, the
  minimised regression cases the loop's fixing agents add. The importer rewrites only
  the suites it imports, so it never touches this one. Its expected output is never
  written by hand: `orion-parity settle` runs the pinned reference on the inputs and
  writes it, and the lander re-settles every case a change touches. The exception
  is a case of a [known difference](#known-differences), recorded with a
  `reference_skew` naming it: its expected output is Orion's, taken from an Orion
  run, and `settle` refuses the case, as the reference engine skips it.
- A third suite is hand-authored too: `orion-only`, the cases of features no
  reference has, such as [glob values](#glob-values) and
  [group map_kind](#group-map_kind). Each case records the feature
  as `orion_only` in `corpus.json` (every case of the suite, and no other); its
  expected output is Orion's, taken from an Orion run and checked by hand against
  this plan, the reference engine skips it and `settle` refuses it. It is not a
  reference skew: there is no reference output to differ from. `reference` names the
  core behaviour the case runs with (`aspect-gazelle`, whose runs name no
  languages, so a run can cover the whole repository).

**Tier 2: open-source repos, pinned by commit.**

A repo whose CI enforces its generator is already at the generator's no-op state, so
its checked-in BUILD files are the expected output. No reference build is needed.

- **Selection.**
  - The selection agent finds candidates by code search.
  - It keeps repos whose CI runs the generator in check mode, and whose language set is
    within ours.
  - For each repo it pins a commit where that check passed, read from the GitHub checks
    API rather than inferred from the files.
  - It prefers repos whose `MODULE.bazel` already pins generator versions near the
    reference versions.
- **Housekeeping.**
  - `orion-parity tier2 fetch` fetches each pinned commit once (`git init`,
    `git fetch --depth 1 <sha>`, detached checkout, verified by `HEAD`) into
    `${XDG_CACHE_HOME:-$HOME/.cache}/aspect/orion-corpus/<id>/<commit>/`, read-only
    after the fetch. Every case works in its own copy, cloned file by file
    (`clonefile` on APFS, `copy_file_range` reflinks on Linux).
  - A tagged slice is held out: fixing agents see only pass or fail for it.

**Cases generated from each repo.** A no-op run alone is a weak test, since a generator
that does nothing passes it. So the harness also deletes generated content and requires
Orion to put it back.

| Case | Mutation | Kept as input |
| --- | --- | --- |
| no-op | none | everything |
| blank attributes (per file) | values of each generated rule's `mergeable` and `resolve` attributes | entries marked `# keep` |
| remove generated rules (per file) | every rule of a generated kind | directives, comments, `# keep` rules, rules of other kinds |
| remove BUILD file (per directory) | the whole file | nothing; only offered in directories with no directives and not under `generation_mode update_only`, where it would change package boundaries |
| regenerate repo (per repo) | every generated rule in the repo | directives, comments, `# keep` rules, rules of other kinds |

Directives and hand-written rules are inputs the generator reads, so they are never
removed.

How the cases are built (`orion-parity tier2 cases`, recipes in
`orion/parity/tier2/cases.json`):

- **Generated kinds.** `orion/parity/tier2/kinds.json` lists the kinds each reference
  binary generates per language, with their `KindInfo` attribute sets, evaluated from
  each language's `Kinds()` at the pinned commits by `orion/parity/tier2/kinds/gen.sh`.
  Inherited `map_kind` and `alias_kind` directives map other kinds onto them.
- **Hand-written rules** are found by a probe: one reference run on the repo with every
  generated-kind rule removed. A rule that does not come back (by path, kind and name)
  is one the reference does not generate, and no mutation touches it.
- **Edits** go through `bazel-starlark` and print without rewriting, so the rest of the
  file keeps its layout. Whole-line comments of a removed rule stay in its place; in a
  blanked list, entries with a comment stay.
- **Sampling.** Each per-file mutation samples at most the repo's budget of eligible
  files: 20 for tiny repos, 8 small, 5 medium, 3 large. The sample is a seeded shuffle
  of the sorted eligible files (seed, repo id, mutation), so `tier2 cases --full`
  reproduces the whole per-file set from the same manifest.
- **The generator invocation** is the repo's own: `orion/parity/tier2/invocations.json`
  transcribes the target and the `--` arguments of its CI command; the rule's
  attributes, its languages and Bzlmod come from the repo's BUILD and `MODULE.bazel`
  files, and the arguments are assembled as bazel-gazelle's runner script does, with
  every `-mode` dropped so the run fixes in place.
- Each case records a digest of its mutated files, so a change in how a recipe
  applies shows up as a stale case rather than a silently different input.

**Settling expected output, once per case.** When the harness creates a case, it runs
the pinned reference binary directly on the mutated tree, without building anything in
the repo. Generator inputs come from the repo itself: `go.mod`, `gazelle_python.yaml`,
the pnpm lockfile, and gazelle_cc's built-in index.

| Reference result | Expected output | Recorded as |
| --- | --- | --- |
| Restores the checked-in files | the checked-in files | nothing extra |
| Produces something else (rule placement, lost hand-set attributes, or repo drift and version skew) | the reference output | a patch against the pinned commit in `orion/parity/baselines/` |

After that the case never runs the reference again. The loop's inner iterations only run
Orion, so every tier-2 case is fast and runs locally.

Settling is `orion-parity tier2 settle`, which records `"expected": "checked-in"` or the
baseline's path (`orion/parity/baselines/<case id>.patch`) per case, and prints the
restore rate per repo and mutation. The one input the repo cannot supply by itself is
what Bazel computes from it: under Bzlmod, bazel-gazelle's runner passes `-bzlmod` and
`-repo_config` naming the configuration the `go_deps` extension writes from `go.mod`.
The harness writes the same `# gazelle:repository` directives beside each case's tree
with `orion_core::go_deps`, the code `aspect generate` derives them with.

**The `aspect generate` task itself.** The engine runs Orion with what the harness
translates from the reference's invocation; `orion-parity tier2 generate`
(`orion/generate.sh`) holds the CLI to the same expectations with only what a
user supplies. In a copy of each repository's no-op tree it declares the languages
in `MODULE.aspect` (module dependencies on `orion/extensions/<lang>`, in the
generator's order), runs `aspect setup generate` on the CI target, then
`aspect generate --mode=diff` with the flags setup printed. Where setup stops on the
target by design, `invocations.json` records the stop as `setup_stop`: setup must
then exit non-zero with that stop's reason and "Nothing was written", leave the copy
as it was, and run through once the harness follows the stop's advice in the copy.
For `own-binary-default-languages` (a `gazelle` rule that runs bazel-gazelle's own
binary, whose `DEFAULT_LANGUAGES` setup knows only from bazel-gazelle 0.46.0 on), the
advice is a `gazelle_binary` listing the language labels, named in the rule's
`gazelle`; the harness lists the corpus's languages for the repository. go-zserio
(gazelle 0.44.0) and cockroach (no `MODULE.bazel`) record it. A stop that is not
recorded, one that does not happen, or one with another reason fails the run. The
diff must be empty;
otherwise the root BUILD file pins the reference's buildtools profile and the run
goes again. A repository whose no-op expectation is a baseline patch must instead
leave each BUILD file as the baseline has it or as checked in: the reference binary
has every language Orion ports and Gazelle v2, the repository's own may not (cockroach's
binary has no `gazelle_cc`, whose load fixer adds the baseline's `cc_library`
load). At the pinned commits every repository passes with the default profile:
46 with no diff (go-zserio after its recorded setup stop), and cockroach (after its
recorded setup stop), gascity and cpp_formatting with their baselines.

**Tier 3: differential fuzzing.**

Tier 2 replays a fixed set of mutations; tier 3 generates new ones on the fly.
`orion-parity fuzz` (`crates/orion-parity/src/tier3/`) runs a seeded session on the
selected tier-2 repositories. Each step mutates one repository at random, runs the
pinned reference and Orion on two copies of the same mutated tree, with the
repository's own invocation and inputs as tier 2 settles a case, and compares the
BUILD files byte for byte and the exit codes. A difference is a finding.

- **Reproducible.** A step's random numbers depend only on the session seed, the
  step number and the repository id, so `orion-parity fuzz --seed S --repo R --step N`
  replays step N of any session with seed S that picked R for it. Every finding
  prints that command. A session is bounded by `--budget N` steps or `--time T`.
- **Mutations.** One to four ops per step (`--ops`), weighted toward what the
  extensions read, each drawn among those that apply to the repository's enabled
  languages and to the tree as the earlier ops left it:

  | Op | What it does |
  | --- | --- |
  | add, remove, rename a source file | Go, proto, Python, JS/TS, C/C++ and `.bzl` files, with imports drawn from the repository's own, the standard library, its own packages and names that resolve nowhere; renames often to a test or platform name, or into another directory |
  | edit imports | adds or removes one import line of an existing file |
  | add a package, split one | a new directory of sources, nested or not, with or without an empty BUILD file; an empty BUILD file in a directory of sources |
  | remove a BUILD file | any but the root's, directives and all |
  | add or remove a directive | the core's and the enabled languages' directives, with plausible and invalid values; `# aspect:` only where aspect-gazelle is the reference, `python_resolve_pytest_plugins` only where Gazelle v2 is, as the rules_python aspect-gazelle's prebuilt bundles predates it |
  | tier 2's edits | blank generated attributes, remove generated rules |
  | hand edits | `# keep` on a rule, attribute or list entry; a hand-written `filegroup`, rule of a generated kind, `genrule` with a source-like output or macro call; an extra or removed list entry |
  | ignore files | a `.bazelignore` or `.gitignore` entry |
  | garbage | a source or BUILD file that does not parse |
  | JS rule shapes | where aspect-gazelle runs JS, the shapes its merge of a target into an existing rule reads, each behind a bug the aspect-gazelle JS reviews found (#488, #491, #493): every transpiled source of a `ts_project` with `assets` deleted, so it becomes a `js_library`; `# keep` above the rule, after `)` or `x(`, above `srcs` or `assets`, after its value, between `=` and the value, after `[` or on one entry, as `# keep` or `# keep: reason`; a list value replaced with a glob (with a variable `exclude`, `{}` or dotfiles), a select, a list plus a glob or select, a name or parentheses; `map_kind` of `ts_project`, `js_library` or both, to another kind, to itself, through a chain or both to one kind, and `alias_kind`, with rules renamed to the mapped kind or not; `srcs` pinned while a source imports an asset or `js_asset_files` matches one, with another package importing it; relative imports whose first segment names an npm package or builtin (`../jquery/x`) or that normalise to a root-level name (`../fs`); a `repo_name` on the module with an entry written as a label of it |
  | JS seeds | a new package with a `ts_project` or `js_library` listing `srcs` and `assets`, the asset a path, a label of each main-repository form, non-ASCII, under `@icons/`, a dotfile or a name with braces; the JS rule ops edit one where the repository has none, or by chance |
  | partial run | where aspect-gazelle is the reference, `-index=lazy -r=false <dir>` appended to the invocation, on a directory with a BUILD file or sources |

  New names are sometimes edge cases: non-ASCII, spaces and punctuation, names
  generators treat specially (`testdata`, `vendor`, `internal`, `node_modules`,
  `__tests__`), hidden and underscore names, never clashing on a case-insensitive
  file system.
- **Triage.** Steps are grouped by signature: the reference, then each mismatch's
  shape, rule kind and attribute, without paths, and when Orion exits non-zero,
  `failure` with its sorted failure codes (see Errors), so two causes of one failed
  run stay apart, such as an unknown dependency and a file the provider lacks behind
  one `js-pin-srcs` op. A step is run again to confirm it,
  then minimised, until `--per-signature` steps of its signature are; a step that
  does not confirm leaves its place to a later one. The second run must give the
  same reference output: a reference whose output varies between runs (Go map
  iteration reaches the output in places) is reported, not minimised. An engine
  whose output varies with the reference's unchanged is reported and fails the
  session.
  `--keep DIR` leaves each minimised finding's input tree and both engines' output
  trees and messages under `DIR`.
- **Minimisation.** Greedy delta reduction, held to the step's primary mismatch and,
  when Orion exited non-zero, to its failure codes: drop
  whole ops, then revert whole files, then drop single line insertions and deletions
  of each written file's edit script against the checkout, within `--trials` runs of
  both engines. An op applies only to a tree whose paths hold what they held when it
  was generated, so dropping an op drops the ops built on its files. A minimised
  finding's key is the signature of its minimised input and the labels of the ops it
  kept, so two causes of one difference stay apart. A minimisation cut short by the
  trial budget or the session's grace period is marked: it is known when its key
  holds a recorded case's mismatches and ops and names the same failure codes, and
  it is never recorded.
- **Recording.** With `--record`, each minimised finding whose key no recorded case
  has becomes a tier-2 case of the mutation `fuzz`, `<repo>/fuzz/s<seed>-<step>`, in
  `orion/parity/tier2/cases.json`: its input is a patch against the pinned checkout,
  `orion/parity/tier3/<repo>/s<seed>-<step>.patch`, with the arguments a partial run
  appends to the invocation as `extra_arguments`, and `tier2 settle` records the
  reference's output on it like any tier-2 case's. It then runs in `tier2 run`, and so
  in the PR job, with no reference run, under the tier-2 scoreboard and ratchet.
  Its `signature` is the finding's key, so later sessions count it as known, and
  `origin` is its replay command, which replays the step with the mutation generator
  of the commit that recorded the case, or of the commit it names. `--record-from <findings.json>` records the
  findings of an earlier session the same way, for a finding Orion no longer shows
  once it is fixed.
- **Accepted differences.** A recorded case whose reference output varies between
  runs carries `accepted` with the reason; `tier2 run` skips it, as tier 1 leaves out
  a retired case, and fails unless [Known differences](#known-differences) names it
  by id. It needs no matching case, as no settled reference output pins its
  boundary. A deliberate difference a finding shows, where the reference's output is
  reproducible, becomes a tier-1 known difference with matching cases instead. An
  open finding stays a failing case, with a `note` on what is known of its cause.
- **Known differences.** A finding that shows a documented known difference is
  recorded like any other, then marked: its recipe gets `reference_skew`, the id of
  the tier-1 case of that difference, and loses `expected`, and `tier2 settle`
  records Orion's output for it, refusing while the reference's output is the same.
  `tier2 run` holds Orion to that output, and fails unless the difference's entry
  in [Known differences](#known-differences) names the case and its
  `reference_skew` names a tier-1 case that records a known difference. Its key
  makes later sessions count the same finding as known, as any recorded case's
  does. A known difference is matched by the exact key, failure codes included,
  not by its ops alone: the same difference reached through another shape of
  output or another failure is recorded again, since a key of ops alone, or of an
  exit code without its cause, would count a new cause behind a common op, such as
  `add-file`, as known. `tier2 run` holds such a case's key to Orion's run: a key
  whose failure codes are not the ones Orion gives is an error, to be re-keyed.
- **JS shapes and partial runs.** The JS rule ops and seeds run only where
  aspect-gazelle is the reference with JS enabled, and partial runs only where
  aspect-gazelle is the reference, as its tier-1 suites are the ones that pin
  `-index=lazy -r=false`. Most tier-2 JS repositories have no rule with `assets`,
  `map_kind` or a pinned `srcs`, so a JS rule op writes a new package to edit when
  the tree has no JS rule, or by chance; the package and the edit are one op, so
  minimisation keeps them together.
- **Nightly.** `orion/fuzz.sh` runs a time-boxed session (`ORION_FUZZ_TIME`, 30
  minutes by default) on the repositories that are not held out, seeded with the
  UTC date so each night explores new steps, last in `orion/nightly.sh`. It exits 1
  when it minimises a finding no recorded case has or the engine's output varies,
  and 2 when more than half of its steps could not run, either failing the nightly;
  the findings are kept as an artifact. Fuzzing never runs in the PR job, which needs no
  reference binary.

### Reference toolchain

`orion/parity/reference/` is a standalone Bazel module, ignored by the root
`.bazelignore`. It builds each reference once, into a cache:

- a v2 `gazelle_binary` (Go, proto, visibility, bazel-skylib bzl, rules_python,
  gazelle_cc);
- the aspect-gazelle prebuilt (JS, Kotlin, orion);
- a `build.Format` program at each synced buildtools commit (each reference's vendored
  one among them), for the `bazel-starlark` oracle.

These are the only reference builds. Repos in the corpus never build their own
generator. Versions are pinned in one table. Re-pinning re-settles the expected output of every
tier-2 and tier-3 case.

buf is ported from rules_buf v0.6.1, its latest release, which the pinned
aspect-gazelle prebuilt builds in. `orion/parity/import/sources.json` pins
rules_buf for its test suite: the `rules_buf` suite (v0.6.1's
`gazelle/buf/testdata`) keeps upstream's expected output, which the prebuilt
reproduces with `ENABLE_LANGUAGES=proto,buf`, so its cases are under the
`aspect-gazelle` reference with that environment. The `orion-regressions/buf_*`
cases are settled by the prebuilt the same way.

### Known differences

Deliberate departures from a reference, each decided rather than left to parity.
Each entry names its fixtures and the aspect-gazelle issue or pull request about it,
or says none is filed yet. A fixture of a difference carries Orion's expected output,
and its `corpus.json` entry records the difference as a structured `reference_skew`:
what Orion does and why (`reason`), what the reference does and why that is wrong
(`reference`), the same `upstream` link, and `matching`, the cases of the nearest
inputs where Orion still matches the reference, settled by the reference, so the
boundary is pinned. The harness enforces the pairing: a case with a
`reference_skew` carries the `reference-skew` tag, each `matching` case exists, is a
tier-1 case that `run` runs (not retired) and has no `reference_skew`
(`orion-parity` refuses a corpus otherwise), and `run` fails unless this section
names every such case and its `matching` cases by id. `tier2 run` likewise fails
unless this section names every tier-3 case that carries `accepted` (see Tier 3),
whose reference output varies between runs, or a `reference_skew`, a fuzzing
finding that shows one of the differences below.

- **buf before proto.** At a buf module root, rules_buf sets proto's
  `strip_import_prefix` to the root. In Gazelle a directory's proto settings are its
  parent's, shared, until proto's own configure copies them for the directory; with
  proto before buf (rules_buf's own binary), buf writes the module root's copy, so
  the value reaches the module root's subtree. With buf before proto, buf writes
  the parent directory's settings: the parent, the module root,
  every later sibling (module root or not) and their subtrees get the first module
  root's value, and each later sibling module root keeps it and logs
  `strip_import_prefix at <dir> should be /<dir> but is /<first>`. Orion gives every
  order the proto-before-buf result: `ctx.set_other_config` never leaves the
  directory's subtree. Two repros, against a Gazelle 0.54 binary with rules_buf
  v0.6.1 built in each order:
  - rules_buf's `workspace` fixture (`rules_buf/workspace`) with buf before proto:
    `barapis` is walked first, so `fooapis/foo/v1` and `petapis/pets/v1` get
    `strip_import_prefix = "/barapis"`, the `fooapis` and `petapis` mismatches are
    logged, and their imports and module breaking `targets` resolve to
    `@buf_deps_<module>` labels instead of the `proto_library` rules; no
    `buf_lint_test` is written, as buf sees no `proto_library` yet.
  - A root v2 `buf.yaml` with `modules` `a` and `b`, and protos in `r.proto`, `a/`,
    `b/` and `c/`: with buf before proto, `r_proto`, `b_proto` and `c_proto` all get
    `strip_import_prefix = "/a"` and `at b should be /b but is /a` is logged; with
    proto before buf, and in Orion in either order, only `a` gets `/a` and `b` gets
    `/b`.

  Every tier-1 buf case runs proto before buf except `aspect-gazelle-runner/buf`,
  whose runner order puts buf first. It passes because the leak has nothing to
  show there: its one module root, `petapis`, has no sibling and its parent, the
  root, has no protos.
- **A kept rule keeps its kind.** aspect-gazelle's JS changes the kind of a rule
  marked `# keep` when its target's generated kind changes; Orion leaves the rule as
  it is (see [Kind change](#kind-change)). Repro, against the prebuilt-v0.0.30
  binary: `lib/index.d.ts` and a `lib/BUILD.bazel` of
  `# keep` over `ts_project(name = "lib", srcs = ["index.ts"])`, loaded from
  `@aspect_rules_ts//ts:defs.bzl`. aspect-gazelle writes `js_library(name = "lib",
  srcs = ["index.ts"])` under the `# keep`, with the `js_library` load in place of
  the `ts_project` one; Orion leaves the file as it is. With `declaration = True` on
  the rule too, aspect-gazelle also deletes it; Orion leaves it, refusing nothing.
  The other way, a kept `js_library` beside a new `.ts` file becomes a `ts_project`
  in aspect-gazelle and stays in Orion. Both rules are
  `orion-regressions/js_kind_change_kept_rule_keeps_kind`; the boundary, settled by
  the reference, is the same tree without the keeps,
  `orion-regressions/js_kind_change_unkept_rule_kind`, where both change the kinds.
  Upstream: none filed yet.
  Tier-3 case of it, settled with Orion's output (`reference_skew`
  `orion-regressions/js_kind_change_kept_rule_keeps_kind`):
  `elide-dev-vscode/fuzz/s9103-25`.
- **Attributes a `js_library` lacks are removed or refused, as `assets` is.** When a
  `ts_project` becomes a `js_library`, aspect-gazelle deletes its tsconfig attributes
  (`tsconfig`, `declaration` and the rest it reflects) whatever their `# keep` or
  shape, and leaves `isolated_typecheck` on the rule. Orion removes the values the
  generator owns of every attribute the `js_library` lacks, `isolated_typecheck`
  included, and fails the run on a kept or user-written one, as both do for
  `assets`. Repros, each with `lib/index.d.ts` and a `ts_project(name = "lib", srcs =
  ["index.ts"], ...)` in `lib/BUILD.bazel`:
  - `isolated_typecheck = True`: aspect-gazelle writes a `js_library` with
    `isolated_typecheck = True`, which Bazel rejects; Orion's `js_library` has none.
  - `declaration = True,  # keep`: aspect-gazelle writes a `js_library` without it;
    Orion fails with `rule //lib becomes a js_library, which has no attribute
    "declaration", and its "declaration" can't be removed because the attribute is
    marked # keep` and writes nothing. A tsconfig attribute whose value the merge
    can't merge, such as `tsconfig = select({":cfg": ":a"})`, fails the same way.
  - On a rule that is already a `js_library`, aspect-gazelle deletes these
    attributes the same way; Orion removes or refuses them as above.

  Upstream: none filed yet.
- **Kept entries of a marked `assets` list count in the pinned-`srcs` check.** A
  `# keep` line between `assets =` and its list marks the value, and the merge
  drops a marked value whole, kept entries included (Gazelle v2's
  `mergeAttrValues` returns nil for it, deleting the attribute). aspect-gazelle's
  `dropJsLibraryAssets` collects only the entries not kept (`!rule.ShouldKeep(e)`)
  for its pinned-`srcs` check, so a kept entry the target imports goes without an
  error. Orion's `_check_pinned_assets` counts every entry and fails the run,
  which writes nothing: losing a file the target imports and the user kept is worse
  than the error. Repros, against the prebuilt-v0.0.30 binary, each with
  `lib/index.d.ts` importing `./other.css`, a `lib/other.css`, and in
  `lib/BUILD.bazel` a rule `lib` with `srcs = ["index.d.ts"],  # keep` and
  `assets =`, then a `# keep` line, then `["other.css",  # keep]`:
  - a `ts_project` (`orion-regressions/js_kind_change_marked_assets_kept_entry`):
    aspect-gazelle exits 0 and writes `js_library(name = "lib", srcs =
    ["index.d.ts"],  # keep)` with the `js_library` load in place of the
    `ts_project` one; Orion exits 1 with `target "lib" in "//lib" has no transpiled
    sources and resolves to a js_library, which has no "assets" attribute, and its
    pinned "srcs" don't list its assets other.css; add them to "srcs", or remove
    the imports that need them`.
  - a `js_library`, its list also holding `"gone.css"`, which is no file
    (`orion-regressions/js_library_marked_assets_kept_entry`): aspect-gazelle exits
    0 and writes the same `js_library`, without `assets`; Orion exits 1 with the
    same error.

  aspect-gazelle could adopt the same check, counting the kept entries of a marked
  list in `dropJsLibraryAssets`, a small follow-up there. The boundaries are the
  same rules with a kept entry the target does not import, which both drop and exit
  0 on: the `ts_project`
  (`orion-regressions/js_kind_change_marked_assets_kept_entry_unimported`) and the
  `js_library` (`orion-regressions/js_library_marked_assets_kept_entry_unimported`).
  Upstream: none filed yet.
- **No warning for a `package_json` library the run leaves missing.** With
  `js_tsconfig_package_deps`, a `ts_config` in a package without its own
  `package.json` depends on the `package_json` library of the package holding the
  nearest one above. When the run does not update that package and its BUILD file
  lacks the library, aspect-gazelle's `DoneGeneratingRules` warns, after generation,
  `@<repo>//:package_json is missing (needed by //child); run gazelle on // to create
  it`, one line per library naming every package that needs it. Orion writes the
  same BUILD files and prints no warning: whether a package above is updated in the
  run is known to the walk, and no callback can ask it, and a contribution to a
  package that does not generate goes nowhere. Repro, against the prebuilt-v0.0.30
  binary: `aspect-gazelle-js/tsconfig_package_deps_partial`, a run on `child` only,
  whose stderr has that line (`orion-parity run --engine reference`). Closing it needs the
  generate_rules ctx to say whether a directory is updated in the run, or the core to
  hand a language the contributions no directory generated to read.
- **A `js_files` group named like a needed `package_json` library fails the run.**
  With `js_tsconfig_package_deps`, when a package below needs the `package_json`
  library of a package whose source group generates a rule of the same name, such as
  a group declared with `# gazelle:js_files package_json package.json`,
  aspect-gazelle writes both rules. Orion fails the run, which writes nothing, with
  `failed to generate target "//:package_json", the js_library of package.json that
  a package below depends on with '# gazelle:js_tsconfig_package_deps': the target
  of js_files group "package_json" has the same name. Rename the group in its
  '# gazelle:js_files' directive, or turn the dependency off with
  '# gazelle:js_tsconfig_package_deps disabled'`; a clash with the default source
  or test target points at `js_project_naming_convention` or
  `js_tests_naming_convention` instead. Repros, against the prebuilt-v0.0.30 binary,
  each with `# gazelle:js_tsconfig_package_deps enabled`, that `js_files` group and
  `# gazelle:js_files **/*.ts` at the root, a root `package.json`, `tsconfig.json`
  and `main.ts`, and a `child` with its own `tsconfig.json` and `main.ts`:
  - no existing rule (`orion-regressions/js_package_json_library_group_named_package_json`):
    aspect-gazelle exits 0, logs `multiple rules found with label //:package_json`
    and writes two `js_library(name = "package_json")` rules, a BUILD file Bazel
    rejects;
  - an existing `js_library(name = "package_json", srcs = ["package.json"])`
    (`orion-regressions/js_package_json_library_group_named_package_json_existing`):
    aspect-gazelle exits 0 and merges both generated rules into it, so the group's
    target and the library are one rule, `visibility` added.

  Both repros exit 1 in Orion with that error. The boundary,
  `orion-regressions/js_package_json_library_group_named_package_json_unneeded`, is
  the group with no package below needing the library, which both generate alike.
  Upstream: none filed yet.

- **A file specifier is never read as an npm package.** aspect-gazelle reads a path
  as a package specifier in two places. When no rule provides the path,
  `FindRulesByImportWithConfig` cross-resolves it, so the first segment of
  `../jquery/l10n.json` names the `jquery` npm package, a root-level `./fs` is a
  Node.js builtin, and a path a tsconfig mapping gives is read the same way; the file
  goes undepended on. And `resolveImportTypes`, which runs for every import but a
  `nearest` one, provided or not, reads the first segment of the import's workspace
  path as a package and adds its `@types` package: `node/a.ts` importing `./b` gets
  `@types/node`, `app/main.ts` importing `../jquery/x`, which `//jquery` provides,
  gets `@types/jquery`, and a declared `# gazelle:js_import ./jquery/x` gives
  `@types/jquery` to every package below it, the provider included. Each adds
  packages that hold no file the target imports. Orion looks a file specifier up
  only as a file (see JS specifier classes in [Index and resolve](#index-and-resolve)):
  the index, other languages' `find` callbacks less the packages it would read the
  path as, the raw file; and it adds no `@types` package for one. Repros, against the
  prebuilt-v0.0.30 binary, each with a pnpm project at the root:
  - depending on `jquery` and `@types/jquery`, with a `jquery/l10n.json` no rule
    lists and `app/main.ts` importing `../jquery/l10n.json`
    (`orion-regressions/js_file_import_not_package`): aspect-gazelle writes `deps =
    ["//:node_modules/@types/jquery", "//:node_modules/jquery"]` for `//app`; Orion
    reads the path as the file `jquery/l10n.json`, of the `//jquery` package, which
    no rule there holds, so it reports the import (see "An asset of another
    package", below) and the run fails.
  - depending on `@types/node`, with `node/a.ts` importing `./b`, both sources of
    `//node` (`orion-regressions/js_file_import_no_types`): aspect-gazelle writes
    `deps = ["//:node_modules/@types/node"]` for `//node`; Orion writes no `deps`.
  - depending on `jquery` and `@types/jquery`, with `app/main.ts` importing
    `../jquery/x`, which `jquery/x.ts` of `//jquery` provides
    (`orion-regressions/js_file_import_provided_no_types`): aspect-gazelle writes
    `deps = ["//:node_modules/@types/jquery", "//jquery"]` for `//app`; Orion writes
    `deps = ["//jquery"]`.
  - the same, with `# gazelle:js_import ./jquery/x` at the root and an `app/main.ts`
    that imports nothing (`orion-regressions/js_declared_file_import_no_types`):
    aspect-gazelle also adds `//:node_modules/@types/jquery` to `//app`, and gives
    `//jquery` `deps = ["//:node_modules/@types/jquery"]`; Orion writes `deps =
    ["//jquery"]` for `//app` and no `deps` for `//jquery`.

  The boundaries, settled by the reference, where both resolve alike:
  `orion-regressions/js_file_import_not_package_bare`, the first tree importing the
  bare `jquery/l10n.json`, which resolves to both packages, and
  `orion-regressions/js_package_import_types`, a `node` package importing the bare
  `node:fs` and `jquery`, which depends on `jquery`, `@types/jquery` and
  `@types/node`. Upstream: none filed yet.
  Tier-3 cases of it, fuzzing findings whose imports name an npm package or builtin by
  their first segment, from `js-import-spec` and from sources the fuzzer adds below a
  directory named like a package (`terser/private`), each settled with Orion's output
  (`reference_skew` `orion-regressions/js_file_import_not_package`):
  `aspect-build-rules_terser/fuzz/s20261204-1031`,
  `aspect-build-rules_terser/fuzz/s9101-54`,
  `aspect-build-rules_terser/fuzz/s9102-158`,
  `aspect-build-rules_terser/fuzz/s9103-231`,
  `aspect-build-rules_terser/fuzz/s9104-96`, `aspect-starters-js/fuzz/s9101-48`,
  `aspect-starters-js/fuzz/s777-103`,
  `aspect-starters-js/fuzz/s9101-5`, `aspect-starters-js/fuzz/s9101-68`,
  `aspect-starters-js/fuzz/s9102-229`, `aspect-starters-js/fuzz/s9102-23`,
  `aspect-starters-js/fuzz/s9103-170`, `bazel-contrib-publish-to-bcr/fuzz/s777-118`,
  `bazel-contrib-publish-to-bcr/fuzz/s9101-36`,
  `bazel-contrib-publish-to-bcr/fuzz/s9102-22`, `elide-dev-vscode/fuzz/s9102-219`,
  `elide-dev-vscode/fuzz/s9103-158`.
- **A file a source imports from a subdirectory of its package is one of its
  sources.** A directory belongs to the package above it when no directory from the
  package down to it is a package: none holds a BUILD file the walk finds
  (`ctx.dir(rel).build_file_name`) or Bazel reads (`BUILD`, `BUILD.bazel`), and the
  run generates no rule there, which would write one (`ctx.generates_rules(rel)`), so
  a subdirectory whose sources make the run write its BUILD file is a subpackage in
  that same run. A regular file the walk lists there that one of the target's own
  sources imports by its name, extension included (an import with no extension, or
  a source's, names a module), is collected as a file of the package directory is,
  by its path
  from the package (`img/logo.svg`): an asset `js_assets` collects goes in a
  `ts_project`'s `assets` or a `js_library`'s `srcs`, a `.json` file in `srcs`. A
  gitignored or excluded
  file is not collected, and neither is a source file, as a directory of sources is
  a package. Nor is a file another rule of the package already holds, which the
  import resolves to, as aspect-gazelle's does. An existing rule the run does not
  generate there that the index reads as a `ts_project` or `js_library` holds what
  the index records for it. The index reads the rule by the kind the merge renames
  it to, the end of its `map_kind` chain, as Gazelle's meta-resolver does: that
  kind, an `alias_kind` wrapper of it, or a kind one `map_kind` step maps it to;
  a kind two steps down a chain is read as the kind one step before it, which no
  language indexes, so such a rule holds nothing, on this run and the next. The
  rule holds the files its `srcs` list (`_rule_provides`, as the `imports` hook
  indexes it), where a `glob()` holds what Bazel's would (`ctx.glob`), files of
  subdirectories with no BUILD file included. aspect-gazelle expands such a glob with doublestar
  over the files its walk lists in the package and those subdirectories; where the
  two differ (a `{a,b}` alternative, which Bazel reads literally, a name starting
  with `.`, which a Bazel pattern such as `*.svg` does not match, or a gitignored
  or excluded file, which Bazel's glob holds), the index records what the rule
  builds with. A group's
  rule holds what it collected, once merged, so a file goes to the first group's
  rule that imports it and a later group's rule depends on that one, as for a data
  file of the package directory, unless the merge leaves that rule without the file
  (the rule is marked `# keep`, or the attribute the file goes in keeps a value
  without it), when a later group's rule collects the file too. aspect-gazelle
  collects only the files of the importing
  directory (its `dataFiles`), except under `generation_mode update_only`, where the walk lists a
  subdirectory's files in its parent's, and otherwise resolves the import to the raw
  file labelled as if the subdirectory were a package, `//img:logo.svg`, which
  Bazel rejects: there is no such package, and `deps` take no files. Repro, against
  the prebuilt-v0.0.30 binary: an empty root `BUILD.bazel` and a `main.tsx`
  importing `./img/logo.svg`, `./img/deep/dot.svg` and `./img/data.json`, rendering
  `<img src="./img/photo.png" />` and reading `new URL("./img/data.bin",
  import.meta.url)` (`orion-regressions/js_subdir_assets`): aspect-gazelle writes
  `deps = ["//img:data.bin", "//img:data.json", "//img:logo.svg",
  "//img:photo.png", "//img/deep:dot.svg"]`; Orion writes `srcs = ["img/data.json",
  "main.tsx"]` and the other four in `assets`. The other fixtures:
  - `orion-regressions/js_parent_dir_asset_root_holds`: the root's own import makes
    `shared/s.svg` one of its assets, so `app`'s `../shared/s.svg` resolves to
    `//:root`, where aspect-gazelle gives both `//shared:s.svg`;
  - `orion-regressions/js_subdir_assets_kept_entry`: the collected asset merges
    beside an `assets` entry marked `# keep`;
  - `orion-regressions/js_subdir_assets_kept_attr_warn`: `assets` marked `# keep`
    lists only `local.svg`, so the rule lacks `img/logo.svg` and its own import is
    reported as one of a file its rule lacks;
  - `orion-regressions/js_subdir_assets_kind_change`: a `ts_project` becoming a
    `js_library` lists the asset in `srcs`, and
    `orion-regressions/js_subdir_assets_kind_change_pinned`, the same with pinned
    `srcs` that omit it, fails the run as it does for an asset of the package
    directory, where aspect-gazelle drops the `assets`;
  - `orion-regressions/js_subdir_assets_new_package_warn`, with the next entry:
    `plain/`, holding only `p.svg`, is part of the root package, and `fresh/`, whose
    `f.ts` makes the run write its BUILD file, is not;
  - `orion-regressions/js_subdir_asset_main_and_test`: `main.ts` and `main.spec.ts`
    both import `./img/logo.svg` and `./logo.svg`; both go in `//:root`'s `assets`,
    and `//:root_tests` depends on `//:root`, where aspect-gazelle gives both rules
    `//img:logo.svg`;
  - `orion-regressions/js_subdir_asset_main_kept_and_test`: `//:root` marked
    `# keep`, listing only `main.ts`, both sources importing `./img/logo.svg`; the
    merge leaves `//:root` without the file, so `//:root_tests` collects it into its
    own `assets`, where aspect-gazelle gives it `//img:logo.svg`;
  - `orion-regressions/js_subdir_asset_mapped_kind_chain`: `imgs` a `my_lib` under
    `map_kind js_library my_lib` and `map_kind my_lib my_lib2`; the merge renames
    it `my_lib2`, which holds nothing, so `//:root` collects `img/logo.svg` into its
    own `assets`, where aspect-gazelle gives it `//img:logo.svg`;
    `orion-regressions/js_subdir_asset_mapped_kind_chain_rerun`, that output as
    input, changes nothing, where aspect-gazelle replaces the `assets` with
    `//img:logo.svg` in `deps`;
    `orion-regressions/js_subdir_asset_mapped_kind_chain_js_library`, the same with
    `imgs` a `js_library`; and
    `orion-regressions/js_subdir_asset_mapped_kind_chain_ts`, with `imgs` a `my_ts`
    under `map_kind ts_project my_ts` and `map_kind my_ts my_ts2`, where `//:root`,
    renamed `my_ts2` too, collects the file and aspect-gazelle, which resolves no
    rule it reads as a `my_ts`, leaves the import unresolved.

  The boundaries, settled by the reference, where both agree:
  `orion-regressions/js_subdir_assets_update_only` (`generation_mode update_only`,
  where both collect `img/logo.svg` and `img/data.json`),
  `orion-regressions/js_subdir_assets_generated` (`img/gen.svg`, an output of a
  `genrule` of the package, which both collect),
  `orion-regressions/js_subdir_assets_opt_out` (`js_assets jsx`, so the import
  collects nothing and both depend on `//img:logo.svg`) and
  `orion-regressions/js_subdir_assets_gitignored` (a gitignored `img/ignored.svg`, an
  unknown dependency to both), `orion-regressions/js_subdir_assets_at_name`
  (`./@icons/x.svg`: a path from the package that starts with `@` reads as a
  repository in a label, which fails the whole package, and one holding `:` names
  another target, so Orion collects neither, and both depend on `//@icons:x.svg`),
  `orion-regressions/js_subdir_asset_held_by_rule` (the root's hand-written
  `js_library` `imgs` lists `img/logo.svg`, so both give `//:root` `deps =
  [":imgs"]`), `orion-regressions/js_subdir_asset_held_by_rule_cross_package`
  (the same with `app/main.ts` importing `../img/logo.svg`, so both give `//app`
  `deps = ["//:imgs"]`), `orion-regressions/js_subdir_asset_held_by_glob` and
  `orion-regressions/js_subdir_asset_held_by_glob_cross_package` (the same two
  with `imgs` listing `glob(["img/*.svg"])`),
  `orion-regressions/js_subdir_asset_glob_stops_at_subpackage` (`imgs` listing
  `glob(["**/*.svg"])` and `img` a package whose `js_library` `logo` lists
  `logo.svg`: the glob does not enter `img`, so both resolve `./img/logo.svg` to
  `//img:logo` alone), `orion-regressions/js_subdir_asset_held_by_mapped_kind`
  (`imgs` a `my_lib`, which `map_kind` maps `js_library` to, so both give `//:root`
  `deps = [":imgs"]`) and `orion-regressions/js_subdir_asset_held_by_mapped_ts_kind`
  (`imgs` and `//:root` each a `my_ts`, which `map_kind` maps `ts_project` to, so
  both give `//:root` `deps = [":imgs"]`).
  Upstream:
  https://github.com/aspect-build/aspect-gazelle/issues/464; pull request #470, open,
  collects such files too, but reads only the BUILD files that exist, so it would
  collect a file of a subdirectory the same run makes a package.
- **An asset of another package resolves only to a rule that holds it.** An import,
  from one of the target's own sources, of a file of another package that would be
  one of the target's sources were it in the target's package (an asset `js_assets`
  collects, or a `.json` file) resolves to the rules the index has for it, those
  that hold it once merged. With none, it is reported at the importer's
  `js_validate_import_statements` severity and gets no dep: `Import
  "./img/logo.svg" from "main.ts": no rule provides img/logo.svg, a file of another
  package, and deps take no files; list it in the srcs of a js_library in its
  package` (`js/file-in-other-package`). aspect-gazelle falls back to the raw file's
  label in `deps`, as for any file; `deps` of a `ts_project` or `js_library` take no
  files, so Bazel rejects it, and the label does not even resolve unless the other
  package exports the file. Decisions:
  - **A rule that lists the file provides it.** A `js_library` listing it in `srcs`
    is what rules_js tells a user to write for a source file of another package
    (`copy_js_file_to_bin_action`); it goes in the `deps` of a `ts_project` and a
    `js_library` alike, and a hand-written one is indexed through the `imports`
    hook. A `ts_project` whose own source makes it an asset provides it too.
  - **`exports_files` and `filegroup` are not providers.** An exported file builds
    only in a `ts_project`'s `assets`, which copy it into the importer's output tree
    at its path from the importer's package: the right place for a subpackage's
    file, the wrong one for `../shared/s.svg` from `app` (`app/shared/s.svg`), and a
    `js_library` has no `assets` and refuses another package's source file in
    `srcs`. A `filegroup` provides no `JsInfo`, which a `js_library`'s `deps`
    require, and no language indexes one. Pull request #470, open upstream, writes
    the raw file into `assets`; Orion does not.
  - **A rule whose `deps` the merge keeps is not reported.** When the importing
    target merges into a rule marked `# keep`, or whose `deps` the merge after
    resolution leaves as they are (the ownership query's `resolve` state is
    `kept`: the attribute is marked `# keep`, or its value is one the merge can't
    merge), no dep resolution adds would land, so Orion reports nothing and the
    rule stays as written, as aspect-gazelle's does.
  - **A kept entry that names the file satisfies the import.** When the rule the
    target merges into names the file in `assets`, `srcs` or `data`, by a path from
    its package or a label of the main repository, in a value the merge leaves as
    it is or an entry marked `# keep` (no generated value names a file of another
    package), the import needs nothing more where no rule provides the file: Orion
    adds no dep, reports nothing and leaves the rule as it is. A label names the
    main repository with no repository, as `@//` or `@@//`, or by the name Bazel
    makes it visible as after a single `@` (`ctx.main_repo_names`): the root
    module's `repo_name`, else its `name`, so under `module(name = "probe",
    repo_name = "p")` `@probe` names no repository, or one a `bazel_dep` takes;
    and the WORKSPACE `workspace` name as written, with or without a
    `MODULE.bazel`, unless a `bazel_dep`, `use_repo` or `use_repo_rule` repository
    of the `MODULE.bazel` files takes it. Bazel makes the main repository visible by
    the `workspace` name whenever the WORKSPACE file is enabled (Bazel 7's default,
    Bazel 8 with `--enable_workspace`), and resolves a name the `MODULE.bazel` files
    give first. Under Bzlmod, with or without a `MODULE.bazel`, Bazel reads
    `WORKSPACE.bzlmod` in place of `WORKSPACE.bazel` and `WORKSPACE` when it exists,
    so its `workspace` name is the one, and an empty one leaves none (checked with
    Bazel 7.7.1 and 8.4.2 with `--enable_workspace`); Orion does the same, taking
    Bzlmod to be enabled, Bazel 7's and 8's default (with `--noenable_bzlmod` Bazel
    reads the WORKSPACE file beside a `WORKSPACE.bzlmod`). Orion does not know
    whether the WORKSPACE file is enabled, so it
    accepts the name either way: where it is not, Bazel fails on the label itself,
    and accepting it only spares a run that would otherwise fail. Only this
    check reads those names:
    what a rule holds of its own package, as a pinned `srcs` (`_pinned_src_files`)
    or a value the merge leaves as it is (`_merged_rule_holds`), counts an entry
    of any named repository as holding nothing. The file's label is in the nearest
    package above it: a directory holding a BUILD file, or one below the
    importer's that the run generates a rule in. Any other kept `assets` does not
    exempt the import: the dep goes in `deps`, which the merge still owns.
  - **Which package a file is in is decided where its import is collected.**
    Generation marks an import of a file outside the target's directory, or below a
    subdirectory that is a package, the walk's or one the run writes
    (`ctx.generates_rules`), which resolution cannot tell. Resolution reports a
    marked import whose only answer is that raw file, named exactly: an import that
    reaches a source by an implicit extension or as an index is no asset.

  Repros, against the prebuilt-v0.0.30 binary:
  - the root's `main.ts` importing `./img/logo.svg`, `img/BUILD.bazel` holding only
    a comment (`orion-regressions/js_subpackage_asset`): aspect-gazelle writes `deps
    = ["//img:logo.svg"]`; Orion fails the run, as it does for an asset named
    `lögo.svg`, a name a label parser refuses
    (`orion-regressions/js_subpackage_asset_non_ascii`). Under `warn`
    (`orion-regressions/js_subpackage_asset_warn`, also importing
    `./widgets/star.svg`, which `widgets` exports beside a `ts_project`, and
    `./gen/g.svg`, a `genrule`'s output in `gen`), it warns for each and writes no
    `deps`;
  - the root's `main.ts` importing `./fresh/new.svg`, with `fresh/f.ts` beside it and
    no BUILD file (`orion-regressions/js_subdir_assets_new_package_warn`): the run
    writes `fresh/BUILD.bazel`, so the file is of another package; aspect-gazelle
    writes `deps = ["//fresh:new.svg"]`, Orion warns;
  - `app/main.ts` importing `../shared/s.svg`, `shared` holding no BUILD file
    (`orion-regressions/js_parent_dir_asset_warn`): a file of the root package that
    no rule holds; aspect-gazelle writes `deps = ["//shared:s.svg"]`, Orion warns,
    and both resolve `../lib/held.svg` to `//lib`, whose own source makes it an
    asset.

  The file-specifier entry above meets this one where its import names a data file:
  `orion-regressions/js_file_import_not_package` (`../jquery/l10n.json`) and the
  tier-3 cases `aspect-starters-js/fuzz/s9102-229` (`../@eslint/js/l10n.json`, in a
  directory with no BUILD file), `aspect-starters-js/fuzz/s777-103` and
  `bazel-contrib-publish-to-bcr/fuzz/s777-118` (the same, of a `l10n.json` in a
  directory named like an npm package) fail the run with this report. The boundaries,
  settled by the reference, where both agree:
  `orion-regressions/js_subpackage_asset_provided` (`img`'s hand-written `js_library`
  `assets` lists `logo.svg`, and both depend on `//img:assets`) and
  `orion-regressions/js_subdir_assets_new_package_provided` (`fresh/f.ts` imports
  `./new.svg` too, so `//fresh` holds it and both depend on `//fresh`).

  Kept rules, each with `app/main.ts` importing `../shared/s.svg`, which `shared`
  only exports (`exports_files(["s.svg"])`): `app`'s `ts_project` with `assets =
  ["//shared:s.svg"]` marked `# keep`
  (`orion-regressions/js_other_package_asset_kept_assets`): aspect-gazelle adds
  `//shared:s.svg` to `deps`; Orion leaves the rule as it is and exits 0, the kept
  entry satisfying the import. With the kept `assets` naming `//shared:t.svg`
  instead (`orion-regressions/js_other_package_asset_kept_assets_other_file`),
  aspect-gazelle adds the same; Orion fails the run, as nothing satisfies the
  import. With the kept entry written by the module's name, `@probe//shared:s.svg`
  under `module(name = "probe")`
  (`orion-regressions/js_other_package_asset_kept_assets_module_name`), or by its
  `repo_name`, `@p//shared:s.svg` under `module(name = "probe", repo_name = "p")`
  (`orion-regressions/js_other_package_asset_kept_assets_repo_name`),
  aspect-gazelle adds `//shared:s.svg` to `deps`; Orion leaves the rule as it is.
  With the entry written `@probe//shared:s.svg` under `module(name = "probe",
  repo_name = "p")`
  (`orion-regressions/js_other_package_asset_kept_assets_module_name_under_repo_name`),
  where Bazel finds no repository visible as `@probe`, or with `bazel_dep(name =
  "y", repo_name = "probe")` too
  (`orion-regressions/js_other_package_asset_kept_assets_module_name_of_dep`), where
  it is dependency `y`'s file, aspect-gazelle adds the same; Orion fails the run, as
  nothing satisfies the import. With the entry written by the WORKSPACE name,
  `@foo//shared:s.svg` under `workspace(name = "foo")`, beside an empty
  `MODULE.bazel` (`orion-regressions/js_other_package_asset_kept_assets_workspace_name`)
  or `module(name = "probe")`
  (`orion-regressions/js_other_package_asset_kept_assets_workspace_name_beside_module`),
  aspect-gazelle adds `//shared:s.svg` to `deps`; Orion leaves the rule as it is.
  With `bazel_dep(name = "y", repo_name = "foo")` too
  (`orion-regressions/js_other_package_asset_kept_assets_workspace_name_of_dep`),
  where Bazel 7 resolves `@foo` to dependency `y`, aspect-gazelle adds the same;
  Orion fails the run. With `workspace(name = "baz")` in `WORKSPACE.bzlmod` and the
  entry written `@baz//shared:s.svg`
  (`orion-regressions/js_other_package_asset_kept_assets_workspace_bzlmod_name`),
  aspect-gazelle adds `//shared:s.svg` to `deps`; Orion leaves the rule as it is.
  With an empty `WORKSPACE.bzlmod` and the entry written `@foo//shared:s.svg`
  (`orion-regressions/js_other_package_asset_kept_assets_workspace_name_hidden_by_workspace_bzlmod`),
  where Bazel finds no repository visible as `@foo`, aspect-gazelle adds the same;
  Orion fails the run.
  The boundaries, settled by the reference, where both exit 0:
  `orion-regressions/js_other_package_asset_kept_rule` (the rule marked `# keep`,
  which both leave as it is), `orion-regressions/js_other_package_asset_kept_deps`
  (`deps = []` marked `# keep`, which both keep, dropping the `assets` the target
  does not generate) and
  `orion-regressions/js_other_package_asset_kept_assets_provided` (`shared`'s
  `js_library` `s` lists `s.svg`, so both depend on `//shared:s` beside the kept
  `assets`).
  Upstream: https://github.com/aspect-build/aspect-gazelle/pull/470.
- **A relative import never resolves to an ambient module.** When an import
  resolves to nothing, aspect-gazelle's `resolveImportTypes` looks its workspace path
  up among the names of `declare module` statements, so a root-level `./lib/thing`,
  the path `lib/thing`, resolves to the rule of a file declaring `declare module
  "lib/thing"`. TypeScript matches an exact-name ambient module declaration such as
  that one only against a non-relative module name, so it never applies to
  `./lib/thing`; only a pattern declaration such as `declare module "*.svg"` can
  match a relative import, and neither engine reads patterns, as aspect-gazelle
  looks the path up as an exact name. Orion looks `declare module` names up only for
  a package specifier (see JS specifier classes in
  [Index and resolve](#index-and-resolve)). Repros, against the
  prebuilt-v0.0.30 binary, each with `main.ts` importing `./lib/thing`, which no file
  provides, and `types/m.d.ts` declaring `declare module "lib/thing"`:
  - with `# gazelle:js_validate_import_statements off` at the root
    (`orion-regressions/js_file_import_not_ambient_module`): aspect-gazelle writes
    `deps = ["//types"]` for `//:root`; Orion writes no `deps`.
  - with validation on, the default
    (`orion-regressions/js_file_import_not_ambient_module_error`): aspect-gazelle
    writes the same and exits 0; Orion exits 1 with `Failed to validate
    dependencies for target "//:root": Import "./lib/thing" from "main.ts" is an
    unknown js dependency` and writes nothing.

  The boundary, settled by the reference:
  `orion-regressions/js_package_import_ambient_module`, the first tree importing the
  bare `lib/thing`, which both resolve to `//types`. Upstream: none filed yet.
- **No statement of an import replaces another.** aspect-gazelle keys a target's
  imports by workspace path in a sorted set whose `Put` replaces, so of two statements
  naming one path it keeps the later, and its result depends on their order: within a
  file, its imports come before its JSX references and those before its `url()`
  references; across a target's files, the order is the one in which its parallel
  parse of them finishes, which varies from run to run. Orion keys an import by its
  class, origin and mode as well as its name, and merges the statements of one key
  whatever their order (see JS specifier classes and import identity in
  [Index and resolve](#index-and-resolve)). Repros, against the prebuilt-v0.0.30
  binary:
  - two spellings of one name: with a tsconfig mapping `foo` to `lib/foo`, no `foo`
    file at the root, `lib/foo.ts`, and `main.ts` importing `./foo` then `foo`
    (`orion-regressions/js_duplicate_spelling_bare_last`): aspect-gazelle keeps
    `foo`, resolves it to `//lib`, writes `deps = ["//lib"]` for `//:root` and exits
    0 without checking `./foo`, while with `foo` then `./foo` it fails on `./foo`.
    Orion keeps both imports and fails on the unresolved `./foo` in either order,
    exiting 1 with `Failed to validate dependencies for target "//:root": Import
    "./foo" from "main.ts" is an unknown js dependency`, which writes nothing.
  - a tsconfig `types` entry and an import of the same package: with a pnpm project
    depending on `jquery` and `@types/jquery`, a `tsconfig.json` whose `types` are
    `["./local.d.ts", "jquery"]`, and a `local.d.ts` importing `jquery`
    (`orion-regressions/js_tsconfig_types_local_then_package`): aspect-gazelle
    keeps the later `types` entry, which adds only its `@types` package, and gives
    the root's `ts_config` `deps = [":node_modules/@types/jquery", ":root"]`;
    Orion's merged import is not types-only, since `local.d.ts`'s import is not,
    so it also adds `:node_modules/jquery`.
  - a data file named by JSX in one file and by an import in another: with
    `# gazelle:js_assets jsx` at the root, `a.png`, an `a.tsx` rendering
    `<img src="./a.png" />` and a `b.ts` importing `./a.png`
    (`orion-regressions/js_assets_jsx_in_other_file`): aspect-gazelle writes
    `assets = ["a.png"]` for `//:root` when it keeps the JSX reference and
    `deps = [":a.png"]` when it keeps the import, which `js_assets jsx` does not
    collect, 9 and 3 times in 12 runs. Orion's merged import comes from JSX too, so
    it always writes `assets = ["a.png"]`.

  The boundaries, settled by the reference, where both agree:
  `orion-regressions/js_duplicate_spelling_bare_first`, `foo` then `./foo`, which
  both fail on, and `orion-regressions/js_tsconfig_paths_bare_import`, `foo` alone,
  which both resolve to `//lib`;
  `orion-regressions/js_tsconfig_types_package_then_local`, the `types` entries in
  the other order, where aspect-gazelle keeps the import of `local.d.ts` and both
  depend on `jquery` and `@types/jquery`; and
  `orion-regressions/js_assets_jsx_after_import` and
  `orion-regressions/js_assets_url_after_import`, one file importing `a.png` and
  referencing it by JSX or by `new URL("a.png", import.meta.url)` under
  `js_assets jsx` or `js_assets url`, where aspect-gazelle keeps the later
  reference and both write `assets = ["a.png"]`. Upstream: none filed yet.
- **A rule provides only the files it holds after the merge.** aspect-gazelle's JS
  `Imports` indexes a generated rule by the sources its generator chose
  (`ts_project_info.sources`), whatever the merge left in the rule, so a rule whose
  `srcs` or `assets` is pinned is indexed as providing files it does not hold, and
  an importer depends on a target without the file. Orion indexes it by the files
  the merged rule holds (see [Index and resolve](#index-and-resolve)), as Gazelle's
  own languages do, and reports an import of a file only such a rule was generated
  to provide at the importer's `js_validate_import_statements` severity, naming the
  rule and the file, rather than depending on the raw file, which a `deps` does not
  take. Repros, against the prebuilt-v0.0.30 binary:
  - a `ts_project` whose `srcs` is marked `# keep` and lists only `index.ts`, which
    imports `./data.json`, and `app/main.ts` importing `../lib/data.json`
    (`orion-regressions/js_index_pinned_srcs_data_file`): aspect-gazelle writes
    `deps = ["//lib"]` for `//app` and nothing for `//lib`, whose import counts as a
    self-import, and exits 0; Orion fails the run, writing nothing, with
    `Import "../lib/data.json" from "app/main.ts": //lib's kept srcs don't hold
    data.json; add it to //lib's srcs`. Under `js_validate_import_statements warn`
    (`orion-regressions/js_index_pinned_srcs_data_file_warn`) Orion warns for both
    imports and writes no dep.
  - a `ts_project` whose `assets` is marked `# keep` and lists only `other.svg`,
    with `# gazelle:js_asset_files *.svg` matching `lib/logo.svg`, and
    `app/main.ts` importing `../lib/logo.svg`
    (`orion-regressions/js_index_kept_assets_asset_files`): aspect-gazelle writes
    `deps = ["//lib"]` for `//app`; Orion fails the run with `Import
    "../lib/logo.svg" from "app/main.ts": //lib's kept assets don't hold logo.svg;
    add it to //lib's assets`, and under `warn`
    (`orion-regressions/js_index_kept_assets_asset_files_warn`) warns and writes no
    dep.
  - a `ts_project` whose `srcs` is `glob(["*.ts"])`, a value the merge cannot
    merge, not marked `# keep`, with the same imports of `data.json`
    (`orion-regressions/js_index_glob_srcs_data_file`): aspect-gazelle writes
    `deps = ["//lib"]` for `//app` and exits 0; Orion fails the run with
    `Import "../lib/data.json" from "app/main.ts": //lib's srcs glob(...) doesn't
    hold data.json; make it match data.json`.

  The boundaries, settled by the reference, where both index the generated files:
  `orion-regressions/js_index_owned_srcs_data_file` and
  `orion-regressions/js_index_owned_assets_asset_files`, the same trees with the
  attribute not pinned, where `lib` lists the file and `app` depends on `//lib`.
  The same rule pinned in other ways agrees with the references:
  `orion-regressions/js_index_pinned_srcs_filegroup` (a pinned `srcs` listing a
  `filegroup` of the file), `orion-regressions/js_index_pinned_srcs_macro_target`
  (one listing a target a macro creates), `orion-regressions/js_index_pinned_js_library_asset_files`
  (a `js_library` with pinned `srcs` and a `js_asset_files` match, which both fail
  on, the shape aspect-gazelle #491 refuses), `orion-regressions/go_index_pinned_srcs`
  (a Go rule is found by its `importpath` whatever `srcs` holds) and
  `orion-regressions/python_index_pinned_srcs` (Gazelle indexes the merged
  `srcs`). Upstream: none filed yet.
  Tier-3 cases of it, fuzzing findings from `js-pin-srcs` and `js-attr-value`, where a
  pinned `srcs` or a glob `assets` lacks a file the rule's own source imports, each
  settled with Orion's output (`reference_skew`
  `orion-regressions/js_index_pinned_srcs_data_file` or, for a glob,
  `orion-regressions/js_index_glob_srcs_data_file`):
  `aspect-build-rules_terser/fuzz/s9103-101`,
  `aspect-build-rules_terser/fuzz/s9103-200`, `aspect-starters-js/fuzz/s9101-2`,
  `aspect-starters-js/fuzz/s9103-245`, `bazel-contrib-publish-to-bcr/fuzz/s9102-74`,
  `bazel-contrib-publish-to-bcr/fuzz/s9103-17`,
  `bazel-contrib-publish-to-bcr/fuzz/s9104-128`, `elide-dev-vscode/fuzz/s9102-20`.
- **Two proto packages that would generate one rule name fail the run.** When two
  groups of a directory's protos would generate a `proto_library` of one name, as an
  empty `.proto` file, which has no package statement and so takes the directory's
  name, does beside a package whose last component is the directory's name in proto
  package mode, or as two files whose names end in the same identifier, such as
  `a.v1.proto` and `b.v1.proto` (both `v1_proto`), do in proto file mode, Orion
  fails the run with `proto/duplicate-rule` and writes nothing. The error names the
  directory, each package with its files (in file mode, each file), and the rule,
  and says how to tell them apart:

  ```
  //x: proto package example.x (a.proto, b.proto) and the protos with no package statement (empty.proto) would each generate proto_library x_proto; give one of them another package, or add `# aspect:proto file` to the directory's BUILD file to generate a proto_library per file
  //x: a.v1.proto and b.v1.proto would each generate proto_library v1_proto; rename one of the files
  ```

  Gazelle generates a `proto_library` for each package under the one name: a new
  BUILD file gets both, which Bazel rejects, and an existing rule of that name is
  merged with one of them, picked by Go map iteration, so from run to run the rule
  holds one package's files or the other's, and the other package's files are in no
  rule (against the pinned binary, 11 of 12 runs gave the empty file's). The case is
  `orion-regressions/proto_package_mode_shared_rule_name`; the boundary, settled by
  the reference, is the same tree without `x/empty.proto`,
  `orion-regressions/proto_package_mode_one_package`, where both leave the rule as
  it is. In file mode Gazelle likewise writes a `proto_library` for each file
  under the one name, logs `multiple rules found with label //x:v1_proto` and exits
  0; the order of the two rules varies from run to run (against the pinned binary,
  4 of 40 runs put `b.v1.proto`'s first). The case is
  `orion-regressions/proto_file_mode_shared_rule_name`; the boundary, settled by
  the reference, is the same tree with `b.v2.proto` in place of `b.v1.proto`,
  `orion-regressions/proto_file_mode_distinct_rule_names`, where both generate
  `v1_proto` and `v2_proto`. Upstream: none filed yet (bazel-gazelle).
  Tier-3 cases of it, settled with Orion's output (`reference_skew`
  `orion-regressions/proto_package_mode_shared_rule_name`):
  `atoms-co-splitter/fuzz/s101-51`, where the empty `util0.proto` and the package
  `atoms.splitter.private` would both generate `private_proto`, and
  `atoms-co-splitter/fuzz/s7103-1133`, where the empty `core0.proto` and
  `atoms.splitter` would both generate `splitter_proto`.
- **Of several proto packages named after the directory, the first file's is
  taken.** In the default proto mode a directory gets one `proto_library`:
  Gazelle's `selectPackage` takes, of a directory's several packages, one whose
  Go package name (from `go_package`, else the package) is the directory's, and
  when several are, whichever its iteration over a Go map reaches first, so from
  run to run the rule holds one package's files or another's. Orion's proto
  language takes the package of the first file, in name order, that is so named:
  one of the reference's outputs, the same on every run. Accepted tier-3 case,
  whose reference output varies (`accepted`):
  `openconfig-gnsi/fuzz/s101-176`, where `credentialz/` holds
  `credentialz.proto` (package `gnsi.credentialz.v1`) and a new `api0.proto`
  with no package statement, both with a `go_package` ending in `credentialz`;
  against the pinned Gazelle 2.0.0-beta.3 binary, 34 of 40 runs took
  `api0.proto`'s package, Orion's choice, and 6 `credentialz.proto`'s. Upstream:
  none filed yet (bazel-gazelle).
- **Two generated rules of one name that the merge appends fail the run after it
  writes.** A language may generate two rules of one name in a directory, as
  rules_python does for two test files of one base name in different subdirectories
  of a package under `generation_mode update_only`. The merge matches each with an
  existing rule on its own, as Gazelle's does, so where each matches a rule of its
  own (rules renamed by hand and marked `# keep`, found by `match_attrs`) the BUILD
  file is right and nothing is reported. Where neither matches, Gazelle appends both:
  the package then holds two rules of one name, which Bazel rejects, and the
  reference exits 0, its index only logging `multiple rules found with label
  //fresh:run`. Orion writes the same file and reports
  `<lang>/duplicate-rule` at severity failing, from the language that appended the
  rule, so every file is written and the run exits 1:

  ```
  //fresh: 2 rules are named run (tool_runner, tool_runner), which Bazel rejects; give all but one of them another name
  ```

  Only a name the merge appends counts: two rules of one name a BUILD file already
  holds, which no generated rule joins, are the user's. The case is
  `orion-regressions/orion_duplicate_rule_names_fresh`; the boundary, settled by the
  reference, is `orion-regressions/orion_duplicate_rule_names`, where each rule merges
  into a renamed one and both leave the file as it is. The reference behaviour is
  Gazelle's merge, which rules_python's generation reaches. Two languages
  reach it too, each generating a rule named after a directory: a new empty
  BUILD file in a directory holding a header and an `__init__.py` gets a
  `cc_library` and a `py_library`, both named after the directory. The error is
  the core's own, so under aspect-gazelle's v1 core too the run writes every file
  before it exits 1, unlike an error of severity failing that a language reports
  (see Errors). Upstream: none filed yet. Tier-3 cases of it, settled with Orion's
  output (`reference_skew` `orion-regressions/orion_duplicate_rule_names_fresh`):
  `hofbi-bazel-ide/fuzz/s1230-7146`, where the new `examples/cpp/include/BUILD.bazel`
  gets `cc_library` and `py_library` rules named `include`;
  `hofbi-bazel-ide/fuzz/s1228-415`, where a new `model0.cc` gives `examples/py` a
  `cc_library` named `py` beside its `py_library`; and
  `hofbi-bazel-ide/fuzz/s1228-765`, where a new package holding only a `fuzz0.py`
  with a main block gets a `py_binary` and a `py_library`, both named `fuzz0`.
- **A generated rule is indexed and resolved by the language that generated it.**
  Gazelle v2's meta-resolver hands a generated rule to the language that generated
  it, with the kind one `map_kind` step before the rule's, and Orion's core does the
  same for every language (`KindState::resolver`): the rule is indexed by the
  `provides` it backs, or else by its language's `imports` hook, and resolved by its
  `resolve`, whatever `map_kind` renamed it to. aspect-gazelle's vendored
  meta-resolver looks every rule up by its kind alone, read through one `map_kind`
  step, so a JS or Kotlin rule the run renames two or more steps down a chain is read
  as the kind one step before the chain's end, which no language declares, and is
  neither indexed nor resolved: an import of it from another package resolves to the
  raw file in JS (`//a:lib.ts`, which Bazel rejects in `deps`) and fails a Kotlin
  run (`unknown kotlin dependency`), and the rule's own imports go unresolved, so it
  gets no `deps`. An existing rule the run does not generate is read by its kind as
  in both references, so a hand-written rule two steps down holds nothing (see the
  entry on a subdirectory's file). Repro, against the prebuilt-v0.0.30 binary:
  `a/BUILD.bazel` with `# gazelle:map_kind ts_project my_ts //:my.bzl` and
  `# gazelle:map_kind my_ts my_ts2 //:my2.bzl`, `a/lib.ts`, and a root `main.ts`
  importing `./a/lib` (`orion-regressions/js_map_kind_chain_generated_provider`):
  aspect-gazelle writes `//a` as a `my_ts2` and gives `//:root`
  `deps = ["//a:lib.ts"]`; Orion gives it `deps = ["//a"]`. The other fixtures:
  `orion-regressions/js_map_kind_chain_generated_importer`, the chain on the
  importer, `app/`, whose `../lib` the root's `ts_project` provides, where Orion
  gives `//app` `deps = ["//:root"]` and aspect-gazelle none;
  `orion-regressions/kotlin_map_kind_chain_generated_provider`, a `kt_jvm_library`
  chain on `lib/`, where aspect-gazelle fails the run on `app`'s import of
  `x.lib.Lib` and Orion gives `//app` `deps = ["//lib"]`; and
  `orion-regressions/kotlin_map_kind_chain_generated_importer`, the chain on `app/`.
  Indexing such a rule can also make an import ambiguous, which fails the run where
  aspect-gazelle resolves it: with the chain on `lib/`, whose `Lib.kt` is in package
  `x.lib`, `other/Other.kt` in `x.lib` too, and `app/Helper.kt` importing
  `x.lib.Other` (`orion-regressions/kotlin_map_kind_chain_generated_ambiguous`),
  aspect-gazelle indexes only `//other` and gives `//app` `deps = ["//other"]`;
  Orion fails with `resolved to multiple targets (//lib, //other)`, as both do with
  one step, so the outcome is the same at any chain length. The error names the fix,
  the `gazelle:resolve` directive, which Orion reads as `# aspect:resolve` too.
  The boundaries, settled by the reference, where both agree:
  `orion-regressions/js_map_kind_one_step_generated` and
  `orion-regressions/kotlin_map_kind_one_step_generated` (one step: both index and
  resolve the rules), `orion-regressions/kotlin_map_kind_one_step_generated_ambiguous`
  (one step: both fail the run on the ambiguous import),
  `orion-regressions/kotlin_map_kind_chain_generated_ambiguous_resolved` (the chain,
  with `# aspect:resolve kotlin x.lib.Other //other`: both give `//app` `deps =
  ["//other"]`), and, where Gazelle v2 is the reference,
  `orion-regressions/go_map_kind_chain_generated` (two steps: both resolve `b`, and
  Go's `imports` hook, which indexes only a `go_library`, reads `a` as a `my_go`, so
  the import is unrecognized) and `orion-regressions/python_map_kind_chain_generated`
  (two steps: Python indexes and resolves the rules whatever their kind, so `//b`
  depends on `//a`). Upstream: none filed yet.
- **The JS collision check follows the whole `map_kind` chain.** Before it writes a
  source rule, JS fails the run when an existing rule of the target's name is of a
  kind the target cannot take over. aspect-gazelle takes a source kind, or the kind
  one `map_kind` step gives it, so under a chain of two or more steps the rule its
  own run renamed to the chain's end clashes on the next run: a second run over its
  own output fails with `a target of kind "my_ts2" with the same name already
  exists`. Orion takes any kind the chain gives a source kind, at any step, the end
  included (`_kind_chain`), which is the rule the merge renames the target to, so the
  second run changes nothing. A source kind a directive maps is still refused, as in
  aspect-gazelle. Repro, against the prebuilt-v0.0.30 binary: run twice over
  `a/lib.ts` and an `a/BUILD.bazel` with `# gazelle:map_kind ts_project my_ts
  //:my.bzl` and `# gazelle:map_kind my_ts my_ts2 //:my2.bzl`: the first run writes
  `my_ts2(name = "a", srcs = ["lib.ts"])` and exits 0, the second fails with the
  clash. Fixtures: `orion-regressions/js_map_kind_chain_first_run`, the first run, a
  `ts_project` chain in `a/` and a `js_library` chain in `b/`, where both agree, and
  `orion-regressions/js_map_kind_chain_second_run`, its output as input, with the
  root's import of `./a/lib`, which changes nothing in Orion and fails
  aspect-gazelle; `orion-regressions/js_map_kind_chain_later_step_existing`, an
  existing `my_ts2` under a chain of three steps, which Orion renames `my_ts3` and
  aspect-gazelle refuses; and `orion-regressions/js_subdir_asset_mapped_kind_chain_ts_rerun`,
  the output of `orion-regressions/js_subdir_asset_mapped_kind_chain_ts` as input,
  which changes nothing in Orion and fails aspect-gazelle on `//:root`. The
  boundaries, settled by the reference, where both agree:
  `orion-regressions/js_map_kind_chain_first_step_existing` (an existing `my_ts`,
  the first step, renamed `my_ts2`) and
  `orion-regressions/js_map_kind_unmapped_existing_clash` (an existing `ts_project`
  under `map_kind ts_project my_ts`, which both refuse). Upstream: none filed yet.
- **JS removes a deleted package's rule at any step of the `map_kind` chain.** When
  a directory no longer has the sources of a source rule, JS marks the existing rule
  of its name empty, so the merge deletes it. aspect-gazelle marks it only when its
  kind is a source kind or the kind one `map_kind` step gives one, and the empty rule
  takes that one step, so under a chain of two or more steps the rule stays, naming
  sources that are gone, and its build fails. Orion marks a rule of any kind the chain
  gives a source kind, at any step, the end included (`_kind_chain`), as the
  collision check reads it, and the empty rule follows the whole chain to the kind
  the merge renames the existing rule to; the load fix-up then knows the `.bzl` file
  of every step, so it drops the symbols the removal leaves unused. Repro, against
  the prebuilt-v0.0.30 binary: a root BUILD file with `# gazelle:map_kind ts_project
  my_ts //:my.bzl` and `# gazelle:map_kind my_ts my_ts2 //:my2.bzl`, and an
  `a/BUILD.bazel` holding `my_ts2(name = "a", srcs = ["lib.ts"])` with no `a/lib.ts`
  (`orion-regressions/js_map_kind_chain_deleted_package`): aspect-gazelle leaves the
  rule and its load as they are; Orion removes both. With the rule a `my_ts`, the
  chain's first step, loaded from `//:my.bzl`
  (`orion-regressions/js_map_kind_chain_deleted_package_middle_kind`), aspect-gazelle
  renames it `my_ts2` and keeps it; Orion removes it and both loads. The boundary,
  settled by the reference, where both remove the rule and its load:
  `orion-regressions/js_map_kind_one_step_deleted_package` (one step, an existing
  `my_ts`). With the file also reading `my_ts` in `RULES = {"ts": my_ts}`
  (`orion-regressions/js_map_kind_chain_deleted_package_middle_kind_dict_ref`),
  aspect-gazelle leaves the rule and both loads; Orion removes the rule and the load
  of `my_ts2`, and keeps the load of `my_ts`, as the next entry describes. Its
  boundary is `orion-regressions/js_map_kind_one_step_deleted_package_kwarg_ref`.
  Upstream: none filed yet.
- **A load the file still reads is never dropped.** Gazelle's `fixLoads` drops a
  symbol of a known `.bzl` file unless the file reads it as a call's callee, a
  positional argument, a `.`'s object or a keyword argument's value. A symbol read
  anywhere else, such as a dict value or the right-hand side of a top-level
  assignment, loses its load once no rule of its kind is left, and the BUILD file
  then fails to load. Orion's load fix-up adds loads for the same reads as Gazelle,
  and keeps a known symbol, where it is loaded, while the file reads it anywhere
  outside a binding (`LoadFixer::fix`). Repro, against the prebuilt-v0.0.30
  binary: a root BUILD file with `# gazelle:map_kind ts_project my_ts //:my.bzl`,
  and an `a/BUILD.bazel` loading `my_ts`, holding `my_ts(name = "a", srcs =
  ["lib.ts"])` with no `a/lib.ts`, and `RULES = {"ts": my_ts}`
  (`orion-regressions/js_map_kind_one_step_deleted_package_dict_ref`) or `RULE =
  my_ts` (`orion-regressions/js_map_kind_one_step_deleted_package_assign_ref`):
  both remove the rule; aspect-gazelle drops the load and Bazel then fails with
  `name 'my_ts' is not defined`; Orion keeps it. The boundaries, settled by the
  reference: `with_rule(name = "b", rule = my_ts)`
  (`orion-regressions/js_map_kind_one_step_deleted_package_kwarg_ref`), where both
  keep the load, and `orion-regressions/js_map_kind_one_step_deleted_package`, where
  nothing reads `my_ts` and both drop it. Upstream: none filed yet.
- **`map_kind` renames a generic kind in a rule's first argument.** Gazelle's
  update renames a rule's first argument, as in `maybe(filegroup, ...)`, when it
  names a kind of its kind table. Gazelle v2's table holds its generic kinds,
  `filegroup` and `alias`, besides its languages' kinds, and Orion's core reads the
  same table, so under `# gazelle:map_kind filegroup my_fg //:fg.bzl` both rename
  the argument and load `my_fg`. aspect-gazelle's update builds its table from its
  languages' kinds alone, so it leaves an argument naming a generic kind no
  extension registers as it is, and the macro still gets the kind the user mapped
  away from. A `ctx.targets.remove` mark takes its kind info from the mappings
  aspect-gazelle made, so the argument Orion renames does not count as the last
  kind mapped to the mark's kind. Repro, against the prebuilt-v0.0.30 binary: a
  BUILD file mapping `lint_test` and `filegroup` to `my_lint_test`, with a
  `my_lint_test` named `stale`, a `lint_test` and then a `maybe(filegroup, ...)`,
  and an extension that registers `lint_test` and removes `stale`
  (`orion-regressions/orion_port_remove_maybe_generic`): both delete `stale` and
  rename the `lint_test`; aspect-gazelle leaves `maybe(filegroup, ...)`, Orion
  writes `maybe(my_lint_test, ...)`. The boundaries, settled by the reference:
  `orion-regressions/orion_port_remove_matrix`, whose `maybe_declared` directory
  holds a `maybe(lint_test, ...)` that both rename, and, where Gazelle v2 is the
  reference, `orion-regressions/go_map_kind_maybe_generic`, whose
  `maybe(filegroup, ...)` and `maybe(alias, ...)` both rename. Upstream: none filed
  yet.
- **A directory argument named `..foo` is inside the repository.** Gazelle checks a
  directory argument with `isDescendingDir`, which takes the argument's path from
  the repository root, `filepath.Rel(root, dir)`, to be outside it whenever it
  starts with `..` (`strings.HasPrefix(rel, "..")`), so it rejects a directory of
  the repository whose name starts with `..`, such as `..foo`, as `..foo: not a
  subdirectory of repo root <root>`. Orion rejects only a path that leaves the
  root, one whose first component is `..`, and updates `..foo`. Repro, against the
  pinned Gazelle v2 binary: a repository with `..foo/x.bzl` and the argument
  `..foo` (`orion-regressions/dir_arg_dotdot_name`): Gazelle exits 1 with that
  error and writes nothing; Orion writes `..foo/BUILD.bazel` with its
  `bzl_library`. The boundary, settled by the reference, is the argument `..`
  (`orion-regressions/dir_arg_parent`), which both reject with `..: not a
  subdirectory of repo root <root>`. Upstream: none filed yet (bazel-gazelle).
- **A file git tracks is never left out for a `.gitignore`.** A `.gitignore`
  applies only to files git does not track, as git itself reads it ("Files already
  tracked by Git are not affected", gitignore(5)). aspect-gazelle's walk leaves out
  whatever its patterns match, tracked or not. Cockroach tracks 20 files git's own
  rules ignore and michelangelo 6 (`go/base/env/*`, matched by `env/`, and
  `go/kubeproto/tags/*`); on michelangelo with the BUILD files of those two
  directories deleted and `.gitignore` honoured, leaving tracked files out leaves
  both unwritten and 11 other BUILD files without their `//go/base/env` and
  `//go/kubeproto/tags` deps, which breaks the build, while Orion writes both and
  keeps the deps (the harness's Orion run on the pinned checkout with its `.git`,
  with and without the change). When `.gitignore` files are
  honoured (`aspect generate`'s default; the harness's aspect-gazelle cases) and
  the root is in a git work tree, Orion lists an entry its patterns leave out when
  git tracks it, or a file below it, and in a directory the patterns leave out it
  lists nothing else, as git ignores the rest (`crates/orion-core/src/tracked.rs`).
  - Which files git tracks comes from `git ls-files -z --recurse-submodules` in the
    root (after `git rev-parse --git-path index --show-toplevel`), so a root below
    the top of the work tree gets paths relative to itself, and a file an
    initialised submodule tracks counts as tracked, its own `.gitignore` applying
    only to what it does not track. It runs on a thread of its own while
    directories are listed: an entry the listing meets before git answers is held
    and decided when the walk gets the directory, so git's time overlaps the
    listing's. `--recurse-submodules` costs nothing without submodules (103 ms
    against 108 ms on a 500,000-file index) and about 0.2 ms a submodule with them
    (9 ms against 18 ms for 50).
  - **Decided: git reads the caller's repository variables only under `aspect
    generate`.** `Options::inherit_git_env` passes `GIT_DIR`, `GIT_INDEX_FILE`,
    `GIT_WORK_TREE` and the rest of `git rev-parse --local-env-vars`, plus
    `GIT_CEILING_DIRECTORIES`, `GIT_DISCOVERY_ACROSS_FILESYSTEM` and
    `GIT_NAMESPACE`, through to git; `aspect generate` sets it, so a run from a
    pre-commit hook reads the index the hook commits (`git commit -a` sets an
    absolute `GIT_INDEX_FILE`). It is off by default, so the tests and the parity
    harness, run from such a hook by `orion/ci.sh`, read their fixtures'
    repositories, not the hook's.
  - Known limitation: on a case-insensitive file system, a tracked path whose case
    differs from the file's on disk (`Env/A.go` tracked, `env/a.go` on disk) is
    tracked for git but not matched by Orion's byte comparison, so the walk leaves
    the file out.
  - **Decided: every tracked file, not `git ls-files -ci --exclude-standard`.** The
    walk asks only about entries its own patterns leave out, so it lists exactly
    what they leave out and git tracks. `-ci` names only the tracked files git's own
    rules ignore, and the two readings disagree: cockroach's `pkg/ui/.gitignore` has
    `dist*/**` and `!distccl/distccl.go`; go-git's `dist*/**` leaves out
    `distccl` itself, git's only what it holds. With `-ci`, the tracked, ignored
    `distccl/assets/.gitkeep` kept `distccl`, but `distccl.go`, which git does not
    ignore, was not named, so the run deleted `distccl`'s `go_library` and
    `//pkg/cmd/cockroach`'s dep on it. Listing every tracked file also leaves
    `.git/info/exclude` and `core.excludesFile` out of it, which the walk does not
    read, keeps a `.gitignore` edit from changing the answer, and is faster (a
    median of 14 ms against 74 ms on cockroach's 20,514 files). The answer is the
    output itself, sorted, with two offsets per path (1.1 MB on cockroach).
  - Cost, measured with the profiling build on a cockroach checkout with `.git`
    and `.gitignore` honoured, 12 interleaved runs each: cold (an empty extraction
    cache) 0.613 s against 0.608 s without the change, warm 0.412 s against 0.411
    s; the walk stage takes 23.5 ms against 21.6 ms and setup, which the listing
    overlaps, 93 ms either way, so git's 25 ms (`rev-parse` and `ls-files`) stay
    off the critical path. The output is the same: of cockroach's tracked files
    its patterns leave out, none changes a BUILD file. A watch cycle or rescan
    adds one `stat` of the index, and one of each submodule's; an index change
    adds git's 25 ms.
  - **Decided: fall back silently.** Without a work tree (no `.git` in the root or
    above it and no `GIT_DIR`, checked before git runs), without git, or on a git
    error, the walk leaves out all its patterns match, as before, and the debug log
    says why. A warning would fire on every run of the repositories that track no
    ignored file, which are most, where the answer changes nothing.
  - Watch mode: the watcher leaves `.git` out, so each cycle and each rescan
    compares the index's size, times and inode with those it had when git answered
    (the index of a linked worktree or a `GIT_INDEX_FILE` included, as `git
    rev-parse --git-path index` names it), and those of the submodules each
    `.gitmodules` names, found from the submodule's `.git` (an uninitialised
    submodule's `.git` itself, which `git submodule update --init` makes); 50
    submodules' stats take 54 us a cycle. When an index changed, git is asked
    again, and each path the new answer adds or drops, the directories that gain or
    lose their last tracked file included, changes in that cycle when its listed
    parent's patterns leave it out. A `git add -f` or `git rm --cached` alone shows
    at the next cycle or rescan (`crates/orion-core/tests/watch.rs`).
  - Repro: `orion-regressions/js_gitignored_tracked` (Orion's output), whose
    `gitTracked.txt` tracks `env/env.ts` and `kept.gen.ts`, matched by `env/` and
    `*.gen.ts`: `//env` is generated from `env.ts` alone, without the untracked
    `env/scratch.ts`, and `//:root` holds `kept.gen.ts` and depends on `//env`;
    aspect-gazelle reports both imports as unknown dependencies. The boundary,
    settled by the reference, is the same tree with neither file tracked
    (`orion-regressions/js_gitignored_untracked`), where both report all three
    imports. Upstream: none filed yet.
- **A subdirectory with a BUILD file is a package in a partial run too.** Under
  `# gazelle:cc_group subdirectory`, a directory's rules take the files of a
  subdirectory its `cc_group_subdirectory_*` patterns match, unless the
  subdirectory is a package. gazelle_cc tells that from the directories the run
  has configured with a BUILD file or generated rules in (`buildFileDirRels`),
  so a partial run (`-r=false <dir>`), which visits no subdirectory of `<dir>`,
  counts none of them as a package: it takes their files into `<dir>`'s rules,
  whose sources then lie in another package, which Bazel rejects. Orion's C/C++
  language asks the core whether the walk finds a BUILD file in the
  subdirectory, which it answers whatever the run visits (`_subdir_kind`), so a
  partial run groups a subdirectory with a BUILD file as a full run does. A
  subdirectory with none is a package, as in gazelle_cc, only when the run
  generates a rule there with the C/C++ language or one before it in the run
  order. Repro, against the prebuilt-v0.0.30
  binary and the Gazelle 2.0.0-beta.3 binary alike: `lib/BUILD.bazel` with
  `# gazelle:cc_group subdirectory`, `# gazelle:cc_group_subdirectory_test tests`
  and a `cc_test` of `tests/lib_test.cc`, and an empty `lib/tests/BUILD.bazel`,
  run with `-index=lazy -r=false lib`
  (`orion-regressions/cc_subdirectory_package_partial_run`): both keep the
  `cc_test`; Orion removes it, its only source being `lib/tests`'. The boundary,
  settled by the reference, is the same tree run over the whole repository,
  `orion-regressions/cc_subdirectory_package_full_run`, where both remove it
  and give `lib/tests` a `cc_test` of its own. Upstream: none filed yet
  (gazelle_cc). Tier-3 cases of it, settled with Orion's output
  (`reference_skew` `orion-regressions/cc_subdirectory_package_partial_run`):
  `hofbi-bazel-ide/fuzz/s1228-19142` and `hofbi-bazel-ide/fuzz/s1228-2009`, an
  empty BUILD file in `examples/cpp/tests` and a partial run of `examples/cpp`,
  whose `cpp_test` lists `tests/math_utils_test.cpp`, and
  `hofbi-bazel-ide/fuzz/s1228-1992`, an empty BUILD file in
  `examples/cpp/include` and the same partial run, where the reference keeps
  `include/math_utils.h` in the `hdrs` of `examples/cpp`'s `cc_library` and Orion
  leaves it to `examples/cpp/include`, which the run does not generate.

### Scoreboard and ratchet

- `orion/parity/scoreboard.json` holds pass and fail per case.
- A case that passes on the branch may never fail again; the lander enforces this.
- Failures are grouped by signature (language, kind, attribute, directive, diff shape)
  so agents fix causes.
- Wall time against the reference on the large tier-2 repos is recorded beside the
  scoreboard (see [Performance](#performance)).

### Performance

Goal 3 is measured by `orion-parity tier2 bench`, which `orion/parity/perf/bench.sh`
runs over a fixed set of tier-2 repositories:

- Per repository, the regenerate-repo case and the no-op case, each run on a fresh
  copy by the pinned reference binary and by Orion, cold (empty extraction cache),
  warm (a fresh copy with the cache filled) and, for the no-op case, rerun on the
  same tree. Orion runs as `aspect generate` runs the pipeline: the default worker
  count, a persistent cache, the CLI's allocator, with the case's arguments
  translated as the harness translates them.
- Wall time, user and system time, peak RSS and the load average per run, and
  whether the run wrote the expected BUILD files; only identical runs count.
- `ASPECT_GENERATE_TIMINGS=1` makes a run report each stage's wall time, each language's
  callback time per hook and its `ctx.data` handling time, and the extraction
  cache's counts (`tier2 bench --timings` records it per run).

Every number is from cargo's `profiling` profile, the shipped release settings, with
mimalloc in secure mode as the CLI ships it.

`orion/parity/perf/results.md` records the measurements. The first found Orion slower
than the references on all five repositories timed. After the changes it lists, one
per measured hotspot, Orion is faster than the references in every cell but one:
bazel-contrib-publish-to-bcr's no-op cold, about 5 ms behind, where extracting the JS
sources on an empty cache and loading the extension (5 ms of AXL) make the gap.
Cockroach runs in 0.70-0.81 s against 1.41-1.49 s. Peak memory is 1.2x to 1.7x the
references'. Live data peaks below the references' whole RSS on the smaller
repositories; the rest is mimalloc's secure mode, whose pages each thread touches
more of than it uses. On synthetic trees of 2,000 JS packages it is 1.5x to 1.9x,
live data about the reference's RSS: the index refers to imports where its records
hold them, and a `ctx.data` layer holds only what its `configure` changed.

How the core uses threads follows from those measurements: a stage of n jobs runs on
at most n / 16 threads (`pool::threads_for`), the directory listing adds threads as
its queue grows, the default worker count is the performance cores, at most eight,
and each directory gets a worker of its own, whose heap frees when it ends. Sources
are extracted when a callback reads them, so a file no callback reads is never parsed.

## The agent loop

**Where it runs.** A dedicated Claude Code session runs a self-paced loop. Each tick:

1. **Score.** Run tier 1 locally, and tiers 2 and 3 from the latest CI run.
2. **Pick.** Choose the top failure groups by size that aren't parked, respecting the
   language order below.
3. **Fix**, as a workflow.
   - One fixing agent per group, each in its own `aspect worktree` slot branched from the
     `orion` tip.
   - Each agent fixes the cause, adds a minimised fixture for the group, and runs the
     affected suites in the foreground with time limits.
4. **Review.** A separate reviewer agent checks each change:
   - the repository's critical-review checklist;
   - no special-casing of case names, paths or repos;
   - the public API change is justified;
   - docstrings are in sync.
5. **Land.** A serial lander:
   - rebases onto the tip;
   - re-runs tier 1 and the ratchet;
   - pushes with an explicit refspec.
   - Conflicts and regressions go back to the fixing agent.
6. **Park.** A group with no progress after three attempts gets a written analysis in
   `orion/parity/parked/` and is skipped until something relevant changes.
7. **Merge `origin/main`** into `orion` daily, and resolve conflicts.

**Guardrails.**

- Stall watchdogs on every agent.
- Every test run is time-bounded.
- No background processes outlive a tick.
- Commits and the PR body never reference upstream issues.

**Language order.**

1. `starlark-cst` and `bazel-starlark` formatter parity
2. core: Gazelle `tests/`, orion fixtures
3. visibility
4. proto
5. Go
6. `bzl_library`
7. JS/TS
8. Python
9. C/C++
10. Kotlin
11. stretch languages

Within each language: tier 1, then tier 2, then tier 3, then the held-out cases.

**Stops when** every case passes or is parked with an analysis.

**What reaches Greg:**

- milestone summaries on the draft PR;
- the parked list;
- the API v1 freeze.

## CI on the branch

Orion runs on GitHub Actions only. `ci.yaml` and the Buildkite pipeline, which dogfoods
Workflows runners, skip the `orion` head branch:

- **On `orion`:** the existing jobs are skipped and an `orion` job runs:
  - unit tests of the Orion crates;
  - all of tier 1;
  - the extension test suites.
- **Nightly**, on GitHub Actions:
  - tier 2, including the large repos, with the recorded tier-3 cases;
  - a time-boxed tier-3 fuzzing session against the pinned reference, which the
    nightly builds once per pin (see Tier 3);
  - the full formatter sets, so the minimised committed sets can't drift unnoticed;
  - the held-out cases;
  - the performance comparison.

  GitHub only runs `schedule` triggers from workflow files on the default branch, so
  the GitHub nightly is one small workflow on `main` (drafted as
  `orion/ci/nightly-main.yaml`) that checks out `orion` and runs `orion/nightly.sh`.
- **Tier-2 repos** are never committed. A run fetches each pinned commit once
  (`git fetch --depth 1`) into a cache outside the repo, clones it per case, applies the
  case's recipe from the manifest, and compares with the checked-in files plus any
  baseline patch. The `orion` PR job runs the tiny and small repos that are not held
  out (`orion/tier2.sh --size tiny,small --no-holdout`), with the repo cache in the
  GitHub Actions cache keyed on `repos.json`; results go to
  `orion/parity/tier2/scoreboard.json` under the same ratchet as tier 1. It then runs
  the `aspect generate` task itself on the same repositories
  (`orion/generate.sh --size tiny,small --no-holdout`), which the nightly runs on
  every repository.
- **Before merging to `main`:**
  - restore full CI: remove the `head_ref != 'orion'` conditions from `ci.yaml` and the
    Buildkite pipeline;
  - keep `orion.yaml`, triggered on every pull request to `main` that touches Orion's
    paths (`crates/orion-*`, `crates/starlark-cst`, `crates/bazel-starlark*`,
    `crates/tree-sitter-typescript-orion`, `orion/`, the `configure` task), because
    `main`'s CI has no cargo step and the parity run, both ratchets, tier 2,
    `check-tracked` and the loop's tests run nowhere else (the fixtures hold BUILD
    files and are in `.bazelignore`, so they cannot move to Bazel);
  - land the nightly workflow on `main`;
  - run a final critical review;
  - run every existing suite.

## Phase 0: foundation

Done by hand, not by the loop.

1. Branch, draft PR and CI gate.
2. Reference toolchain module building every reference and the `build.Format`
   oracle program, with versions pinned.
3. Fixture importer and the imported tier-1 suites, with `NOTICE`.
4. Harness, corpus manifest and scoreboard. Running against a stub engine, it reports
   0% with grouped failures, which proves the pipeline end to end.
5. `starlark-cst` and `bazel-starlark` skeletons and the `build.Format` oracle, so the loop can start there.
6. Spike: calling frozen AXL functions from worker threads, each with its own `Module`
   and `Evaluator`. Done: it works, and the results are in `spikes/parallel-axl.md`.
7. API version 0 bindings skeleton and the `aspect generate` task skeleton.
8. Tier-2 selection: an initial set of about 50 repos across languages and sizes, each
   pinned at a commit where its generator check passed.

**Exit:** the loop can run one tick end to end on the formatter.

## Phase 1: core parity

The loop's first long run:

- formatter parity on the corpus;
- the core pipeline at parity with Gazelle's `tests/` suite and the orion fixtures;
- then visibility and proto.

**Exit:** 100% of those suites pass, or are parked with an analysis.

## A first-class `aspect buildifier` task

Today `aspect buildifier` in this repo is a `format.alias` in `.aspect/config.axl` that
builds and runs upstream buildifier (`@buildifier_prebuilt//buildifier`) through the
format task. It becomes a builtin task that formats in-process with `bazel-starlark`:

- **No Bazel build and no Go binary.** It needs no `formatter_target` and starts in
  milliseconds; it walks the tree itself, so `--scope=all` covers every Starlark file
  type, including `*.axl`, `*.MODULE.bazel`, `BUCK` and `Tiltfile`.
- **Profiles.** By default it formats with the latest synced buildifier release's
  profile, `.axl` files with the AXL profile, and a repo can pin or override a profile
  in its config.
- **The format task's surface.** `--scope=changed` by default and `--scope=all`,
  check and fix modes, diffs and patches, CI status surfaces and repro/fix commands,
  through the reporting the format task already has (shared as a lib, not copied).
- **Lint is a separate step.** Buildifier's lint warnings and `--lint=fix` live in
  buildtools' `warn` package, which the formatter port leaves out. Porting it, with
  its warning categories as AXL policy like the formatting tables, follows the
  formatting-only task; until then the task says lint is not available rather than
  silently skipping it.
- **Parity check.** The task's output on this repo and on the formatter corpus must
  equal upstream buildifier at the release its default profile tracks.

This depends on the formatter profiles work and is independent of Orion's languages.

## Risks

- **Buildifier parity breadth.** The rewrite pass has many special cases. The oracle
  makes this mechanical, but it may take long.
- **Parallel AXL evaluation** in starlark-rust 0.14 with the local patch: resolved by
  spike 6. Workers must reuse an evaluator across a bounded batch of calls, since
  creating one per call serialises threads and a worker's heap is not collected
  until it ends.
- **Reference skew.** JS parity targets aspect-gazelle on Gazelle v1 core semantics,
  while Go and proto target v2. Core behaviour per case follows that case's arguments;
  where the v1 and v2 cores differ, the case's reference wins.
- **Tier-2 selection bias.**
  - Only repos that enforce their generator in CI qualify, which favours well-kept repos.
  - A repo's checked-in output reflects its own generator version. Settling each case
    against the pinned reference absorbs that skew, at the cost of recorded baselines
    that the reviewer spot-checks.
- **Binary size** from tree-sitter grammars and oxc: measure in Phase 0.
- **Overfitting to the oracle:** mitigated by the held-out cases, fuzzing and the
  reviewer.
