//! Single-file bridge between the runtime (TaskLike / FeatureLike) and Clap.
//!
//! Public surface:
//!
//! * [`Cmd`]: value-passing input. Holds task & feature trait objects, the
//!   `task_group()` declarations, the help [`Layout`], and filesystem
//!   context. `build()` produces the Clap [`Command`]; its help lists every
//!   command by category (see [`crate::command_list`]), the AXL tasks and
//!   groups together with the binary's own [`BUILTIN_COMMANDS`], and warns
//!   about the declarations [`GroupIndex`] sets aside.
//!   `route_unrecognized_flags()` pre-processes argv so flags the selected task
//!   does not declare reach its `args.passthrough()` buckets instead of failing
//!   the parse, and moves flags typed between its positionals out of their
//!   run. `reword_namespaced_value()` rewords Clap's refusal of a
//!   `--<namespace>:` token typed as a forwarded flag's separate value
//!   (`--test_arg --workflows:x`) to say to attach it.
//!   `feature_flag_conflict()`, which `main` calls before dispatching, fails a
//!   command line whose `--<name>` and `--<name>:enabled` disagree with a
//!   clap usage error (exit 2). `dispatch()` turns parsed
//!   [`ArgMatches`] into a [`Dispatch`].
//!   `print_feature_help()` renders `aspect feature [<name>]`, the discovery
//!   surface for feature flags (which are hidden from each task's `--help`)
//!   and for the feature args only `.aspect/config.axl` can set. A feature's
//!   `--<name>:enabled` also parses as the bare `--<name>` (see the
//!   per-feature help block section). Each task's
//!   `--help` lists its config-only args apart from its flags, and
//!   `print_describe()` reports them for tasks and features as `config_args`.
//! * [`reword_unrecognized_command`]: Clap's rejection of an unknown
//!   command name, worded in commands rather than subcommands.
//!   [`help_for`] renders `aspect help <command>` as `aspect <command>
//!   --help`, rejecting an unknown name the same way.
//!   [`is_identity_command`] names the built-ins that may run against a
//!   workspace that did not fully load.
//! * [`check_command_paths`]: a command path two tasks, or a task and one
//!   of the CLI's own commands, both take ([`CmdError::NameConflict`]),
//!   which `main` checks once the AXL has loaded, before any config runs.
//! * [`Dispatch`] — carries `task_id`, `task_name`, `task_friendly_name`, `task_uuid`, and the parsed
//!   matches. `task_args(...)` and `feature_args(...)` produce the merged
//!   runtime [`Arguments`] for a given task or feature.
//!
//! Everything else in this module is private.

use axl_runtime::{errln, out, outln};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use aspect_telemetry::cargo_pkg_display_version;
use axl_runtime::banner;
use axl_runtime::color;
use axl_runtime::diag;
use axl_runtime::engine::arg::{Arg, PassthroughPosition};
use axl_runtime::engine::arguments::Arguments;
use axl_runtime::engine::feature::FeatureLike;
use axl_runtime::engine::names::to_display_name;
use axl_runtime::engine::task::{MAX_TASK_GROUPS, Registration, TaskDisplay, TaskLike};
use axl_runtime::engine::task_group::TaskGroupInfo;
use axl_runtime::engine::task_map::task_key;
use axl_runtime::eval::TimingMode;
use axl_runtime::module::{
    AXL_BUILTIN_MODULE_NAME, AXL_ROOT_MODULE_NAME, AXL_USER_MODULE_NAME, Mod,
};
use axl_runtime::suggest;
use clap::builder::{PossibleValuesParser, Resettable, StyledStr};
use clap::parser::ValueSource;
use clap::{Arg as ClapArg, ArgAction, ArgMatches, Command, value_parser};
use starlark::collections::SmallMap;
use starlark::values::list::{AllocList, ListRef};
use starlark::values::none::NoneType;
use starlark::values::{Heap, Value, ValueLike};
use thiserror::Error;

use crate::command_list::{self, Glyphs, Layout, Row};

const TASK_ID_KEY: &str = "@@@$'__AXL_TASK_ID__'$@@@";
/// `aspect feature [<name>]`: routed to the feature-help renderer in `main`.
pub const FEATURE_COMMAND: &str = "feature";
/// `aspect describe`: routed to the machine-readable surface dump in `main`.
pub const DESCRIBE_COMMAND: &str = "describe";
/// `aspect version`: routed to the version printer in `main`.
pub const VERSION_COMMAND: &str = "version";
/// `aspect help [<command>...]`: routed to [`help_for`] in `main`.
pub const HELP_COMMAND: &str = "help";
/// The id of `aspect help`'s trailing command path.
pub const HELP_PATH_ARG: &str = "command";
/// A command the binary provides itself rather than a task.
struct BuiltinCommand {
    name: &'static str,
    /// Its description in help; empty for one help does not list.
    about: &'static str,
    /// The `aspect --help` category, as a task's `category` would name it.
    category: &'static str,
    /// Whether help and `aspect describe` list it.
    listed: bool,
    /// Whether it reports the CLI's own identity rather than anything AXL
    /// defines, which is what lets it run against a workspace that did not
    /// fully load (see `Unloadable` in `main.rs`).
    identity: bool,
}

/// The binary's own commands. Their clap subcommands take `about` from here,
/// the root help and `aspect describe` list them by `category` beside the
/// tasks, and `main` asks [`is_identity_command`], so none of these can drift
/// from the others.
const BUILTIN_COMMANDS: &[BuiltinCommand] = &[
    BuiltinCommand {
        name: DESCRIBE_COMMAND,
        about: "Print the resolved command, flag and feature surface as JSON",
        category: "cli",
        listed: true,
        identity: false,
    },
    BuiltinCommand {
        name: FEATURE_COMMAND,
        about: "List features and their flags",
        category: "cli",
        listed: true,
        identity: false,
    },
    BuiltinCommand {
        name: VERSION_COMMAND,
        about: "Print version",
        category: "cli",
        listed: true,
        identity: true,
    },
    BuiltinCommand {
        name: HELP_COMMAND,
        about: "Print this message or the help of the given command",
        category: "cli",
        listed: true,
        identity: true,
    },
    BuiltinCommand {
        name: crate::credential_helper::GET_COMMAND,
        about: "",
        category: "",
        listed: false,
        identity: false,
    },
];

fn builtin_about(name: &str) -> &'static str {
    BUILTIN_COMMANDS
        .iter()
        .find(|b| b.name == name)
        .map_or("", |b| b.about)
}

/// Whether `name` is one of the binary's own commands
/// ([`BUILTIN_COMMANDS`]), which run no task.
pub fn is_builtin_command(name: &str) -> bool {
    BUILTIN_COMMANDS.iter().any(|c| c.name == name)
}

/// Whether `name` is a built-in command that reports the CLI's own identity
/// (`version`, `help`) and so may run against a workspace that did not fully
/// load.
pub fn is_identity_command(name: &str) -> bool {
    BUILTIN_COMMANDS
        .iter()
        .any(|b| b.identity && b.name == name)
}

/// The listed built-in commands.
fn listed_builtins() -> impl Iterator<Item = &'static BuiltinCommand> {
    BUILTIN_COMMANDS.iter().filter(|b| b.listed)
}

#[derive(Error, Debug)]
pub enum CmdError {
    #[error("task {0:?} in {1} cannot have more than {2} group levels")]
    TooManyGroups(String, String, usize),
    /// A command path taken twice: by `later`, and by `existing`, the
    /// definition it clashes with: an earlier one, or a CLI command; with
    /// the hint [`conflict_hint`] gives, if any.
    #[error("{}", conflict_message(later, existing, hint.as_deref()))]
    NameConflict {
        later: Box<Definition>,
        existing: Box<Existing>,
        hint: Option<String>,
    },
    #[error("no task selected")]
    NoTaskSelected,
}

impl CmdError {
    /// [`CmdError::NameConflict`] of `later` with `existing`, with no hint
    /// yet ([`Self::with_hint`]).
    fn name_conflict(later: Definition, existing: Existing) -> CmdError {
        CmdError::NameConflict {
            later: Box::new(later),
            existing: Box::new(existing),
            hint: None,
        }
    }

    /// A [`CmdError::NameConflict`] with its [`conflict_hint`], judged
    /// against `counts` and `modules`; any other error as it is. Called
    /// only once a clash happens, as the hint resolves paths.
    fn with_hint(self, counts: &RegistrationCounts, modules: &[Mod]) -> CmdError {
        match self {
            CmdError::NameConflict {
                later, existing, ..
            } => {
                let hint = conflict_hint(&later, counts, modules);
                CmdError::NameConflict {
                    later,
                    existing,
                    hint,
                }
            }
            other => other,
        }
    }
}

/// A task, or the command group a task puts there, as a
/// [`CmdError::NameConflict`] names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Definition {
    /// A task at command path `path`, defined and registered where `origin`
    /// says.
    Task { path: String, origin: Origin },
    /// The command group at `path`, named by the task at command path
    /// `task_path` under it, defined and registered where `origin` says:
    /// as the existing side, the first task that put the group there; as
    /// the later side, the task whose group clashes.
    Group {
        path: String,
        task_path: String,
        origin: Origin,
    },
}

impl Definition {
    fn origin(&self) -> &Origin {
        match self {
            Definition::Task { origin, .. } | Definition::Group { origin, .. } => origin,
        }
    }
}

/// What a later [`Definition`] clashes with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Existing {
    /// A definition registered earlier.
    Definition(Definition),
    /// One of the binary's own commands ([`BUILTIN_COMMANDS`]): any name it
    /// takes at the top level is unreachable as a task or group, as `main`
    /// routes or parses it first.
    CliCommand(String),
}

/// Where a task comes from: the file that defines it, the file that
/// registered it when that is another one, whether the builtin module
/// registered it, and how many registrations its definition has in all.
/// Each file is labelled as help labels it ([`defined_in_label`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    defined_in: String,
    /// The defining file's path, as the loader has it.
    defined_path: PathBuf,
    /// The task's kind.
    kind: String,
    registered_by: Option<RegisteredBy>,
    registered_by_builtin: bool,
    registration_count: usize,
}

/// How a file registered a task another file defines ([`Registration`]),
/// with that file's label.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RegisteredBy {
    Exported(String),
    Used(String),
    Added(String),
}

impl std::fmt::Display for RegisteredBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegisteredBy::Exported(file) => write!(f, "re-exported by {file}"),
            RegisteredBy::Used(file) => write!(f, "used by {file}"),
            RegisteredBy::Added(file) => write!(f, "added by {file}"),
        }
    }
}

/// How many registrations each definition has, by its file and kind:
/// what every task's [`Origin`] counts.
struct RegistrationCounts {
    counts: HashMap<(PathBuf, String), usize>,
}

impl RegistrationCounts {
    /// The registrations of `tasks` but the CLI's internal ones: each
    /// task is one, whether its own file, a re-export, a `use_task` or an
    /// add made it.
    fn new<'v>(tasks: &[&'v dyn TaskLike<'v>]) -> RegistrationCounts {
        let mut counts = HashMap::new();
        for task in tasks.iter().filter(|t| !t.internal()) {
            *counts
                .entry((task.path().clone(), task.kind()))
                .or_insert(0) += 1;
        }
        RegistrationCounts { counts }
    }

    /// Whether a definition of `kind` at another path than `path` is in the
    /// same file once both are resolved: one file registered under two
    /// paths, by a link or another spelling, which [`Self::count`] counts
    /// apart. Resolves only the paths of that kind.
    fn elsewhere(&self, path: &Path, kind: &str) -> bool {
        let Ok(resolved) = std::fs::canonicalize(path) else {
            return false;
        };
        self.counts.keys().any(|(other, other_kind)| {
            other_kind == kind
                && other != path
                && std::fs::canonicalize(other).is_ok_and(|other| other == resolved)
        })
    }

    /// How many registrations `task`'s definition has.
    fn count(&self, task: &dyn TaskLike<'_>) -> usize {
        self.counts
            .get(&(task.path().clone(), task.kind()))
            .copied()
            .unwrap_or(0)
    }
}

impl Origin {
    /// Where `task` comes from: its files labelled relative to
    /// `aspect_root` or as `@<module>//` of `modules`, and its definition's
    /// registrations counted in `counts`.
    fn of(
        task: &dyn TaskLike<'_>,
        aspect_root: &Path,
        modules: &[Mod],
        counts: &RegistrationCounts,
    ) -> Origin {
        let label = |path: &Path| defined_in_label(path, aspect_root, modules);
        let registration = task.registration().filter(|r| r.path() != task.path());
        let registered_in = registration
            .as_ref()
            .map_or(task.path(), Registration::path);
        let registered_by_builtin =
            module_of(registered_in, modules).is_some_and(|m| m.name == AXL_BUILTIN_MODULE_NAME);
        Origin {
            defined_in: label(task.path()),
            defined_path: task.path().clone(),
            kind: task.kind(),
            registered_by: registration.map(|r| match r {
                Registration::Exported(path) => RegisteredBy::Exported(label(&path)),
                Registration::Used(path) => RegisteredBy::Used(label(&path)),
                Registration::Added(path) => RegisteredBy::Added(label(&path)),
            }),
            registered_by_builtin,
            registration_count: counts.count(task),
        }
    }

    /// `the built-in ` for a task the builtin module registers, else
    /// nothing.
    fn builtin_prefix(&self) -> &'static str {
        if self.registered_by_builtin {
            "the built-in "
        } else {
            ""
        }
    }
}

impl std::fmt::Display for Definition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let origin = self.origin();
        let (prefix, file) = (origin.builtin_prefix(), &origin.defined_in);
        match (self, &origin.registered_by) {
            (Definition::Task { path, .. }, None) => write!(f, "{prefix}task {path:?} in {file}"),
            (Definition::Task { path, .. }, Some(by)) => {
                write!(f, "{prefix}task {path:?} (from {file}) {by}")
            }
            (
                Definition::Group {
                    path, task_path, ..
                },
                None,
            ) => {
                write!(
                    f,
                    "{prefix}group {path:?} (of task {task_path:?} in {file})"
                )
            }
            (
                Definition::Group {
                    path, task_path, ..
                },
                Some(by),
            ) => write!(
                f,
                "{prefix}group {path:?} (of task {task_path:?} from {file}, {by})"
            ),
        }
    }
}

impl std::fmt::Display for Existing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Existing::Definition(definition) => definition.fmt(f),
            Existing::CliCommand(name) => write!(f, "the CLI's own command {name:?}"),
        }
    }
}

/// The [`CmdError::NameConflict`] message: the two sides, then `hint`
/// when there is one. Two sides that are the same registration as far as
/// anything here can tell, which would read the same, are said once.
fn conflict_message(later: &Definition, existing: &Existing, hint: Option<&str>) -> String {
    if *existing == Existing::Definition(later.clone()) {
        return format!(
            "{later} conflicts with another registration of that name from the same file"
        );
    }
    match hint {
        Some(hint) => format!("{later} conflicts with {existing}; {hint}"),
        None => format!("{later} conflicts with {existing}"),
    }
}

/// How to resolve the clash of `later` with what it clashes with, judged
/// against `counts` and `modules`, or none:
/// a missing hint is better than a wrong one, so the one hint is given only
/// where following it provably clears the clash.
///
/// "Rename the task or nest it under a group", or "rename the group in
/// every task that uses it": `later`'s definition is not in a module (it
/// is a repo file or in `~/.aspect`), and has exactly one registration,
/// whatever made it (its own file, a root `use_task` or one re-export), and
/// none under another path to the same file, so renaming its `kind`
/// renames all of it. Anything else gets none.
fn conflict_hint(
    later: &Definition,
    counts: &RegistrationCounts,
    modules: &[Mod],
) -> Option<String> {
    let origin = later.origin();
    if origin.registration_count != 1
        || resolves_into_module(&origin.defined_path, modules)
        || counts.elsewhere(&origin.defined_path, &origin.kind)
    {
        return None;
    }
    Some(
        match later {
            Definition::Group { .. } => "rename the group in every task that uses it",
            Definition::Task { .. } => "rename the task or nest it under a group",
        }
        .to_owned(),
    )
}

/// Whether `path` is in one of `modules` (a dependency or the built-in
/// module): under its root, as the loader has both or once both are
/// resolved. A local dependency's root is a link to a folder, which a repo
/// path can reach too, by another link or, on a case-insensitive
/// filesystem, another spelling. A path that does not resolve is compared
/// as it is.
fn resolves_into_module(path: &Path, modules: &[Mod]) -> bool {
    let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let resolved = resolve(path);
    modules
        .iter()
        .filter(|m| !m.is_root())
        .any(|m| path.starts_with(&m.root) || resolved.starts_with(resolve(&m.root)))
}

/// Check the command paths of `tasks` as [`Cmd::build_with`] does,
/// without building any command: the first one taken twice, by two tasks
/// or by a task and a CLI command ([`CmdError::NameConflict`]), or a task
/// nested too deep. `main` calls it once the AXL has loaded, before any config
/// runs, so a clash is reported alone rather than after a config trips over
/// the duplicate.
pub fn check_command_paths<'v>(
    tasks: &[&'v dyn TaskLike<'v>],
    aspect_root: &Path,
    modules: &[Mod],
) -> Result<(), CmdError> {
    let counts = RegistrationCounts::new(tasks);
    let mut tree = Tree::default();
    for task in tasks.iter().filter(|t| !t.internal()) {
        let origin = Origin::of(*task, aspect_root, modules, &counts);
        tree.insert(*task, origin, Command::new(task.kind()))
            .map_err(|err| err.with_hint(&counts, modules))?;
    }
    Ok(())
}

/// Bridge from runtime values (tasks, features, modules) to a parsed Clap surface.
pub struct Cmd<'a, 'v> {
    pub tasks: Vec<&'v dyn TaskLike<'v>>,
    pub features: Vec<&'v dyn FeatureLike<'v>>,
    /// The `task_group()` declarations; see [`GroupIndex`].
    pub groups: Vec<TaskGroupInfo>,
    /// The width and glyphs command lists in help are drawn with.
    pub layout: Layout,
    pub aspect_root: &'a Path,
    pub modules: &'a [Mod],
}

/// Carries the parsed CLI state needed to execute the selected task and its features.
pub struct Dispatch {
    pub task_id: usize,
    /// The selected task's kind (`build`, `test`, `mcp`, …) — the deepest
    /// selected subcommand. Unlike `task_name` this is fixed by the task
    /// definition, so it identifies *which* task is running.
    pub task_kind: String,
    pub task_name: String,
    /// Whether `task_name` carries real meaning — explicitly set (`--task:name`
    /// / `--task-key`) or CI-job-derived — vs a local autogenerated placeholder.
    /// Drives whether the task header surfaces the name alongside the kind.
    pub task_name_meaningful: bool,
    pub task_friendly_name: Option<String>,
    pub task_uuid: Option<String>,
    pub timing: TimingMode,
    matches: ArgMatches,
}

/// What a root command [`Cmd::build_with`] builds is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// Parsing a command line. `--tui` is no argument: `main` takes it off
    /// before Clap sees it (`strip_tui`), and one it leaves, a Bazel flag's
    /// value (`--test_arg --tui`), is forwarded as typed.
    Parse,
    /// Rendering `--help`: `--tui` listed on the root and on each task it
    /// can run ([`tui_arg`]).
    Help,
}

/// What an internal task's command is named (`__tui`): no task's kind can
/// start so, so it takes no name from a repository's tasks.
pub const INTERNAL_COMMAND_PREFIX: &str = "__";

impl<'a, 'v> Cmd<'a, 'v> {
    /// The tasks a user can name: all but the CLI's internal ones
    /// (`TaskLike::internal`, as registered by `TaskMap::insert_internal`),
    /// which the CLI runs itself, never by a name a user types. The same
    /// task a repository loads and registers as its own is the repository's.
    fn named_tasks(&self) -> Vec<&'v dyn TaskLike<'v>> {
        self.tasks
            .iter()
            .copied()
            .filter(|t| !t.internal())
            .collect()
    }

    /// What [`GroupIndex`] set aside or could not match of the
    /// `task_group()` declarations, each a warning, never an error: for
    /// `main` to say once, whatever surfaces it builds.
    pub fn group_warnings(&self) -> Vec<String> {
        GroupIndex::new(
            &self.named_tasks(),
            &self.groups,
            self.aspect_root,
            self.modules,
        )
        .1
    }

    /// Build the full root Clap command (`aspect`) with all task subcommands
    /// a user can name, to parse a command line.
    #[cfg(test)]
    pub fn build(&self, version: &str) -> Result<Command, CmdError> {
        self.build_with(version, false, Surface::Parse)
    }

    /// The full root Clap command (`aspect`) with every task subcommand a
    /// user can name, and with `internal` the internal tasks too, hidden,
    /// each under [`INTERNAL_COMMAND_PREFIX`] and its kind, for `main` to
    /// select (never there otherwise, so no suggestion names one); for what
    /// `surface` says.
    ///
    /// Its help, and each group's, is drawn by [`crate::command_list`] into
    /// `after_help` rather than by clap's `{subcommands}`, which knows nothing
    /// of categories; every subcommand stays registered for parsing. A
    /// `task_group()` declaration [`GroupIndex`] sets aside or cannot match
    /// is a warning, never an error, which [`Cmd::group_warnings`] gives
    /// for `main` to say once. A name clash fails it as [`check_command_paths`]
    /// does, which also catches the clashes of the tasks a config added.
    pub fn build_with(
        &self,
        version: &str,
        internal: bool,
        surface: Surface,
    ) -> Result<Command, CmdError> {
        let (groups, _) = GroupIndex::new(
            &self.named_tasks(),
            &self.groups,
            self.aspect_root,
            self.modules,
        );
        let reserved = shorthand_reserved(&self.tasks, &self.features);
        let feature_blocks: Vec<FeatureBlock> = self
            .features
            .iter()
            .filter_map(|f| feature_block(*f, &reserved))
            .collect();

        let cli_header = self.layout.glyphs.banner(banner::line(version));

        let mut tree = Tree::default();
        // The internal tasks go on the root alone, hidden, never in the
        // tree whose rows the help lists.
        let mut internal_cmds = vec![];
        let counts = RegistrationCounts::new(&self.tasks);
        for (idx, task) in self.tasks.iter().enumerate() {
            let origin = Origin::of(*task, self.aspect_root, self.modules, &counts);
            let task_cmd = task_command(
                idx,
                *task,
                &origin.defined_in,
                &feature_blocks,
                &cli_header,
                surface,
            );
            if task.internal() {
                if internal {
                    let name = format!("{INTERNAL_COMMAND_PREFIX}{}", task.kind());
                    internal_cmds.push(task_cmd.name(name).hide(true));
                }
                continue;
            }
            tree.insert(*task, origin, task_cmd)
                .map_err(|err| err.with_hint(&counts, self.modules))?;
        }

        let mut rows = tree.rows(&[], &groups);
        rows.extend(listed_builtins().map(|b| Row {
            name: b.name.to_owned(),
            about: b.about.to_owned(),
            members: None,
            category: b.category.to_owned(),
        }));
        let command_sections = command_list::render_sections(
            &command_list::sections(rows),
            &self.layout,
            &|role, text| help_style(role, text),
        );
        let root = Command::new("aspect")
            .styles(clap_styles(&help_palette()))
            .bin_name("aspect")
            .about("Aspect's programmable task runner built on top of Bazel\n{ Correct, Fast, Usable } -- Choose three")
            .override_usage(command_usage(&[]))
            .disable_help_subcommand(true)
            // Display only; `version` stays the bare number for AXL and telemetry.
            .version(cargo_pkg_display_version())
            .disable_version_flag(true)
            .arg(
                ClapArg::new("version")
                    .short('v')
                    .long("version")
                    .action(ArgAction::Version)
                    .help("Print version"),
            )
            .args(task_option_args().map(|arg| arg.global(true).hide(true)))
            .args((surface == Surface::Help).then(tui_arg))
            .subcommand(
                // `feature` is not a task: its parsing exists only so `main`
                // can route to `Cmd::print_feature_help`. Disable clap's auto
                // help flag (otherwise `feature --help` renders clap's own
                // help) and accept a no-op
                // `-h`/`--help` so it falls through to our renderer instead.
                Command::new(FEATURE_COMMAND)
                    .about(builtin_about(FEATURE_COMMAND))
                    .hide(true)
                    .disable_help_flag(true)
                    .arg(
                        ClapArg::new("name")
                            .value_name("NAME")
                            .required(false),
                    )
                    .arg(
                        ClapArg::new("help")
                            .short('h')
                            .long("help")
                            .action(ArgAction::SetTrue)
                            .hide(true),
                    ),
            )
            .subcommand(
                // `describe` is not a task: parsing exists only so `main` can
                // route to `Cmd::print_describe`. The whole point is that a
                // reader with no prior knowledge of this repo can enumerate the
                // surface in one call, so it defaults to JSON rather than
                // requiring the flag to be known up front.
                Command::new(DESCRIBE_COMMAND)
                    .about(builtin_about(DESCRIBE_COMMAND))
                    .hide(true)
                    .arg(
                        ClapArg::new("task")
                            .value_name("COMMAND")
                            .required(false)
                            .help("Describe one command in full, e.g. `aspect describe 'cache diff'`, or one feature, e.g. `aspect describe 'feature console'`. Omit for the index."),
                    )
                    .arg(
                        ClapArg::new("output")
                            .long("output")
                            .short('o')
                            .value_name("FORMAT")
                            .default_value("json")
                            .value_parser(PossibleValuesParser::new(["json"]))
                            .help("Output format."),
                    ),
            )
            .subcommand(
                Command::new(VERSION_COMMAND)
                    .about(builtin_about(VERSION_COMMAND))
                    .hide(true),
            )
            .subcommand(
                // `main` renders `aspect help <command>` as
                // `aspect <command> --help`; see `help_for`.
                Command::new(HELP_COMMAND)
                    .about(builtin_about(HELP_COMMAND))
                    .hide(true)
                    .arg(
                        ClapArg::new(HELP_PATH_ARG)
                            .value_name("COMMAND")
                            .num_args(0..)
                            .help("The command or command group to show the help of"),
                    ),
            )
            .after_help(command_sections)
            .help_template(format!(
                "{cli_header}\n\n{{about-with-newline}}\n{{usage-heading}} {{usage}}{{after-help}}\n\n{options}\n{{options}}",
                options = help_style("title", "Options:"),
            ));

        let root = tree.attach(root, version, &[], &groups, &self.layout);
        Ok(internal_cmds.into_iter().fold(root, Command::subcommand))
    }

    /// Whether task `task_id` declares an argument of its own that the
    /// parser takes as `--<long>` (`output` for `--output`), so the flag is
    /// the task's rather than one it forwards (to Bazel).
    pub fn task_takes_flag(&self, task_id: usize, long: &str) -> bool {
        self.tasks.get(task_id).is_some_and(|task| {
            task.cli_args()
                .into_iter()
                .any(|(name, arg)| long_flag(Scope::Task, name, arg) == long)
        })
    }

    /// The flag spellings whose values are secrets (`args.string(secret =
    /// True)`) on task `task_id`'s command line: its own args' and every
    /// feature's, long and short, as the parser takes them, for redacting a
    /// command line the CLI keeps. One that may be given bare ends in `=`: it
    /// takes a value only so.
    pub fn secret_flags(&self, task_id: usize) -> Vec<String> {
        let mut flags = vec![];
        let mut add = |scope: Scope<'_>, name: &str, arg: &Arg| {
            if !arg.secret() || !arg.is_cli_exposed() {
                return;
            }
            // A flag that may go bare takes a value only with `=`: so
            // spelled, it never takes the next argument as its value.
            let eq = if matches!(arg, Arg::String { bare: Some(_), .. }) {
                "="
            } else {
                ""
            };
            flags.push(format!("--{}{eq}", long_flag(scope, name, arg)));
            if let Arg::String {
                short: Some(short), ..
            } = arg
            {
                flags.push(format!("-{short}{eq}"));
            }
        };
        if let Some(task) = self.tasks.get(task_id) {
            for (name, arg) in task.args().iter() {
                add(Scope::Task, name, arg);
            }
        }
        for feat in &self.features {
            let prefix = feat.name();
            for (name, arg) in feat.args().iter() {
                add(Scope::Feature(&prefix), name, arg);
            }
        }
        flags.sort();
        flags.dedup();
        flags
    }

    /// The short flags on task `task_id`'s command line that take a value
    /// and are not secrets (`-m`, or `-m=` for one that may go bare, which
    /// takes one only after `=`): its own args' and every feature's. In a
    /// cluster one takes the rest of it, which [`Cmd::secret_flags`]'s
    /// redaction needs to know.
    pub fn value_short_flags(&self, task_id: usize) -> Vec<String> {
        let mut flags = vec![];
        let mut add = |arg: &Arg| {
            if arg.secret() || !arg.is_cli_exposed() {
                return;
            }
            let short = match arg {
                Arg::String { short, .. }
                | Arg::Int { short, .. }
                | Arg::UInt { short, .. }
                | Arg::StringList { short, .. }
                | Arg::IntList { short, .. }
                | Arg::UIntList { short, .. } => short,
                _ => return,
            };
            // One that may go bare takes a value only after `=`.
            let eq = if matches!(arg, Arg::String { bare: Some(_), .. }) {
                "="
            } else {
                ""
            };
            if let Some(short) = short {
                flags.push(format!("-{short}{eq}"));
            }
        };
        if let Some(task) = self.tasks.get(task_id) {
            task.args().values().for_each(&mut add);
        }
        for feat in &self.features {
            feat.args().values().for_each(&mut add);
        }
        flags.sort();
        flags.dedup();
        flags
    }

    /// A usage error (exit 2, like clap's own) when a feature's `--<name>`
    /// shorthand and its `--<name>:enabled` were both typed with different
    /// values. `root` is the built command `matches` was parsed from; the
    /// error carries the selected task's usage line.
    pub fn feature_flag_conflict(
        &self,
        root: &mut Command,
        matches: &ArgMatches,
    ) -> Result<(), clap::Error> {
        let Some(leaf) = deepest_subcommand(matches) else {
            return Ok(());
        };
        for feat in &self.features {
            let prefix = feat.name();
            let long_id = format!("{prefix}:enabled");
            let (Some(short), Ok(true)) = (
                typed_shorthand(&prefix, leaf),
                leaf.try_contains_id(&long_id)
                    .map(|_| leaf.value_source(&long_id) == Some(ValueSource::CommandLine)),
            ) else {
                continue;
            };
            if let Some(&long) = leaf.get_one::<bool>(&long_id)
                && long != short
            {
                let mut cmd = root;
                let mut at = matches;
                while let Some((name, next)) = at.subcommand() {
                    if cmd.find_subcommand(name).is_none() {
                        break;
                    }
                    cmd = cmd.find_subcommand_mut(name).expect("checked above");
                    at = next;
                }
                return Err(cmd.error(
                    clap::error::ErrorKind::ArgumentConflict,
                    format!(
                        "--{prefix}={short} conflicts with --{prefix}:enabled={long}; pass only one of them"
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Walk the parsed matches to the deepest subcommand and extract task ids + uuids.
    pub fn dispatch(&self, matches: ArgMatches) -> Result<Dispatch, CmdError> {
        let leaf = deepest_subcommand(&matches).ok_or(CmdError::NoTaskSelected)?;
        let task_id = *leaf
            .get_one::<usize>(TASK_ID_KEY)
            .ok_or(CmdError::NoTaskSelected)?;
        // Resolution order: --task:name wins; the deprecated --task-key is
        // accepted as an alias and always warns; otherwise the name defaults
        // to the task kind (the deepest selected subcommand name).
        let explicit_name = leaf
            .get_one::<String>("task:name")
            .filter(|s| !s.is_empty())
            .cloned();
        let deprecated_key = leaf
            .get_one::<String>("task-key")
            .filter(|s| !s.is_empty())
            .cloned();
        if deprecated_key.is_some() {
            diag::warn(
                "--task-key is deprecated; use --task:name instead. \
                 --task-key will be removed in a future release.",
            );
        }
        let task_kind = leaf_command_name(&matches).unwrap_or_default();
        // An explicit name (`--task:name` / `--task-key`) is meaningful as-is.
        // Otherwise auto-generate: `<kind>-<ci-job>` on CI (de-duped per
        // run/machine, meaningful), else `<kind>-<random-suffix>` (a local
        // placeholder, not meaningful).
        let (task_name, task_name_meaningful) = match explicit_name.or(deprecated_key) {
            Some(name) => (name, true),
            None => {
                let auto = axl_runtime::ci::auto_task_name(&task_kind, generate_name_suffix);
                (auto.name, auto.meaningful)
            }
        };
        let task_friendly_name = leaf.get_one::<String>("task:friendly-name").cloned();
        let task_uuid = leaf.get_one::<String>("task:id").cloned();
        let timing = leaf
            .get_one::<TimingMode>("task:timing-summary")
            .copied()
            .unwrap_or_default();
        Ok(Dispatch {
            task_id,
            task_kind,
            task_name,
            task_name_meaningful,
            task_friendly_name,
            task_uuid,
            timing,
            matches,
        })
    }

    /// The command groups `aspect describe` names over `tasks` (the
    /// named ones, `named_tasks`), as it indexes them.
    fn group_index(&self, tasks: &[&'v dyn TaskLike<'v>]) -> GroupIndex {
        GroupIndex::new(tasks, &self.groups, self.aspect_root, self.modules).0
    }

    /// The first word of every command `aspect describe` lists (a task's
    /// name, or its group's), each once: what the TUI's prompt tells a
    /// command of this workspace's from a shell's by.
    pub fn command_words(&self, version: &str) -> Vec<String> {
        let tasks = self.named_tasks();
        let doc = describe_index(
            version,
            &tasks,
            &self.features,
            &self.group_index(&tasks),
            self.modules,
        );
        let mut words: Vec<String> = doc["commands"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["command"].as_str()?.split(' ').nth(1).map(str::to_owned))
            .collect();
        words.sort();
        words.dedup();
        words
    }

    /// Print the resolved surface as JSON (`aspect describe`): the index, or
    /// with `task` set, one task (`'cache diff'`), one command group
    /// (`'cache'`), one built-in command (`'version'`) or one feature
    /// (`'feature console'`).
    ///
    /// Pretty-printed rather than compact: the output is read far more often
    /// than it is piped into another program, and diffs of it are useful.
    pub fn print_describe(&self, version: &str, task: Option<&str>) -> ExitCode {
        // `main` has already said the warnings (`group_warnings`).
        let groups = self.group_index(&self.named_tasks());
        let doc = match task {
            None => describe_index(
                version,
                &self.named_tasks(),
                &self.features,
                &groups,
                self.modules,
            ),
            Some(name) => {
                let full = describe_json(
                    version,
                    &self.named_tasks(),
                    &self.features,
                    &groups,
                    self.aspect_root,
                    self.modules,
                );
                match select_task(&full, name)
                    .or_else(|| select_group(&full, name))
                    .or_else(|| select_builtin(&full, name))
                    .or_else(|| select_feature(&full, name))
                {
                    Some(t) => t,
                    None => {
                        let want = name.trim().trim_start_matches("aspect ").trim();
                        let rest = "Run `aspect describe` for the list of commands and features.";
                        match describe_suggestion(&full, want) {
                            Some(c) => errln!(
                                "error: no command or feature {name:?}; did you mean {c:?}? {rest}"
                            ),
                            None => errln!("error: no command or feature {name:?}. {rest}"),
                        }
                        return ExitCode::FAILURE;
                    }
                }
            }
        };
        match serde_json::to_string_pretty(&doc) {
            Ok(s) => {
                outln!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                errln!("error: failed to serialize the CLI surface: {e}");
                ExitCode::FAILURE
            }
        }
    }

    /// Render `aspect feature [<name>]` and return the process exit code.
    ///
    /// With no name, lists every active feature (keyed by the kebab slug the
    /// user passes back in). With a name, prints just that feature's flags. An
    /// unknown name lists the valid ones on stderr and exits 2.
    pub fn print_feature_help(&self, version: &str, name: Option<&str>) -> ExitCode {
        let reserved = shorthand_reserved(&self.tasks, &self.features);
        let mut blocks: Vec<(&dyn FeatureLike<'_>, FeatureBlock)> = self
            .features
            .iter()
            .filter(|f| !internal_feature(**f, self.modules))
            .filter_map(|f| feature_block(*f, &reserved).map(|b| (*f, b)))
            .collect();
        blocks.sort_by(|(a, _), (b, _)| a.name().cmp(&b.name()));

        match name {
            None => {
                out!(
                    "{}",
                    render_feature_list(
                        version,
                        &blocks,
                        color::stdout_supports_color(),
                        &self.layout.glyphs,
                    )
                );
                ExitCode::SUCCESS
            }
            Some(name) => match blocks.iter().find(|(f, _)| f.name() == name) {
                Some((feat, block)) => {
                    let coverage = shorthand_coverage(block, &self.named_tasks());
                    let help = render_feature_detail(
                        version,
                        *feat,
                        block,
                        &coverage,
                        self.aspect_root,
                        self.modules,
                        &self.layout.glyphs,
                    )
                    .render_help();
                    crate::print_clap_output(&help, crate::ClapStream::Stdout);
                    ExitCode::SUCCESS
                }
                None => {
                    let valid: Vec<String> = blocks.iter().map(|(f, _)| f.name()).collect();
                    let label = if color::console_supports_color() {
                        help_palette().paint("label.error", "error:")
                    } else {
                        "error:".to_string()
                    };
                    errln!(
                        "{label} unknown feature {name:?}{}",
                        suggest::did_you_mean_then(
                            name,
                            valid.iter().map(String::as_str),
                            ". ",
                            &format!("Valid features: {}", valid.join(", "))
                        )
                    );
                    ExitCode::from(2)
                }
            },
        }
    }
}

impl Dispatch {
    /// Build the merged `Arguments` for the selected task.
    pub fn task_args<'v>(&self, task: &dyn TaskLike<'v>, heap: Heap<'v>) -> Arguments<'v> {
        let leaf = deepest_subcommand(&self.matches).expect("dispatch built from valid matches");
        merge_args(task.args(), task.overrides(), leaf, heap, Scope::Task)
    }

    /// Build the merged `Arguments` for a feature implementation invocation.
    pub fn feature_args<'v>(&self, feat: &dyn FeatureLike<'v>, heap: Heap<'v>) -> Arguments<'v> {
        let leaf = deepest_subcommand(&self.matches).expect("dispatch built from valid matches");
        let prefix = feat.name();
        merge_args(
            feat.args(),
            feat.overrides(),
            leaf,
            heap,
            Scope::Feature(&prefix),
        )
    }
}

// ── Scope: how an arg's Clap key is derived ────────────────────────────────

#[derive(Copy, Clone)]
enum Scope<'a> {
    Task,
    Feature(&'a str),
}

fn clap_id(scope: Scope<'_>, name: &str, arg: &Arg) -> String {
    match scope {
        Scope::Task => name.to_owned(),
        // Always prefixed, even under a `long` override, so a feature ID can
        // never collide with a bare task arg ID. Long-flag collisions are
        // resolved in `task_command` (the task's arg wins).
        Scope::Feature(prefix) => {
            let long = arg
                .long_override()
                .map(str::to_owned)
                .unwrap_or_else(|| name.replace('_', "-"));
            if prefix.is_empty() {
                long
            } else {
                format!("{}:{}", prefix, long)
            }
        }
    }
}

fn long_flag(scope: Scope<'_>, name: &str, arg: &Arg) -> String {
    if let Some(lo) = arg.long_override() {
        return lo.to_owned();
    }
    match scope {
        Scope::Task => name.replace('_', "-"),
        Scope::Feature(prefix) => {
            let long = name.replace('_', "-");
            if prefix.is_empty() {
                long
            } else {
                format!("{}:{}", prefix, long)
            }
        }
    }
}

// ── Arg → ClapArg ──────────────────────────────────────────────────────────

/// Build the clap argument for one declared [`Arg`].
///
/// One subtlety is worth stating up front, because clap's two notions of
/// "needed" do not line up with AXL's one. For a positional, `num_args` is
/// cardinality — clap reads `num_args(1..=1)` as "one value if given at all" —
/// so a `minimum = 1` positional parses as absent unless `required` is set too,
/// and the task then indexes an empty list. But a declared default already
/// meets the minimum with nothing typed, and clap checks `required` against
/// argv rather than against the defaults it is about to apply, so marking a
/// defaulted positional required refuses the bare command its default exists to
/// serve. Requiredness is therefore a minimum with no default to meet it, and
/// [`describe_arg`] derives it the same way so the help and the JSON surface
/// cannot disagree.
fn arg_to_clap(scope: Scope<'_>, name: &str, arg: &Arg) -> ClapArg {
    let id = clap_id(scope, name, arg);
    let long = long_flag(scope, name, arg);
    match arg {
        Arg::String {
            required,
            default,
            short,
            values,
            description,
            bare,
            ..
        } => {
            let mut it = ClapArg::new(id.clone())
                .long(long.clone())
                .value_name(long)
                .short(short_char(short))
                .help(help_text(description))
                .required(*required)
                .default_value(default.clone())
                .hide_default_value(default.is_empty());
            it = if let Some(values) = values {
                it.value_parser(PossibleValuesParser::new(values))
            } else {
                it.value_parser(value_parser!(String))
            };
            // `bare = "…"` makes a valueless `--flag` legal. `require_equals` keeps
            // the next argv token from being swallowed as the value, so
            // `--remote //foo` parses as bare flag + target rather than
            // `--remote=//foo` (same shape as the Boolean arm below).
            if let Some(bare) = bare {
                it = it
                    .num_args(0..=1)
                    .require_equals(true)
                    .default_missing_value(bare.clone());
            }
            it
        }
        Arg::Boolean {
            required,
            default,
            short,
            description,
            ..
        } => ClapArg::new(id)
            .long(long.clone())
            .value_name(long)
            .short(short_char(short))
            .help(help_text(description))
            .required(*required)
            .default_value(if *default { "true" } else { "false" })
            .value_parser(value_parser!(bool))
            .num_args(0..=1)
            .require_equals(true)
            .default_missing_value("true"),
        Arg::Int {
            required,
            default,
            short,
            description,
            ..
        } => ClapArg::new(id)
            .long(long.clone())
            .value_name(long)
            .short(short_char(short))
            .help(help_text(description))
            .required(*required)
            .default_value(default.to_string())
            .value_parser(value_parser!(i32)),
        Arg::UInt {
            required,
            default,
            short,
            description,
            ..
        } => ClapArg::new(id)
            .long(long.clone())
            .value_name(long)
            .short(short_char(short))
            .help(help_text(description))
            .required(*required)
            .default_value(default.to_string())
            .value_parser(value_parser!(u32)),
        Arg::Positional {
            minimum,
            maximum,
            default,
            description,
        } => {
            let mut it = ClapArg::new(id.clone())
                .value_parser(value_parser!(String))
                .value_name(id)
                .help(help_text(description))
                // Cardinality is not requiredness; see this function's docs.
                .required(*minimum >= 1 && default.is_none())
                .num_args(*minimum as usize..=*maximum as usize);
            if let Some(default) = default {
                it = it.default_values(default);
            }
            it
        }
        Arg::TrailingVarArgs { description } => ClapArg::new(id.clone())
            .value_parser(value_parser!(String))
            .value_name(id)
            .help(help_text(description))
            .allow_hyphen_values(true)
            .last(true)
            .num_args(0..),
        // Nobody types this flag: it is the channel `route_unrecognized_flags`
        // rewrites collected tokens onto, so they arrive through the same
        // `ArgMatches` as everything else. `task_command`'s prose footer is what
        // the reader gets instead.
        Arg::Passthrough { .. } => ClapArg::new(id)
            .long(long.clone())
            .value_name(long)
            .action(ArgAction::Append)
            .value_parser(value_parser!(String))
            .allow_hyphen_values(true)
            .require_equals(true)
            .hide(true),
        Arg::StringList {
            required,
            default,
            short,
            description,
            ..
        } => {
            let mut it = ClapArg::new(id)
                .long(long.clone())
                .value_name(long)
                .short(short_char(short))
                .help(help_text(description))
                .action(ArgAction::Append)
                .required(*required)
                .value_parser(value_parser!(String));
            if !default.is_empty() {
                it = it.default_values(default.iter().cloned());
            }
            it
        }
        Arg::BooleanList {
            required,
            default,
            short,
            description,
            ..
        } => {
            let mut it = ClapArg::new(id)
                .long(long.clone())
                .value_name(long)
                .short(short_char(short))
                .help(help_text(description))
                .action(ArgAction::Append)
                .required(*required)
                .value_parser(value_parser!(bool))
                .num_args(0..=1)
                .default_missing_value("true");
            if !default.is_empty() {
                it = it.default_values(default.iter().map(|&b| if b { "true" } else { "false" }));
            }
            it
        }
        Arg::IntList {
            required,
            default,
            short,
            description,
            ..
        } => {
            let mut it = ClapArg::new(id)
                .long(long.clone())
                .value_name(long)
                .short(short_char(short))
                .help(help_text(description))
                .action(ArgAction::Append)
                .required(*required)
                .value_parser(value_parser!(i32));
            if !default.is_empty() {
                it = it.default_values(default.iter().map(|i| i.to_string()));
            }
            it
        }
        Arg::UIntList {
            required,
            default,
            short,
            description,
            ..
        } => {
            let mut it = ClapArg::new(id)
                .long(long.clone())
                .value_name(long)
                .short(short_char(short))
                .help(help_text(description))
                .action(ArgAction::Append)
                .required(*required)
                .value_parser(value_parser!(u32));
            if !default.is_empty() {
                it = it.default_values(default.iter().map(|u| u.to_string()));
            }
            it
        }
        Arg::Custom { .. } => unreachable!("Custom args are not CLI-exposed"),
    }
}

// Apply a config.axl override to the just-built ClapArg: sets the default
// (shown in help unless empty) and drops `required` (the user has supplied the
// value, just not on the CLI). An int wider than the flag's 32 bits is not set
// as the default, which Clap would refuse to parse; help names it in the
// flag's text instead of the schema default it hides, and `merge_args` layers
// the override on either way.
fn with_override(mut clap_arg: ClapArg, arg: &Arg, override_strings: &[String]) -> ClapArg {
    let fits_flag = |v: &String| match arg {
        Arg::Int { .. } | Arg::IntList { .. } => v.parse::<i32>().is_ok(),
        Arg::UInt { .. } | Arg::UIntList { .. } => v.parse::<u32>().is_ok(),
        _ => true,
    };
    if !override_strings.iter().all(fits_flag) {
        let help = clap_arg
            .get_help()
            .map(|h| format!("{h} "))
            .unwrap_or_default();
        return clap_arg
            .hide_default_value(true)
            .help(format!("{help}[default: {}]", override_strings.join(" ")))
            .required(false);
    }
    clap_arg = match arg {
        Arg::StringList { .. }
        | Arg::BooleanList { .. }
        | Arg::IntList { .. }
        | Arg::UIntList { .. }
        | Arg::TrailingVarArgs { .. }
        | Arg::Passthrough { .. } => clap_arg.default_values(override_strings.iter().cloned()),
        _ => {
            if let Some(v) = override_strings.first() {
                clap_arg
                    .hide_default_value(v.is_empty())
                    .default_value(v.clone())
            } else {
                clap_arg
            }
        }
    };
    clap_arg.required(false)
}

// ── Unrecognized-flag routing ──────────────────────────────────────────────
//
// Clap's contract is that an undeclared flag is a mistake, which is wrong for a
// task that wraps another tool: `aspect build --remote_download_all //...` is a
// perfectly good Bazel command line, and failing it with "unexpected argument"
// forced the flag to be re-spelled as `--bazel-flag=--remote_download_all`. That
// wrapper remains the way to pass a flag whose name collides with one of the
// task's own; it is not the only way in.
//
// A task opts out by declaring `args.passthrough(position = …)`. Before argv
// reaches Clap, the tokens Clap would reject are rewritten onto that arg's
// hidden long flag, so the parse succeeds and the task reads them off
// `ctx.args` like any other value. Which bucket a flag lands in is decided the
// way Bazel decides it — by whether the flag was typed before or after the
// command name. A task that declares no bucket is left exactly as it was: its
// unknown flags still reach Clap and still fail the parse.
//
// ## Single source of truth
//
// "Recognized" means one thing here: present in the built Clap surface
// ([`recognized_flags`]) for the slot the token was typed in. Nothing in this
// module keeps its own list of flag names, so a flag added anywhere in the Clap
// tree — a root global, a task arg, a feature arg, or one Clap generates itself
// like `--help` — is excluded from routing the moment it is declared, with no
// second place to update. Clap propagates only globals into a subcommand, so a
// root-only flag (`--version`) is recognized before the task name and forwarded
// after it, matching what Clap itself would accept in each position. The same
// surface names this CLI's flag namespaces (`--workflows:`, `--task:`), and a
// flag typed in one is never forwarded, declared or not.
//
// That is also the contract for the flags handled *outside* Clap. The argv
// inspection that precedes parsing is the credential-helper interception in
// `main`, which matches a subcommand name (`aspect get`), not a flag, and
// `strip_tui`, which takes `--tui` out of argv altogether, so neither leaves a
// flag in argv that it also acts on; a `--tui` it keeps is a Bazel flag's value
// (`--test_arg --tui`), which the router forwards as typed, so `--tui` is
// declared on the help surface alone (`Surface::Help`). **A flag intercepted
// before Clap and left in argv must still be declared to Clap** (hidden if it
// should not appear in help), or the router will treat it as unrecognized and
// forward it to the wrapped tool while the interception also acts on it. The
// `no_flag_is_routed_where_clap_accepts_it` test enforces the declared half of
// this.

/// One flag token, reduced to what a lookup against the declared args needs.
enum Flag<'t> {
    /// `--name`, and whether the token carries its value (`--name=value`).
    Long { name: &'t str, has_value: bool },
    /// The characters after a single `-`. Clap reads `-k` as one short, `-ks` as
    /// a cluster of two, and `-j8` as a short with its value attached, so the
    /// whole run has to be examined rather than just the first character.
    Short(&'t str),
}

impl Flag<'_> {
    /// Whether the token carries its own value, so the following argv token
    /// cannot be it.
    fn has_attached_value(&self) -> bool {
        match self {
            Self::Long { has_value, .. } => *has_value,
            Self::Short(shorts) => shorts.chars().count() > 1,
        }
    }
}

/// Split a flag token into what Clap would look up, or `None` when the token is
/// not a flag at all (`-` and `--` are values and separators).
fn parse_flag(token: &str) -> Option<Flag<'_>> {
    if let Some(long) = token.strip_prefix("--") {
        let name = long.split('=').next().unwrap_or(long);
        return (!name.is_empty()).then_some(Flag::Long {
            name,
            has_value: long.len() > name.len(),
        });
    }
    let shorts = token.strip_prefix('-')?;
    (!shorts.is_empty()).then_some(Flag::Short(shorts))
}

/// Every flag `cmd` declares, for the router to match against.
///
/// Requires a [`Command::build`]-ed tree: the args Clap generates rather than
/// receives — `--help`, `-h`, and `--version` where it is not disabled — only
/// appear after that call. Skipping it would leave them looking unrecognized,
/// which is why `main` builds the root command before routing.
fn recognized_flags(cmd: &Command) -> impl Iterator<Item = &ClapArg> {
    cmd.get_arguments()
}

/// How many argv tokens a declared flag occupies — itself, plus one when its
/// value is a separate token — or `None` when `declared` does not declare it.
///
/// The span is what both scans advance by: a declared flag's value must never be
/// examined as a flag of its own (`--coverage-tool genhtml`) or mistaken for a
/// command name (`--task:name build build`).
///
/// `next` is the token after the flag. A flag whose value is optional and may
/// be a separate token (`args.boolean_list`: `--flags false`) takes it the way
/// Clap does, when it is not hyphen-led. Passing `None` never takes it.
fn declared_span(declared: &[&ClapArg], flag: &Flag<'_>, next: Option<&str>) -> Option<usize> {
    let takes_next = |arg: &ClapArg| {
        takes_separate_value(arg)
            || (takes_optional_separate_value(arg)
                && next.is_some_and(|next| !next.starts_with('-')))
    };
    match flag {
        Flag::Long { name, has_value } => {
            let arg = declared.iter().copied().find(|arg| {
                arg.get_long() == Some(name)
                    || arg
                        .get_all_aliases()
                        .is_some_and(|aliases| aliases.contains(name))
            })?;
            Some(1 + usize::from(!has_value && takes_next(arg)))
        }
        Flag::Short(shorts) => short_span(declared, shorts, takes_next),
    }
}

/// The span of a short token, or `None` unless *every* character resolves to a
/// declared short.
///
/// Clap accepts a run of shorts as a cluster, so a token is only recognized when
/// the whole of it is: `-vv` is two declared `-v`, while `-vx` is neither a
/// cluster nor a value and must be treated as unknown. The first character that
/// takes a value ends the walk — the rest of the token is that value.
/// `takes_next` says whether a short whose value is not attached takes the
/// token after it.
fn short_span(
    declared: &[&ClapArg],
    shorts: &str,
    takes_next: impl Fn(&ClapArg) -> bool,
) -> Option<usize> {
    for (offset, c) in shorts.char_indices() {
        let arg = declared.iter().copied().find(|arg| {
            arg.get_short() == Some(c)
                || arg
                    .get_all_short_aliases()
                    .is_some_and(|aliases| aliases.contains(&c))
        })?;
        if takes_separate_value(arg) || takes_optional_separate_value(arg) {
            let value_attached = offset + c.len_utf8() < shorts.len();
            return Some(1 + usize::from(!value_attached && takes_next(arg)));
        }
    }
    Some(1)
}

/// Whether this arg's value is a separate argv token rather than attachable to
/// the flag itself.
fn takes_separate_value(arg: &ClapArg) -> bool {
    if arg.is_require_equals_set() {
        return false;
    }
    match arg.get_num_args() {
        Some(range) => range.min_values() >= 1,
        // Unset means Clap's per-action default: one value for the actions that
        // take one, none for the flag-shaped actions.
        None => matches!(arg.get_action(), ArgAction::Set | ArgAction::Append),
    }
}

/// Whether this arg's value is optional and, when given, may be the next argv
/// token (`num_args(0..=1)` without `require_equals`).
fn takes_optional_separate_value(arg: &ClapArg) -> bool {
    !arg.is_require_equals_set()
        && arg
            .get_num_args()
            .is_some_and(|range| range.min_values() == 0 && range.max_values() >= 1)
}

/// The `tasks` index a task command carries in its hidden id arg — the same
/// channel [`Cmd::dispatch`] reads the selected task from after parsing.
fn task_index(cmd: &Command) -> Option<usize> {
    cmd.get_arguments()
        .find(|a| a.get_id().as_str() == TASK_ID_KEY)
        .and_then(|a| a.get_default_values().first())
        .and_then(|v| v.to_str())
        .and_then(|v| v.parse().ok())
}

/// One passthrough bucket, resolved for routing.
struct Bucket {
    /// The hidden long flag routed tokens are rewritten onto.
    channel: String,
    /// Flags that take a separate value (`-c opt`), so both tokens are
    /// collected instead of the value being left behind as a positional.
    value_flags: Vec<String>,
}

/// The bucket a task declares for `position`, or `None` if it declares none.
///
/// `value_flags` comes from the sibling arg named by `value_flags_from` — the
/// repo's config.axl override when there is one, else its declared default.
/// Reading it from a sibling arg rather than the schema is what lets a repo
/// extend the list for a Bazel wrapper's own flags without the router knowing
/// anything about Bazel.
fn bucket(
    task: &dyn TaskLike<'_>,
    position: PassthroughPosition,
    overrides: &HashMap<String, Vec<String>>,
) -> Option<Bucket> {
    let (bucket, arg) = task
        .args()
        .iter()
        .find(|(_, arg)| arg.passthrough_position() == Some(position))?;
    let value_flags = arg
        .value_flags_from()
        .map(|sibling| sibling_list(task, sibling, overrides).to_vec())
        .unwrap_or_default();
    Some(Bucket {
        channel: long_flag(Scope::Task, bucket, arg),
        value_flags,
    })
}

/// A passthrough bucket's sibling list arg: the repo's config.axl override
/// when there is one, else its declared default.
fn sibling_list<'a>(
    task: &'a dyn TaskLike<'_>,
    sibling: &str,
    overrides: &'a HashMap<String, Vec<String>>,
) -> &'a [String] {
    overrides
        .get(sibling)
        .map(Vec::as_slice)
        .unwrap_or_else(|| {
            task.args()
                .get(sibling)
                .and_then(Arg::string_list_default)
                .unwrap_or_default()
        })
}

/// Call `f` with every spelling `task`'s `position` bucket forwards to the
/// tool it wraps: its `value_flags_from` and `known_flags_from` lists.
fn for_each_forwarded(
    task: &dyn TaskLike<'_>,
    position: PassthroughPosition,
    overrides: &HashMap<String, Vec<String>>,
    mut f: impl FnMut(&str),
) {
    let Some((_, arg)) = task
        .args()
        .iter()
        .find(|(_, arg)| arg.passthrough_position() == Some(position))
    else {
        return;
    };
    for sibling in [arg.value_flags_from(), arg.known_flags_from()]
        .into_iter()
        .flatten()
    {
        sibling_list(task, sibling, overrides)
            .iter()
            .for_each(|flag| f(flag));
    }
}

fn route_onto(channel: &str, token: &OsStr) -> OsString {
    let mut routed = OsString::from(format!("--{channel}="));
    routed.push(token);
    routed
}

/// The command path in argv and the task it selects.
struct Selection<'c> {
    task_index: usize,
    /// Indices naming a command — the group levels and the task itself. Never
    /// routable, and never a flag's value.
    command_path: Vec<usize>,
    /// The flags Clap accepts *at the task command*: the task's own args, every
    /// feature's hidden args, its generated `--help`, and the globals inherited
    /// from the root and any group. What a post-command token is judged against.
    declared_at_leaf: Vec<&'c ClapArg>,
    /// Every flag declared anywhere on the path, including the ones only the
    /// root accepts (`--version`). What a pre-command token is judged against —
    /// a flag declared *somewhere* but typed in the wrong slot is a misplacement
    /// for Clap to report, not something to forward.
    declared_anywhere: Vec<&'c ClapArg>,
}

/// Walk argv the way Clap will, to the leaf task command.
///
/// Descends through subcommand names, skipping over declared flags and any
/// value they carry so a value is never mistaken for a command name, and stops
/// at the first token that is neither a flag nor a subcommand. `None` when no
/// task is selected — a bare `aspect`, `aspect describe`, an unfinished group
/// path — which is also when there is nothing to route to.
fn select_command<'c>(root: &'c Command, tokens: &[Option<&str>]) -> Option<Selection<'c>> {
    // Only a global arg reaches a subcommand, so the two sets diverge as we
    // descend: `inherited` keeps what still applies, `anywhere` keeps everything
    // seen. `aspect build --version` proves the difference — Clap declares
    // `--version` at the root only and rejects it after a subcommand.
    let mut inherited: Vec<&ClapArg> = Vec::new();
    let mut anywhere: Vec<&ClapArg> = recognized_flags(root).collect();
    let mut cur = root;
    let mut command_path = Vec::new();
    let mut index = 1;
    // Set when the previous token was a flag nothing declares: the token after
    // it may be its value (`aspect --output_base /tmp/o build`), which must not
    // be read as a command name — nor end the walk, or the task after it would
    // never be found. Whether it really is a value is the task's list to say,
    // and the task is what we are still looking for.
    let mut after_unrecognized_flag = false;
    while index < tokens.len() {
        let Some(token) = tokens[index] else { break };
        if token == "--" {
            break;
        }
        if let Some(flag) = parse_flag(token) {
            let span = declared_span(&anywhere, &flag, None);
            after_unrecognized_flag = span.is_none();
            index += span.unwrap_or(1);
            continue;
        }
        let Some(sub) = cur.find_subcommand(token) else {
            // A token naming no subcommand is a positional, which only a task
            // command has — so the command path is over, unless it could be the
            // value of the unrecognized flag before it.
            if !after_unrecognized_flag {
                break;
            }
            after_unrecognized_flag = false;
            index += 1;
            continue;
        };
        after_unrecognized_flag = false;
        inherited.extend(recognized_flags(cur).filter(|arg| arg.is_global_set()));
        anywhere.extend(recognized_flags(sub));
        cur = sub;
        command_path.push(index);
        index += 1;
        // Groups (`aspect cache …`) carry no task id, so keep descending; a flag
        // typed between group levels is still pre-command.
        if let Some(task_index) = task_index(cur) {
            let mut declared_at_leaf = inherited;
            declared_at_leaf.extend(recognized_flags(cur));
            return Some(Selection {
                task_index,
                command_path,
                declared_at_leaf,
                declared_anywhere: anywhere,
            });
        }
    }
    None
}

impl Selection<'_> {
    /// Whether `flag` is spelled `--<namespace>:<name>` in a namespace the
    /// path declares flags in: a feature's (`--workflows:`) or the task
    /// options' (`--task:`). Such a flag is this CLI's, so one nothing declares
    /// is a typo or a removed option. Bazel's own flags never take that shape;
    /// a Starlark flag's label (`--//pkg:flag`) has a colon, but its part
    /// before it names no namespace.
    fn in_declared_namespace(&self, flag: &Flag<'_>) -> bool {
        let Flag::Long { name, .. } = flag else {
            return false;
        };
        let Some((namespace, _)) = name.split_once(':') else {
            return false;
        };
        self.declared_anywhere
            .iter()
            .filter_map(|arg| arg.get_long())
            .any(|long| {
                long.split_once(':')
                    .is_some_and(|(declared, _)| declared == namespace)
            })
    }

    /// Index of the token naming the leaf task command. Routed pre-command flags
    /// are re-inserted just after it, where Clap attributes them to the task.
    fn leaf_token(&self) -> usize {
        *self
            .command_path
            .last()
            .expect("a selection always names at least the task command")
    }

    /// Walk one slot and sort its tokens into a [`Routing`]. Past a `--`
    /// every token is bare.
    ///
    /// The slot decides both halves at once — which tokens are in range, and
    /// which declared flags they are judged against — so the two cannot be
    /// paired the wrong way round.
    ///
    /// An unrecognized flag contributes its own index, plus the index of the
    /// token after it when that token is its value: the flag is listed in
    /// `value_flags`, carries no attached value, and what follows is neither
    /// hyphen-led nor part of the command path. Nothing is rewritten beyond the
    /// channel prefix, so what reaches the wrapped tool is what was typed.
    ///
    /// A flag in one of this CLI's namespaces is never routed, declared or not
    /// (see [`Selection::in_declared_namespace`]).
    fn routable(
        &self,
        tokens: &[Option<&str>],
        slot: PassthroughPosition,
        value_flags: &[String],
    ) -> Routing {
        let (range, declared) = match slot {
            PassthroughPosition::PreCommand => (1..self.leaf_token(), &self.declared_anywhere),
            PassthroughPosition::PostCommand => {
                (self.leaf_token() + 1..tokens.len(), &self.declared_at_leaf)
            }
        };

        let mut routing = Routing::default();
        let mut index = range.start;
        while index < range.end {
            let Some(token) = tokens[index] else {
                routing.bare.push(index);
                index += 1;
                continue;
            };
            if token == "--" {
                routing.bare.extend(index + 1..range.end);
                break;
            }
            let Some(flag) = parse_flag(token) else {
                routing.bare.push(index);
                index += 1;
                continue;
            };
            if let Some(span) =
                declared_span(declared, &flag, tokens.get(index + 1).copied().flatten())
            {
                routing.flags.extend(index..(index + span).min(range.end));
                index += span;
                continue;
            }
            routing.flags.push(index);
            if self.in_declared_namespace(&flag) {
                index += 1;
                continue;
            }
            routing.routed.push(index);
            index += 1;
            if flag.has_attached_value() || !value_flags.iter().any(|listed| listed == token) {
                continue;
            }
            match tokens.get(index).copied().flatten() {
                Some(value) if !value.starts_with('-') && !self.command_path.contains(&index) => {
                    routing.flags.push(index);
                    routing.routed.push(index);
                    index += 1;
                }
                Some(value)
                    if parse_flag(value).is_some_and(|next| self.in_declared_namespace(&next)) =>
                {
                    routing.namespaced_values.push(index);
                }
                _ => {}
            }
        }
        routing
    }
}

/// What [`Selection::routable`] finds in one slot.
#[derive(Default)]
struct Routing {
    /// Every flag before any `--`, declared or not, with the values it takes.
    flags: Vec<usize>,
    /// The subset of `flags` to route: unrecognized flags and the values they
    /// take.
    routed: Vec<usize>,
    /// The tokens that are neither flags nor a flag's value, in order, and
    /// every token past `--`. After the task name these are what Clap reads as
    /// positionals.
    bare: Vec<usize>,
    /// Tokens in one of this CLI's namespaces typed as the separate value of a
    /// listed value flag (`--test_arg --workflows:x`). The flag does not take
    /// them, so Clap parses each as a flag of its own, refusing one nothing
    /// declares.
    namespaced_values: Vec<usize>,
}

impl<'a, 'v> Cmd<'a, 'v> {
    /// Rewrite `argv` so the flags the selected task does not declare land in
    /// its `args.passthrough()` buckets instead of failing the parse.
    ///
    /// Call with the [`Cmd::build`] command **after** [`Command::build`], before
    /// handing argv to Clap: recognition is read off that surface, and the args
    /// Clap generates rather than takes (`--help`, `-h`) are only on it once
    /// built. A flag with no bucket to go to is left as typed, so an
    /// unroutable command line still gets Clap's own error.
    ///
    /// Flags typed before the leaf command name go to the `pre_command` bucket
    /// and move to just after it, where Clap will attribute them to the
    /// subcommand; flags typed after it go to the `post_command` bucket and are
    /// rewritten in place, since a wrapped tool's flags are order-sensitive.
    ///
    /// The one exception is a flag typed between two positionals, routed or
    /// declared (`aspect build //a --keep_going //b`, `aspect build //a --watch
    /// //b`): Clap reads a positional's values as one run, even across `--`,
    /// so every flag inside the run moves, with its value, to just before the
    /// first positional. They keep the order they were typed in, so the bucket
    /// and any repeated flag still read in that order.
    /// "Before" spans the whole command path, so with a grouped task
    /// (`aspect --a cache --b diff`) both `--a` and `--b` are pre-command. A
    /// `--` ends routing on both sides: past it every token is a value.
    ///
    /// A flag the task *declares* is never routed, even typed on the wrong side
    /// of the command name (`aspect --deployment=prod build`) — Clap reports the
    /// misplacement, with the suggestion it can make and we cannot. Nor is an
    /// undeclared flag in one of this CLI's namespaces (`--workflows:<name>`,
    /// `--task:<name>`): Clap reports it as unexpected, rather than Bazel.
    ///
    /// Beyond the flags in the bucket's `value_flags` list, a routed flag never
    /// claims the token after it: the arity of a flag this CLI has never heard
    /// of is unknowable, so `--unknown_flag 8` forwards the flag and leaves `8`
    /// as a positional for the wrapped tool to reject.
    pub fn route_unrecognized_flags(&self, root: &Command, argv: Vec<OsString>) -> Vec<OsString> {
        let tokens: Vec<Option<&str>> = argv.iter().map(|token| token.to_str()).collect();
        let Some(selection) = select_command(root, &tokens) else {
            return argv;
        };
        let Some(task) = self.tasks.get(selection.task_index) else {
            return argv;
        };

        let overrides = stringify_overrides(task.overrides());
        let pre = bucket(*task, PassthroughPosition::PreCommand, &overrides);
        let post = bucket(*task, PassthroughPosition::PostCommand, &overrides);
        let pre_routing = pre.as_ref().map_or_else(Vec::new, |bucket| {
            selection
                .routable(
                    &tokens,
                    PassthroughPosition::PreCommand,
                    &bucket.value_flags,
                )
                .routed
        });
        // The slot after the task name is walked even without a bucket: its
        // positionals and declared flags decide what has to move out of the
        // run.
        let post_value_flags = post.as_ref().map_or(&[][..], |bucket| &bucket.value_flags);
        let Routing {
            flags: post_flags,
            routed: post_routing,
            bare: positionals,
            ..
        } = selection.routable(&tokens, PassthroughPosition::PostCommand, post_value_flags);
        let post_routing = if post.is_some() {
            post_routing
        } else {
            Vec::new()
        };
        let run = positionals.first().zip(positionals.last());
        let splits =
            |index: usize| run.is_some_and(|(&first, &last)| first < index && index < last);
        let lifting: Vec<usize> = post_flags
            .into_iter()
            .filter(|&index| splits(index))
            .collect();
        if pre_routing.is_empty() && post_routing.is_empty() && lifting.is_empty() {
            return argv;
        }

        // Clap only attributes a flag to the subcommand that declares it, so a
        // pre-command flag cannot be routed where it was typed; it moves to just
        // after the command name, keeping the order it was given in.
        let pre_channel = pre.map(|bucket| bucket.channel).unwrap_or_default();
        let post_channel = post.map(|bucket| bucket.channel).unwrap_or_default();
        let moved: Vec<OsString> = pre_routing
            .iter()
            .map(|&index| route_onto(&pre_channel, &argv[index]))
            .collect();
        let post_token = |index: usize, token: &OsStr| {
            if post_routing.contains(&index) {
                route_onto(&post_channel, token)
            } else {
                token.to_owned()
            }
        };
        let lifted: Vec<OsString> = lifting
            .iter()
            .map(|&index| post_token(index, &argv[index]))
            .collect();
        let mut routed = Vec::with_capacity(argv.len() + moved.len());
        for (index, token) in argv.iter().enumerate() {
            if run.is_some_and(|(&first, _)| first == index) {
                routed.extend(lifted.iter().cloned());
            }
            if pre_routing.contains(&index) || lifting.contains(&index) {
                continue;
            }
            routed.push(post_token(index, token));
            if index == selection.leaf_token() {
                routed.extend(moved.iter().cloned());
            }
        }
        routed
    }

    /// `err` with a tip to attach the value, when the token Clap refused (the
    /// first of its name) is one in this CLI's namespaces typed as the
    /// separate value of a forwarded value flag: for `--test_arg
    /// --workflows:x`, write `--test_arg=--workflows:x`. Clap's own tip would
    /// name the closest declared flag (`--workflows`), which is not what was
    /// meant. Any other error is returned unchanged.
    ///
    /// `argv` is the command line as typed, before
    /// [`Cmd::route_unrecognized_flags`]; `root` is the surface it was routed
    /// against.
    pub fn reword_namespaced_value(
        &self,
        root: &Command,
        argv: &[OsString],
        err: clap::Error,
    ) -> clap::Error {
        use clap::error::{ContextKind, ContextValue, ErrorKind};

        if err.kind() != ErrorKind::UnknownArgument {
            return err;
        }
        let Some(ContextValue::String(refused)) = err.get(ContextKind::InvalidArg) else {
            return err;
        };
        let tokens: Vec<Option<&str>> = argv.iter().map(|token| token.to_str()).collect();
        let Some(selection) = select_command(root, &tokens) else {
            return err;
        };
        let Some(task) = self.tasks.get(selection.task_index) else {
            return err;
        };
        let overrides = stringify_overrides(task.overrides());
        // Clap refuses the first token of that name, which is the one to
        // reword only when it is a forwarded flag's value.
        let name = |token: &str| token.split('=').next().map(str::to_owned);
        let Some(index) = tokens
            .iter()
            .take_while(|token| **token != Some("--"))
            .skip(1)
            .position(|token| token.and_then(name) == name(refused))
            .map(|position| position + 1)
        else {
            return err;
        };
        let is_value = [
            PassthroughPosition::PreCommand,
            PassthroughPosition::PostCommand,
        ]
        .into_iter()
        .any(|slot| {
            bucket(*task, slot, &overrides).is_some_and(|bucket| {
                selection
                    .routable(&tokens, slot, &bucket.value_flags)
                    .namespaced_values
                    .contains(&index)
            })
        });
        if !is_value {
            return err;
        }
        let (flag, value) = (
            tokens[index - 1].unwrap_or_default(),
            tokens[index].unwrap_or_default(),
        );

        let styles = root.get_styles();
        let (valid, invalid, literal) = (
            styles.get_valid(),
            styles.get_invalid(),
            styles.get_literal(),
        );
        let msg = format!(
            "unexpected argument '{invalid}{value}{invalid:#}' found\n\n  \
             {valid}tip:{valid:#} to pass it as the value of '{literal}{flag}{literal:#}', \
             write '{valid}{flag}={value}{valid:#}'"
        );
        with_usage_and_help(ErrorKind::UnknownArgument, msg, &err, root)
    }
}

// ── Match → Arguments merge ────────────────────────────────────────────────

fn merge_args<'v>(
    schema: &SmallMap<String, Arg>,
    overrides_value: Value<'v>,
    matches: &ArgMatches,
    heap: Heap<'v>,
    scope: Scope<'_>,
) -> Arguments<'v> {
    let args = Arguments::new();
    let shorthand = match scope {
        Scope::Feature(prefix) => typed_shorthand(prefix, matches),
        Scope::Task => None,
    };
    for (name, arg) in schema.iter() {
        if name == "enabled"
            && let Some(on) = shorthand
        {
            args.insert(name.clone(), heap.alloc(on));
            args.mark_explicit(name.clone());
            continue;
        }
        // Not on the CLI at all (`args.custom`, or `config_only = True`): Clap
        // never saw it, so the value comes from the schema.
        if !arg.is_cli_exposed() {
            args.insert(name.clone(), schema_default_value(arg, heap));
            continue;
        }
        let key = clap_id(scope, name, arg);
        // A feature arg loses its Clap registration on task commands whose own
        // args claim its long flag (see `task_command`); fall back to the schema
        // default there.
        if matches.try_contains_id(&key).is_err() {
            args.insert(name.clone(), schema_default_value(arg, heap));
            continue;
        }
        if let Some(val) = clap_to_value(arg, &key, matches, heap) {
            args.insert(name.clone(), val);
        }
        // Track CLI-explicit keys so `ctx.args.is_explicit(name)` can tell
        // defaults from user-typed values downstream.
        if matches.value_source(&key) == Some(ValueSource::CommandLine) {
            args.mark_explicit(name.clone());
        }
    }

    // Layer config.axl overrides for keys the user did NOT pass on the CLI,
    // recording every key config assigned, and its value, for
    // `is_configured_key` and `configured(name)`.
    let Some(overrides) = overrides_value.downcast_ref::<Arguments>() else {
        return args;
    };
    for (k, v) in overrides.entries() {
        args.record_configured(k.clone(), v);
        let user_explicit = (k == "enabled" && shorthand.is_some())
            || schema
                .get(&k)
                .filter(|a| a.is_cli_exposed())
                .map(|a| {
                    let key = clap_id(scope, &k, a);
                    matches.try_contains_id(&key).is_ok()
                        && matches.value_source(&key) == Some(ValueSource::CommandLine)
                })
                .unwrap_or(false);
        if !user_explicit {
            args.insert(k, v);
        }
    }
    args
}

/// The value an arg resolves to without Clap: its declared default.
///
/// Two callers need it. An arg that is not CLI-exposed at all (`args.custom`,
/// or `config_only = True`) never reaches `ArgMatches` — asking for one panics
/// on an unknown id. And a feature arg can lose its registration on a task
/// command whose own args claim its long flag. Both want the same answer, in
/// the same Starlark type [`clap_to_value`] would have produced.
fn schema_default_value<'v>(arg: &Arg, heap: Heap<'v>) -> Value<'v> {
    match arg {
        Arg::Custom { default, .. } => default
            .map(|frozen| frozen.to_value())
            .unwrap_or_else(|| heap.alloc(NoneType)),
        Arg::String { default, .. } => heap.alloc_str(default).to_value(),
        Arg::Boolean { default, .. } => heap.alloc(*default),
        Arg::Int { default, .. } => heap.alloc(*default).to_value(),
        Arg::UInt { default, .. } => heap.alloc(*default).to_value(),
        Arg::Positional { default, .. } => {
            heap.alloc(AllocList(default.clone().unwrap_or_default()))
        }
        // A bucket the router never filled is simply empty.
        Arg::TrailingVarArgs { .. } | Arg::Passthrough { .. } => {
            heap.alloc(AllocList(Vec::<String>::new()))
        }
        Arg::StringList { default, .. } => heap.alloc(AllocList(default.clone())),
        Arg::BooleanList { default, .. } => heap.alloc(AllocList(default.clone())),
        Arg::IntList { default, .. } => heap.alloc(AllocList(default.clone())),
        Arg::UIntList { default, .. } => heap.alloc(AllocList(default.clone())),
    }
}

fn clap_to_value<'v>(
    arg: &Arg,
    key: &str,
    matches: &ArgMatches,
    heap: Heap<'v>,
) -> Option<Value<'v>> {
    let v = match arg {
        // Not on the CLI: `merge_args` resolves these through `schema_default`.
        Arg::Custom { .. } => return None,
        Arg::String { .. } => heap
            .alloc_str(matches.get_one::<String>(key).unwrap_or(&String::new()))
            .to_value(),
        Arg::Int { .. } => heap
            .alloc(*matches.get_one::<i32>(key).unwrap_or(&0))
            .to_value(),
        Arg::UInt { .. } => heap
            .alloc(*matches.get_one::<u32>(key).unwrap_or(&0))
            .to_value(),
        Arg::Boolean { .. } => heap.alloc(*matches.get_one::<bool>(key).unwrap_or(&false)),
        Arg::Positional { .. } | Arg::TrailingVarArgs { .. } | Arg::Passthrough { .. } => heap
            .alloc(AllocList(
                matches
                    .get_many::<String>(key)
                    .map_or(vec![], |it| it.map(|s| s.as_str()).collect()),
            )),
        Arg::StringList { .. } => heap.alloc(AllocList(
            matches
                .get_many::<String>(key)
                .unwrap_or_default()
                .map(|s| s.as_str())
                .collect::<Vec<_>>(),
        )),
        Arg::BooleanList { .. } => heap.alloc(AllocList(
            matches
                .get_many::<bool>(key)
                .unwrap_or_default()
                .copied()
                .collect::<Vec<_>>(),
        )),
        Arg::IntList { .. } => heap.alloc(AllocList(
            matches
                .get_many::<i32>(key)
                .unwrap_or_default()
                .copied()
                .collect::<Vec<_>>(),
        )),
        Arg::UIntList { .. } => heap.alloc(AllocList(
            matches
                .get_many::<u32>(key)
                .unwrap_or_default()
                .copied()
                .collect::<Vec<_>>(),
        )),
    };
    Some(v)
}

// ── Override stringification (for Clap default_value) ──────────────────────

fn stringify_overrides(overrides_value: Value<'_>) -> HashMap<String, Vec<String>> {
    let Some(args) = overrides_value.downcast_ref::<Arguments>() else {
        return HashMap::new();
    };
    args.entries()
        .into_iter()
        .map(|(k, v)| {
            let elements = if let Some(list) = ListRef::from_value(v) {
                list.iter().map(stringify_value).collect()
            } else {
                vec![stringify_value(v)]
            };
            (k, elements)
        })
        .collect()
}

fn stringify_value(v: Value<'_>) -> String {
    if let Some(s) = v.unpack_str() {
        return s.to_owned();
    }
    let s = v.to_string();
    if v.get_type() == "bool" {
        s.to_lowercase()
    } else {
        s
    }
}

// ── Per-feature help block ─────────────────────────────────────────────────
//
// Built once per feature. Each task command registers the CLI args hidden (so
// they parse but don't clutter `--help`); `aspect feature [<name>]` renders
// them, and the config-only args, for discovery via `Cmd::print_feature_help`;
// `aspect describe` reports both.
//
// ## The `--<feature>` shorthand
//
// Every feature's `enabled` arg is also a plain boolean flag named after the
// feature: `--tips` is `--tips:enabled=true`, `--tips=false` is
// `--tips:enabled=false`. It is its own hidden Clap arg (see
// [`shorthand_arg`]) rather than an alias, so `merge_args` can resolve it to
// `enabled` with the same precedence over config.axl, and
// `Cmd::feature_flag_conflict` can name both spellings when they disagree (a
// clap usage error, exit 2). A shorthand is skipped when its flag
// is already spoken for: on every task when it is the CLI's own, a feature
// arg's long flag (`deployment` is taken by its own `--deployment` arg) or a
// startup option a pre-command passthrough bucket forwards
// ([`shorthand_reserved`]), and on one task when that task's own args claim it
// or its post-command bucket forwards it ([`shorthand_taken_on`]): a feature
// named `profile` leaves `aspect build --profile=p` to Bazel.
// `--<feature>:enabled` keeps working either way.

struct FeatureBlock {
    /// Args exposed as flags, with config.axl overrides baked into their defaults.
    args: Vec<(String, Arg)>,
    /// Args only config.axl can set.
    config_args: Vec<(String, Arg)>,
    heading: String,
    prefix: String,
    /// The bare `--<prefix>` flag for `enabled`, unless [`shorthand_reserved`]
    /// holds it.
    shorthand: Option<String>,
}

/// Long flags (without `--`) no feature's shorthand may take on any task: the
/// CLI's own (`--help`, `--version`, `--tui`, the `--task:*` options), every feature
/// arg's long flag, which a `long` override can leave unprefixed, and every
/// spelling a task's pre-command passthrough bucket forwards (Bazel's startup
/// options). The last is global rather than per task because the router
/// leaves a flag typed before the task name alone when any command in the
/// tree declares it.
fn shorthand_reserved(
    tasks: &[&dyn TaskLike<'_>],
    features: &[&dyn FeatureLike<'_>],
) -> HashSet<String> {
    let mut reserved: HashSet<String> = ["help", "version", "tui"].map(str::to_owned).into();
    reserved.extend(
        task_option_args()
            .iter()
            .filter_map(|arg| arg.get_long().map(str::to_owned)),
    );
    let names: HashSet<String> = features.iter().map(|f| f.name()).collect();
    for feat in features {
        let prefix = feat.name();
        reserved.extend(
            feat.args()
                .iter()
                .filter(|(_, arg)| arg.is_cli_exposed())
                .map(|(name, arg)| long_flag(Scope::Feature(&prefix), name, arg)),
        );
    }
    for task in tasks {
        let overrides = stringify_overrides(task.overrides());
        for_each_forwarded(*task, PassthroughPosition::PreCommand, &overrides, |flag| {
            if let Some(name) = flag.strip_prefix("--")
                && names.contains(name)
            {
                reserved.insert(name.to_owned());
            }
        });
    }
    reserved
}

/// The names in `wanted` (feature shorthands, without `--`) that `task` takes
/// for itself: its own args' names and long flags, and the spellings its
/// post-command passthrough bucket forwards, so `aspect build --profile=p`
/// still reaches Bazel when a feature is named `profile`. `overrides` are the
/// task's config.axl values, which can replace the forwarded lists.
fn shorthand_taken_on(
    task: &dyn TaskLike<'_>,
    overrides: &HashMap<String, Vec<String>>,
    wanted: &HashSet<&str>,
) -> HashSet<String> {
    let mut taken: HashSet<String> = claimed_by_task(task)
        .into_iter()
        .filter(|name| wanted.contains(name.as_str()))
        .collect();
    for_each_forwarded(task, PassthroughPosition::PostCommand, overrides, |flag| {
        if let Some(name) = flag.strip_prefix("--")
            && wanted.contains(name)
        {
            taken.insert(name.to_owned());
        }
    });
    taken
}

/// A feature's shorthand as `aspect describe` and `aspect feature <name>`
/// report it, with the commands it is not registered on (see
/// [`shorthand_taken_on`]), `aspect build` and `aspect test` first and the rest
/// sorted. `None` when it is reserved, or taken on every task.
fn shorthand_coverage(
    block: &FeatureBlock,
    tasks: &[&dyn TaskLike<'_>],
) -> (Option<String>, Vec<String>) {
    let Some(shorthand) = &block.shorthand else {
        return (None, vec![]);
    };
    let wanted: HashSet<&str> = [shorthand.as_str()].into();
    let mut unavailable: Vec<String> = tasks
        .iter()
        .filter(|task| {
            let overrides = stringify_overrides(task.overrides());
            !shorthand_taken_on(**task, &overrides, &wanted).is_empty()
        })
        .map(|task| command_line(*task))
        .collect();
    // Task order varies between runs; the help note names only the first few.
    unavailable.sort_by_key(|c| {
        let rank = ["aspect build", "aspect test"]
            .iter()
            .position(|first| c == first)
            .unwrap_or(2);
        (rank, c.clone())
    });
    if !tasks.is_empty() && unavailable.len() == tasks.len() {
        return (None, vec![]);
    }
    (Some(shorthand.clone()), unavailable)
}

/// `aspect <group…> <kind>`, how a task is typed.
fn command_line(task: &dyn TaskLike<'_>) -> String {
    let mut path = task.group().clone();
    path.push(task.kind());
    format!("aspect {}", path.join(" "))
}

/// The Clap id of a feature's shorthand. `@` never appears in an arg's long
/// flag, so it cannot collide with a feature arg's `<prefix>:<long>` id.
fn shorthand_id(prefix: &str) -> String {
    format!("{prefix}:@shorthand")
}

/// The hidden `--<prefix>` flag. No default value, so `ValueSource` tells
/// `merge_args` whether it was typed.
fn shorthand_arg(prefix: &str) -> ClapArg {
    ClapArg::new(shorthand_id(prefix))
        .long(prefix.to_owned())
        .value_name(prefix.to_owned())
        .value_parser(value_parser!(bool))
        .num_args(0..=1)
        .require_equals(true)
        .default_missing_value("true")
        .hide(true)
}

/// The value typed for a feature's shorthand on this command line, if any.
fn typed_shorthand(prefix: &str, matches: &ArgMatches) -> Option<bool> {
    let id = shorthand_id(prefix);
    if matches.try_contains_id(&id).is_err()
        || matches.value_source(&id) != Some(ValueSource::CommandLine)
    {
        return None;
    }
    matches.get_one::<bool>(&id).copied()
}

/// Whether `feat` is an internal switch of the builtins: defined under
/// `private/feature/` of the builtin module (`@aspect`, as the `Bridge` a
/// run the TUI shows reports with is), which only the CLI itself sets.
/// Left out of `aspect feature` and `aspect describe`, its flags parsed as
/// any feature's. A repository's own feature is never one, wherever it is.
fn internal_feature(feat: &dyn FeatureLike<'_>, modules: &[Mod]) -> bool {
    modules
        .iter()
        .filter(|m| !m.is_root() && m.name == axl_runtime::module::AXL_BUILTIN_MODULE_NAME)
        .any(|m| {
            feat.path()
                .strip_prefix(&m.root)
                .is_ok_and(|rel| rel.starts_with("private/feature"))
        })
}

fn feature_block(feat: &dyn FeatureLike<'_>, reserved: &HashSet<String>) -> Option<FeatureBlock> {
    let (mut args, config_args): (Vec<(String, Arg)>, Vec<(String, Arg)>) = feat
        .args()
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .partition(|(_, v)| v.is_cli_exposed());
    if args.is_empty() && config_args.is_empty() {
        return None;
    }

    // Bake config.axl overrides into the schema defaults so `--help` shows them.
    for (k, vals) in stringify_overrides(feat.overrides()) {
        let Some((_, arg)) = args.iter_mut().find(|(name, _)| name == &k) else {
            continue;
        };
        let Some(first) = vals.first() else { continue };
        match arg {
            Arg::Boolean { default, .. } => *default = first == "true",
            Arg::String { default, .. } => *default = first.clone(),
            Arg::Int { default, .. } => {
                if let Ok(v) = first.parse() {
                    *default = v;
                }
            }
            Arg::UInt { default, .. } => {
                if let Ok(v) = first.parse() {
                    *default = v;
                }
            }
            _ => {}
        }
    }

    let heading = format!("{} Options", feat.display_name());
    let prefix = feat.name();
    let shorthand = (!prefix.is_empty()
        && !reserved.contains(&prefix)
        && args.iter().any(|(name, _)| name == "enabled"))
    .then(|| prefix.clone());
    Some(FeatureBlock {
        args,
        config_args,
        heading,
        prefix,
        shorthand,
    })
}

// ── `aspect describe` rendering ────────────────────────────────────────────

/// One CLI argument, described by the flag string a caller would actually type.
///
/// `scope` decides that string: task args are bare kebab (`--scope`), feature
/// args carry their feature prefix (`--tips:silence`). Both go through
/// [`long_flag`], the same helper that builds the real Clap arg, so what is
/// described and what parses cannot drift.
fn describe_arg(scope: Scope<'_>, name: &str, arg: &Arg) -> serde_json::Value {
    use serde_json::json;

    // A passthrough has a `long` internally (the channel routed tokens are
    // rewritten onto) but it is not a flag a caller ever types, so it describes
    // as flagless like the positionals do.
    let flag = match arg {
        Arg::Positional { .. } | Arg::TrailingVarArgs { .. } | Arg::Passthrough { .. } => None,
        _ => Some(format!("--{}", long_flag(scope, name, arg))),
    };
    let (default, values, description, short) = match arg {
        Arg::String {
            default,
            values,
            description,
            short,
            ..
        } => (json!(default), json!(values), description, short),
        Arg::Boolean {
            default,
            description,
            short,
            ..
        } => (json!(default), json!(null), description, short),
        Arg::Int {
            default,
            description,
            short,
            ..
        } => (json!(default), json!(null), description, short),
        Arg::UInt {
            default,
            description,
            short,
            ..
        } => (json!(default), json!(null), description, short),
        Arg::StringList {
            default,
            description,
            short,
            ..
        } => (json!(default), json!(null), description, short),
        Arg::BooleanList {
            default,
            description,
            short,
            ..
        } => (json!(default), json!(null), description, short),
        Arg::IntList {
            default,
            description,
            short,
            ..
        } => (json!(default), json!(null), description, short),
        Arg::UIntList {
            default,
            description,
            short,
            ..
        } => (json!(default), json!(null), description, short),
        Arg::Positional {
            default,
            description,
            ..
        } => (json!(default), json!(null), description, &None),
        Arg::TrailingVarArgs { description } => (json!(null), json!(null), description, &None),
        Arg::Passthrough { description, .. } => (json!(null), json!(null), description, &None),
        Arg::Custom { description, .. } => (json!(null), json!(null), description, &None),
    };
    // `Arg::is_required` reports false for positionals — they carry cardinality
    // instead of a `required` flag — so a `minimum = 1` positional would read as
    // optional. Derive requiredness from the cardinality and report the bounds,
    // or a caller cannot tell `aspect run` (exactly one target) from a task that
    // takes none. A default meets the minimum on its own, so a positional
    // carrying one is not required of the caller.
    let (required, minimum, maximum) = match arg {
        Arg::Positional {
            minimum,
            maximum,
            default,
            ..
        } => (
            *minimum >= 1 && default.is_none(),
            json!(minimum),
            json!(maximum),
        ),
        _ => (arg.is_required(), json!(null), json!(null)),
    };
    json!({
        "name": name,
        "type": arg_type(arg),
        "flag": flag,
        "short": short.as_ref().map(|s| format!("-{s}")),
        "required": required,
        "minimum": minimum,
        "maximum": maximum,
        "default": default,
        "allowed_values": values,
        // Only a passthrough carries one: which side of the task name it
        // collects unrecognized flags from.
        "position": arg.passthrough_position().map(|p| p.as_str()),
        "description": description,
    })
}

/// The `type` an `aspect describe` entry reports for `arg`.
fn arg_type(arg: &Arg) -> &'static str {
    match arg {
        Arg::String { .. } => "string",
        Arg::Boolean { .. } => "boolean",
        Arg::Int { .. } => "int",
        Arg::UInt { .. } => "uint",
        Arg::StringList { .. } => "string_list",
        Arg::BooleanList { .. } => "boolean_list",
        Arg::IntList { .. } => "int_list",
        Arg::UIntList { .. } => "uint_list",
        Arg::Positional { .. } => "positional",
        Arg::TrailingVarArgs { .. } => "trailing_var_args",
        Arg::Passthrough { .. } => "passthrough",
        Arg::Custom { .. } => "custom",
    }
}

/// One arg only `.aspect/config.axl` can set, for a task's or feature's
/// `config_args` list. It has no flag, so it carries `config_only: true` and
/// the config.axl expression that sets it (`setter` is the args store, e.g.
/// `ctx.tasks["build"].args`) in place of the flag fields [`describe_arg`]
/// reports. No default: an `args.custom` one is an arbitrary Starlark value.
fn describe_config_arg(setter: &str, name: &str, arg: &Arg) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "type": arg_type(arg),
        "config_only": true,
        "config_axl": format!("{setter}.{name}"),
        "description": arg.description(),
    })
}

/// Re-type a `config.axl` override for the JSON `default` field.
///
/// [`stringify_overrides`] flattens every override to `Vec<String>` for Clap's
/// benefit. Handing that back verbatim would describe an int default as
/// `["2"]`, so scalars collapse to a single value parsed back to the arg's own
/// type and only genuine list args stay arrays.
fn override_as_default(arg: &Arg, over: &[String]) -> serde_json::Value {
    use serde_json::json;

    match arg {
        // Positional values are genuinely strings (target patterns), so they
        // stay as they came.
        Arg::StringList { .. } | Arg::Positional { .. } => json!(over),
        Arg::BooleanList { .. } => json!(over.iter().map(|v| v == "true").collect::<Vec<_>>()),
        Arg::IntList { .. } | Arg::UIntList { .. } => json!(
            over.iter()
                .map(|v| v
                    .parse::<i64>()
                    .map(|n| json!(n))
                    .unwrap_or_else(|_| json!(v)))
                .collect::<Vec<_>>()
        ),
        _ => match over.first() {
            None => json!(null),
            Some(first) => match arg {
                Arg::Boolean { .. } => json!(first == "true"),
                Arg::Int { .. } | Arg::UInt { .. } => first
                    .parse::<i64>()
                    .map(|n| json!(n))
                    .unwrap_or_else(|_| json!(first)),
                _ => json!(first),
            },
        },
    }
}

/// Every runnable command with its summary and category, every command group
/// (see [`describe_groups`]), the built-in commands (see
/// [`describe_builtins`]), and nothing else. A command's `category` is the
/// one its task declares, `null` when none; a command inside a group is
/// listed in help under its group, so its own category is only a vote toward
/// the group's.
fn describe_index(
    version: &str,
    tasks: &[&dyn TaskLike<'_>],
    features: &[&dyn FeatureLike<'_>],
    groups: &GroupIndex,
    modules: &[Mod],
) -> serde_json::Value {
    use serde_json::json;

    let mut commands: Vec<serde_json::Value> = tasks
        .iter()
        .map(|task| {
            let mut path = task.group().clone();
            path.push(task.kind());
            json!({
                "command": format!("aspect {}", path.join(" ")),
                "summary": task.summary(),
                "category": json_category(&groups.fold(task.category())),
            })
        })
        .collect();
    commands.sort_by(|a, b| a["command"].as_str().cmp(&b["command"].as_str()));

    json!({
        "aspect_cli_version": version,
        "commands": commands,
        "groups": describe_groups(groups, None),
        "builtins": describe_builtins(),
        "features": features.iter().filter(|f| !internal_feature(**f, modules)).map(|f| f.name()).collect::<Vec<_>>(),
        "next": {
            "task_detail": "aspect describe '<command without the leading `aspect `>', e.g. aspect describe 'cache diff'",
            "feature_detail": "aspect describe 'feature <name>' - e.g. aspect describe 'feature console'",
            "feature_flags": "aspect feature <name>",
        },
    })
}

/// A category for JSON: `null` when empty.
fn json_category(category: &str) -> serde_json::Value {
    if category.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::from(category)
    }
}

/// The built-in commands help lists, as `aspect describe` reports them: each
/// one's `command`, `summary` and `category`; `aspect describe <name>`
/// selects one.
fn describe_builtins() -> serde_json::Value {
    listed_builtins()
        .map(|b| {
            serde_json::json!({
                "command": format!("aspect {}", b.name),
                "summary": b.about,
                "category": json_category(b.category),
            })
        })
        .collect()
}

/// Every command group, sorted by path, as `aspect describe` reports it: its
/// `command` and `path`, the `description` its `task_group()` declarations
/// give (empty when none), the commands directly in it, and the `category`
/// `aspect --help` lists it under (see [`GroupIndex`]), `null` when none. A
/// nested group's `category` is `null`: only top-level commands are sorted
/// into sections, and a nested group's declared category counts toward its
/// parent's instead. With `labels` (the workspace root and modules) it also
/// reports the declaration that won, `defined_in`, `null` when undeclared.
fn describe_groups(groups: &GroupIndex, labels: Option<(&Path, &[Mod])>) -> serde_json::Value {
    use serde_json::json;

    groups
        .paths()
        .into_iter()
        .map(|path| {
            let category = if path.len() == 1 {
                json_category(&groups.category(&path))
            } else {
                serde_json::Value::Null
            };
            let mut described = json!({
                "command": format!("aspect {}", path.join(" ")),
                "path": path,
                "description": groups.description(&path),
                "category": category,
                "commands": groups.member_commands(&path),
            });
            if let Some((aspect_root, modules)) = labels {
                described["defined_in"] = groups
                    .defined_in(&path)
                    .map(|file| json!(defined_in_label(file, aspect_root, modules)))
                    .unwrap_or(serde_json::Value::Null);
            }
            described
        })
        .collect()
}

/// Every name `aspect describe <name>` accepts in a full [`describe_json`]
/// document: each task's, command group's and built-in command's path
/// without the leading `aspect `, and `feature <name>` for each feature.
fn describe_commands(full: &serde_json::Value) -> Vec<String> {
    let tasks = ["tasks", "groups", "builtins"]
        .iter()
        .flat_map(|key| full[key].as_array().into_iter().flatten())
        .filter_map(|t| {
            Some(
                t["command"]
                    .as_str()?
                    .trim_start_matches("aspect ")
                    .to_owned(),
            )
        });
    let features = full["features"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| Some(format!("{FEATURE_COMMAND} {}", f["name"].as_str()?)));
    tasks.chain(features).collect()
}

/// What to suggest for `want`, a name `aspect describe <name>` doesn't accept.
///
/// An exact feature slug typed without the leading `feature ` gets
/// `feature <name>`. Otherwise the [`suggest::closest`] of the
/// [`describe_commands`] and the bare feature slugs wins, so a near task and a
/// near feature compete on edits; a bare slug is suggested as
/// `feature <name>`, the form `describe` accepts.
fn describe_suggestion(full: &serde_json::Value, want: &str) -> Option<String> {
    let commands = describe_commands(full);
    let slugs: Vec<&str> = full["features"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["name"].as_str())
        .collect();
    if slugs.contains(&want) {
        return Some(format!("{FEATURE_COMMAND} {want}"));
    }
    let c = suggest::closest(
        want,
        commands
            .iter()
            .map(String::as_str)
            .chain(slugs.iter().copied()),
    )?;
    Some(if commands.iter().any(|cmd| cmd == c) {
        c.to_owned()
    } else {
        format!("{FEATURE_COMMAND} {c}")
    })
}

/// Pull one task out of a full [`describe_json`] document by its command path,
/// with or without the leading `aspect `.
fn select_task(full: &serde_json::Value, name: &str) -> Option<serde_json::Value> {
    let want = name.trim().trim_start_matches("aspect ").trim();
    full["tasks"].as_array()?.iter().find_map(|t| {
        let cmd = t["command"].as_str()?;
        (cmd.trim_start_matches("aspect ") == want).then(|| t.clone())
    })
}

/// Pull one command group out of a full [`describe_json`] document by its
/// command path, with or without the leading `aspect `.
fn select_group(full: &serde_json::Value, name: &str) -> Option<serde_json::Value> {
    select_entry(&full["groups"], name)
}

/// Pull one built-in command out of a full [`describe_json`] document by
/// its name, with or without the leading `aspect `.
fn select_builtin(full: &serde_json::Value, name: &str) -> Option<serde_json::Value> {
    select_entry(&full["builtins"], name)
}

/// The entry of `entries` (a `describe_json` array) whose `command` is
/// `name`, with or without the leading `aspect `.
fn select_entry(entries: &serde_json::Value, name: &str) -> Option<serde_json::Value> {
    let want = name.trim().trim_start_matches("aspect ").trim();
    entries.as_array()?.iter().find_map(|e| {
        let cmd = e["command"].as_str()?;
        (cmd.trim_start_matches("aspect ") == want).then(|| e.clone())
    })
}

/// Pull one feature out of a full [`describe_json`] document by the command
/// that shows its help, `feature <name>` (with or without the leading
/// `aspect `). No task path starts with `feature`: the builtin command holds
/// that top-level name, so a `feature` group fails to build.
fn select_feature(full: &serde_json::Value, name: &str) -> Option<serde_json::Value> {
    let want = name.trim().trim_start_matches("aspect ").trim();
    let slug = want
        .strip_prefix(FEATURE_COMMAND)?
        .strip_prefix(' ')?
        .trim();
    full["features"]
        .as_array()?
        .iter()
        .find(|f| f["name"] == slug)
        .cloned()
}

/// The full resolved surface as JSON: every task reachable in this repo, the
/// flags each accepts, every command group (see [`describe_groups`]), the
/// built-in commands (see [`describe_builtins`]), and the feature flags
/// accepted everywhere. A task's `category` is the one it declares, `null`
/// when none; a task inside a group is listed in help under its group, so
/// its own category is only a vote toward the group's. A task's `display`
/// is how the TUI shows its runs: `pane`, `screen`, or `terminal` for one
/// that has the terminal to itself, for which `--tui` is ignored. Its
/// `console_template_preset` is the `Console` preset it declares for each audience
/// (`human`, `agent`; `null` for the default) and whether it is `pinned`
/// (`task(console_template_preset = ...)`, `pinned(...)` for a pin). Each task
/// and feature also lists, as `config_args`, the args only
/// `.aspect/config.axl` can set (see [`describe_config_arg`]); they are
/// kept out of `args` / `flags` so every entry there stays something a
/// caller can type. A feature's
/// `shorthand` is its `--<name>` flag for `enabled` (null when skipped), and
/// `shorthand_unavailable_on` the commands that take that flag themselves or
/// forward it to the tool they wrap.
///
/// This exists because the Aspect surface is per-repo — a caller cannot know
/// what `aspect <task>` means here without asking. One call answers it.
fn describe_json(
    version: &str,
    tasks: &[&dyn TaskLike<'_>],
    features: &[&dyn FeatureLike<'_>],
    groups: &GroupIndex,
    aspect_root: &Path,
    modules: &[Mod],
) -> serde_json::Value {
    use serde_json::json;

    let described_tasks: Vec<serde_json::Value> = tasks
        .iter()
        .map(|task| {
            let kind = task.kind();
            let mut path = task.group().clone();
            path.push(kind.clone());
            let overrides = stringify_overrides(task.overrides());
            let args: Vec<serde_json::Value> = task
                .cli_args()
                .into_iter()
                .map(|(arg_name, arg)| {
                    let mut described = describe_arg(Scope::Task, arg_name, arg);
                    // A config.axl override is what the caller will actually
                    // get, so report it as the default and say where it came
                    // from rather than showing the unreachable schema value.
                    if let Some(over) = overrides.get(arg_name)
                        && let Some(obj) = described.as_object_mut()
                    {
                        obj.insert("default".into(), override_as_default(arg, over));
                        obj.insert("default_from_config".into(), json!(true));
                    }
                    described
                })
                .collect();
            json!({
                "command": format!("aspect {}", path.join(" ")),
                "path": path,
                "name": kind,
                "summary": task.summary(),
                "description": task.description(),
                "category": json_category(&groups.fold(task.category())),
                "display": task.display().as_str(),
                "console_template_preset": {
                    "human": task.console_template_preset().human,
                    "agent": task.console_template_preset().agent,
                    "pinned": task.console_template_preset().pinned,
                },
                "defined_in": defined_in_label(task.path(), aspect_root, modules),
                "args": args,
                "config_args": task
                    .config_args()
                    .into_iter()
                    .map(|(arg_name, arg)| describe_config_arg(&task_config_setter(*task), arg_name, arg))
                    .collect::<Vec<_>>(),
            })
        })
        .collect();

    let reserved = shorthand_reserved(tasks, features);
    let described_features: Vec<serde_json::Value> = features
        .iter()
        .filter(|feat| !internal_feature(**feat, modules))
        .filter_map(|feat| {
            let block = feature_block(*feat, &reserved)?;
            let (shorthand, unavailable) = shorthand_coverage(&block, tasks);
            // `feature_block` bakes scalar overrides into its schema but skips
            // list-valued ones, so re-apply them here for the same reason task
            // args do it: a caller must see the default execution will use, not
            // one it can never observe.
            let overrides = stringify_overrides(feat.overrides());
            let flags: Vec<serde_json::Value> = block
                .args
                .iter()
                .map(|(arg_name, arg)| {
                    let mut described = describe_arg(Scope::Feature(&block.prefix), arg_name, arg);
                    if let Some(over) = overrides.get(arg_name)
                        && let Some(obj) = described.as_object_mut()
                    {
                        obj.insert("default".into(), override_as_default(arg, over));
                        obj.insert("default_from_config".into(), json!(true));
                    }
                    described
                })
                .collect();
            Some(json!({
                "name": feat.name(),
                "summary": feat.summary(),
                "description": feat.description(),
                "defined_in": defined_in_label(feat.path(), aspect_root, modules),
                "shorthand": shorthand.as_ref().map(|s| format!("--{s}")),
                "shorthand_unavailable_on": unavailable,
                "flags": flags,
                "config_args": block
                    .config_args
                    .iter()
                    .map(|(arg_name, arg)| describe_config_arg(&feature_config_setter(*feat), arg_name, arg))
                    .collect::<Vec<_>>(),
            }))
        })
        .collect();

    json!({
        "aspect_cli_version": version,
        "tasks": described_tasks,
        "groups": describe_groups(groups, Some((aspect_root, modules))),
        "builtins": describe_builtins(),
        "features": described_features,
    })
}

// ── `aspect feature` rendering ─────────────────────────────────────────────

/// Render the `aspect feature` listing: one row per feature, keyed by the
/// kebab slug the user passes to `aspect feature <name>`, with its summary.
fn render_feature_list(
    version: &str,
    blocks: &[(&dyn FeatureLike<'_>, FeatureBlock)],
    color: bool,
    glyphs: &Glyphs,
) -> String {
    let width = blocks
        .iter()
        .map(|(f, _)| f.name().len())
        .max()
        .unwrap_or(0);
    let palette = color.then(help_palette);
    let paint = |role: &str, text: &str| match &palette {
        Some(p) => p.paint(role, text),
        None => text.to_string(),
    };
    let mut out = format!(
        "{}\n\n{}\n",
        glyphs.banner(banner::line_colored(version, palette.as_deref())),
        paint("title", "Features:")
    );
    for (feat, _) in blocks {
        let slug = feat.name();
        let pad = " ".repeat(width - slug.len() + 2);
        out.push_str(&format!(
            "  {}{}{}\n",
            paint("strong", &slug),
            pad,
            feat.summary()
        ));
    }
    out.push_str(
        "\nRun `aspect feature <NAME>` to see a feature's flags and its config.axl-only args.\n",
    );
    out
}

/// Build the `aspect feature <name>` help command: the feature's prose (or its
/// "defined in" line when it has none) above its flags, rendered with the same
/// clap formatting the flags used to get inline in each task's `--help`, then
/// the args only `.aspect/config.axl` can set (see [`config_args_section`]).
/// The `--<name>` shorthand shares the `enabled` row (`--tips, --tips:enabled`);
/// the command is only rendered, never parsed, so that row's long can carry both.
/// `coverage` is [`shorthand_coverage`]'s answer: a shorthand some commands
/// take for themselves gets a note naming them.
fn render_feature_detail(
    version: &str,
    feat: &dyn FeatureLike<'_>,
    block: &FeatureBlock,
    coverage: &(Option<String>, Vec<String>),
    aspect_root: &Path,
    modules: &[Mod],
    glyphs: &Glyphs,
) -> Command {
    let context = format!(
        "\x1b[3m{}\x1b[0m feature defined in \x1b[3m{}\x1b[0m",
        feat.export_name().unwrap_or_default(),
        defined_in_label(feat.path(), aspect_root, modules),
    );
    let body = if !feat.description().is_empty() {
        feat.description()
    } else {
        feat.summary()
    };
    let about = if body.is_empty() {
        context
    } else {
        format!("{body}\n\n{context}")
    };
    // The about text goes through `before_help` (written verbatim), not into
    // the template itself, where a `{`-segment with no closing `}` is
    // silently dropped — same rule as the task help path.
    let mut cmd = Command::new(format!("feature {}", feat.name()))
        .no_binary_name(true)
        .disable_help_flag(true)
        .before_help(about)
        .help_template(format!(
            "{}\n\n{{before-help}}{{all-args}}{{after-help}}",
            glyphs.banner(banner::line(version))
        ));
    if let Some(section) = config_args_section(
        &feature_config_setter(feat),
        block
            .config_args
            .iter()
            .map(|(name, arg)| (name.as_str(), arg)),
    ) {
        cmd = cmd.after_help(section);
    }
    for (arg_name, arg) in block.args.iter() {
        let mut clap_arg = arg_to_clap(Scope::Feature(&block.prefix), arg_name, arg)
            .help_heading(block.heading.clone());
        if arg_name == "enabled"
            && let (Some(shorthand), unavailable) = coverage
        {
            let long = long_flag(Scope::Feature(&block.prefix), arg_name, arg);
            clap_arg = clap_arg.long(format!("{shorthand}, --{long}"));
            if !unavailable.is_empty() {
                clap_arg = clap_arg.help(format!(
                    "{}\n--{shorthand} is left to {}, which take it as their own flag or forward it to the tool they wrap; use --{long} there.",
                    arg.description().unwrap_or_default(),
                    shorthand_unavailable_list(unavailable),
                ));
            }
        }
        cmd = cmd.arg(clap_arg);
    }
    cmd
}

/// `unavailable` commands for a help line: the first few, then a count.
fn shorthand_unavailable_list(unavailable: &[String]) -> String {
    const SHOWN: usize = 4;
    let mut list = unavailable
        .iter()
        .take(SHOWN)
        .map(|c| format!("`{c}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if unavailable.len() > SHOWN {
        list.push_str(&format!(" and {} more", unavailable.len() - SHOWN));
    }
    list
}

// ── Config-only args ───────────────────────────────────────────────────────

/// Heading over the args only `.aspect/config.axl` can set.
const CONFIG_ARGS_HEADING: &str = "Set in .aspect/config.axl";

/// The config.axl store a feature's args are set through: `ctx.features[<Export>].args`.
fn feature_config_setter(feat: &dyn FeatureLike<'_>) -> String {
    format!(
        "ctx.features[{}].args",
        feat.export_name().unwrap_or_default()
    )
}

/// The help section listing `config_args` (`args.custom` and
/// `config_only = True` args), or `None` when there are none. `setter` is the
/// config.axl args store they are set through, such as
/// `ctx.tasks["build"].args` or `ctx.features[Console].args`.
///
/// These have no flag for clap to render, so the section is written by hand in
/// clap's next-line layout (name where a flag's long name starts, every
/// non-blank line of its help indented below it), closed by how
/// `.aspect/config.axl` sets them.
///
/// Current values are not shown: they would need the repo's config evaluated.
/// It goes in through `after_help`, which clap writes verbatim (a `{` in the
/// help is not template-parsed) and strips of ANSI by the same rules as
/// [`color::stdout_supports_color`].
fn config_args_section<'a>(
    setter: &str,
    config_args: impl IntoIterator<Item = (&'a str, &'a Arg)>,
) -> Option<String> {
    let mut out = format!(
        "{}\n",
        help_style("title", &format!("{CONFIG_ARGS_HEADING}:"))
    );
    let mut any = false;
    for (name, arg) in config_args {
        any = true;
        out.push_str(&format!("      {}\n", help_style("strong", name)));
        for line in arg.description().unwrap_or_default().lines() {
            if !line.is_empty() {
                out.push_str("          ");
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    if !any {
        return None;
    }
    out.push('\n');
    out.push_str(&help_style(
        "muted",
        &format!(
            "Set these as {setter}.<NAME> in .aspect/config.axl; they have no command-line flag."
        ),
    ));
    Some(out)
}

// ── Per-task subcommand assembly ───────────────────────────────────────────

/// Help heading for the `--task:*` flags on a task that shows them.
const TASK_OPTIONS_HEADING: &str = "Task Options";
/// Help heading for `-h, --help`, declared last so it closes the help output.
const GENERIC_OPTIONS_HEADING: &str = "Options";

/// `--tui[=true|false]` as `--help` lists it, on the root and on each
/// task, of the [`Surface::Help`] command alone: `main` takes the flag off
/// the command line before Clap parses it (`strip_tui`), so a parse never
/// takes it, and a value it leaves reaches the task as typed.
fn tui_arg() -> ClapArg {
    ClapArg::new("tui")
        .long("tui")
        .value_name("true|false")
        .num_args(0..=1)
        .require_equals(true)
        .default_missing_value("true")
        .hide_possible_values(true)
        .help("Run in the Aspect terminal UI (experimental); `aspect settings set console.tui auto` opens it for every command")
}

/// The `--task:*` flags, which identify and tune one task invocation.
///
/// Each is declared twice under the same id. The root declares them as hidden
/// globals, so they parse before the task name (`aspect --task:name=x build`)
/// and stay out of the root and group help. Every task command declares them
/// again (clap does not propagate a global over an arg the subcommand already
/// has), which is where `show_task_options` decides whether `--help` lists them.
fn task_option_args() -> [ClapArg; 5] {
    [
        ClapArg::new("task:name")
            .long("task:name")
            .value_name("NAME")
            .value_parser(parse_task_name)
            .help("A short name uniquely identifying this task invocation. Allowed characters: A-Za-z0-9, _, -. Useful when the same task runs multiple times in one pipeline (e.g. 'backend', 'frontend'). Defaults to '<kind>-<suffix>' if not set."),
        ClapArg::new("task:friendly-name")
            .long("task:friendly-name")
            .value_name("FRIENDLY_NAME")
            .help("A human-readable label for this task invocation, shown on status surfaces. Defaults to --task:name."),
        ClapArg::new("task-key")
            .long("task-key")
            .value_name("KEY")
            .hide(true)
            .value_parser(parse_task_name)
            .help("Deprecated alias for --task:name; will be removed in a future release."),
        ClapArg::new("task:id")
            .long("task:id")
            .value_name("UUID")
            .value_parser(parse_task_uuid)
            .help("A UUID uniquely identifying this task invocation. Auto-generated if not set. A task that keeps a history (any but one declared `task(keep_history = False)`) refuses one an earlier run in it used."),
        ClapArg::new("task:timing-summary")
            .long("task:timing-summary")
            .value_name("LEVEL")
            .value_parser(parse_timing_mode)
            .default_value("detailed")
            .help("Verbosity of the phase-timing breakdown trailing the task completion line: 'none' (no timing summary), 'total' (total only), 'short' (inline phases), or 'detailed' (multi-line with descriptions; default)."),
    ]
}

/// The config.axl store a task's args are set through: `ctx.tasks["<key>"].args`.
fn task_config_setter(task: &dyn TaskLike<'_>) -> String {
    format!(
        "ctx.tasks[\"{}\"].args",
        task_key(task.group(), &task.kind())
    )
}

/// Assemble one task's clap command. `--help` lists the task's own options
/// first, then `Task Options` when the task sets `show_task_options`, then,
/// for [`Surface::Help`], `--tui` on a task it can run, then `-h, --help`,
/// then the args only `.aspect/config.axl` can set (see
/// [`config_args_section`]), then the dimmed [`help_footer`]; the features
/// paragraph of that footer shows only on a task showing its task options,
/// since both concern CI reporting.
fn task_command(
    index: usize,
    task: &dyn TaskLike<'_>,
    label: &str,
    feature_blocks: &[FeatureBlock],
    cli_header: &str,
    surface: Surface,
) -> Command {
    let kind = task.kind();
    let friendly_kind = task.friendly_kind();
    let display = if !friendly_kind.is_empty() {
        friendly_kind
    } else {
        to_display_name(&kind)
    };

    let context_line = format!(
        "\x1b[3m{}\x1b[0m task defined in \x1b[3m{}\x1b[0m",
        kind, label,
    );
    let about = if task.summary().is_empty() {
        if needs_summary_warning(task.summary(), label) {
            warn_missing_summary(&kind, label);
        }
        context_line.clone()
    } else {
        task.summary().clone()
    };
    let help_header = if task.summary().is_empty() && task.description().is_empty() {
        None
    } else {
        let body = if !task.description().is_empty() {
            task.description().clone()
        } else {
            task.summary().clone()
        };
        Some(format!("{}\n\n{}", body, context_line))
    };

    let mut cmd = Command::new(kind).about(about).disable_help_flag(true).arg(
        ClapArg::new(TASK_ID_KEY)
            .long(TASK_ID_KEY)
            .hide(true)
            .hide_default_value(true)
            .hide_short_help(true)
            .hide_possible_values(true)
            .hide_long_help(true)
            .value_parser(value_parser!(usize))
            .default_value(index.to_string()),
    );

    let overrides = stringify_overrides(task.overrides());
    let heading = format!("{} Options", display);
    for (arg_name, arg) in task.cli_args() {
        let mut clap_arg = arg_to_clap(Scope::Task, arg_name, arg).help_heading(heading.clone());
        if let Some(over) = overrides.get(arg_name) {
            clap_arg = with_override(clap_arg, arg, over);
        }
        cmd = cmd.arg(clap_arg);
    }

    let show_task_options = task.show_task_options();
    cmd = cmd.args(task_option_args().map(|arg| {
        let hidden = !show_task_options || arg.is_hide_set();
        arg.help_heading(TASK_OPTIONS_HEADING).hide(hidden)
    }));

    // Feature flags stay parseable on the task command but are hidden from
    // `--help`; `aspect feature [<name>]` surfaces them instead (see
    // `help_footer`).
    //
    // A task's own args win a collision: a feature arg whose long flag matches
    // a task arg's name or long (e.g. a `long`-overridden `--deployment` vs the
    // auth tasks' `deployment`) is skipped, and `merge_args` falls back to its
    // schema default - the feature goes inert on that task. A feature's
    // `--<name>` shorthand yields the same way, and to the flags the task
    // forwards to the tool it wraps, leaving `--<name>:enabled`.
    let claimed = claimed_by_task(task);
    let wanted: HashSet<&str> = feature_blocks
        .iter()
        .filter_map(|block| block.shorthand.as_deref())
        .collect();
    let shorthands_taken = shorthand_taken_on(task, &overrides, &wanted);
    for block in feature_blocks {
        for (arg_name, arg) in block.args.iter() {
            if claimed.contains(&long_flag(Scope::Feature(&block.prefix), arg_name, arg)) {
                continue;
            }
            let clap_arg = arg_to_clap(Scope::Feature(&block.prefix), arg_name, arg).hide(true);
            cmd = cmd.arg(clap_arg);
        }
        if let Some(shorthand) = &block.shorthand
            && !shorthands_taken.contains(shorthand)
        {
            cmd = cmd.arg(shorthand_arg(shorthand));
        }
    }

    // Not on a task that needs the terminal, which `--tui` cannot show.
    if surface == Surface::Help && !task.internal() && task.display() != TaskDisplay::Terminal {
        cmd = cmd.arg(tui_arg().help_heading(GENERIC_OPTIONS_HEADING));
    }
    cmd = cmd.arg(
        ClapArg::new("help")
            .short('h')
            .long("help")
            .action(ArgAction::Help)
            .help("Print help")
            .help_heading(GENERIC_OPTIONS_HEADING),
    );

    // Always use a custom template so the grey "Aspect CLI v… — docs URL"
    // header lands at the top. When the task supplies its own help_header
    // body (summary/description), attach it via `before_help` — clap writes
    // that verbatim, whereas text interpolated into the template itself is
    // template-parsed, and a `{`-segment with no closing `}` is silently
    // dropped (so a description could not carry literal JSON or code).
    // Otherwise fall back to clap's `{about-with-newline}`.
    // clap renders `{before-help}` as the text plus a blank line, so that arm
    // adds no newline of its own; the fallback arm carries it explicitly.
    let about_block = match help_header {
        Some(h) => {
            cmd = cmd.before_help(h);
            "{before-help}".to_string()
        }
        None => "{about-with-newline}\n".to_string(),
    };
    if let Some(section) = config_args_section(&task_config_setter(task), task.config_args()) {
        cmd = cmd.after_help(section);
    }
    cmd.help_template(format!(
        "{cli_header}\n\n{about_block}{{usage-heading}} {{usage}}\n\n{{all-args}}{{after-help}}{}",
        help_footer(task),
    ))
}

/// The names and long flags of a task's own args, which win over any
/// feature flag spelled the same.
fn claimed_by_task(task: &dyn TaskLike<'_>) -> HashSet<String> {
    task.cli_args()
        .into_iter()
        .flat_map(|(arg_name, arg)| [arg_name.to_owned(), long_flag(Scope::Task, arg_name, arg)])
        .collect()
}

/// Muted prose closing a task's `--help`, each paragraph led by a blank line:
/// the passthrough notes, then a pointer to the hidden feature flags on a task
/// that shows its task options. Empty when neither applies.
fn help_footer(task: &dyn TaskLike<'_>) -> String {
    const FEATURES: &str = "Features add CI reporting and artifact integrations \
         (GitHub, Buildkite, GitLab, CircleCI, telemetry). Their flags are accepted here \
         but hidden; run `aspect feature` to list them.";
    passthrough_notes(task)
        .into_iter()
        .chain(task.show_task_options().then(|| FEATURES.to_owned()))
        .map(|paragraph| format!("\n\n{}", help_style("muted", &paragraph)))
        .collect()
}

/// The prose that tells a reader unrecognized flags are forwarded rather than
/// rejected, drawn from the descriptions of the task's `args.passthrough()`
/// buckets (in declaration order) and empty when it declares none.
///
/// A passthrough has no flag to list, so `{all-args}` cannot surface it and
/// the help footer is the only place `--help` can explain the behavior. The
/// text is the task author's, because only they know what the flags are
/// forwarded to.
fn passthrough_notes(task: &dyn TaskLike<'_>) -> Vec<String> {
    task.args()
        .iter()
        .filter(|(_, arg)| arg.passthrough_position().is_some())
        .filter_map(|(_, arg)| arg.description())
        .map(|line| line.to_string())
        .collect()
}

// ── Subgroup tree ──────────────────────────────────────────────────────────

/// Whose a `task_group()` declaration is, lowest first; see
/// [`TaskGroupInfo::module`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupTier {
    /// The builtin `@aspect` module.
    Builtin = 0,
    /// A third-party module.
    Module = 1,
    /// The user's own `~/.aspect/config.axl`.
    User = 2,
    /// The repo: its `.aspect/` files and configs.
    Repo = 3,
}

impl GroupTier {
    fn of(decl: &TaskGroupInfo) -> GroupTier {
        match decl.module.as_str() {
            AXL_ROOT_MODULE_NAME => GroupTier::Repo,
            AXL_USER_MODULE_NAME => GroupTier::User,
            AXL_BUILTIN_MODULE_NAME => GroupTier::Builtin,
            _ => GroupTier::Module,
        }
    }
}

/// The command groups the tasks form, and what their `task_group()`
/// declarations say about them.
///
/// A declaration matches the group at its path. Several may match one group,
/// from four tiers ([`GroupTier`]): the repo over the user's own config over
/// third-party modules over the builtin `@aspect` module, whose declarations
/// are defaults. Each field (`description`, `category`) comes from the
/// highest tier that sets it, and within that tier from its first
/// declaration that does. When another declaration in that tier sets the
/// field differently, [`Self::new`] returns a warning naming both: a repo
/// contradicting itself is told to keep one, a module disagreement to set
/// the field in the repo or the user's config, which then settles it. A declaration that matches
/// no group is a warning too. Help is cosmetic, so none of this ever fails a
/// command.
///
/// Custom categories are spelled once, here, by [`command_list::Spellings`],
/// from the categories in effect (every task's and the winning
/// declarations'), so the majority below, the help sections and `aspect
/// describe` all see one spelling; [`Self::fold`] spells any other category the same way.
///
/// A group's category is its declared one; else the one most of the tasks
/// under it (at any depth) vote for, a tie going to the section listed first
/// (see [`command_list::majority`]). A task votes the declared category of
/// the outermost group between it and the counted group that declares one,
/// else its own: a nested group's declared category speaks for its tasks.
struct GroupIndex {
    declared: HashMap<Vec<String>, TaskGroupInfo>,
    /// Each task's group path, kind and category, spelled.
    tasks: Vec<(Vec<String>, String, String)>,
    spellings: command_list::Spellings,
}

impl GroupIndex {
    fn new(
        tasks: &[&dyn TaskLike<'_>],
        declarations: &[TaskGroupInfo],
        aspect_root: &Path,
        modules: &[Mod],
    ) -> (Self, Vec<String>) {
        let label = |decl: &TaskGroupInfo| defined_in_label(&decl.defined_in, aspect_root, modules);
        // Who declared it, as a warning names them: a module by its name, a
        // repo or user file by its path; files when both are in one module.
        let names = |a: &TaskGroupInfo, b: &TaskGroupInfo| {
            let who = |d: &TaskGroupInfo| match GroupTier::of(d) {
                GroupTier::Builtin | GroupTier::Module => format!("@{}", d.module),
                GroupTier::User | GroupTier::Repo => label(d),
            };
            match (who(a), who(b)) {
                (x, y) if x == y => (label(a), label(b)),
                pair => pair,
            }
        };

        let mut warnings = vec![];
        // Per path and tier, the declarations in discovery order.
        let mut by_path: BTreeMap<Vec<String>, [Vec<&TaskGroupInfo>; 4]> = BTreeMap::new();
        for decl in declarations {
            by_path.entry(decl.path.clone()).or_default()[GroupTier::of(decl) as usize].push(decl);
        }
        let mut index = GroupIndex {
            declared: HashMap::new(),
            tasks: tasks
                .iter()
                .map(|t| (t.group().clone(), t.kind(), t.category().clone()))
                .collect(),
            spellings: command_list::Spellings::default(),
        };
        let paths = index.paths();
        for (path, tiers) in by_path {
            let shown = path.join(" ");
            // Highest tier first.
            let ranked: Vec<(GroupTier, &[&TaskGroupInfo])> = [
                GroupTier::Repo,
                GroupTier::User,
                GroupTier::Module,
                GroupTier::Builtin,
            ]
            .into_iter()
            .map(|t| (t, tiers[t as usize].as_slice()))
            .filter(|(_, decls)| !decls.is_empty())
            .collect();
            let top = ranked[0].1[0];
            if !paths.contains(&path) {
                let candidates: Vec<String> = paths.iter().map(|p| p.join(" ")).collect();
                warnings.push(format!(
                    "task_group {shown:?} in {} matches no command group{}",
                    label(top),
                    suggest::did_you_mean(&shown, candidates.iter().map(String::as_str)),
                ));
                continue;
            }
            let mut field = |name: &str, get: fn(&TaskGroupInfo) -> &String| -> String {
                let Some((tier, decls)) = ranked
                    .iter()
                    .find(|(_, decls)| decls.iter().any(|d| !get(d).is_empty()))
                else {
                    return String::new();
                };
                let mut set = decls.iter().filter(|d| !get(d).is_empty());
                let first = set.next().expect("the tier sets the field");
                if let Some(other) = set.find(|d| get(d) != get(first)) {
                    let (a, b) = names(first, other);
                    warnings.push(if *tier == GroupTier::Repo {
                        format!(
                            "command group {shown:?}: {name} is declared in both {a} and {b}; \
                             using {a}. Keep one."
                        )
                    } else {
                        format!(
                            "command group {shown:?}: {name} is declared by {a} and {b}; \
                             using {a}. Set it in your repo or ~/.aspect/config.axl to choose."
                        )
                    });
                }
                get(first).clone()
            };
            let description = field("description", |d| &d.description);
            let category = field("category", |d| &d.category);
            let merged = TaskGroupInfo {
                path: path.clone(),
                description,
                category,
                defined_in: top.defined_in.clone(),
                module: top.module.clone(),
            };
            index.declared.insert(path, merged);
        }

        // Spell the categories in effect: every task's and the winning
        // declarations', none that matched no group or lost to a higher tier.
        let commands = |path: &[String]| path.join(" ");
        let named: Vec<(String, String)> = index
            .tasks
            .iter()
            .map(|(group, kind, category)| {
                (
                    commands(&[group.as_slice(), std::slice::from_ref(kind)].concat()),
                    category.clone(),
                )
            })
            .chain(
                index
                    .declared
                    .values()
                    .map(|d| (commands(&d.path), d.category.clone())),
            )
            .collect();
        let (spellings, spelling_warnings) =
            command_list::Spellings::new(named.iter().map(|(c, k)| (c.as_str(), k.as_str())));
        warnings.extend(spelling_warnings);
        for (_, _, category) in &mut index.tasks {
            *category = spellings.fold(category);
        }
        for decl in index.declared.values_mut() {
            decl.category = spellings.fold(&decl.category);
        }
        index.spellings = spellings;
        (index, warnings)
    }

    /// `category` spelled as the help spells it (see
    /// [`command_list::Spellings`]).
    fn fold(&self, category: &str) -> String {
        self.spellings.fold(category)
    }

    /// Every group path the tasks form, sorted.
    fn paths(&self) -> Vec<Vec<String>> {
        let mut paths: Vec<Vec<String>> = self
            .tasks
            .iter()
            .flat_map(|(group, _, _)| (1..=group.len()).map(|n| group[..n].to_vec()))
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    fn description(&self, path: &[String]) -> &str {
        self.declared
            .get(path)
            .map_or("", |d| d.description.as_str())
    }

    fn defined_in(&self, path: &[String]) -> Option<&Path> {
        self.declared.get(path).map(|d| d.defined_in.as_path())
    }

    fn declared_category(&self, path: &[String]) -> &str {
        self.declared.get(path).map_or("", |d| d.category.as_str())
    }

    fn category(&self, path: &[String]) -> String {
        let declared = self.declared_category(path);
        if !declared.is_empty() {
            return declared.to_owned();
        }
        let votes = self
            .tasks
            .iter()
            .filter(|(group, _, _)| group.starts_with(path))
            .map(|(group, _, own)| {
                (path.len() + 1..=group.len())
                    .map(|n| self.declared_category(&group[..n]))
                    .find(|c| !c.is_empty())
                    .unwrap_or(own)
            });
        command_list::majority(votes).unwrap_or_default()
    }

    /// The commands directly in the group at `path`, tasks and nested
    /// groups together, each as `aspect …`, in the order its help lists
    /// them: by name.
    fn member_commands(&self, path: &[String]) -> Vec<String> {
        let tasks = self
            .tasks
            .iter()
            .filter(|(group, _, _)| group == path)
            .map(|(group, kind, _)| [group.as_slice(), std::slice::from_ref(kind)].concat());
        let nested = self
            .paths()
            .into_iter()
            .filter(|p| p.len() == path.len() + 1 && p.starts_with(path));
        let mut members: Vec<Vec<String>> = tasks.chain(nested).collect();
        members.sort_by(|a, b| a.last().cmp(&b.last()));
        members
            .into_iter()
            .map(|words| format!("aspect {}", words.join(" ")))
            .collect()
    }
}

/// A task's clap command, the category it declares, and where it comes
/// from.
struct TaskEntry {
    cmd: Command,
    category: String,
    origin: Origin,
}

/// The tasks and nested groups of one command group, or of the root.
///
/// Tasks are inserted in registration order, so a name taken twice is
/// reported against the definition registered first ([`CmdError::NameConflict`]).
#[derive(Default)]
struct Tree {
    subgroups: BTreeMap<String, Tree>,
    tasks: BTreeMap<String, TaskEntry>,
    /// For a group, the command path of the task that put it there first,
    /// and where that task comes from.
    first_task: Option<(String, Origin)>,
}

impl Tree {
    /// Insert `task` into this tree, the root. A top-level task or group
    /// named like one of [`BUILTIN_COMMANDS`] is a conflict: `main` routes
    /// those first, so it would never run; nested under a group it is
    /// reachable.
    fn insert(
        &mut self,
        task: &dyn TaskLike<'_>,
        origin: Origin,
        cmd: Command,
    ) -> Result<(), CmdError> {
        let group = task.group().clone();
        if group.len() > MAX_TASK_GROUPS {
            return Err(CmdError::TooManyGroups(
                task.kind(),
                origin.defined_in,
                MAX_TASK_GROUPS,
            ));
        }
        let task_path = [group.as_slice(), &[task.kind()]].concat().join(" ");
        let top = group.first().cloned().unwrap_or_else(|| task.kind());
        if is_builtin_command(&top) {
            let later = if group.is_empty() {
                Definition::Task {
                    path: task_path,
                    origin,
                }
            } else {
                Definition::Group {
                    path: top.clone(),
                    task_path,
                    origin,
                }
            };
            return Err(CmdError::name_conflict(later, Existing::CliCommand(top)));
        }
        let entry = TaskEntry {
            cmd,
            category: task.category().clone(),
            origin,
        };
        self.insert_at(&task.kind(), &task_path, &group, 0, entry)
    }

    /// Insert `entry`, the task at command path `task_path` named `name` in
    /// `group`, into this tree, which is `group[..depth]`.
    fn insert_at(
        &mut self,
        name: &str,
        task_path: &str,
        group: &[String],
        depth: usize,
        entry: TaskEntry,
    ) -> Result<(), CmdError> {
        let Some(head) = group.get(depth) else {
            let existing = if let Some(taken) = self.tasks.get(name) {
                Some(Definition::Task {
                    path: task_path.to_owned(),
                    origin: taken.origin.clone(),
                })
            } else {
                self.subgroups.get(name).map(|sub| sub.as_group(task_path))
            };
            if let Some(existing) = existing {
                let later = Definition::Task {
                    path: task_path.to_owned(),
                    origin: entry.origin,
                };
                return Err(CmdError::name_conflict(
                    later,
                    Existing::Definition(existing),
                ));
            }
            self.tasks.insert(name.to_owned(), entry);
            return Ok(());
        };
        if let Some(taken) = self.tasks.get(head) {
            let path = group[..=depth].join(" ");
            let later = Definition::Group {
                path: path.clone(),
                task_path: task_path.to_owned(),
                origin: entry.origin,
            };
            let existing = Definition::Task {
                path,
                origin: taken.origin.clone(),
            };
            return Err(CmdError::name_conflict(
                later,
                Existing::Definition(existing),
            ));
        }
        let sub = self.subgroups.entry(head.clone()).or_default();
        sub.first_task
            .get_or_insert_with(|| (task_path.to_owned(), entry.origin.clone()));
        sub.insert_at(name, task_path, group, depth + 1, entry)
    }

    /// This tree as the command group at command path `path` a conflict
    /// names.
    fn as_group(&self, path: &str) -> Definition {
        let (task_path, origin) = self.first_task.clone().expect("a group has a first task");
        Definition::Group {
            path: path.to_owned(),
            task_path,
            origin,
        }
    }

    /// One row per task and subgroup of the group at `path`, unsorted. A
    /// subgroup's row shows its description, when declared, and its members:
    /// a group has no summary, and its members are what tell a reader whether
    /// the command they want is inside.
    fn rows(&self, path: &[String], groups: &GroupIndex) -> Vec<Row> {
        let tasks = self.tasks.iter().map(|(name, entry)| Row {
            name: name.clone(),
            about: entry
                .cmd
                .get_about()
                .map(|about| about.ansi().to_string())
                .unwrap_or_default(),
            members: None,
            category: groups.fold(&entry.category),
        });
        let subgroups = self.subgroups.iter().map(|(name, sub)| {
            let sub_path = [path, std::slice::from_ref(name)].concat();
            Row {
                name: name.clone(),
                about: groups.description(&sub_path).to_owned(),
                members: Some(sub.members()),
                category: groups.category(&sub_path),
            }
        });
        tasks.chain(subgroups).collect()
    }

    /// The group's task kinds, then its nested groups' names.
    fn members(&self) -> Vec<String> {
        self.tasks
            .keys()
            .chain(self.subgroups.keys())
            .cloned()
            .collect()
    }

    /// Register this tree's groups and tasks under `root`, the command at
    /// `path`. Each group is hidden from clap's own listing and carries a help
    /// of its own: its description (or its member list, undeclared), then its
    /// commands flat under one [`command_list::COMMANDS_TITLE`] section.
    fn attach(
        self,
        mut root: Command,
        version: &str,
        path: &[String],
        groups: &GroupIndex,
        layout: &Layout,
    ) -> Command {
        let header = layout.glyphs.banner(banner::line(version));
        for (name, sub) in self.subgroups {
            let sub_path = [path, std::slice::from_ref(&name)].concat();
            let description = groups.description(&sub_path);
            let about = if description.is_empty() {
                format!(
                    "\x1b[3m{}\x1b[0m: {}",
                    name,
                    command_list::elide(&sub.members(), MEMBER_LIST_WIDTH, layout.glyphs.ellipsis)
                )
            } else {
                description.to_owned()
            };
            let mut rows = sub.rows(&sub_path, groups);
            command_list::sort_rows(&mut rows);
            let template = format!(
                "{header}\n\n{{about-with-newline}}\n{{usage-heading}} {{usage}}{{after-help}}\n\n{}\n{{options}}",
                help_style("title", "Options:")
            );
            let mut subcmd = Command::new(name.clone())
                .override_usage(command_usage(&sub_path))
                .about(about)
                .after_help(render_rows(command_list::COMMANDS_TITLE, &rows, layout))
                .hide(true)
                .help_template(template);
            subcmd = sub.attach(subcmd, version, &sub_path, groups, layout);
            root = root.subcommand(subcmd);
        }
        // Leaf task subcommands.
        for (_, entry) in self.tasks {
            root = root.subcommand(entry.cmd);
        }
        if root.get_subcommands().next().is_some() {
            root = root.arg_required_else_help(true);
        }
        root
    }
}

/// Width budget for an undeclared group's member list atop its own help.
const MEMBER_LIST_WIDTH: usize = 58;

/// One section of a command list, in the help palette.
fn render_rows(title: &str, rows: &[Row], layout: &Layout) -> String {
    command_list::render_section(title, rows, layout, &|role, text| help_style(role, text))
}

/// The usage line of the command at `path`: `aspect <COMMAND>`, or
/// `aspect auth <COMMAND>` for a group.
fn command_usage(path: &[String]) -> String {
    let words: Vec<&str> = std::iter::once("aspect")
        .chain(path.iter().map(String::as_str))
        .collect();
    format!("{} <COMMAND>", help_style("strong", &words.join(" ")))
}

/// `text` in `role` of [`help_palette`], for help clap writes: it strips
/// the escapes by the rules of [`color::stdout_supports_color`].
fn help_style(role: &str, text: &str) -> String {
    help_palette().paint(role, text)
}

/// The theme help is drawn in: the process's, and in this crate's unit tests
/// `aspect-dark` at 256 colours, so no test reads its environment.
fn help_palette() -> std::sync::Arc<aspect_theme::Palette> {
    if cfg!(test) {
        std::sync::Arc::new(aspect_theme::Palette::aspect_dark(
            aspect_theme::Depth::Ansi256,
        ))
    } else {
        axl_runtime::theme::of_process()
    }
}

/// Clap's own styles from `palette`'s roles: headings and usage in `title`,
/// literals in `strong`, `error:` in `label.error`, valid and invalid values
/// in `success` and `label.warning`. A role written as raw SGR has no clap
/// form and is left unstyled.
fn clap_styles(palette: &aspect_theme::Palette) -> clap::builder::Styles {
    use clap::builder::styling::{Ansi256Color, AnsiColor, Color, Effects, RgbColor, Style};
    let colour = |c: aspect_theme::Colour| -> Color {
        match c {
            aspect_theme::Colour::Ansi(n) => {
                let ansi = [
                    AnsiColor::Black,
                    AnsiColor::Red,
                    AnsiColor::Green,
                    AnsiColor::Yellow,
                    AnsiColor::Blue,
                    AnsiColor::Magenta,
                    AnsiColor::Cyan,
                    AnsiColor::White,
                    AnsiColor::BrightBlack,
                    AnsiColor::BrightRed,
                    AnsiColor::BrightGreen,
                    AnsiColor::BrightYellow,
                    AnsiColor::BrightBlue,
                    AnsiColor::BrightMagenta,
                    AnsiColor::BrightCyan,
                    AnsiColor::BrightWhite,
                ];
                Color::Ansi(ansi[usize::from(n.min(15))])
            }
            aspect_theme::Colour::Index(i) => Color::Ansi256(Ansi256Color(i)),
            aspect_theme::Colour::Rgb(r, g, b) => Color::Rgb(RgbColor(r, g, b)),
        }
    };
    let style = |role: &str| -> Style {
        let Some(s) = palette
            .style(role)
            .filter(|s| s.raw.is_none() && palette.depth().is_some())
        else {
            return Style::new();
        };
        let mut effects = Effects::new();
        for (on, effect) in [
            (s.bold, Effects::BOLD),
            (s.dim, Effects::DIMMED),
            (s.italic, Effects::ITALIC),
            (s.underline, Effects::UNDERLINE),
            (s.reverse, Effects::INVERT),
        ] {
            if on {
                effects |= effect;
            }
        }
        Style::new()
            .fg_color(s.fg.map(colour))
            .bg_color(s.bg.map(colour))
            .effects(effects)
    };
    clap::builder::Styles::styled()
        .header(style("title"))
        .usage(style("title"))
        .literal(style("strong"))
        .placeholder(Style::new())
        .error(style("label.error"))
        .valid(style("success"))
        .invalid(style("label.warning"))
}

// ── Misc helpers ───────────────────────────────────────────────────────────

/// The command path `typed` (argv, the binary first) selects under `root`:
/// its words that each name a subcommand of the one before, flags skipped,
/// up to the first that names none. What a bare `aspect <group>` is asking
/// the help of.
pub fn typed_command_path(root: &Command, typed: &[String]) -> Vec<String> {
    let mut path = vec![];
    let mut cur = root;
    for token in typed.iter().skip(1).filter(|t| !t.starts_with('-')) {
        match cur.find_subcommand(token) {
            Some(sub) => {
                path.push(token.clone());
                cur = sub;
            }
            None => break,
        }
    }
    path
}

/// What `aspect help <path>` shows.
pub enum HelpFor {
    /// Help, or the rejection of a path naming no command, to print and exit
    /// with.
    Show(clap::Error),
    /// The path names a command whose `--help` `main` routes itself
    /// (`feature`); these are its matches.
    Routed(ArgMatches),
}

/// `aspect help <path>`: whatever `aspect <path> --help` shows, parsed by
/// `root`, with an unknown name rejected as [`reword_unrecognized_command`]
/// words it.
pub fn help_for(root: &Command, path: &[String]) -> HelpFor {
    let argv = std::iter::once("aspect")
        .chain(path.iter().map(String::as_str))
        .chain(std::iter::once("--help"));
    match root.clone().try_get_matches_from(argv) {
        Ok(matches) => HelpFor::Routed(matches),
        Err(err) => HelpFor::Show(reword_unrecognized_command(err, root)),
    }
}

/// Clap's rejection of an unknown command name, reworded from "subcommand" to
/// "command", the word the help uses. Built from the error's own context (the
/// name, clap's suggestions and its usage line) in clap's layout and styles;
/// any other error comes back unchanged. `cmd` lends the styles and colour
/// choice.
pub fn reword_unrecognized_command(err: clap::Error, cmd: &Command) -> clap::Error {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    use std::fmt::Write as _;

    if err.kind() != ErrorKind::InvalidSubcommand {
        return err;
    }
    let Some(ContextValue::String(name)) = err.get(ContextKind::InvalidSubcommand) else {
        return err;
    };
    let styles = cmd.get_styles();
    let (valid, invalid) = (styles.get_valid(), styles.get_invalid());
    let quoted = |s: &str| format!("'{valid}{s}{valid:#}'");
    let mut msg = format!("unrecognized command '{invalid}{name}{invalid:#}'");
    let similar = match err.get(ContextKind::SuggestedSubcommand) {
        Some(ContextValue::String(one)) => vec![one.clone()],
        Some(ContextValue::Strings(many)) => many.clone(),
        _ => vec![],
    };
    if !similar.is_empty() {
        let lead = if similar.len() == 1 {
            "a similar command exists"
        } else {
            "some similar commands exist"
        };
        let list: Vec<String> = similar.iter().map(|s| quoted(s)).collect();
        let _ = write!(
            msg,
            "\n\n  {valid}tip:{valid:#} {lead}: {}",
            list.join(", ")
        );
    }
    if let Some(ContextValue::StyledStrs(tips)) = err.get(ContextKind::Suggested) {
        if similar.is_empty() {
            msg.push('\n');
        }
        for tip in tips {
            let _ = write!(msg, "\n  {valid}tip:{valid:#} {}", tip.ansi());
        }
    }
    with_usage_and_help(ErrorKind::InvalidSubcommand, msg, &err, cmd)
}

/// A reworded Clap error: `msg`, then `err`'s usage and the `--help` pointer
/// Clap ends its own errors with.
fn with_usage_and_help(
    kind: clap::error::ErrorKind,
    mut msg: String,
    err: &clap::Error,
    cmd: &Command,
) -> clap::Error {
    use clap::error::{ContextKind, ContextValue};
    use std::fmt::Write as _;

    if let Some(ContextValue::StyledStr(usage)) = err.get(ContextKind::Usage) {
        let _ = write!(msg, "\n\n{}", usage.ansi());
    }
    let literal = cmd.get_styles().get_literal();
    let _ = writeln!(
        msg,
        "\n\nFor more information, try '{literal}--help{literal:#}'."
    );
    clap::Error::raw(kind, msg).with_cmd(cmd)
}

/// Warn that a task has no `summary`, which will become required. Once per
/// task per process: the CLI builds its command tree more than once (to
/// parse, then again to render help or a parse error).
fn warn_missing_summary(kind: &str, defined_in: &str) {
    static WARNED: std::sync::Mutex<BTreeSet<(String, String)>> =
        std::sync::Mutex::new(BTreeSet::new());
    let first = WARNED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((kind.to_owned(), defined_in.to_owned()));
    if first {
        diag::warn(&format!(
            "task {kind:?} in {defined_in} has no summary, so it shows as \
             \"{kind} task defined in {defined_in}\" in `aspect --help`. \
             Add summary = \"…\" to task(...); this becomes an error in a future release."
        ));
    }
}

/// Undocumented, and defined in this repo rather than a module (`@mod//…`) —
/// a module's task is not the reader's to fix.
fn needs_summary_warning(summary: &str, defined_in: &str) -> bool {
    summary.is_empty() && !defined_in.starts_with('@')
}

/// The module (other than the root) whose files include `path`, if any.
fn module_of<'m>(path: &Path, modules: &'m [Mod]) -> Option<&'m Mod> {
    modules
        .iter()
        .find(|m| !m.is_root() && path.starts_with(&m.root))
}

/// `path` as help and `aspect describe` name it: `@<module>//<file>` in a
/// module, relative to the workspace's `.aspect` root in the repo, and
/// `~/...` under the home directory (the user's own `config.axl`).
fn defined_in_label(path: &Path, aspect_root: &Path, modules: &[Mod]) -> String {
    label_under_home(path, aspect_root, modules, dirs::home_dir().as_deref())
}

/// [`defined_in_label`] with the home directory `home`.
fn label_under_home(
    path: &Path,
    aspect_root: &Path,
    modules: &[Mod],
    home: Option<&Path>,
) -> String {
    if let Some(r#mod) = module_of(path, modules) {
        let rel = path.strip_prefix(&r#mod.root).unwrap_or(path);
        return format!("@{}//{}", r#mod.name, rel.display());
    }
    if let Ok(rel) = path.strip_prefix(aspect_root) {
        return rel.display().to_string();
    }
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rel) => format!("~/{}", rel.display()),
        None => path.display().to_string(),
    }
}

fn deepest_subcommand(matches: &ArgMatches) -> Option<&ArgMatches> {
    let (_, mut leaf) = matches.subcommand()?;
    while let Some((_, next)) = leaf.subcommand() {
        leaf = next;
    }
    Some(leaf)
}

/// The command path of a group (`worktree`, `auth`, or the root, an empty
/// path) the parse selected with no task under it, which a bare group's
/// or bare `aspect`'s parse never gets to: one given only the CLI's own
/// options (`--task:id`, which the TUI gives every command it runs). None
/// where a task was selected.
pub fn group_without_task(matches: &ArgMatches) -> Option<Vec<String>> {
    let Some(leaf) = deepest_subcommand(matches) else {
        return Some(vec![]);
    };
    if matches!(leaf.try_get_one::<usize>(TASK_ID_KEY), Ok(Some(_))) {
        return None;
    }
    let mut path = vec![];
    let mut at = matches;
    while let Some((name, next)) = at.subcommand() {
        path.push(name.to_owned());
        at = next;
    }
    Some(path)
}

/// The deepest selected subcommand's name — the task kind (`build`, `test`, …),
/// used as the default task name when neither `--task:name` nor `--task-key`
/// is given.
fn leaf_command_name(matches: &ArgMatches) -> Option<String> {
    let (mut name, mut leaf) = matches.subcommand()?;
    while let Some((next_name, next)) = leaf.subcommand() {
        name = next_name;
        leaf = next;
    }
    Some(name.to_owned())
}

fn parse_task_name(s: &str) -> Result<String, String> {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        Ok(s.to_owned())
    } else {
        Err(format!(
            "'{}' contains invalid characters (allowed: A-Za-z0-9, _, -)",
            s
        ))
    }
}

/// A friendly random suffix (e.g. "fluffy-parakeet") appended to the task kind
/// to form a default `--task:name`. Falls back to a short UUID fragment.
fn generate_name_suffix() -> String {
    names::Generator::with_naming(names::Name::Plain)
        .next()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()[..8].to_string())
}

fn parse_task_uuid(s: &str) -> Result<String, String> {
    uuid::Uuid::parse_str(s)
        .map(|u| u.to_string())
        .map_err(|_| {
            format!(
                "'{}' is not a valid UUID (expected xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx)",
                s
            )
        })
}

fn parse_timing_mode(s: &str) -> Result<TimingMode, String> {
    s.parse::<TimingMode>()
}

fn help_text(description: &Option<String>) -> Resettable<StyledStr> {
    match description {
        Some(text) => Resettable::Value(text.into()),
        None => Resettable::Reset,
    }
}

fn short_char(short: &Option<String>) -> Resettable<char> {
    match short {
        Some(text) => Resettable::Value(text.chars().next().unwrap().into()),
        None => Resettable::Reset,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn help_body_with_braces_renders_verbatim_via_before_help() {
        // A task description carrying literal JSON must render verbatim in
        // --help. Interpolated into the template it would not: clap's
        // template parser drops any `{`-segment with no closing `}` on it.
        // The help builders therefore attach the body via before_help and
        // reference it as the {before-help} tag.
        let body = r#"{"mcpServers": {"aspect": {"command": "aspect"}}}"#;
        let mut cmd = clap::Command::new("t")
            .before_help(body)
            .help_template("{before-help}\n{all-args}");
        let rendered = cmd.render_help().to_string();
        assert!(
            rendered.contains(body),
            "before_help body was mangled: {rendered}"
        );
    }

    use super::*;
    use axl_runtime::engine::arg::Arg;
    use starlark::collections::SmallMap;
    use starlark::values::FrozenValue;
    use starlark::values::typing::TypeCompiled;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static EMPTY: OnceLock<String> = OnceLock::new();
    fn empty_string() -> &'static String {
        EMPTY.get_or_init(String::new)
    }

    struct StubTask {
        name: String,
        group: Vec<String>,
        args: SmallMap<String, Arg>,
        path: PathBuf,
        summary: String,
        category: String,
        show_task_options: bool,
        registration: Option<Registration>,
    }

    impl<'v> TaskLike<'v> for StubTask {
        fn args(&self) -> &SmallMap<String, Arg> {
            &self.args
        }
        fn summary(&self) -> &String {
            &self.summary
        }
        fn description(&self) -> &String {
            empty_string()
        }
        fn category(&self) -> &String {
            &self.category
        }
        fn friendly_kind(&self) -> String {
            String::new()
        }
        fn show_task_options(&self) -> bool {
            self.show_task_options
        }
        fn keep_history(&self) -> bool {
            true
        }
        fn display(&self) -> TaskDisplay {
            TaskDisplay::Pane
        }
        fn console_template_preset(&self) -> &axl_runtime::console::DeclaredPreset {
            static NONE: OnceLock<axl_runtime::console::DeclaredPreset> = OnceLock::new();
            NONE.get_or_init(Default::default)
        }
        fn group(&self) -> &Vec<String> {
            &self.group
        }
        fn kind(&self) -> String {
            self.name.clone()
        }
        fn path(&self) -> &PathBuf {
            &self.path
        }
        fn registration(&self) -> Option<Registration> {
            self.registration.clone()
        }
        fn overrides(&self) -> Value<'v> {
            FrozenValue::new_none().to_value()
        }
        fn implementation(&self) -> Value<'v> {
            unimplemented!("test stub")
        }
    }

    /// A [`GroupIndex`] of `tasks` with no `task_group()` declarations.
    fn no_groups(tasks: &[&dyn TaskLike<'_>]) -> GroupIndex {
        GroupIndex::new(tasks, &[], Path::new("/repo"), &[]).0
    }

    /// Summary is non-empty so `Cmd::build` doesn't warn in every test.
    fn stub_task(name: &str, group: &[&str], args: SmallMap<String, Arg>) -> StubTask {
        StubTask {
            name: name.to_owned(),
            group: group.iter().map(|s| s.to_string()).collect(),
            args,
            path: PathBuf::from("/repo/tasks/test.axl"),
            summary: format!("Stub {name} task."),
            category: String::new(),
            show_task_options: false,
            registration: None,
        }
    }

    fn arg_string(default: &str) -> Arg {
        Arg::String {
            required: false,
            default: default.to_owned(),
            short: None,
            long: None,
            values: None,
            description: None,
            bare: None,
            config_only: false,
            secret: false,
        }
    }

    fn arg_string_with_long(default: &str, long: &str) -> Arg {
        Arg::String {
            required: false,
            default: default.to_owned(),
            short: None,
            long: Some(long.to_owned()),
            values: None,
            description: None,
            bare: None,
            config_only: false,
            secret: false,
        }
    }

    struct StubFeature {
        name: String,
        export_name: String,
        display_name: String,
        summary: String,
        args: SmallMap<String, Arg>,
        path: PathBuf,
    }

    impl<'v> FeatureLike<'v> for StubFeature {
        fn name(&self) -> String {
            self.name.clone()
        }
        fn export_name(&self) -> Option<String> {
            Some(self.export_name.clone())
        }
        fn summary(&self) -> &String {
            &self.summary
        }
        fn description(&self) -> &String {
            empty_string()
        }
        fn display_name(&self) -> String {
            self.display_name.clone()
        }
        fn args(&self) -> &SmallMap<String, Arg> {
            &self.args
        }
        fn path(&self) -> &PathBuf {
            &self.path
        }
        fn overrides(&self) -> Value<'v> {
            FrozenValue::new_none().to_value()
        }
        fn implementation(&self) -> Value<'v> {
            unimplemented!("test stub")
        }
    }

    /// Builds a feature carrying a single `enabled` boolean arg. `identifier` is
    /// the CamelCase export name (e.g. `"ArtifactUpload"`); name/display_name are
    /// derived to match production (`artifact-upload` / `Artifact Upload`).
    fn stub_feature(identifier: &str) -> StubFeature {
        stub_feature_with_summary(identifier, "")
    }

    fn stub_feature_with_summary(identifier: &str, summary: &str) -> StubFeature {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert(
            "enabled".to_owned(),
            Arg::Boolean {
                required: false,
                default: true,
                short: None,
                long: None,
                description: None,
                config_only: false,
            },
        );
        feature_with_args(identifier, summary, args)
    }

    fn feature_with_args(
        identifier: &str,
        summary: &str,
        args: SmallMap<String, Arg>,
    ) -> StubFeature {
        StubFeature {
            name: axl_runtime::engine::names::to_command_name(identifier),
            export_name: identifier.to_owned(),
            display_name: axl_runtime::engine::names::camel_to_display_name(identifier),
            summary: summary.to_owned(),
            args,
            path: PathBuf::from("/repo/feature/artifact_upload.axl"),
        }
    }

    // ── Cmd::build ─────────────────────────────────────────────────────────

    #[test]
    fn build_renders_a_task_subcommand() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("greeting".to_owned(), arg_string("hello"));
        let t = stub_task("greet", &[], args);
        let cmd = Cmd {
            tasks: vec![&t as &dyn TaskLike],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        assert!(root.find_subcommand("greet").is_some());
    }

    #[test]
    fn build_groups_tasks_under_subcommand() {
        let t1 = stub_task("a", &["dev"], SmallMap::new());
        let t2 = stub_task("b", &["dev"], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t1, &t2],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let dev = root.find_subcommand("dev").expect("dev group present");
        assert!(dev.find_subcommand("a").is_some());
        assert!(dev.find_subcommand("b").is_some());
    }

    // ── Command list in help ───────────────────────────────────────────────

    fn categorised(name: &str, group: &[&str], category: &str) -> StubTask {
        StubTask {
            category: category.to_owned(),
            ..stub_task(name, group, SmallMap::new())
        }
    }

    fn declared(path: &[&str], description: &str, category: &str) -> TaskGroupInfo {
        declared_in("/repo/.aspect/groups.axl", path, description, category)
    }

    /// A declaration in `file`, whose module follows from where it is:
    /// `/mods/<name>/…` is that module's, `/home/me/…` the user's, anything
    /// else the repo's.
    fn declared_in(file: &str, path: &[&str], description: &str, category: &str) -> TaskGroupInfo {
        let module = match file.strip_prefix("/mods/") {
            Some(rest) => rest.split('/').next().unwrap().to_owned(),
            None if file.starts_with("/home/me/") => AXL_USER_MODULE_NAME.to_owned(),
            None => AXL_ROOT_MODULE_NAME.to_owned(),
        };
        TaskGroupInfo {
            path: path.iter().map(|s| s.to_string()).collect(),
            description: description.to_owned(),
            category: category.to_owned(),
            defined_in: PathBuf::from(file),
            module,
        }
    }

    /// The builtin module, rooted at `/mods/aspect`: a declaration in it is
    /// `@aspect//…`.
    fn builtin_module() -> Vec<Mod> {
        vec![Mod::new(
            PathBuf::from("/mods/aspect"),
            "aspect".to_owned(),
            PathBuf::from("/mods/aspect"),
        )]
    }

    fn build_with<'v>(tasks: Vec<&'v dyn TaskLike<'v>>, groups: Vec<TaskGroupInfo>) -> Command {
        build_at(tasks, groups, Layout::PIPED)
    }

    fn build_at<'v>(
        tasks: Vec<&'v dyn TaskLike<'v>>,
        groups: Vec<TaskGroupInfo>,
        layout: Layout,
    ) -> Command {
        let cmd = Cmd {
            tasks,
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups,
            layout,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        root
    }

    /// The root help from the usage line to the options, which is all the
    /// command list owns.
    fn command_list_of(root: &mut Command) -> String {
        let help = root.render_help().to_string();
        let start = help.find("Usage:").expect("usage line");
        let end = help.find("\nOptions:").expect("options");
        help[start..end].trim_end().to_owned()
    }

    #[test]
    fn root_help_lists_commands_by_category() {
        let build = categorised("build", &[], "build");
        let lint = categorised("lint", &[], "code");
        let ship = categorised("ship", &[], "Release");
        let audit = categorised("audit", &[], "Compliance");
        let misc = categorised("misc", &[], "");
        // Two `ci` votes to one `build`: the majority wins.
        let warm = categorised("warm", &["runner"], "ci");
        let meta = categorised("meta", &["runner"], "ci");
        let probe = categorised("probe", &["runner"], "build");
        // One `cli` vote to one `build`: the tie goes to `build`, listed first.
        let a = categorised("a", &["tie"], "cli");
        let b = categorised("b", &["tie"], "build");
        // Declared `account` beats the members' `ci`.
        let login = categorised("login", &["auth"], "ci");
        let mut root = build_with(
            vec![
                &build, &lint, &ship, &audit, &misc, &warm, &meta, &probe, &a, &b, &login,
            ],
            vec![declared(&["auth"], "Sign in", "account")],
        );
        assert_eq!(
            command_list_of(&mut root),
            "Usage: aspect <COMMAND>\n\
             \n\
             Build & test:\n\
             \x20 build     Stub build task.\n\
             \x20 tie       a, b\n\
             \n\
             Code:\n\
             \x20 lint      Stub lint task.\n\
             \n\
             Account:\n\
             \x20 auth      Sign in · login\n\
             \n\
             CI:\n\
             \x20 runner    meta, probe, warm\n\
             \n\
             CLI:\n\
             \x20 describe  Print the resolved command, flag and feature surface as JSON\n\
             \x20 feature   List features and their flags\n\
             \x20 version   Print version\n\
             \x20 help      Print this message or the help of the given command\n\
             \n\
             Compliance:\n\
             \x20 audit     Stub audit task.\n\
             \n\
             Release:\n\
             \x20 ship      Stub ship task.\n\
             \n\
             Other commands:\n\
             \x20 misc      Stub misc task."
        );
    }

    #[test]
    fn an_undeclared_uncategorised_group_lists_its_members_under_other_commands() {
        let t = stub_task("query", &["dev"], SmallMap::new());
        let mut root = build_with(vec![&t], vec![]);
        let list = command_list_of(&mut root);
        assert!(
            list.ends_with("Other commands:\n  dev       query"),
            "{list}"
        );
    }

    #[test]
    fn group_help_shows_its_description_and_lists_its_commands_flat() {
        let login = categorised("login", &["auth"], "account");
        let token = categorised("token", &["auth", "github"], "ci");
        let mut root = build_with(
            vec![&login, &token],
            vec![
                declared(&["auth"], "Sign in and manage credentials", "account"),
                declared(&["auth", "github"], "GitHub App tokens", ""),
            ],
        );
        let auth = root.find_subcommand_mut("auth").expect("auth group");
        let help = auth.render_help().to_string();
        assert!(
            help.contains(
                "Sign in and manage credentials\n\n\
                 Usage: aspect auth <COMMAND>\n\n\
                 Commands:\n\
                 \x20 github  GitHub App tokens · token\n\
                 \x20 login   Stub login task.\n"
            ),
            "{help}"
        );
        let github = auth.find_subcommand_mut("github").expect("nested group");
        let help = github.render_help().to_string();
        assert!(
            help.contains("GitHub App tokens\n\nUsage: aspect auth github <COMMAND>"),
            "{help}"
        );
    }

    #[test]
    fn an_undeclared_group_help_leads_with_its_members() {
        let t = stub_task("query", &["dev"], SmallMap::new());
        let mut root = build_with(vec![&t], vec![]);
        let dev = root.find_subcommand_mut("dev").expect("dev group");
        let help = dev.render_help().to_string();
        assert!(
            help.contains(
                "dev: query\n\nUsage: aspect dev <COMMAND>\n\nCommands:\n  query  Stub query task."
            ),
            "{help}"
        );
    }

    #[test]
    fn a_declaration_matching_no_group_has_no_effect() {
        let t = stub_task("query", &["dev"], SmallMap::new());
        let mut root = build_with(vec![&t], vec![declared(&["nope"], "Nothing", "build")]);
        let list = command_list_of(&mut root);
        assert!(
            !list.contains("nope") && !list.contains("Build & test"),
            "{list}"
        );
    }

    #[test]
    fn a_repo_declaration_overrides_a_builtin_one_field_by_field() {
        let login = categorised("login", &["auth"], "");
        let tasks: Vec<&dyn TaskLike> = vec![&login];
        let decls = vec![
            declared_in("/mods/aspect/groups.axl", &["auth"], "Sign in", "account"),
            declared(&["auth"], "Our own words", ""),
        ];
        let (index, warnings) =
            GroupIndex::new(&tasks, &decls, Path::new("/repo"), &builtin_module());
        assert!(warnings.is_empty(), "{warnings:?}");
        let auth = ["auth".to_owned()];
        assert_eq!(index.description(&auth), "Our own words");
        assert_eq!(index.category(&auth), "account");
        assert_eq!(
            index.defined_in(&auth),
            Some(Path::new("/repo/.aspect/groups.axl"))
        );
    }

    #[test]
    fn of_two_declarations_of_one_standing_the_first_wins_with_a_warning() {
        let t = stub_task("query", &["dev"], SmallMap::new());
        let tasks: Vec<&dyn TaskLike> = vec![&t];
        let same = || declared(&["dev"], "Dev tools", "cli");
        let (_, warnings) = GroupIndex::new(&tasks, &[same(), same()], Path::new("/repo"), &[]);
        assert!(
            warnings.is_empty(),
            "identical declarations agree: {warnings:?}"
        );

        let decls = vec![
            same(),
            declared_in("/repo/.aspect/other.axl", &["dev"], "Other words", "cli"),
        ];
        let (index, warnings) = GroupIndex::new(&tasks, &decls, Path::new("/repo"), &[]);
        assert_eq!(index.description(&["dev".to_owned()]), "Dev tools");
        assert_eq!(
            warnings,
            [
                r#"command group "dev": description is declared in both .aspect/groups.axl and .aspect/other.axl; using .aspect/groups.axl. Keep one."#
            ]
        );
        // Help is cosmetic: the surface still builds.
        build_with(vec![&t], decls);
    }

    /// Modules at `/mods/<name>`: the builtin `aspect` and third-party
    /// `tpa` and `tpb`.
    fn three_modules() -> Vec<Mod> {
        ["aspect", "tpa", "tpb"]
            .into_iter()
            .map(|name| {
                let root = PathBuf::from(format!("/mods/{name}"));
                Mod::new(root.clone(), name.to_owned(), root)
            })
            .collect()
    }

    #[test]
    fn the_user_config_is_labelled_from_home() {
        let home = Path::new("/home/me");
        assert_eq!(
            label_under_home(
                Path::new("/home/me/.aspect/config.axl"),
                Path::new("/repo"),
                &[],
                Some(home)
            ),
            "~/.aspect/config.axl"
        );
        assert_eq!(
            label_under_home(
                Path::new("/repo/.aspect/x.axl"),
                Path::new("/repo"),
                &[],
                Some(home)
            ),
            ".aspect/x.axl"
        );
        assert_eq!(
            label_under_home(
                Path::new("/elsewhere/x.axl"),
                Path::new("/repo"),
                &[],
                Some(home)
            ),
            "/elsewhere/x.axl"
        );
    }

    #[test]
    fn a_third_party_declaration_overrides_the_builtin_one() {
        let t = categorised("run", &["ci"], "");
        let tasks: Vec<&dyn TaskLike> = vec![&t];
        let decls = vec![
            declared_in(
                "/mods/aspect/groups.axl",
                &["ci"],
                "Steps for CI runners",
                "ci",
            ),
            declared_in("/mods/tpa/groups.axl", &["ci"], "", "Release"),
        ];
        let (index, warnings) =
            GroupIndex::new(&tasks, &decls, Path::new("/repo"), &three_modules());
        assert!(warnings.is_empty(), "{warnings:?}");
        let ci = ["ci".to_owned()];
        assert_eq!(index.description(&ci), "Steps for CI runners");
        assert_eq!(index.category(&ci), "Release");
    }

    #[test]
    fn two_third_party_modules_that_disagree_warn_until_the_repo_decides() {
        let t = categorised("run", &["ci"], "");
        let tasks: Vec<&dyn TaskLike> = vec![&t];
        let mut decls = vec![
            declared_in(
                "/mods/aspect/groups.axl",
                &["ci"],
                "Steps for CI runners",
                "ci",
            ),
            declared_in("/mods/tpa/groups.axl", &["ci"], "From A", ""),
            declared_in("/mods/tpb/groups.axl", &["ci"], "From B", ""),
        ];
        let (index, warnings) =
            GroupIndex::new(&tasks, &decls, Path::new("/repo"), &three_modules());
        assert_eq!(index.description(&["ci".to_owned()]), "From A");
        assert_eq!(
            warnings,
            [
                r#"command group "ci": description is declared by @tpa and @tpb; using @tpa. Set it in your repo or ~/.aspect/config.axl to choose."#
            ]
        );

        decls.push(declared(&["ci"], "Ours", ""));
        let (index, warnings) =
            GroupIndex::new(&tasks, &decls, Path::new("/repo"), &three_modules());
        assert!(warnings.is_empty(), "the repo settled it: {warnings:?}");
        assert_eq!(index.description(&["ci".to_owned()]), "Ours");
        assert_eq!(index.category(&["ci".to_owned()]), "ci");
    }

    /// A repo declaration settles only the fields it sets: a module
    /// disagreement on another field still warns.
    #[test]
    fn a_partial_repo_declaration_keeps_the_warning_for_the_field_it_leaves() {
        let t = categorised("run", &["ci"], "");
        let tasks: Vec<&dyn TaskLike> = vec![&t];
        let decls = vec![
            declared_in("/mods/tpa/groups.axl", &["ci"], "From A", "Release"),
            declared_in("/mods/tpb/groups.axl", &["ci"], "From B", "Ops"),
            declared(&["ci"], "Ours", ""),
        ];
        let (index, warnings) =
            GroupIndex::new(&tasks, &decls, Path::new("/repo"), &three_modules());
        let ci = ["ci".to_owned()];
        assert_eq!(index.description(&ci), "Ours");
        assert_eq!(index.category(&ci), "Release");
        assert_eq!(
            warnings,
            [
                r#"command group "ci": category is declared by @tpa and @tpb; using @tpa. Set it in your repo or ~/.aspect/config.axl to choose."#
            ]
        );
    }

    /// The user's own config sits between the repo and the modules: it
    /// beats a module, and the repo beats it without a warning.
    #[test]
    fn the_user_config_is_a_tier_between_the_repo_and_modules() {
        let t = categorised("run", &["ci"], "");
        let tasks: Vec<&dyn TaskLike> = vec![&t];
        let ci = ["ci".to_owned()];
        let mut decls = vec![
            declared_in("/mods/tpa/groups.axl", &["ci"], "From A", "ci"),
            declared_in("/home/me/.aspect/config.axl", &["ci"], "Mine", ""),
        ];
        let (index, warnings) =
            GroupIndex::new(&tasks, &decls, Path::new("/repo"), &three_modules());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(index.description(&ci), "Mine");
        assert_eq!(index.category(&ci), "ci");

        decls.push(declared(&["ci"], "Ours", ""));
        let (index, warnings) =
            GroupIndex::new(&tasks, &decls, Path::new("/repo"), &three_modules());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(index.description(&ci), "Ours");
    }

    /// Categories are spelled once, before the majority counts them and
    /// before `aspect describe` shows them.
    #[test]
    fn categories_differing_only_in_case_vote_and_describe_as_one() {
        let a = categorised("a", &["mix"], "Release");
        let b = categorised("b", &["mix"], "release");
        let c = categorised("c", &["mix"], "ci");
        let tasks: Vec<&dyn TaskLike> = vec![&a, &b, &c];
        let (index, warnings) = GroupIndex::new(&tasks, &[], Path::new("/repo"), &[]);
        assert_eq!(index.category(&["mix".to_owned()]), "Release");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let doc = describe_index("1.2.3", &tasks, &[], &index, &[]);
        let categories: Vec<&serde_json::Value> = doc["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| &c["category"])
            .collect();
        assert_eq!(categories, ["Release", "Release", "ci"]);
        assert_eq!(doc["groups"][0]["category"], "Release");
    }

    /// Only categories in effect take part in spelling: a declaration that
    /// matches no group, or loses to a higher tier, spells nothing.
    #[test]
    fn an_ineffective_declaration_does_not_vote_on_spelling() {
        let t = categorised("run", &["ci"], "Release");
        let tasks: Vec<&dyn TaskLike> = vec![&t];
        let decls = vec![
            declared_in("/mods/tpa/groups.axl", &["ci"], "", "release"),
            declared(&["ci"], "", "Release"),
            declared(&["nope"], "", "RELEASE"),
        ];
        let (index, warnings) =
            GroupIndex::new(&tasks, &decls, Path::new("/repo"), &three_modules());
        assert_eq!(index.category(&["ci".to_owned()]), "Release");
        assert!(
            warnings.iter().all(|w| !w.contains("is listed under")),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_declaration_matching_no_group_is_a_warning_with_a_near_miss() {
        let t = stub_task("query", &["deploy"], SmallMap::new());
        let tasks: Vec<&dyn TaskLike> = vec![&t];
        let (_, warnings) = GroupIndex::new(
            &tasks,
            &[declared(&["deplyo"], "Ship", "")],
            Path::new("/repo"),
            &[],
        );
        assert_eq!(
            warnings,
            [
                r#"task_group "deplyo" in .aspect/groups.axl matches no command group; did you mean "deploy"?"#
            ]
        );
    }

    #[test]
    fn a_nested_groups_declared_category_votes_for_its_tasks() {
        let lint = categorised("lint", &["tools"], "build");
        let a = categorised("a", &["tools", "release"], "cli");
        let b = categorised("b", &["tools", "release"], "cli");
        let tasks: Vec<&dyn TaskLike> = vec![&lint, &a, &b];
        let tools = ["tools".to_owned()];

        let (undeclared, _) = GroupIndex::new(&tasks, &[], Path::new("/repo"), &[]);
        assert_eq!(undeclared.category(&tools), "cli");

        let decls = vec![declared(&["tools", "release"], "", "ci")];
        let (index, _) = GroupIndex::new(&tasks, &decls, Path::new("/repo"), &[]);
        assert_eq!(index.category(&tools), "ci");
    }

    #[test]
    fn help_for_shows_what_command_help_shows() {
        let login = categorised("login", &["auth"], "");
        let root = build_with(
            vec![&login],
            vec![declared(&["auth"], "Sign in", "account")],
        );
        let shown = |path: &[&str]| match help_for(
            &root,
            &path.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        ) {
            HelpFor::Show(err) => (err.kind(), err.to_string()),
            HelpFor::Routed(m) => panic!("routed: {:?}", m.subcommand_name()),
        };
        let (kind, text) = shown(&["auth"]);
        assert_eq!(kind, clap::error::ErrorKind::DisplayHelp);
        assert!(
            text.contains("Sign in\n\nUsage: aspect auth <COMMAND>"),
            "{text}"
        );
        let (kind, text) = shown(&["auth", "login"]);
        assert_eq!(kind, clap::error::ErrorKind::DisplayHelp);
        assert!(text.contains("Usage: aspect auth login"), "{text}");
        let (kind, text) = shown(&["auth", "logn"]);
        assert_eq!(kind, clap::error::ErrorKind::InvalidSubcommand);
        assert!(
            text.starts_with("error: unrecognized command 'logn'"),
            "{text}"
        );
        assert!(matches!(
            help_for(&root, &["feature".to_owned()]),
            HelpFor::Routed(m) if m.subcommand_name() == Some(FEATURE_COMMAND)
        ));
    }

    /// A terminal narrower than the help gets it wrapped to its width.
    #[test]
    fn root_help_fits_the_layout_width() {
        let long = StubTask {
            summary: "Build Bazel targets. Wraps `bazel build` with retries, remote cache/BES \
                      wiring, and CI status reporting."
                .to_owned(),
            ..categorised("build", &[], "build")
        };
        for width in [60, 80] {
            let mut root = build_at(
                vec![&long],
                vec![],
                Layout {
                    width,
                    ..Layout::PIPED
                },
            );
            let list = command_list_of(&mut root);
            assert!(
                list.lines().all(|l| l.chars().count() <= width),
                "{width}:\n{list}"
            );
        }
    }

    #[test]
    fn every_listed_builtin_has_a_registered_subcommand_and_a_category() {
        let root = build_with(vec![], vec![]);
        for builtin in listed_builtins() {
            let sub = root
                .find_subcommand(builtin.name)
                .unwrap_or_else(|| panic!("{} is not registered", builtin.name));
            assert_eq!(
                sub.get_about().map(|a| a.to_string()).as_deref(),
                Some(builtin.about)
            );
            assert_eq!(command_list::title(builtin.category), "CLI");
        }
    }

    #[test]
    fn describe_reports_categories_and_groups() {
        let build = categorised("build", &[], "build");
        let login = categorised("login", &["auth"], "");
        let token = categorised("token", &["github"], "account");
        let nested = categorised("app", &["github", "apps"], "ci");
        let tasks: Vec<&dyn TaskLike> = vec![&build, &login, &token, &nested];
        let decls = vec![declared(&["auth"], "Sign in", "account")];
        let (groups, _) = GroupIndex::new(&tasks, &decls, Path::new("/repo"), &[]);

        let index = describe_index("1.2.3", &tasks, &[], &groups, &[]);
        let category_of = |command: &str| {
            index["commands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["command"] == command)
                .map(|c| c["category"].clone())
        };
        assert_eq!(
            category_of("aspect build"),
            Some(serde_json::json!("build"))
        );
        assert_eq!(
            category_of("aspect auth login"),
            Some(serde_json::Value::Null)
        );
        assert_eq!(
            index["groups"],
            serde_json::json!([
                {"command": "aspect auth", "path": ["auth"], "description": "Sign in",
                 "category": "account", "commands": ["aspect auth login"]},
                {"command": "aspect github", "path": ["github"], "description": "",
                 "category": "account", "commands": ["aspect github apps", "aspect github token"]},
                {"command": "aspect github apps", "path": ["github", "apps"], "description": "",
                 "category": null, "commands": ["aspect github apps app"]},
            ])
        );
        assert_eq!(
            index["builtins"],
            serde_json::json!([
                {"command": "aspect describe", "summary": builtin_about(DESCRIBE_COMMAND), "category": "cli"},
                {"command": "aspect feature", "summary": builtin_about(FEATURE_COMMAND), "category": "cli"},
                {"command": "aspect version", "summary": builtin_about(VERSION_COMMAND), "category": "cli"},
                {"command": "aspect help", "summary": builtin_about(HELP_COMMAND), "category": "cli"},
            ])
        );

        let full = describe_json("1.2.3", &tasks, &[], &groups, Path::new("/repo"), &[]);
        assert_eq!(full["tasks"][0]["category"], "build");
        assert_eq!(full["groups"][0]["defined_in"], ".aspect/groups.axl");
        assert_eq!(full["groups"][1]["defined_in"], serde_json::Value::Null);
        assert_eq!(full["builtins"], index["builtins"]);
        assert_eq!(
            select_group(&full, "github"),
            Some(full["groups"][1].clone())
        );
        assert_eq!(
            select_group(&full, "aspect github apps"),
            Some(full["groups"][2].clone())
        );
        assert_eq!(
            describe_suggestion(&full, "githbu").as_deref(),
            Some("github")
        );
        assert_eq!(
            select_builtin(&full, "version"),
            Some(full["builtins"][2].clone())
        );
        assert_eq!(
            select_builtin(&full, "aspect help"),
            Some(full["builtins"][3].clone())
        );
    }

    #[test]
    fn an_unknown_command_is_called_a_command() {
        let t = stub_task("login", &["auth"], SmallMap::new());
        let root = build_with(vec![&t], vec![]);
        let err = root
            .clone()
            .try_get_matches_from(["aspect", "auth", "logn"])
            .expect_err("unknown command");
        let text = reword_unrecognized_command(err, &root).to_string();
        assert_eq!(
            text,
            "error: unrecognized command 'logn'\n\n  \
             tip: a similar command exists: 'login'\n\n\
             Usage: aspect auth <COMMAND>\n\n\
             For more information, try '--help'.\n"
        );
    }

    /// The identity banner (version + docs URL) is woven into the help
    /// template of the root command, each task subcommand, and each task
    /// group — so it shows on every `--help` screen.
    #[test]
    fn build_puts_identity_banner_on_every_help_screen() {
        let t = stub_task("greet", &["dev"], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("1.2.3").expect("build ok");

        // `banner::line` marks debug builds, and tests always build with debug
        // assertions on, so derive the suffix rather than hardcoding the whole line.
        let debug = if aspect_telemetry::is_debug_build() {
            " (debug build)"
        } else {
            ""
        };
        let banner = format!("Aspect CLI v1.2.3{debug} — https://aspect.build/go/cli");
        let banner = banner.as_str();
        let rendered = |c: &mut Command| c.render_help().to_string();

        assert!(
            rendered(&mut root).contains(banner),
            "root help missing banner"
        );

        let dev = root.find_subcommand_mut("dev").expect("dev group present");
        assert!(rendered(dev).contains(banner), "group help missing banner");

        let greet = dev
            .find_subcommand_mut("greet")
            .expect("greet task present");
        assert!(rendered(greet).contains(banner), "task help missing banner");
    }

    /// The conflict error for `tasks`, registered in that order with the
    /// builtin module at `/mods/aspect`, the dependency module `dep` at
    /// `/mods/dep` and the workspace at `/repo`. [`check_command_paths`]
    /// gives the same error as [`Cmd::build`].
    fn conflict<'v>(tasks: Vec<&'v dyn TaskLike<'v>>) -> String {
        let mut modules = builtin_module();
        modules.push(Mod::new(
            PathBuf::from("/mods/dep"),
            "dep".to_owned(),
            PathBuf::from("/mods/dep"),
        ));
        let checked = match check_command_paths(&tasks, Path::new("/repo"), &modules) {
            Err(err @ CmdError::NameConflict { .. }) => err.to_string(),
            other => panic!("expected NameConflict, got {:?}", other),
        };
        let cmd = Cmd {
            tasks,
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &modules,
            groups: vec![],
            layout: Layout::PIPED,
        };
        match cmd.build("0.0.0") {
            Err(err @ CmdError::NameConflict { .. }) => assert_eq!(err.to_string(), checked),
            other => panic!("expected NameConflict, got {:?}", other),
        }
        checked
    }

    /// A stub task at `path`.
    fn stub_task_in(name: &str, group: &[&str], path: &str) -> StubTask {
        StubTask {
            path: PathBuf::from(path),
            ..stub_task(name, group, SmallMap::new())
        }
    }

    /// A stub task at `path` registered by `registration`.
    fn registered(name: &str, group: &[&str], path: &str, registration: Registration) -> StubTask {
        StubTask {
            registration: Some(registration),
            ..stub_task_in(name, group, path)
        }
    }

    fn exported(path: &str) -> Registration {
        Registration::Exported(PathBuf::from(path))
    }

    fn used(path: &str) -> Registration {
        Registration::Used(PathBuf::from(path))
    }

    /// Two registrations alike in everything an error names, a file
    /// binding one task twice or defining two of one kind: said once, with
    /// no hint, as renaming does not help the first.
    #[test]
    fn two_registrations_alike_are_said_once() {
        let t1 = stub_task("dup", &[], SmallMap::new());
        let t2 = stub_task("dup", &[], SmallMap::new());
        assert_eq!(
            conflict(vec![&t1, &t2]),
            "task \"dup\" in tasks/test.axl conflicts with another registration of that \
             name from the same file"
        );
        let use_task = || registered("t", &[], "/repo/tools/foo.axl", used("/repo/MODULE.aspect"));
        let (first, second) = (use_task(), use_task());
        assert_eq!(
            conflict(vec![&first, &second]),
            "task \"t\" (from tools/foo.axl) used by MODULE.aspect conflicts with another \
             registration of that name from the same file"
        );
    }

    /// A workspace task named like a built-in one is the later definition,
    /// as modules load first, and the error names the workspace's file
    /// first, then the built-in's.
    #[test]
    fn a_task_named_like_a_builtin_task_names_both_files() {
        let builtin = stub_task_in("build", &[], "/mods/aspect/build.axl");
        let mine = stub_task_in("build", &[], "/repo/.aspect/x.axl");
        assert_eq!(
            conflict(vec![&builtin, &mine]),
            "task \"build\" in .aspect/x.axl conflicts with the built-in task \"build\" in \
             @aspect//build.axl; rename the task or nest it under a group"
        );
    }

    /// A workspace task that makes a group of a built-in task's name, and
    /// one named like a built-in group, are each named with the built-in
    /// definition they clash with.
    #[test]
    fn a_group_clashing_with_a_task_names_both_files() {
        let builtin = stub_task_in("build", &[], "/mods/aspect/build.axl");
        let mine = stub_task_in("fast", &["build"], "/repo/.aspect/x.axl");
        assert_eq!(
            conflict(vec![&builtin, &mine]),
            "group \"build\" (of task \"build fast\" in .aspect/x.axl) conflicts with the \
             built-in task \"build\" in @aspect//build.axl; rename the group in every task \
             that uses it"
        );
        let builtin = stub_task_in("add", &["worktree"], "/mods/aspect/worktree.axl");
        let mine = stub_task_in("worktree", &[], "/repo/.aspect/x.axl");
        assert_eq!(
            conflict(vec![&builtin, &mine]),
            "task \"worktree\" in .aspect/x.axl conflicts with the built-in group \
             \"worktree\" (of task \"worktree add\" in @aspect//worktree.axl); rename the \
             task or nest it under a group"
        );
        let task = stub_task_in("build", &[], "/repo/.aspect/x.axl");
        let group = stub_task_in("fast", &["build"], "/repo/.aspect/x.axl");
        assert_eq!(
            conflict(vec![&task, &group]),
            "group \"build\" (of task \"build fast\" in .aspect/x.axl) conflicts with task \
             \"build\" in .aspect/x.axl; rename the group in every task that uses it"
        );
    }

    /// A repo task whose only registration is another repo file's, a root
    /// `use_task` or one re-export, is renamed where it is defined: that
    /// renames its only registration.
    #[test]
    fn a_repo_task_registered_once_says_to_rename_it() {
        let builtin = stub_task_in("build", &[], "/mods/aspect/build.axl");
        let used_task = registered(
            "build",
            &[],
            "/repo/tools/foo.axl",
            used("/repo/MODULE.aspect"),
        );
        assert_eq!(
            conflict(vec![&builtin, &used_task]),
            "task \"build\" (from tools/foo.axl) used by MODULE.aspect conflicts with the \
             built-in task \"build\" in @aspect//build.axl; rename the task or nest it under \
             a group"
        );
        let forwarded = registered(
            "build",
            &[],
            "/repo/.aspect/lib/foo.axl",
            exported("/repo/.aspect/index.axl"),
        );
        assert_eq!(
            conflict(vec![&builtin, &forwarded]),
            "task \"build\" (from .aspect/lib/foo.axl) re-exported by .aspect/index.axl \
             conflicts with the built-in task \"build\" in @aspect//build.axl; rename the task \
             or nest it under a group"
        );
    }

    /// No hint where none is known to clear the error: any task or group
    /// whose definition has more than one registration, or is in a
    /// module. Dropping a re-export is no fix, as a file may load the
    /// export, which no registration shows.
    #[test]
    fn a_clash_with_no_known_fix_has_no_hint() {
        let builtin = stub_task_in("build", &[], "/mods/aspect/build.axl");
        let again = registered(
            "build",
            &[],
            "/mods/aspect/build.axl",
            exported("/repo/.aspect/mine.axl"),
        );
        assert_eq!(
            conflict(vec![&builtin, &again]),
            "task \"build\" (from @aspect//build.axl) re-exported by .aspect/mine.axl \
             conflicts with the built-in task \"build\" in @aspect//build.axl"
        );
        let first = registered(
            "t",
            &[],
            "/repo/.aspect/z.axl",
            exported("/repo/.aspect/b.axl"),
        );
        let own = stub_task_in("t", &[], "/repo/.aspect/z.axl");
        assert_eq!(
            conflict(vec![&first, &own]),
            "task \"t\" in .aspect/z.axl conflicts with task \"t\" (from .aspect/z.axl) \
             re-exported by .aspect/b.axl"
        );
        let dep = registered(
            "t",
            &[],
            "/mods/dep/tasks.axl",
            exported("/mods/dep/index.axl"),
        );
        let mine = registered(
            "t",
            &[],
            "/mods/dep/tasks.axl",
            exported("/repo/.aspect/x.axl"),
        );
        assert_eq!(
            conflict(vec![&dep, &mine]),
            "task \"t\" (from @dep//tasks.axl) re-exported by .aspect/x.axl conflicts with task \
             \"t\" (from @dep//tasks.axl) re-exported by @dep//index.axl"
        );
        let b = registered(
            "t",
            &[],
            "/repo/.aspect/z.axl",
            exported("/repo/.aspect/b.axl"),
        );
        let c = registered(
            "t",
            &[],
            "/repo/.aspect/z.axl",
            exported("/repo/.aspect/c.axl"),
        );
        let z = stub_task_in("t", &[], "/repo/.aspect/z.axl");
        assert_eq!(
            conflict(vec![&b, &c, &z]),
            "task \"t\" (from .aspect/z.axl) re-exported by .aspect/c.axl conflicts with task \
             \"t\" (from .aspect/z.axl) re-exported by .aspect/b.axl"
        );
        let builtin = stub_task_in("build", &[], "/mods/aspect/build.axl");
        let a = registered(
            "build",
            &[],
            "/repo/.aspect/z.axl",
            exported("/repo/.aspect/a.axl"),
        );
        let z = stub_task_in("build", &[], "/repo/.aspect/z.axl");
        assert_eq!(
            conflict(vec![&builtin, &a, &z]),
            "task \"build\" (from .aspect/z.axl) re-exported by .aspect/a.axl conflicts with \
             the built-in task \"build\" in @aspect//build.axl"
        );
        let dep = registered(
            "build",
            &[],
            "/mods/dep/tasks.axl",
            exported("/mods/dep/tasks.axl"),
        );
        assert_eq!(
            conflict(vec![&builtin, &dep]),
            "task \"build\" in @dep//tasks.axl conflicts with the built-in task \"build\" in \
             @aspect//build.axl"
        );
        let script = stub_task_in("t", &[], "/repo/dep/tasks.axl");
        let again = registered("t", &[], "/repo/dep/tasks.axl", used("/repo/MODULE.aspect"));
        assert_eq!(
            conflict(vec![&script, &again]),
            "task \"t\" (from dep/tasks.axl) used by MODULE.aspect conflicts with task \"t\" in \
             dep/tasks.axl"
        );
        let group = registered(
            "fast",
            &["build"],
            "/mods/dep/fast.axl",
            exported("/repo/.aspect/mine.axl"),
        );
        assert_eq!(
            conflict(vec![&builtin, &group]),
            "group \"build\" (of task \"build fast\" from @dep//fast.axl, re-exported by \
             .aspect/mine.axl) conflicts with the built-in task \"build\" in @aspect//build.axl"
        );
    }

    /// A top-level task or group named like one of the CLI's own commands
    /// clashes with that command, whether `main` intercepts it before it
    /// builds the command line (`get`) or clap parses it. That no task path
    /// starts with `feature` is what lets `aspect describe 'feature <name>'`
    /// name a feature.
    #[test]
    fn a_task_named_like_a_cli_command_names_the_command() {
        for command in [
            VERSION_COMMAND,
            HELP_COMMAND,
            DESCRIBE_COMMAND,
            FEATURE_COMMAND,
            crate::credential_helper::GET_COMMAND,
        ] {
            let mine = stub_task_in(command, &[], "/repo/.aspect/x.axl");
            assert_eq!(
                conflict(vec![&mine]),
                format!(
                    "task \"{command}\" in .aspect/x.axl conflicts with the CLI's own command \
                     \"{command}\"; rename the task or nest it under a group"
                )
            );
            let mine = stub_task_in("all", &[command], "/repo/.aspect/x.axl");
            assert_eq!(
                conflict(vec![&mine]),
                format!(
                    "group \"{command}\" (of task \"{command} all\" in .aspect/x.axl) conflicts \
                     with the CLI's own command \"{command}\"; rename the group in every task \
                     that uses it"
                )
            );
        }
    }

    #[test]
    fn build_allows_get_task_nested_in_group() {
        // Bazel only invokes the bare `aspect get`, so `aspect dev get` is fine.
        let t = stub_task(
            crate::credential_helper::GET_COMMAND,
            &["dev"],
            SmallMap::new(),
        );
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let dev = root.find_subcommand("dev").expect("dev group present");
        assert!(
            dev.find_subcommand(crate::credential_helper::GET_COMMAND)
                .is_some()
        );
    }

    #[test]
    fn build_allows_feature_task_nested_in_group() {
        let t = stub_task(FEATURE_COMMAND, &["dev"], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let dev = root.find_subcommand("dev").expect("dev group present");
        assert!(dev.find_subcommand(FEATURE_COMMAND).is_some());
    }

    // ── Feature flags: hidden from task help, parseable, listed by `feature` ──

    /// A feature's flags are registered on each task (so they still parse) but
    /// hidden from the task's `--help`; only the task's own "<Task> Options"
    /// section and a discovery footer remain.
    #[test]
    fn feature_flags_are_hidden_from_task_help() {
        let mut task_args: SmallMap<String, Arg> = SmallMap::new();
        task_args.insert("greeting".to_owned(), arg_string("hello"));
        let t = StubTask {
            show_task_options: true,
            ..stub_task("greet", &[], task_args)
        };
        let f = stub_feature("ArtifactUpload");
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![&f as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        let mut greet = root
            .find_subcommand_mut("greet")
            .expect("greet present")
            .clone();
        let help = greet.render_help().to_string();
        assert!(help.contains("Greet Options"), "task section missing");
        assert!(
            !help.contains("Artifact Upload Options"),
            "feature section should be hidden from task help"
        );
        assert!(
            !help.contains("artifact-upload:enabled"),
            "feature flag should be hidden from task help"
        );
        assert!(
            help.contains("aspect feature"),
            "discovery footer missing from task help"
        );
        // Hidden ≠ removed: the flag is still a registered arg on the command.
        assert!(
            greet
                .get_arguments()
                .any(|a| a.get_id() == "artifact-upload:enabled"),
            "feature flag should still be parseable on the task"
        );
    }

    #[test]
    fn feature_list_is_sorted_by_slug_with_summaries() {
        let tips = stub_feature_with_summary("Tips", "Collect tips.");
        let au = stub_feature_with_summary("ArtifactUpload", "Upload artifacts.");
        let blocks: Vec<(&dyn FeatureLike, FeatureBlock)> = [&au, &tips]
            .iter()
            .map(|f| {
                (
                    *f as &dyn FeatureLike,
                    feature_block(*f, &HashSet::new()).unwrap(),
                )
            })
            .collect();
        let mut sorted = blocks;
        sorted.sort_by(|(a, _), (b, _)| a.name().cmp(&b.name()));
        let out = render_feature_list("1.2.3", &sorted, true, &Glyphs::UNICODE);
        let au_at = out.find("artifact-upload").expect("artifact-upload listed");
        let tips_at = out.find("tips").expect("tips listed");
        assert!(au_at < tips_at, "rows should be alphabetical by slug");
        assert!(out.contains("Upload artifacts."), "summary missing");
        assert!(out.contains("aspect feature <NAME>"), "footer missing");
    }

    #[test]
    fn describe_emits_runnable_commands_and_real_flag_strings() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("base_ref".to_owned(), arg_string("main"));
        args.insert(
            "targets".to_owned(),
            Arg::Positional {
                minimum: 0,
                maximum: 8,
                default: Some(vec!["//...".to_owned()]),
                description: None,
            },
        );
        let task = stub_task("login", &["auth"], args);
        let tasks: Vec<&dyn TaskLike> = vec![&task];

        let doc = describe_json(
            "1.2.3",
            &tasks,
            &[],
            &no_groups(&tasks),
            Path::new("/repo"),
            &[],
        );
        let t = &doc["tasks"][0];

        // The command string is the whole point: an agent copies it verbatim.
        assert_eq!(t["command"], "aspect auth login");
        assert_eq!(t["display"], "pane");
        assert_eq!(
            t["console_template_preset"],
            serde_json::json!({"human": null, "agent": null, "pinned": false})
        );
        assert_eq!(t["path"], serde_json::json!(["auth", "login"]));
        assert_eq!(doc["aspect_cli_version"], "1.2.3");

        let by_name = |n: &str| {
            t["args"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"] == n)
                .unwrap()
                .clone()
        };
        // `_` becomes `-` in the flag, matching what Clap actually parses.
        assert_eq!(by_name("base_ref")["flag"], "--base-ref");
        assert_eq!(by_name("base_ref")["default"], "main");
        // Positionals have no flag to type.
        assert_eq!(by_name("targets")["flag"], serde_json::Value::Null);
        assert_eq!(by_name("targets")["type"], "positional");
        // A flag arg carries no cardinality.
        assert_eq!(by_name("base_ref")["minimum"], serde_json::Value::Null);
    }

    #[test]
    fn summary_warning_fires_only_for_undocumented_first_party_tasks() {
        assert!(needs_summary_warning("", ".aspect/deploy.axl"));

        assert!(!needs_summary_warning(
            "Deploy the app.",
            ".aspect/deploy.axl"
        ));
        assert!(!needs_summary_warning("Build it.", "@aspect//build.axl"));
        assert!(!needs_summary_warning("", "@aspect//build.axl"));
        assert!(!needs_summary_warning("", "@some_third_party//task.axl"));
    }

    /// The runtime warning skips `@aspect//` tasks, so enforce the rule here.
    ///
    /// Reads the `include_dir!` embed, not the filesystem, so it works under
    /// Bazel's sandbox where the cargo layout isn't on disk.
    #[test]
    fn every_builtin_task_declares_a_summary() {
        use include_dir::{Dir, include_dir};
        static ASPECT_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/builtins/aspect");

        let mut offenders = Vec::new();
        for f in ASPECT_DIR.find("**/*.axl").unwrap() {
            let Some(text) = f.as_file().and_then(|file| file.contents_utf8()) else {
                continue;
            };
            // `<var> = task(` at column 0, keywords at one indent.
            for (idx, _) in text.match_indices(" = task(\n") {
                let body = &text[idx..];
                let end = body.find("\n)").unwrap_or(body.len());
                if !body[..end].contains("\n    summary = ") {
                    let line = text[..idx].lines().count() + 1;
                    offenders.push(format!("{}:{}", f.path().display(), line));
                }
            }
        }

        assert!(
            offenders.is_empty(),
            "built-in tasks must declare a summary; add `summary = \"…\"` at:\n  {}",
            offenders.join("\n  ")
        );
    }

    /// Every builtin task still loads and registers when the AXL is loaded
    /// after a stop forced the run to end, as in a stop that comes while a
    /// workspace's scripts load: a builtin file's top level stays within
    /// the evaluator checks a file gets past the force (the loader's
    /// `LOAD_CHECKS_PAST_FORCE`). Run in a process of its own (this test
    /// binary again), as the force is the process's.
    #[test]
    fn every_builtin_task_registers_when_loaded_after_a_forced_stop() {
        const CHILD: &str = "ASPECT_CMD_FORCED_LOAD_TEST";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cmd::tests::every_builtin_task_registers_when_loaded_after_a_forced_stop",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        use axl_runtime::eval::{Loader, ModuleEnv, MultiPhaseEval};
        use axl_runtime::module::{AXL_ROOT_MODULE_NAME, ModEvaluator};
        use axl_runtime::{SignalKind, SignalOrigin, Signals};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_path_buf();
        let evaluator = ModEvaluator::new(root.clone());
        let root_mod = evaluator
            .evaluate(AXL_ROOT_MODULE_NAME.to_string(), root.clone())
            .unwrap();
        let modules: Vec<Mod> =
            crate::builtins::expand_builtins(root.clone(), root.join("builtins"))
                .unwrap()
                .into_iter()
                .map(|(name, dir)| evaluator.evaluate(name, dir).unwrap())
                .collect();
        let builtin_tasks = || -> Vec<String> {
            ModuleEnv::with(|env| -> anyhow::Result<Vec<String>> {
                let loader = Loader::new(
                    "test".to_string(),
                    root.clone(),
                    root.clone(),
                    None,
                    &modules,
                );
                let mut mpe = MultiPhaseEval::new(env, &loader);
                let failures = mpe.eval(&[], &root_mod, &modules);
                assert!(failures.is_empty(), "{:?}", failures.files);
                let mut kinds: Vec<String> = mpe.tasks().iter().map(|t| t.kind()).collect();
                kinds.sort();
                Ok(kinds)
            })
            .unwrap()
        };
        let plain = builtin_tasks();
        assert!(plain.iter().any(|k| k == "build"), "{plain:?}");
        let signals = Signals::global();
        signals.record(SignalKind::Interrupt, SignalOrigin::Process);
        signals.force();
        assert!(signals.should_unwind());
        assert_eq!(builtin_tasks(), plain);
    }

    #[test]
    fn positional_requiredness_follows_the_minimum_and_the_default() {
        let required = Arg::Positional {
            minimum: 1,
            maximum: 1,
            default: None,
            description: None,
        };
        let optional = Arg::Positional {
            minimum: 0,
            maximum: 1,
            default: None,
            description: None,
        };
        // `aspect cache diff` is this shape: at least one target pattern, and
        // `//...` when the caller names none. Marking it required would refuse
        // the bare command the default exists to serve.
        let defaulted = Arg::Positional {
            minimum: 1,
            maximum: 512,
            default: Some(vec!["//...".to_owned()]),
            description: None,
        };

        assert!(
            arg_to_clap(Scope::Task, "branch", &required).is_required_set(),
            "a positional declared with `minimum = 1` must be required"
        );
        assert!(
            !arg_to_clap(Scope::Task, "extras", &optional).is_required_set(),
            "a positional that may be omitted must stay optional"
        );
        assert!(
            !arg_to_clap(Scope::Task, "targets", &defaulted).is_required_set(),
            "a positional with a default is satisfied without one being typed"
        );
    }

    #[test]
    fn describe_reports_positional_cardinality_and_derives_requiredness() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        // `Arg::is_required` returns false for every positional, so a required
        // one is only distinguishable via its cardinality.
        args.insert(
            "target".to_owned(),
            Arg::Positional {
                minimum: 1,
                maximum: 1,
                default: None,
                description: None,
            },
        );
        args.insert(
            "extras".to_owned(),
            Arg::Positional {
                minimum: 0,
                maximum: 8,
                default: None,
                description: None,
            },
        );
        args.insert(
            "patterns".to_owned(),
            Arg::Positional {
                minimum: 1,
                maximum: 512,
                default: Some(vec!["//...".to_owned()]),
                description: None,
            },
        );
        let task = stub_task("run", &[], args);
        let tasks: Vec<&dyn TaskLike> = vec![&task];
        let doc = describe_json(
            "1.2.3",
            &tasks,
            &[],
            &no_groups(&tasks),
            Path::new("/repo"),
            &[],
        );
        let by_name = |n: &str| {
            doc["tasks"][0]["args"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"] == n)
                .unwrap()
                .clone()
        };

        assert_eq!(by_name("target")["required"], true);
        assert_eq!(by_name("target")["minimum"], 1);
        assert_eq!(by_name("target")["maximum"], 1);

        assert_eq!(by_name("extras")["required"], false);
        assert_eq!(by_name("extras")["minimum"], 0);
        assert_eq!(by_name("extras")["maximum"], 8);

        // The minimum still describes the cardinality the task relies on; the
        // default is what keeps it off the caller.
        assert_eq!(by_name("patterns")["required"], false);
        assert_eq!(by_name("patterns")["minimum"], 1);
        assert_eq!(by_name("patterns")["default"], serde_json::json!(["//..."]));
    }

    #[test]
    fn describe_retypes_config_overrides_rather_than_stringifying_them() {
        let int_arg = Arg::Int {
            required: false,
            default: 1,
            short: None,
            long: None,
            description: None,
            config_only: false,
        };
        assert_eq!(
            override_as_default(&int_arg, &["2".to_owned()]),
            serde_json::json!(2)
        );

        let bool_arg = Arg::Boolean {
            required: false,
            default: false,
            short: None,
            long: None,
            description: None,
            config_only: false,
        };
        assert_eq!(
            override_as_default(&bool_arg, &["true".to_owned()]),
            serde_json::json!(true)
        );

        // Genuine list args keep their array shape.
        let list_arg = Arg::StringList {
            required: false,
            default: vec![],
            short: None,
            long: None,
            description: None,
            config_only: false,
        };
        assert_eq!(
            override_as_default(&list_arg, &["a".to_owned(), "b".to_owned()]),
            serde_json::json!(["a", "b"])
        );

        // …and numeric lists are re-typed elementwise, not left as strings.
        let int_list = Arg::IntList {
            required: false,
            default: vec![],
            short: None,
            long: None,
            description: None,
            config_only: false,
        };
        assert_eq!(
            override_as_default(&int_list, &["1".to_owned(), "2".to_owned()]),
            serde_json::json!([1, 2])
        );

        // Positional values are target patterns — genuinely strings.
        let positional = Arg::Positional {
            minimum: 0,
            maximum: 8,
            default: None,
            description: None,
        };
        assert_eq!(
            override_as_default(&positional, &["//...".to_owned()]),
            serde_json::json!(["//..."])
        );
    }

    fn arg_custom(description: Option<&str>) -> Arg {
        Arg::Custom {
            typ: TypeCompiled::any(),
            default: None,
            description: description.map(str::to_owned),
        }
    }

    /// `text` as a reader sees it off a terminal: clap's styling and the raw
    /// ANSI of the hand-written sections both removed.
    fn strip_ansi(text: &str) -> String {
        let mut plain = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                chars.by_ref().find(|&c| c == 'm');
            } else {
                plain.push(c);
            }
        }
        plain
    }

    /// The detail page as a reader sees it off a terminal: clap's styling and
    /// the hand-written section's raw ANSI both removed.
    fn plain_feature_detail(f: &StubFeature) -> String {
        let block = feature_block(f, &HashSet::new()).unwrap();
        let help = render_feature_detail(
            "1.2.3",
            f,
            &block,
            &(block.shorthand.clone(), vec![]),
            Path::new("/repo"),
            &[],
            &Glyphs::UNICODE,
        )
        .render_help()
        .ansi()
        .to_string();
        strip_ansi(&help)
    }

    #[test]
    fn feature_detail_lists_config_only_args_under_their_own_heading() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("mode".to_owned(), arg_string("auto"));
        args.insert(
            "templates".to_owned(),
            arg_custom(Some(r#"Overrides keyed by slot, e.g. {"verdict": ...}."#)),
        );
        let mut value_flags = arg_string("");
        if let Arg::String { config_only, .. } = &mut value_flags {
            *config_only = true;
        }
        args.insert("value_flags".to_owned(), value_flags);
        args.insert("bare".to_owned(), arg_custom(None));
        let f = feature_with_args("Console", "Customize the console.", args);

        let help = plain_feature_detail(&f);
        let tail = help
            .split_once("Console Options:\n")
            .map(|(_, tail)| tail)
            .unwrap_or_else(|| panic!("no flag heading: {help}"));
        assert_eq!(
            tail,
            "      --console:mode <console:mode>  [default: auto]\n\
             \n\
             Set in .aspect/config.axl:\n      \
                   templates\n          \
                       Overrides keyed by slot, e.g. {\"verdict\": ...}.\n      \
                   value_flags\n      \
                   bare\n\
             \n\
             Set these as ctx.features[Console].args.<NAME> in .aspect/config.axl; \
             they have no command-line flag.\n",
        );
    }

    #[test]
    fn feature_detail_indents_every_non_blank_line_of_a_multi_line_config_arg_help() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert(
            "templates".to_owned(),
            arg_custom(Some("First line.\n\nSecond line.")),
        );
        let help = plain_feature_detail(&feature_with_args("Console", "", args));
        assert!(
            help.contains("      templates\n          First line.\n\n          Second line.\n"),
            "{help}"
        );
    }

    #[test]
    fn feature_detail_without_config_only_args_has_no_config_heading() {
        let help = plain_feature_detail(&stub_feature("ArtifactUpload"));
        assert!(!help.contains(CONFIG_ARGS_HEADING), "{help}");
        assert!(!help.contains("ctx.features["), "{help}");
    }

    #[test]
    fn feature_detail_renders_flags_and_defined_in_line() {
        let f = stub_feature("ArtifactUpload");
        let block = feature_block(&f, &HashSet::new()).unwrap();
        let help = render_feature_detail(
            "1.2.3",
            &f,
            &block,
            &(block.shorthand.clone(), vec![]),
            Path::new("/repo"),
            &[],
            &Glyphs::UNICODE,
        )
        .render_help()
        .to_string();
        assert!(help.contains("Artifact Upload Options"), "heading missing");
        assert!(help.contains("artifact-upload:enabled"), "flag missing");
        let help = strip_ansi(&help);
        assert!(
            help.contains(
                "\n      --artifact-upload, --artifact-upload:enabled[=<artifact-upload:enabled>]\n"
            ),
            "shorthand should share the enabled row: {help}"
        );
        assert!(
            !help.contains("--artifact-upload["),
            "one row, not two: {help}"
        );
        assert!(
            help.contains("ArtifactUpload feature defined in"),
            "defined-in line missing"
        );
    }

    #[test]
    fn print_feature_help_exit_codes() {
        let f = stub_feature("ArtifactUpload");
        let cmd = Cmd {
            tasks: vec![],
            features: vec![&f as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        assert_eq!(cmd.print_feature_help("0.0.0", None), ExitCode::SUCCESS);
        assert_eq!(
            cmd.print_feature_help("0.0.0", Some("artifact-upload")),
            ExitCode::SUCCESS
        );
        assert_eq!(
            cmd.print_feature_help("0.0.0", Some("nope")),
            ExitCode::from(2)
        );
    }

    // ── Dispatch ───────────────────────────────────────────────────────────

    #[test]
    fn dispatch_extracts_task_id_and_key() {
        let t = stub_task("greet", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet", "--task:name=smoke"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        assert_eq!(dispatch.task_id, 0);
        assert_eq!(dispatch.task_name, "smoke");
        assert!(dispatch.task_uuid.is_none());
    }

    /// `task_kind` is what identifies *which* task is running (`main.rs` gates
    /// the stdout-telemetry redirect on it). `task_name` cannot serve: it is
    /// auto-suffixed when absent and arbitrary when `--task:name` is given.
    #[test]
    fn dispatch_reports_the_leaf_subcommand_as_the_task_kind() {
        let t = stub_task("mcp", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");

        let matches = root
            .clone()
            .try_get_matches_from(["aspect", "mcp"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        assert_eq!(dispatch.task_kind, "mcp");
        assert_ne!(dispatch.task_name, "mcp");

        let matches = root
            .try_get_matches_from(["aspect", "mcp", "--task:name=renamed"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        assert_eq!(dispatch.task_kind, "mcp");
        assert_eq!(dispatch.task_name, "renamed");
    }

    #[test]
    fn dispatch_defaults_task_name_to_kind_with_suffix_when_absent() {
        let t = stub_task("greet", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        // Auto-named as `<kind>-<suffix>`; the suffix is random so assert the prefix.
        assert!(
            dispatch.task_name.starts_with("greet-"),
            "expected greet-<suffix>, got {}",
            dispatch.task_name
        );
        assert!(dispatch.task_name.len() > "greet-".len());
    }

    #[test]
    fn dispatch_accepts_deprecated_task_key() {
        let t = stub_task("greet", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet", "--task-key=legacy"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        assert_eq!(dispatch.task_name, "legacy");
    }

    #[test]
    fn dispatch_task_name_wins_over_deprecated_task_key() {
        let t = stub_task("greet", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet", "--task:name=winner", "--task-key=loser"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        assert_eq!(dispatch.task_name, "winner");
    }

    #[test]
    fn dispatch_extracts_friendly_name() {
        let t = stub_task("greet", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let with = root
            .clone()
            .try_get_matches_from(["aspect", "greet", "--task:friendly-name=My Build"])
            .expect("parse ok");
        assert_eq!(
            cmd.dispatch(with).expect("dispatch ok").task_friendly_name,
            Some("My Build".to_owned())
        );
        let without = root
            .try_get_matches_from(["aspect", "greet"])
            .expect("parse ok");
        assert!(
            cmd.dispatch(without)
                .expect("dispatch ok")
                .task_friendly_name
                .is_none()
        );
    }

    #[test]
    fn dispatch_extracts_task_uuid() {
        let t = stub_task("greet", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let uuid = "12345678-1234-1234-1234-123456789abc";
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet", "--task:id", uuid])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        assert_eq!(dispatch.task_uuid.as_deref(), Some(uuid));
    }

    #[test]
    fn dispatch_parses_timing_summary() {
        let t = stub_task("greet", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");

        let parse = |args: &[&str]| {
            let matches = root.clone().try_get_matches_from(args);
            matches.map(|m| cmd.dispatch(m).expect("dispatch ok").timing)
        };

        assert_eq!(
            parse(&["aspect", "greet", "--task:timing-summary=short"]).unwrap(),
            TimingMode::Short
        );
        // Default flows from the flag's default_value, not Default::default().
        assert_eq!(parse(&["aspect", "greet"]).unwrap(), TimingMode::Detailed);
        // Invalid level is rejected by the value parser at parse time.
        assert!(parse(&["aspect", "greet", "--task:timing-summary=verbose"]).is_err());
    }

    /// An unset string arg defaults to `""`, which help must not print as
    /// `[default: ]`; a non-empty default, from the schema or a config.axl
    /// override, is still shown.
    #[test]
    fn help_shows_a_string_default_only_when_non_empty() {
        let unset = arg_string("");
        let hidden = |arg: &ClapArg| arg.is_hide_default_value_set();

        assert!(hidden(&arg_to_clap(Scope::Task, "name", &unset)));
        assert!(!hidden(&arg_to_clap(
            Scope::Task,
            "name",
            &arg_string("world")
        )));

        let overridden = |value: &str| {
            let base = arg_to_clap(Scope::Task, "name", &unset);
            with_override(base, &unset, &[value.to_owned()])
        };
        assert!(!hidden(&overridden("from-config")));
        assert!(hidden(&overridden("")));

        let mut cmd = Command::new("t").arg(arg_to_clap(Scope::Task, "name", &unset));
        let help = cmd.render_help().to_string();
        assert!(!help.contains("[default"), "{help}");
    }

    /// A config.axl int too wide for the flag is not Clap's default, but help
    /// shows it rather than the schema default the task never gets, and a
    /// required flag stops being required, as with any override.
    #[test]
    fn help_shows_an_override_too_wide_for_the_flag() {
        let count = Arg::UInt {
            required: true,
            default: 1,
            short: None,
            long: None,
            description: Some("How many.".to_owned()),
            config_only: false,
        };
        let base = arg_to_clap(Scope::Task, "count", &count);
        let clap_arg = with_override(base, &count, &["1099511627776".to_owned()]);
        let mut cmd = Command::new("t").arg(clap_arg);
        let help = cmd.render_help().to_string();
        assert!(
            help.contains("How many. [default: 1099511627776]"),
            "{help}"
        );
        assert!(!help.contains("[default: 1]"), "{help}");
        cmd.try_get_matches_from_mut(["t"])
            .expect("neither a default for Clap to refuse nor a required flag");
    }

    // ── `--task:*` flags: help visibility and parse positions ──────────────

    /// The `--help` of a `greet` task with one `recipient` arg, built through
    /// the full root so the globals are propagated as they are in `main`.
    fn greet_help(show_task_options: bool) -> String {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("recipient".to_owned(), arg_string("world"));
        let t = StubTask {
            show_task_options,
            ..stub_task("greet", &[], args)
        };
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        root.find_subcommand_mut("greet")
            .expect("greet subcommand")
            .render_help()
            .to_string()
    }

    #[test]
    fn help_omits_task_options_and_features_footer_by_default() {
        let help = greet_help(false);
        assert!(help.contains("Greet Options:"), "{help}");
        assert!(help.contains("-h, --help"), "{help}");
        for absent in ["Task Options:", "--task:", "--task-key", "aspect feature"] {
            assert!(!help.contains(absent), "{absent:?} leaked into: {help}");
        }
        assert!(
            help.trim_end().ends_with("Print help"),
            "expected no footer after the options: {help}"
        );
    }

    #[test]
    fn help_lists_task_options_after_the_tasks_own_when_shown() {
        let help = greet_help(true);
        let position = |needle: &str| {
            help.find(needle)
                .unwrap_or_else(|| panic!("{needle:?} missing from: {help}"))
        };
        let sections = [
            position("Greet Options:"),
            position("Task Options:"),
            position("\nOptions:"),
            position("aspect feature"),
        ];
        assert!(sections.is_sorted(), "sections out of order: {help}");
        for flag in [
            "--task:name",
            "--task:friendly-name",
            "--task:id",
            "--task:timing-summary",
        ] {
            assert!(
                position(flag) > sections[1] && position(flag) < sections[2],
                "{flag} is not under Task Options: {help}"
            );
        }
        assert!(!help.contains("--task-key"), "{help}");
    }

    /// The passthrough notes do not depend on `show_task_options`; only the
    /// features paragraph does, and it follows them.
    #[test]
    fn help_footer_puts_passthrough_notes_before_the_features_pointer() {
        let footer = |show_task_options: bool| {
            let mut args: SmallMap<String, Arg> = SmallMap::new();
            args.insert(
                "forwarded".to_owned(),
                Arg::Passthrough {
                    position: PassthroughPosition::PostCommand,
                    value_flags_from: None,
                    known_flags_from: None,
                    description: Some("Other flags go to the tool.".to_owned()),
                },
            );
            help_footer(&StubTask {
                show_task_options,
                ..stub_task("greet", &[], args)
            })
        };

        assert_eq!(
            footer(false),
            "\n\n\x1b[38;5;247mOther flags go to the tool.\x1b[0m"
        );
        let shown = footer(true);
        assert!(shown.starts_with(&footer(false)), "{shown:?}");
        assert!(shown.ends_with("run `aspect feature` to list them.\x1b[0m"));
        assert_eq!(shown.matches("\n\n").count(), 2, "{shown:?}");

        let plain = stub_task("greet", &[], SmallMap::new());
        assert_eq!(help_footer(&plain), "");
    }

    // ── Config-only args in `--help` and `aspect describe` ────────────────

    /// The plain `--help` of a top-level `task`, built through the full root
    /// as in `main`.
    fn plain_task_help(task: &StubTask) -> String {
        let cmd = Cmd {
            tasks: vec![task],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd
            .build_with("0.0.0", false, Surface::Help)
            .expect("build ok");
        root.build();
        let help = root
            .find_subcommand_mut(&task.name)
            .expect("task subcommand")
            .render_help()
            .ansi()
            .to_string();
        strip_ansi(&help)
    }

    /// A Bazel-shaped task: one flag, a config-only list whose help carries a
    /// `{`, a custom arg without help, and a passthrough bucket for the footer.
    fn config_args_task() -> StubTask {
        let mut value_flags = arg_string_list(&["-c"], true);
        if let Arg::StringList { description, .. } = &mut value_flags {
            *description =
                Some(r#"Flags that take a separate value, e.g. {"-c": ...}."#.to_owned());
        }
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("recipient".to_owned(), arg_string("world"));
        args.insert("value_flags".to_owned(), value_flags);
        args.insert("settings".to_owned(), arg_custom(None));
        args.insert(
            "forwarded".to_owned(),
            Arg::Passthrough {
                position: PassthroughPosition::PostCommand,
                value_flags_from: Some("value_flags".to_owned()),
                known_flags_from: None,
                description: Some("Other flags go to the tool.".to_owned()),
            },
        );
        stub_task("greet", &[], args)
    }

    #[test]
    fn task_help_lists_config_only_args_under_their_own_heading() {
        let help = plain_task_help(&config_args_task());
        let tail = help
            .split_once("\nOptions:\n")
            .map(|(_, tail)| tail)
            .unwrap_or_else(|| panic!("no generic options heading: {help}"));
        assert_eq!(
            tail,
            "      --tui[=<true|false>]  Run in the Aspect terminal UI (experimental); `aspect settings set console.tui auto` opens it for every command\n  \
               -h, --help                Print help\n\
             \n\
             Set in .aspect/config.axl:\n      \
                   value_flags\n          \
                       Flags that take a separate value, e.g. {\"-c\": ...}.\n      \
                   settings\n\
             \n\
             Set these as ctx.tasks[\"greet\"].args.<NAME> in .aspect/config.axl; \
             they have no command-line flag.\n\
             \n\
             Other flags go to the tool.\n",
        );
        assert!(!help.contains("--value-flags"), "{help}");
        assert!(!help.contains("--settings"), "{help}");
    }

    #[test]
    fn task_help_without_config_only_args_has_no_config_heading() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("recipient".to_owned(), arg_string("world"));
        let help = plain_task_help(&stub_task("greet", &[], args));
        let tail = help
            .split_once("Greet Options:\n")
            .map(|(_, tail)| tail)
            .unwrap_or_else(|| panic!("no task options heading: {help}"));
        assert_eq!(
            tail,
            "      --recipient <recipient>  [default: world]\n\
             \n\
             Options:\n      \
                   --tui[=<true|false>]  Run in the Aspect terminal UI (experimental); `aspect settings set console.tui auto` opens it for every command\n  \
               -h, --help                Print help\n",
        );
    }

    /// Only the builtin module's `private/feature/` holds internal
    /// features: a repository's own `private/feature/` folder, or another
    /// module's, does not.
    #[test]
    fn only_the_builtin_modules_private_features_are_internal() {
        let builtin = Mod::new(
            PathBuf::from("/cache"),
            axl_runtime::module::AXL_BUILTIN_MODULE_NAME.to_owned(),
            PathBuf::from("/cache/aspect"),
        );
        let other = Mod::new(
            PathBuf::from("/cache"),
            "rules_x".to_owned(),
            PathBuf::from("/cache/rules_x"),
        );
        let modules = [builtin, other];
        let at = |path: &str| {
            let mut f = stub_feature("Bridge");
            f.path = PathBuf::from(path);
            internal_feature(&f, &modules)
        };
        assert!(at("/cache/aspect/private/feature/bridge.axl"));
        assert!(!at("/cache/aspect/feature/console.axl"));
        assert!(!at("/repo/.aspect/private/feature/mine.axl"));
        assert!(!at("/cache/rules_x/private/feature/theirs.axl"));
        let none: [Mod; 0] = [];
        let mut f = stub_feature("Bridge");
        f.path = PathBuf::from("/cache/aspect/private/feature/bridge.axl");
        assert!(!internal_feature(&f, &none));
    }

    /// `--tui` is declared on the help surface alone: the parse surface
    /// leaves a `--tui` that reaches it (a Bazel flag's value) to the task's
    /// passthrough, and help still lists it.
    #[test]
    fn tui_is_declared_for_help_alone() {
        let task = config_args_task();
        let cmd = Cmd {
            tasks: vec![&task],
            features: vec![],
            groups: vec![],
            layout: Layout::PIPED,
            aspect_root: Path::new("/repo"),
            modules: &[],
        };
        let longs = |surface: Surface| {
            let mut root = cmd.build_with("0.0.0", false, surface).expect("build ok");
            root.build();
            let on_root = root.get_arguments().any(|a| a.get_long() == Some("tui"));
            let on_task = root
                .find_subcommand("greet")
                .expect("task")
                .get_arguments()
                .any(|a| a.get_long() == Some("tui"));
            (on_root, on_task)
        };
        assert_eq!(longs(Surface::Parse), (false, false));
        assert_eq!(longs(Surface::Help), (true, true));

        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let argv: Vec<OsString> = ["aspect", "greet", "-c", "--tui", "--recipient=x"]
            .map(OsString::from)
            .into();
        let routed = cmd.route_unrecognized_flags(&root, argv);
        let matches = root.try_get_matches_from(routed).expect("parse ok");
        let greet = matches.subcommand_matches("greet").expect("greet");
        let forwarded: Vec<&String> = greet
            .get_many::<String>("forwarded")
            .expect("forwarded")
            .collect();
        assert_eq!(forwarded, ["-c", "--tui"]);
    }

    #[test]
    fn config_args_are_set_through_the_tasks_group_path() {
        let nested = stub_task("login", &["auth", "sso"], SmallMap::new());
        assert_eq!(
            task_config_setter(&nested),
            r#"ctx.tasks["auth/sso/login"].args"#
        );
        let f = stub_feature("ArtifactUpload");
        assert_eq!(
            feature_config_setter(&f),
            "ctx.features[ArtifactUpload].args"
        );
    }

    #[test]
    fn describe_lists_a_tasks_config_only_args_apart_from_its_flags() {
        let task = config_args_task();
        let tasks: Vec<&dyn TaskLike> = vec![&task];
        let doc = describe_json(
            "1.2.3",
            &tasks,
            &[],
            &no_groups(&tasks),
            Path::new("/repo"),
            &[],
        );
        let t = &doc["tasks"][0];

        let arg_names: Vec<&str> = t["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["name"].as_str().unwrap())
            .collect();
        assert_eq!(arg_names, ["recipient", "forwarded"]);
        assert_eq!(
            t["config_args"],
            serde_json::json!([
                {
                    "name": "value_flags",
                    "type": "string_list",
                    "config_only": true,
                    "config_axl": "ctx.tasks[\"greet\"].args.value_flags",
                    "description": "Flags that take a separate value, e.g. {\"-c\": ...}.",
                },
                {
                    "name": "settings",
                    "type": "custom",
                    "config_only": true,
                    "config_axl": "ctx.tasks[\"greet\"].args.settings",
                    "description": null,
                },
            ])
        );

        let plain = stub_task("plain", &[], SmallMap::new());
        let tasks: Vec<&dyn TaskLike> = vec![&plain];
        let doc = describe_json(
            "1.2.3",
            &tasks,
            &[],
            &no_groups(&tasks),
            Path::new("/repo"),
            &[],
        );
        assert_eq!(doc["tasks"][0]["config_args"], serde_json::json!([]));
    }

    #[test]
    fn describe_lists_a_features_config_only_args_apart_from_its_flags() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("mode".to_owned(), arg_string("auto"));
        args.insert(
            "templates".to_owned(),
            arg_custom(Some("Overrides keyed by slot.")),
        );
        let console = feature_with_args("Console", "", args);
        let mut only: SmallMap<String, Arg> = SmallMap::new();
        only.insert("templates".to_owned(), arg_custom(None));
        let config_only = feature_with_args("ConfigOnly", "", only);
        let features: Vec<&dyn FeatureLike> = vec![&console, &config_only];
        let doc = describe_json(
            "1.2.3",
            &[],
            &features,
            &no_groups(&[]),
            Path::new("/repo"),
            &[],
        );

        let f = &doc["features"][0];
        assert_eq!(f["name"], "console");
        assert_eq!(f["flags"].as_array().unwrap().len(), 1);
        assert_eq!(f["flags"][0]["flag"], "--console:mode");
        assert_eq!(
            f["config_args"],
            serde_json::json!([{
                "name": "templates",
                "type": "custom",
                "config_only": true,
                "config_axl": "ctx.features[Console].args.templates",
                "description": "Overrides keyed by slot.",
            }])
        );
        // A feature with no flags at all is still described for its config args.
        let g = &doc["features"][1];
        assert_eq!(g["name"], "config-only");
        assert_eq!(g["flags"], serde_json::json!([]));
        assert_eq!(g["config_args"][0]["name"], "templates");
    }

    #[test]
    fn describe_selects_a_feature_by_its_feature_command() {
        let f = stub_feature("ArtifactUpload");
        let features: Vec<&dyn FeatureLike> = vec![&f];
        let doc = describe_json(
            "1.2.3",
            &[],
            &features,
            &no_groups(&[]),
            Path::new("/repo"),
            &[],
        );
        for name in ["feature artifact-upload", "aspect feature artifact-upload"] {
            let found = select_feature(&doc, name).unwrap_or_else(|| panic!("{name:?}"));
            assert_eq!(found["name"], "artifact-upload");
        }
        for miss in ["artifact-upload", "featureartifact-upload", "feature nope"] {
            assert!(select_feature(&doc, miss).is_none(), "{miss:?}");
        }
    }

    #[test]
    fn describe_suggests_a_task_or_the_feature_command() {
        let doc = serde_json::json!({
            "tasks": [
                {"command": "aspect check"},
                {"command": "aspect consul"},
                {"command": "aspect lint"},
            ],
            "features": [{"name": "console"}, {"name": "lint"}, {"name": "tips"}],
        });
        for (want, expected) in [
            ("chekc", Some("check")),
            ("feature consle", Some("feature console")),
            ("console", Some("feature console")),
            ("tips", Some("feature tips")),
            ("consle", Some("feature console")),
            ("consull", Some("consul")),
            ("lnt", Some("lint")),
            ("tip", Some("feature tips")),
            ("ti", None),
            ("nonesuch", None),
        ] {
            assert_eq!(
                describe_suggestion(&doc, want).as_deref(),
                expected,
                "{want:?}"
            );
            if let Some(name) = expected {
                assert!(
                    select_task(&doc, name)
                        .or_else(|| select_feature(&doc, name))
                        .is_some(),
                    "{name:?} is suggested but not accepted"
                );
            }
        }
    }

    #[test]
    fn root_and_group_help_hide_task_options() {
        let top = stub_task("greet", &[], SmallMap::new());
        let nested = stub_task("login", &["auth"], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&top, &nested],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let group = root
            .find_subcommand_mut("auth")
            .expect("auth group")
            .render_help()
            .to_string();
        assert!(!group.contains("--task:"), "{group}");
        let root_help = root.render_help().to_string();
        assert!(!root_help.contains("--task:"), "{root_help}");
    }

    /// A `--task:*` flag typed before the task name reaches the task: the
    /// root's global value wins over the task-level declaration's default.
    #[test]
    fn dispatch_reads_task_options_typed_before_the_task_name() {
        let t = stub_task("greet", &["utils"], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let dispatch = |argv: &[&str]| {
            let matches = root.clone().try_get_matches_from(argv).expect("parse ok");
            cmd.dispatch(matches).expect("dispatch ok")
        };

        let before_group = dispatch(&[
            "aspect",
            "--task:name=early",
            "--task:timing-summary=short",
            "utils",
            "greet",
        ]);
        assert_eq!(before_group.task_name, "early");
        assert_eq!(before_group.timing, TimingMode::Short);

        let before_task = dispatch(&["aspect", "utils", "--task:name=mid", "greet"]);
        assert_eq!(before_task.task_name, "mid");
        assert_eq!(before_task.timing, TimingMode::Detailed);
    }

    // ── Override merge (no heap path: no overrides applied) ────────────────

    /// The secret flags in each spelling the parser takes, a bare-capable
    /// one's with `=`, and the other value-taking shorts.
    #[test]
    fn secret_and_value_short_flags() {
        let with = |short: Option<&str>, bare: Option<&str>, secret: bool| Arg::String {
            required: false,
            default: String::new(),
            short: short.map(str::to_owned),
            long: None,
            values: None,
            description: None,
            bare: bare.map(str::to_owned),
            config_only: false,
            secret,
        };
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("api_token".to_owned(), with(Some("t"), None, true));
        args.insert("key".to_owned(), with(None, Some("default"), true));
        args.insert("message".to_owned(), with(Some("m"), None, false));
        args.insert("mode".to_owned(), with(Some("o"), Some("x"), false));
        let t = stub_task("deploy", &[], args);
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        assert_eq!(cmd.secret_flags(0), ["--api-token", "--key=", "-t"]);
        assert_eq!(cmd.value_short_flags(0), ["-m", "-o="]);
    }

    #[test]
    fn task_args_merges_cli_value() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("greeting".to_owned(), arg_string("hello"));
        let t = stub_task("greet", &[], args);
        let cmd = Cmd {
            tasks: vec![&t],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet", "--greeting=hi"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");

        Heap::temp(|heap| {
            let merged = dispatch.task_args(&t, heap);
            let v = merged.get("greeting").expect("present");
            assert_eq!(v.unpack_str(), Some("hi"));
        });
    }

    #[test]
    fn clap_id_for_task_is_bare_name() {
        let arg = arg_string("");
        assert_eq!(clap_id(Scope::Task, "upload_bucket", &arg), "upload_bucket");
    }

    #[test]
    fn clap_id_for_feature_uses_prefix() {
        let arg = arg_string("");
        assert_eq!(
            clap_id(Scope::Feature("artifact-upload"), "mode", &arg),
            "artifact-upload:mode"
        );
    }

    /// A `long` override changes the flag spelling but NOT the ID's namespace:
    /// the ID stays feature-prefixed so it can never collide with a task arg ID
    /// (only the long flag can, which `task_command` resolves by skipping).
    #[test]
    fn clap_id_for_feature_prefixes_long_override() {
        let arg = Arg::String {
            required: false,
            default: String::new(),
            short: None,
            long: Some("custom-flag".to_owned()),
            values: None,
            description: None,
            bare: None,
            config_only: false,
            secret: false,
        };
        assert_eq!(
            clap_id(Scope::Feature("artifact-upload"), "mode", &arg),
            "artifact-upload:custom-flag"
        );
        assert_eq!(
            long_flag(Scope::Feature("artifact-upload"), "mode", &arg),
            "custom-flag"
        );
    }

    /// A feature arg `long`-overridden to a flag a task already owns (the
    /// `Deployment` feature's `--deployment` vs `auth login --deployment`) must
    /// not shadow or duplicate the task's arg: the task wins, and the feature
    /// falls back to its schema defaults on that command.
    #[test]
    fn feature_long_override_yields_to_task_arg() {
        let mut targs: SmallMap<String, Arg> = SmallMap::new();
        targs.insert("deployment".to_owned(), arg_string(""));
        let t = stub_task("login", &[], targs);

        let mut fargs: SmallMap<String, Arg> = SmallMap::new();
        fargs.insert(
            "deployment".to_owned(),
            arg_string_with_long("", "deployment"),
        );
        fargs.insert("remote".to_owned(), arg_string_with_long("", "remote"));
        let f = feature_with_args("Deployment", "Stub feature.", fargs);

        let cmd = Cmd {
            tasks: vec![&t as &dyn TaskLike],
            features: vec![&f as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        // Panics in debug builds without the skip: duplicate `deployment` arg.
        let matches = root
            .try_get_matches_from(["aspect", "login", "--deployment", "prod"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");

        Heap::temp(|heap| {
            let task_args = dispatch.task_args(&t, heap);
            assert_eq!(
                task_args.get("deployment").expect("present").unpack_str(),
                Some("prod")
            );
            let feat_args = dispatch.feature_args(&f, heap);
            // Skipped on this command: schema default, not the task's value.
            assert_eq!(
                feat_args.get("deployment").expect("present").unpack_str(),
                Some("")
            );
            // The non-colliding sibling arg stays registered and readable.
            assert_eq!(
                feat_args.get("remote").expect("present").unpack_str(),
                Some("")
            );
        });
    }

    /// On a task without a colliding arg, the overridden long parses normally
    /// and routes to the feature.
    #[test]
    fn feature_long_override_parses_on_non_colliding_task() {
        let t = stub_task("greet", &[], SmallMap::new());
        let mut fargs: SmallMap<String, Arg> = SmallMap::new();
        fargs.insert("remote".to_owned(), arg_string_with_long("", "remote"));
        let f = feature_with_args("Deployment", "Stub feature.", fargs);
        let cmd = Cmd {
            tasks: vec![&t as &dyn TaskLike],
            features: vec![&f as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet", "--remote=exec"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        Heap::temp(|heap| {
            let feat_args = dispatch.feature_args(&f, heap);
            assert_eq!(
                feat_args.get("remote").expect("present").unpack_str(),
                Some("exec")
            );
        });
    }

    /// `--tips` is `--tips:enabled=true` and `--tips=false` is
    /// `--tips:enabled=false`, both counted as typed; leaving both out keeps the
    /// schema default, untyped.
    #[test]
    fn feature_shorthand_sets_enabled() {
        let t = stub_task("greet", &[], SmallMap::new());
        let f = stub_feature("Tips");
        let cmd = Cmd {
            tasks: vec![&t as &dyn TaskLike],
            features: vec![&f as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        for (argv, want, explicit) in [
            (&["aspect", "greet", "--tips"][..], true, true),
            (&["aspect", "greet", "--tips=true"][..], true, true),
            (&["aspect", "greet", "--tips=false"][..], false, true),
            (
                &["aspect", "greet", "--tips:enabled=false"][..],
                false,
                true,
            ),
            (&["aspect", "greet"][..], true, false),
        ] {
            let matches = root.clone().try_get_matches_from(argv).expect("parse ok");
            let dispatch = cmd.dispatch(matches).expect("dispatch ok");
            Heap::temp(|heap| {
                let args = dispatch.feature_args(&f, heap);
                assert_eq!(
                    args.get("enabled").and_then(|v| v.unpack_bool()),
                    Some(want),
                    "{argv:?}"
                );
                assert_eq!(args.is_explicit_key("enabled"), explicit, "{argv:?}");
            });
        }
        assert!(
            root.clone()
                .try_get_matches_from(["aspect", "greet", "--tips=maybe"])
                .is_err(),
            "the shorthand takes the booleans `--tips:enabled` takes"
        );
    }

    /// Both spellings typed with different values is an error naming both;
    /// typed with the same value it is not.
    #[test]
    fn feature_shorthand_conflicting_with_enabled_is_an_error() {
        let t = stub_task("greet", &[], SmallMap::new());
        let f = stub_feature("Tips");
        let cmd = Cmd {
            tasks: vec![&t as &dyn TaskLike],
            features: vec![&f as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let mut check = |argv: &[&str]| {
            let matches = root.clone().try_get_matches_from(argv).expect("parse ok");
            cmd.feature_flag_conflict(&mut root, &matches)
        };
        let err = check(&["aspect", "greet", "--tips=false", "--tips:enabled"])
            .expect_err("conflict is an error");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert_eq!(err.exit_code(), 2, "a usage error, as clap's own are");
        let text = err.render().to_string();
        assert!(
            text.contains("--tips=false conflicts with --tips:enabled=true; pass only one of them"),
            "{text}"
        );
        assert!(text.contains("Usage: aspect greet"), "{text}");
        assert!(check(&["aspect", "greet", "--tips", "--tips:enabled=true"]).is_ok());
    }

    /// The shorthand outranks a config.axl `enabled` the way `--tips:enabled`
    /// does, and config.axl still applies when neither is typed.
    #[test]
    fn feature_shorthand_wins_over_config() {
        let t = stub_task("greet", &[], SmallMap::new());
        let f = stub_feature("Tips");
        let cmd = Cmd {
            tasks: vec![&t as &dyn TaskLike],
            features: vec![&f as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        for (argv, want) in [
            (&["aspect", "greet", "--tips"][..], true),
            (&["aspect", "greet", "--tips:enabled"][..], true),
            (&["aspect", "greet"][..], false),
        ] {
            let matches = root.clone().try_get_matches_from(argv).expect("parse ok");
            let leaf = deepest_subcommand(&matches).expect("leaf").clone();
            Heap::temp(|heap| {
                let config = Arguments::new();
                config.insert("enabled".to_owned(), heap.alloc(false));
                let args = merge_args(
                    f.args(),
                    heap.alloc(config),
                    &leaf,
                    heap,
                    Scope::Feature("tips"),
                );
                assert_eq!(
                    args.get("enabled").and_then(|v| v.unpack_bool()),
                    Some(want),
                    "{argv:?}"
                );
            });
        }
    }

    /// A task arg named like a feature keeps its flag on that task: the
    /// shorthand is not registered there, the task reads its own value, and
    /// `--<feature>:enabled` still works.
    #[test]
    fn feature_shorthand_yields_to_task_arg() {
        let mut targs: SmallMap<String, Arg> = SmallMap::new();
        targs.insert("tips".to_owned(), arg_string(""));
        let t = stub_task("greet", &[], targs);
        let f = stub_feature("Tips");
        let cmd = Cmd {
            tasks: vec![&t as &dyn TaskLike],
            features: vec![&f as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet", "--tips=on", "--tips:enabled=false"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        Heap::temp(|heap| {
            assert_eq!(
                dispatch
                    .task_args(&t, heap)
                    .get("tips")
                    .and_then(|v| v.unpack_str()),
                Some("on")
            );
            assert_eq!(
                dispatch
                    .feature_args(&f, heap)
                    .get("enabled")
                    .and_then(|v| v.unpack_bool()),
                Some(false)
            );
        });
    }

    /// No shorthand where the bare flag is the CLI's own or a feature arg's
    /// (`deployment` and its `long = "deployment"` arg), on any task.
    #[test]
    fn feature_shorthand_skips_reserved_flags() {
        let mut dargs = stub_feature("Deployment").args;
        dargs.insert(
            "deployment".to_owned(),
            arg_string_with_long("", "deployment"),
        );
        let deployment = feature_with_args("Deployment", "", dargs);
        let help = stub_feature("Help");
        let tips = stub_feature("Tips");
        let features: Vec<&dyn FeatureLike> = vec![&deployment, &help, &tips];
        let reserved = shorthand_reserved(&[], &features);
        let shorthand = |f: &StubFeature| feature_block(f, &reserved).unwrap().shorthand;
        assert_eq!(shorthand(&deployment), None);
        assert_eq!(shorthand(&help), None);
        assert_eq!(shorthand(&tips).as_deref(), Some("tips"));

        let t = stub_task("greet", &[], SmallMap::new());
        let cmd = Cmd {
            tasks: vec![&t as &dyn TaskLike],
            features,
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let matches = root
            .try_get_matches_from(["aspect", "greet", "--deployment=prod"])
            .expect("parse ok");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        Heap::temp(|heap| {
            let args = dispatch.feature_args(&deployment, heap);
            assert_eq!(
                args.get("deployment").and_then(|v| v.unpack_str()),
                Some("prod")
            );
            assert_eq!(
                args.get("enabled").and_then(|v| v.unpack_bool()),
                Some(true)
            );
        });
    }

    /// A task wrapping a tool, with both buckets: `vals` is the post-command
    /// value-taking list, `known` (post-command) and `startup_known`
    /// (pre-command) the value-less ones.
    fn wrapping_task(
        name: &str,
        vals: &[&str],
        known: &[&str],
        startup_known: &[&str],
    ) -> StubTask {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("targets".to_owned(), arg_positional());
        args.insert("vals".to_owned(), arg_string_list(vals, true));
        args.insert("known".to_owned(), arg_string_list(known, true));
        args.insert(
            "startup_known".to_owned(),
            arg_string_list(startup_known, true),
        );
        args.insert("startup_vals".to_owned(), arg_string_list(&[], true));
        for (bucket, position, vals_from, known_from) in [
            ("post", PassthroughPosition::PostCommand, "vals", "known"),
            (
                "pre",
                PassthroughPosition::PreCommand,
                "startup_vals",
                "startup_known",
            ),
        ] {
            args.insert(
                bucket.to_owned(),
                Arg::Passthrough {
                    position,
                    value_flags_from: Some(vals_from.to_owned()),
                    known_flags_from: Some(known_from.to_owned()),
                    description: None,
                },
            );
        }
        stub_task(name, &[], args)
    }

    /// A feature named like a flag the task forwards keeps its shorthand off
    /// that task, so `aspect build --profile=p` still reaches the wrapped tool
    /// (bucket, not feature), while a task forwarding nothing still takes it.
    #[test]
    fn feature_shorthand_yields_to_forwarded_flags() {
        let build = wrapping_task("build", &["--profile"], &["--stamp"], &[]);
        let greet = stub_task("greet", &[], SmallMap::new());
        let profile = stub_feature("Profile");
        let stamp = stub_feature("Stamp");
        let cmd = Cmd {
            tasks: vec![&build as &dyn TaskLike, &greet],
            features: vec![&profile as &dyn FeatureLike, &stamp],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let argv = [
            "aspect",
            "build",
            "--profile=/tmp/p.json",
            "--stamp",
            "//...",
        ];
        assert_eq!(
            route_with(&cmd, &argv),
            [
                "aspect",
                "build",
                "--post=--profile=/tmp/p.json",
                "--post=--stamp",
                "//...",
            ]
        );
        let matches = root
            .clone()
            .try_get_matches_from(["aspect", "greet", "--profile", "--stamp=false"])
            .expect("the shorthands parse where nothing else takes them");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        Heap::temp(|heap| {
            let enabled = |f: &StubFeature| {
                dispatch
                    .feature_args(f, heap)
                    .get("enabled")
                    .and_then(|v| v.unpack_bool())
            };
            assert_eq!(enabled(&profile), Some(true));
            assert_eq!(enabled(&stamp), Some(false));
        });

        let reserved = shorthand_reserved(&cmd.tasks, &cmd.features);
        let block = feature_block(&profile, &reserved).unwrap();
        assert_eq!(
            shorthand_coverage(&block, &cmd.tasks),
            (Some("profile".to_owned()), vec!["aspect build".to_owned()])
        );
        assert_eq!(
            shorthand_coverage(&block, &[&build as &dyn TaskLike]),
            (None, vec![]),
            "taken on every task, it is not offered at all"
        );
        let help = strip_ansi(
            &render_feature_detail(
                "1.2.3",
                &profile,
                &block,
                &shorthand_coverage(&block, &cmd.tasks),
                Path::new("/repo"),
                &[],
                &Glyphs::UNICODE,
            )
            .render_help()
            .ansi()
            .to_string(),
        );
        assert!(
            help.contains("--profile is left to `aspect build`"),
            "{help}"
        );
    }

    /// The commands a shorthand is left to come out in one order whatever the
    /// task order: `aspect build` and `aspect test` first, then sorted.
    #[test]
    fn feature_shorthand_unavailable_on_is_ordered() {
        let tasks: Vec<StubTask> = ["zeta", "test", "alpha", "build"]
            .map(|name| wrapping_task(name, &["--profile"], &[], &[]))
            .into();
        let greet = stub_task("greet", &[], SmallMap::new());
        let profile = stub_feature("Profile");
        let block = feature_block(&profile, &HashSet::new()).unwrap();
        let want = ["aspect build", "aspect test", "aspect alpha", "aspect zeta"]
            .map(str::to_owned)
            .to_vec();
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [2, 0, 3, 1]] {
            let mut listed: Vec<&dyn TaskLike> = order.iter().map(|&i| &tasks[i] as _).collect();
            listed.push(&greet);
            assert_eq!(
                shorthand_coverage(&block, &listed),
                (Some("profile".to_owned()), want.clone()),
                "{order:?}"
            );
        }
    }

    /// The forwarded lists are read as config.axl leaves them.
    #[test]
    fn feature_shorthand_follows_config_forwarded_flags() {
        let build = wrapping_task("build", &[], &[], &[]);
        let wanted: HashSet<&str> = ["profile", "tips"].into();
        let overrides = HashMap::from([("vals".to_owned(), vec!["--profile".to_owned()])]);
        assert_eq!(
            shorthand_taken_on(&build, &overrides, &wanted),
            HashSet::from(["profile".to_owned()])
        );
        assert!(shorthand_taken_on(&build, &HashMap::new(), &wanted).is_empty());
    }

    /// A startup option any task forwards is reserved on every task: the
    /// router leaves a flag typed before the task name alone whenever any
    /// command declares it, so `aspect --quiet build` must not see one.
    #[test]
    fn feature_shorthand_skips_forwarded_startup_flags() {
        let build = wrapping_task("build", &[], &[], &["--quiet"]);
        let greet = stub_task("greet", &[], SmallMap::new());
        let quiet = stub_feature("Quiet");
        let cmd = Cmd {
            tasks: vec![&build as &dyn TaskLike, &greet],
            features: vec![&quiet as &dyn FeatureLike],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let reserved = shorthand_reserved(&cmd.tasks, &cmd.features);
        assert_eq!(feature_block(&quiet, &reserved).unwrap().shorthand, None);
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        assert_eq!(
            route_with(&cmd, &["aspect", "--quiet", "build", "//..."]),
            ["aspect", "build", "--pre=--quiet", "//..."]
        );
    }

    /// `args.string(bare = …)` makes a valueless `--flag` legal — what lets `--remote`
    /// stand alone. The `default` must stay reachable so "absent" and "passed bare"
    /// remain distinguishable, and `require_equals` must keep the following argv token
    /// from being eaten as the value (`--remote //foo` is a bare flag plus a target,
    /// not `--remote=//foo`).
    #[test]
    fn string_arg_with_bare_accepts_valueless_flag() {
        let arg = Arg::String {
            required: false,
            default: String::new(),
            short: None,
            long: None,
            values: None,
            description: None,
            bare: Some("default".to_owned()),
            config_only: false,
            secret: false,
        };
        let cmd = || {
            Command::new("t")
                .no_binary_name(true)
                .arg(arg_to_clap(Scope::Task, "remote", &arg))
                .arg(ClapArg::new("targets").num_args(0..))
        };
        let get = |m: &ArgMatches| m.get_one::<String>("remote").cloned().unwrap_or_default();

        // Absent → the default; bare → the `bare` value; explicit → that value.
        assert_eq!(
            get(&cmd().try_get_matches_from([] as [&str; 0]).unwrap()),
            ""
        );
        assert_eq!(
            get(&cmd().try_get_matches_from(["--remote"]).unwrap()),
            "default"
        );
        assert_eq!(
            get(&cmd()
                .try_get_matches_from(["--remote=exec,no-bes"])
                .unwrap()),
            "exec,no-bes"
        );

        // A following positional is not swallowed as the flag's value.
        let m = cmd().try_get_matches_from(["--remote", "//foo"]).unwrap();
        assert_eq!(get(&m), "default");
        assert_eq!(
            m.get_many::<String>("targets")
                .unwrap()
                .cloned()
                .collect::<Vec<_>>(),
            vec!["//foo".to_string()]
        );

        // Space-separated values are rejected rather than silently misparsed.
        assert!(
            Command::new("t")
                .no_binary_name(true)
                .arg(arg_to_clap(Scope::Task, "remote", &arg))
                .try_get_matches_from(["--remote", "exec"])
                .is_err()
        );
    }

    // ── Unrecognized-flag routing ─────────────────────────────────────────

    fn arg_positional() -> Arg {
        Arg::Positional {
            minimum: 1,
            maximum: 512,
            default: Some(vec!["...".to_owned()]),
            description: None,
        }
    }

    fn arg_passthrough(position: PassthroughPosition) -> Arg {
        Arg::Passthrough {
            position,
            value_flags_from: None,
            known_flags_from: None,
            description: None,
        }
    }

    fn arg_string_list(default: &[&str], config_only: bool) -> Arg {
        Arg::StringList {
            required: false,
            default: default.iter().map(|s| s.to_string()).collect(),
            short: None,
            long: None,
            description: None,
            config_only,
        }
    }

    /// One `config_only` arg per flag kind that accepts the knob, with the
    /// `repr()` its declared default must resolve to.
    fn config_only_kinds() -> Vec<(&'static str, Arg, &'static str)> {
        vec![
            (
                "text",
                Arg::String {
                    required: false,
                    default: "hi".to_owned(),
                    short: None,
                    long: None,
                    values: None,
                    description: None,
                    bare: None,
                    config_only: true,
                    secret: false,
                },
                "\"hi\"",
            ),
            (
                "flag",
                Arg::Boolean {
                    required: false,
                    default: true,
                    short: None,
                    long: None,
                    description: None,
                    config_only: true,
                },
                "True",
            ),
            (
                "count",
                Arg::Int {
                    required: false,
                    default: -3,
                    short: None,
                    long: None,
                    description: None,
                    config_only: true,
                },
                "-3",
            ),
            (
                "size",
                Arg::UInt {
                    required: false,
                    default: 7,
                    short: None,
                    long: None,
                    description: None,
                    config_only: true,
                },
                "7",
            ),
            (
                "names",
                arg_string_list(&["a", "b"], true),
                "[\"a\", \"b\"]",
            ),
            (
                "flags",
                Arg::BooleanList {
                    required: false,
                    default: vec![true, false],
                    short: None,
                    long: None,
                    description: None,
                    config_only: true,
                },
                "[True, False]",
            ),
            (
                "counts",
                Arg::IntList {
                    required: false,
                    default: vec![-1, 2],
                    short: None,
                    long: None,
                    description: None,
                    config_only: true,
                },
                "[-1, 2]",
            ),
            (
                "sizes",
                Arg::UIntList {
                    required: false,
                    default: vec![1, 2],
                    short: None,
                    long: None,
                    description: None,
                    config_only: true,
                },
                "[1, 2]",
            ),
        ]
    }

    /// Both buckets reading arities from the same config-only sibling arg, for
    /// the pre-command paths the Bazel tasks do not exercise (startup options
    /// have no space-form value flags, but the schema allows one).
    fn both_buckets_value_flag_task(value_flags: &[&str]) -> StubTask {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("targets".to_owned(), arg_positional());
        args.insert("vals".to_owned(), arg_string_list(value_flags, true));
        for (name, position) in [
            ("post", PassthroughPosition::PostCommand),
            ("pre", PassthroughPosition::PreCommand),
        ] {
            args.insert(
                name.to_owned(),
                Arg::Passthrough {
                    position,
                    value_flags_from: Some("vals".to_owned()),
                    known_flags_from: None,
                    description: None,
                },
            );
        }
        stub_task("build", &[], args)
    }

    /// `routing_task` plus a post-command bucket that reads flag arities from a
    /// config-only sibling arg — the shape `bazel_flags.args()` produces.
    fn value_flag_task(value_flags: &[&str]) -> StubTask {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("targets".to_owned(), arg_positional());
        args.insert(
            "bazel_value_flags".to_owned(),
            arg_string_list(value_flags, true),
        );
        args.insert(
            "bazel_passthrough_flags".to_owned(),
            Arg::Passthrough {
                position: PassthroughPosition::PostCommand,
                value_flags_from: Some("bazel_value_flags".to_owned()),
                known_flags_from: None,
                description: None,
            },
        );
        stub_task("build", &[], args)
    }

    /// A task shaped like the `build` builtin: target patterns, a declared flag
    /// that takes a value, and both passthrough buckets.
    fn routing_task(name: &str, group: &[&str]) -> StubTask {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("targets".to_owned(), arg_positional());
        args.insert("deployment".to_owned(), arg_string(""));
        args.insert(
            "bazel_passthrough_flags".to_owned(),
            arg_passthrough(PassthroughPosition::PostCommand),
        );
        args.insert(
            "bazel_passthrough_startup_flags".to_owned(),
            arg_passthrough(PassthroughPosition::PreCommand),
        );
        stub_task(name, group, args)
    }

    /// Mirrors `main`: build the Clap surface, finalize it so the generated args
    /// (`--help`) are present, then route.
    fn route_with(cmd: &Cmd<'_, '_>, argv: &[&str]) -> Vec<String> {
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        cmd.route_unrecognized_flags(&root, argv.iter().map(OsString::from).collect())
            .iter()
            .map(|t| t.to_string_lossy().into_owned())
            .collect()
    }

    fn route(task: &StubTask, argv: &[&str]) -> Vec<String> {
        let cmd = Cmd {
            tasks: vec![task],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        route_with(&cmd, argv)
    }

    /// A flag in one of this CLI's namespaces that nothing declares, such as a
    /// removed feature option or a mistyped task option, is left for Clap to
    /// reject on either side of the task name, never forwarded to Bazel. A
    /// Starlark flag's label, or a namespace this CLI does not use, is still
    /// forwarded.
    #[test]
    fn leaves_an_undeclared_namespaced_flag_for_clap() {
        let task = routing_task("build", &[]);
        // A declared feature flag for Clap to suggest in place of a typo.
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("remote_exec".to_owned(), arg_string(""));
        let workflows = feature_with_args("Workflows", "", args);
        let cmd = Cmd {
            tasks: vec![&task],
            features: vec![&workflows],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        assert_eq!(
            route_with(
                &cmd,
                &[
                    "aspect",
                    "--workflows:startup=1",
                    "build",
                    "--workflows:bes-timeout=60s",
                    "--task:nmae=x",
                    "--//pkg:flag=1",
                    "--@repo//pkg:flag",
                    "--other:x",
                    "//..."
                ]
            ),
            [
                "aspect",
                "--workflows:startup=1",
                "build",
                "--workflows:bes-timeout=60s",
                "--task:nmae=x",
                "--bazel-passthrough-flags=--//pkg:flag=1",
                "--bazel-passthrough-flags=--@repo//pkg:flag",
                "--bazel-passthrough-flags=--other:x",
                "//..."
            ]
        );
        for argv in [
            &["aspect", "build", "--workflows:bes-timeout=60s", "//..."][..],
            &["aspect", "--workflows:bes-timeout=60s", "build", "//..."],
            &["aspect", "build", "--task:nmae=x", "//..."],
        ] {
            let mut root = cmd.build("0.0.0").expect("build ok");
            root.build();
            let err = root
                .try_get_matches_from(route_with(&cmd, argv))
                .expect_err("an undeclared namespaced flag is refused");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{argv:?}"
            );
        }

        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let err = root
            .try_get_matches_from(route_with(
                &cmd,
                &["aspect", "build", "--workflows:remote-exc=1", "//..."],
            ))
            .expect_err("a mistyped feature flag is refused");
        assert!(
            err.to_string().contains("'--workflows:remote-exec'"),
            "Clap suggests the declared flag: {err}"
        );

        // Before a grouped task, the namespaces are still known.
        let diff = routing_task("diff", &["cache"]);
        assert_eq!(
            route(
                &diff,
                &["aspect", "--task:nmae=x", "cache", "diff", "--keep_going"]
            ),
            [
                "aspect",
                "--task:nmae=x",
                "cache",
                "diff",
                "--bazel-passthrough-flags=--keep_going"
            ]
        );
    }

    /// A flag typed after the task name keeps its place in argv — it is a
    /// command option of the wrapped tool, and the tool's own flags are
    /// order-sensitive.
    #[test]
    fn routes_post_command_flags_in_place() {
        let task = routing_task("build", &[]);
        assert_eq!(
            route(
                &task,
                &["aspect", "build", "--remote_download_all", "//..."]
            ),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--remote_download_all",
                "//..."
            ]
        );
    }

    /// A flag typed before the task name lands in the pre-command bucket, but has
    /// to move: Clap only attributes a flag to the subcommand that declares it.
    #[test]
    fn routes_pre_command_flags_to_after_the_task_name() {
        let task = routing_task("build", &[]);
        assert_eq!(
            route(
                &task,
                &[
                    "aspect",
                    "--output_base=/tmp/o",
                    "--nohome_rc",
                    "build",
                    "//..."
                ]
            ),
            [
                "aspect",
                "build",
                "--bazel-passthrough-startup-flags=--output_base=/tmp/o",
                "--bazel-passthrough-startup-flags=--nohome_rc",
                "//..."
            ]
        );
    }

    /// The invariant that keeps flag handling from drifting: a flag is never
    /// routed where Clap would accept it.
    ///
    /// Driven off the built surface rather than a list of names, so a flag added
    /// later — a new `--task:*` global, a task arg, a feature arg, or one Clap
    /// generates like `--help` — is covered without anyone remembering this
    /// test. A flag intercepted before Clap must be declared to it (hidden is
    /// fine) to be covered here; see the routing section's contract.
    ///
    /// The two slots are judged against different sets, because Clap propagates
    /// only globals into a subcommand: after the task name a flag must be one
    /// the *task* accepts, while before it anything declared anywhere stays put
    /// so Clap can report the misplacement.
    #[test]
    fn no_flag_is_routed_where_clap_accepts_it() {
        let task = routing_task("build", &[]);
        let feature = stub_feature("tips");
        let cmd = Cmd {
            tasks: vec![&task],
            features: vec![&feature],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let selection = select_command(&root, &[Some("aspect"), Some("build")])
            .expect("selects the task command");

        let longs = |args: &[&ClapArg]| -> Vec<String> {
            args.iter()
                .filter_map(|arg| arg.get_long().map(|long| format!("--{long}")))
                .collect()
        };
        let at_leaf = longs(&selection.declared_at_leaf);
        let anywhere = longs(&selection.declared_anywhere);
        assert!(
            at_leaf.iter().any(|f| f == "--help")
                && at_leaf.iter().any(|f| f == "--task:name")
                && at_leaf.iter().any(|f| f == "--tips:enabled")
                && at_leaf.iter().any(|f| f == "--tips"),
            "expected the generated, global and feature flags at the leaf: {at_leaf:?}",
        );
        assert!(
            anywhere.iter().any(|f| f == "--version") && !at_leaf.contains(&"--version".to_owned()),
            "--version is declared at the root only, so the sets must differ",
        );

        for flag in &at_leaf {
            let with_value = format!("{flag}=x");
            for argv in [
                vec!["aspect", "build", flag.as_str()],
                vec!["aspect", "build", with_value.as_str()],
            ] {
                assert_eq!(route_with(&cmd, &argv), argv, "{flag:?} was rewritten");
            }
        }
        for flag in &anywhere {
            let argv = vec!["aspect", flag.as_str(), "build"];
            assert_eq!(route_with(&cmd, &argv), argv, "{flag:?} was rewritten");
        }
    }

    /// The mirror image: a flag only the *root* declares is not the task's, so
    /// after the task name it is forwarded rather than left for Clap to reject.
    #[test]
    fn routes_a_root_only_flag_typed_after_the_task_name() {
        let task = routing_task("build", &[]);
        assert_eq!(
            route(&task, &["aspect", "build", "--version"]),
            ["aspect", "build", "--bazel-passthrough-flags=--version"]
        );
        // `-vv` reads as a cluster of the root's `-v`, which the task no more
        // accepts than a single one — a wrapped tool's verbosity flag, not ours.
        assert_eq!(
            route(&task, &["aspect", "build", "-vv"]),
            ["aspect", "build", "--bazel-passthrough-flags=-vv"]
        );
    }

    /// Clap reads a run of shorts as a cluster, so a token counts as declared
    /// only when every character does. `-bn` is the task's two booleans; `-bx`
    /// is not a cluster it accepts and belongs to the wrapped tool.
    #[test]
    fn classifies_a_short_cluster_by_all_of_its_characters() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("targets".to_owned(), arg_positional());
        args.insert(
            "bare".to_owned(),
            Arg::Boolean {
                required: false,
                default: false,
                short: Some("b".to_owned()),
                long: None,
                description: None,
                config_only: false,
            },
        );
        args.insert(
            "nested".to_owned(),
            Arg::Boolean {
                required: false,
                default: false,
                short: Some("n".to_owned()),
                long: None,
                description: None,
                config_only: false,
            },
        );
        args.insert(
            "bazel_passthrough_flags".to_owned(),
            arg_passthrough(PassthroughPosition::PostCommand),
        );
        let task = stub_task("build", &[], args);

        let argv = ["aspect", "build", "-bn", "//..."];
        assert_eq!(route(&task, &argv), argv, "a declared cluster is Clap's");
        assert_eq!(
            route(&task, &["aspect", "build", "-bx", "//..."]),
            ["aspect", "build", "--bazel-passthrough-flags=-bx", "//..."],
            "one undeclared character makes the whole token unknown",
        );
    }

    /// A flag the task declares but typed on the wrong side of its name was
    /// A flag the task declares but typed on the wrong side of its name was
    /// never unrecognized, so it stays put and Clap reports the misplacement
    /// instead of the wrapped tool being handed an aspect flag.
    #[test]
    fn does_not_route_a_task_flag_typed_before_the_task_name() {
        let task = routing_task("build", &[]);
        let argv = ["aspect", "--deployment=prod", "build", "//..."];
        assert_eq!(route(&task, &argv), argv);
    }

    /// Declared flags, their values, globals, and `--help` are Clap's business.
    #[test]
    fn leaves_recognized_tokens_alone() {
        let task = routing_task("build", &[]);
        let argv = [
            "aspect",
            "build",
            "--deployment",
            "prod",
            "--task:name=x",
            "--help",
            "//...",
        ];
        assert_eq!(route(&task, &argv), argv);
    }

    /// The value of a declared flag is not a command name, even when it reads
    /// like one — so the walk to the leaf must skip over it.
    #[test]
    fn a_declared_flags_value_does_not_end_the_command_path() {
        let task = routing_task("build", &[]);
        assert_eq!(
            route(
                &task,
                &["aspect", "--task:name", "build", "build", "--keep_going"]
            ),
            [
                "aspect",
                "--task:name",
                "build",
                "build",
                "--bazel-passthrough-flags=--keep_going"
            ]
        );
    }

    /// Past `--` every token is a value — that is what makes hyphen-led target
    /// patterns (`-//experimental/...`) expressible.
    #[test]
    fn stops_routing_at_the_double_dash() {
        let task = routing_task("build", &[]);
        let argv = ["aspect", "build", "--", "//...", "-//experimental/..."];
        assert_eq!(route(&task, &argv), argv);
    }

    /// The command path can be several tokens, and "before the task name" means
    /// before *all* of them: a flag between group levels is still pre-command,
    /// and the group names themselves are never routed or eaten as a value.
    #[test]
    fn routes_flags_interleaved_with_a_group_path() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("targets".to_owned(), arg_positional());
        args.insert("vals".to_owned(), arg_string_list(&["--flag_v"], true));
        args.insert(
            "pre".to_owned(),
            Arg::Passthrough {
                position: PassthroughPosition::PreCommand,
                value_flags_from: Some("vals".to_owned()),
                known_flags_from: None,
                description: None,
            },
        );
        args.insert(
            "post".to_owned(),
            arg_passthrough(PassthroughPosition::PostCommand),
        );
        let task = stub_task("diff", &["cache"], args);

        assert_eq!(
            route(
                &task,
                &[
                    "aspect", "--flag_a", "cache", "--flag_b", "diff", "--flag_c", "//..."
                ]
            ),
            [
                "aspect",
                "cache",
                "diff",
                "--pre=--flag_a",
                "--pre=--flag_b",
                "--post=--flag_c",
                "//..."
            ],
        );

        // A value-taking startup flag pairs across the group boundary…
        assert_eq!(
            route(&task, &["aspect", "--flag_v", "/tmp/o", "cache", "diff"]),
            ["aspect", "cache", "diff", "--pre=--flag_v", "--pre=/tmp/o"],
        );
        // …but never takes a group name as its value.
        assert_eq!(
            route(&task, &["aspect", "--flag_v", "cache", "diff"]),
            ["aspect", "cache", "diff", "--pre=--flag_v"],
        );
    }

    #[test]
    fn routes_for_a_task_nested_in_a_group() {
        let task = routing_task("diff", &["cache"]);
        assert_eq!(
            route(&task, &["aspect", "cache", "diff", "--keep_going"]),
            [
                "aspect",
                "cache",
                "diff",
                "--bazel-passthrough-flags=--keep_going"
            ]
        );
    }

    /// A flag the bucket lists no arity for is forwarded whole and does not claim
    /// the token after it — so `-k //...` stays a flag plus a target pattern.
    #[test]
    fn routes_short_flags_without_claiming_the_next_token() {
        let task = routing_task("build", &[]);
        assert_eq!(
            route(&task, &["aspect", "build", "-k", "//..."]),
            ["aspect", "build", "--bazel-passthrough-flags=-k", "//..."]
        );
    }

    // ── Value-taking forwarded flags ──────────────────────────────────────

    /// A listed flag takes the token after it, in both spellings Bazel accepts.
    /// The value is forwarded verbatim as its own token — nothing is rewritten
    /// into `=` form, so the wrapped tool sees what was typed.
    #[test]
    fn routes_a_listed_flags_separate_value() {
        let task = value_flag_task(&["-c", "--jobs"]);
        assert_eq!(
            route(&task, &["aspect", "build", "-c", "opt", "//..."]),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=-c",
                "--bazel-passthrough-flags=opt",
                "//..."
            ]
        );
        assert_eq!(
            route(&task, &["aspect", "build", "--jobs", "8", "//..."]),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--jobs",
                "--bazel-passthrough-flags=8",
                "//..."
            ]
        );
    }

    /// An unlisted flag keeps the conservative behavior: a boolean followed by a
    /// target pattern must not swallow it.
    #[test]
    fn leaves_an_unlisted_flags_next_token_alone() {
        let task = value_flag_task(&["-c", "--jobs"]);
        assert_eq!(
            route(
                &task,
                &["aspect", "build", "--remote_download_all", "//..."]
            ),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--remote_download_all",
                "//..."
            ]
        );
    }

    /// Nothing to take: an attached value, a hyphen-led next token, and
    /// end-of-argv all leave the flag alone for the wrapped tool to judge.
    ///
    /// Two guards cover the attached-value case independently — the token is not
    /// equal to the listed flag, and `has_attached_value` sees the `=` — because
    /// eating the following target pattern is the expensive mistake.
    #[test]
    fn takes_no_value_when_there_is_none_to_take() {
        let task = value_flag_task(&["-c", "--jobs", "--remote_cache"]);
        assert_eq!(
            route(&task, &["aspect", "build", "--jobs=8", "//..."]),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--jobs=8",
                "//..."
            ]
        );
        // `--flag=` with an empty value: the spelling this repo's CI uses to
        // disable the remote cache, and the target must survive it.
        assert_eq!(
            route(&task, &["aspect", "build", "--remote_cache=", "//..."]),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--remote_cache=",
                "//..."
            ]
        );
        // A short flag with its value attached is one token too.
        assert_eq!(
            route(&task, &["aspect", "build", "-c=opt", "//..."]),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=-c=opt",
                "//..."
            ]
        );
        assert_eq!(
            route(&task, &["aspect", "build", "-c", "--keep_going"]),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=-c",
                "--bazel-passthrough-flags=--keep_going"
            ]
        );
        assert_eq!(
            route(&task, &["aspect", "build", "//...", "-c"]),
            ["aspect", "build", "//...", "--bazel-passthrough-flags=-c"]
        );
    }

    /// A pre-command flag and its value move together, keeping their order, so
    /// the pair still reads as a pair once Clap sees it after the task name.
    #[test]
    fn moves_a_pre_command_flag_and_its_value_together() {
        let task = both_buckets_value_flag_task(&["--startup_opt"]);
        assert_eq!(
            route(
                &task,
                &["aspect", "--startup_opt", "on", "--bare", "build", "//..."]
            ),
            [
                "aspect",
                "build",
                "--pre=--startup_opt",
                "--pre=on",
                "--pre=--bare",
                "//..."
            ]
        );
    }

    /// The command name is never a flag's value, or the walk to the task would
    /// swallow the task itself.
    #[test]
    fn does_not_take_a_command_name_as_a_value() {
        let task = both_buckets_value_flag_task(&["--startup_opt"]);
        assert_eq!(
            route(&task, &["aspect", "--startup_opt", "build", "//..."]),
            ["aspect", "build", "--pre=--startup_opt", "//..."],
            "`build` names the task, so it stays the command",
        );
    }

    /// A bare token that is not a command name ends the walk — unless it could
    /// be the value of an unrecognized flag, which is the only way a task after
    /// it is still reachable.
    #[test]
    fn a_stray_pre_command_token_still_ends_the_walk() {
        let task = routing_task("build", &[]);
        let argv = ["aspect", "nonsense", "build", "--keep_going"];
        assert_eq!(
            route(&task, &argv),
            argv,
            "no task is selected, so Clap reports the unknown command",
        );
    }

    /// A token that is not valid UTF-8 cannot be a flag, and must not stop the
    /// scan around it — target patterns and values are arbitrary OS strings.
    #[test]
    fn routes_around_a_non_utf8_token() {
        use std::os::unix::ffi::OsStringExt;

        let task = routing_task("build", &[]);
        let cmd = Cmd {
            tasks: vec![&task],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let argv = vec![
            OsString::from("aspect"),
            OsString::from("build"),
            OsString::from_vec(vec![0xff, 0xfe]),
            OsString::from("--keep_going"),
        ];
        let routed = cmd.route_unrecognized_flags(&root, argv.clone());
        assert_eq!(routed[..3], argv[..3], "the opaque token is untouched");
        assert_eq!(
            routed[3],
            OsString::from("--bazel-passthrough-flags=--keep_going"),
            "a flag after it still routes",
        );
    }

    /// The scan resumes *after* a taken value, so what follows is classified
    /// normally rather than being skipped or re-read as a value.
    #[test]
    fn scanning_resumes_after_a_taken_value() {
        let task = value_flag_task(&["-c", "--jobs"]);
        let mut args = task.args.clone();
        args.insert("deployment".to_owned(), arg_string(""));
        let task = StubTask { args, ..task };
        assert_eq!(
            route(
                &task,
                &[
                    "aspect",
                    "build",
                    "--jobs",
                    "8",
                    "--deployment=prod",
                    "--unknown",
                    "//..."
                ]
            ),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--jobs",
                "--bazel-passthrough-flags=8",
                "--deployment=prod",
                "--bazel-passthrough-flags=--unknown",
                "//..."
            ]
        );
    }

    /// The list is a config-only sibling arg, so a repo replacing it from
    /// config.axl is what routing must honor — not the shipped default.
    #[test]
    fn a_config_override_replaces_the_value_flag_list() {
        let task = value_flag_task(&["-c", "--jobs"]);
        let from_schema = bucket(&task, PassthroughPosition::PostCommand, &HashMap::new())
            .expect("post-command bucket");
        assert_eq!(from_schema.value_flags, ["-c", "--jobs"]);

        let overrides = HashMap::from([(
            "bazel_value_flags".to_owned(),
            vec!["--my_wrapper_flag".to_owned()],
        )]);
        let from_config = bucket(&task, PassthroughPosition::PostCommand, &overrides)
            .expect("post-command bucket");
        assert_eq!(from_config.value_flags, ["--my_wrapper_flag"]);
    }

    /// `config_only` keeps a flag off the CLI while still delivering its declared
    /// default to the task, for every kind that accepts the knob.
    ///
    /// Both halves matter: the flag must be unparseable, so nobody can type a
    /// value something already read past (routing consults `bazel_value_flags`
    /// before Clap parses at all), and the default must arrive in the same
    /// Starlark type its CLI-exposed twin would produce, since Clap is not there
    /// to build it.
    #[test]
    fn a_config_only_flag_is_unparseable_but_still_reaches_the_task() {
        for (name, arg, expected) in config_only_kinds() {
            let mut args: SmallMap<String, Arg> = SmallMap::new();
            args.insert(name.to_owned(), arg);
            let task = stub_task("build", &[], args);
            let cmd = Cmd {
                tasks: vec![&task],
                features: vec![],
                aspect_root: Path::new("/repo"),
                modules: &[],
                groups: vec![],
                layout: Layout::PIPED,
            };
            let root = cmd.build("0.0.0").expect("build ok");

            assert!(
                root.clone()
                    .try_get_matches_from(["aspect", "build", &format!("--{name}=x")])
                    .is_err(),
                "{name}: a config_only arg must not be settable on the command line",
            );

            let matches = root
                .try_get_matches_from(["aspect", "build"])
                .expect("parse ok");
            let dispatch = cmd.dispatch(matches).expect("dispatch ok");
            Heap::temp(|heap| {
                let merged = dispatch.task_args(&task, heap);
                let value = merged.get(name).expect("present");
                assert_eq!(value.to_repr(), expected, "{name}: wrong resolved default");
            });
        }
    }

    /// A bucket that names no sibling arg takes no values at all — the shape the
    /// pre-command (startup-option) bucket uses.
    #[test]
    fn a_bucket_without_a_value_flag_arg_takes_no_values() {
        let task = routing_task("build", &[]);
        let pre = bucket(&task, PassthroughPosition::PreCommand, &HashMap::new())
            .expect("pre-command bucket");
        assert!(pre.value_flags.is_empty());
    }

    /// Nothing to route to: the task declares no bucket, so the command line is
    /// handed to Clap as typed and still fails the way it always did.
    #[test]
    fn leaves_argv_alone_for_a_task_without_buckets() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("targets".to_owned(), arg_positional());
        let task = stub_task("build", &[], args);
        let argv = ["aspect", "build", "--remote_download_all"];
        assert_eq!(route(&task, &argv), argv);

        let cmd = Cmd {
            tasks: vec![&task],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        assert!(
            cmd.build("0.0.0")
                .unwrap()
                .try_get_matches_from(argv)
                .is_err()
        );
    }

    /// No task selected — an unknown flag before any command name could belong
    /// to any task, so it stays Clap's error to report.
    #[test]
    fn leaves_argv_alone_when_no_task_is_selected() {
        let task = routing_task("build", &[]);
        let argv = ["aspect", "--remote_download_all"];
        assert_eq!(route(&task, &argv), argv);
    }

    /// The whole point: routed flags arrive as ordinary `ctx.args` values, split
    /// by the slot they were typed in, and the target patterns are untouched.
    #[test]
    fn routed_flags_reach_the_task_args_split_by_position() {
        let task = routing_task("build", &[]);
        let cmd = Cmd {
            tasks: vec![&task],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let root = cmd.build("0.0.0").expect("build ok");
        let argv: Vec<OsString> = [
            "aspect",
            "--output_base=/tmp/o",
            "build",
            "--remote_download_all",
            "--jobs=8",
            "//foo/...",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let matches = root
            .clone()
            .try_get_matches_from(cmd.route_unrecognized_flags(&root, argv))
            .expect("routed argv parses");
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");

        Heap::temp(|heap| {
            let merged = dispatch.task_args(&task, heap);
            let list = |name: &str| {
                ListRef::from_value(merged.get(name).expect("present"))
                    .expect("list")
                    .iter()
                    .map(|v| v.unpack_str().expect("str").to_owned())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                list("bazel_passthrough_flags"),
                ["--remote_download_all", "--jobs=8"]
            );
            assert_eq!(
                list("bazel_passthrough_startup_flags"),
                ["--output_base=/tmp/o"]
            );
            assert_eq!(list("targets"), ["//foo/..."]);
        });
    }

    /// A routed flag typed between two positionals moves to just before them,
    /// since Clap reads a positional's values as one run. Routed flags before
    /// the first positional or after the last keep their place, and the bucket
    /// keeps the order they were typed in.
    #[test]
    fn lifts_a_flag_typed_between_positionals_out_of_the_run() {
        let task = routing_task("build", &[]);
        assert_eq!(
            route(
                &task,
                &["aspect", "build", "//app:a", "--keep_going", "//app:b"]
            ),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--keep_going",
                "//app:a",
                "//app:b"
            ]
        );

        let task = value_flag_task(&["-c", "--jobs"]);
        assert_eq!(
            route(
                &task,
                &[
                    "aspect", "build", "--stamp", "//a", "--jobs", "8", "//b", "-c", "opt", "//c",
                    "--x"
                ]
            ),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--stamp",
                "--bazel-passthrough-flags=--jobs",
                "--bazel-passthrough-flags=8",
                "--bazel-passthrough-flags=-c",
                "--bazel-passthrough-flags=opt",
                "//a",
                "//b",
                "//c",
                "--bazel-passthrough-flags=--x"
            ]
        );
    }

    /// The run of positionals continues past `--`, so a flag typed before it
    /// still moves out of the run (`//... --keep_going -- -//foo/...`).
    #[test]
    fn lifts_a_flag_typed_between_a_positional_and_dash_dash() {
        let task = routing_task("build", &[]);
        let argv = [
            "aspect",
            "build",
            "//...",
            "--keep_going",
            "--",
            "-//foo/...",
        ];
        assert_eq!(
            route(&task, &argv),
            [
                "aspect",
                "build",
                "--bazel-passthrough-flags=--keep_going",
                "//...",
                "--",
                "-//foo/..."
            ]
        );
        let (cmd, parsed) = parse_routed(&task, &argv);
        let matches = parsed.expect("the flag before `--` parses");
        assert_eq!(
            resolved_list(&cmd, &task, matches, "targets"),
            ["//...", "-//foo/..."]
        );
    }

    /// A declared flag whose value is optional takes the next token the way
    /// Clap does (`--flags false`), so that value is not a positional and a
    /// flag typed after it stays put.
    #[test]
    fn a_declared_optional_value_is_not_a_positional() {
        let mut args: SmallMap<String, Arg> = SmallMap::new();
        args.insert("targets".to_owned(), arg_positional());
        args.insert(
            "flags".to_owned(),
            Arg::BooleanList {
                required: false,
                default: vec![],
                short: None,
                long: None,
                description: None,
                config_only: false,
            },
        );
        args.insert(
            "bazel_passthrough_flags".to_owned(),
            arg_passthrough(PassthroughPosition::PostCommand),
        );
        let task = stub_task("build", &[], args);
        let argv = ["aspect", "build", "--flags", "false", "--x", "//a"];
        assert_eq!(
            route(&task, &argv),
            [
                "aspect",
                "build",
                "--flags",
                "false",
                "--bazel-passthrough-flags=--x",
                "//a"
            ]
        );
        let (cmd, parsed) = parse_routed(&task, &argv);
        let matches = parsed.expect("parses");
        let dispatch = cmd.dispatch(matches.clone()).expect("dispatch ok");
        Heap::temp(|heap| {
            let merged = dispatch.task_args(&task, heap);
            assert_eq!(merged.get("flags").expect("present").to_repr(), "[False]");
        });
        assert_eq!(resolved_list(&cmd, &task, matches, "targets"), ["//a"]);
    }

    /// Parse `argv` for `task` the way `main` does, routing first.
    fn parse_routed<'t>(
        task: &'t StubTask,
        argv: &[&str],
    ) -> (Cmd<'t, 't>, Result<ArgMatches, clap::Error>) {
        let cmd = Cmd {
            tasks: vec![task],
            features: vec![],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let routed = cmd.route_unrecognized_flags(&root, argv.iter().map(OsString::from).collect());
        let parsed = root.try_get_matches_from(routed);
        (cmd, parsed)
    }

    /// The string list `name` resolves to for the task `matches` selects.
    fn resolved_list(
        cmd: &Cmd<'_, '_>,
        task: &StubTask,
        matches: ArgMatches,
        name: &str,
    ) -> Vec<String> {
        let dispatch = cmd.dispatch(matches).expect("dispatch ok");
        Heap::temp(|heap| {
            let merged = dispatch.task_args(task, heap);
            ListRef::from_value(merged.get(name).expect("present"))
                .expect("list")
                .iter()
                .map(|v| v.unpack_str().expect("str").to_owned())
                .collect()
        })
    }

    /// Bazel accepts its flags between target patterns, and so does a
    /// Bazel-wrapping task: the targets and the forwarded flags both arrive
    /// whole, including a value flag's separate value.
    #[test]
    fn a_bazel_task_parses_flags_between_its_targets() {
        let task = value_flag_task(&["-c", "--jobs"]);
        let (cmd, parsed) = parse_routed(
            &task,
            &[
                "aspect",
                "build",
                "//app:a",
                "--keep_going",
                "//app:b",
                "--jobs",
                "8",
                "//app:c",
            ],
        );
        let matches = parsed.expect("interleaved flags parse");
        assert_eq!(
            resolved_list(&cmd, &task, matches.clone(), "targets"),
            ["//app:a", "//app:b", "//app:c"]
        );
        assert_eq!(
            resolved_list(&cmd, &task, matches, "bazel_passthrough_flags"),
            ["--keep_going", "--jobs", "8"]
        );
    }

    /// A task of the user's own with a positional and a passthrough bucket
    /// parses a forwarded flag between its positionals the same way, and its
    /// `maximum` still counts every positional value.
    #[test]
    fn a_user_task_parses_flags_between_its_positionals() {
        let task_with_maximum = |maximum| {
            let mut args: SmallMap<String, Arg> = SmallMap::new();
            args.insert(
                "items".to_owned(),
                Arg::Positional {
                    minimum: 1,
                    maximum,
                    default: None,
                    description: None,
                },
            );
            args.insert(
                "rest".to_owned(),
                arg_passthrough(PassthroughPosition::PostCommand),
            );
            stub_task("t1", &[], args)
        };

        let task = task_with_maximum(8);
        let (cmd, parsed) = parse_routed(&task, &["aspect", "t1", "a", "--zz", "b", "--yy"]);
        let matches = parsed.expect("interleaved flags parse");
        assert_eq!(
            resolved_list(&cmd, &task, matches.clone(), "items"),
            ["a", "b"]
        );
        assert_eq!(
            resolved_list(&cmd, &task, matches, "rest"),
            ["--zz", "--yy"]
        );

        let task = task_with_maximum(2);
        let (_, parsed) = parse_routed(&task, &["aspect", "t1", "a", "--zz", "b", "c"]);
        let err = parsed.expect_err("three values exceed a maximum of two");
        assert_eq!(err.kind(), clap::error::ErrorKind::TooManyValues, "{err}");
    }

    /// A flag the task declares, typed between positionals, moves out of the
    /// run with its value just as a routed one does, in the order typed.
    #[test]
    fn a_bazel_task_parses_declared_flags_between_its_targets() {
        let mut task = routing_task("build", &[]);
        task.args.insert(
            "watch".to_owned(),
            Arg::Boolean {
                required: false,
                default: false,
                short: None,
                long: None,
                description: None,
                config_only: false,
            },
        );
        let argv = [
            "aspect",
            "build",
            "//a",
            "--watch",
            "//b",
            "--deployment",
            "prod",
            "--keep_going",
            "//c",
        ];
        assert_eq!(
            route(&task, &argv),
            [
                "aspect",
                "build",
                "--watch",
                "--deployment",
                "prod",
                "--bazel-passthrough-flags=--keep_going",
                "//a",
                "//b",
                "//c"
            ]
        );
        let (cmd, parsed) = parse_routed(&task, &argv);
        let matches = parsed.expect("declared flags between targets parse");
        let dispatch = cmd.dispatch(matches.clone()).expect("dispatch ok");
        Heap::temp(|heap| {
            let merged = dispatch.task_args(&task, heap);
            assert_eq!(merged.get("watch").expect("present").to_repr(), "True");
            assert_eq!(
                merged.get("deployment").expect("present").to_repr(),
                "\"prod\""
            );
        });
        assert_eq!(
            resolved_list(&cmd, &task, matches, "targets"),
            ["//a", "//b", "//c"]
        );
    }

    /// A task of the user's own with no passthrough bucket parses its declared
    /// flags between its positionals too, including a `boolean_list` with a
    /// separate value, and its `maximum` still counts every positional.
    #[test]
    fn a_user_task_parses_declared_flags_between_its_positionals() {
        let task_with_maximum = |maximum| {
            let mut args: SmallMap<String, Arg> = SmallMap::new();
            args.insert(
                "items".to_owned(),
                Arg::Positional {
                    minimum: 1,
                    maximum,
                    default: None,
                    description: None,
                },
            );
            args.insert("mode".to_owned(), arg_string(""));
            args.insert(
                "flags".to_owned(),
                Arg::BooleanList {
                    required: false,
                    default: vec![],
                    short: None,
                    long: None,
                    description: None,
                    config_only: false,
                },
            );
            stub_task("t1", &[], args)
        };

        let task = task_with_maximum(8);
        let argv = [
            "aspect", "t1", "a", "--mode", "fast", "b", "--flags", "false", "c",
        ];
        let (cmd, parsed) = parse_routed(&task, &argv);
        let matches = parsed.expect("declared flags between positionals parse");
        let dispatch = cmd.dispatch(matches.clone()).expect("dispatch ok");
        Heap::temp(|heap| {
            let merged = dispatch.task_args(&task, heap);
            assert_eq!(merged.get("mode").expect("present").to_repr(), "\"fast\"");
            assert_eq!(merged.get("flags").expect("present").to_repr(), "[False]");
        });
        assert_eq!(
            resolved_list(&cmd, &task, matches, "items"),
            ["a", "b", "c"]
        );

        let task = task_with_maximum(2);
        let (_, parsed) = parse_routed(&task, &["aspect", "t1", "a", "--mode=x", "b", "c"]);
        let err = parsed.expect_err("three values exceed a maximum of two");
        assert_eq!(err.kind(), clap::error::ErrorKind::TooManyValues, "{err}");
    }

    /// A token in one of this CLI's namespaces typed as a forwarded value
    /// flag's separate value is refused, with a tip to attach it rather than
    /// Clap's nearest declared flag. Other refusals keep Clap's own tip.
    #[test]
    fn a_refused_namespaced_value_gets_a_tip_to_attach_it() {
        let task = value_flag_task(&["--test_arg"]);
        let mut feature_args: SmallMap<String, Arg> = SmallMap::new();
        feature_args.insert("remote_exec".to_owned(), arg_string(""));
        let workflows = feature_with_args("Workflows", "", feature_args);
        let cmd = Cmd {
            tasks: vec![&task],
            features: vec![&workflows],
            aspect_root: Path::new("/repo"),
            modules: &[],
            groups: vec![],
            layout: Layout::PIPED,
        };
        let mut root = cmd.build("0.0.0").expect("build ok");
        root.build();
        let refused = |argv: &[&str]| {
            let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
            let err = root
                .clone()
                .try_get_matches_from(cmd.route_unrecognized_flags(&root, argv.clone()))
                .expect_err("the namespaced token is refused");
            cmd.reword_namespaced_value(&root, &argv, err).to_string()
        };

        for (argv, write) in [
            (
                &["aspect", "build", "--test_arg", "--workflows:x", "//..."][..],
                "--test_arg=--workflows:x",
            ),
            (
                &["aspect", "build", "//...", "--test_arg", "--workflows:x=1"],
                "--test_arg=--workflows:x=1",
            ),
        ] {
            let msg = refused(argv);
            assert!(msg.contains(&format!("write '{write}'")), "{argv:?}: {msg}");
            assert!(!msg.contains("a similar argument"), "{argv:?}: {msg}");
        }

        let msg = refused(&[
            "aspect",
            "build",
            "--keep_going",
            "--workflows:remote-exc=1",
        ]);
        assert!(
            msg.contains("a similar argument exists: '--workflows:remote-exec'"),
            "{msg}"
        );

        // Clap refuses the first `--workflows:typo`, which stands on its own.
        let msg = refused(&[
            "aspect",
            "build",
            "--workflows:typo",
            "//...",
            "--test_arg",
            "--workflows:typo",
        ]);
        assert!(!msg.contains("write '"), "{msg}");
    }

    /// Without `bare`, a string flag still requires its value — the pre-existing
    /// behavior every other `args.string` flag depends on.
    #[test]
    fn string_arg_without_bare_still_requires_a_value() {
        let arg = arg_string("");
        assert!(
            Command::new("t")
                .no_binary_name(true)
                .arg(arg_to_clap(Scope::Task, "mode", &arg))
                .try_get_matches_from(["--mode"])
                .is_err()
        );
    }
}
