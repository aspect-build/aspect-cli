# Development

## With direnv

We use https://direnv.net with the `.envrc` file to setup tooling on the $PATH.
This includes the most recent release of the `aspect` command.

## Crates

- `aspect-cli` the main Aspect CLI binary that serves as an entrypoint for all tasks (which is managed by the launcher)
- `aspect-launcher` fetches and hands off control the version of the Aspect CLI binary configured in a repository (what is actually installed as `aspect` on the PATH)
- `axl-runtime` AXL engine for extending the CLI

## Built-in tasks (AXL)

The `build` / `test` / `lint` / `format` / `gazelle` / `delivery` tasks
that ship with `aspect-cli` live as AXL sources under
[`crates/aspect-cli/src/builtins/aspect/`](crates/aspect-cli/src/builtins/aspect/).
Two docs live alongside the sources:

- [**`crates/aspect-cli/src/builtins/aspect/README.md`**](crates/aspect-cli/src/builtins/aspect/README.md)
  — user-facing reference: per-task flag surface, what each task
  produces on status surfaces, cross-cutting features
  (`Workflows` / `GithubStatusChecks` / `GithubStatusComments` /
  `GithubLintComments` / `BuildkiteAnnotations` / `ArtifactUpload` /
  `Telemetry`), and the per-kind result libraries.
- [**`crates/aspect-cli/src/builtins/aspect/DEVELOPMENT.md`**](crates/aspect-cli/src/builtins/aspect/DEVELOPMENT.md)
  — contributor guide: per-task lifecycle, trait surface, BES streaming
  and the broadcaster race, results-dict shape, status-surface
  rendering, and how to add a new task or task kind.

## Syntax highlight .axl files as Starlark

### Visual Studio Code

Under Settings -> Files -> Associations add `.axl` and `.aspect` to `starlark` associations.

## Build and run the CLI locally

```
bazel build //:cli
bazel-bin/crates/aspect-cli/aspect-cli <command>
```

## Update docs

Generate API reference markdown into `docs/lib/`:

```
bazel run //:docgen -- --output docs
```

Or via cargo from the repo root:

```
cargo run -p axl-docgen -- --output docs
```

Flags: `--output <DIR>` (default `docs`), `--base-path <PREFIX>` (default `lib`).

## Managing Dependencies

Just add dependency to your Cargo.toml.

```
cargo add my_dependency
```

If you are adding a crate which is used in multiple `Cargo.toml` files strongly consider making the create a workspace dependency. 

```
cargo add --workspace-root YOUR_CRATE
```

## Releasing

Run the "Tag a Release" workflow from `main`:
https://github.com/aspect-build/aspect-cli/actions/workflows/tag.yaml

It is the only way to publish a release: pushing a `v<version>` tag by hand
publishes nothing. Releases are signed with a key in the `release`
environment, which admits only `main`, and a tag can name any commit.

The tag is pushed before the release is built. If the run fails, "Re-run failed
jobs" reuses the tag for a week, while the build's artifacts are kept. After
that, or if the binaries report a version that does not match the tag (without
its `v`; a new weekly tag landed on the same commit), delete the tag and run the
workflow again.

### Pre-releases

Every push to `main` (and a manual run of the "Pre-release Build" workflow for a
branch) replaces the rolling `prerelease/<branch>` release. Its binaries report
the version with `-pre`, as every pre-release's do. For a build that
stays put for longer testing, run the same "Tag a Release" workflow with
**Cut a pre-release** checked. It tags `v<version>-pre` (for example
`v2026.38.30-pre`) and publishes a GitHub pre-release, which is never marked
latest, so `install.aspect.build`, Homebrew, and unpinned launchers ignore it.
Its binaries report, and are signed under, the version with `-pre` (the first
line of `aspect version` is `2026.38.30-pre`).
Testers opt in by pinning it in `.aspect/version.axl`:

```python
version("2026.38.30-pre")
```
