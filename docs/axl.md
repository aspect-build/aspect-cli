# Guidelines for writing AXL code


**§1 Prefer typed constructions.** Use `record(f = field(Type, default = ...))`
for any stable set of named fields crossing a function/module boundary
(public APIs, trait callbacks, `data`-serialized values). Use
`enum("a", "b", ...)` for fields drawn from a fixed value set. Use
`field(T | None, default = None)` for optional values.

Dicts / bare `struct(...)` are fine only for: open-ended bags with
user-supplied keys, test fakes, and one-off internal scratch. When a
reader would have to guess field names or value sets, use a record + enum.

**§2 Always annotate.** Add parameter and return-type annotations on AXL
functions whenever the types are expressible (builtins, in-scope
records/enums). Skip only when the type genuinely can't be modeled (e.g.
an unmodeled callable union) or for test helpers taking fakes.

```python
def my_hook(ctx: TaskContext, info: ReproFixInfo) -> ReproFixSuggestion:
    ...
```

**§3 Traits are interfaces, not data carriers.** A trait is the bridge
between a task and the features that extend it (and between features
themselves) — it exposes hooks/callbacks that features inject behavior
into and tasks invoke. Do not use a trait to ferry plain data between
phases; carry data through the feature's own closure state or a
record, and keep the trait's surface to the callable interface.

**§4 Use `def namespace(*args, **kwargs) -> namespace(..)`*** for exporting multiple symbols from a file.


```python
def _fn():
    pass 

_CONST="HELLO"

lib = namespace(
    fn = _fn,
    CONSTANT=_CONST,
    sub = namespace(...)
)

```



```python
_FLAGS={
    "x": flags.string()
}

bazel = namespace(
    runnable = _fn,
    flags = namespace(build = _FLAGS)
)
```


**§5 Comments are there to give additional context that isn't derivable from code**

Keep your comments precise, do not comment if not needed, most of the time code is self explanatory.

- Keep module and function `"""comment"""` short, a single line at best.
- No banner-style comments (e.g. `# ---- section ----`).
- Prefer documenting features in `task` `args` / `descriptions` over inline comments.


**§6 ctx.defer(fn)** is your friend for post task cleanup. use it, design libraries that makes it possible to use it.

Its going to execute deferred functions even on a fatal starlark error.


**§7 ctx repetition** design libraries that requires ctx to be passed only once. 

Only use `.new()` pattern if there is a state to hold, for instance it does not make sense for a library
of static data and constants to have a `.new()` constructor

Good:

```python
load("./lib.axl", "github")

gh = github.new(ctx)

gh.list_pull_requests()
```

```python
load("./lib.axl", "github")

ph = phases.new(ctx)

ctx.defer(ph.teardown)
ph.setup()

# do some work
ph.report_progress()
```

Bad:

```python
load("./lib.axl", "github")

gh.list_pull_requests(ctx, param=1)
```

Also bad: 

```python
load("./lib.axl", "bazel")

x = bazel.new(ctx, trait) # bazel.new() can already access ctx.traits
```

**§8 Avoid Trait suffix on trait types**: `Bazel` is preferred over `BazelTrait`


§1 **§9 Design traits that are easy to understand**: Design as if its going to be used by advanced users, but easy to grasp for someone new.

```python
Bazel = trait(
    build_start = attr(typing.Callable[[]])
    build_end = attr(typing.Callable[[]])
)

```

**§10 Library design**: Check what exists first, extend/bend as needed. 

Design libraries that can be reused by aspect-cli users, make them so that they require minimal amount of imports
and leaks into the use site as little as possible. 

Use UPPERCASE name for constant that are exported from the libraries.

Bad 
```python
load("./lib.axl", "lib", "lib_setup", "LibResult", "lib_CONSTANT")

def impl():
   r: LibResult = lib_setup(param=lib_CONSTANT)
```

Good 
```python
load("./lib.axl", "lib")

def impl():
   ll = lib.new(ctx)
   r: lib.Result = ll.setup() #param is already default to lib.CONSTANT
   
```


bad 
```python
load("./lib.axl", "lib")

def impl():
   lib.resolve_flags()
```

good 
```python
load("./lib.axl", "lib")

def impl():
   lib.flags.resolve()
```

**§11 Visibility**: An internal code can still live in a public file but be private the outsiders

Avoid splitting code into `/private` vs public just because its not open to the public. Design apis
that are carefully promoted to the public api with minimal api.

Only export constants/functions/types if they are required in the public api.

Symbols can be exported via `testonly_` prefix for writing unit tests. 

A `load` binds names privately to the loading file: loading `foo` does not let
another file load `foo` from you. To re-export, load it under a private alias
and bind the public name, as Bazel and Buck2 require:

```python
load("./trait.axl", _BazelTrait = "BazelTrait")

BazelTrait = _BazelTrait
```

Load a name from the file that defines it, not from a file that happens to load it.

**§12 Use traits to inject behavior**: Tasks are supposed to stay generic, eg build task should not know about Workflows deployments
but should provide necessary injection points via traits to allow external `feature()` to inject behavior. 

For instance build.axl task uses BazelTrait to allow features to inspect final form of `bazel.Bazelrc` object to decide whether to add `--remote_header` 
for the configured RE or BES backend.


**§13 Ending a task early.** `return code` from the task's implementation is
the normal way out. From a nested helper, `ctx.std.process.exit(code, message)`
ends the task with `code` (0..=255) and no traceback: the message prints as an
`ERROR:` line, or `INFO:` for code 0, and `ctx.defer` callbacks still run. At
the top of `_impl`, where a `return` can reach,
`return TaskConclusion(exit_code = 1, message = ...)` renders the same way.
So does raising an error whose type was declared with `traceback = False`
(§15), which exits with code 1. Keep a plain `fail("...")` for bugs, where the
traceback is what you want.

```python
def _require_target(ctx: TaskContext, targets: list[str]):
    if not targets:
        ctx.std.process.exit(1, "Provide a target, e.g. `aspect build //...`.")

def _impl(ctx: TaskContext) -> int | TaskConclusion:
    if not ctx.args.targets:
        return TaskConclusion(exit_code = 1, message = "Provide a target, e.g. `aspect build //...`.")
```

Either shortcut skips whatever the body had yet to run. A status surface opened
through `phases.new` is still closed: the handle's post-task hook (§14) sends
the terminal update with the runtime's verdict and the message the task ended
on. A surface you wire without `phases` needs the same hook.

**§14 Task hooks.** `ctx.hooks` is shared by `config.axl`, every feature impl,
and the task body. `ctx.hooks.pre_task(fn)` runs `fn(ctx)` before the body;
`ctx.hooks.post_task(fn)` runs `fn(ctx, conclusion)` after it, however it
ended: a return, an `exit`, or an error. `conclusion` is the runtime's
`TaskConclusion` (`exit_code`, `text`, `flagged`, `message`, `verdict`
(`passed`, `flagged` or `failed`), and `cancelled`:
the run was cancelled before it concluded and failed, other than by an
error, so the verdict reads `Cancelled`; "before it concluded" is before
its last terminal status update went out through a phases handle, or
before the body ended if none did or a status surface was still open, and
a later cancel changes nothing).
Order is
pre-task hooks, body, post-task hooks, `ctx.defer` callbacks, bookend, each
list in registration order. A pre-task hook that exits or fails stands in for
the body, which never runs; post-task hooks still see that conclusion. A
post-task hook that fails is reported as a warning and changes nothing.
Register pre-task hooks from `config.axl` or a feature; once the body has
started they are refused.

```python
def _keep_scratch_on_failure(ctx: TaskContext, outcome: TaskConclusion):
    if outcome.exit_code == 0:
        ctx.std.fs.remove_dir_all(work)
    else:
        print("kept " + work + " for inspection")

ctx.hooks.post_task(_keep_scratch_on_failure)
```

Use `ctx.defer` for cleanup that needs no knowledge of how the task ended;
use a post-task hook when the outcome matters.

`ctx.hooks.idle(fn)` runs `fn(ctx)` about every 100ms while the task blocks in
the runtime: in `sleep`, or waiting on a child process (`wait`, `try_wait` with
a timeout, `wait_with_output`, `status`). It is for a screen that has to keep
redrawing while the task waits, such as a full-screen feature's frame. A
blocking call then waits in 100ms slices, the idle hooks between them, in
registration order. Idle hooks never run inside one another, so a `sleep` in
one runs none. One that fails is reported as a warning, and from then on no
idle hook runs, since a broken one would fail every tick.

```python
def _redraw(ctx: TaskContext):
    screen.draw(frame(state))

ctx.hooks.idle(_redraw)
```

**§15 Errors.** An error is a value. `error` is the root error type:
`error("message")` builds one, and `.type(...)` on any error type derives a
new one. Every error has three attributes: `message`, `cause` (the error that
led to it, or `None`) and `stacktrace` (where it was constructed, a list of
frames with `name`, `path`, `line` and `column`, outermost first). A derived
type adds its own fields and inherits its parent's.

```python
DeployError = error.type(fields = {
    "deployment": str,
    "attempt": field(int, default = 1),
})
DeployTimeout = DeployError.type(fields = {"after_ms": int})
NotLoggedIn = error.type(traceback = False)

e = DeployTimeout("no ack", deployment = "prod", after_ms = 30000, cause = previous)
```

- **Declare error types at module top level.** A type is named by the
  variable it is first assigned to, and that name is what `repr(e)`, type
  errors and tracebacks show. Export only the types callers need to tell
  apart (§11).
- **Fields** take a type, or `field(type, default = ...)` for an optional
  field, the same specs `record()` takes (`attr()` is for traits). The constructor takes the message
  first, positionally or as `message = `, then `cause =` and the fields by
  name, and checks each field against its type. `message`, `cause` and
  `stacktrace` are reserved, and a child cannot redeclare an inherited field.
- **Telling errors apart.** `type(e) == "error"` for every error.
  `isinstance(e, T)` holds when `e` was built from `T` or from any type
  derived from it, so `isinstance(e, DeployError)` is true for a
  `DeployTimeout`, and `isinstance(e, error)` is true for all of them. An
  annotation behaves the same way: `def retry(e: DeployError)` accepts a
  `DeployTimeout`. `str(e)` is the message; `repr(e)` shows the type and every
  field.
- **Raising.** `fail(e)` raises `e` itself. Its type, fields, `cause` and
  `stacktrace` survive, so a caller that catches it gets back the same value.
  Re-raise a caught error the same way: `fail(err)`. `fail` with anything
  other than a single error behaves as it always has.
- **How an escaping error renders.** A type's `traceback` decides what the
  user sees when an error of that type ends the task. `True` (the default)
  shows the traceback and `TypeName: message` (just the message for a plain
  `error`): right for bugs and failures someone has to debug. `False` prints
  only the message as an `ERROR:` line and exits with code 1, as
  `ctx.std.process.exit(1, message)` would: right for expected refusals like
  a missing login. Post-task hooks, `ctx.defer` callbacks and `ASPECT_DEBUG=1`
  behave as for any exit (§13, §14). A child inherits its parent's setting
  unless it sets its own.

**Catching: `err, value`.** A failure becomes a value with `catch`, in one
of two forms. Both give a pair, error first: `(None, value)` on success,
`(err, None)` on failure. Test `if err:` before touching `value`; errors are
truthy.

```python
# A future: `catch(...)` right before `block()`.
err, resp = ctx.http().get(url = url).catch().block()
if err:
    warn(ctx.std, "upload skipped: " + err.message)
    return
use(resp.status)

# Any call: `catch(function, *args, **kwargs)` makes the call for you.
err, config = catch(_load_config, ctx, path, types = [ConfigError])
if err:
    config = DEFAULT_CONFIG
```

- **Name what you expect.** `fut.catch(DeployError)` and
  `catch(fn, types = [DeployError])` catch only errors of those types (and
  their subtypes); anything else still raises, unchanged. A bare `catch()`
  catches every failure, including bugs raised with a plain `fail`, so prefer
  naming the types where you can. `types` is `catch`'s own keyword; every other
  argument goes to `function`.
- **An exit is not caught.** `ctx.std.process.exit` inside the caught code
  still ends the task as asked. A raised error value, even one whose type has
  `traceback = False`, is caught like any other.
- **What arrives.** An error raised with `fail(e)` arrives as `e`. Any other
  failure arrives as a plain `error`: `message` is the failure, `cause` holds
  the underlying reasons one link at a time, and `stacktrace` points at where
  it was raised (for a future, the `block()` call).
- **`fut.catch()` must be the last call before `block()`**, and can be called
  once.
- **Types follow the value.** A future is typed with what it resolves to, e.g.
  `Future[HttpResponse]`, so `block()` is an `HttpResponse` and
  `catch().block()` is `tuple[error | None, HttpResponse | None]`. `catch(fn,
  ...)` is checked as the call `fn(...)` it makes, and its value is typed with
  `fn`'s return type. Editors and the static typechecker see these; the
  runtime does not narrow `value` after `if err:`.
- **Keep the pair together.** Nothing checks that `err` was tested before
  `value` was used; a forgotten check shows up as `None` has no attribute
  `...` at the use site. Unpack both names on one line and test `err` right
  after.


**§16 Network streams.** `ctx.std.net.tcp`, `.unix` and `.tls` connect to
and listen on sockets. Every call blocks. The three namespaces share their
verbs, so a library can take the transport as a value and call
`transport.connect(addr, timeout_ms = ...)` without caring which one it got.

```python
def _ask(ctx: TaskContext, addr: str) -> bytes | None:
    err, s = ctx.std.net.tls.try_connect(addr, timeout_ms = 2000)
    if err:
        print("unreachable ({}): {}".format(err.kind, err.message))
        return None
    s.set_read_timeout(2000)
    s.write_all("PING\r\n")
    err, reply = s.try_read(512)
    s.close()
    return None if err else reply
```

- **Pass `timeout_ms` to anything outside the machine.** `None` means the
  operating system's behavior: minutes for a connect, forever for a read.
  `connect`'s timeout covers the name lookup and, for TLS, the handshake.
  Reads and writes take theirs from `set_read_timeout` and
  `set_write_timeout`.
- **A failed operation raises `std.io.Error`**, an `error` (§15) with a
  `kind` field: Rust's `ErrorKind` in snake case, such as `"timed_out"`,
  `"connection_refused"` or `"not_found"`. Each method that can raise one has
  a `try_` twin returning the `(err, value)` pair. Both forms still raise a
  plain error for a mistake in the call itself, such as a closed stream or a
  bad argument. When a helper makes several calls, catch the whole helper
  with `catch(fn, types = [std.io.Error])`, never a bare `catch()`, which
  would also swallow its bugs.
- **Streams and listeners cannot be frozen.** Open them in a task or feature
  body, not at module top level. A dropped stream closes by itself; closing
  twice is harmless.
- **`ca_pem` replaces the trusted roots.** Without it, `tls.connect` trusts the
  operating system's certificate store. With it, only the certificates in that
  PEM bundle are trusted, which is what you want for a private endpoint.

**§17 Cancellation.** Ctrl+C and SIGTERM reach a task as a cancelled token,
never as an exception. `ctx.cancellation.root` is the run's root token: the
operating system cancels it, and every process a task spawns is bound to it
unless told otherwise. Cancelling the root stops what is bound to it and
nothing else: a `std.process.Child` gets SIGINT, then SIGTERM, then SIGKILL,
a pause between each, its whole process group when it leads one; a
`bazel.Build` gets bazel's own Ctrl+C sequence. The task itself keeps running.
Its waits return as the children stop, its BES loop drains to the end, its
sinks flush, `build_end` fires, and it returns the code it chooses: an
interrupted `aspect build` ends with bazel's 8. A task still running a few
seconds after the signal is ended at its next blocking call with exit 130 (143
for SIGTERM): post-task hooks, `ctx.defer` callbacks and the bookend still run,
and `catch` never swallows it. A second Ctrl+C ends everything at once.

A stop that comes before the task begins, while the CLI loads its AXL files
or runs the `config.axl` files or the features, gets no grace: the rest of
the start-up is skipped and the task never runs. What a config or feature is
running ends at its next blocking call or evaluation step, once the processes
it spawned have ended on the stop (at most about 2s, their SIGTERM rung), so
its waits on them usually return how they ended; an AXL file being loaded
still loads, but one whose own code runs long (a loop at its top level) is
ended soon after. The task history keeps the run as stopped (`cancelled`,
exit 130 or 143), started when the CLI did, with the start-up stage the stop
came in (`stopped_in`: `load`, `configs` or `features`), and the run exits
with that code. A second Ctrl+C ends what start-up is running at once;
start-up still writes the record within its exit window (4s), or within a
second while it is still loading. A command that runs no task (`version`,
`help`) exits with the stop's code too, and a deliberate exit or error that
ended start-up keeps its own. A run stopped before the CLI knows its task
keeps no record: a command line that names no task (`--help`, a typo), a task
a config that never ran would have added, a task in a file whose own code
runs long as the stop comes, or a start-up still fetching or reading its
modules when the exit window ends.

The whole vocabulary is eight names: `ctx.cancellation.root`,
`ctx.cancellation.new()` (a token nothing cancels but you), `tok.child()`,
`tok.cancel()`, `tok.cancelled`, `tok.wait(timeout_ms)`, `cancellation = tok`
on `command(...).spawn()` / `.status()` and `ctx.bazel.build`, `test`, `run`
and `runs`, and `ctx.cancellation.exit_code`: the code a task that ends on its
own terms after the root was cancelled returns to end as the default would, by
the first signal's kind: 143 when that was SIGTERM or a hangup, 130 otherwise
(Ctrl+C, or `root.cancel()` with no signal), None while the root is not
cancelled. Every `std.process.Child` and `bazel.Build` carries its own token
as `handle.cancellation`, a `child()` of the one it was spawned under, so
`handle.cancellation.cancel()` stops that one process the appropriate way.
`interrupt()`, `terminate()` and `kill()` send one signal with no escalation.
A process spawned after the root was cancelled (cleanup in a hook or defer) is
bound to a token of its own, so cleanup is never cancelled by the cancel it
cleans up after; so are the Bazel clients the runtime starts for a cleanup
step (`ctx.bazel.query`, `info`, `shutdown`, the version probe). A Bazel
build is the exception: with no `cancellation =` and the root cancelled
already, `ctx.bazel.build`, `ctx.bazel.test`, `ctx.bazel.run` and
`ctx.bazel.runs` start no client and fail as the stop (so a Ctrl+C just
before a build never leaves one running uncancelled); a cleanup build after
a stop passes `cancellation = ctx.cancellation.new()`, and its server probe
and aspects are bound to that token too. A process spawned after the cancel
and still running when the task ends is stopped as the CLI exits; wait on
cleanup that must finish, and bind one that must outlive the CLI to
`ctx.cancellation.new()`.

```python
# A library takes a token as a plain argument.
def spawn(ctx: TaskContext, entrypoint: str, args: list[str], cancellation: cancellation.Token | None = None) -> std.process.Child:
    return ctx.std.process.command(entrypoint, *args, cancellation = cancellation or ctx.cancellation.root).spawn()

def loop(ws, run_cycle, cancellation: cancellation.Token) -> None:
    for _tick in sleep_iter(100):
        if cancellation.cancelled:
            return
        ...

# A task scopes a library with a child token and cancels only that.
sub = ctx.cancellation.root.child()
sup = watch_supervisor.new(ctx, spawn, cancellation = sub)
sub.cancel()

# A watch session: Ctrl+C is its normal ending. The target is already
# stopping; wait for it and return 0.
for _tick in sleep_iter(100):
    if ctx.cancellation.root.cancelled:
        supervisor.stop()
        return 0
    ...
```

Iterators never end on a cancel, so a loop stays yours to leave. Cleanup that
must wait on something after a cancel belongs in a post-task hook or a
`ctx.defer`: blocking calls block normally there, within a bound. A task still
running when the stop's grace ends is ended, and its hooks and defers get the
exit window after it (4s); then every process still running is killed and the
CLI exits, so a cleanup build there must fit. A read of `ctx.std.io.stdin` is
ended with the task, so a prompt nobody will answer does not hold a cancelled
run. The BES sink library registers `ctx.defer(drain_bes_sinks, ctx, sinks)`,
so even a task ended at the deadline gives an interrupted bazel's
`BuildFinished` a bounded window to reach its backend.

A child's streams the task does not set are the runtime's. Stdin is
`/dev/null`; stdout and stderr are piped through the CLI, copied to the
history's `output.log` (for a task that keeps one, any but one declared
`task(keep_history = False)`) and passed on. To keep a child's output as
well as show it, `command(...).output_log(path)` has the CLI write what it
passes on to `path` too, redacted of the run's secrets, in the order written
where the CLI's stdout and stderr are one file. A child marked
`command(...).interactive(True)` gets the terminal instead, when there is one,
in the CLI's own process group (so it takes no `process_group(...)`): mark a
spawn interactive if it may prompt. A process that should outlive the
CLI chooses its own stdout and stderr (a file from `ctx.std.fs.create(...)`
for output worth keeping, `"null"`, or `"inherit"`), leads its own group
with `process_group(0)`, so a Ctrl+C on the CLI does not reach it, and is
bound to `cancellation = ctx.cancellation.new()`, so neither a stop nor the
CLI's exit stops it. One backgrounded by an unmarked child keeps that child's
pipe: at exit the CLI waits a bounded time for it, and then it dies when it
next writes.

**§18 Commands and their help.** What you type is a command. Every command
is a task you can program, except the built-in commands (`describe`,
`feature`, `version`, `help`, and the `get` credential helper, which help
does not list) and command groups, which are commands but not tasks: a
group exists because tasks name it in `group = [...]`.

`aspect --help` lists the commands by purpose: give a task a `category` and
it is listed in that section. A known id (`build`, `code`, `workspace`,
`account`, `ci`, `cli`) places it under its title, in that order; a known
title or id in any case (`"CLI"`, `"Build & test"`) counts as that id. Any
other string becomes a section of its own, titled with that string, after the
known ones in order ignoring case. Spellings that differ only in case are
one category everywhere (help sections, a group's majority, `aspect
describe`), spelled as its first command by name spells it, with a warning
naming the other spelling. Write the title without a trailing `:`,
which the help adds; a category is one line of at most 40 characters, and
"Other commands" is reserved. A command with no category is listed last,
under "Other commands". An alias (`task.alias(...)`) takes its base task's
category unless it gives its own.

A task inside a group is listed under its group, so its category is only a
vote toward the group's section. Declare a group with `task_group()` to give
it a one-line description and a category, both optional. The declaration is
picked up like a task (exported from a discovered task file, or named by a
module's `use_task(...)`), and also when a `config.axl` exports it, which can
then describe the group of the tasks it adds. Its name comes from its
variable, and `group` names the group it sits in. A group's section is its
declared category; without one, the category most of its tasks vote for, a
tie going to the section listed first. A nested group's declared category
votes for each of its tasks. Undeclared, a group is listed with its members
alone.

Help is cosmetic, so a declaration never stops a command. Declarations of
one group come in four tiers: the repo's own (in `.aspect/` or a
`config.axl`), then the user's `~/.aspect/config.axl`, then third-party
modules', then the builtin `@aspect` ones, which are defaults. Each field
(`description`, `category`) comes from the highest tier that sets it, so an
empty field keeps the one below, and within that tier from the first
declaration that sets it. When another declaration in that tier sets the
field differently, a warning names both: setting the field in your repo or
`~/.aspect/config.axl` settles a disagreement between modules, and two
declarations in the repo itself should be one. A declaration that matches no group is ignored with a
warning that names the closest group.

```python
deploy = task_group(
    description = "Ship services to staging and production",
    category = "Release",
)

canary = task(
    group = ["deploy"],
    summary = "Roll a canary out to one region",
    implementation = _canary_impl,
)

lint_docs = task(
    summary = "Lint the documentation",
    category = "code",
    implementation = _lint_docs_impl,
)

# Reword a builtin group; its category stays `account`.
auth = task_group(description = "Sign in to our deployments")
```

`aspect --help` then lists `deploy` under `Release:` as
`Ship services to staging and production · canary`, and `lint-docs` under
`Code:`; `aspect help deploy` is `aspect deploy --help`. `aspect describe`
reports each command's `category`, the built-in commands under `builtins`,
and each group under `groups` with its `description`, its `commands` and the
`category` help lists it under (`null` for a nested group, which is not
listed at the top level); `aspect describe deploy` selects one group.

**§19 Where a task shows.** `task(display = ...)` says where the Aspect
terminal UI (the TUI: a bare `aspect`, or `--tui`) shows a run of the task.
Outside the TUI it changes nothing, but for `"terminal"` below.

- `"pane"`, the default: the run's output goes into its block in the TUI's
  pane. A run that starts a Bazel build moves to its run view at that
  build, as every build does.
- `"view"`: the run gets its run view from its start (Output, Failures,
  Metrics, Details), and its block in the pane keeps only its recap: its
  line and its first failures. For a task that draws a lot, or whose
  results read best in the tabs.
- `"terminal"`: the task needs the real terminal (it prompts, or runs an
  interactive program). The TUI gives the terminal up, runs the task with
  it, and takes it back once it ends; its block keeps only its end line.
  Such a task ignores `--tui`, with a note (`ignored --tui: aspect run
  needs the terminal`). `run`, `init`, `gc`, `auth login`,
  `auth configure`, `setup tools-bazel-wrapper` and `axl add` are
  declared so.

Any other value fails at load, naming the three.

```python
deploy = task(
    summary = "Ship the services",
    display = "view",
    implementation = _deploy_impl,
)

shell = task(
    summary = "A shell with the toolchain on PATH",
    display = "terminal",
    implementation = _shell_impl,
)
```

**§20 A task's console preset.** The `Console` feature lays out the lines
Aspect prints around a task from a preset (`full`, `emoji`, `compact`,
`agent`, `answer`, `bare`). A task declares the preset its runs default
to with `console_template_preset`: one name for everyone, or a dict per
audience, `human` and `agent` (a coding agent), an audience left out taking
its default (`full` for people, `agent` for coding agents). Any other name or
audience fails at load, naming the near miss.

```python
whoami = task(
    summary = "Print who you are logged in as",
    console_template_preset = "answer",
    implementation = _whoami_impl,
)

report = task(
    summary = "Summarize the last build",
    console_template_preset = {"human": "answer", "agent": "bare"},
    implementation = _report_impl,
)
```

**The built-in presets.** A preset lays out only the lines Aspect prints
around a task: the banner, header, phase, progress, verdict, outcome,
section and tip slots, detail lines aside (the `INFO:` asides `detail()`
prints, such as timings, which the preset and `verbose` decide). The
task's own output, a child's output such as Bazel's console, and stdout,
`--output=json` included, are never templated: every preset prints them,
`bare` too.

The samples are `aspect build` in a plain log, abridged: Bazel's console
(its summary and failure recap included), blank lines, the Setup phase's
lines and the verdict's phase breakdown are left out. Every preset that
marks a verdict, all but `agent`, marks it `✓` (passed or flagged), `✗`
(failed) or `■` (cancelled), the marks `ctx.console.mark` and `theme.mark`
give (below).
On a terminal or CI, `full`, `emoji` and `answer` print the banner
(`Aspect CLI v<version>` and its docs link) first; under a theme with
`show_logo`, `full` and `emoji` print the theme's logo card in its place
at the start of a run (see [themes](themes.md#the-card-as-the-banner)). Buildkite opens a section
for each non-blank title unless `buildkite_groups = False`. GitHub Actions
opens groups only with `github_groups`, and then only for a phase that shows
collapsed and a section the task opens itself: a phase that shows expanded
(one that runs Bazel, say), the header and the outcome print in view.

| Preset | For | Terminal | Buildkite | GitHub Actions |
|---|---|---|---|---|
| `full` | The default for people: the header, each phase's heading and updates, and the verdict with its phase breakdown under it. No emojis; detail lines shown. | `▸ Running build task`<br>`▸ Build`<br>`▹ Spawning bazel build`<br>`✓ Passed build task in 14.3s · Successful build`<br>Failing: `✗ Failed build task (exit 1) in 627ms · Failed to build` | `--- ▸ Running <task> [build]`<br>`--- ▸ Setup`<br>`+++ ▸ Build`<br>`+++ ✓ Passed`<br>Failing: `^^^ +++` (re-opens `▸ Build`), then `+++ ✗ Failed` | `::group::Setup`: a group for each phase that shows collapsed, its title without the `▸`, as GitHub draws its own triangle before every group; a phase that shows expanded prints `▸ Build` in view |
| `emoji` | `full`'s lines with an emoji (the `task` icon) on the header, phase, breakdown and tip lines and on a task's own lines that take `ctx.console.icon` (below). Detail lines shown. | `▸ 🎬 Running build task`<br>`▸ 🔨 Build`<br>`▹ Spawning bazel build`<br>`✓ Passed build task in 376ms · Successful build`<br>Failing: `✗ Failed build task (exit 1) in 272ms · Failed to build` | `--- :aspect: Running <task> [build]` (a theme's `task` icon in place of `:aspect:`)<br>`--- ▸ 🔧 Setup`<br>`+++ ▸ 🔨 Build`<br>`+++ ✓ Passed`<br>Failing: `^^^ +++`, then `+++ ✗ Failed` | `::group::🔧 Setup`: as `full`, with each phase's emoji before its title, and a section's title led by its icon (`::group::🚀 Runner metadata`) |
| `compact` | A short log: the verdict alone, on one line. Detail lines hidden. | `→ ✓ Passed build task in 278ms · Successful build`<br>Failing: `→ ✗ Failed build task (exit 1) in 714ms · Failed to build` | As `full`: the header and phases open their sections, though no such line prints elsewhere | As `full` |
| `agent` | A coding agent reading the output, and the default under one: `compact` without the verdict's mark. Detail lines hidden. | `→ Passed build task in 218ms · Successful build`<br>Failing: `→ Failed build task (exit 1) in 269ms · Failed to build` | As `full` | As `full` |
| `answer` | A small task whose output is its answer (`aspect auth status`): a passing run prints only the banner, mid-run tips and INFO lines around it; one that doesn't pass also ends on `full`'s verdict and end-of-run tips. Detail lines hidden. | Passing: none<br>Failing: `✗ Failed build task (exit 1) in 224ms · Failed to build`, its breakdown under it | Passing: none<br>Failing: `^^^ +++`, then `+++ ✗ Failed` | None |
| `bare` | No banner, header, phase, progress or verdict lines. The task's own output, Bazel's console, tips (with their severity's emoji), and `INFO`, `WARNING` and `ERROR` lines still print, and the exit code says how the run ended. Detail lines hidden. | None | Passing: none<br>Failing: `^^^ +++` alone, re-opening the section still open | None |

`answer` is for a small task whose output is its answer, as `aspect auth
status`, `aspect history list` and `aspect worktree list` are: `full`'s
banner; no header, phase or progress lines; `full`'s closing verdict and
end-of-run tips only when the run doesn't pass. The lines before the
verdict print before the outcome is known, so they are left out whatever
it is. A line a preset leaves blank opens no Buildkite section, and
`answer` leaves a section of the task's own blank too, so a passing run
opens no section and prints nothing of Aspect's but the banner, tips and
INFO lines.
Leave a task that builds or runs long on the default: its verdict and
timing are worth reading.

The declaration is a default, not the last word. The preset a run uses is
the first of these that applies: `--console:template-preset` typed on the
command line; the user's `task_presets` entry for the task; a
`template_preset` set in a `config.axl`; the preset the task declares for
the audience; the audience's default. `templates` apply on top unless the
preset is the task's `task_presets` entry or its own; `task_templates`
always do. So a config that sets `template_preset` lays out every task alike,
and `task_presets` or `task_templates` adjust one.

**Copying a preset's slot.** On Buildkite `full`'s, `compact`'s and
`agent`'s header is `--- ▸ Running <task>` and a phase's `--- ▸ <Title>`,
with the heading glyph a task's own sections leave out. A GitHub Actions
group's title leaves the glyph out too (`::group::Setup`), as GitHub draws
its own triangle before every group; a line GitHub Actions shows in view
keeps it. `emoji`, and any preset but `agent` under a theme with
`show_icons`, puts an emoji in a title: a phase's own emoji after the glyph
on Buildkite (`▸ 🔨 Build`, `▸ Setup` for one without) and before its
title on GitHub Actions (`🔨 Build`), and a task's own section's icon
before its title (`🚀 Runner metadata`). On Buildkite `emoji` also
leads its header with the Aspect logo, `:aspect:`, the one shortcode a
built-in preset prints, as the logo has no Unicode emoji.
`CONSOLE_TEMPLATE_PRESETS`, loaded from `@aspect//feature/console.axl` next
to `Console`, holds every built-in preset's templates, preset name to slot
to template, read-only.
Assign one to `templates` to take that part of a preset alone. `emoji`'s
Buildkite header, `--- :aspect: Running <task>`, every other line
`full`'s:

```python
load("@aspect//feature/console.axl", "Console", "CONSOLE_TEMPLATE_PRESETS")

def config(ctx):
    if ctx.std.env.var("BUILDKITE"):
        ctx.features[Console].args.templates = {
            "header": CONSOLE_TEMPLATE_PRESETS["emoji"]["header"],
        }
```

The recipe assumes Buildkite's sections are on: with
`buildkite_groups = False`, a copied header is `full`'s, `▸ Running <task>`
(`▸ 🎬 Running <task>` where icons show).
`emoji`'s other slots are `full`'s, but for its tips: a phase's emoji and
a section's icon show where the console shows icons, which a template
doesn't change; a theme's `show_icons` turns them on under `full` (see
`docs/themes.md`). So `emoji`'s look on Buildkite, under `full`, is
`show_icons` and `emoji`'s header and tip:

```python
load("@aspect//feature/console.axl", "Console", "CONSOLE_TEMPLATE_PRESETS")

def config(ctx):
    if ctx.std.env.var("BUILDKITE"):
        ctx.theme.select(show_icons = True)
        ctx.features[Console].args.templates = {
            "header": CONSOLE_TEMPLATE_PRESETS["emoji"]["header"],
            "tip": CONSOLE_TEMPLATE_PRESETS["emoji"]["tip"],
        }
```

Setting `ctx.features[Console].args.template_preset = "emoji"` under the
same condition takes all of `emoji` there instead. The templates reach
neither a task with its own `task_presets` entry nor a pinned one;
`templates` also skip a task on the preset it declares, which
`template_preset` replaces. `show_icons` applies to every task but an
`agent` one.

**The CI status surfaces' presets.** `GithubStatusChecks`,
`GitlabCommitStatuses` and `BuildkiteAnnotations` take the same four layout
args, and the PR comment and MR note features take `template_preset` and
`templates`, all over one registry of their own: `default`, and `full`, the
complete report. `STATUS_TEMPLATE_PRESETS`, loaded from any of those features,
holds every preset's templates, read-only, each preset complete: preset name
to a top-level `title`, `summary` and `body`, and a `details` under each
renderer's key (`bazel_results`, `lint_results`, ...). A copied `title` or
`summary` goes in `templates`. A `details` is written against one renderer's
data, so it goes in `task_templates` under each task that renderer draws; in
`templates` it would reach every task. The recipe in
`feature/buildkite_annotations.axl` keeps the `default` annotation with
`full`'s summary and its build and test details.

**Pinning.** `console_template_preset = pinned(...)`, of a preset name or a
dict per audience, makes the declared preset hold against the `Console` feature's layout settings in a `config.axl`
(`template_preset`, `templates`, `task_presets`, `task_templates`) and with
the feature disabled; a config's `verbose` does not apply either, and no
warning about a config's near-miss task key prints. Only
`--console:template-preset` typed on the task's own command line changes
the preset, and only a typed `--console:verbose` or `ASPECT_VERBOSE` /
`ASPECT_DEBUG` its detail lines. A pinned dict names both audiences:
`pinned({"human": "answer"})` fails at load, as it leaves out `agent`. Pin a
preset when another program, not a person, runs the task and copies its
stderr into its own output: whoever wrote that config was not laying out
that program's log. `aspect setup workspace-data` is `bare`, pinned, as
Bazel runs it as `--workspace_status_command` and copies its stderr into
every build's log. Nothing else is a reason to pin.

```python
workspace_data = task(
    summary = "Print this build's metadata as Bazel workspace status",
    console_template_preset = pinned("bare"),
    implementation = _workspace_data_impl,
)
```

Under `answer` or `bare` a run opens no header or phase section on
Buildkite. A failing one still prints `^^^ +++`, which re-opens whatever
section is still open: it holds this run's output. `answer` opens only the
outcome's section (`+++ ✗ Failed`, `+++ ✓ Flagged`), when the run doesn't
pass; `bare` opens none.

`task.alias(...)` cannot set `console_template_preset`: an alias inherits its
base task's, pinned or not, as it inherits `display` and `keep_history`.

The task history's record is never templated; a run's `output.log`
keeps the lines the preset printed, as it keeps everything the run printed.
A post-task hook that prints a line around every task can stay as quiet as
the layout with `ctx.console.shows_verdict(conclusion)`, whether the layout
prints a closing verdict for a run that ended so; `conclusion.verdict`
(`passed`, `flagged`, `failed`) says how it ended. `aspect describe` reports each task's
`console_template_preset` (`human`, `agent`, `pinned`).

```python
def _post(ctx: TaskContext, outcome: TaskConclusion):
    if not ctx.console.shows_verdict(outcome):
        return
    print("ended with " + str(outcome.exit_code))
```

A task's own lines follow the preset the run renders with through two more
`ctx.console` members. `ctx.console.icon(name)` is a named icon and a space
under `emoji`, and `""` under every other preset, so a line reads the same
less its icon. The names are `task` (🎬, the task's header, which takes
it after its `▸` where icons show), `lint` (🧹, the linters that ran), `release`
(📦, a release's details), `dependency` (📐, a dependency added), `fix` (🛠️,
commands that fix what failed), `reproduce` (🔁, commands that reproduce
the run) and `day` (none unless a theme sets one; the full-screen console
puts it before the date on its day dividers); an unknown name fails, naming
the near miss. `theme.icon(name)`, from `@std//theme.axl`, is the theme's
icon unstyled, wherever icons show or not.
`ctx.console.mark(verdict)` is the glyph every preset marks a verdict with,
`✓` (`passed`, `flagged`), `✗` (`failed`) or `■` (`cancelled`), in its
`verdict.*` theme role. Use it, not a literal, for a line that reports a
pass or a failure. `theme.mark(verdict)`, from `@std//theme.axl`, is the
same glyph unstyled, for code with no `ctx` at hand, which styles it
itself. A theme may replace any of these by name with its `icons` and
`marks`, and a phase's emoji with a `phase.<id>` icon; with `show_icons`
(the theme's, or the `theme.show_icons` setting and
`ctx.theme.select(show_icons = …)`, which override it) its icons show under
every preset but `agent`. A run a coding agent starts
draws the built-in icons and marks whatever the theme (see
[themes](themes.md#icons-and-marks)):

```python
def _impl(ctx: TaskContext):
    print(ctx.console.icon("lint") + "Linters (2): ruff, shellcheck")
    print(ctx.console.mark("passed") + " All BUILD files are up to date.")
```

**§21 Settings.** A user's settings (`console.tui`, `console.editor`,
`console.write_link_urls`, `theme.name`, `theme.appearance`,
`theme.bazel_colors`, `theme.show_icons`, `theme.show_logo`, `theme.color_depth`,
`theme.roles`, `themes`,
`tips.silence`) live under `"settings"` in `~/.aspect/config.json`, which
`aspect settings` writes; a repository's `.aspect/config.json` holds any of
them the same way, for the team, below each person's own (its
`console.editor` takes no URL template). `ctx.aspect.settings` is what that
command uses, for a task of your own that changes one:

```python
err = ctx.aspect.settings.set("console.editor", "none")       # None, or why not
err = ctx.aspect.settings.add("tips.silence", ["server-crash"], repo = True)
for s in ctx.aspect.settings.sources("console.editor"):        # highest first
    print(s["source"], s["value"])                             # flag, env, user_config, repo_config, config_axl, default
```

Each writer checks the value by its reader's rules, writes it under
`"settings"` (locked and atomic, every other key kept), and returns
`None` or why it wrote nothing; it never fails the task. `theme` is
`theme.name` for `set`, and the whole theme for `unset`; a theme with
its name alone is written as the string `"theme": "<name>"`. Read a
setting through `sources`, never by opening the file: only `"settings"`
is read, once a run (a long-running task does not see a hand edit until
it restarts, though it sees its own writes), and a key there that no
reader reads is a warning. `merged(key)` gives an object setting's value
(`theme.roles`, `themes`), its sources merged as the theme merges them.
`sources("tips.silence")` gives the `config.json` files' lists alone:
the ids a `config.axl` (`ctx.features[Tips].args.silence`) or
`--tips:silence` adds are the `Tips` feature's, which `aspect settings
show` lists beside them.

`aspect.setting_keys()`, a global, lists every setting with what it takes
(`accepts`, and `repo_accepts` in a repository's file), so a task's help can
be made from it at load.
`ctx.aspect.settings.repo_read_path` is the repository's file the readers
read, `repo_write_path` the one `repo = True` names, and
`repo_write_error` why it cannot be written, `None` when it can: outside
a repository (`--repo means a repository's .aspect/config.json, but …`,
which `aspect settings path --repo` says too), a root that is a home
directory, whose `.aspect/config.json` is a user's own, or a file, or an
`.aspect` folder, that is a symbolic link.

**§22 gRPC streams.** A server-streaming call on a generated client (for
example ByteStream `Read`, CAS `GetTree`, Execution `Execute`) returns a
stream you iterate with `for`, or poll with `try_next()` and `done()`. A
client-streaming handler's `req_stream` iterates the same way. An error
status or a broken connection ends the iteration instead of raising, so the
end of a loop does not mean the stream was complete: check `error()` after
it. It returns the `grpc.Status` (`code`, `message`) the stream ended on, or
`None` after a normal end.

```python
chunks = []
stream = bs.Read(bytestream.ReadRequest(resource_name = name))
for resp in stream:
    chunks.append(resp.data)
err = stream.error()
if err:
    fail("read of {} cut off ({}): {}".format(name, err.code, err.message))
```
