# Version Pinning

The `.aspect/version.axl` file pins the Aspect CLI version and configures how the launcher downloads it. Place this file in your repository root alongside `MODULE.aspect` or `MODULE.bazel`.

## Basic Usage

Pin a specific version:

```python
version("2026.38.30")
```

The launcher downloads this version from the default sources: the GitHub
release, falling back to Aspect's CDN mirror of the same release assets if
GitHub is unreachable or rate-limiting. No configuration is needed to get the
fallback.

If no `.aspect/version.axl` file exists, the launcher downloads the same version as itself.

## Debug Builds

Set `debug = True` to fetch the `-debug-` build variant published alongside each
release. It is unstripped and built with debug assertions, so a crash report
resolves to function and `file:line`, at the cost of size and speed. Use it when
reproducing a crash for a bug report.

```python
version(
    "2026.38.30",
    debug = True,
)
```

This applies to the default sources and to any `github()` source that does not
name an explicit `artifact`. If a pinned release predates the debug variant, the
launcher warns and falls back to the primary binary rather than failing.

The `ASPECT_DEBUG_CLI` environment variable requests the same thing without
editing a checked-in file. (It is distinct from `ASPECT_DEBUG`, which only turns
on verbose launcher logging and never changes which binary is fetched.)

## Custom Sources

Override where the launcher looks for the CLI binary by providing a `sources` list. Sources are tried in order; the first one that succeeds wins.

```python
version(
    "2026.38.30",
    sources = [
        local("target/debug/aspect-cli"),
        local("bazel-bin/crates/aspect-cli/aspect-cli"),
        github(
            org = "aspect-build",
            repo = "aspect-cli",
        ),
    ],
)
```

### `local(path)`

Look for a binary at a path relative to the repository root. Useful for local development.

```python
local("target/debug/aspect-cli")
```

The file is copied into the launcher cache on each invocation so that build system clean operations don't break a running CLI.

### `github(org, repo, tag?, artifact?)`

Download from a GitHub release.

```python
github(
    org = "aspect-build",
    repo = "aspect-cli",
)
```

When `tag` and `artifact` are omitted, the launcher derives defaults:
- `tag` defaults to `v{version}` (e.g. `v2026.38.30`)
- `artifact` defaults to `{repo}-{target}` (e.g. `aspect-cli-aarch64-apple-darwin`)

You can override either with explicit values:

```python
github(
    org = "aspect-build",
    repo = "aspect-cli",
    tag = "v{version}",
    artifact = "aspect-cli-{os}_{arch}",
)
```

### `http(url, headers?)`

Download from an arbitrary URL.

```python
http(
    url = "https://cdn.example.com/aspect-cli/{version}/aspect-cli-{os}-{arch}",
)
```

Pass headers for an endpoint that needs them, such as an authenticated mirror:

```python
http(
    url = "https://internal.example.com/aspect-cli/{version}/{artifact}",
    headers = {
        "Authorization": "Bearer {env.ASPECT_CLI_TOKEN}",
    },
)
```

`headers` is optional and sent on the download request. A header value may reference an environment variable as `{env.NAME}`, which the launcher expands when it tries the source; `{env.NAME}` is expanded only in header values, never in `url`, and other braces in a value are kept as written. If the variable is unset or empty, that source fails with an error naming the variable and the header, and the launcher moves on to the next source, as it does when a download fails. A CLI already in the launcher cache is used without a request, so the variable is needed only for the download. Headers go only to the origin (scheme, host and port) of `url`: a redirect to another origin, such as a signed storage URL, is followed without them, and a source with headers refuses a redirect from https to http. The launcher never prints header values.

Don't commit a token to `version.axl` as a literal header value: reference an environment variable with `{env.NAME}` and set it in CI or your shell.

## Template Variables

String values in `tag`, `artifact`, and `url` support `{variable}` placeholders that the launcher replaces at runtime:

| Variable | Example Value | Description |
|---|---|---|
| `{version}` | `2026.38.30` | The version from the `version()` call |
| `{os}` | `darwin`, `linux` | Operating system kernel name |
| `{arch}` | `x86_64`, `aarch64` | CPU instruction set architecture |
| `{target}` | `aarch64-apple-darwin` | Full platform target triple |
| `{artifact}` | `aspect-cli-aarch64-apple-darwin` | Release asset name; `url` only. Carries the `-debug-` infix when a debug build is requested, so a mirror URL tracks `debug` automatically |

An `http()` source listed after the default `github(org = "aspect-build", repo =
"aspect-cli")` mirrors whatever that source resolved, so an unpinned config keeps
the version it resolved from the releases API instead of falling back to the
launcher's own. A `github()` source for any other repository does not feed a
mirror, since the Aspect CDN carries only `aspect-build/aspect-cli` releases.

These are the only supported placeholders. The file is not evaluated as Starlark; it is parsed as Starlark syntax but only string literals and function call structure are extracted.
