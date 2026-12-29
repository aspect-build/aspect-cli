# Orion reference toolchain

This standalone Bazel module builds the reference BUILD file generators that the
parity harness settles expected outputs with. These are the only reference builds:
repos in the corpus never build their own generator. The root `.bazelignore` excludes
this directory, so the CLI's own build never sees it.

| Binary | What it is | Languages |
| --- | --- | --- |
| `gazelle` | `gazelle_binary(version = 2)` from Gazelle 2.0.0-beta.3, built from source | Go, proto, visibility (Gazelle); `bzl_library` (bazel-skylib plugin 1.9.2); Python (rules_python plugin 2.6.0-rc1, a release candidate); C/C++ (gazelle_cc 0.6.0) |
| `aspect_gazelle` | the aspect-gazelle `prebuilt-v0.0.30` release binary, pinned by sha256 | JS/TS, Kotlin, orion |

[`versions.json`](versions.json) is the pinned-versions table: version, source, commit
and archive integrity of every component, the languages each covers, and the
buildtools commit each binary links. The `build.Format` oracle pins to those buildtools
commits.

Notes on the pins:

- The skylib, rules_python and gazelle_cc plugins are Gazelle v1 extensions;
  `gazelle_binary` wraps them with `v2/compat`. In v2, `gazelle_binary` replaces
  `language/bazel/visibility` with `language/defaults`, which owns `default_visibility`.
- Go MVS in the `go_deps` extension picks one buildtools version for the whole
  `gazelle` binary, the highest any component's `go.mod` requires.
- aspect-gazelle runs on the Gazelle v1 core (`bazel-gazelle` v0.54.0) and links a
  newer buildtools than the `gazelle` binary.
- The prebuilt selects languages from `ENABLE_LANGUAGES`, a comma-separated list such
  as `js,kotlin`, and always needs `-bzlmod` when run outside its Bazel wrapper.

## Running

Needs `bazel` on `PATH` as bazelisk (it reads `.bazelversion`), `python3`, `shasum`
and a host C toolchain for cgo.

```sh
./build.sh   # prints {"key", "platform", "dir", "binaries": {"gazelle", "aspect_gazelle"}}
./smoke.sh   # runs each binary on smoke/ and checks the BUILD files it writes
```

`build.sh` copies the binaries to
`${XDG_CACHE_HOME:-$HOME/.cache}/aspect/orion-reference/<sha256 of versions.json>/<platform>/`.
With that directory filled it prints the manifest and returns without starting Bazel.
A cold run builds with `-c opt`, ignores the system and home Bazel rc files, checks the
resolved build against `versions.json`, and shuts its Bazel server down.

Run a binary the way the harness does, directly on a tree with a `MODULE.bazel`:

```sh
"$gazelle" update -repo_root="$repo" -go_prefix=example.com/repo
ENABLE_LANGUAGES=js,kotlin "$aspect_gazelle" update -bzlmod -mode=fix -repo_root="$repo"
```

## Re-pinning

Re-pinning changes the expected output of every tier-2 and tier-3 case, so it is a
deliberate step, never a drive-by upgrade.

1. Update `MODULE.bazel` (and `BUILD.bazel` when a language target moves).
2. Update `versions.json` to match: versions, tags, commits, archive integrity from
   the BCR `source.json`, and each component's `go.mod` buildtools requirement. For
   aspect-gazelle, copy the per-platform sha256s from the release's `integrity.bzl`.
3. Run `./build.sh`. It fails, naming each mismatch, if the resolved build disagrees
   with `versions.json`. Fix the table, not the check.
4. Run `./smoke.sh`.
5. If either binary's buildtools commit moved, sync the formatter to it with
   `crates/starlark-cst/tools/sync.py`, which pins the `build.Format` oracle in
   `buildfmt/` to it and generates its formatting profile.
6. If Gazelle or its Go SDK moved, run `./go_std_packages.sh` to rewrite the Go
   extension's standard library list from the one the new build generates.
7. Re-settle the expected output of every tier-2 and tier-3 case against the new
   binaries, and review the resulting baseline changes.
