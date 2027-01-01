//! `ctx.std.theme`, also `load("@std//theme.axl", "theme")`: the run's
//! colour theme ([`crate::theme`]), a role at a time.
//!
//! The value holds nothing: every method reads the run's theme and stream
//! colour from the evaluator when it is called, so one loaded at a module's
//! top level answers for the run that calls it, background and all.
//!
//! `stream` is `"stderr"` (the default) or `"stdout"`, for that stream's
//! colour (`std.io.<stream>.color`), or a bool a caller has already decided:
//! `True` for a surface that draws regardless, such as a full-screen console
//! on the terminal (under `NO_COLOR` the theme is then `mono`). When neither
//! stream takes colour for another reason (both piped, `TERM=dumb`), the
//! run's theme writes no SGR, so even `True` gives `""`.
//!
//! The theme can change during a run: once its configs have run
//! (`ctx.theme`), and when the terminal reports its background
//! ([`crate::theme::learn_background`]). Each call answers for the theme as
//! it is then.

use std::collections::BTreeMap;

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::none::NoneOr;
use starlark::values::{NoSerialize, ProvidesStaticType, StarlarkValue, Value, starlark_value};

use crate::engine::store::Env as RuntimeEnv;

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.Theme>")]
pub struct Theme;

starlark_simple_value!(Theme);

#[starlark_value(type = "std.Theme")]
impl<'v> StarlarkValue<'v> for Theme {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("theme_methods", theme_methods);
        Some(RES.methods())
    }
}

/// Whether `stream` takes colour in the run `env`.
fn gated(env: &RuntimeEnv, stream: Value) -> anyhow::Result<bool> {
    if let Some(on) = stream.unpack_bool() {
        return Ok(on);
    }
    match stream.unpack_str() {
        Some("stderr") => Ok(env.stream_color.stderr),
        Some("stdout") => Ok(env.stream_color.stdout),
        _ => Err(anyhow::anyhow!(
            "stream must be \"stderr\", \"stdout\", True or False, got {}",
            stream.to_repr()
        )),
    }
}

/// `role` of the run's theme, or `default` for a role it does not have.
fn entry(
    env: &RuntimeEnv,
    role: &str,
    default: NoneOr<&str>,
) -> anyhow::Result<aspect_theme::Entry> {
    let default = default
        .into_option()
        .map(|d| serde_json::Value::String(d.to_string()));
    env.theme
        .get()
        .entry_or(role, default.as_ref())
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// What a method that styles needs: the entry, when the stream takes colour.
fn shown(
    eval: &Evaluator,
    role: &str,
    stream: Value,
    default: NoneOr<&str>,
) -> anyhow::Result<Option<aspect_theme::Entry>> {
    let env = RuntimeEnv::from_eval(eval)?;
    let entry = entry(env, role, default)?;
    Ok(gated(env, stream)?.then_some(entry))
}

#[starlark_module]
fn theme_methods(registry: &mut MethodsBuilder) {
    /// The escape that opens `role` (`"\x1b[1;38;5;203m"`), or `""` when
    /// `stream` takes no colour or the role has no styling. `default` is a
    /// role value (`"@highlight"`) for a role of a plugin's own that the
    /// theme may not define. A role the theme does not have, with no
    /// `default`, fails.
    fn sgr<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] role: &str,
        #[starlark(require = named, default = "stderr")] stream: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] default: NoneOr<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        Ok(shown(eval, role, stream, default)?
            .map(|e| e.sgr())
            .unwrap_or_default())
    }

    /// `text` in `role`, then a reset; `text` alone when `stream` takes no
    /// colour or the role has no styling. `default` as for `sgr`.
    fn paint<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] role: &str,
        #[starlark(require = pos)] text: &str,
        #[starlark(require = named, default = "stderr")] stream: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] default: NoneOr<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        Ok(match shown(eval, role, stream, default)? {
            Some(e) if !e.params.is_empty() => {
                format!("{}{text}{}", e.sgr(), aspect_theme::RESET)
            }
            _ => text.to_string(),
        })
    }

    /// Only `role`'s foreground, as an escape (`"\x1b[38;5;203m"`); `""` when
    /// it has none or `stream` takes no colour. For a surface that combines
    /// one role's text colour with another's background.
    fn fg<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] role: &str,
        #[starlark(require = named, default = "stderr")] stream: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] default: NoneOr<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        Ok(shown(eval, role, stream, default)?
            .map(|e| e.colour_sgr(false))
            .unwrap_or_default())
    }

    /// Only `role`'s background, as an escape (`"\x1b[48;5;24m"`), as `fg`
    /// is for the foreground: a selection, a hovered tab, a search match.
    fn bg<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] role: &str,
        #[starlark(require = named, default = "stderr")] stream: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] default: NoneOr<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        Ok(shown(eval, role, stream, default)?
            .map(|e| e.colour_sgr(true))
            .unwrap_or_default())
    }

    /// `role`'s SGR parameters (`"1;38;5;203"`), whatever any stream takes:
    /// for composing a sequence of one's own. `""` for no styling.
    fn params<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] role: &str,
        #[starlark(require = named, default = NoneOr::None)] default: NoneOr<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        Ok(entry(RuntimeEnv::from_eval(eval)?, role, default)?.params)
    }

    /// The colour depth `stream` is drawn at: 24 (24-bit), 256 or 16, and 0
    /// when it takes no colour.
    fn depth<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = named, default = "stderr")] stream: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<i32> {
        let env = RuntimeEnv::from_eval(eval)?;
        Ok(match (gated(env, stream)?, env.theme.get().depth()) {
            (true, Some(d)) => d.number() as i32,
            _ => 0,
        })
    }

    /// What the run's theme is: `name` (the variant, `aspect-dark`),
    /// `family` (`aspect`, or None), `appearance` (`dark`, `light` or
    /// `any`), `background` (`dark` or `light` when the terminal's is known,
    /// else None), `follows_terminal` (whether the background is unknown, so
    /// its status roles take the terminal's own colours), `bazel_colors`
    /// (`theme` or `bazel`), `hyperlinks` (whether the terminal opens OSC 8 links),
    /// `syntax_theme` (a syntect theme name, or None), `roles` (every
    /// role name), and the console's `icons` and `marks` the theme sets, by
    /// name, and its `show_icons`: none and false for a task whose console
    /// lays out as `agent`, which draws the built-in ones (as `theme.mark`
    /// does); and `show_logo`, the theme's `show_logo` after the settings
    /// that override it (`theme.show_logo`, `ctx.theme.select`): whether
    /// the console's banner is the logo card (`card`), false for a run a
    /// coding agent starts.
    fn info<'v>(
        #[allow(unused)] this: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let env = RuntimeEnv::from_eval(eval)?;
        let palette = env.theme.get();
        let theme = palette.theme();
        let none = BTreeMap::new();
        let (icons, marks, show_icons) =
            if env.builtin_marks.load(std::sync::atomic::Ordering::Relaxed) {
                (&none, &none, false)
            } else {
                (&theme.icons, &theme.marks, theme.show_icons)
            };
        let info = serde_json::json!({
            "name": theme.name,
            "family": theme.family,
            "appearance": theme.appearance.name(),
            "background": theme.background.map(|a| a.name()),
            "follows_terminal": theme.follows_terminal,
            "bazel_colors": palette.bazel_colors().name(),
            "hyperlinks": palette.hyperlinks(),
            "syntax_theme": theme.syntax_theme,
            "roles": theme.roles().collect::<Vec<_>>(),
            "icons": icons,
            "marks": marks,
            "show_icons": show_icons,
            "show_logo": theme.show_logo,
        });
        Ok(eval.heap().alloc(info))
    }

    /// The theme's logo for the full-screen console's welcome card, or None
    /// for a theme with none, or a run a coding agent starts: `drawn`, its
    /// rows each in its paint's colours where `stream` takes colour, else
    /// as `rows`; `rows`, the art unstyled, as the theme file has it;
    /// `name_row`, the row the name and version sit beside; `link_rows`,
    /// the two the links do; `tagline`, `""` for none.
    fn logo<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = named, default = "stderr")] stream: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let env = RuntimeEnv::from_eval(eval)?;
        let palette = env.theme.get();
        let Some(logo) = palette.theme().logo.as_ref() else {
            return Ok(Value::new_none());
        };
        let drawn = match gated(env, stream)? {
            true => palette.logo().map(<[String]>::to_vec).unwrap_or_default(),
            false => logo.rows.clone(),
        };
        let out = serde_json::json!({
            "drawn": drawn,
            "rows": logo.rows,
            "name_row": logo.name_row,
            "link_rows": logo.link_rows,
            "tagline": logo.tagline,
        });
        Ok(eval.heap().alloc(out))
    }

    /// The logo card, `cols` wide, as the console's banner and the
    /// full-screen console's welcome card draw it: a row for each of the
    /// art's rows (the theme's `logo`, else the Aspect mark), with
    /// `Aspect CLI  v<version>` beside its name row, a theme's tagline beside
    /// its first free row where it fits, and the docs and the source beside
    /// its two link rows (`Docs    aspect.build/go/cli`) where the full card
    /// fits, else `Docs · GitHub` beside the first; None where not even the
    /// name and version fit beside the art. `version` is the CLI's own when
    /// None. `stream` as for `sgr`. With `screen`, drawn for a full-screen
    /// surface: links always OSC 8, the name bold and the links underlined
    /// where no colour is drawn. Without it, lines as the banner prints
    /// them: OSC 8 links only where the terminal is known to open them,
    /// each URL written whole (`https://…`) where not, the docs URL in place
    /// of `Docs · GitHub`, and a debug build saying so beside the art.
    /// Rows are not padded to `cols`.
    fn card<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] cols: i32,
        #[starlark(require = named, default = NoneOr::None)] version: NoneOr<&str>,
        #[starlark(require = named, default = false)] screen: bool,
        #[starlark(require = named, default = "stderr")] stream: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let env = RuntimeEnv::from_eval(eval)?;
        let surface = match screen {
            true => crate::banner::Surface::Screen,
            false => crate::banner::Surface::Lines,
        };
        let colored = gated(env, stream)?;
        let version = version
            .into_option()
            .unwrap_or(&env.cli_version)
            .to_string();
        let card = crate::banner::card(
            &env.theme.get(),
            colored,
            surface,
            cols.max(0) as usize,
            &version,
            !screen && aspect_telemetry::is_debug_build(),
        );
        Ok(match card {
            Some(rows) => eval.heap().alloc(rows),
            None => Value::new_none(),
        })
    }

    /// Pin the run's theme to `name` (a family takes its `appearance`
    /// variant) at `depth` (24, 256 or 16), its background known: for a test
    /// that asserts the escapes, icons or marks a theme draws, whatever the
    /// environment it runs in. `name` is a built-in theme or family, or one
    /// that `themes` defines: a dict of themes by name, as `config.json`'s
    /// `themes` holds them, for a test that brings a theme of its own. A
    /// theme with anything wrong with it fails, saying what. Only a test may
    /// call it: code in a `*_test.axl` file, or the runtime's own tests;
    /// anywhere else it fails.
    fn testonly_pin<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named, default = 256)] depth: i32,
        #[starlark(require = named, default = "dark")] appearance: &str,
        #[starlark(require = named, default = NoneOr::None)] themes: NoneOr<Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let caller = RuntimeEnv::current_script_path(eval)?;
        let in_a_test = caller
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("_test.axl"));
        if !(cfg!(test) || in_a_test) {
            return Err(anyhow::anyhow!(
                "theme.testonly_pin is for tests: call it from a *_test.axl file, not {}",
                caller.display()
            ));
        }
        let depth = match depth {
            24 => aspect_theme::Depth::TrueColor,
            256 => aspect_theme::Depth::Ansi256,
            16 => aspect_theme::Depth::Ansi16,
            other => return Err(anyhow::anyhow!("depth is 24, 256 or 16, got {other}")),
        };
        let appearance = match appearance {
            "dark" => aspect_theme::Appearance::Dark,
            "light" => aspect_theme::Appearance::Light,
            other => {
                return Err(anyhow::anyhow!(
                    "appearance is dark or light, got {other:?}"
                ));
            }
        };
        let config = match themes.into_option() {
            None => Default::default(),
            Some(themes) => match themes.to_json_value()? {
                serde_json::Value::Object(map) => map.into_iter().collect(),
                other => {
                    return Err(anyhow::anyhow!(
                        "themes is a dict of themes by name, got {other}"
                    ));
                }
            },
        };
        let library = aspect_theme::Library {
            config,
            ..Default::default()
        };
        let theme = library
            .choose(name, Some(appearance), &mut || aspect_theme::Seen::Unknown)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if !theme.warnings.is_empty() {
            return Err(anyhow::anyhow!(
                "theme.testonly_pin: {}",
                theme.warnings.join("; ")
            ));
        }
        let palette = aspect_theme::Palette::new(theme, Some(depth), false);
        RuntimeEnv::from_eval(eval)?
            .theme
            .set(std::sync::Arc::new(palette));
        Ok(starlark::values::none::NoneType)
    }

    /// The mark of a `verdict` (`passed`, `flagged`, `failed` or
    /// `cancelled`), unstyled: the run's theme's `marks` entry, else `✓`,
    /// `✓`, `✗` or `■` ([`crate::console::theme_mark`]), the glyph the
    /// task's console marks a verdict with. A task whose console lays out as
    /// `agent` draws the built-in ones whatever the theme
    /// ([`RuntimeEnv::builtin_marks`]). The caller styles it in the role it
    /// draws it in; `ctx.console.mark` is the same glyph in its `verdict.*`
    /// role. Any other verdict fails, naming the near miss.
    fn mark<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] verdict: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        let env = RuntimeEnv::from_eval(eval)?;
        let mark = if env.builtin_marks.load(std::sync::atomic::Ordering::Relaxed) {
            crate::console::verdict_mark(verdict).map(|(glyph, _)| glyph.to_owned())
        } else {
            crate::console::theme_mark(env.theme.get().theme(), verdict).map(str::to_owned)
        };
        mark.ok_or_else(|| {
            anyhow::anyhow!(
                "theme.mark: {}",
                crate::console::unknown_verdict_error(verdict)
            )
        })
    }

    /// The named icon `name` (`task`, `lint`, `release`, `dependency`,
    /// `fix`, `reproduce` or `day`), unstyled: the run's theme's `icons`
    /// entry, else the built-in one ([`crate::console::theme_icon`]), `""`
    /// where the theme hides it or there is none (`day`'s default). A task
    /// whose console lays out as `agent` gets the built-in ones whatever the
    /// theme, as with `mark`. Whether and where it shows is the caller's:
    /// `ctx.console.icon` is the one that follows the console's layout and
    /// `show_icons`. Any other name fails, naming the near miss.
    fn icon<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] name: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        let env = RuntimeEnv::from_eval(eval)?;
        let icon = if env.builtin_marks.load(std::sync::atomic::Ordering::Relaxed) {
            crate::console::ICONS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, glyph)| glyph.to_string())
        } else {
            crate::console::theme_icon(env.theme.get().theme(), name).map(str::to_owned)
        };
        icon.ok_or_else(|| {
            let names = crate::console::ICONS.map(|(n, _)| n);
            anyhow::anyhow!(
                "theme.icon: unknown icon {name:?}{} (known: {})",
                crate::suggest::did_you_mean(name, names),
                names.join(", ")
            )
        })
    }

    /// The SGR reset, `"\x1b[0m"`.
    #[starlark(attribute)]
    fn reset<'v>(#[allow(unused)] this: Value<'v>) -> anyhow::Result<&'static str> {
        Ok(aspect_theme::RESET)
    }
}

#[cfg(test)]
mod tests {
    /// Run `body` (the statements of a task returning `got` and `want`) under
    /// the host snapshot; it fails with both when they differ.
    fn check(body: &str, stderr_tty: bool, vars: &[(&str, &str)]) {
        let code = format!(
            "{}\n    if got != want:\n        fail(\"got \" + repr(got) + \" want \" + repr(want))\n    return 0\n\ncheck = task(implementation = _impl)\n",
            body
        );
        let result = crate::test::eval(&code)
            .with_loader()
            .with_host_env(false, stderr_tty, vars)
            .run_task(0);
        assert!(matches!(result, Ok(Some(0))), "{result:?}");
    }

    const DARK_CI: &[(&str, &str)] = &[("BUILDKITE", "true")];

    #[test]
    fn a_role_for_a_stream_that_takes_colour() {
        check(
            r#"
def _impl(ctx):
    t = ctx.std.theme
    got = [
        t.sgr("label.error"),
        t.paint("muted", "x"),
        t.sgr("error", stream = "stdout"),
        t.sgr("error", stream = True),
        t.sgr("error", stream = False),
        t.fg("search.match"),
        t.bg("search.match"),
        t.bg("selection"),
        t.params("title"),
        t.depth(),
        t.depth(stream = "stdout"),
        t.reset,
    ]
    want = [
        "\x1b[1;38;5;203m",
        "\x1b[38;5;247mx\x1b[0m",
        "",
        "\x1b[38;5;203m",
        "",
        "\x1b[38;5;230m",
        "\x1b[48;5;58m",
        "\x1b[48;5;24m",
        "1;4;38;5;75",
        256,
        0,
        "\x1b[0m",
    ]"#,
            false,
            DARK_CI,
        );
    }

    #[test]
    fn no_color_writes_no_sgr_but_a_surface_that_draws_anyway_gets_mono() {
        check(
            r#"
def _impl(ctx):
    t = ctx.std.theme
    got = [t.sgr("error"), t.paint("error", "x"), t.depth(), t.sgr("active", stream = True), t.sgr("muted", stream = True), t.info()["name"]]
    want = ["", "x", 0, "\x1b[7m", "", "mono"]"#,
            true,
            &[("NO_COLOR", "1"), ("TERM", "xterm-256color")],
        );
    }

    #[test]
    fn a_plugin_role_takes_its_default_and_an_unknown_role_fails() {
        check(
            r#"
def _impl(ctx):
    got = ctx.std.theme.sgr("go.command", default = "@highlight")
    want = "\x1b[1;38;5;75m""#,
            false,
            DARK_CI,
        );
        let result = crate::test::eval(
            "def _impl(ctx):\n    return ctx.std.theme.sgr(\"eror\")\n\ncheck = task(implementation = _impl)\n",
        )
        .with_host_env(false, false, DARK_CI)
        .run_task(0);
        let err = format!("{:?}", result.unwrap_err());
        assert!(
            err.contains("did you mean \\\"error\\\"?") || err.contains("did you mean \"error\"?"),
            "{err}"
        );
    }

    /// With the background unknown the status roles follow the terminal, and
    /// the module's top level reads the same run as the task does.
    #[test]
    fn info_and_the_std_module_at_top_level() {
        check(
            r#"
load("@std//theme.axl", "theme")

_ERROR = theme.sgr("label.error")

def _impl(ctx):
    i = ctx.std.theme.info()
    got = [_ERROR, theme.sgr("label.error"), theme.sgr("accent"), i["name"], i["family"], i["follows_terminal"], i["bazel_colors"], i["hyperlinks"], "bazel.info" in i["roles"]]
    want = ["\x1b[1;31m", "\x1b[1;31m", "\x1b[38;5;75m", "aspect-dark", "aspect", True, "theme", False, True]"#,
            true,
            &[("TERM", "xterm-256color")],
        );
    }

    /// `theme.mark` is the glyph `ctx.console.mark` draws (in its role), for
    /// each verdict, and an unknown verdict fails, naming the near miss.
    #[test]
    fn mark_is_the_consoles_glyph() {
        check(
            r#"
load("@std//theme.axl", "theme")

def _impl(ctx):
    verdicts = ["passed", "flagged", "failed", "cancelled"]
    got = [theme.mark(v) for v in verdicts] + [theme.mark(v) in ctx.console.mark(v) for v in verdicts]
    want = ["✓", "✓", "✗", "■", True, True, True, True]"#,
            false,
            DARK_CI,
        );
        let result = crate::test::eval(
            "load(\"@std//theme.axl\", \"theme\")\n\ndef _impl(ctx):\n    return theme.mark(\"faild\")\n\ncheck = task(implementation = _impl)\n",
        )
        .with_loader()
        .with_host_env(false, false, DARK_CI)
        .run_task(0);
        let err = format!("{:?}", result.unwrap_err());
        assert!(
            err.contains(r#"theme.mark: unknown verdict "faild"; did you mean "failed"?"#),
            "{err}"
        );
    }

    /// A repository's `config.axl` that defines a theme with a mark for
    /// each verdict, an icon for the `build` phase and `show_icons`, and
    /// picks it.
    const FESTIVE: &str = r#"
def config(ctx):
    ctx.theme.define("festive", {
        "extends": "aspect-dark",
        "show_icons": True,
        "icons": {"phase.build": "🧸", "day": "☀", "fix": ""},
        "logo": {"rows": ["a", "b", "c"], "paint": ["x", " ", " "], "colors": {"x": "red"}, "name_row": 0, "link_rows": [1, 2]},
        "marks": {"passed": "🎄", "flagged": "🔔", "failed": "🪨", "cancelled": "⛄"},
    })
    ctx.theme.select(name = "festive")
"#;

    /// [`check`] with [`FESTIVE`] as the repository's `config.axl`.
    fn check_festive(body: &str, vars: &[(&str, &str)]) {
        let code = format!(
            "{body}\n    if got != want:\n        fail(\"got \" + repr(got) + \" want \" + repr(want))\n    return 0\n\ncheck = task(implementation = _impl)\n"
        );
        let result = crate::test::eval(&code)
            .with_loader()
            .with_config(FESTIVE)
            .with_host_env(false, true, vars)
            .run_task(0);
        assert!(matches!(result, Ok(Some(0))), "{result:?}");
    }

    /// `theme.mark` is the run's theme's mark where the theme sets one, and
    /// `info` says what it sets.
    #[test]
    fn mark_follows_the_themes_marks() {
        check_festive(
            r#"
load("@std//theme.axl", "theme")

def _impl(ctx):
    info = theme.info()
    got = [theme.mark(v) for v in ["passed", "flagged", "failed", "cancelled"]]
    got += [info["show_icons"], info["marks"]["failed"], info["icons"]["phase.build"]]
    want = ["🎄", "🔔", "🪨", "⛄", True, "🪨", "🧸"]"#,
            &[("CLICOLOR_FORCE", "1")],
        );
    }

    /// A run a coding agent starts draws the built-in marks whatever its
    /// theme: `theme.mark` and `ctx.console.mark` agree on `✗`, where a
    /// person's run of the same theme draws its `🪨`; and no logo.
    #[test]
    fn a_coding_agents_run_keeps_the_built_in_marks() {
        let body = |want: &str| {
            format!(
                r#"
load("@std//theme.axl", "theme")

def _impl(ctx):
    got = [theme.mark("failed"), ctx.std.theme.info()["marks"].get("failed", ""), theme.info()["show_icons"], theme.logo() != None]
    want = [{want}]"#
            )
        };
        let colour = ("CLICOLOR_FORCE", "1");
        check_festive(&body(r#""🪨", "🪨", True, True"#), &[colour]);
        check_festive(
            &body(r#""✗", "", False, False"#),
            &[colour, ("CLAUDECODE", "1")],
        );
    }

    /// `theme.icon` is the run's theme's icon where it sets one (`""` where
    /// it hides one), else the built-in one, `""` for `day`; a coding
    /// agent's run gets the built-in ones; an unknown name fails, naming the
    /// near miss.
    #[test]
    fn icon_follows_the_themes_icons() {
        check(
            r#"
load("@std//theme.axl", "theme")

def _impl(ctx):
    got = [theme.icon(n) for n in ["day", "lint", "fix", "task"]]
    want = ["", "🧹", "🛠️", "🎬"]"#,
            false,
            DARK_CI,
        );
        let body = |want: &str| {
            format!(
                r#"
load("@std//theme.axl", "theme")

def _impl(ctx):
    got = [theme.icon(n) for n in ["day", "lint", "fix"]]
    want = [{want}]"#
            )
        };
        let colour = ("CLICOLOR_FORCE", "1");
        check_festive(&body(r#""☀", "🧹", """#), &[colour]);
        check_festive(&body(r#""", "🧹", "🛠️""#), &[colour, ("CLAUDECODE", "1")]);
        let result = crate::test::eval(
            "load(\"@std//theme.axl\", \"theme\")\n\ndef _impl(ctx):\n    return theme.icon(\"lnt\")\n\ncheck = task(implementation = _impl)\n",
        )
        .with_loader()
        .with_host_env(false, false, DARK_CI)
        .run_task(0);
        let err = format!("{:?}", result.unwrap_err());
        assert!(
            err.contains(r#"theme.icon: unknown icon "lnt"; did you mean "lint"?"#),
            "{err}"
        );
    }

    /// `theme.logo` is None for a theme with none; for one with a logo, its
    /// rows painted where the stream takes colour (`True`), plain where it
    /// does not (`False`), and its rows, `name_row`, `link_rows` and
    /// tagline.
    #[test]
    fn logo_is_the_themes_logo() {
        check(
            r##"
load("@std//theme.axl", "theme")

def _impl(ctx):
    none = theme.logo(stream = True)
    logo = {"rows": ["ab", "cd", "ef", "gh"], "paint": ["x ", "  ", "  ", "  "], "colors": {"x": "#ff0000"}, "name_row": 1, "link_rows": [0, 2], "tagline": "hi"}
    theme.testonly_pin("mine", themes = {"mine": {"extends": "aspect-dark", "logo": logo}})
    drawn = theme.logo(stream = True)
    got = [none, drawn["drawn"], theme.logo(stream = False)["drawn"], drawn["rows"], drawn["name_row"], drawn["link_rows"], drawn["tagline"]]
    want = [None, ["\x1b[38;5;196ma\x1b[0mb", "cd", "ef", "gh"], ["ab", "cd", "ef", "gh"], ["ab", "cd", "ef", "gh"], 1, [0, 2], "hi"]"##,
            false,
            DARK_CI,
        );
    }

    /// `theme.card` is the card `banner::card` lays out: None where even
    /// the name and version do not fit beside the art, the CLI's own
    /// version unless given one, plain where the stream takes no colour,
    /// drawn for a full screen with `screen`, and a debug build marked in
    /// lines alone.
    #[test]
    fn card_is_the_banners_card() {
        check(
            r##"
load("@std//theme.axl", "theme")

def _impl(ctx):
    plain = theme.card(80, version = "1.2.3", stream = False)
    screen = theme.card(80, version = "1.2.3", screen = True, stream = False)
    colored = theme.card(80, version = "1.2.3", stream = True)
    got = [theme.card(30, version = "1.2.3"), len(plain), plain[0].rstrip(), "\x1b" in "".join(plain), "https://aspect.build/go/cli" in plain[2]]
    got += ["\x1b]8;;" in screen[2], "\x1b[1m" in screen[0], "(debug build)" in screen[1], "\x1b[" in colored[0]]
    got += [ctx.std.env.aspect_cli_version() in theme.card(80, stream = False)[0]]
    want = [None, 4, "   ▗███▖     Aspect CLI  v1.2.3", False, True, True, True, False, True, True]"##,
            false,
            DARK_CI,
        );
    }

    /// `testonly_pin` pins a theme the test defines (`themes`), and fails,
    /// saying why, on one with anything wrong with it.
    #[test]
    fn testonly_pin_takes_a_tests_own_theme_and_refuses_a_broken_one() {
        check(
            r#"
load("@std//theme.axl", "theme")

def _impl(ctx):
    theme.testonly_pin("mine", themes = {"mine": {"extends": "aspect-dark", "marks": {"failed": "x"}}})
    got = [theme.info()["name"], theme.mark("failed")]
    want = ["mine", "x"]"#,
            false,
            DARK_CI,
        );
        let result = crate::test::eval(
            "load(\"@std//theme.axl\", \"theme\")\n\ndef _impl(ctx):\n    theme.testonly_pin(\"bad\", themes = {\"bad\": {\"extends\": \"aspect-dark\", \"marks\": {\"failed\": \"\"}}})\n    return 0\n\ncheck = task(implementation = _impl)\n",
        )
        .with_loader()
        .with_host_env(false, false, DARK_CI)
        .run_task(0);
        let err = format!("{:?}", result.unwrap_err());
        assert!(
            err.contains(r#"theme.testonly_pin: theme "bad": "marks.failed" must not be empty"#),
            "{err}"
        );
    }

    /// `theme.mark` draws the built-in `christmas` theme's marks, and a
    /// coding agent's run of it the built-in ones.
    #[test]
    fn christmas_marks_reach_theme_mark() {
        check(
            r#"
load("@std//theme.axl", "theme")

def _impl(ctx):
    theme.testonly_pin("christmas")
    info = theme.info()
    got = [theme.mark(v) for v in ["passed", "flagged", "failed", "cancelled"]]
    got += [info["show_icons"], info["icons"]["phase.build"]]
    want = ["🎄", "🔔", "🪨", "⛄", True, "🧸"]"#,
            false,
            DARK_CI,
        );
        let body = |want: &str| {
            format!(
                r#"
load("@std//theme.axl", "theme")

def _impl(ctx):
    got = [theme.mark("failed"), theme.mark("failed") in ctx.console.mark("failed")]
    want = [{want}]"#
            )
        };
        let vars = [("ASPECT_THEME", "christmas"), ("CLICOLOR_FORCE", "1")];
        check(&body(r#""🪨", True"#), true, &vars);
        let agent = [vars[0], vars[1], ("CLAUDECODE", "1")];
        check(&body(r#""✗", True"#), true, &agent);
    }

    #[test]
    fn a_bad_stream_fails() {
        let result = crate::test::eval(
            "def _impl(ctx):\n    return ctx.std.theme.sgr(\"error\", stream = \"tty\")\n\ncheck = task(implementation = _impl)\n",
        )
        .with_host_env(false, false, DARK_CI)
        .run_task(0);
        let err = format!("{:?}", result.unwrap_err());
        assert!(err.contains("stream must be"), "{err}");
    }
}

#[cfg(test)]
mod info_tests {
    fn check(body: &str, stderr_tty: bool, vars: &[(&str, &str)]) {
        let code = format!(
            "{body}\n    if got != want:\n        fail(\"got \" + repr(got) + \" want \" + repr(want))\n    return 0\n\ncheck = task(implementation = _impl)\n"
        );
        let result = crate::test::eval(&code)
            .with_host_env(false, stderr_tty, vars)
            .run_task(0);
        assert!(matches!(result, Ok(Some(0))), "{result:?}");
    }

    #[test]
    fn info_says_whether_the_background_is_known() {
        let body = r#"
def _impl(ctx):
    got = ctx.std.theme.info()["background"]
    want = WANT"#;
        check(
            &body.replace("WANT", "\"dark\""),
            false,
            &[("BUILDKITE", "true")],
        );
        check(
            &body.replace("WANT", "\"light\""),
            true,
            &[("TERM", "xterm-256color"), ("COLORFGBG", "0;15")],
        );
        check(
            &body.replace("WANT", "None"),
            true,
            &[("TERM", "xterm-256color")],
        );
    }

    /// `input` is a faint background in the default family, a little
    /// lighter than a dark terminal's and darker than a light one's, and
    /// bold where no background can be drawn: at 16 colours, and in `mono`
    /// (a full-screen surface under `NO_COLOR`).
    #[test]
    fn the_input_role_is_a_faint_background_else_bold() {
        check(
            r#"
def _impl(ctx):
    t = ctx.std.theme
    got = []
    for appearance, depth in [("dark", 24), ("dark", 256), ("light", 24), ("light", 256), ("dark", 16)]:
        t.testonly_pin("aspect", depth = depth, appearance = appearance)
        got.append(t.sgr("input", stream = True))
    t.testonly_pin("mono", depth = 256, appearance = "dark")
    got.append(t.sgr("input", stream = True))
    want = [
        "\x1b[48;2;52;58;68m",
        "\x1b[48;5;237m",
        "\x1b[48;2;230;233;238m",
        "\x1b[48;5;254m",
        "\x1b[1m",
        "\x1b[1m",
    ]"#,
            false,
            &[],
        );
    }

    /// A pinned theme answers the same whatever the run's environment: here
    /// one whose streams take no colour.
    #[test]
    fn a_pinned_theme_ignores_the_environment() {
        check(
            r#"
def _impl(ctx):
    t = ctx.std.theme
    before = t.sgr("label.error", stream = True)
    t.testonly_pin("colorblind", depth = 16, appearance = "light")
    got = [before, t.info()["name"], t.sgr("label.error", stream = True), t.depth(stream = True)]
    want = ["", "colorblind-light", "\x1b[1;31m", 16]"#,
            false,
            &[],
        );
    }
}
