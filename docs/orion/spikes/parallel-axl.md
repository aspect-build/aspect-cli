# Spike: parallel AXL callbacks

Question: can extension callbacks, Starlark functions defined in a frozen AXL
module, be called concurrently from worker threads, each thread with its own
`Module` and `Evaluator`, against starlark-rust 0.14 as patched in this repo?

**Verdict: yes.** The plan's parallel generation needs no fallback. Callbacks
run concurrently and give exactly what a serial run gives. The calling
convention has three constraints, set out below, and `crates/orion-axl`
implements it.

## How the runtime evaluates today

- `axl-runtime` evaluates every `.axl` file on one thread. Tasks, features and
  `config.axl` share one unfrozen `ModuleEnv` heap for the whole run
  (`eval/multi_phase.rs`). `ctx`, `ctx.std`, traits, the task map and the async
  runtime live there or reach the process-wide `Env` through `eval.extra`.
- Each loaded file is evaluated in its own temporary `Module` and frozen
  (`eval/load.rs`). A `FrozenModule` and its `FrozenValue`s are `Send` and
  `Sync`. starlark-rust states it as a design goal: "parallel starlark
  evaluations must be able to depend on the same frozen heap"
  (`values/layout/heap/send.rs`).
- An unfrozen heap is `Send` but not `Sync`. Nothing on the shared `ModuleEnv`
  can be handed to another thread.

## What was built

`crates/orion-axl` (depends on starlark only):

- `loader` evaluates extension files once, on one thread. It uses its own
  globals: the standard library and AXL's value types (`record`, `enum`,
  `struct`, `namespace`, typing, `json`). It also has its own loader, which
  serves `@orion//orion.axl` and the extension module's own files. Each file
  is frozen.
- `generate` calls a frozen `generate` callback on a `Worker`: one `Module`
  heap and one `Evaluator` on the current thread, reused for a batch of calls.
  The `ctx` is built in the worker's heap from plain Rust input. Emitted rules
  are converted to plain Rust inside `ctx.targets.add`, so no Starlark value
  outlives its call.

The spike tests (`src/tests/parallel.rs`) are in the normal suite
(`cargo test -p orion-axl`, about 0.3 s):

- `parallel_generate_matches_a_serial_run` sends 400 requests through one
  queue. The requests have varied sources; four of them fail with `fail()`,
  and every call prints. Each run uses 2, 3, 4, 8 and 16 threads, three rounds
  each, and the outcomes (targets, prints, errors) must equal the serial run's
  in request order.
- `a_worker_matches_fresh_calls_and_survives_failures`: 400 calls on one
  worker, failures included, equal 400 calls each on a fresh worker.
- `callbacks_use_axl_value_types_and_the_standard_library` covers records and
  enums declared at module level, `struct`, dicts, list comprehensions,
  `sorted(key = lambda ...)`, string methods (`split`, `removesuffix`,
  `endswith`, `lower`, `upper`, `replace`, `format`), f-strings,
  `json.encode`, a function from a loaded helper module, frozen module-level
  tables, and runtime-checked type annotations (`ctx: orion.GenerateContext`).
- `fail_becomes_a_callback_error_with_a_traceback`: a `fail()` returns as an
  error with the message and the extension file in its traceback.
- `frozen_module_state_and_invalid_emissions_are_refused`: a callback that
  appends to a module-level list or sets a module-level dict key fails
  ("immutable"). The same goes for an undeclared kind, a rule emitted twice,
  a `struct` as an attribute value, a non-string dict key, a non-`None`
  return, and a source group that does not exist.
- `language_specs_are_shared_between_threads` asserts at compile time that
  `LanguageSpec` and `FrozenModule` are `Send + Sync`.

## Throughput

The machine is an Apple M3 Max (12 performance and 4 efficiency cores). The
build is the `profiling` profile (release settings, opt-level 3), with
mimalloc as the global allocator, as in the shipped CLI. The command:

```
cargo test -p orion-axl --profile profiling throughput -- --ignored --nocapture
```

There are 20,000 requests, and the workload callback emits two rules from 3 to
25 sources. Five other agents were building on the machine at the time, so
treat the figures as approximate. They are the best of two runs, in calls per
second:

| Callback, worker lifetime | 1 thread | 16 threads | Speedup |
| --- | ---: | ---: | ---: |
| no-op, worker per call | 0.83 M | 1.34 M | 1.6x |
| no-op, worker per 256 calls | 1.63 M | 3.93 M | 2.4x |
| workload, worker per call | 68 k | 655 k | 9.6x |
| workload, worker per 256 calls | 70 k | 696 k | 10.0x |

In the debug profile (starlark itself is built at opt-level 2 there), the
workload runs at 11.7k calls/s on one thread and 141k calls/s on 16 (12.0x).

Real callbacks do far more work per call than the no-op, so they scale close
to the core count. The fixed cost of a call is about 0.6 µs on a reused
worker.

## Constraints the API must respect

1. **Reuse an evaluator across calls.** `Evaluator::new` allocates a 1 MB
   scratch stack (`collections/alloca.rs`), and that allocation serialises
   threads. In a bare-call experiment (no ctx, system allocator), a no-op
   function with an evaluator per call ran at 5.8M calls/s on one thread and
   0.66M/s on 16. With one evaluator reused per thread it ran at 51M/s on one
   thread and 397M/s on 16. So the core runs callbacks on a `Worker` that
   serves a batch of calls.
2. **Bound a worker's batch.** Starlark collects garbage only between
   module-level statements, never during a function call, and
   `Evaluator::garbage_collect` cannot run between calls (it asserts on the
   missing frame). A worker's heap therefore keeps everything its calls
   allocated, about 16 KB a call for the workload, until the worker ends. The
   scheduler should give each worker a bounded batch, a few hundred
   directories, not a whole run. `a_worker_heap_grows_with_every_call` pins
   this down, so a starlark-rust change that lifts it shows up.
3. **No Starlark value crosses a call.** The ctx is built from Rust data, and
   everything a callback returns or emits is converted to Rust before the next
   call. Calls on one worker therefore cannot observe each other, results
   never depend on which worker ran a call, and heap lifetimes never leak into
   the core's types.

Constraints on what extensions may do follow from the same model and are
enforced, not just advised:

- Module state is frozen. A callback that mutates a module-level value fails,
  so nothing can carry state between calls or threads. State flows through
  `ctx` (`ctx.data`, contributions) as the plan says.
- Extensions get no task runtime. `ctx.std`, `ctx.bazel`, tasks, traits,
  features, the HTTP and process APIs, and the async runtime all depend on the
  single-threaded `ModuleEnv` or on the `Env` in `eval.extra`. Extension files
  are evaluated with Orion's own globals, which leave all of these out. A
  callback that needs data from outside gets it from the core, through `ctx`.
- `load()` in an extension reaches only `@orion//orion.axl` and the files of
  its own module, never `@std`, `@aspect` or another module. This keeps an
  extension's behaviour a function of its own files and the CLI's API version.
- `print()` is captured per call and returned with the result, so output never
  interleaves and the core can emit it in a deterministic order.
- Errors are values: `fail()` and any runtime error become a `CallbackError`
  with the traceback and what the call printed. The worker stays usable.

## What failed or was ruled out

- An evaluator per call. It is correct but does not scale; see constraint 1.
- Collecting garbage between calls on a long-lived worker, which panics in
  starlark-rust; see constraint 2.
- Running extensions through the task runtime's loader with the full AXL
  globals. Builtins that read the runtime's `Env` from `eval.extra` would fail
  on a worker thread, and anything allocated on `ModuleEnv` cannot be shared.
  Orion's separate loader avoids both.
