# Orion performance against the reference generators

Recorded 2026-12-01 and 2026-12-02 on branch `orion-perf` (based on `orion` at
`be4235b8e`), with `orion/parity/perf/bench.sh` and `orion-parity tier2 bench`.
`orion-parity tier2 bench --help` and the `tier2::bench` module docs describe the
method; this file records one run and what it showed.

## Machine

- Apple M3 Max, 16 cores (12 performance, 4 efficiency), 128 GB, macOS 26.5.2.
- Shared with other agents' builds and tests throughout: the 1-minute load
  average ranged from about 6 to 120 during the runs. Every run records the load
  it started under; the tables give the range. Orion uses every core and the
  references mostly one, so load skews Orion's wall times more. User and system
  CPU times are less sensitive to it.

## What was timed

- **Reference**: the pinned binaries of `orion/parity/reference/` (Gazelle
  2.0.0-beta.2 `gazelle_binary`, aspect-gazelle `prebuilt-v0.0.29`), with each
  case's arguments and environment, as `tier2 settle` runs them.
- **Orion**: `orion-parity tier2 bench-orion`, a release build (`lto = "fat"`,
  `opt-level = "z"`, mimalloc, as the CLI ships): the case's Gazelle arguments
  translated as the parity harness translates them, run through
  `orion_core::run` on every core with a persistent extraction cache. That is the
  call `ctx.aspect.orion.run` makes for the CLI task. The CLI task itself was not
  timed, because it cannot express these invocations: it has no way to pass a
  language flag (`-go_prefix`, `-bzlmod`), `-repo_config` or the reference's
  formatting profile. Run on cockroach with its languages, the release CLI
  (`aspect configure`, then named `aspect orion`, with `--lang=visibility --lang=proto --lang=go`) changed 126 checked-in
  BUILD files, so its times would not compare like with like.
- **CLI overhead**, measured apart: the release `aspect-cli orion` (now `aspect configure`) in a
  repository with no languages takes 0.20-0.21 s wall, 0.31-0.33 s user and
  217-223 MB peak RSS (5 runs, load 14), on top of what Orion does.
- **Scenarios**, per repository: `regenerate` (the regenerate-repo case: every
  generated rule removed) and `noop` (the pinned checkout). Orion states: `cold`
  (fresh copy, empty cache), `warm` (fresh copy at the same path, cache from the
  cold run: every file is read and hashed, results come from the cache), `rerun`
  (no-op only: a second run on the warm run's tree, where stat entries spare the
  reads). Copies are made outside the timed region.
- **Output**: after every run the tree's BUILD files are compared with the case's
  expected ones. Every run below wrote identical BUILD files (`identical`
  column).
- Wall time from the harness; user, system and peak RSS from `/usr/bin/time -l`.

## Results

5 runs per repository, scenario and state (6 for two vitruvian-core rows, where
an interrupted step left an extra run), with the walk fix below applied.

| repository | scenario | tool | n | wall s, median (min-max) | user s | sys s | peak RSS MB | identical | load (1 min) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| cockroachdb-cockroach | regenerate | reference | 5 | 1.62 (1.52-2.39) | 1.06 | 0.71 | 160 | 5/5 | 12.5-30.6 |
| cockroachdb-cockroach | regenerate | orion cold | 5 | 7.34 (5.88-11.14) | 57.64 | 3.15 | 5226 | 5/5 | 12.2-26.4 |
| cockroachdb-cockroach | regenerate | orion warm | 5 | 6.73 (4.77-14.04) | 43.27 | 4.59 | 5187 | 5/5 | 17.6-26.0 |
| cockroachdb-cockroach | noop | reference | 5 | 1.52 (1.47-1.61) | 1.10 | 0.58 | 190 | 5/5 | 17.1-30.0 |
| cockroachdb-cockroach | noop | orion cold | 5 | 8.39 (5.74-8.86) | 57.05 | 2.88 | 5354 | 5/5 | 16.7-27.9 |
| cockroachdb-cockroach | noop | orion warm | 5 | 6.27 (5.57-8.58) | 43.49 | 3.37 | 5384 | 5/5 | 19.1-33.6 |
| cockroachdb-cockroach | noop | orion rerun | 5 | 4.70 (4.31-7.30) | 43.37 | 1.93 | 5629 | 5/5 | 20.4-35.2 |
| vitruviansoftware-vitruvian-core | regenerate | reference | 6 | 0.24 (0.22-0.34) | 0.23 | 0.12 | 92 | 6/6 | 12.3-22.2 |
| vitruviansoftware-vitruvian-core | regenerate | orion cold | 6 | 0.74 (0.67-0.92) | 3.50 | 0.32 | 845 | 6/6 | 11.9-21.0 |
| vitruviansoftware-vitruvian-core | regenerate | orion warm | 5 | 0.66 (0.51-0.71) | 2.43 | 0.35 | 835 | 5/5 | 11.2-20.5 |
| vitruviansoftware-vitruvian-core | noop | reference | 5 | 0.23 (0.22-0.33) | 0.23 | 0.11 | 80 | 5/5 | 10.8-22.4 |
| vitruviansoftware-vitruvian-core | noop | orion cold | 5 | 0.71 (0.66-1.12) | 3.51 | 0.30 | 863 | 5/5 | 10.8-21.1 |
| vitruviansoftware-vitruvian-core | noop | orion warm | 5 | 0.56 (0.52-0.94) | 2.38 | 0.33 | 876 | 5/5 | 10.1-22.8 |
| vitruviansoftware-vitruvian-core | noop | orion rerun | 5 | 0.51 (0.48-0.73) | 2.36 | 0.25 | 847 | 5/5 | 10.1-22.8 |
| michelangelo-ai-michelangelo | regenerate | reference | 5 | 0.19 (0.18-0.22) | 0.15 | 0.11 | 48 | 5/5 | 8.5-9.6 |
| michelangelo-ai-michelangelo | regenerate | orion cold | 5 | 0.33 (0.31-0.35) | 2.12 | 0.22 | 504 | 5/5 | 8.0-9.6 |
| michelangelo-ai-michelangelo | regenerate | orion warm | 5 | 0.29 (0.28-0.31) | 1.46 | 0.23 | 503 | 5/5 | 8.0-9.6 |
| michelangelo-ai-michelangelo | noop | reference | 5 | 0.19 (0.17-0.19) | 0.16 | 0.08 | 52 | 5/5 | 8.0-9.6 |
| michelangelo-ai-michelangelo | noop | orion cold | 5 | 0.36 (0.33-0.37) | 2.17 | 0.20 | 516 | 5/5 | 8.0-9.6 |
| michelangelo-ai-michelangelo | noop | orion warm | 5 | 0.33 (0.30-0.34) | 1.50 | 0.25 | 513 | 5/5 | 8.0-9.1 |
| michelangelo-ai-michelangelo | noop | orion rerun | 5 | 0.28 (0.27-0.33) | 1.49 | 0.16 | 508 | 5/5 | 8.5-9.4 |
| pflow-xyz-go-pflow | regenerate | reference | 5 | 0.11 (0.11-0.11) | 0.07 | 0.03 | 39 | 5/5 | 8.5-9.7 |
| pflow-xyz-go-pflow | regenerate | orion cold | 5 | 0.17 (0.17-0.17) | 0.92 | 0.10 | 167 | 5/5 | 8.5-9.7 |
| pflow-xyz-go-pflow | regenerate | orion warm | 5 | 0.14 (0.14-0.14) | 0.19 | 0.11 | 156 | 5/5 | 8.5-9.7 |
| pflow-xyz-go-pflow | noop | reference | 5 | 0.11 (0.11-0.12) | 0.08 | 0.03 | 41 | 5/5 | 8.5-9.7 |
| pflow-xyz-go-pflow | noop | orion cold | 5 | 0.19 (0.19-0.19) | 0.95 | 0.10 | 172 | 5/5 | 8.5-9.7 |
| pflow-xyz-go-pflow | noop | orion warm | 5 | 0.15 (0.15-0.16) | 0.21 | 0.10 | 170 | 5/5 | 8.5-9.7 |
| pflow-xyz-go-pflow | noop | orion rerun | 5 | 0.12 (0.12-0.12) | 0.21 | 0.07 | 158 | 5/5 | 8.5-9.7 |
| bazel-contrib-publish-to-bcr | regenerate | reference | 5 | 0.03 (0.03-0.03) | 0.02 | 0.01 | 34 | 5/5 | 9.2-9.7 |
| bazel-contrib-publish-to-bcr | regenerate | orion cold | 5 | 0.10 (0.10-0.10) | 0.13 | 0.05 | 127 | 5/5 | 9.2-9.7 |
| bazel-contrib-publish-to-bcr | regenerate | orion warm | 5 | 0.05 (0.05-0.05) | 0.06 | 0.05 | 77 | 5/5 | 9.2-9.7 |
| bazel-contrib-publish-to-bcr | noop | reference | 5 | 0.03 (0.03-0.03) | 0.02 | 0.01 | 33 | 5/5 | 9.2-9.7 |
| bazel-contrib-publish-to-bcr | noop | orion cold | 5 | 0.10 (0.10-0.10) | 0.13 | 0.05 | 129 | 5/5 | 9.2-9.7 |
| bazel-contrib-publish-to-bcr | noop | orion warm | 5 | 0.05 (0.05-0.06) | 0.06 | 0.05 | 79 | 5/5 | 9.2-9.7 |
| bazel-contrib-publish-to-bcr | noop | orion rerun | 5 | 0.04 (0.04-0.05) | 0.05 | 0.05 | 70 | 5/5 | 9.2-9.7 |

| repository | scenario | reference s | orion cold s | orion warm s | orion rerun s | ref/orion cold | ref/orion warm | ref/orion rerun |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| cockroachdb-cockroach | regenerate | 1.62 | 7.34 | 6.73 |  | 0.22x | 0.24x |  |
| cockroachdb-cockroach | noop | 1.52 | 8.39 | 6.27 | 4.70 | 0.18x | 0.24x | 0.32x |
| vitruviansoftware-vitruvian-core | regenerate | 0.24 | 0.74 | 0.66 |  | 0.32x | 0.36x |  |
| vitruviansoftware-vitruvian-core | noop | 0.23 | 0.71 | 0.56 | 0.51 | 0.32x | 0.41x | 0.45x |
| michelangelo-ai-michelangelo | regenerate | 0.19 | 0.33 | 0.29 |  | 0.57x | 0.65x |  |
| michelangelo-ai-michelangelo | noop | 0.19 | 0.36 | 0.33 | 0.28 | 0.53x | 0.57x | 0.67x |
| pflow-xyz-go-pflow | regenerate | 0.11 | 0.17 | 0.14 |  | 0.66x | 0.81x |  |
| pflow-xyz-go-pflow | noop | 0.11 | 0.19 | 0.15 | 0.12 | 0.61x | 0.74x | 0.94x |
| bazel-contrib-publish-to-bcr | regenerate | 0.03 | 0.10 | 0.05 |  | 0.27x | 0.50x |  |
| bazel-contrib-publish-to-bcr | noop | 0.03 | 0.10 | 0.05 | 0.04 | 0.26x | 0.49x | 0.58x |

**Orion is slower than the references on every repository measured**: from 0.18x
of the reference's speed (cockroach, cold) to 0.94x (pflow, no-op rerun). It
spends 2.5 to 54 times the reference's user CPU time, and on cockroach 5.2-5.6 GB
of peak RSS against the reference's 160-190 MB.

## Where Orion spends its time on cockroach

One run per state with `ORION_TIMINGS=1` (`tier2 bench --timings`), load 6-9,
after the walk fix. Stages are wall time on the driver's thread; callbacks and
`ctx.data` conversion are CPU time summed over worker threads (16), and include
each other: conversion happens inside callbacks.

| stage (ms) | regenerate cold | regenerate warm | noop cold | noop warm | noop rerun |
| --- | --- | --- | --- | --- | --- |
| load extensions | 60 | 61 | 59 | 60 | 59 |
| setup | 58 | 61 | 59 | 61 | 60 |
| walk | 373 | 370 | 649 | 635 | 553 |
| configure (x2) | 1129 | 1149 | 1294 | 1216 | 1208 |
| extract (incl. cache save) | 1157 | 385 | 1137 | 434 | 51 |
| generate | 846 | 846 | 856 | 926 | 863 |
| merge | 4 | 4 | 6 | 6 | 6 |
| index (x2) | 477 | 446 | 463 | 468 | 448 |
| resolve | 513 | 505 | 524 | 516 | 513 |
| emit | 234 | 225 | 145 | 158 | 131 |
| wall, whole process (s) | 5.04 | 4.29 | 5.43 | 4.73 | 4.16 |
| user CPU (s) | 57.3 | 43.1 | 57.8 | 43.7 | 43.6 |
| peak RSS (MB) | 5486 | 5284 | 5397 | 5562 | 5497 |

| CPU (ms, regenerate warm) | |
| --- | --- |
| `go` configure, x2804 | 8472 |
| `go` generate, x2804 | 4040 |
| `go` resolve, x2522 | 3465 |
| `go` imports, x2537 | 2991 |
| `go` fix, x1571 | 1988 |
| `py`, `cc`, `proto`, `visibility` configure (disabled languages included) | 658 |
| every other callback | 54 |
| converting `go`'s `ctx.data`, x15042 | 19690 |
| converting every other language's `ctx.data` | 48 |

Extraction: 9554 misses cold, 9557 hits warm, 9375 stat hits on the rerun.

### Hotspots

1. **Converting the Go language's `ctx.data`: 19.7 s of 43 s user CPU warm (46%),
   about 90% of all callback time.** Every callback's ctx (configure, fix,
   generate, imports, resolve) and every finder in `ctx.find` gets the
   language's `ctx.data` as a fresh Starlark dict, built from a deep Rust copy
   (`alloc_dict`/`alloc_value`), and `configure` converts it back
   (`dict_entries`). Go's data carries the repository tables `_add_repos`
   derives once at the root (`known_roots`, `known_mods`, `repo_nc`,
   `repo_importpaths`, `submodules`, `go_mod_requires`; cockroach's `DEPS.bzl`
   declares 1167 `go_repository` rules), so each of the 15042 conversions costs
   about 1.3 ms. Every directory also keeps its own deep copy, which is the
   likely source of the memory. Experiment (not committed, output not
   identical): with those six tables emptied after `_add_repos`, cockroach
   regenerate took 3.26 s cold and 4.05 s warm at load 14-15, 22.0 s and 5.9 s
   user, 963 and 924 MB peak RSS, and `go.ctx.data` fell to 70 ms. Not fixed
   here: the fix is a design change to how `ctx.data` crosses into callbacks,
   such as sharing unchanged values between directories and handing callbacks
   frozen values instead of copies, or a run-wide place for root-derived tables.
   The same conversion is 800 ms of vitruvian-core's 2.3 s warm user CPU.
2. **Fixed costs per run, about 0.3 s before any directory**: the CLI's own
   0.20 s, loading the extensions (60 ms) and setup (60 ms). This is most of the
   gap on small repositories, where the references finish in 0.03-0.11 s.
3. **The walk is serial**: 370-650 ms on cockroach, one thread listing
   directories and parsing BUILD files. After the fix below, reads, parsing and
   allocation spread across it with no single hotspot; parallel listing and
   parsing is the next step.
4. **Cold extraction**: 1.15 s wall for 9554 extractions of Go and proto files; warm it is
   0.38-0.43 s (each file read and hashed), on a rerun 51 ms.
5. **Configure of disabled languages**: Orion configures `py` and `cc`, which
   the harness loads disabled as the reference binary has them, in every
   directory: 0.39-0.46 s CPU on cockroach.

### Fixed: exclude matching in the walk

A sampled profile (`sample`, 1 ms) of the cold run put 499 of the walk's 782
samples in `glob::matches_any`: every file and directory was matched against
every inherited `exclude` (cockroach's BUILD files hold 62, 46 of them plain
paths), each match
validating the pattern, splitting the path and expanding braces into new
vectors. `matches_any` now compares a pattern without metacharacters as a
string, splits the path once, and expands braces only when there are some.
Tier 1 (ratchet ok, 484 of 598) and all 822 tier-2 cases pass.

Cockroach regenerate, Orion only, the two builds interleaved, 5 runs each,
load 17-24:

| | cold wall s, median (min-max) | warm wall s, median (min-max) | cold user s | warm user s |
| --- | --- | --- | --- | --- |
| before | 6.58 (6.04-6.99) | 5.51 (5.25-5.89) | 57.8 | 43.1 |
| after | 5.46 (5.35-5.74) | 4.89 (4.71-5.40) | 56.8 | 42.2 |

The walk stage alone, on one tree, alternating builds, load 60-100: 1231-1823
ms before, 608-1352 ms after.

## Reproducing

```sh
orion/parity/perf/bench.sh                     # every repository above, 5 runs
orion/parity/perf/bench.sh --runs 1 pflow-xyz-go-pflow
cargo build --release -p orion-parity
target/release/orion-parity tier2 bench --repo cockroachdb-cockroach --runs 1 \
  --tool orion --timings --out /tmp/ck.jsonl  # with the stage report
python3 -I orion/parity/perf/summarize.py /tmp/ck.jsonl
ORION_TIMINGS=1 aspect configure               # the report from the CLI
```

The reference binaries come from `orion/parity/reference/build.sh` (or
`ORION_REFERENCE_MANIFEST`); the repositories from `tier2 fetch`, which
`bench.sh` runs.
