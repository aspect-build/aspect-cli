# Aspect CLI

[![Latest release](https://img.shields.io/github/v/release/aspect-build/aspect-cli)](https://github.com/aspect-build/aspect-cli/releases/latest)
[![License](https://img.shields.io/github/license/aspect-build/aspect-cli)](LICENSE)
[![Slack](https://img.shields.io/badge/slack-aspect.build-4A154B?logo=slack)](https://slack.aspect.build/)

`aspect` is a free, open-source CLI for Bazel. Run `aspect build` or `aspect test` where you'd run `bazel`: you get output you can read, every failure summarized at the end, and the same command on your laptop and on CI. It also ships the CI checks Bazel repositories otherwise script by hand, and you add commands of your own in Starlark.

Every build ends with a summary of what failed, with each target's error and its log:

![aspect test ending with a summary of a failed build and a failed test](docs/images/readme-failure-summary.png)

Add `--tui` for the terminal UI: running actions, the slowest ones, results, and every failed test with its log one keystroke away.

![The Aspect CLI terminal UI after a test run with one failed test](docs/images/readme-tui.png)

## Try it

```shell
curl -fsSL https://install.aspect.build | bash   # or: brew install aspect-build/aspect/aspect
cd your-bazel-repo
aspect test //...
```

macOS and Linux. No Aspect account needed. `aspect` runs the `bazel` on your `PATH` (usually Bazelisk, which reads your `.bazelversion`), and plain `bazel` is unchanged.

The script installs the `aspect` launcher to `/usr/local/bin` (it asks for `sudo`). The launcher fetches the CLI version your repository pins, or the latest release, the first time you run it. Then:

```shell
aspect build //...          # build, with the failure summary at the end
aspect test //... --tui     # the same run in the terminal UI
aspect help                 # every command, including the ones your repository adds
```

To pin the version for your team, add `.aspect/version.axl` next to `MODULE.bazel`:

```starlark
version("2026.50.66")
```

The [quickstart](https://aspect.build/docs/quickstart) goes from install to a command of your own. The full docs are at [aspect.build/docs/cli](https://aspect.build/docs/cli/overview).

## What you get

- **Builds you can read.** Bazel's console with paths shortened, repeated warnings collapsed and a failure summary at the end. File paths open in your editor, and Bazel's raw log is always kept. [Bazel console](https://aspect.build/go/cli-console)
- **A terminal UI, and every past run.** `--tui` shows a build as it runs. `aspect history` lists past runs, prints any run's failures and logs, and reopens it in the terminal UI. [Terminal UI](https://aspect.build/go/cli-tui)
- **Results on your pull request.** On CI, each `aspect <task>` adds a Buildkite annotation, a GitHub check run or a GitLab commit status, and one pull request comment sums up the whole pipeline. It retries transient Bazel failures and uploads logs to your CI's artifact storage. [Status surfaces](https://aspect.build/docs/cli/guides/status-surfaces)
- **The CI checks you'd otherwise script.** `aspect lint`, by default, fails only on errors in the code a change touched. `aspect format` and `aspect gazelle` fix files locally and fail CI when they drift. `aspect delivery` deploys only the targets whose outputs changed since their last delivery. [Commands](https://aspect.build/docs/cli/tasks)
- **Watch mode, in place of ibazel.** `--watch` on `build`, `test`, `run` and `gazelle` reruns as you edit, with the failure summary on every run. `aspect run --watch` speaks ibazel's protocol, so rules written for ibazel work unchanged, and the faster Incremental Build Protocol that rules_js uses. [Watch mode](https://aspect.build/docs/cli/tasks/build_test#watch-mode)
- **Your own commands in Starlark.** Drop a `.axl` file in `.aspect/` and `aspect <name>` is a command, with typed flags and `--help`. Tasks run Bazel, read its build events, run processes and hook into the built-in commands. [Write a task](https://aspect.build/docs/cli/guides/basic)
- **Built for coding agents too.** `aspect describe` prints every command and flag as JSON, `aspect worktree` gives each agent its own checkout with a warm Bazel output base, and on Aspect Workflows `aspect mcp` serves build results over MCP. [Scripts and agents](https://aspect.build/docs/cli/guides/agents)

## Commands

Most commands work in any Bazel workspace with no setup. `lint`, `format`, `gazelle` and `delivery` need something in your repository (linters, a formatter, Gazelle, the targets you deliver), and each one's page shows how to wire it up.

| Command | What it does |
|---|---|
| [`aspect build`, `aspect test`](https://aspect.build/docs/cli/tasks/build_test) | Build and test, with retries, the failure summary, coverage and `--watch` |
| [`aspect run`](https://aspect.build/docs/cli/tasks/run) | Build and run one binary or several side by side, or a runset from `config.axl` that starts services in order once each is ready, with `--watch` |
| [`aspect lint`](https://aspect.build/docs/cli/tasks/lint) | Run [rules_lint](https://registry.bazel.build/modules/aspect_rules_lint) linters and by default fail only on errors in changed code |
| [`aspect format`](https://aspect.build/docs/cli/tasks/format) | Run your formatter on the files you changed |
| [`aspect gazelle`](https://aspect.build/docs/cli/tasks/gazelle) | Generate and update BUILD files |
| [`aspect delivery`](https://aspect.build/docs/cli/tasks/delivery) | Deliver the targets whose outputs changed since their last delivery |
| [`aspect cache diff`](https://aspect.build/docs/cli/tasks/cache_diff) | Find the tests a change can affect, from the remote cache |
| [`aspect history`](https://aspect.build/docs/cli/tasks/history) | List and reopen past runs |
| [`aspect worktree`](https://aspect.build/docs/cli/worktrees) | Hand out checkouts that keep a warm Bazel output base |
| [`aspect gc`](https://aspect.build/docs/cli/tasks/gc) | Reclaim the disk idle Bazel output bases use |
| [`aspect init`](https://aspect.build/docs/cli/tasks/init) | Start a new Bazel repository from a template |
| [`aspect setup tools-bazel-wrapper`](https://aspect.build/docs/cli/tasks/setup_tools_bazel_wrapper) | Let your team keep typing `bazel` and get `aspect` |

`aspect help` lists every command. The [Commands](https://aspect.build/docs/cli/tasks) page has the rest.

## Configure and extend in AXL

AXL is a typed Starlark dialect, run by the [Starlark interpreter](https://github.com/meta/starlark-rust) the Buck2 team built. `.aspect/config.axl` sets how the built-in commands behave for your repository:

```starlark
load("@aspect//helpers.axl", "ci_var_marks_ci")
load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    # Every built-in Bazel command on CI also passes --config=ci
    # (define build:ci in your .bazelrc).
    if ci_var_marks_ci(ctx.std.env):
        ctx.traits[BazelTrait].extra_flags.append("--config=ci")

    # The linters `aspect lint` runs, the same locally and on CI.
    ctx.tasks["lint"].args.aspects = [
        "//tools/lint:linters.bzl%eslint",
        "//tools/lint:linters.bzl%ruff",
        "//tools/lint:linters.bzl%shellcheck",
    ]

    # What `aspect delivery` delivers.
    ctx.tasks["delivery"].args.query = 'kind("oci_push rule", //...)'
```

A `.axl` file in `.aspect/` adds a command:

```starlark
# .aspect/codegen.axl
def _impl(ctx: TaskContext) -> int:
    return ctx.bazel.build(*ctx.args.targets).wait().code

codegen = task(
    summary = "Run the code generators.",
    implementation = _impl,
    args = {
        "targets": args.positional(default = ["//gen/..."]),
    },
)
```

```shell
aspect codegen //gen/services/...
```

[Write a task](https://aspect.build/docs/cli/guides/basic) walks through tasks, and the [AXL overview](https://aspect.build/docs/cli/axl) shows everything else you can change. [`aspect-build/bazel-examples`](https://github.com/aspect-build/bazel-examples/blob/main/.aspect/config.axl) has a complete `config.axl` that runs on CI.

## On CI

Run the same `aspect <task>` your developers run. [Run tasks on CI](https://aspect.build/docs/cli/tasks-ci) has complete pipelines for GitHub Actions, Buildkite, GitLab CI and CircleCI, each with a setup step that installs the launcher: the [`setup-aspect`](https://github.com/aspect-build/setup-aspect) action, the Buildkite plugin, the GitLab component or the CircleCI orb.

Each task reports back to the pull request. One comment sums up the whole pipeline and updates as tasks finish, with links to each task's check run, CI job and build results:

![A pull request comment from Aspect listing five tasks: four complete and clean, and the test task still running](docs/images/readme-pr-comment.png)

Buildkite annotations need nothing extra. GitHub check runs, GitLab commit statuses and the pull request comment need the Aspect GitHub or GitLab App and an Aspect API token, or a GitHub or GitLab token of your own. The Aspect API token also connects the Aspect remote cache and stores delivery state. [`aspect-build/bazel-examples`](https://github.com/aspect-build/bazel-examples) runs the GitHub Actions pipeline on every commit; see its [runs](https://github.com/aspect-build/bazel-examples/actions?query=branch%3Amain).

The CLI works on its own with any Bazel repository and any CI. [Aspect Workflows](https://aspect.build/docs/aspect-workflows) adds managed Bazel CI runners, in your AWS or GCP account or hosted by Aspect, with a remote cache, remote build execution and a web UI for every build.

## Upgrading from the Go CLI

> [!NOTE]
> This is a Rust rewrite of the Aspect CLI. The Go version, 2025.41 and earlier, is in maintenance mode at [aspect-build/aspect-cli-legacy](https://github.com/aspect-build/aspect-cli-legacy).

- The Go CLI replaced the `bazel` command, through Homebrew or `.bazeliskrc`. This one runs alongside `bazel`; [`aspect setup tools-bazel-wrapper`](https://aspect.build/docs/cli/tasks/setup_tools_bazel_wrapper) routes `bazel` through it if you want that.
- Plugins were gRPC servers. Extensions are now AXL.
- The prebuilt Gazelle binary and its extensions, once the `configure` command, are in [aspect-build/aspect-gazelle](https://github.com/aspect-build/aspect-gazelle), and `aspect gazelle` runs them.

## Community and support

- Docs: [aspect.build/docs/cli](https://aspect.build/docs/cli/overview)
- Slack: [slack.aspect.build](https://slack.aspect.build/)
- Bugs and feature requests: [GitHub issues](https://github.com/aspect-build/aspect-cli/issues)
- Contributing: building and testing the CLI is in [DEVELOPMENT.md](DEVELOPMENT.md)

## License

[Apache License 2.0](./LICENSE)
