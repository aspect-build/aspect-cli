//! The Starlark side of [`crate::console`]: reading the `Console` feature's
//! args into a resolved surface for a given [`Host`], and `ctx.console`,
//! through which AXL renders the `phase`, `progress`, `section` and `tip`
//! lines; asks which CI host the run is on, whether it opens Buildkite log
//! sections or GitHub Actions log groups, and which phases the feature shows
//! expanded or collapsed; and opens and ends GitHub Actions groups.

use std::collections::BTreeSet;
use std::sync::Arc;

use allocative::Allocative;
use derive_more::Display;
use starlark::collections::SmallMap;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::{
    NoSerialize, ProvidesStaticType, StarlarkValue, Value, ValueLike, starlark_value,
};
use starlark::{starlark_module, starlark_simple_value};

use crate::console::{
    AGENT_PRESET, Console as Surface, DEFAULT_PRESET, DeclaredPreset, Host, Overrides, Slot,
    TaskIdentity,
};

use crate::diag::Verbose;

use super::arguments::Arguments;
use super::template::json_to_minijinja;

/// Resolve the surface for `task`, which declares `own`, on `host` from the
/// `Console` feature's merged `args`.
///
/// - **Preset**, by the precedence [`crate::console`] documents: a
///   `template_preset` typed on the command line, the task's `task_presets`
///   entry, a `template_preset` set in a `config.axl`, the task's own preset
///   for the audience, else `agent` when [`Host::coding_agent`] and `full`
///   when not. A pinned task skips the config's two.
/// - **Verbose level**: the `verbose` arg typed on the command line, else
///   [`Host::verbose`] (`ASPECT_DEBUG` / `ASPECT_VERBOSE`), else the arg set
///   in a `config.axl` (not for a pinned task), else the preset's. `auto`
///   leaves it to the next, but `auto` typed on the command line also drops
///   the config's, so it skips to the preset when the environment sets none.
/// - **Log groups**: `buildkite_groups = False` turns off Buildkite's
///   sections and `github_groups = True` turns on GitHub Actions' groups; off,
///   the console lays out as in a plain log there and still knows its host.
///   `expand_groups` and `collapse_groups` name phases shown expanded or
///   collapsed whatever their `Phase.expanded` says.
/// - **Disabled feature**: the `full` layout (a pinned preset holds), the
///   environment's level, Buildkite's sections and no GitHub Actions groups,
///   whatever the layout args say, a typed `template_preset` included.
/// - **Links**: what a link to a file opens is set for the process
///   (`file_hyperlink_format`, see `crate::out::set_link_format`) whether or
///   not the feature is enabled. `config_editor` is the `console.editor` of the
///   user's `~/.aspect/config.json`, else of the repository's
///   `.aspect/config.json` (`crate::out::config_link_format`); it beats a
///   `config.axl`'s arg and loses to the command line and the environment.
///   Whether a link's URL is written beside it in Terminal.app
///   (`write_link_urls`, see [`write_link_urls`]) is set for the process the
///   same way, in the same order.
///
/// Fails on a malformed `templates`, `task_presets`, `task_templates`,
/// `verbose`, `file_hyperlink_format`, `write_link_urls`, `buildkite_groups`,
/// `github_groups`, `expand_groups` or `collapse_groups` value and on
/// everything [`Surface::resolve`] refuses. The surface carries a warning
/// for each `task_presets` / `task_templates` key that is a near miss of one
/// of `task_paths`, the command paths of the repo's tasks, except for a
/// pinned task, whose output another program copies into its own.
pub fn from_feature_args(
    args: &Arguments<'_>,
    task: TaskIdentity,
    own: &DeclaredPreset,
    host: Host,
    task_paths: &[String],
    config_editor: Option<Option<bazel::console::links::LinkFormat>>,
) -> Result<Surface, String> {
    record_link_args(args);
    crate::out::set_link_format(file_hyperlink_format(
        args,
        crate::out::env_link_format(),
        config_editor,
    )?);
    crate::out::set_write_link_urls(Some(write_link_urls(
        args,
        crate::out::env_write_link_urls(),
        crate::out::config_write_link_urls(),
    )?));
    if !args
        .get("enabled")
        .and_then(|v| v.unpack_bool())
        .unwrap_or(true)
    {
        return Ok(Surface::builtin(task, own, host));
    }
    let chosen =
        args.is_explicit_key("template_preset") || args.is_configured_key("template_preset");
    let preset = match args.get("template_preset").and_then(|v| v.unpack_str()) {
        Some(name) if chosen => name,
        _ if host.coding_agent => AGENT_PRESET,
        _ => DEFAULT_PRESET,
    };
    let mut overrides = Overrides::default();
    if args.is_explicit_key("template_preset") {
        overrides.preset_from_cli();
    } else if chosen {
        overrides.preset_from_config();
    }
    let verbose_arg = verbose(args)?;
    let level = if args.is_explicit_key("verbose") {
        verbose_arg.or(host.verbose)
    } else if own.pinned {
        host.verbose
    } else {
        host.verbose.or(verbose_arg)
    };
    if let Some(level) = level {
        overrides.set_verbose(level);
    }
    let templates = string_dict(args, "templates")?;
    blocks_error(&templates)?;
    for (slot, template) in templates {
        overrides.set(
            slot,
            string_value(template, || format!("templates[{slot:?}]"))?,
        )?;
    }
    for (task_key, name) in string_dict(args, "task_presets")? {
        overrides.set_preset_for_task(
            task_key,
            string_value(name, || format!("task_presets[{task_key:?}]"))?,
        )?;
    }
    for (task_key, block) in string_dict(args, "task_templates")? {
        let label = format!("task_templates[{task_key:?}]");
        let block = DictRef::from_value(block).ok_or_else(|| {
            format!(
                "Console {label} must be a dict of slot → template, got {}",
                block.get_type()
            )
        })?;
        for (slot, template) in block.iter() {
            let slot = slot.unpack_str().ok_or_else(|| {
                format!(
                    "Console {label} keys must be slot names, got {}",
                    slot.get_type()
                )
            })?;
            let template = string_value(template, || format!("{label}[{slot:?}]"))?;
            overrides.set_for_task(task_key, slot, template)?;
        }
    }
    let warnings = if own.pinned {
        Vec::new()
    } else {
        overrides.near_miss_warnings(task_paths)
    };
    Ok(Surface::resolve(preset, &overrides, task, own, host)?
        .with_warnings(warnings)
        .with_log_groups(
            log_groups(args, "buildkite_groups", true)?,
            log_groups(args, "github_groups", false)?,
        )
        .with_group_overrides(
            phase_ids(args, "expand_groups")?,
            phase_ids(args, "collapse_groups")?,
        )
        .with_expand_last_phase_group_on_failure(expand_last_phase_group_on_failure(args)?))
}

/// What a link to a file opens, `None` for `auto` (`LinkFormat::auto`):
/// the `file_hyperlink_format` arg typed on the command line, else `env`
/// (`ASPECT_FILE_HYPERLINK_FORMAT`, see `crate::out::env_link_format`), else
/// `config` (the `console.editor` of the user's `~/.aspect/config.json`, else of the
/// repository's `.aspect/config.json`, see `crate::out::config_link_format`),
/// else the arg a `config.axl` set, else `auto`. Fails on an invalid arg or
/// `env`; an invalid `console.editor` was warned about and reaches here as unset.
/// Records the typed and configured args (`crate::out::set_link_args`).
fn file_hyperlink_format(
    args: &Arguments<'_>,
    env: Option<Result<Option<bazel::console::links::LinkFormat>, String>>,
    config: Option<Option<bazel::console::links::LinkFormat>>,
) -> Result<Option<bazel::console::links::LinkFormat>, String> {
    let arg = || match args
        .get("file_hyperlink_format")
        .and_then(|v| v.unpack_str())
    {
        None => Ok(None),
        // One wording for a bad value wherever it is given
        // (`crate::out::parse_link_format`).
        Some(value) => crate::out::parse_link_format(value, false).map_err(|e| {
            format!(
                "Console file_hyperlink_format: {e}{}",
                crate::suggest::did_you_mean(value, crate::out::link_format_names())
            )
        }),
    };
    if args.is_explicit_key("file_hyperlink_format") {
        return arg();
    }
    if let Some(chosen) = env {
        return chosen;
    }
    match config {
        Some(chosen) => Ok(chosen),
        None => arg(),
    }
}

/// Record the `file_hyperlink_format` and `write_link_urls` args typed on
/// the command line and set by a `config.axl` (`crate::out::set_link_args`),
/// for `aspect settings show`.
fn record_link_args(args: &Arguments<'_>) {
    let text = |v: Value| v.unpack_str().map(str::to_owned);
    let typed = |key: &str| {
        args.is_explicit_key(key)
            .then(|| args.get(key).and_then(text))
            .flatten()
    };
    let configured = |key: &str| args.configured_value(key).and_then(text);
    crate::out::set_link_args(crate::out::LinkArgs {
        format_flag: typed("file_hyperlink_format"),
        format_config_axl: configured("file_hyperlink_format"),
        urls_flag: typed("write_link_urls"),
        urls_config_axl: configured("write_link_urls"),
    });
}

/// Whether a link's URL is written beside it where the terminal shows no
/// link: the `write_link_urls` arg typed on the command line, else `env`
/// (`ASPECT_WRITE_LINK_URLS`, see `crate::out::env_write_link_urls`), else
/// `config` (the user's `~/.aspect/config.json`, else the repository's
/// `.aspect/config.json`, see `crate::out::config_write_link_urls`), else
/// the arg a `config.axl` set, else `auto`: the order
/// [`file_hyperlink_format`] takes. Fails on an invalid arg or `env`; an
/// invalid `config.json` value was warned about and reaches here as unset.
fn write_link_urls(
    args: &Arguments<'_>,
    env: Option<Result<crate::out::WriteLinkUrls, String>>,
    config: Option<crate::out::WriteLinkUrls>,
) -> Result<crate::out::WriteLinkUrls, String> {
    let arg = || match args.get("write_link_urls").and_then(|v| v.unpack_str()) {
        None => Ok(crate::out::WriteLinkUrls::Auto),
        // The arg's `values` refuses any other on the command line and in a
        // config.axl; kept as a guard.
        Some(value) => crate::out::WriteLinkUrls::parse(value)
            .map_err(|e| format!("Console write_link_urls: {e}")),
    };
    if args.is_explicit_key("write_link_urls") {
        return arg();
    }
    if let Some(chosen) = env {
        return chosen;
    }
    match config {
        Some(chosen) => Ok(chosen),
        None => arg(),
    }
}

/// The boolean arg `key` (`buildkite_groups` or `github_groups`), `default`
/// when unset. Fails on a value that is not a bool, such as the string
/// `"false"`.
fn log_groups(args: &Arguments<'_>, key: &str, default: bool) -> Result<bool, String> {
    let Some(value) = args.get(key).filter(|v| !v.is_none()) else {
        return Ok(default);
    };
    value.unpack_bool().ok_or_else(|| {
        format!(
            "Console {key} must be True or False, got {}",
            value.to_repr()
        )
    })
}

/// The list arg `key` (`expand_groups` or `collapse_groups`): phase ids, an
/// item's comma-separated ids each on its own, trimmed, blanks left out.
/// Fails on a value that is not a list of strings.
fn phase_ids(args: &Arguments<'_>, key: &str) -> Result<BTreeSet<String>, String> {
    let Some(value) = args.get(key).filter(|v| !v.is_none()) else {
        return Ok(BTreeSet::new());
    };
    let wrong = |got: String| format!("Console {key} must be a list of phase ids, got {got}");
    let list = ListRef::from_value(value).ok_or_else(|| wrong(value.get_type().to_owned()))?;
    let mut ids = BTreeSet::new();
    for item in list.iter() {
        let text = item.unpack_str().ok_or_else(|| wrong(item.to_repr()))?;
        ids.extend(
            text.split(',')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
        );
    }
    Ok(ids)
}

/// The `expand_last_phase_group_on_failure` arg: `None` for `auto` or unset, so the
/// host decides ([`crate::console::Console::expand_last_phase_group_on_failure`]).
/// The CLI and `config.axl` give `"auto"`, `"true"` or `"false"`; a bool is
/// accepted for callers that insert into `Arguments` directly.
fn expand_last_phase_group_on_failure(args: &Arguments<'_>) -> Result<Option<bool>, String> {
    let key = "expand_last_phase_group_on_failure";
    let Some(value) = args.get(key).filter(|v| !v.is_none()) else {
        return Ok(None);
    };
    if let Some(on) = value.unpack_bool() {
        return Ok(Some(on));
    }
    match value.unpack_str() {
        Some("auto") => Ok(None),
        Some("true") => Ok(Some(true)),
        Some("false") => Ok(Some(false)),
        given => Err(format!(
            "Console {key} must be \"auto\", \"true\", \"false\" or a bool, got {}{}",
            value.to_repr(),
            given
                .map(|g| crate::suggest::did_you_mean(g, ["auto", "true", "false"]))
                .unwrap_or_default()
        )),
    }
}

/// Set what links to files open, and whether their URLs are written out,
/// for the process from the `Console` feature's merged `args`, as
/// [`from_feature_args`] does, and nothing else: for a task whose console is
/// not the feature's (an internal task's `bare` one). An arg or env value
/// that cannot be used falls back to what the environment and `config.json`
/// say, quietly.
pub fn set_links_only(
    args: &Arguments<'_>,
    config_editor: Option<Option<bazel::console::links::LinkFormat>>,
) {
    record_link_args(args);
    crate::out::set_link_format(link_format_or_unconfigured(
        args,
        crate::out::env_link_format(),
        config_editor,
    ));
    crate::out::set_write_link_urls(
        write_link_urls(
            args,
            crate::out::env_write_link_urls(),
            crate::out::config_write_link_urls(),
        )
        .ok(),
    );
}

/// [`file_hyperlink_format`], else, when that cannot be used, what the
/// environment and `config.json` say (`crate::out::unconfigured_link_format`).
fn link_format_or_unconfigured(
    args: &Arguments<'_>,
    env: Option<Result<Option<bazel::console::links::LinkFormat>, String>>,
    config_editor: Option<Option<bazel::console::links::LinkFormat>>,
) -> Option<bazel::console::links::LinkFormat> {
    file_hyperlink_format(args, env, config_editor.clone())
        .unwrap_or_else(|_| crate::out::unconfigured_link_format(config_editor))
}

/// The `verbose` arg: `None` for `auto` or unset, so the preset decides.
/// The CLI and `config.axl` give a string; a bool is accepted for callers
/// that insert into `Arguments` directly.
fn verbose(args: &Arguments<'_>) -> Result<Option<Verbose>, String> {
    let Some(value) = args.get("verbose").filter(|v| !v.is_none()) else {
        return Ok(None);
    };
    if let Some(show) = value.unpack_bool() {
        return Ok(Some(if show { Verbose::On } else { Verbose::Off }));
    }
    let given = value.unpack_str();
    given
        .and_then(|name| Verbose::parse(name).ok())
        .ok_or_else(|| {
            format!(
                "Console verbose must be \"auto\", \"true\", \"false\", \"debug\" or a bool, got {}{}",
                value.to_repr(),
                given
                    .map(|g| crate::suggest::did_you_mean(g, Verbose::NAMES))
                    .unwrap_or_default()
            )
        })
}

/// Refuse the blocks in `templates` (dict values keyed by a task rather than a
/// slot) with one error spelling out the `task_templates` that replaces them.
/// Values are elided, and entries sorted by key, as on the CI surfaces.
fn blocks_error(templates: &[(&str, Value<'_>)]) -> Result<(), String> {
    let is_block = |(key, value): &&(&str, Value<'_>)| {
        Slot::from_name(key).is_none() && DictRef::from_value(*value).is_some()
    };
    let mut blocks: Vec<_> = templates.iter().filter(is_block).collect();
    blocks.sort_by_key(|(key, _)| *key);
    if blocks.is_empty() {
        return Ok(());
    }
    let elided = |keys: Vec<String>| {
        keys.iter()
            .map(|k| format!("{k:?}: ..."))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let slots = Slot::ALL.map(Slot::name).join(", ");
    let mut lines = vec![format!(
        "Console templates takes slot keys only ({slots}); a block keyed by a task goes in \
         `task_templates`, keyed by task. For this config:"
    )];
    let mut flat: Vec<String> = templates
        .iter()
        .filter(|entry| !is_block(entry))
        .map(|(key, _)| (*key).to_owned())
        .collect();
    flat.sort();
    if !flat.is_empty() {
        lines.push(format!("    templates = {{{}}}", elided(flat)));
    }
    lines.push("    task_templates = {".to_owned());
    for (task, block) in blocks {
        let block = DictRef::from_value(*block).expect("a block is a dict");
        let mut slots: Vec<String> = block
            .keys()
            .map(|slot| {
                slot.unpack_str()
                    .map_or_else(|| slot.to_repr(), str::to_owned)
            })
            .collect();
        slots.sort();
        lines.push(format!("        {task:?}: {{{}}},", elided(slots)));
    }
    lines.push("    }".to_owned());
    Err(lines.join("\n"))
}

/// The string-keyed entries of the dict arg `name`; none while it is unset,
/// since `args.custom` reaches the runtime as `None` until a config sets it.
fn string_dict<'v>(args: &Arguments<'v>, name: &str) -> Result<Vec<(&'v str, Value<'v>)>, String> {
    let Some(value) = args.get(name).filter(|v| !v.is_none()) else {
        return Ok(Vec::new());
    };
    let dict = DictRef::from_value(value)
        .ok_or_else(|| format!("Console {name} must be a dict, got {}", value.get_type()))?;
    dict.iter()
        .map(|(key, entry)| {
            let key = key.unpack_str().ok_or_else(|| {
                format!(
                    "Console {name} keys must be strings, got {}",
                    key.get_type()
                )
            })?;
            Ok((key, entry))
        })
        .collect()
}

/// `value` as a string, or an error naming it by `label`.
fn string_value(value: Value<'_>, label: impl FnOnce() -> String) -> Result<String, String> {
    value.unpack_str().map(str::to_owned).ok_or_else(|| {
        format!(
            "Console {} must be a string, got {}",
            label(),
            value.get_type()
        )
    })
}

/// `ctx.console`: the surface resolved for this run.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("<Console>")]
pub struct Console(#[allocative(skip)] pub Arc<Surface>);

#[starlark_value(type = "Console")]
impl<'v> StarlarkValue<'v> for Console {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("console_methods", console_methods);
        Some(RES.methods())
    }
}

starlark_simple_value!(Console);

#[starlark_module]
fn console_methods(registry: &mut MethodsBuilder) {
    /// The preset this task renders with (`full`, `emoji`, `compact`,
    /// `agent`, `answer` or `bare`), by the precedence the `Console`
    /// feature documents: `template_preset` typed on the command line, the
    /// task's `task_presets` entry, `template_preset` set in a `config.axl`,
    /// the preset the task declares (`task(console_template_preset = ...)`), else
    /// `agent` under a coding agent and `full` otherwise. For task output
    /// that should follow it.
    #[starlark(attribute)]
    fn template_preset<'v>(this: Value<'v>) -> anyhow::Result<&'static str> {
        Ok(downcast(this)?.0.preset())
    }

    /// A line's lead: the icon named `name` ([`crate::console::ICONS`]) and a space under
    /// the `emoji` preset, the one `template_preset` names, and under every
    /// other but `agent` when the theme sets `show_icons`; `""` elsewhere,
    /// so a line reads the same less its icon:
    ///
    /// ```python
    /// print(ctx.console.icon("lint") + "Linters (2): ruff, shellcheck")
    /// ```
    ///
    /// Names: `task` (🎬, the task's header), `lint` (🧹, the linters that ran),
    /// `release` (📦, a release's details), `dependency` (📐, a dependency
    /// added), `fix` (🛠️, commands that fix what failed), `reproduce` (🔁,
    /// commands that reproduce the run), `day` (none unless a theme sets one,
    /// the full-screen console's day dividers'), `tip` (none unless a theme
    /// sets one, a tip's first line's). The theme's `icons` replace
    /// them by name, and `""` there hides one.
    /// An unknown name fails, naming the near miss.
    fn icon<'v>(this: Value<'v>, #[starlark(require = pos)] name: &str) -> anyhow::Result<String> {
        downcast(this)?
            .0
            .icon(name)
            .map_err(|e| anyhow::anyhow!("console.icon: {e}"))
    }

    /// The mark of a `verdict` (`passed`, `flagged`, `failed` or
    /// `cancelled`): `✓`, `✓`, `✗` or `■`, or the theme's `marks`, in the
    /// theme's `verdict.success`, `verdict.failure` or `verdict.cancelled`
    /// role when stderr takes colour.
    /// The same under every preset, as the presets' own verdicts draw it, for
    /// a task line that reports a pass or a failure:
    ///
    /// ```python
    /// print(ctx.console.mark("passed") + " All BUILD files are up to date.")
    /// ```
    ///
    /// Any other verdict fails, naming the near miss.
    fn mark<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] verdict: &str,
    ) -> anyhow::Result<String> {
        downcast(this)?
            .0
            .mark(verdict)
            .map_err(|e| anyhow::anyhow!("console.mark: {e}"))
    }

    /// Whether the layout prints a closing verdict for a run that ended with
    /// `conclusion`, a `TaskConclusion`: under `full` always, under `answer`
    /// only when it did not pass, under `bare` never. For a post-task hook
    /// that prints a line around every task and should leave it out where
    /// the layout leaves the verdict out.
    fn shows_verdict<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] conclusion: Value<'v>,
    ) -> anyhow::Result<bool> {
        let conclusion = conclusion
            .downcast_ref::<crate::engine::task_info::TaskConclusion>()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "console.shows_verdict: expected a TaskConclusion, got {}",
                    conclusion.get_type()
                )
            })?;
        Ok(downcast(this)?.0.shows_verdict(
            conclusion.verdict(),
            conclusion.cancelled,
            conclusion.exit_code,
        ))
    }

    /// Whether this run is on Buildkite (`BUILDKITE` set), resolved once for
    /// the run, whether or not the console opens log sections there.
    #[starlark(attribute)]
    fn buildkite<'v>(this: Value<'v>) -> anyhow::Result<bool> {
        Ok(downcast(this)?.0.buildkite())
    }

    /// Whether the console opens Buildkite log sections (`--- <title>`): on
    /// Buildkite, unless the `Console` feature's `buildkite_groups` is
    /// `False`. The value the templates see as `buildkite`. Ask it, not `buildkite`, before printing
    /// a section header of your own.
    #[starlark(attribute)]
    fn buildkite_groups<'v>(this: Value<'v>) -> anyhow::Result<bool> {
        Ok(downcast(this)?.0.buildkite_groups())
    }

    /// Whether this run is on GitHub Actions (`GITHUB_ACTIONS` set),
    /// resolved once for the run, whether or not the console opens log groups
    /// there.
    #[starlark(attribute)]
    fn github_actions<'v>(this: Value<'v>) -> anyhow::Result<bool> {
        Ok(downcast(this)?.0.github_actions())
    }

    /// Whether a task's phases that show collapsed each open a GitHub Actions
    /// log group (`::group::<title>`): on GitHub Actions where the `Console`
    /// feature's `github_groups` is `True`.
    #[starlark(attribute)]
    fn github_groups<'v>(this: Value<'v>) -> anyhow::Result<bool> {
        Ok(downcast(this)?.0.github_groups())
    }

    /// The phase ids the `Console` feature's `expand_groups` names, shown
    /// expanded whatever their `Phase.expanded` says: an expanded section on
    /// Buildkite, no group on GitHub Actions.
    #[starlark(attribute)]
    fn expand_groups<'v>(this: Value<'v>) -> anyhow::Result<Vec<String>> {
        Ok(downcast(this)?.0.expand_groups().iter().cloned().collect())
    }

    /// The phase ids the `Console` feature's `collapse_groups` names, shown
    /// collapsed whatever their `Phase.expanded` or `expand_groups` says: a
    /// collapsed section on Buildkite, a group on GitHub Actions.
    #[starlark(attribute)]
    fn collapse_groups<'v>(this: Value<'v>) -> anyhow::Result<Vec<String>> {
        Ok(downcast(this)?
            .0
            .collapse_groups()
            .iter()
            .cloned()
            .collect())
    }

    /// Open a log group, folded unless `folded = False`, titled by exactly
    /// what the `phase` or `section` slot renders with the kwargs, and return
    /// whether it opened (or continues), so what follows prints in it; a slot
    /// that renders blank opens nothing. On Buildkite a `---` or `+++`
    /// section; on GitHub Actions, where `github_groups` is on, a folded group
    /// opens `::group::<title>` (rendered with `group_title` and
    /// `github_group_title` true, its escapes dropped) and a shown one ends
    /// the open group, printing nothing. One
    /// group is open at a time, each running to the next; a group of the same
    /// `id` (a phase's name), `title` and `text` still open is kept. Nothing
    /// opens elsewhere, or once the task's own code has ended: what prints
    /// after it is in the runtime's outcome group.
    fn open_group<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] slot: &str,
        #[starlark(require = named, default = true)] folded: bool,
        #[starlark(require = named, default = "")] id: &str,
        #[starlark(kwargs)] context: SmallMap<String, Value<'v>>,
    ) -> anyhow::Result<bool> {
        let console = downcast(this)?;
        let slot = match slot {
            "phase" => Slot::Phase,
            "section" => Slot::Section,
            _ => anyhow::bail!(
                "console.open_group: a group is titled by the `phase` or `section` slot, not {slot:?}"
            ),
        };
        let context = kwargs_context(context)?;
        Ok(console.0.open_group(slot, folded, id, context))
    }

    /// `file` relative to the checkout, as `github_annotation` names it:
    /// a relative `file` as given, an absolute one relative to
    /// `GITHUB_WORKSPACE` when that is set, else to the git toplevel holding
    /// it. `None` for a file outside the checkout, which an annotation could
    /// not be placed at.
    fn checkout_path<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] file: &str,
    ) -> anyhow::Result<starlark::values::none::NoneOr<String>> {
        Ok(match crate::console::checkout_path(file) {
            Some(path) => starlark::values::none::NoneOr::Other(path),
            None => starlark::values::none::NoneOr::None,
        })
    }

    /// GitHub Actions only: annotate the run with the workflow command
    /// `::<level>::<message>`, which the run's summary lists, with `level` one
    /// of `error`, `warning` or `notice`, placed at line `line` of `file`
    /// when `file` is given: relative to the checkout, or absolute, made
    /// relative to `GITHUB_WORKSPACE` when that is set, else to the git
    /// toplevel holding it, and left out when outside. Written to the
    /// terminal on a line of its own and never to the task's history, so a
    /// replayed history does not annotate again. Does nothing anywhere else,
    /// Buildkite included (it is not `buildkite-agent annotate`), so print the
    /// message itself as well.
    fn github_annotation<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] level: &str,
        #[starlark(require = pos)] message: &str,
        #[starlark(require = named, default = "")] file: &str,
        #[starlark(require = named, default = 0)] line: u32,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        if !matches!(level, "error" | "warning" | "notice") {
            anyhow::bail!(
                "console.github_annotation: level must be \"error\", \"warning\" or \"notice\", not {level:?}"
            );
        }
        downcast(this)?
            .0
            .github_annotation(level, message, file, line as usize);
        Ok(starlark::values::none::NoneType)
    }

    /// Render one slot (`banner`, `header`, `phase`, `progress`, `verdict`,
    /// `outcome`, `section` or `tip`) with the kwargs as its context. Returns
    /// `""` when the layout leaves the slot blank; print nothing then, and
    /// open no log group for it. Where Buildkite sections open
    /// (`buildkite_groups`) a section slot's (`header`, `phase`, `outcome`,
    /// `section`) leading whitespace is dropped, as its text titles one.
    fn render<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] slot: &str,
        #[starlark(kwargs)] context: SmallMap<String, Value<'v>>,
    ) -> anyhow::Result<String> {
        let console = downcast(this)?;
        let slot = Slot::from_name(slot).ok_or_else(|| {
            anyhow::anyhow!(
                "console.render: unknown slot {slot:?}{}",
                crate::suggest::did_you_mean(slot, Slot::ALL.map(Slot::name))
            )
        })?;
        Ok(console.0.render(slot, kwargs_context(context)?))
    }
}

/// A slot's template context from Starlark kwargs.
fn kwargs_context(context: SmallMap<String, Value<'_>>) -> anyhow::Result<minijinja::Value> {
    let mut json = serde_json::Map::new();
    for (k, v) in context {
        json.insert(k, v.to_json_value()?);
    }
    Ok(json_to_minijinja(&serde_json::Value::Object(json)))
}

fn downcast(this: Value<'_>) -> anyhow::Result<&Console> {
    this.downcast_ref::<Console>()
        .ok_or_else(|| anyhow::anyhow!("receiver is not a Console"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bazel::console::links::LinkFormat;

    fn task() -> TaskIdentity {
        TaskIdentity {
            kind: "check".into(),
            name: "check".into(),
            path: "check".into(),
            ..Default::default()
        }
    }

    /// Resolve a surface from the snippet's `templates`, `task_presets` and
    /// `task_templates` bindings (each `None` when unset), then render `slot`
    /// with `text = "x"`.
    fn render(code: &str, slot: Slot) -> Result<String, String> {
        render_as(code, slot, &task())
    }

    /// [`render`] for the task `who`.
    fn render_as(code: &str, slot: Slot, who: &TaskIdentity) -> Result<String, String> {
        let code = format!(
            r#"templates = None
task_presets = None
task_templates = None
{code}
args = {{"templates": templates, "task_presets": task_presets, "task_templates": task_templates}}"#
        );
        crate::test::eval(&code).with_value("args", |bound| {
            let args = Arguments::new();
            for (name, value) in DictRef::from_value(bound).unwrap().iter() {
                args.insert(name.unpack_str().unwrap().into(), value);
            }
            let surface = from_feature_args(
                &args,
                who.clone(),
                &DeclaredPreset::default(),
                Host::default(),
                &[],
                None,
            )?;
            Ok(surface.render(slot, minijinja::context! { text => "x" }))
        })
    }

    /// `aspect auth status`, by kind and command path.
    fn auth_status() -> TaskIdentity {
        TaskIdentity {
            kind: "status".into(),
            group: vec!["auth".into()],
            name: "status".into(),
            path: "auth status".into(),
        }
    }

    /// A pinned task takes no `verbose` level from a `config.axl` (the
    /// environment's and a typed one still apply) and no warning about a
    /// config's near-miss task key, as another program copies its output.
    #[test]
    fn a_pinned_task_takes_no_config_verbose_or_near_miss_warning() {
        let pinned = DeclaredPreset {
            human: Some("bare".into()),
            agent: Some("bare".into()),
            pinned: true,
        };
        let resolve = |own: &DeclaredPreset, typed_verbose: bool, host: Host| {
            crate::test::eval(r#"v = "debug""#).with_value("v", |v| {
                let args = Arguments::new();
                args.insert("verbose".into(), v);
                if typed_verbose {
                    args.mark_explicit("verbose".into());
                } else {
                    args.mark_configured("verbose".into());
                }
                let surface = from_feature_args(
                    &args,
                    auth_status(),
                    own,
                    host,
                    &["auth status".to_owned()],
                    None,
                )
                .unwrap();
                surface.verbosity()
            })
        };
        assert_eq!(
            resolve(&DeclaredPreset::default(), false, Host::default()),
            Verbose::Debug
        );
        assert_eq!(
            resolve(&pinned, false, Host::default()),
            Verbose::Off,
            "the preset's"
        );
        assert_eq!(
            resolve(&pinned, true, Host::default()),
            Verbose::Debug,
            "typed"
        );
        let env = Host {
            verbose: Some(Verbose::On),
            ..Host::default()
        };
        assert_eq!(
            resolve(&pinned, false, env),
            Verbose::On,
            "the environment's"
        );

        let warnings = |own: &DeclaredPreset| {
            crate::test::eval(r#"v = {"auth statsu": "full"}"#).with_value("v", |v| {
                let args = Arguments::new();
                args.insert("task_presets".into(), v);
                from_feature_args(
                    &args,
                    auth_status(),
                    own,
                    Host::default(),
                    &["auth status".to_owned()],
                    None,
                )
                .unwrap()
                .warnings()
                .len()
            })
        };
        assert_eq!(warnings(&DeclaredPreset::default()), 1);
        assert_eq!(warnings(&pinned), 0);
    }

    /// A disabled feature sets aside a `template_preset`, typed or set in a
    /// config, for the `full` layout.
    #[test]
    fn a_disabled_feature_sets_aside_any_preset() {
        let resolve =
            |typed_enabled: bool, typed_preset: bool| {
                crate::test::eval(r#"v = {"enabled": False, "template_preset": "compact"}"#)
                    .with_value("v", |v| {
                        let args = Arguments::new();
                        for (name, value) in DictRef::from_value(v).unwrap().iter() {
                            args.insert(name.unpack_str().unwrap().into(), value);
                        }
                        if typed_enabled {
                            args.mark_explicit("enabled".into());
                        }
                        if typed_preset {
                            args.mark_explicit("template_preset".into());
                        } else {
                            args.mark_configured("template_preset".into());
                        }
                        from_feature_args(
                            &args,
                            auth_status(),
                            &DeclaredPreset::default(),
                            Host::default(),
                            &[],
                            None,
                        )
                        .map(|s| s.preset())
                    })
            };
        for (typed_enabled, typed_preset) in [(true, true), (true, false), (false, true)] {
            assert_eq!(
                resolve(typed_enabled, typed_preset),
                Ok("full"),
                "{typed_enabled} {typed_preset}"
            );
        }
    }

    /// The preset a task renders with, highest first: a `template_preset`
    /// typed on the command line, its `task_presets` entry, a
    /// `template_preset` set in a `config.axl`, the preset it declares for
    /// the audience, the audience's default. `templates` apply unless the
    /// preset is its `task_presets` entry or its own; `task_templates`
    /// always do.
    #[test]
    fn a_task_preset_takes_its_place_in_the_precedence() {
        let declared = |human: &str, agent: &str, pinned: bool| DeclaredPreset {
            human: (!human.is_empty()).then(|| human.to_owned()),
            agent: (!agent.is_empty()).then(|| agent.to_owned()),
            pinned,
        };
        let answer = declared("answer", "", false);
        let resolve = |code: &str, typed: bool, own: &DeclaredPreset, agent: bool| -> String {
            let code = format!(
                r#"template_preset = None
templates = None
task_presets = None
task_templates = None
{code}
args = {{"template_preset": template_preset, "templates": templates, "task_presets": task_presets, "task_templates": task_templates}}"#
            );
            crate::test::eval(&code).with_value("args", |bound| {
                let args = Arguments::new();
                for (name, value) in DictRef::from_value(bound).unwrap().iter() {
                    let name = name.unpack_str().unwrap();
                    if value.is_none() {
                        continue;
                    }
                    args.insert(name.into(), value);
                    if name == "template_preset" {
                        if typed {
                            args.mark_explicit(name.into());
                        } else {
                            args.mark_configured(name.into());
                        }
                    }
                }
                let host = Host {
                    coding_agent: agent,
                    ..Host::default()
                };
                let surface =
                    from_feature_args(&args, auth_status(), own, host, &[], None).unwrap();
                let header = surface.render(Slot::Header, minijinja::context! { label => "L" });
                format!("{}|{}", surface.preset(), header)
            })
        };
        // 5, 4: the default, then the declared preset over it.
        assert_eq!(
            resolve("", false, &declared("", "", false), false),
            "full|▸ Running L"
        );
        assert_eq!(resolve("", false, &declared("", "", false), true), "agent|");
        assert_eq!(resolve("", false, &answer, false), "answer|");
        assert_eq!(
            resolve("", false, &answer, true),
            "agent|",
            "an audience left out"
        );
        // `templates` do not apply over a declared preset; `task_templates` do.
        assert_eq!(
            resolve(r#"templates = {"header": "T"}"#, false, &answer, false),
            "answer|"
        );
        assert_eq!(
            resolve(
                r#"task_templates = {"status": {"header": "K"}}"#,
                false,
                &answer,
                false
            ),
            "answer|K"
        );
        // 3: a config's preset beats the declared one, with its templates.
        assert_eq!(
            resolve(
                r#"template_preset = "compact"
templates = {"header": "T"}"#,
                false,
                &answer,
                false
            ),
            "compact|T"
        );
        // 2: `task_presets` beats the declared preset alone, and a config's
        // preset with it.
        assert_eq!(
            resolve(
                r#"task_presets = {"auth status": "emoji"}"#,
                false,
                &answer,
                false
            ),
            "emoji|▸ 🎬 Running L"
        );
        assert_eq!(
            resolve(
                r#"template_preset = "compact"
task_presets = {"auth status": "emoji"}"#,
                false,
                &answer,
                false
            ),
            "emoji|▸ 🎬 Running L"
        );
        // 1: a typed preset beats everything.
        assert_eq!(
            resolve(
                r#"template_preset = "full"
task_presets = {"status": "emoji"}"#,
                true,
                &answer,
                false
            ),
            "full|▸ Running L"
        );
        // A pinned preset: none of the config's layout settings apply; a typed preset does.
        let pinned = declared("bare", "bare", true);
        let config = r#"template_preset = "compact"
templates = {"header": "T"}
task_presets = {"status": "full"}
task_templates = {"auth status": {"header": "K"}}"#;
        assert_eq!(resolve(config, false, &pinned, false), "bare|");
        assert_eq!(resolve(config, false, &pinned, true), "bare|");
        assert_eq!(
            resolve(r#"template_preset = "full""#, true, &pinned, false),
            "full|▸ Running L"
        );
    }

    #[test]
    fn templates_then_task_templates() {
        let code = r#"templates = {"progress": "flat {{ text }}"}
task_templates = {"check": {"progress": "check {{ text }}"}}"#;
        assert_eq!(render(code, Slot::Progress).unwrap(), "check x");
        let code = r#"templates = {"progress": "flat {{ text }}"}"#;
        assert_eq!(render(code, Slot::Progress).unwrap(), "flat x");
    }

    #[test]
    fn a_task_preset_leaves_out_templates() {
        let code = r#"templates = {"progress": "flat"}
task_presets = {"check": "bare"}"#;
        assert_eq!(render(code, Slot::Progress).unwrap(), "");
        let code = r#"task_presets = {"check": "bare"}
task_templates = {"check": {"progress": "mine"}}"#;
        assert_eq!(render(code, Slot::Progress).unwrap(), "mine");
    }

    #[test]
    fn unset_templates_keep_the_preset() {
        assert_eq!(render("", Slot::Progress).unwrap(), "▹ x");
    }

    #[test]
    fn a_malformed_value_is_refused() {
        for (code, expected) in [
            ("templates = [1]", "templates must be a dict, got list"),
            (
                "task_presets = [1]",
                "task_presets must be a dict, got list",
            ),
            (
                "templates = {1: \"x\"}",
                "templates keys must be strings, got int",
            ),
            (
                r#"templates = {"progress": 1}"#,
                r#"templates["progress"] must be a string, got int"#,
            ),
            (
                r#"templates = {"lint": {"verdict": "v", "header": "h"}, "verdict": "V", "check": {"progress": "x"}}"#,
                "Console templates takes slot keys only (banner, header, phase, progress, verdict, outcome, section, tip); \
                 a block keyed by a task goes in `task_templates`, keyed by task. For this config:\n    \
                 templates = {\"verdict\": ...}\n    task_templates = {\n        \
                 \"check\": {\"progress\": ...},\n        \"lint\": {\"header\": ..., \"verdict\": ...},\n    }",
            ),
            (
                r#"templates = {"verdict": {"x": "y"}}"#,
                r#"templates["verdict"] must be a string, got dict"#,
            ),
            (
                r#"task_presets = {"verdict": "bare"}"#,
                r#"task_presets["verdict"] names a slot"#,
            ),
            (
                r#"templates = {"verdcit": "x"}"#,
                r#"templates: "verdcit" is not a slot"#,
            ),
            (
                r#"task_presets = {"check": "loud"}"#,
                r#"task_presets["check"]: unknown template preset "loud""#,
            ),
            (
                r#"task_presets = {"check": 1}"#,
                r#"task_presets["check"] must be a string, got int"#,
            ),
            (
                r#"task_templates = {"check": 1}"#,
                r#"task_templates["check"] must be a dict of slot → template, got int"#,
            ),
            (
                r#"task_templates = {"check": {"progress": 1}}"#,
                r#"task_templates["check"]["progress"] must be a string, got int"#,
            ),
            (
                r#"task_templates = {"check": {"verdcit": "x"}}"#,
                r#"task_templates["check"]: "verdcit" is not a slot"#,
            ),
        ] {
            let err = render(code, Slot::Progress).unwrap_err();
            assert!(err.contains(expected), "{code}: {err}");
        }
    }

    /// `buildkite_groups = False` turns Buildkite's sections off; GitHub's
    /// groups are off until `github_groups = True`. Either way the surface
    /// still knows its host, and Buildkite's log never gets GitHub's groups.
    /// `expand_groups` / `collapse_groups` keep their phase ids, an item's
    /// comma-separated ones each on its own, trimmed and without blanks. A
    /// value of the wrong kind fails.
    #[test]
    fn log_groups_follow_the_host_and_the_feature() {
        let buildkite = Host {
            buildkite: true,
            ..Host::default()
        };
        let github = Host {
            github_actions: true,
            ..Host::default()
        };
        let both = Host {
            buildkite: true,
            github_actions: true,
            ..Host::default()
        };
        let surface = |host: Host, code: &str| {
            crate::test::eval(&format!("args = {{{code}}}")).with_value("args", |bound| {
                let args = Arguments::new();
                for (name, value) in DictRef::from_value(bound).unwrap().iter() {
                    args.insert(name.unpack_str().unwrap().into(), value);
                }
                from_feature_args(&args, task(), &DeclaredPreset::default(), host, &[], None)
            })
        };
        assert!(surface(buildkite, "").unwrap().buildkite_groups());
        let off = surface(buildkite, r#""buildkite_groups": False"#).unwrap();
        assert!(!off.buildkite_groups() && off.buildkite());
        let unset = surface(github, "").unwrap();
        assert!(
            !unset.github_groups() && unset.github_actions(),
            "off by default"
        );
        assert!(
            surface(github, r#""github_groups": True"#)
                .unwrap()
                .github_groups()
        );
        let s = surface(both, r#""github_groups": True"#).unwrap();
        assert!(
            !s.github_groups() && s.github_actions(),
            "never on Buildkite"
        );
        let s = surface(
            github,
            r#""expand_groups": [" setup ", "", "diff, apply"], "collapse_groups": ["build"]"#,
        )
        .unwrap();
        assert_eq!(
            s.expand_groups().iter().collect::<Vec<_>>(),
            ["apply", "diff", "setup"]
        );
        assert_eq!(s.collapse_groups().iter().collect::<Vec<_>>(), ["build"]);
        // `auto` expands the last group on failure on Buildkite only; `true`
        // and `false` set both hosts.
        assert!(
            surface(buildkite, "")
                .unwrap()
                .expand_last_phase_group_on_failure()
        );
        assert!(
            !surface(github, "")
                .unwrap()
                .expand_last_phase_group_on_failure()
        );
        let key = r#""expand_last_phase_group_on_failure""#;
        for (host, value, want) in [
            (buildkite, r#""auto""#, true),
            (github, r#""auto""#, false),
            (github, r#""true""#, true),
            (buildkite, r#""false""#, false),
            (github, "True", true),
        ] {
            let s = surface(host, &format!("{key}: {value}")).unwrap();
            assert_eq!(s.expand_last_phase_group_on_failure(), want, "{value}");
        }
        let wrong = surface(github, &format!(r#"{key}: "yes""#)).unwrap_err();
        assert!(
            wrong.contains(r#"expand_last_phase_group_on_failure must be "auto", "true", "false""#),
            "{wrong}"
        );
        for (code, want) in [
            (
                r#""github_groups": "on""#,
                "github_groups must be True or False",
            ),
            (
                r#""buildkite_groups": "false""#,
                "buildkite_groups must be True or False",
            ),
            (
                r#""expand_groups": "build""#,
                "expand_groups must be a list of phase ids",
            ),
            (
                r#""collapse_groups": [1]"#,
                "collapse_groups must be a list of phase ids",
            ),
        ] {
            let err = surface(github, code).unwrap_err();
            assert!(err.contains(want), "{code}: {err}");
        }
    }

    #[test]
    fn a_disabled_feature_or_unset_preset_gives_full() {
        crate::test::eval("enabled = False").with_value("enabled", |enabled| {
            let args = Arguments::new();
            args.insert("enabled".into(), enabled);
            let surface = from_feature_args(
                &args,
                task(),
                &DeclaredPreset::default(),
                Host::default(),
                &[],
                None,
            )
            .unwrap();
            assert_eq!(surface.preset(), "full");
        });
        let surface = from_feature_args(
            &Arguments::new(),
            task(),
            &DeclaredPreset::default(),
            Host::default(),
            &[],
            None,
        )
        .unwrap();
        assert_eq!(surface.preset(), DEFAULT_PRESET);
    }

    /// Resolve with `template_preset` bound to `preset`, marked as `source`
    /// set it (`"cli"`, `"config"`, or `""` for the schema default), plus
    /// `extra` bindings.
    fn resolve_with(
        preset: &str,
        source: &str,
        extra: &str,
        coding_agent: bool,
    ) -> Result<Surface, String> {
        resolve_on(preset, source, extra, "cli", coding_agent, None)
    }

    /// [`resolve_with`], with `verbose` marked as `verbose_source` set it
    /// (as `source` does for `template_preset`) and `env` as the
    /// environment's verbose level.
    fn resolve_on(
        preset: &str,
        source: &str,
        extra: &str,
        verbose_source: &str,
        coding_agent: bool,
        env: Option<Verbose>,
    ) -> Result<Surface, String> {
        let code = format!(
            "verbose = None\n{extra}\nargs = {{\"template_preset\": {preset:?}, \"verbose\": verbose}}"
        );
        crate::test::eval(&code).with_value("args", |bound| {
            let args = Arguments::new();
            for (name, value) in DictRef::from_value(bound).unwrap().iter() {
                args.insert(name.unpack_str().unwrap().into(), value);
            }
            for (key, source) in [("template_preset", source), ("verbose", verbose_source)] {
                match source {
                    "cli" => args.mark_explicit(key.into()),
                    "config" => args.mark_configured(key.into()),
                    _ => {}
                }
            }
            let host = Host {
                coding_agent,
                verbose: env,
                ..Host::default()
            };
            from_feature_args(&args, task(), &DeclaredPreset::default(), host, &[], None)
        })
    }

    #[test]
    fn a_coding_agent_gets_agent_unless_a_preset_was_chosen() {
        let preset = |name, source, agent| resolve_with(name, source, "", agent).unwrap().preset();
        assert_eq!(preset("full", "", true), "agent");
        assert_eq!(preset("full", "", false), "full");
        assert_eq!(
            preset("full", "config", true),
            "full",
            "config beats detection"
        );
        assert_eq!(
            preset("emoji", "cli", true),
            "emoji",
            "the CLI beats detection"
        );
        assert_eq!(preset("compact", "config", false), "compact");
    }

    #[test]
    fn verbose_overrides_the_preset() {
        let shown = |extra, preset| resolve_with(preset, "cli", extra, false).unwrap().verbose();
        assert!(shown("", "full"));
        assert!(!shown("", "agent"));
        assert!(!shown(r#"verbose = "auto""#, "compact"));
        assert!(shown(r#"verbose = "true""#, "compact"));
        assert!(shown("verbose = True", "bare"));
        assert!(!shown(r#"verbose = "false""#, "full"));
        assert!(!shown("verbose = False", "emoji"));
        let err = resolve_with("full", "cli", "verbose = 1", false).unwrap_err();
        assert!(err.contains("verbose must be"), "{err}");
        let err = resolve_with("full", "cli", r#"verbose = "ture""#, false).unwrap_err();
        assert!(
            err.ends_with(r#"got "ture"; did you mean "true"?"#),
            "{err}"
        );
        let err = resolve_with("full", "cli", r#"verbose = "debgu""#, false).unwrap_err();
        assert!(
            err.ends_with(r#"got "debgu"; did you mean "debug"?"#),
            "{err}"
        );
    }

    #[test]
    fn verbose_takes_the_command_line_then_the_environment_then_config() {
        let level = |extra, source, env| {
            resolve_on("full", "cli", extra, source, false, env)
                .unwrap()
                .verbosity()
        };
        let debug = r#"verbose = "debug""#;
        let off = "verbose = False";
        assert_eq!(level(debug, "cli", None), Verbose::Debug);
        assert_eq!(
            level(off, "cli", Some(Verbose::Debug)),
            Verbose::Off,
            "CLI > env"
        );
        assert_eq!(
            level(off, "config", Some(Verbose::Debug)),
            Verbose::Debug,
            "env > config"
        );
        assert_eq!(
            level(debug, "config", None),
            Verbose::Debug,
            "config > preset"
        );
        assert_eq!(
            level("", "", Some(Verbose::Debug)),
            Verbose::Debug,
            "env > preset"
        );
        assert_eq!(level("", "", None), Verbose::On, "the preset's");
        assert_eq!(
            level(r#"verbose = "auto""#, "cli", Some(Verbose::Off)),
            Verbose::Off,
            "auto on the CLI leaves it to the environment"
        );
        assert_eq!(
            level(r#"verbose = "auto""#, "cli", None),
            Verbose::On,
            "auto on the CLI, which replaced config's arg, leaves it to the preset"
        );
    }

    /// [`file_hyperlink_format`] with the arg bound to `value` and marked as
    /// `source` set it (`"cli"`, `"config"`, or `""` for the schema default).
    fn link_format_from(
        value: &str,
        source: &str,
        env: Option<Result<Option<LinkFormat>, String>>,
        user: Option<Option<LinkFormat>>,
    ) -> Result<Option<LinkFormat>, String> {
        crate::test::eval(&format!("value = {value:?}")).with_value("value", |bound| {
            let args = Arguments::new();
            args.insert("file_hyperlink_format".into(), bound);
            match source {
                "cli" => args.mark_explicit("file_hyperlink_format".into()),
                "config" => args.mark_configured("file_hyperlink_format".into()),
                _ => {}
            }
            file_hyperlink_format(&args, env, user)
        })
    }

    /// An internal task's console is `bare`, but what a link to a file
    /// opens is still the `config.axl`'s (`set_links_only`), and one that
    /// cannot be used falls back to the environment's.
    #[test]
    fn a_bare_console_still_takes_the_configs_link_format() {
        let format = |name| Some(LinkFormat::parse(name).unwrap());
        let chosen = |value: &str, env| {
            crate::test::eval(&format!("value = {value:?}")).with_value("value", |bound| {
                let args = Arguments::new();
                args.insert("file_hyperlink_format".into(), bound);
                args.mark_configured("file_hyperlink_format".into());
                link_format_or_unconfigured(&args, env, None)
            })
        };
        assert_eq!(chosen("zed", None), format("zed"), "the config's");
        assert_eq!(
            chosen("zed", Some(Ok(format("idea")))),
            format("idea"),
            "env first"
        );
        assert_eq!(
            chosen("zed", Some(Err("bad".into()))),
            crate::out::unconfigured_link_format(None),
            "an env that cannot be used falls back"
        );
    }

    #[test]
    fn file_hyperlink_format_takes_the_command_line_then_env_then_user_then_config() {
        let format = |name| Some(LinkFormat::parse(name).unwrap());
        let zed = Some(format("zed"));
        assert_eq!(
            link_format_from("cursor", "cli", Some(Ok(format("idea"))), zed.clone()),
            Ok(format("cursor")),
            "CLI > env, user"
        );
        assert_eq!(
            link_format_from("auto", "cli", None, zed.clone()),
            Ok(None),
            "auto on the CLI is a choice"
        );
        assert_eq!(
            link_format_from("cursor", "config", Some(Ok(format("idea"))), zed.clone()),
            Ok(format("idea")),
            "env > user, config"
        );
        assert_eq!(
            link_format_from("cursor", "config", None, zed.clone()),
            Ok(format("zed")),
            "user > config"
        );
        assert_eq!(
            link_format_from("cursor", "config", None, Some(None)),
            Ok(None),
            "the user's auto beats config"
        );
        assert_eq!(
            link_format_from("cursor", "config", None, None),
            Ok(format("cursor")),
            "config with no user editor"
        );
        assert_eq!(
            link_format_from("auto", "", None, None),
            Ok(None),
            "auto by default"
        );
        assert_eq!(
            link_format_from("bogus", "config", None, zed),
            Ok(format("zed")),
            "an invalid config arg the user's editor beats is not read"
        );
        let err = link_format_from("bogus", "config", None, None).unwrap_err();
        assert!(err.starts_with("Console file_hyperlink_format: "), "{err}");
    }

    /// `write_link_urls` takes its sources in `file_hyperlink_format`'s
    /// order: the command line, the environment, the `config.json` files,
    /// a `config.axl`, the default.
    #[test]
    fn write_link_urls_takes_the_command_line_then_env_then_config_json_then_config_axl() {
        use crate::out::WriteLinkUrls::{Auto, Never};
        let chosen = |value: &str, source: &str, env, user| {
            crate::test::eval(&format!("value = {value:?}")).with_value("value", |bound| {
                let args = Arguments::new();
                args.insert("write_link_urls".into(), bound);
                match source {
                    "cli" => args.mark_explicit("write_link_urls".into()),
                    "config" => args.mark_configured("write_link_urls".into()),
                    _ => {}
                }
                write_link_urls(&args, env, user)
            })
        };
        assert_eq!(
            chosen("auto", "cli", Some(Ok(Never)), Some(Never)),
            Ok(Auto),
            "CLI > env, user"
        );
        assert_eq!(
            chosen("auto", "config", Some(Ok(Never)), Some(Auto)),
            Ok(Never),
            "env > user, config"
        );
        assert_eq!(
            chosen("auto", "config", None, Some(Never)),
            Ok(Never),
            "user > config"
        );
        assert_eq!(
            chosen("never", "config", None, None),
            Ok(Never),
            "config with no user setting"
        );
        assert_eq!(chosen("auto", "", None, None), Ok(Auto), "auto by default");
        let err = chosen("sometimes", "config", None, None).unwrap_err();
        assert_eq!(
            err,
            "Console write_link_urls: \"sometimes\" is neither auto nor never"
        );
        assert_eq!(
            chosen(
                "auto",
                "config",
                Some(Err("ASPECT_WRITE_LINK_URLS: bad".into())),
                None
            ),
            Err("ASPECT_WRITE_LINK_URLS: bad".into()),
            "an invalid environment fails"
        );
    }

    #[test]
    fn the_surface_carries_near_miss_warnings() {
        crate::test::eval(r#"task_presets = {"chek": "bare", "release-notes": "bare"}"#)
            .with_value("task_presets", |task_presets| {
                let args = Arguments::new();
                args.insert("task_presets".into(), task_presets);
                let paths = ["check".to_owned()];
                let surface = from_feature_args(
                    &args,
                    task(),
                    &DeclaredPreset::default(),
                    Host::default(),
                    &paths,
                    None,
                )
                .unwrap();
                assert_eq!(
                    surface.warnings(),
                    [r#"Console task_presets["chek"] names no task here; did you mean "check"?"#]
                );
                assert!(
                    from_feature_args(
                        &args,
                        task(),
                        &DeclaredPreset::default(),
                        Host::default(),
                        &[],
                        None
                    )
                    .unwrap()
                    .warnings()
                    .is_empty()
                );
            });
    }

    #[test]
    fn ctx_console_renders_from_axl() {
        let code = r#"
def _impl(ctx):
    if ctx.console.template_preset != "full":
        fail("preset: " + ctx.console.template_preset)
    line = ctx.console.render("progress", text = "x", title = "Build", emoji = "", highlight_style = "", highlight_reset = "")
    if line != "▹ x":
        fail("rendered: " + repr(line))
    return 0

check = task(implementation = _impl)
"#;
        assert_eq!(crate::test::eval(code).run_task(0).unwrap(), Some(0));
    }

    #[test]
    fn std_streams_report_the_run_color() {
        let code = r#"
def _impl(ctx):
    io = ctx.std.io
    return (2 if io.stderr.color else 0) + (1 if io.stdout.color else 0)

check = task(implementation = _impl)
"#;
        let color = |stdout_tty, stderr_tty, vars: &[(&str, &str)]| {
            crate::test::eval(code)
                .with_host_env(stdout_tty, stderr_tty, vars)
                .run_task(0)
                .unwrap()
        };
        assert_eq!(
            color(true, true, &[("TERM", "xterm-256color")]),
            Some(3),
            "terminals"
        );
        assert_eq!(
            color(false, false, &[("GITHUB_ACTIONS", "true")]),
            Some(2),
            "an ANSI-rendering CI host colors stderr only"
        );
        assert_eq!(color(false, false, &[]), Some(0), "pipes");
        assert_eq!(
            color(true, false, &[("BUILDKITE", "true"), ("NO_COLOR", "1")]),
            Some(0),
            "NO_COLOR"
        );
    }

    /// `ctx.console.buildkite` and the section titles follow the same host
    /// snapshot: on Buildkite a phase is its section's title, `▸ Build`, with
    /// no blank line before it.
    #[test]
    fn a_buildkite_snapshot_opens_sections() {
        let code = r#"
def _impl(ctx):
    line = ctx.console.render("phase", title = "Build", emoji = "", highlight_style = "", highlight_reset = "", text = "")
    return (2 if ctx.console.buildkite else 0) + (1 if "\u25b8" in line and "Build" in line and not line.startswith("\n") else 0)

check = task(implementation = _impl)
"#;
        let on = |vars: &[(&str, &str)]| {
            crate::test::eval(code)
                .with_host_env(false, false, vars)
                .run_task(0)
                .unwrap()
        };
        assert_eq!(on(&[("BUILDKITE", "true")]), Some(3), "Buildkite");
        assert_eq!(on(&[("BUILDKITE", "")]), Some(0), "an empty BUILDKITE");
        assert_eq!(on(&[]), Some(0), "elsewhere");
    }

    /// `ctx.console.github_actions` follows the host snapshot: any non-empty
    /// `GITHUB_ACTIONS` (the runner sets `true`) is GitHub Actions.
    /// `buildkite_groups` follows its host; `github_groups` stays off until
    /// the `Console` feature turns it on.
    #[test]
    fn a_github_actions_snapshot_is_detected_with_groups_off() {
        let code = r#"
def _impl(ctx):
    c = ctx.console
    return (2 if c.github_actions else 0) + (1 if c.github_groups else 0) + (4 if c.buildkite_groups else 0)

check = task(implementation = _impl)
"#;
        let on = |vars: &[(&str, &str)]| {
            crate::test::eval(code)
                .with_host_env(false, false, vars)
                .run_task(0)
                .unwrap()
        };
        assert_eq!(on(&[("GITHUB_ACTIONS", "true")]), Some(2), "GitHub Actions");
        assert_eq!(on(&[("GITHUB_ACTIONS", "")]), Some(0), "an empty value");
        assert_eq!(on(&[("BUILDKITE", "true")]), Some(4), "Buildkite");
        assert_eq!(
            on(&[("GITHUB_ACTIONS", "1")]),
            Some(2),
            "any non-empty value"
        );
        assert_eq!(
            on(&[("BUILDKITE", "true"), ("GITHUB_ACTIONS", "true")]),
            Some(6),
            "Buildkite with a GITHUB_ACTIONS in its environment"
        );
        assert_eq!(on(&[]), Some(0), "elsewhere");
    }

    #[test]
    fn an_agent_snapshot_picks_the_agent_preset() {
        let code = r#"
def _feature(ctx):
    pass

def _impl(ctx):
    return 1 if ctx.console.template_preset == "agent" else 0

Console = feature(
    implementation = _feature,
    args = {"template_preset": args.string(default = "full")},
)
check = task(implementation = _impl)
"#;
        let on = |vars: &[(&str, &str)]| {
            crate::test::eval(code)
                .with_features(&["Console"])
                .with_host_env(false, false, vars)
                .run_task(0)
                .unwrap()
        };
        assert_eq!(on(&[("CLAUDECODE", "1")]), Some(1), "Claude Code");
        assert_eq!(on(&[("AI_AGENT", "")]), Some(0), "an empty AI_AGENT");
        assert_eq!(on(&[]), Some(0), "no agent");
    }

    #[test]
    fn a_file_stream_never_reports_color() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");
        let code = format!(
            r#"
def _impl(ctx):
    f = ctx.std.fs.create({path:?})
    color = f.color
    f.close()
    return 1 if color else 0

check = task(implementation = _impl)
"#,
            path = path.to_str().unwrap()
        );
        let got = crate::test::eval(&code)
            .with_host_env(true, true, &[("TERM", "xterm-256color")])
            .run_task(0)
            .unwrap();
        assert_eq!(got, Some(0));
    }

    #[test]
    fn ctx_console_refuses_an_unknown_slot() {
        let code = r#"
def _impl(ctx):
    ctx.console.render("verdcit")
    return 0

check = task(implementation = _impl)
"#;
        let err = crate::test::eval(code).run_task(0).unwrap_err();
        assert!(
            format!("{err:?}").contains(r#"unknown slot "verdcit"; did you mean "verdict"?"#),
            "{err:?}"
        );
    }
}
