# Orion performance against the reference generators

Recorded 2026-12-01 and 2026-12-02 on branch `orion-perf` with
`orion-parity tier2 bench` (`orion/parity/perf/bench.sh` runs it; the
`tier2::bench` module docs describe the method). The final numbers are for
`bcf969c19`.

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
  `ctx.aspect.orion.run` runs for `aspect configure`. The CLI task itself cannot
  express these invocations (see "What `aspect configure` lacks" below), so its own
  overhead is measured apart.
- **Scenarios**: `regenerate` (every generated rule removed) and `noop` (the pinned
  checkout). Orion states: `cold` (fresh copy, empty cache), `warm` (fresh copy at
  the same path, cache from the cold run: every file is read and hashed), `rerun`
  (no-op only: a second run on the warm run's tree). Copies are made outside the
  timed region.
- After every run the tree's BUILD files are compared with the case's expected
  ones; every run below wrote identical files.

## Results

5 runs per cell, the repositories interleaved, load 15.7-43.2.

| repository | scenario | tool | n | wall s, median (min-max) | user s | sys s | peak RSS MB | identical | load (1 min) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| bazel-contrib-publish-to-bcr | regenerate | reference | 5 | 0.07 (0.03-0.13) | 0.02 | 0.02 | 33 | 5/5 | 17.6-43.2 |
| bazel-contrib-publish-to-bcr | regenerate | orion cold | 5 | 0.04 (0.04-0.04) | 0.03 | 0.01 | 46 | 5/5 | 17.6-40.3 |
| bazel-contrib-publish-to-bcr | regenerate | orion warm | 5 | 0.03 (0.03-0.08) | 0.02 | 0.01 | 43 | 5/5 | 17.6-40.3 |
| bazel-contrib-publish-to-bcr | noop | reference | 5 | 0.03 (0.03-0.05) | 0.02 | 0.01 | 34 | 5/5 | 17.6-40.3 |
| bazel-contrib-publish-to-bcr | noop | orion cold | 5 | 0.04 (0.03-0.06) | 0.03 | 0.01 | 47 | 5/5 | 17.6-40.3 |
| bazel-contrib-publish-to-bcr | noop | orion warm | 5 | 0.03 (0.03-0.06) | 0.02 | 0.01 | 43 | 5/5 | 17.6-40.3 |
| bazel-contrib-publish-to-bcr | noop | orion rerun | 5 | 0.03 (0.02-0.04) | 0.02 | 0.01 | 41 | 5/5 | 17.6-40.3 |
| pflow-xyz-go-pflow | regenerate | reference | 5 | 0.14 (0.12-0.23) | 0.08 | 0.04 | 39 | 5/5 | 17.6-40.3 |
| pflow-xyz-go-pflow | regenerate | orion cold | 5 | 0.09 (0.09-0.12) | 0.16 | 0.05 | 99 | 5/5 | 17.6-40.3 |
| pflow-xyz-go-pflow | regenerate | orion warm | 5 | 0.08 (0.08-0.08) | 0.07 | 0.05 | 95 | 5/5 | 17.6-40.3 |
| pflow-xyz-go-pflow | noop | reference | 5 | 0.12 (0.12-0.19) | 0.08 | 0.03 | 41 | 5/5 | 17.6-40.3 |
| pflow-xyz-go-pflow | noop | orion cold | 5 | 0.09 (0.08-0.11) | 0.17 | 0.04 | 100 | 5/5 | 16.8-40.3 |
| pflow-xyz-go-pflow | noop | orion warm | 5 | 0.08 (0.08-0.10) | 0.08 | 0.04 | 95 | 5/5 | 16.8-40.3 |
| pflow-xyz-go-pflow | noop | orion rerun | 5 | 0.06 (0.06-0.08) | 0.07 | 0.02 | 85 | 5/5 | 16.8-40.3 |
| michelangelo-ai-michelangelo | regenerate | reference | 5 | 0.25 (0.20-0.50) | 0.15 | 0.13 | 48 | 5/5 | 16.8-40.3 |
| michelangelo-ai-michelangelo | regenerate | orion cold | 5 | 0.13 (0.12-0.20) | 0.21 | 0.12 | 141 | 5/5 | 16.8-37.8 |
| michelangelo-ai-michelangelo | regenerate | orion warm | 5 | 0.13 (0.12-0.15) | 0.17 | 0.12 | 134 | 5/5 | 16.8-37.8 |
| michelangelo-ai-michelangelo | noop | reference | 5 | 0.20 (0.20-0.26) | 0.16 | 0.11 | 52 | 5/5 | 20.4-37.8 |
| michelangelo-ai-michelangelo | noop | orion cold | 5 | 0.14 (0.11-0.16) | 0.24 | 0.10 | 144 | 5/5 | 20.4-37.8 |
| michelangelo-ai-michelangelo | noop | orion warm | 5 | 0.12 (0.10-0.13) | 0.18 | 0.11 | 143 | 5/5 | 20.4-35.6 |
| michelangelo-ai-michelangelo | noop | orion rerun | 5 | 0.08 (0.08-0.10) | 0.17 | 0.06 | 135 | 5/5 | 20.4-35.6 |
| vitruviansoftware-vitruvian-core | regenerate | reference | 5 | 0.27 (0.25-0.75) | 0.22 | 0.13 | 84 | 5/5 | 19.7-35.6 |
| vitruviansoftware-vitruvian-core | regenerate | orion cold | 5 | 0.19 (0.19-0.60) | 0.34 | 0.16 | 178 | 5/5 | 19.8-35.0 |
| vitruviansoftware-vitruvian-core | regenerate | orion warm | 5 | 0.16 (0.14-0.27) | 0.25 | 0.15 | 172 | 5/5 | 19.7-35.3 |
| vitruviansoftware-vitruvian-core | noop | reference | 5 | 0.24 (0.22-1.11) | 0.22 | 0.12 | 84 | 5/5 | 19.7-35.3 |
| vitruviansoftware-vitruvian-core | noop | orion cold | 5 | 0.19 (0.18-0.25) | 0.35 | 0.13 | 183 | 5/5 | 18.6-33.5 |
| vitruviansoftware-vitruvian-core | noop | orion warm | 5 | 0.15 (0.14-0.23) | 0.25 | 0.16 | 174 | 5/5 | 18.3-36.1 |
| vitruviansoftware-vitruvian-core | noop | orion rerun | 5 | 0.12 (0.12-0.77) | 0.24 | 0.10 | 169 | 5/5 | 18.3-36.1 |
| cockroachdb-cockroach | regenerate | reference | 5 | 1.54 (1.45-1.81) | 1.03 | 0.70 | 164 | 5/5 | 17.6-38.4 |
| cockroachdb-cockroach | regenerate | orion cold | 5 | 0.86 (0.80-1.31) | 1.80 | 1.49 | 415 | 5/5 | 16.7-36.4 |
| cockroachdb-cockroach | regenerate | orion warm | 5 | 0.77 (0.75-1.02) | 1.17 | 1.36 | 411 | 5/5 | 15.7-34.2 |
| cockroachdb-cockroach | noop | reference | 5 | 1.54 (1.34-1.60) | 1.08 | 0.59 | 190 | 5/5 | 18.4-39.9 |
| cockroachdb-cockroach | noop | orion cold | 5 | 0.78 (0.73-1.95) | 2.00 | 1.36 | 465 | 5/5 | 17.2-37.9 |
| cockroachdb-cockroach | noop | orion warm | 5 | 0.76 (0.71-0.86) | 1.42 | 1.22 | 461 | 5/5 | 16.5-35.2 |
| cockroachdb-cockroach | noop | orion rerun | 5 | 0.42 (0.41-0.46) | 1.29 | 0.60 | 427 | 5/5 | 16.5-35.2 |

| repository | scenario | reference s | orion cold s | orion warm s | orion rerun s | ref/orion cold | ref/orion warm | ref/orion rerun |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| bazel-contrib-publish-to-bcr | regenerate | 0.07 | 0.04 | 0.03 |  | 1.95x | 2.33x |  |
| bazel-contrib-publish-to-bcr | noop | 0.03 | 0.04 | 0.03 | 0.03 | 0.76x | 0.91x | 1.10x |
| pflow-xyz-go-pflow | regenerate | 0.14 | 0.09 | 0.08 |  | 1.54x | 1.70x |  |
| pflow-xyz-go-pflow | noop | 0.12 | 0.09 | 0.08 | 0.06 | 1.38x | 1.52x | 2.02x |
| michelangelo-ai-michelangelo | regenerate | 0.25 | 0.13 | 0.13 |  | 1.94x | 1.93x |  |
| michelangelo-ai-michelangelo | noop | 0.20 | 0.14 | 0.12 | 0.08 | 1.49x | 1.75x | 2.42x |
| vitruviansoftware-vitruvian-core | regenerate | 0.27 | 0.19 | 0.16 |  | 1.41x | 1.71x |  |
| vitruviansoftware-vitruvian-core | noop | 0.24 | 0.19 | 0.15 | 0.12 | 1.27x | 1.62x | 1.95x |
| cockroachdb-cockroach | regenerate | 1.54 | 0.86 | 0.77 |  | 1.79x | 1.99x |  |
| cockroachdb-cockroach | noop | 1.54 | 0.78 | 0.76 | 0.42 | 1.98x | 2.01x | 3.66x |

Every cell is at least as fast as the reference except bazel-contrib-publish-to-bcr
no-op: cold 38.5 ms against the reference's 29.4 ms (0.76x) and warm 32.4 ms
(0.91x); its rerun is 26.8 ms (1.10x). Its regenerate reference median, 73.6 ms
(28.5-132.5), is load noise: other runs measured the reference at 28-33 ms, so
regenerate cold (37.7 ms) is likely behind too and warm (31.6 ms) about even.

Peak memory is 1.3x to 2.8x the reference's: publish-to-bcr 41-47 MB (33-34),
pflow 85-100 MB (39-41), michelangelo 134-144 MB (48-52), vitruvian-core
169-183 MB (84), cockroach 411-465 MB (164-190).

## Before and after

The same bench, profiling build, of the engine at `be4235b8e` (the first
measurement's commit) run on its own `orion/` tree, load 5.3-12.7, against the final
build. Wall s, peak RSS MB, CPU (user + sys) s, medians of 5:

| repository | scenario | state | wall before | wall after | RSS before | RSS after | CPU before | CPU after |
|---|---|---|---|---|---|---|---|---|
| publish-to-bcr | regenerate | cold | 0.064 | 0.038 | 131 | 46 | 0.13 | 0.04 |
| publish-to-bcr | regenerate | warm | 0.040 | 0.032 | 79 | 43 | 0.09 | 0.03 |
| publish-to-bcr | noop | cold | 0.064 | 0.038 | 129 | 47 | 0.13 | 0.04 |
| publish-to-bcr | noop | warm | 0.040 | 0.032 | 80 | 43 | 0.09 | 0.03 |
| publish-to-bcr | noop | rerun | 0.032 | 0.027 | 73 | 41 | 0.08 | 0.03 |
| pflow | regenerate | cold | 0.116 | 0.092 | 170 | 99 | 0.69 | 0.21 |
| pflow | regenerate | warm | 0.098 | 0.084 | 159 | 95 | 0.22 | 0.12 |
| pflow | noop | cold | 0.129 | 0.089 | 177 | 100 | 0.73 | 0.21 |
| pflow | noop | warm | 0.109 | 0.081 | 173 | 95 | 0.24 | 0.12 |
| pflow | noop | rerun | 0.076 | 0.061 | 164 | 85 | 0.19 | 0.09 |
| michelangelo | regenerate | cold | 0.212 | 0.127 | 502 | 141 | 1.47 | 0.33 |
| michelangelo | regenerate | warm | 0.197 | 0.127 | 502 | 134 | 1.09 | 0.28 |
| michelangelo | noop | cold | 0.224 | 0.136 | 516 | 144 | 1.49 | 0.34 |
| michelangelo | noop | warm | 0.208 | 0.116 | 518 | 143 | 1.11 | 0.30 |
| michelangelo | noop | rerun | 0.178 | 0.084 | 507 | 135 | 1.02 | 0.24 |
| vitruvian-core | regenerate | cold | 0.432 | 0.194 | 857 | 178 | 2.35 | 0.51 |
| vitruvian-core | regenerate | warm | 0.390 | 0.159 | 853 | 172 | 1.74 | 0.40 |
| vitruvian-core | noop | cold | 0.447 | 0.187 | 854 | 183 | 2.36 | 0.49 |
| vitruvian-core | noop | warm | 0.376 | 0.146 | 862 | 174 | 1.72 | 0.43 |
| vitruvian-core | noop | rerun | 0.331 | 0.122 | 856 | 169 | 1.63 | 0.35 |
| cockroach | regenerate | cold | 3.663 | 0.859 | 5452 | 415 | 38.11 | 3.22 |
| cockroach | regenerate | warm | 3.397 | 0.771 | 5944 | 411 | 29.56 | 2.50 |
| cockroach | noop | cold | 3.820 | 0.777 | 5721 | 465 | 38.04 | 3.36 |
| cockroach | noop | warm | 3.463 | 0.764 | 6173 | 461 | 30.03 | 2.56 |
| cockroach | noop | rerun | 2.957 | 0.420 | 6485 | 427 | 28.08 | 1.90 |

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

The CLI itself, `aspect-cli configure` with no languages, last 4 of 7 runs: secure
on 0.10-0.11 s wall, 0.17-0.18 s user, 214-222 MB; off 0.08-0.09 s, 0.13-0.16 s,
173-177 MB. `aspect configure` adds that base to the engine's numbers above.

## What remains

- publish-to-bcr no-op, cold and warm, the cells still behind: about 9 ms cold and
  3 ms warm. Loading the JS extension costs about 8 ms of AXL parsing and evaluation
  per run (the `load` stage, 7.7-8.1 ms), which the reference, compiled Go, does not
  pay; the listing overlaps it.
- Memory. What secure mode does not explain is live data: on cockroach the parsed
  BUILD files of the walk (about 60 MB), the per-directory configuration, and the
  generated and merged copies of each file; live bytes peak at about 225 MB against
  461-472 MB of peak RSS. Fewer threads lower it further (391-396 MB at 4 threads,
  measured before the last two changes), at a wall-time cost on large repositories.

## What `aspect configure` lacks to run these cases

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

Run on cockroach with its languages in that order, `aspect configure --lang=visibility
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
ORION_TIMINGS=1 aspect configure               # the report from the CLI
```

The reference binaries come from `orion/parity/reference/build.sh` (or
`ORION_REFERENCE_MANIFEST`); the repositories from `tier2 fetch`, which
`bench.sh` runs.
