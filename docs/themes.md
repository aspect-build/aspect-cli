# Colour themes

Every colour the Aspect CLI draws is a **role**: `error`, `muted`,
`label.warning`, `bazel.progress`, and so on. A **theme** says what each role
looks like. The CLI's own lines (`ERROR:`, tips, the phase header, help, the
console's recap and links) use the roles, and so do Bazel's own labels as the
console passes them through.

The model, the built-in themes and the resolver live in `crates/aspect-theme`.
The process's theme is resolved once, in `crates/axl-runtime/src/theme.rs`.

## Built-in themes

Each theme is a family with a dark and a light variant. Two themes are single
files that suit any background.

| Family | Variants | For |
|---|---|---|
| `aspect` (the default) | `aspect-dark`, `aspect-light` | everyone |
| `high-contrast` | `high-contrast-dark`, `high-contrast-light` | low vision, bright rooms, projectors: text at 7:1 or better |
| `colorblind` | `colorblind-dark`, `colorblind-light` | protanopia and deuteranopia: Okabe-Ito hues, no red-green pair |
| `ansi` | `ansi` | the terminal's own 16 colours everywhere |
| `mono` | `mono` | bold, underline and reverse only. The full-screen console uses it under `NO_COLOR` |
| `christmas` | `christmas-dark`, `christmas-light` | the festive season: star gold, holly, tangerine and cranberry, with festive icons and verdict marks on every layout but `agent`'s, pine phase markers, the verdict's verb in holly or cranberry, the tree card as the banner, and in the full-screen console a tree [logo](#logo), a holly top bar, a pine prompt box and pane borders, gold keys and a ❄ on each day's divider, and not in a run a coding agent starts (see [Icons and marks](#icons-and-marks)) |

The files are in `crates/aspect-theme/themes/`.

## Picking one, and changing it

Four places set the theme, from the user's own to the team's:

1. **`~/.aspect/config.json`**, the user's, under `"settings"`:

   ```json
   {
     "settings": {
       "theme": {
         "name": "colorblind",
         "appearance": "auto",
         "bazel_colors": "theme",
         "show_icons": false,
         "show_logo": false,
         "color_depth": "auto",
         "roles": {
           "error": "#FF5555",
           "tip.important": { "rgb": "#C084FC", "256": 177, "16": "magenta" },
           "light": { "error": 160 }
         }
       },
       "themes": {
         "mine-dark": { "extends": "aspect-dark", "roles": { "accent": "#FF8A3D" } },
         "mine-light": { "extends": "aspect-light", "roles": { "accent": "#B4520A" } }
       }
     }
   }
   ```

   `"theme": "colorblind"` is shorthand for `{"name": "colorblind"}`.
   `aspect settings set theme colorblind` (`theme.name`, and
   `theme.appearance`, `theme.bazel_colors`, `theme.show_icons`,
   `theme.show_logo`, `theme.color_depth`) writes one
   there, checking the value first: a name alone as the string, another
   field making it an object. `aspect settings unset theme` removes the
   whole theme, `unset theme.<field>` one field. `aspect settings show` says
   where each comes from. Only `"settings"` is read.

2. **The repository's `.aspect/config.json`**, for everyone working in it:
   the same keys, the same way. `aspect settings set --repo theme
   colorblind` (and `--repo` with any other key above) writes it, to
   commit; edit `theme.roles` and `themes` in the file. Each person's own
   `~/.aspect/config.json` wins over it, key by key.
3. **`~/.aspect/config.axl`**, also the user's, through `ctx.theme`.
4. **The repository's `.aspect/config.axl`**, for everyone working in it:

   ```python
   def config(ctx: ConfigContext):
       ctx.theme.select(name = "colorblind", appearance = "auto", bazel_colors = "theme", show_icons = False, show_logo = True)
       ctx.theme.roles({"accent": "#FF8A3D"})
       ctx.theme.roles({"error": 160}, appearance = "light")
       ctx.theme.define("team-dark", {"extends": "aspect-dark", "roles": {"accent": 208}})
       ctx.theme.define("team-light", {"extends": "aspect-light", "roles": {"accent": 166}})
   ```

| Setting | `config.json` | `config.axl` | Values | Default |
|---|---|---|---|---|
| The theme | `theme` as a name, or `theme.name` | `ctx.theme.select(name = …)` | a family (`aspect`, `high-contrast`, `colorblind`, `ansi`, `mono`, `christmas`, or one of your own), or a variant (`aspect-light`) | `aspect`, or `christmas` on [Christmas Day](#christmas-day) |
| Which variant of a family | `theme.appearance` | `select(appearance = …)` | `auto`, `light`, `dark` | `auto` |
| Bazel's own colours | `theme.bazel_colors` | `select(bazel_colors = …)` | `theme`: Bazel's labels, status line and test results take the theme's `bazel.*` roles. `bazel`: Bazel's colours pass through untouched | the theme's, else `theme` |
| The theme's icons | `theme.show_icons` | `select(show_icons = …)` | `true`: the console shows the theme's [icons](#icons-and-marks) under every layout but `agent`. `false`: under `emoji` alone. A run a coding agent starts shows none whatever this says | the theme's, else `false` |
| The logo card as the banner | `theme.show_logo` | `select(show_logo = …)` | `true`: the console's banner is the theme's [logo card](#logo), under `full` and `emoji`. `false`: the one-line banner. A run a coding agent starts prints the line whatever this says | the theme's, else `false` |
| Role overrides | `theme.roles` | `ctx.theme.roles({...})` | role names to role values; under `dark` or `light` (`appearance =` in AXL), only for that appearance | |
| Themes of your own | `themes` | `ctx.theme.define(name, {...})` | a theme by name; name two `<family>-dark` and `<family>-light` to make a family | |
| Colour depth | `theme.color_depth` | | `auto`, `24`, `256`, `16`, or `0` for none | `auto`: 24-bit when `COLORTERM` is `truecolor` or `24bit`, 16 for a `TERM` that only does 16, else 256 |

In `config.json`, `theme` may also be a theme written in place: an object with
`extends` (or `family`), as a theme file is written; the `aspect settings`
writers leave one alone, so edit it in the file. A `theme` object with no
`name` (only `roles`, say) overrides the default family.

### Precedence

Whether a stream is coloured at all comes first:

1. A stream that isn't colour-capable (not a terminal or a CI log that renders
   ANSI, `TERM=dumb`, `CLICOLOR=0`) gets plain text.
2. `NO_COLOR` set and not empty: plain text, no SGR at all.

Then, personal before team, the first that says wins:

3. `ASPECT_THEME`, a family or a variant, for this run.
4. The user's `~/.aspect/config.json`.
5. The repository's `.aspect/config.json`.
6. The user's `~/.aspect/config.axl`.
7. The repository's `.aspect/config.axl`.
8. The built-in default, the `aspect` family (`christmas` on
   [Christmas Day](#christmas-day)).

That holds for the theme, `appearance`, `bazel_colors`, `show_icons` and
`show_logo` each. `color_depth` is the first number in the two
`config.json` files, an `auto` in either deciding nothing, else what the
terminal says. **Role overrides stack**: every source's apply to whichever
theme is selected, the repository's first and the user's on top, so a user
who picks another theme still gets the team's overrides of roles they leave
alone. Within a source, the overrides for the theme's own appearance (`dark`
or `light`) come after those for every appearance.

**Theme names are one namespace**, searched in order: the user's
`config.json`'s `themes`, `~/.aspect/themes/<name>.json`, the repository's
`config.json`'s `themes`, the user's `config.axl`, the repository's
`config.axl`, the built-ins. A name defined in two places is the first's;
`ASPECT_DEBUG=1` logs the clash.

The repository's files come with a clone, so its themes and role overrides
are checked as the user's are, and a warning quotes a value with its
control and bidirectional characters escaped, so none reaches the terminal.

An invalid setting, role name or value is a warning naming its source (the
file, and the key or `ctx.theme` call), and that setting or role falls back to
the layer below. It never fails a run. Output that takes no colour (piped,
`NO_COLOR`) gets the same warnings, but the background it picks a family's
variant by is only what is known without asking: a CI log viewer known to be
dark, or `COLORFGBG`. A terminal known to answer at once (the `TERM_PROGRAM`
list in [Light, dark, and an unknown
background](#light-dark-and-an-unknown-background)) is also asked its
background, and on macOS the system's appearance is read, so a warning only
one of a family's variants gives can differ between the two. A `ctx.theme` call given the wrong kind
of argument (`roles` that is not a dict) fails that config as any bad call
does.

### Christmas Day

On December 25th, in the local time zone, the default family is
`christmas` when nothing names a theme: no `theme` (or `theme.name`, or a
theme written in place) in `~/.aspect/config.json` or the repository's
`.aspect/config.json`, no `ASPECT_THEME`, and no
`ctx.theme.select(name = …)` in either `config.axl`. Setting only
`appearance`, `bazel_colors`, `show_icons` or role overrides names no theme,
so they apply to `christmas` that day. Everything else resolves as on any
other day: `appearance` picks `christmas-dark` or `christmas-light`, a run a
coding agent starts drops its icons, and `NO_COLOR` still turns colour
off. It
applies on CI too, where the date is the runner's, often UTC: a CI log is
festive that day unless its run names a theme.

To opt out, name any theme, `aspect` included:

```sh
aspect settings set theme aspect
```

or `ASPECT_THEME=aspect` for one run, or `aspect settings set --repo theme
aspect` (or `ctx.theme.select(name = "aspect")` in a repository's
`.aspect/config.axl`) for everyone working in it.

### Light, dark, and an unknown background

A family's variant is the forced `appearance`, or naming a variant, when there
is one. With `appearance` `auto`, the CLI looks in this order:

1. A CI log viewer known to be dark (`GITHUB_ACTIONS`, `BUILDKITE`), or
   `COLORFGBG` (of the 16 colours, 7 and 9 to 15 are light; a 256-colour
   index is light when it is lighter than a mid grey). The background is
   known, and the theme's fixed colours apply.
2. What the terminal itself reports: the full-screen console asks it (OSC 11)
   when it takes the screen, and the theme is resolved again with the answer
   (`learn_background` in `crates/axl-runtime/src/theme.rs`). A run the TUI
   starts takes the background the TUI's terminal reported (`ASPECT_BRIDGE`'s
   `bg`). Known, as above.

   A plain run, such as `aspect test //...`, asks too, once, at the first
   theme lookup before the task runs, on a terminal known to answer at once
   (`TERM_PROGRAM` of `Apple_Terminal`, `iTerm.app`, `WezTerm`, `ghostty`,
   `kitty`, `tmux` or `vscode`, or kitty's `KITTY_WINDOW_ID` or `TERM` of
   `xterm-kitty`). It waits at most 150 ms (a terminal that ignores OSC 11
   still answers the DA1 request sent after it, so the wait ends after one
   round trip), with the terminal's modes back as they were before the run
   goes on. It does not ask when stdin, stdout or stderr is not a terminal
   (so `aspect … | less` does not ask), when stdin is not the controlling
   terminal or the run is not its foreground job, on CI (`GITHUB_ACTIONS`,
   `BUILDKITE`, `CI`, `CIRCLECI`, `GITLAB_CI`), over SSH (`SSH_CONNECTION`,
   `SSH_TTY`), in a Codespace (`CODESPACES`), under Emacs (`INSIDE_EMACS`,
   or a `TERM` of `eterm…`), under a coding agent, with `COLORFGBG` set, in
   a TUI's run, for a bare `aspect` that opens the TUI (which asks itself;
   if it then cannot open, as after a config error, the help printed
   instead is not asked; a command the TUI opens for, with `--tui` or
   `console.tui` `auto`, asks as a plain run, and the TUI reads that
   answer), while keys typed ahead are waiting, or when the terminal is not
   in its normal line mode (another run asking, or a program that changed
   it). Anything that settles the variant before the first theme lookup
   stops the question, for example: an appearance in `~/.aspect/config.json`
   or the repository's `.aspect/config.json` (`aspect settings set
   theme.appearance dark`, with `--repo` for the repository's), a `theme`
   in either naming a variant (`aspect settings set theme aspect-dark`) or
   written in place, a variant in `ASPECT_THEME` (such as `aspect-dark`), or
   `COLORFGBG`. An `appearance` a `config.axl` sets comes too late: the
   question is asked at the first theme lookup, before `config.axl` runs.

   A terminal that answers later than 150 ms may leave its reply at the
   prompt once; the CLI does not wait for it. Keys typed during the wait are
   dropped. On Linux, a partial line typed ahead while the CLI asks is then
   read as a whole line.
3. The system's light or dark preference (macOS `AppleInterfaceStyle`, read in
   process), except on a CI host or over SSH, where the system is not the
   viewer's. It picks the variant, but a terminal often differs from the
   system, so the background stays unknown.
4. Nothing: the dark variant, the background unknown.

With the background unknown, the roles in the theme's `follow_terminal` list
(status colours, `muted`, `subtle`, `tip.important`, and the full-screen
backgrounds) take the terminal's own ANSI colours at every depth, so they follow
whatever palette the terminal has. The other roles keep their fixed values. A
role that would follow the terminal into a reference cycle (its `16` style names
a role that names it back) keeps its colours for a known background, with a
warning. `ctx.std.theme.info()["follows_terminal"]` says when this is so.

The system appearance is probed only when colour is on, the theme is a family
and `appearance` is `auto`. Linux and Windows have no probe yet; there the
appearance is unknown unless `COLORFGBG` or a CI host says otherwise.

## Writing a theme

A theme is a JSON file in `~/.aspect/themes/<name>.json`, or an entry in
`config.json`'s `themes`:

```json
{
  "family": "mine",
  "appearance": "dark",
  "extends": "aspect-dark",
  "roles": {
    "accent": "#FF8A3D",
    "label.warning": { "fg": "#FFB000", "bold": true }
  }
}
```

Save it as `mine-dark.json` (and a `mine-light.json`) and `"theme": "mine"`
picks between them; `"theme": "mine-dark"` pins the dark one. A file named
`<name>.json` with no variants, like `ansi`, is used as it is.

| Key | Meaning |
|---|---|
| `extends` | The parent theme. Without it, the hidden `_base`, which defines every derived role from the core ones. A child's role replaces the parent's whole role |
| `family`, `appearance` | `appearance` is `dark`, `light` or `any` |
| `bazel_colors` | `theme` or `bazel`, as in `config.json` |
| `follow_terminal` | The roles that take ANSI colours when the background is unknown |
| `syntax_theme` | A syntect theme name for the full-screen console's code peek |
| `roles` | Role values, below |
| `icons`, `marks`, `show_icons` | The console's icons and verdict marks, and where the icons show; see [Icons and marks](#icons-and-marks) |
| `logo`, `show_logo` | Art for the full-screen console's welcome card, and whether the card is also the console's banner; see [Logo](#logo) |

`bazel_colors`, `follow_terminal`, `syntax_theme`, `show_icons`, `show_logo`
and `logo` inherit unless the child sets them; `icons` and `marks` inherit name by name.

A **role value** is a colour (the foreground), `"@role"` (that role's whole
style), `"none"`, or a style object with any of `fg`, `bg`, `bold`, `dim`,
`italic`, `underline`, `reverse` (`true`, `false`, or `"hyperlinks"` for "on
only where the terminal opens OSC 8 links"), `sgr` (raw SGR parameters, used as
they are), and `16` (a whole style used at 16 colours and when following the
terminal).

A **colour** is `"#rrggbb"` or `"#rgb"`, a 256-colour index, an ANSI name
(`"red"`, `"bright-black"`, …, the terminal's own at every depth),
`"default"`, `"@role"` (that role's colour: its fg, else its bg), or by depth:
`{"rgb": "#979ea8", "256": 247, "16": "default", "ansi": "bright-black"}`. A
missing depth comes from the next richer one, and `ansi`, the value when
following the terminal, defaults to `16`.

Nothing fails a run over a theme. A value that doesn't parse, a reference to a
role that doesn't exist, a reference cycle, or an `extends` cycle is a warning,
and the role keeps its parent's value. A misspelt role gets a "did you mean".
The order of the roles in a file or call never changes the outcome. A role whose
value names a role that isn't there (`"@nope"`, or a `fg` or `bg` colour, its
`16` style's included, that refers to none) gives way first, whole: it keeps its
parent's value, or, with none, isn't there at all, as if never set, so a
reference to it gives way too. A role that refers to one the same file broke
follows that role's kept value (`{"go.a": "@go.b", "go.b": "@nope"}` over a
`go.b` of `46` is `46` for both). A cycle is one at a colour depth: a role whose
`fg` names a role that names it back only in its `16` style makes none. Of the
roles in cycles, one gives way, the first by name of the first of these to have
one: a role with a parent value whose giving way leaves it in no cycle at any
depth; a role with no parent value; a role whose giving way leaves it in none at
the depth of a cycle it is in; a role whose parent value names none of a cycle's
roles at its depth. Once nothing fails, a role that gave way takes its own value
back if it now resolves, so none is lost that could keep its own value alone,
though the roles lost are not always the fewest that would do. A role that only
refers into the cycle follows what it settles to. Each role that loses its own
value has one warning.

A theme has at most 1000 roles, the CLI's own included; the new roles past that,
by name, are ignored with one warning. An `extends` chain goes at most 16
themes deep; a theme deeper than that extends the hidden `_base` instead, with a
warning. Both are far above any real theme, and bound the work a theme that
comes with a clone can make every run do.

## Roles

**Core**, which a theme author fills in: `text` (never painted), `muted`
(routine and secondary text), `subtle` (chrome: separators, borders), `accent`
(Aspect's voice), `info` (`@muted`), `success`, `warning`, `error`,
`link.hover`, `selection`, `hover`, `input`, `chosen` and `cursor`
(full-screen backgrounds).

**Derived**, from the core roles in `_base`:

| Role | Used for |
|---|---|
| `strong` | names (flags, tasks), list headers |
| `heading` | headings |
| `title` | report titles, help section headings |
| `highlight` | the `emoji` layout's phase label and verdict, plugin highlights |
| `progress` | the CLI's own progress bars |
| `prompt` | interactive questions |
| `marker`, `scrollbar`, `border` | the full-screen console's peek marker and current match, scrollbar thumb, and the peek's line numbers (and `pane.border`'s default) |
| `prompt.border` | the full-screen console's prompt box, and the `?` keys list drawn in the same box: `@muted` |
| `pane.border` | the boxes of the full-screen console's screens: the run view's panes (the Actions and Results panes at its top, and the pane its tabs show), History's and Workspaces' lists, the run view's `?` list, and a scrollbar's track; the top edge of the box that has the keys (the tabs' pane, History's and Workspaces' lists, a `?` list) is `accent`: `@border` |
| `hint.key` | the keys in a full-screen keys row (`Enter` of `Enter run`, `^R` of `^R search`), their words staying `muted`: `@muted` |
| `status_bar` | the full-screen console's top bar: `{reverse, bold}` in every built-in theme but christmas (a holly band with cream text), so it reads as a bar on any background |
| `active` | a toggle that is on, the current search match (reverse, without bold) |
| `chosen` | the shown tab and the chosen row of a list (History, Workspaces, Failures): a blue-grey background, the text in its own colours; reverse where no background colour can be drawn |
| `cursor` | the prompt's cursor: a grey background under the character, dimmer than reverse video; reverse where no background colour can be drawn |
| `hover`, `selection` | the tab, or the row a click opens (an input line, a History or Workspaces row), under the pointer: a background a little lighter than `input`'s, a highlight only (a link is underlined instead; where no background can be drawn the tab is underlined and the row has only the pointer's shape); the mouse selection |
| `input` | the full-screen UI's input lines (its prompt), set apart by a background a little lighter (dark themes) or darker (light themes) than the terminal's, fainter than `hover`; bold where no background colour can be drawn (16 colours, `mono`, `ansi`, the background unknown) |
| `search.current`, `search.match` | the current search match; the other matches |
| `header` | a heading drawn without a fill |
| `link` | a link the CLI makes to a web page (`https://…`), on any line, Bazel's and tools' included: the accent, underlined, so it reads as a hyperlink |
| `link.file` | a link the CLI makes to a file, which opens it in an editor: underlined only where the terminal is known to open OSC 8 links, else the text's own style |
| `link.quiet` | the `<url>` written beside a file's link on a terminal that opens no OSC 8 link (Terminal.app), and kept log paths |
| `label.debug`, `label.info`, `label.success`, `label.warning`, `label.error` | `DEBUG:`, `INFO:`, "3 delivered", `WARNING:`, `ERROR:`; `label.error` also the error recap's `── Error recap (N) ──` rule |
| `tip.label`, `tip.id`, `tip.warning`, `tip.important`, `tip.suggestion`, `tip.note` | a tip's `TIP`, `[id]` and severity word |

**The task's lines**, in the default `full` console layout, each defaulting
to a role above, so no theme has to set them:

```
▸ Running build task

▸ Build
▹ Spawning bazel build
...
✓ Passed build task in 1m 12s · Setup 0.4s · Build 1m 11s
```

| Role | Default | Used for |
|---|---|---|
| `task` | `{fg: @accent, bold}` | the task line's `▸` and `Running` |
| `task.label` | `@text` | what runs: `build task` |
| `phase` | `{fg: @accent, bold}` | a phase heading's `▸` |
| `phase.title` | `@highlight` | a phase heading's title: `Build` |
| `phase.update` | `@muted` | an update's `▹` |
| `phase.text` | `@text` | an update's text |
| `verdict.success`, `verdict.failure`, `verdict.cancelled` | `@success`, `@error`, `@warning` | the verdict's `✓`, `✗` or `■`, and the TUI's `■` for a cancelled run; `cancelled` for a run cancelled (Ctrl+C, SIGTERM) before it concluded that exited non-zero, whatever the code |
| `verdict.verb` | `@highlight` | the parent of the four roles below, which default to it; a template of your own can still draw the verb in it with `{{ verdict_verb_style }}` |
| `verdict.verb.passed`, `verdict.verb.flagged`, `verdict.verb.failed`, `verdict.verb.cancelled` | `@verdict.verb` | the verdict's verb for that outcome, `Passed`, `Flagged`, `Failed` or `Cancelled` (a run cancelled before it concluded that exited non-zero, as for `verdict.cancelled`): on the verdict line under `full`, `emoji` and `answer`, and in every layout's outcome log group title. `compact` and `agent` draw their verdict line's verb in the verdict's colour instead (`label.success`, `label.warning` for a flagged or cancelled run, `label.error`) |

**Bazel's own**, used when `bazel_colors` is `theme`. Only the opening colour of the
word changes; the text, and tools' output, are never touched.

| Role | Bazel's |
|---|---|
| `bazel.error`, `bazel.warning`, `bazel.info`, `bazel.debug` | `ERROR:`, `WARNING:`, `INFO:`, `DEBUG:` labels, Bazel's closing `INFO: Build completed…` and `ERROR: Build did NOT complete…` included; `bazel.info` and `bazel.error` also colour the curses status row's `INFO:` and `FAILED:`, so every `INFO:` takes the one colour |
| `bazel.progress` | `[n / m]`, `Loading:`, `Analyzing:` |
| `bazel.fail` | a test's `FAIL:` and `TIMEOUT:` headers |
| `bazel.test.passed`, `bazel.test.flaky`, `bazel.test.failed`, `bazel.test.no_status` | the test summary's `PASSED`, `FLAKY`, `FAILED`/`TIMEOUT`/`FAILED TO BUILD`, `NO STATUS`; the `PASSED:` and `FLAKY:` headers; the progress row's `N failed` and `last test:`; the footer's `N fails locally` |

Only Bazel's own lines change: a message's header, the first line after an
action's output that starts with Bazel's coloured label, and status, progress
and summary rows outside any action's or test's output. A tool's lines that look
like Bazel's keep the tool's colours. When the theme writes no SGR at all
(`color_depth` 0), Bazel's colours pass through as with `bazel_colors` `bazel`. Bazel's bold red
is matched as Bazel writes it and as a plain-lines console (a pipe with colour,
such as CI) merges it.

Under `--test_output=streamed`, a test's output has no header, so from Bazel's
announcement on nothing can be told from it: Bazel's labels between streamed
outputs keep Bazel's colours. From Bazel's closing `Build completed…` or `Build
did NOT complete…` message, straight after its `Elapsed time:` and `N
processes:` lines, the lines are Bazel's again, and that message, the test
summary and its footer take the theme's roles. A nested Bazel in a test writes
those same lines, and Bazel draws a streamed test's lines as it draws its own,
so in every mode a nested Bazel's own closing block is taken for Bazel's.

Links are the one exception to "azure only on the CLI's lines": a web URL the
console links on Bazel's or a tool's line is in `link`, so it reads as a
hyperlink. A link a tool wrote itself (an OSC 8 link of its own, such as gcc's
to a warning's option) is left exactly as the tool wrote it.

The recolouring is the console's first stage, before any other: the built-in
ones and a user's `bazel.output.rewrite`, `intercept`, `drop` and the
rest all see the theme's colours. **Change colours with the theme, not with a
rewrite**: override roles in `~/.aspect/config.json` or a `config.axl`, or write
a theme. With `bazel_colors` `theme`, a `rewrite` pattern that matches Bazel's own codes
(`\x1b[35mWARNING`) no longer finds them. Each line is classified from Bazel's
own bytes before any stage runs, so collapsing, the error recap and the other
stages that tell Bazel's messages apart work the same in either mode.

**Syntax**: `syntax.text`, `.comment`, `.keyword`, `.string`, `.constant`,
`.type`, `.function`, `.variable`, `.escape`.

A plugin may use a role of its own (`go.command`) with a default; a theme can
then set it.

## Icons and marks

A theme can also say what the console's icons and verdict marks look like,
next to its colours:

```json
{
  "extends": "aspect-dark",
  "show_icons": true,
  "icons": { "lint": "🔔", "fix": "", "phase.build": "🎁", "phase.test": "🍪" },
  "marks": { "passed": "🎄", "failed": "🪨", "cancelled": "⛄" }
}
```

| Key | Names | Default | Used for |
|---|---|---|---|
| `icons` | `task` | 🎬 | the task's header, after its `▸` (`▸ 🎬 Running <task>`), and `emoji`'s Buildkite header title in place of `:aspect:` (`--- 🎄 Running <task>`) |
| `icons` | `lint`, `release`, `dependency`, `fix`, `reproduce` | 🧹, 📦, 📐, 🛠️, 🔁 | the icon a task's own line leads with (`ctx.console.icon`): the linters that ran, a release's details, a dependency added, the commands that fix what failed, the commands that reproduce the run |
| `icons` | `day` | none | the full-screen console's day dividers, before the date (`── ☀ Wed Dec 9 ──`), whatever `show_icons` says |
| `icons` | `tip` | none | a tip's first line, before its severity (`TIP[id] 🔔 suggestion: …`): where icons show under `full`, `compact` and `answer`, and under `emoji` and `bare` in place of the severity's own emoji (🟡, 📌, 💡, 💬). `""` there is no icon, so under `emoji` and `bare` it leaves the severity's emoji as it is rather than hiding it |
| `icons` | `phase.<id>`, such as `phase.setup`, `phase.build`, `phase.test` | the phase's own emoji (`Phase(emoji = …)`: 🔧 Setup, 🔨 Build, 🧪 Test) | the phase whose id is `<id>`, and a retry of it (`build_retry_2`) that has no icon of its own: its heading and log group title, and its row in the verdict's phase breakdown |
| `marks` | `passed`, `flagged`, `failed`, `cancelled` | `✓`, `✓` (the passed mark), `✗`, `■` | the verdict line, the outcome's log group title (`+++ ✓ Passed` on Buildkite), `ctx.console.mark` and `theme.mark`, and the lines that use them: a finding, gazelle's clean line, the failure summary, `aspect history info` and the full-screen console. Not in a run a coding agent starts, nor under the `agent` layout: they keep `✓`, `✗` and `■`, which an agent reads |
| `show_icons` | | `false` | `true` shows the icons under every console layout but `agent`, not only `emoji`; not in a run a coding agent starts. Also a setting (`theme.show_icons`, `select(show_icons = …)`), which overrides the theme's |

An icon or a mark is a string without control characters or bidirectional
formatting characters (which would reorder the text after it). An icon of
`""` hides it. A mark is one word with a visible character: never empty,
no space, and not only zero-width or blank-looking characters (`U+2800`).
A single wide code point, such as 🎄, with no variation selector or
joiner, aligns best: the phase breakdown counts cells as the terminal's
width tables do, and terminals differ on joined sequences (🧑‍🎄) and on
newer emoji. A theme that sets `passed` but
not `flagged` marks a flagged run with its `passed` mark. The colours stay
the `verdict.*` roles'.

Under the `emoji` layout the icons always show, and `show_icons` adds no
second one. With `show_icons`, the `full` layout shows them in the same
places, but for `emoji`'s tips (a theme's `tip` icon aside) and its
Buildkite header:

```
▸ 🎬 Running ship task

▸ 🔧 Setup
▹ Running setup

▸ 🔨 Build
▹ Building 12 targets
🧹 Linters (2): ruff, shellcheck
▹ Built 12 targets

✓ Passed ship task in 1.5s
    🔧 Setup  402ms  Running setup
    🔨 Build   1.1s  Building 12 targets
```

That is, the task's header, a phase's heading, its log group title on
Buildkite (`--- ▸ 🔨 Build`) and GitHub Actions (`::group::🔨 Build`), a
task's own section titles (`--- 🚀 Runner metadata`), the phase breakdown
after the verdict, a task's own lines (`ctx.console.icon`), and a tip's
first line where the theme sets a `tip` icon. `compact` shows them in its log
group titles, on a task's own lines and on tips, `answer` on a task's own
lines, on tips and in a failed run's breakdown, `bare` on a task's own lines, and `agent`, whose reader is a coding agent, never does. A phase
with no emoji of its own and no `phase.<id>` icon shows none.

`show_icons` is also a setting, so you can turn a theme's icons on or off
without writing a theme: `aspect settings set theme.show_icons true`, or
`ctx.theme.select(show_icons = True)` in a `config.axl`. Unset, it is the
theme's own, and `aspect settings show` names that theme.

`icons` and `marks` are the theme's alone. A `"settings"."theme"`
selection that names them is a warning, and `aspect settings set
theme.icons…` is refused the same way: give a theme of your own the icons,
one that extends a built-in theme, and select it. A theme written in place
is one theme, so it extends one of a family's themes (`aspect-dark`), or a
single theme (`ansi`), never the family:

```json
{ "settings": { "theme": { "extends": "aspect-dark", "show_icons": true, "icons": { "lint": "🔔" } } } }
```

To keep the appearance `auto`, define a family of your own, a
`<name>-dark` and a `<name>-light`, and pick it by name:

```json
{
  "settings": {
    "theme": "my-aspect",
    "themes": {
      "my-aspect-dark": { "extends": "aspect-dark", "show_icons": true, "icons": { "lint": "🔔" } },
      "my-aspect-light": { "extends": "aspect-light", "show_icons": true, "icons": { "lint": "🔔" } }
    }
  }
}
```

A theme whose `extends` names a family (`"aspect"`) is a warning naming the
family's themes to extend instead, and it extends the hidden `_base`.

A name the console does not know (`"lnt"`) is a warning with a "did you
mean", printed once, and the entry is ignored. A value of the wrong kind
is a warning naming the key, and the entry keeps its parent's.

Icons and marks belong to the theme, so they show where it does: a run
with no colour on either stream (`NO_COLOR`, both piped, `TERM=dumb`) uses
no theme, and gets the default icons and marks. A run whose other stream
is a terminal still uses the theme, so output piped from it carries the
theme's marks. A run a coding agent starts (`CLAUDECODE`, `AI_AGENT`, ...)
keeps the theme's colours but not its icons, marks or `show_icons`, under
every layout and in the full-screen console.

A family's variants (`mine-dark`, `mine-light`) must set the same icons,
marks, `show_icons` and `show_logo`. The console takes them once, as the run starts, and the run can
switch variant later, when the terminal reports its background; variants
that differ are a warning.

A phase with no emoji, or one a theme hides with `""`, shows none, its
heading and log group title `▸ <title>`. A `phase.<id>` icon is
matched to the phase's id exactly, `phase.build` for `build`, and an id
no phase has is not warned about, since a task declares its own phases.

## Logo

The full-screen console opens on a welcome card: the Aspect mark, with
`Aspect CLI` and its version beside one row and links to the docs and the
source beside two others. A theme can draw its own art there instead:

```json
{
  "extends": "aspect-dark",
  "logo": {
    "rows":  ["   *   ", "  ***  ", " ***** ", "   #   "],
    "paint": ["   s   ", "  ggg  ", " ggggg ", "   t   "],
    "colors": { "s": { "fg": "@accent", "bold": true }, "g": "#2e8b57", "t": 130 },
    "name_row": 0,
    "link_rows": [2, 3],
    "tagline": "Built with care"
  }
}
```

```
    *      Aspect CLI  v2026.50.1
   ***     Built with care
  *****    Docs    aspect.build/go/cli
    #      GitHub  github.com/aspect-build/aspect-cli
```

| Key | Meaning |
|---|---|
| `rows` | The art, 1 to 8 rows, each 1 to 24 cells wide and all as wide. A row's width is the sum of its characters' widths in the Unicode width tables (East Asian Wide and Fullwidth characters and most emoji two cells, combining and zero-width characters none, everything else one), as the full-screen console counts them; a sequence a terminal draws at another width than its characters' (an emoji with U+FE0F, a joiner sequence) is refused. Prefer characters with one unambiguous width (`✦`, not `★`); block elements such as `█▀` are ambiguous but are what the Aspect mark uses, and they misalign only on terminals set to draw ambiguous characters double-width |
| `paint` | A string for each row, a letter for each of its cells naming the cell's colour in `colors`, a space for a cell left unstyled. A wide character takes its first cell's letter |
| `colors` | Each paint letter's colour: any [role value](#writing-a-theme), so a colour, `"@role"`, a style object or a colour by depth |
| `name_row` | The row `Aspect CLI` and the version sit beside |
| `link_rows` | The two rows the docs' and the source's links sit beside, each other than `name_row` |
| `tagline` | Optional: a line beside the first row that is neither `name_row` nor one of `link_rows`, in `muted`, where it fits whole; a logo with no such row shows none, with a warning |

A child theme's `logo` replaces its parent's whole, a theme that sets
none inherits its parent's, and `"logo": null` drops it for the Aspect
mark. A logo that is wrong in any way (rows of different widths, a paint
row that does not match its row, a paint letter `colors` has no value for,
a row out of range) is a warning for each fault, and the theme keeps its
parent's logo, else the Aspect mark; a key the CLI does not know is a
warning and is ignored. With `color_depth` 0 the logo's rows show plain;
under `NO_COLOR` the full-screen console uses `mono`, which has no logo, so
it shows the Aspect mark. A run a coding agent starts shows no logo. A
family's variants can each have their own, such as colours tuned for a
light background.

### The card as the banner

With `"show_logo": true` a theme prints the same card, its logo or the
Aspect mark, as the console's banner, in place of the one-line banner
(`Aspect CLI v<version>` and the docs link). With no `logo`, as here, it is
the Aspect mark:

```json
{ "extends": "aspect-dark", "show_logo": true }
```

```
   ▗███▖     Aspect CLI  v2026.50.1
  ▖▜█▘▄▄▄
 ▟█▖▘ ▝██▙   Docs    aspect.build/go/cli
 ▝███▛▟██▘   GitHub  github.com/aspect-build/aspect-cli

▸ Running build task
```

It prints at the start of a run where the banner does (a terminal, or a
CI host the CLI knows, unless `ASPECT_CLI_NO_BANNER` is set), under the
`full` and `emoji` layouts. Anything else keeps the line, or no banner
where the layout prints none: the `answer`, `compact`, `agent` and `bare`
layouts, `--output=json`, a run a coding agent starts, and a run the
full-screen console shows. A debug build says so (`(debug build)`, in
`muted`) beside the logo's free row, as the line does.

Its links are OSC 8 links in the `link` role where the terminal is known to
open them (iTerm2, WezTerm, VS Code, Ghostty, kitty, Windows Terminal and
recent VTE terminals), each showing its URL without `https://`, as above.
Anywhere else (tmux, Terminal.app, another terminal, a CI log) a link
written as OSC 8 might not open, so each URL is written whole
(`https://aspect.build/go/cli`) for the terminal or log viewer to link
itself. On a terminal the card fits the width. Where it opens OSC 8: the
whole card where it fits (55 columns for the Aspect mark), the links as
words (`Docs · GitHub`) where the name and version still fit beside the
logo (35), and the line where they do not. Elsewhere: the whole card from
63 columns, the docs URL alone beside the logo from 40, and the line
below. On CI it is the whole card, printed as plain lines before the task's
first log group. With no colour the rows print plain; a run that uses no
theme (`NO_COLOR`, or neither stream taking colour) prints the line. A
family's variants must agree on `show_logo`.

`show_logo` is also a setting, which overrides the theme's:
`aspect settings set theme.show_logo false`, or
`ctx.theme.select(show_logo = False)` in a `config.axl`. Unset, it is the
theme's own, and `aspect settings show` names that theme.

## In AXL

`ctx.std.theme`, or `load("@std//theme.axl", "theme")` where there is no
`ctx` (a module's top level). Every method reads the run's theme when it is
called, so it follows the theme when the configs or the terminal's reported
background change it. `stream` is `"stderr"` (the default), `"stdout"`, or a
bool already decided: `True` for a surface that draws regardless, such as a
full-screen console (under `NO_COLOR` that is `mono`). When neither stream
takes colour for another reason (both piped, `TERM=dumb`), the run's theme
writes no SGR, so `True` gives `""` too.

| Method | Returns |
|---|---|
| `sgr(role, stream = "stderr", default = None)` | the escape opening `role`, or `""` when the stream takes no colour |
| `paint(role, text, stream = "stderr", default = None)` | `text` in `role` and a reset, or `text` |
| `fg(role, ...)`, `bg(role, ...)` | only the foreground, or the background, as an escape |
| `params(role, default = None)` | the SGR parameters (`"1;38;5;203"`), ungated |
| `depth(stream = "stderr")` | 24, 256 or 16; 0 when the stream takes no colour |
| `info()` | `name`, `family`, `appearance`, `background` (`dark` or `light` when the terminal's is known, else `None`), `follows_terminal`, `bazel_colors`, `hyperlinks`, `syntax_theme`, `roles`, `icons`, `marks` (the ones the theme sets), `show_icons`, `show_logo` (the theme's after the `theme.show_logo` setting and `ctx.theme.select`; false in a run a coding agent starts) |
| `mark(verdict)` | the verdict's mark, unstyled: the theme's, else `✓` (`passed`, `flagged`), `✗` (`failed`), `■` (`cancelled`); an unknown verdict fails, naming the near miss |
| `logo(stream = "stderr")` | the theme's [logo](#logo), or None (and for a run a coding agent starts): `drawn`, the rows in their paint's colours where `stream` takes colour, else plain; `rows`, `name_row`, `link_rows` and `tagline` as the theme file has them |
| `card(cols, version = None, screen = False, stream = "stderr")` | the [logo card](#logo) `cols` wide, a string per row, or None where it does not fit: as the banner lays it out (see [The card as the banner](#the-card-as-the-banner)), or with `screen` as a full screen draws it, links always OSC 8 and the name bold and the links underlined where no colour is drawn; `version` is the CLI's own when None |
| `icon(name)` | the named icon (`task`, `lint`, ..., `day`, `tip`), unstyled: the theme's, `""` where it hides one, else the built-in, `""` for `day` and `tip`; whether it shows is the caller's (`ctx.console.icon` follows the layout and `show_icons`); an unknown name fails |
| `reset` | `"\x1b[0m"` |
| `testonly_pin(name, depth = 256, appearance = "dark", themes = None)` | pins the run's theme to a built-in, or to one `themes` defines (a dict of themes by name, as `config.json`'s `themes`), its background known, for a test that asserts the escapes, icons or marks; a theme with a warning fails; only from a `*_test.axl` file, and it fails anywhere else |

`default` is a role value (`"@highlight"`) for a role the theme may not define;
an unknown role with no default fails.

The builtins use `private/lib/ansi.axl`, whose constants (`ansi.ERROR`,
`ansi.MUTED`, `ansi.ERROR_LABEL`, …) are role names that `ansi.style(text, role,
enabled)` and `ansi.code(role, enabled)` resolve the same way.

## Migrating from `ASPECT_CLI_HIGHLIGHT_COLOR`

`ASPECT_CLI_HIGHLIGHT_COLOR` is gone. The phase label it coloured is the
`highlight` role. Where you set, say, `ASPECT_CLI_HIGHLIGHT_COLOR="38;5;208"`,
set the role instead, in `~/.aspect/config.json`:

```json
{ "settings": { "theme": { "roles": { "highlight": { "sgr": "38;5;208" } } } } }
```

or, for everyone in a repository, in `.aspect/config.axl`:

```python
ctx.theme.roles({"highlight": {"fg": 208, "bold": True}})
```

An empty `ASPECT_CLI_HIGHLIGHT_COLOR` (no highlight) is `"highlight": "none"`.
