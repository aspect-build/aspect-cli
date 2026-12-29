# AXL Design

AXL is the configuration and task language for Aspect CLI. It uses [Starlark](https://github.com/bazelbuild/starlark) — a deterministic, hermetic dialect of Python — as its foundation, extended with domain-specific APIs for Bazel integration, process execution, HTTP, filesystem access, and more.

## Core Principle: Separation of Evaluation and Execution

AXL enforces a strict boundary between two fundamentally different modes of operation: **evaluation** and **execution**. This separation is the most important architectural decision in AXL and informs every API design choice.

### Evaluation

Evaluation is the process of loading and interpreting `.axl` files to produce Starlark heaps containing task definitions, trait types, and configuration functions. Evaluation has **no side effects**. It cannot make network calls, read from the filesystem, access environment variables, or perform any operation whose result could vary between runs given the same inputs.

The only things available during evaluation are:

- Standard Starlark builtins (`len`, `range`, `str`, `list`, `dict`, `True`, `False`, `None`, etc.)
- `json.encode()` / `json.decode()` (provided by starlark-rust)
- `load()` for importing other `.axl` files
- AXL definition functions: `task()`, `trait()`, `attr()`, `record()`, `config()`
- The `args` module for declaring task arguments

Everything reachable during evaluation must be **pure and deterministic**: given identical inputs, the output must be identical every time. This property is critical because:

1. **Cacheability.** Evaluated heaps can be cached by a daemon process across CLI invocations. If evaluation had side effects, cached results could silently diverge from fresh evaluation.
2. **Predictability.** Task definitions, trait schemas, and configuration shapes are stable artifacts. Users and tooling can reason about them without running anything.

When new APIs are introduced to the evaluation-time global scope (e.g., `yaml.decode`), they must satisfy this purity constraint. Functions like `uuid.v4()` or `time.now()` are inherently non-deterministic and are therefore **forbidden during evaluation**. Pure utility modules (hashing, math, regex) will be available via `load('@std//hash.axl', ...)` rather than as globals, to keep the default namespace minimal.

### Config Execution

After evaluation produces task definitions and trait types, the runtime may choose to **execute** the `config()` function. This is an explicit execution step — not evaluation — even though it runs before any user-invoked task. The config function receives a `ConfigContext` with access to:

- `ctx.http()` — HTTP client
- `ctx.std` — standard library (env, fs, process, io)
- `ctx.template` — template rendering (handlebars, jinja2, liquid)
- `ctx.tasks` — task registry (can add tasks dynamically)
- `ctx.traits[TraitType]` — mutable trait instances

Config execution can read environment variables, make HTTP requests, and perform other non-deterministic operations. The ordering of evaluation vs config execution (e.g., whether config runs before or after task files are evaluated) is an internal runtime detail that users must not depend on.

When multiple config sources set the same trait field, last-write-wins based on execution order.

### Task Execution

Task execution occurs when a user explicitly invokes a task (e.g., `aspect run <task>`). The runtime calls the task's `implementation` function with a `TaskContext` providing the full set of capabilities:

- `ctx.args` — parsed CLI arguments as declared by the task
- `ctx.bazel` — Bazel build, test, query, and info
- `ctx.std.fs` — filesystem operations (read, write, copy, rename, mkdir, etc.)
- `ctx.std.process` — subprocess execution
- `ctx.std.env` — environment variables, platform info, paths
- `ctx.std.io` - stdin/stdout/stderr streams; `stdout.color` / `stderr.color` say whether a line written there may carry ANSI color, and `verbose` / `debug` whether `detail()` and `debug()` lines print at the `Console` feature's verbose level
- `ctx.std.net` — TCP, Unix-domain and TLS client streams and listeners
- `ctx.http()` — HTTP client (get, post, download with integrity checking)
- `ctx.template` — template rendering
- `ctx.traits[TraitType]` - the run's trait instance for any trait type: what configs wrote and features registered, created with its defaults if nothing has
- `ctx.task` — task metadata (kind, friendly_kind, name, friendly_name, group, id)
- `ctx.console` - the terminal layout the `Console` feature selected (`template_preset`, `buildkite`, `buildkite_groups`, `github_actions`, `github_groups`, `expand_groups`, `collapse_groups`, `open_group(slot, folded = True, id = "", **context)`, `render(slot, **context)`)

Task execution is inherently non-deterministic. It interacts with the outside world — building code, fetching URLs, writing files, running processes. The determinism guarantee applies only to evaluation; execution is where real work happens.

## AXL File Structure

AXL files (`.axl`) are Starlark files discovered in the `.aspect/` directory at the project root. The key file types are:

### Task Files

Any `.axl` file in `.aspect/` can define tasks. A task is declared at the top level using the `task()` function and exported as a **snake_case** variable:

```python
def _impl(ctx: TaskContext) -> int:
    name = ctx.args.recipient
    ctx.std.io.stdout.write("Hello, " + name + "\n")
    return 0

greet = task(
    group = ["utils"],             # CLI grouping: `aspect utils greet`
    summary = "Say hello",         # one-liner shown in the command list
    description = """
Say hello to someone. Defaults to the world.
""",                               # extended text shown in --help
    implementation = _impl,
    args = {
        "recipient": args.string(default = "world", description = "Who to greet"),
    },
)
```

#### Naming

**Export name (snake_case) → CLI command (kebab-case).** The idiomatic convention is snake_case, matching BXL/Bazel rule convention (`cc_library`, `py_binary`). Underscores become dashes automatically:

| Export name | CLI command |
|---|---|
| `greet` | `greet` |
| `axl_add` | `axl-add` |
| `ci_build` | `ci-build` |
| `s3_upload` | `s3-upload` |

CamelCase exports are also handled and produce the same command name (`AxlAdd` → `axl-add`, `CIBuild` → `ci-build`), but snake_case is preferred.

Use `name = "explicit-name"` to override the derived command name. Command names must match `[a-z][a-z0-9-]*`.

**Group names** follow the same `[a-z][a-z0-9-]*` constraint: `group = ["axl"]`, `group = ["ci", "build"]`.

**Arg names** use `snake_case` (`[a-z][a-z0-9_]*`) because they are accessed directly in Starlark as `ctx.args.arg_name`. CLI-typed args (`args.string(...)`, etc.) are automatically converted to `--kebab-flags` on the CLI: `"remote_cache"` → `--remote-cache`. Use `long = "explicit-name"` on the arg constructor to override the derived flag name.

#### Help text fields

| Field | Where shown | Notes |
|---|---|---|
| `summary` | Command list (`aspect --help`, or its group's `--help`) and `--help` header | One line. Falls back to `"<name> task defined in <file>"`. |
| `category` | Section of `aspect --help` | A known id (`build`, `code`, `workspace`, `account`, `ci`, `cli`) or a custom section title. Omitted: "Other commands". A task in a group is listed under its group and only votes toward the group's section. Aliases inherit it. |
| `description` | `--help` header only | Extended prose. Replaces `summary` in `--help` when set. |
| `friendly_kind` | Help section headings | Title Case. Auto-derived from the kind (`axl-add` → `Axl Add`). |
| `show_task_options` | `--help` | Lists the `--task:*` flags under `Task Options`, plus the features footer. Set it on tasks that report to CI status surfaces; the flags are accepted either way. Default `False`. |

A command group is a command but not a task: it exists because tasks name it in `group = [...]`. An optional `task_group(description = ..., category = ...)` declaration, exported from a task file or a `config.axl`, gives it a one-line description (shown beside it in `aspect --help` and atop `aspect <group> --help`) and a section; without a category it takes the one most of its tasks vote for. See [`docs/axl.md`](axl.md) §18.

#### Other task fields

| Field | Effect |
|---|---|
| `keep_history` | Whether a run keeps an entry in the task history (`aspect history`): its record, its output and its builds' files. Default `True`. With `False` the run writes nothing there and its builds' logs go to the temp dir; the `aspect history` tasks set it, as they only read the history. |
| `console_template_preset` | The `Console` preset the task's runs default to: one name, or a dict per audience (`human`, `agent`). `"answer"` suits a small task whose output is its answer: no header, phase or progress lines; the closing verdict and end-of-run tips only when the run doesn't pass. A `--console:template-preset` typed on the command line, the user's `task_presets` entry and a `template_preset` set in a `config.axl` beat it. See [`docs/axl.md`](axl.md) §20. |

`pinned(...)` is a function, not a field: `console_template_preset = pinned("bare")`, or `pinned({...})` of a dict that names both audiences, pins the preset, so only a `--console:template-preset` typed on the task's command line changes it; no `config.axl` layout or `verbose` applies, and no near-miss warning prints. For a task another program runs and copies the stderr of into its own output, such as `aspect setup workspace-data`. `task.alias(...)` cannot set `console_template_preset`; an alias inherits its base task's, pinned or not.

#### CLI arguments

Argument types: `args.string()`, `args.int()`, `args.uint()`, `args.boolean()`, their `_list` variants, `args.positional()`, `args.trailing_var_args()`, `args.passthrough(position = ...)`, and `args.custom(type, default = ...)` for non-CLI/config-only values (lambdas, dicts of complex shape, etc.). Scalar/list types support `required`, `default`, `description`, `long` (kebab-flag override), `config_only`, and (for scalar types) `short` for a single-character alias.

`config_only = True` keeps a flag off the command line, leaving it settable from `config.axl` only — for a value a task reads but nobody should type. It cannot be combined with `required`, `short` or `long`, which name or demand a command-line spelling that no longer exists. `args.custom(type, ...)` is config-only by construction and takes no such parameter, and neither do the argv-shaped kinds (`positional`, `trailing_var_args`, `passthrough`), whose content comes from the command line.

Reach for `config_only` over `args.custom` when the value is a list — a `custom` list default cannot be frozen at declaration time and silently resolves to `None` — or simply to keep the declared kind visible (`args.int(default = 3, config_only = True)` rather than `args.custom(int, default = 3)`), reserving `args.custom` for values the CLI genuinely cannot express. A `config.axl` assignment is checked against the arg as it happens: its type, `values = [...]` membership, a uint's sign, and an `args.custom` type, so a wrong value fails at the line that assigns it.

`args.passthrough()` is how a task that wraps another tool accepts that tool's own flags without redeclaring them — the preferred way to pass a Bazel flag, with `--bazel-flag=` kept as the escape hatch for a flag that collides with one of the task's own: instead of failing an undeclared flag with "unexpected argument", the CLI collects it into the bucket for the slot it was typed in — `position = "pre_command"` for flags before the task name (where Bazel takes its startup options: `aspect --output_base=/tmp/o build`), `position = "post_command"` for flags after it (`aspect build --remote_download_all`). A task may declare one bucket per position, and each arrives as a `list[str]` in command-line order; the built-in Bazel tasks fold them into their startup and command flags respectively. Collected flags are forwarded verbatim — nothing is rewritten. A flag may sit between positionals, collected or declared, as Bazel allows (`aspect build //a --keep_going //b`); the positionals still parse as one list. A collected flag claims the token after it only when the bucket's `value_flags_from` sibling arg lists it as taking a separate value (`-c opt`); otherwise that token is left alone, because the arity of a flag nobody declared is unknowable. For the built-in Bazel tasks that list is generated from `bazel help` into `bazel/value_flags.axl` — the union across the latest patch of each supported Bazel major, so a repo pinned to an older Bazel gets the spellings its Bazel accepts — and is replaceable from `config.axl`. A bucket's `known_flags_from` sibling lists the tool's flags that take no value (for Bazel, `bazel/no_value_flags.axl`: booleans in both spellings and expansion flags); it does not change routing, but with `value_flags_from` it marks the spellings the bucket forwards, which no feature's bare `--<name>` flag may take.

Read a bucket with `ctx.args.claim("<name>")`. Claiming returns the list and records that the task is responsible for those flags, because a flag the user typed to no effect is worse than the parse error it replaced. The runtime enforces it at two moments: before the task spawns the tool it wraps (every `ctx.bazel` invocation checks, so a dropped flag fails in milliseconds rather than after a build), and once more after the implementation returns, as the backstop for a task that spawns nothing. A plain `ctx.args.<name>` read deliberately does not claim — a task may want to inspect the flags before deciding — and a path that runs nothing at all can claim to say the omission was intentional (`bazel_flags.disclaim_passthrough(ctx)` does this for the Bazel tasks). Recognition itself is read off the built clap surface, so any flag declared anywhere in the CLI — including ones clap generates, like `--help` — is never collected; a flag intercepted in Rust before clap parses must still be declared to clap for the same reason. The same surface names the CLI's own flag namespaces, a feature's `--<feature>:` and the task options' `--task:`: a flag typed in one is never collected even when nothing declares it, so a mistyped or removed option fails with "unexpected argument" instead of reaching the wrapped tool. That includes one typed as a collected flag's separate value (`--test_arg --workflows:x`); the error says to attach it instead (`--test_arg=--workflows:x`).

### Config File

`config.axl` defines a `config()` function that receives a `ConfigContext`. Config is where trait values are set and dynamic tasks can be registered:

```python
load("./my_trait.axl", "MyConfig")

def config(ctx: ConfigContext):
    cfg = ctx.traits[MyConfig]
    cfg.some_field = "value"
```

Config files are evaluated in order: the project root's `.aspect/config.axl` first, then any nested `.aspect/config.axl` files down toward the invocation directory, and finally the user-global `~/.aspect/config.axl` if it exists — so per-user overrides win over repo defaults. An explicit CLI flag always beats any config value. The user-global config evaluates in its own module scope: its `load()` statements resolve within `~/.aspect` (and are confined to it), independent of the project.

#### When a file does not load

A `.aspect/*.axl` file that does not load is tolerated rather than fatal. Task files, feature files and config files are each loaded on their own, so a file with a syntax error costs only what that file defines: the tasks it declares go missing from the CLI surface, a feature it declares takes the flags it adds to every task with it, the settings it applies are not applied, and the rest of the surface is still discovered. Task-file registration is all-or-nothing, so a task file that fails contributes nothing — not even the symbols in it that were fine; a config that fails part-way is the exception, and the paragraph below says what it leaves behind. Every unloadable file is reported, in one pass, so which diagnostics a user sees does not depend on the order the files happened to be read in. Each warning names what that particular file's absence costs, which is why a broken feature file is not reported as a missing task.

`aspect version` and `aspect help` — plus `--help`, `--version`, their `-h` / `-v` spellings, a task's own `<task> --help`, a bare `aspect` and a bare `aspect <group>` with no leaf — then run anyway, with each failure printed as a `warning:` on stderr naming the file, followed by its diagnostic. A typo in one task file therefore still leaves the help that explains the way out of it. Every command that dispatches a task fails instead, reporting the first failure as its error and the rest as warnings, as do `aspect describe` and `aspect feature`, whose whole output is the resolved AXL surface and so must not quietly lose entries. A degraded `help` is a best effort rather than a promise of runnability: a config that registered a task with `ctx.tasks.add(...)` and then failed leaves that task in the listing.

Because the tolerance is per file, config execution happens even when a task file did not load. Three things follow. A config runs against a task registry that may be missing entries, so a config failure that accompanies a task-file failure is usually caused by it — `ctx.tasks["x"]` for an `x` whose file never loaded — and is reported as derived from it rather than as a second, independent problem (`ASPECT_DEBUG` prints the suppressed diagnostic). Mutations a config made before failing stay applied. And a config's side effects — a file it writes, a request it sends — can happen in a workspace whose task files did not all load.

Four things are settled outside this per-file tolerance and so still fail every command. A `MODULE.aspect` that does not parse or cannot be read, read before any of it. A trait field, or a task or feature arg, a config left holding the wrong type, checked once every config has run. A task whose name collides with another task, a command group or one of the CLI's own commands, judged once the task files have loaded, before any config runs, and again for the tasks a config adds; the error names both definitions, the later one first, and modules load before the workspace's own files, so a workspace task that clashes with a module's is the one named first. And a deliberate `ctx.std.process.exit(code, message)` or a Ctrl-C, which end the run with that code whatever the command.

Whichever of those four ends the run, the files that failed before it are still reported first — for the `MODULE.aspect` case there are none to report, since it is read before any of them. An exit from a config additionally stops the configs after it: a config body has a `ctx` and can write files or send requests, and running more of them after an author's `exit()` would be doing the work that exit exists to prevent.

### Feature Files

Features are composable behavior injectors. They run after all config files have been evaluated and inject closures into fragment hook lists. They also contribute CLI flags to every task subcommand.

```python
def _impl(ctx: FeatureContext):
    bazel_trait = ctx.traits[BazelTrait]
    channels = ctx.args.channels   # dict set in config.axl: {"failure": "#alerts", "success": "#releases"}

    def _on_build_end(task_ctx, exit_code):
        if ctx.args.silent or not channels:
            return
        event = "success" if exit_code == 0 else "failure"
        channel = channels.get(event)
        if channel:
            slack.post(channel, "Build %s: %s" % (task_ctx.task.kind, event))

    bazel_trait.build_end.append(_on_build_end)

SlackNotify = feature(
    implementation = _impl,
    args = {
        "channels": args.custom(dict[str, str], default = {}),  # config.axl: route outcomes to channels
        "silent":   args.boolean(default = False, description = "Suppress notifications for this run"),
    },
)
```

Both config-only args (`args.custom(...)`) and CLI flags (`args.boolean(...)`, `args.string(...)`, etc.) live in a single `args` dict — accessed uniformly as `ctx.args.name` in the implementation. Config-only args (here, a dict) are set in `config.axl` by repo maintainers and can hold complex types; CLI-typed args are exposed as flags on every task subcommand so developers can pass `--silent` at invocation time. Only named flags are allowed in features — positional args are not supported, and feature CLI args must always have a default (`required = True` is rejected).

**Naming:** features must be exported as **CamelCase** (`ArtifactUpload`). This is enforced at definition time. The convention mirrors Bazel providers (`CcInfo`, `DefaultInfo`) — features are referenced as type keys (`ctx.features[ArtifactUpload]`), and CamelCase signals this role. `display_name` overrides the auto-derived Title Case heading name. The `summary` and `description` fields work identically to tasks.

Features are disabled per-task via `ctx.features[ArtifactUpload].enabled = False` in `config.axl`. On the command line, `--artifact-upload:enabled=false` does the same for one invocation, and the bare `--artifact-upload` / `--artifact-upload=false` is its short form; a feature whose name is already another flag (`deployment`) gets no short form, and one named like a flag a task forwards to Bazel (`--profile`, `--stamp`, the startup `--quiet`) leaves that flag to Bazel.

### Trait Definitions

Traits are global configuration objects. A trait type is defined using `trait()` with typed attributes:

```python
MyConfig = trait(
    message = attr(str, default = "default value"),
    count = attr(int, default = 1),
    callback = attr(typing.Callable[[str], str], default = lambda s: s),
)
```

**Naming:** traits must be exported as **CamelCase** (`MyConfig`, `BazelTrait`). This is enforced at definition time. Like features, traits are used as type keys (`ctx.traits[MyConfig]`), and CamelCase signals this role — consistent with Bazel's provider convention (`dep[CcInfo]`).

Trait types are defined at evaluation time (pure). A run has one instance of each trait type, created with its defaults the first time anything indexes `ctx.traits` with it. Configs write it, features register hooks on it, and the task reads and fires them: config, feature and task contexts share one mutable trait map, so a task sees every write that came before it. Tasks do not declare the traits they use; `ctx.traits[T]` works for any trait type, and `T in ctx.traits` is always `True`. Passing `traits` to `task()` fails at load time.

### Library Files

`.axl` files can define reusable functions and values that other files import via `load()`:

```python
load("./helpers.axl", "my_helper")
load("@demo//answer.axl", "ANSWER")
```

Load paths are resolved relative to the calling file's directory. The `@std` prefix (planned) will provide pure utility modules for use during evaluation.

## Async Model

Several APIs return `Future` objects for non-blocking operation:

- `ctx.http().get(...)` returns `Future[HttpResponse]`
- `ctx.http().download(...)` returns `Future`
- `ctx.bazel.build(...)` returns a `Build` object with `.wait()` and `.try_wait()`

Call `.block()` on a Future to wait for its result. This allows tasks to issue multiple requests concurrently before blocking on results.

## Bazel Integration

The Bazel API (`ctx.bazel`) provides structured access to Bazel operations:

- **build / test** — execute Bazel builds with flag passing, build event streaming, execution log capture, and workspace event monitoring
- **query** — chainable query builder (`ctx.bazel.query().targets("//...").deps().kind("rule").eval()`) returning `TargetSet`
- **info** — retrieve Bazel workspace info as a dict

Each `bazel.build_events.iterator()` handle passed in `build_events=[...]` is bound before the reader starts, so every iterator sees the whole stream, early burst included, and several iterators can read one build.
