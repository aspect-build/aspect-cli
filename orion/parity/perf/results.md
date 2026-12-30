# Orion performance against the reference generators

Recorded 2026-12-01 and 2026-12-02 on branch `orion-perf` with
`orion-parity tier2 bench` (`orion/parity/perf/bench.sh` runs it; the
`tier2::bench` module docs describe the method). The final numbers are for
`806b142e7`.

## Machine and build

- Apple M3 Max, 16 cores (12 performance, 4 efficiency), 128 GB, macOS 26.5.2.
- Shared with other agents' builds and tests throughout. Every run records the
  1-minute load average it started under; the tables give the range. Wall times
  move with it, the references' included.
- Every number below is from cargo's `profiling` profile, the shipped release
  settings (opt-level 3, fat LTO, one codegen unit, panic=abort), with mimalloc in
  secure mode as the CLI ships it.

## What was timed

- **Reference**: the pinned binaries of `orion/parity/reference/` (Gazelle
  2.0.0-beta.2 `gazelle_binary`, aspect-gazelle `prebuilt-v0.0.29`), with each
  case's arguments and environment, as `tier2 settle` runs them.
- **Orion**: `orion-parity tier2 bench-orion`: the case's Gazelle arguments
  translated as the parity harness translates them, run through `orion_core::run`
  with the default worker count and a persistent extraction cache, which is what
  `ctx.aspect.generate.run` runs for `aspect generate`. The CLI task itself cannot
  express these invocations (see "What `aspect generate` lacks" below), so its own
  overhead is measured apart.
- **Scenarios**: `regenerate` (every generated rule removed) and `noop` (the pinned
  checkout). Orion states: `cold` (fresh copy, empty cache), `warm` (fresh copy at
  the same path, cache from the cold run: every file is read and hashed), `rerun`
  (no-op only: a second run on the warm run's tree). Copies are made outside the
  timed region.
- After every run the tree's BUILD files are compared with the case's expected
  ones; every run below wrote identical files.

## Results

5 runs per cell, the repositories interleaved, load 14.0-46.0.

| repository | scenario | tool | n | wall s, median (min-max) | user s | sys s | peak RSS MB | identical | load (1 min) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| bazel-contrib-publish-to-bcr | regenerate | reference | 5 | 0.05 (0.03-0.07) | 0.02 | 0.02 | 32 | 5/5 | 15.7-36.4 |
| bazel-contrib-publish-to-bcr | regenerate | orion cold | 5 | 0.03 (0.03-0.09) | 0.03 | 0.01 | 44 | 5/5 | 15.7-36.4 |
| bazel-contrib-publish-to-bcr | regenerate | orion warm | 5 | 0.03 (0.02-0.05) | 0.02 | 0.01 | 42 | 5/5 | 15.7-36.4 |
| bazel-contrib-publish-to-bcr | noop | reference | 5 | 0.03 (0.02-0.06) | 0.02 | 0.01 | 33 | 5/5 | 15.7-36.4 |
| bazel-contrib-publish-to-bcr | noop | orion cold | 5 | 0.03 (0.03-0.11) | 0.03 | 0.01 | 44 | 5/5 | 15.7-36.4 |
| bazel-contrib-publish-to-bcr | noop | orion warm | 5 | 0.03 (0.02-0.09) | 0.02 | 0.01 | 42 | 5/5 | 15.7-36.4 |
| bazel-contrib-publish-to-bcr | noop | orion rerun | 5 | 0.02 (0.02-0.04) | 0.02 | 0.01 | 39 | 5/5 | 15.7-36.4 |
| pflow-xyz-go-pflow | regenerate | reference | 5 | 0.13 (0.12-0.56) | 0.07 | 0.04 | 40 | 5/5 | 15.7-36.4 |
| pflow-xyz-go-pflow | regenerate | orion cold | 5 | 0.07 (0.06-0.11) | 0.14 | 0.04 | 77 | 5/5 | 15.7-36.4 |
| pflow-xyz-go-pflow | regenerate | orion warm | 5 | 0.06 (0.05-0.15) | 0.06 | 0.05 | 77 | 5/5 | 15.7-36.4 |
| pflow-xyz-go-pflow | noop | reference | 5 | 0.12 (0.11-0.23) | 0.08 | 0.03 | 41 | 5/5 | 15.7-36.4 |
| pflow-xyz-go-pflow | noop | orion cold | 5 | 0.07 (0.06-0.12) | 0.15 | 0.04 | 82 | 5/5 | 15.7-36.4 |
| pflow-xyz-go-pflow | noop | orion warm | 5 | 0.05 (0.05-0.13) | 0.07 | 0.03 | 78 | 5/5 | 15.7-36.4 |
| pflow-xyz-go-pflow | noop | orion rerun | 5 | 0.03 (0.03-0.08) | 0.06 | 0.02 | 70 | 5/5 | 15.7-36.4 |
| michelangelo-ai-michelangelo | regenerate | reference | 5 | 0.20 (0.19-0.28) | 0.15 | 0.11 | 49 | 5/5 | 15.7-36.4 |
| michelangelo-ai-michelangelo | regenerate | orion cold | 5 | 0.10 (0.10-0.13) | 0.19 | 0.10 | 107 | 5/5 | 15.7-36.4 |
| michelangelo-ai-michelangelo | regenerate | orion warm | 5 | 0.10 (0.10-0.53) | 0.15 | 0.10 | 103 | 5/5 | 15.1-34.2 |
| michelangelo-ai-michelangelo | noop | reference | 5 | 0.20 (0.18-1.15) | 0.16 | 0.10 | 52 | 5/5 | 15.1-34.2 |
| michelangelo-ai-michelangelo | noop | orion cold | 5 | 0.10 (0.09-0.53) | 0.21 | 0.09 | 112 | 5/5 | 15.1-34.2 |
| michelangelo-ai-michelangelo | noop | orion warm | 5 | 0.14 (0.10-0.81) | 0.19 | 0.10 | 102 | 5/5 | 15.1-34.2 |
| michelangelo-ai-michelangelo | noop | orion rerun | 5 | 0.10 (0.06-0.20) | 0.18 | 0.06 | 97 | 5/5 | 15.1-34.2 |
| vitruviansoftware-vitruvian-core | regenerate | reference | 5 | 0.38 (0.23-1.38) | 0.24 | 0.13 | 86 | 5/5 | 16.8-44.6 |
| vitruviansoftware-vitruvian-core | regenerate | orion cold | 5 | 0.19 (0.16-0.35) | 0.32 | 0.13 | 140 | 5/5 | 16.1-46.0 |
| vitruviansoftware-vitruvian-core | regenerate | orion warm | 5 | 0.13 (0.12-0.27) | 0.23 | 0.13 | 141 | 5/5 | 16.1-43.6 |
| vitruviansoftware-vitruvian-core | noop | reference | 5 | 0.24 (0.23-0.88) | 0.22 | 0.12 | 80 | 5/5 | 15.3-43.6 |
| vitruviansoftware-vitruvian-core | noop | orion cold | 5 | 0.19 (0.16-0.24) | 0.33 | 0.12 | 142 | 5/5 | 14.7-44.8 |
| vitruviansoftware-vitruvian-core | noop | orion warm | 5 | 0.13 (0.11-0.19) | 0.23 | 0.11 | 139 | 5/5 | 14.9-41.9 |
| vitruviansoftware-vitruvian-core | noop | orion rerun | 5 | 0.09 (0.09-0.42) | 0.23 | 0.10 | 127 | 5/5 | 14.9-41.9 |
| cockroachdb-cockroach | regenerate | reference | 5 | 1.51 (1.41-2.06) | 1.01 | 0.68 | 161 | 5/5 | 14.7-38.9 |
| cockroachdb-cockroach | regenerate | orion cold | 5 | 0.87 (0.80-1.29) | 1.69 | 1.04 | 338 | 5/5 | 14.0-41.7 |
| cockroachdb-cockroach | regenerate | orion warm | 5 | 0.81 (0.73-1.57) | 1.08 | 0.92 | 333 | 5/5 | 17.7-41.7 |
| cockroachdb-cockroach | noop | reference | 5 | 1.51 (1.46-13.83) | 1.09 | 0.58 | 189 | 5/5 | 17.0-39.1 |
| cockroachdb-cockroach | noop | orion cold | 5 | 0.82 (0.78-2.96) | 1.86 | 0.81 | 356 | 5/5 | 17.9-34.8 |
| cockroachdb-cockroach | noop | orion warm | 5 | 0.74 (0.73-1.79) | 1.27 | 0.83 | 352 | 5/5 | 16.9-33.2 |
| cockroachdb-cockroach | noop | orion rerun | 5 | 0.41 (0.39-0.86) | 1.14 | 0.35 | 337 | 5/5 | 16.9-33.2 |

| repository | scenario | reference s | orion cold s | orion warm s | orion rerun s | ref/orion cold | ref/orion warm | ref/orion rerun |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| bazel-contrib-publish-to-bcr | regenerate | 0.05 | 0.03 | 0.03 |  | 1.55x | 1.78x |  |
| bazel-contrib-publish-to-bcr | noop | 0.03 | 0.03 | 0.03 | 0.02 | 0.83x | 0.99x | 1.23x |
| pflow-xyz-go-pflow | regenerate | 0.13 | 0.07 | 0.06 |  | 2.04x | 2.39x |  |
| pflow-xyz-go-pflow | noop | 0.12 | 0.07 | 0.05 | 0.03 | 1.77x | 2.36x | 3.53x |
| michelangelo-ai-michelangelo | regenerate | 0.20 | 0.10 | 0.10 |  | 1.90x | 2.01x |  |
| michelangelo-ai-michelangelo | noop | 0.20 | 0.10 | 0.14 | 0.10 | 2.00x | 1.44x | 2.08x |
| vitruviansoftware-vitruvian-core | regenerate | 0.38 | 0.19 | 0.13 |  | 2.04x | 2.95x |  |
| vitruviansoftware-vitruvian-core | noop | 0.24 | 0.19 | 0.13 | 0.09 | 1.28x | 1.81x | 2.58x |
| cockroachdb-cockroach | regenerate | 1.51 | 0.87 | 0.81 |  | 1.73x | 1.86x |  |
| cockroachdb-cockroach | noop | 1.51 | 0.82 | 0.74 | 0.41 | 1.85x | 2.05x | 3.71x |

Every cell is at least as fast as the reference except bazel-contrib-publish-to-bcr
no-op cold: 31.5 ms against the reference's 26.0 ms (0.83x). Its warm run is even
(26.2 ms) and its rerun ahead (21.1 ms, 1.23x); regenerate cold is 32.0 ms and warm
27.7 ms against a reference median of 49.4 ms (load noise; 28-33 ms in quieter runs).

Peak memory is 1.3x to 2.2x the reference's: publish-to-bcr 39-44 MB (32-33), pflow
70-82 MB (40-41), michelangelo 97-112 MB (49-52), vitruvian-core 127-142 MB (80-86),
cockroach 333-356 MB (161-189). Live heap data peaks below the reference's whole
RSS on the smaller repositories (publish-to-bcr 15 MB, pflow 29 MB, michelangelo
47 MB; cockroach 188 MB); the rest is the allocator's (see "What remains").

## Before and after

The same bench, profiling build, of the engine at `be4235b8e` (the first
measurement's commit) run on its own `orion/` tree, load 5.3-12.7, against the final
build. Wall s, peak RSS MB, CPU (user + sys) s, medians of 5:

| repository | scenario | state | wall before | wall after | RSS before | RSS after | CPU before | CPU after |
|---|---|---|---|---|---|---|---|---|
| publish-to-bcr | regenerate | cold | 0.064 | 0.032 | 131 | 44 | 0.13 | 0.04 |
| publish-to-bcr | regenerate | warm | 0.040 | 0.028 | 79 | 42 | 0.09 | 0.03 |
| publish-to-bcr | noop | cold | 0.064 | 0.031 | 129 | 44 | 0.13 | 0.04 |
| publish-to-bcr | noop | warm | 0.040 | 0.026 | 80 | 42 | 0.09 | 0.03 |
| publish-to-bcr | noop | rerun | 0.032 | 0.021 | 73 | 39 | 0.08 | 0.03 |
| pflow | regenerate | cold | 0.116 | 0.066 | 170 | 77 | 0.69 | 0.18 |
| pflow | regenerate | warm | 0.098 | 0.056 | 159 | 77 | 0.22 | 0.11 |
| pflow | noop | cold | 0.129 | 0.068 | 177 | 82 | 0.73 | 0.19 |
| pflow | noop | warm | 0.109 | 0.051 | 173 | 78 | 0.24 | 0.10 |
| pflow | noop | rerun | 0.076 | 0.034 | 164 | 70 | 0.19 | 0.08 |
| michelangelo | regenerate | cold | 0.212 | 0.105 | 502 | 107 | 1.47 | 0.29 |
| michelangelo | regenerate | warm | 0.197 | 0.099 | 502 | 103 | 1.09 | 0.25 |
| michelangelo | noop | cold | 0.224 | 0.102 | 516 | 112 | 1.49 | 0.29 |
| michelangelo | noop | warm | 0.208 | 0.142 | 518 | 102 | 1.11 | 0.29 |
| michelangelo | noop | rerun | 0.178 | 0.099 | 507 | 97 | 1.02 | 0.24 |
| vitruvian-core | regenerate | cold | 0.432 | 0.186 | 857 | 140 | 2.35 | 0.45 |
| vitruvian-core | regenerate | warm | 0.390 | 0.129 | 853 | 141 | 1.74 | 0.36 |
| vitruvian-core | noop | cold | 0.447 | 0.190 | 854 | 142 | 2.36 | 0.45 |
| vitruvian-core | noop | warm | 0.376 | 0.135 | 862 | 139 | 1.72 | 0.34 |
| vitruvian-core | noop | rerun | 0.331 | 0.094 | 856 | 127 | 1.63 | 0.33 |
| cockroach | regenerate | cold | 3.663 | 0.872 | 5452 | 338 | 38.11 | 2.77 |
| cockroach | regenerate | warm | 3.397 | 0.813 | 5944 | 333 | 29.56 | 2.00 |
| cockroach | noop | cold | 3.820 | 0.817 | 5721 | 356 | 38.04 | 2.76 |
| cockroach | noop | warm | 3.463 | 0.737 | 6173 | 352 | 30.03 | 2.10 |
| cockroach | noop | rerun | 2.957 | 0.408 | 6485 | 337 | 28.08 | 1.50 |

## The changes, one hotspot each

Each was measured against the build before it, interleaved; each kept tier 1 (both
engines), all 822 tier-2 cases and watch mode at their state. Earlier ones were
measured with cargo's `release` profile (opt-level "z"), noted as such.

| change | evidence | before | after |
|---|---|---|---|
| Plain `exclude` patterns compared as strings (`f9049040b`) | 499 of the walk's 782 samples in `glob::matches_any` | cockroach regenerate 6.58 s cold, 5.51 s warm (release) | 5.46 s, 4.89 s |
| `ctx.data` shared as frozen layers (`2f5c786cd`) | converting Go's data, which holds its repository tables, was 19.7 of 43 s CPU | cockroach regenerate warm 4.3-5.5 s, 43 s CPU, 5.2-5.5 GB (release) | 1.72 s, 5.1 s, 964 MB |
| The walk's listing on every core (`d35fd6297`) | the walk was serial | cockroach walk 548-633 ms (release) | 147-164 ms |
| Go headers parsed alone (`b9ee303df`) | tree-sitter parsed every Go file whole; Gazelle reads imports only | cockroach extract stage 725-805 ms, 12.5-13.0 s user | 323-356 ms, 5.0 s |
| `ctx.repos` built when read (`b3d6be5af`) | every configure call allocated 1167 repository rules | cockroach configure stage 282 ms, 1.0-1.15 GB | 42 ms, 690-720 MB |
| Workers of 4 directories (`6e615edbe`) | worker heaps free only when the worker ends | cockroach 687-721 MB | 569-577 MB |
| Sources extracted when read (`4d1ee3f3f`) | two bundled `dist/*.js` (10.6 MB) parsed and never read | publish-to-bcr cold 59.9 ms | 36.0 ms |
| Listing while the extensions load (`5ece87aa6`) | extensions load (8 ms, 30 ms for six languages) before any listing | publish-to-bcr cold 35.9 ms, rerun 27.4 ms | 33.6 ms, 25.8 ms |
| Threads in proportion to a stage's work (`9ca34c5f7`) | publish-to-bcr spent 80 ms of system time on 16 threads per stage | publish-to-bcr cold 34.7 ms, rerun 27.2 ms | 30.7 ms, 23.6 ms |
| Directive values shared with the parent (`4b6f2e29e`) | each directory copied every language's directive values | cockroach configure growth 53 MB, peak live 295 MB | 27 MB, 264 MB |
| A node's comments out of line (`5f591d94a`) | three empty vectors, 72 bytes, on every syntax node | cockroach peak live 241 MB | 225 MB |
| The performance cores by default (`bcf969c19`) | efficiency cores added memory, not speed | cockroach 506-519 MB | 461-472 MB, wall unchanged |
| Extension files loaded in parallel (`9bdab7af1`) | files evaluated one at a time; the first waited 1.6 ms for the globals' first-touch page faults | publish-to-bcr load stage 7.7 ms, cold 35.8 ms | 5.0 ms, 32.3 ms |
| cc's header index as JSON text (`e6a348940`) | a 32,569-entry dict literal parsed and compiled on every gazelle-v2 run, cc disabled or not | pflow 107 MB, vitruvian-core 187 MB | 100 MB, 176 MB |
| A worker per directory (`2cfdaa2ef`) | a worker's heap held four directories' callback allocations | cockroach 464 MB, michelangelo 141 MB | 433 MB, 124 MB, wall unchanged |
| `generate.data_file` for cc's index (`a9cf48114`) | the decoded index held by every run that loads cc | pflow 94 MB, michelangelo 124 MB; pflow load stage 27 ms | 81-85 MB, 116 MB; 9 ms |
| At most eight threads by default (`19de83fe8`) | threads past eight added memory, not speed | cockroach 0.65 s, 426 MB (12 threads) | 0.61 s, 384 MB |
| Generation takes the BUILD file (`806b142e7`) | each updated directory's parsed file held twice, the walk's copy unread after generation | cockroach peak live 223 MB, 383 MB RSS | 188 MB, 358 MB |

## Secure mode

The same commit built with and without mimalloc's secure mode (the latter a local
build, not shipped), interleaved, 5 runs per cell, load 13.5-73.9. Peak RSS MB,
median over each repository's states:

| repository | reference | secure on | secure off | share of the gap secure mode explains |
|---|---|---|---|---|
| publish-to-bcr | 34 | 44 | 26 | all of it (off is under the reference) |
| pflow | 41 | 102 | 72 | 48% |
| michelangelo | 52 | 161 | 105 | 52% |
| vitruvian-core | 86 | 198 | 131 | 60% |
| cockroach | 189 | 506 | 390 | 37% |

The CLI itself, `aspect-cli generate` with no languages, last 4 of 7 runs: secure
on 0.10-0.11 s wall, 0.17-0.18 s user, 214-222 MB; off 0.08-0.09 s, 0.13-0.16 s,
173-177 MB. `aspect generate` adds that base to the engine's numbers above.

## What remains

- publish-to-bcr no-op cold, about 5 ms behind. Its warm run, which reads the
  extraction cache, is even, so the gap is extracting the JS sources on a cold cache
  plus the extension load (5.0 ms of AXL parsing and evaluation, js.axl's own
  compile 2.4 ms of it), which the reference, compiled Go, does not pay.
- Memory, 1.3x to 2.2x the reference. Live data is no longer the gap on the smaller
  repositories; the allocator is. mimalloc's region of pflow's process holds 44 MB
  resident after loading and 61 MB at the end against 15-21 MB live: in secure mode
  v3 extends a page's free list by at least 32 blocks, writing an encoded link into
  each, so a thread touches 32 OS pages per size class of 4 KB and up, and every
  stage runs on threads of its own. Within secure mode the levers left are fewer
  threads (cockroach 358 MB at 4 threads against 384 MB at 8, before the last
  change, but 0.77 s against 0.61 s) and returning freed memory sooner: a purge
  delay of 10 ms instead of v3's 1000 ms lowers cockroach from 433 MB to 389 MB
  and `aspect-cli generate` in an empty repository from 220 MB to 205 MB at no
  time cost (a separate commit, `bc2f2b561`, held for a decision, since it changes
  the CLI's allocator for every task).
- Interning the index's strings and labels would save little on cockroach, whose
  index stage adds under 1 MB of live data. On large JS trees the index was the
  largest item until it referred to imports in place (see "Memory on large JS
  trees").

## Memory on large JS trees

Recorded 2026-12-05 on `orion`: the engine at `cb06fe3bf` ("before") against
the six commits after it, `b428e0bd8` to `450a5c89d` ("after"), on the machine
above, shared with other agents' work as before; cargo's `profiling` profile,
mimalloc in secure mode.

### The trees

Four synthetic trees of 2,000 JS packages, each package 4 subdirectories of 5
`.ts` files and an `.svg` (50,000 files, 10,000 directories, 195 MB), every
file importing a file of the next package, run as `tier2 bench-orion` runs a
case (aspect-gazelle's arguments, `--jobs 0`) and by the pinned aspect-gazelle
with `ENABLE_LANGUAGES=js`:

- `glob`, `list`: `generation_mode update_only`, one `ts_project` per package
  whose kept `srcs` is a glob or a list.
- `globdir`, `listdir`: the default directory mode, so each subdirectory is a
  package; every import then resolves to two targets, and both tools exit 1
  with the same 8,000 resolution errors.

Both tools wrote identical BUILD files in every run.

### Results

3 rounds, the trees and tools interleaved, a fresh copy per run, load 9.6-30.2.
Medians; Orion cold (empty extraction cache) and warm (cache from the cold run).

| tree | tool | wall s | user s | sys s | peak RSS MB | RSS / reference |
|---|---|---|---|---|---|---|
| glob | reference | 2.16 | 1.06 | 10.32 | 167 | |
| glob | before, cold / warm | 1.60 / 1.58 | 1.51 / 1.49 | 2.98 / 2.97 | 408 / 405 | 2.4x |
| glob | after, cold / warm | 1.53 / 1.51 | 1.33 / 1.31 | 2.97 / 3.00 | 256 / 251 | 1.5x |
| list | reference | 2.38 | 1.06 | 10.27 | 177 | |
| list | before, cold / warm | 1.58 / 1.61 | 1.50 / 1.51 | 2.98 / 2.96 | 416 / 410 | 2.4x |
| list | after, cold / warm | 1.48 / 1.47 | 1.32 / 1.31 | 2.91 / 2.88 | 262 / 256 | 1.5x |
| globdir | reference | 2.11 | 1.04 | 2.79 | 220 | |
| globdir | before, cold / warm | 2.15 / 2.14 | 2.56 / 2.53 | 4.67 / 4.57 | 684 / 674 | 3.1x |
| globdir | after, cold / warm | 1.92 / 1.96 | 2.14 / 2.12 | 4.51 / 4.59 | 421 / 416 | 1.9x |
| listdir | reference | 2.32 | 1.05 | 2.93 | 251 | |
| listdir | before, cold / warm | 2.16 / 2.15 | 2.54 / 2.52 | 3.78 / 3.72 | 690 / 680 | 2.7x |
| listdir | after, cold / warm | 2.01 / 1.98 | 2.15 / 2.13 | 3.87 / 3.78 | 430 / 424 | 1.7x |

### Where the memory went

Unlike the repositories above, the gap here was live data, not the allocator:
`glob`'s live heap peaked at 289 MB and `globdir`'s at 485 MB, above the
reference's whole RSS. Each stage's live bytes come from a counting wrapper
around mimalloc (a local build), and what was live at the peak from a dhat
heap profile (`dhat::Alloc`, also local) grouped by Orion frame:

| what | glob before | globdir before | change |
|---|---|---|---|
| the finished index (`RuleIndex::finish`): every import copied twice more, as a per-label table and as `by_import` keys | 78 MB | 96 MB | `b428e0bd8` |
| `ctx.data` layers: JS sets `package_cfgs = ... + [cfg]` and `cfg = child(parent)` in every directory, and a layer converted each set value whole, so every layer held each ancestor's configuration | 10 MB | 59 MB | `278d75096` |
| each directory's `ctx.targets.provide` records, copied into the index and kept by the directory | 32 MB | | `f2e5d317a` |
| a generated rule's private data, copied to its merged rule | 24 MB | | `3dd48883e` |
| `Dir`s, 1,184 bytes each, 712 of them two inline options of which a directory holds one, in a vector doubled past its length | 2 MB | 19 MB | `ad94a3ff2` |
| saving the extraction cache, which cloned every entry and serialized into one buffer (transient) | 25 MB | 25 MB | `450a5c89d` |

After them the live heap peaks at 163 MB on `glob` and 275 MB on `globdir`
(per stage, live MB before / after: configure 65 / 54 and 152 / 80, generate
155 / 144 and 275 / 203, index 212 / 150 and 376 / 245, resolve 279 / 154 and
466 / 259). The commits' messages give each change's measurements.

### Before and after on the repositories above

`tier2 bench` of the two builds, 5 rounds of one run per cell, the repositories
and builds interleaved, load 7.4-13.2; every run of both wrote the expected
files. Medians; wall s, peak RSS MB, CPU (user + sys) s, the reference's RSS
over both builds' runs:

| repository | scenario | state | wall before | wall after | RSS before | RSS after | reference RSS | CPU before | CPU after |
|---|---|---|---|---|---|---|---|---|---|
| publish-to-bcr | regenerate | cold | 0.042 | 0.033 | 42 | 40 | 32 | 0.04 | 0.04 |
| publish-to-bcr | regenerate | warm | 0.028 | 0.027 | 39 | 36 | 32 | 0.03 | 0.03 |
| publish-to-bcr | noop | cold | 0.033 | 0.032 | 43 | 40 | 31 | 0.04 | 0.04 |
| publish-to-bcr | noop | warm | 0.028 | 0.027 | 39 | 37 | 31 | 0.04 | 0.03 |
| publish-to-bcr | noop | rerun | 0.023 | 0.022 | 37 | 36 | 31 | 0.02 | 0.03 |
| pflow | regenerate | cold | 0.064 | 0.061 | 66 | 62 | 38 | 0.19 | 0.18 |
| pflow | regenerate | warm | 0.053 | 0.051 | 65 | 60 | 38 | 0.10 | 0.10 |
| pflow | noop | cold | 0.060 | 0.058 | 67 | 65 | 39 | 0.19 | 0.18 |
| pflow | noop | warm | 0.055 | 0.049 | 63 | 63 | 39 | 0.11 | 0.09 |
| pflow | noop | rerun | 0.036 | 0.036 | 54 | 53 | 39 | 0.08 | 0.08 |
| michelangelo | regenerate | cold | 0.097 | 0.093 | 83 | 77 | 45 | 0.27 | 0.27 |
| michelangelo | regenerate | warm | 0.090 | 0.089 | 79 | 76 | 45 | 0.23 | 0.22 |
| michelangelo | noop | cold | 0.096 | 0.093 | 85 | 79 | 50 | 0.28 | 0.28 |
| michelangelo | noop | warm | 0.089 | 0.088 | 84 | 81 | 50 | 0.24 | 0.23 |
| michelangelo | noop | rerun | 0.064 | 0.064 | 83 | 78 | 50 | 0.21 | 0.21 |
| vitruvian-core | regenerate | cold | 0.166 | 0.156 | 117 | 109 | 73 | 0.48 | 0.44 |
| vitruvian-core | regenerate | warm | 0.124 | 0.113 | 118 | 103 | 73 | 0.38 | 0.36 |
| vitruvian-core | noop | cold | 0.162 | 0.154 | 120 | 110 | 83 | 0.47 | 0.44 |
| vitruvian-core | noop | warm | 0.120 | 0.114 | 116 | 105 | 83 | 0.38 | 0.36 |
| vitruvian-core | noop | rerun | 0.097 | 0.090 | 113 | 101 | 83 | 0.35 | 0.32 |
| cockroach | regenerate | cold | 0.824 | 0.806 | 279 | 242 | 151 | 2.60 | 2.53 |
| cockroach | regenerate | warm | 0.771 | 0.739 | 276 | 240 | 151 | 2.01 | 1.96 |
| cockroach | noop | cold | 0.792 | 0.768 | 299 | 258 | 180 | 2.65 | 2.58 |
| cockroach | noop | warm | 0.732 | 0.703 | 298 | 256 | 180 | 2.06 | 2.00 |
| cockroach | noop | rerun | 0.419 | 0.399 | 289 | 258 | 180 | 1.54 | 1.48 |

Peak memory is now 1.2x to 1.7x the reference's (36-65 MB against 31-39 MB on
the two smallest, 240-258 MB against 151-180 MB on cockroach), from 1.2x to
1.9x before, and no cell is slower than before.

### Three representation costs

Three costs beyond the reference's remained after those commits, each a few
percent of the peak, and three more commits remove them:

- `51bbb3470`: an `ImportSpec` and a `Symbol` held their language as a
  `String`, an allocation for each import a rule provides, held in its private
  data and again in its index record (1,080,000 imports on `globdir`); they now
  share an `Arc<str>` per language and thread.
- `074c73175`: `AttrValue` was 80 bytes, as large as its inline `Import`, with
  `Glob`'s two vectors inline too; both are boxed, making it 32.
- `eb2ba4e61`: a rule the merge inserted into a file was a copy, the generated
  rule kept for the merge after resolution to match by; the file's rule is now
  the generated rule, as in Gazelle.

Live peak (counting wrapper, one run each): `glob` 165.2 to 152.4 MB, `globdir`
276.5 to 251.8 MB, and 0.8 and 1.7 million fewer allocations. Timed against
`89796182f`, both `profiling` builds, every run of both writing the reference's
files: on the trees, 3 rounds of cold runs, interleaved, load 8.7-19.5,
medians:

| tree | wall s before / after | user s before / after | peak RSS MB before / after |
|---|---|---|---|
| glob | 1.58 / 1.42 | 1.33 / 1.28 | 255 / 243 |
| list | 1.53 / 1.43 | 1.32 / 1.29 | 255 / 242 |
| globdir | 1.93 / 1.85 | 2.16 / 2.07 | 418 / 397 |
| listdir | 1.96 / 1.92 | 2.15 / 2.08 | 432 / 397 |

On the repositories above (`tier2 bench`, 5 rounds of one run per cell,
interleaved, load 7.6-17.4), no cell's median wall time rose by more than
2 ms, cockroach's fell 1-15 ms, and its peak RSS fell 9-21 MB (to 218-249 MB).

### What remains

On `glob`, 152 MB of live data at the peak against the reference's 167 MB RSS;
the RSS gap is mimalloc's secure mode over that, as on the repositories above.
What is live is what Gazelle's pipeline holds until it writes: every
directory's generated rules with their syntax trees, the merged files, the
index's records (330,000 imports on `glob`, 1,080,000 on `globdir`) and the
rules' private data, the JS imports each rule resolves.

The directory-mode trees spend more CPU than the reference (2.1 s user against
1.0 s): 10,000 `generate_rules` calls, each on a fresh worker, run JS's AXL where the
reference runs compiled Go, and reading 40,000 sources on eight threads costs
4.5 s of system time against 2.8 s. Wall time stays ahead (1.9 s against
2.1-2.3 s).

## What `aspect generate` lacks to run these cases

The harness's engine (`crates/orion-parity/src/orion.rs`) passes `orion_core::Options`
the CLI task cannot:

- `flag_directives`, the reference's language flags as root directive values
  (`LANGUAGE_FLAGS`): `-go_prefix` (cockroach passes
  `github.com/cockroachdb/cockroach`), `-bzlmod` (every Bzlmod repository), and
  `-build_tags`, `-go_naming_convention`, `-go_naming_convention_external`,
  `-go_proto_compiler`, `-go_grpc_compiler`, `-proto`, `-proto_group`,
  `-proto_import_prefix`, `-external`, `-go_repository_mode`,
  `-go_repository_module_mode`.
- `repo_config`, Gazelle's `-repo_config`: the harness writes
  `../inputs/go_repository_config` beside each case root
  (`tier2/case.rs` `materialize`) from the `go.mod` or `go.work` that `MODULE.bazel`'s
  `go_deps.from_file` names, with naming conventions and `bazel_dep` apparent names
  (`tier2/inputs.rs` `go_repository_config`), as bazel-gazelle's `go_deps` extension
  writes it for the runner. Without it the run reads the WORKSPACE file.
- The reference's formatting profile: buildtools `2eb4fccefb52` for Gazelle v2
  cases, `eaa4d125b423` for aspect-gazelle ones; the task formats with
  `profiles.DEFAULT` (buildifier v10.2.0), which orders loads differently.
- For aspect-gazelle cases, Gazelle v1's defaults: `--index=all --recursive=true`.
- Language order and the disabled languages: the harness runs `visibility` first,
  then the case's languages, and loads the reference binary's other languages
  disabled (they still configure and fix loads); the task runs its modules'
  languages in module order and enables the subset `--lang` names.

Run on cockroach with its languages in that order, `aspect generate --lang=visibility
--lang=proto --lang=go` changed 126 checked-in BUILD files: loads reordered, a
`cc_library` load added, and Go dependencies resolved differently without `-go_prefix`.

## Reproducing

```sh
orion/parity/perf/bench.sh                     # every repository above, 5 runs
orion/parity/perf/bench.sh --runs 1 pflow-xyz-go-pflow
cargo build --profile profiling -p orion-parity
target/profiling/orion-parity tier2 bench --repo cockroachdb-cockroach --runs 1 \
  --tool orion --timings --out /tmp/ck.jsonl  # with the stage report
target/profiling/orion-parity tier2 bench --repo cockroachdb-cockroach --runs 1 \
  --tool orion --jobs 4 --out /tmp/ck4.jsonl  # another worker count
python3 -I orion/parity/perf/summarize.py /tmp/ck.jsonl
ASPECT_GENERATE_TIMINGS=1 aspect generate                # the report from the CLI
```

The reference binaries come from `orion/parity/reference/build.sh` (or
`ORION_REFERENCE_MANIFEST`); the repositories from `tier2 fetch`, which
`bench.sh` runs.
