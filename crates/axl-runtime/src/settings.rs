//! The settings `aspect settings` manages: what each key accepts, checked by
//! the rules its reader applies; where a key is set for this run, each
//! source in precedence order ([`sources`]); and the writes, under
//! `"settings"` in the user's `~/.aspect/config.json`, or with `--repo` the
//! repository's `.aspect/config.json` ([`write`]).
//!
//! Keys are grouped by what they set: `console.*` (the Console's terminal,
//! with `--tui` and `--console:` flags), `theme.*` (one theme object, or its
//! name alone), `themes` and `tips.silence`. `theme` is `theme.name` for
//! `set` and `get`, and the whole theme for `unset`. Every key may be
//! written to either file: the repository's sets it for the team, and the
//! user's wins over it. The repository's file comes with a clone, so it
//! takes less of `console.editor`: no URL template ([`Repo`]).
//! `deployments` is not a setting: `aspect auth` owns it. A value is checked
//! before anything is written, and an unknown key or a bad value names the
//! valid ones, with a "did you mean" for a near miss ([`crate::suggest`]) or
//! for a name an earlier build used (`editor` is `console.editor`).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// What a key holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// One value, given to `set`.
    Value,
    /// A list, edited with `add` and `remove`.
    List,
    /// An object, edited in the file.
    Object,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Value => "value",
            Kind::List => "list",
            Kind::Object => "object",
        }
    }
}

/// What a repository's `.aspect/config.json`, which `--repo` writes, takes
/// of a setting. A cloned repository's file is untrusted, so a setting that
/// could do harm from there takes less.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repo {
    /// What the user's file takes.
    SameAsUser,
    /// Less (`console.editor`: no URL template, so a clone cannot point
    /// file links at any URL scheme); `{editors}` stands for the editors'
    /// names.
    NarrowerThanUser(&'static str),
}

/// A setting.
#[derive(Debug)]
pub(crate) struct Key {
    pub name: &'static str,
    pub kind: Kind,
    pub repo: Repo,
    /// What it takes, for help, `show` and errors; `{editors}` stands for
    /// the editors' names and `{families}` for the built-in theme families',
    /// which the `accepts()` method fills in.
    accepts: &'static str,
    /// What it is when nothing sets it, `None` for a list or object.
    pub default: Option<&'static str>,
}

impl Key {
    /// What the key takes, in words.
    pub(crate) fn accepts(&self) -> String {
        with_names(self.accepts)
    }

    /// What the key takes in a repository's file.
    pub(crate) fn repo_accepts(&self) -> String {
        match self.repo {
            Repo::SameAsUser => self.accepts(),
            Repo::NarrowerThanUser(text) => with_names(text),
        }
    }

    /// The theme object's field the key is (`appearance` for
    /// `theme.appearance`), `None` for a key outside the theme.
    pub(crate) fn theme_field(&self) -> Option<&'static str> {
        self.name.strip_prefix("theme.")
    }
}

/// `text` with `{editors}` filled in with the editors' names, and
/// `{families}` with the built-in theme families' ([`aspect_theme::FAMILIES`]).
fn with_names(text: &str) -> String {
    let editors: Vec<&str> = bazel::console::links::LinkFormat::ALIASES
        .iter()
        .map(|(name, _, _)| *name)
        .collect();
    text.replace("{editors}", &editors.join(", "))
        .replace("{families}", &aspect_theme::FAMILIES.join(", "))
}

/// Every setting, in the order `aspect settings show` lists them. A new
/// setting is an entry here, its value's rules in [`check`] (and
/// [`choices`] for a closed set), and its sources in [`sources`].
pub(crate) const KEYS: &[Key] = &[
    Key {
        name: "console.tui",
        kind: Kind::Value,
        repo: Repo::SameAsUser,
        accepts: "off or auto",
        default: Some("off"),
    },
    Key {
        name: "console.editor",
        kind: Kind::Value,
        repo: Repo::NarrowerThanUser("auto, none or an editor's name ({editors})"),
        accepts: "auto, none, an editor's name ({editors}) or, in your own file, a URL \
                  template over {path}, {line}, {column} and {host}, never a file:// one",
        default: Some("auto"),
    },
    Key {
        name: "console.write_link_urls",
        kind: Kind::Value,
        repo: Repo::SameAsUser,
        accepts: "auto (each link's URL is written beside it in Terminal.app) or never",
        default: Some("auto"),
    },
    Key {
        name: "theme.name",
        kind: Kind::Value,
        repo: Repo::SameAsUser,
        accepts: "a theme or family name: {families}, a built-in theme such as aspect-light, \
                  or one defined in themes, ~/.aspect/themes/<name>.json or a config.axl",
        default: Some("aspect"),
    },
    Key {
        name: "theme.appearance",
        kind: Kind::Value,
        repo: Repo::SameAsUser,
        accepts: "auto, light or dark",
        default: Some("auto"),
    },
    Key {
        name: "theme.bazel_colors",
        kind: Kind::Value,
        repo: Repo::SameAsUser,
        accepts: "theme (Bazel's colors take the theme's bazel.* roles) or bazel (Bazel's own \
                  colors, untouched)",
        default: Some("theme"),
    },
    Key {
        name: "theme.show_icons",
        kind: Kind::Value,
        repo: Repo::SameAsUser,
        accepts: "true or false: whether the console shows the theme's icons under every layout \
                  but agent, overriding the theme's own (a run a coding agent starts shows none)",
        // Unset, the selected theme's own decides ([`sources`]); `false` is
        // the default family's own, which decides when the selected theme
        // cannot be had.
        default: Some("false"),
    },
    Key {
        name: "theme.show_logo",
        kind: Kind::Value,
        repo: Repo::SameAsUser,
        accepts: "true or false: whether the console's banner is the theme's logo card rather \
                  than its one line, overriding the theme's own (a run a coding agent starts \
                  keeps the line)",
        // As `theme.show_icons`'.
        default: Some("false"),
    },
    Key {
        name: "theme.color_depth",
        kind: Kind::Value,
        repo: Repo::SameAsUser,
        accepts: "auto, 24, 256, 16 or 0",
        default: Some("auto"),
    },
    Key {
        name: "theme.roles",
        kind: Kind::Object,
        repo: Repo::SameAsUser,
        accepts: "an object of role overrides, written in the config.json itself",
        default: None,
    },
    Key {
        name: "themes",
        kind: Kind::Object,
        repo: Repo::SameAsUser,
        accepts: "an object of themes by name, written in the config.json itself",
        default: None,
    },
    Key {
        name: crate::user_config::SILENCE,
        kind: Kind::List,
        repo: Repo::SameAsUser,
        accepts: "the id a tip prints as TIP[<id>]",
        default: None,
    },
];

/// The values of each key that names its values, for a "did you mean".
fn choices(key: &str) -> Vec<&'static str> {
    match key {
        "console.editor" => crate::out::link_format_names().collect(),
        "console.tui" => vec!["off", "auto"],
        "console.write_link_urls" => crate::out::WriteLinkUrls::VALUES.to_vec(),
        "theme.appearance" => vec!["auto", "light", "dark"],
        "theme.bazel_colors" => vec!["theme", "bazel"],
        "theme.show_icons" | "theme.show_logo" => vec!["true", "false"],
        "theme.color_depth" => vec!["auto", "24", "256", "16", "0"],
        _ => Vec::new(),
    }
}

/// The setting `name`, else why not: no such setting (naming the setting
/// an earlier build's name is now, the closest, a hyphen read as an
/// underscore, and every one), or `deployments`. `theme` is `theme.name`.
/// `theme.icons` and `theme.marks`, and any name under them, are a theme's
/// own, and are refused saying how to write one ([`theme_only_message`]).
pub(crate) fn key(name: &str) -> Result<&'static Key, String> {
    if name == "deployments" {
        return Err(
            "deployments is not a setting: `aspect auth configure` and `aspect auth login` manage it"
                .into(),
        );
    }
    if let Some(part) = ["icons", "marks"].into_iter().find(|part| {
        name.strip_prefix("theme.")
            .is_some_and(|rest| rest == *part || rest.starts_with(&format!("{part}.")))
    }) {
        return Err(theme_only_message(part));
    }
    let wanted = if name == "theme" { "theme.name" } else { name };
    KEYS.iter().find(|k| k.name == wanted).ok_or_else(|| {
        let names: Vec<&str> = KEYS.iter().map(|k| k.name).collect();
        unknown(name, &names)
    })
}

/// Why `theme.icons` or `theme.marks` (`part`) is no setting, and the one
/// way to have them that always works: a theme of the user's own in
/// `"settings"."themes"`, selected. It names no family: whether a name is a
/// family, a single theme or one of the user's own depends on files this
/// message is said without ([`crate::links::THEME_ICONS`] has the worked
/// examples).
pub(crate) fn theme_only_message(part: &str) -> String {
    format!(
        "{} is part of a theme, not a setting: put \"{part}\" in a theme of your own under \
         \"settings\".\"themes\" in ~/.aspect/config.json (one that extends a theme such as \
         \"aspect-dark\"), and select it; see {}",
        crate::config_json::spelled(&format!("theme.{part}")),
        crate::links::THEME_ICONS
    )
}

/// The setting `name`, no setting of `names`, most likely means: the key it
/// spells with `-` read as `_`, else `crate::config_json::suggestion`'s.
fn likeliest(name: &str, names: &[&'static str]) -> Option<&'static str> {
    let snake = name.replace('-', "_");
    names
        .iter()
        .copied()
        .find(|n| *n == snake)
        .or_else(|| crate::config_json::suggestion(&snake, names))
}

/// Why `name` is no setting of `names`: the one it most likely means, then
/// every one. Keys are snake_case, one spelling only, and a hyphen for an
/// underscore is the likeliest slip, so the key it spells with `-` read as
/// `_` is named however many edits away it is; else the "did you mean" is
/// the one a `config.json` key gets (`crate::config_json::suggestion`).
fn unknown(name: &str, names: &[&'static str]) -> String {
    let every = names.join(", ");
    let near = match likeliest(name, names) {
        Some(n) => format!("; did you mean {n:?}? The settings are {every}"),
        None => format!("; the settings are {every}"),
    };
    format!("unknown setting {name:?}{near}")
}

/// `text`, typed for `key`, as the JSON its reader takes, else why not:
/// a list or object key (which `set` does not take), or a value its reader
/// refuses ([`check`]).
pub(crate) fn parse(
    key: &Key,
    text: &str,
    repo: bool,
    library: &aspect_theme::Library,
) -> Result<Value, String> {
    match key.kind {
        Kind::List => {
            return Err(format!(
                "{0} is a list: add to it with `aspect settings add {0} <value>`, take from it \
                 with `aspect settings remove {0} <value>`",
                key.name
            ));
        }
        Kind::Object => {
            let file = if repo {
                "the repository's .aspect/config.json"
            } else {
                "~/.aspect/config.json"
            };
            return Err(format!(
                "{} is an object, which set does not write: edit {} in {file}",
                key.name,
                crate::config_json::spelled(key.name)
            ));
        }
        Kind::Value => {}
    }
    let value = match (key.name, text.parse::<u64>()) {
        ("theme.color_depth", Ok(n)) => json!(n),
        ("theme.show_icons" | "theme.show_logo", _) => text
            .parse::<bool>()
            .map_or_else(|_| json!(text), |b| json!(b)),
        _ => json!(text),
    };
    check(key, &value, repo, library).map_err(|why| {
        let near = crate::suggest::did_you_mean(text, choices(key.name));
        format!("{}: {why}{near}", key.name)
    })?;
    Ok(value)
}

/// Whether `value` is one `key`'s reader takes, with `repo` for a
/// repository's file; else the reader's reason.
fn check(
    key: &Key,
    value: &Value,
    repo: bool,
    library: &aspect_theme::Library,
) -> Result<(), String> {
    match key.name {
        "console.editor" => match value.as_str() {
            Some(text) => crate::out::parse_link_format(text, repo).map(|_| ()),
            None => Err(format!("{} is not a string", aspect_theme::quoted(value))),
        },
        "console.write_link_urls" => match value.as_str() {
            Some(text) => crate::out::WriteLinkUrls::parse(text).map(|_| ()),
            None => Err(format!("{} is not a string", aspect_theme::quoted(value))),
        },
        "console.tui" => crate::config_json::parse_tui(value)
            .map(|_| ())
            .map_err(|_| format!("{} is neither off nor auto", aspect_theme::quoted(value))),
        "theme.name" => match value {
            Value::String(name) => theme_exists(name, library).map_err(|e| {
                if e.ends_with('?') {
                    e
                } else {
                    format!("{e}; it takes {}", key.accepts())
                }
            }),
            Value::Object(theme) if crate::config_json::is_inline_theme(theme) => Ok(()),
            _ => Err(format!(
                "{} is not a theme or family name",
                aspect_theme::quoted(value)
            )),
        },
        "theme.appearance" => aspect_theme::Appearance::parse_setting(value).map(|_| ()),
        "theme.bazel_colors" => aspect_theme::BazelColors::parse(value).map(|_| ()),
        "theme.color_depth" => aspect_theme::parse_depth(value).map(|_| ()),
        "theme.show_icons" | "theme.show_logo" => match value {
            Value::Bool(_) => Ok(()),
            _ => Err(format!(
                "{} is not true or false",
                aspect_theme::quoted(value)
            )),
        },
        "theme.roles" | "themes" => match value {
            Value::Object(_) => Ok(()),
            _ => Err(format!("{} is not an object", aspect_theme::quoted(value))),
        },
        crate::user_config::SILENCE => match value {
            Value::Array(_) => Ok(()),
            _ => Err(format!("{} is not a list", aspect_theme::quoted(value))),
        },
        _ => Err(format!("{} has no rules to check a value by", key.name)),
    }
}

/// Whether `name` is a theme or a family `library` can load: a built-in
/// family, a theme by that name, or a family of user themes
/// (`<name>-dark`, `<name>-light`). Else the library's reason, which names
/// the closest. A family of one variant passes, though an `appearance` that
/// asks for the other falls back to the default at run time.
fn theme_exists(name: &str, library: &aspect_theme::Library) -> Result<(), String> {
    if aspect_theme::FAMILIES.contains(&name) {
        return Ok(());
    }
    match library.load(name) {
        Ok(_) => Ok(()),
        Err(_)
            if ["-dark", "-light"]
                .iter()
                .any(|s| library.load(&format!("{name}{s}")).is_ok()) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// The themes a theme name may come from, in the order the theme looks
/// (`crate::theme::resolve_with`): the user's `config.json`'s `themes`
/// (`user`), `themes/` beside it, the repository's `config.json`'s
/// (`repo`), and those the `config.axl` files define (`axl`).
pub(crate) fn library(
    user: Option<&Path>,
    repo: Option<&Path>,
    axl: &crate::theme::AxlLayers,
) -> aspect_theme::Library {
    let themes = |path: Option<&Path>| {
        path.and_then(|p| crate::config_json::theme(p).ok())
            .map(|k| k.themes)
            .unwrap_or_default()
    };
    aspect_theme::Library {
        config: themes(user),
        dir: user.and_then(Path::parent).map(|d| d.join("themes")),
        extra: vec![
            themes(repo),
            axl.user.themes.clone(),
            axl.repo.themes.clone(),
        ],
    }
}

/// Each item typed for the list `key` checked: a tip id, as `tips.silence`,
/// the one list, takes (`crate::user_config::valid_id`). Else why not, for
/// the first that is not.
pub(crate) fn check_items(key: &Key, items: &[String]) -> Result<(), String> {
    if key.kind == Kind::Object {
        return Err(format!(
            "{} is an object, which add and remove do not edit: edit {} in \
             ~/.aspect/config.json",
            key.name,
            crate::config_json::spelled(key.name)
        ));
    }
    if key.kind != Kind::List {
        return Err(format!(
            "{0} is not a list: set it with `aspect settings set {0} <value>`",
            key.name
        ));
    }
    match items.iter().find(|id| !crate::user_config::valid_id(id)) {
        Some(bad) => Err(format!("{bad:?} is not a tip id")),
        None => Ok(()),
    }
}

/// A change [`write`] makes.
pub(crate) enum Change<'a> {
    Set(Value),
    Unset,
    /// `unset theme`: the whole theme, every field.
    UnsetTheme,
    Add(&'a [String]),
    Remove(&'a [String]),
}

/// Make `change` to `key` in the `config.json` at `path`, under the lock of
/// the one at `lock_of` (`crate::user_config::update_locked_by`), under
/// `"settings"`. A `theme.*` field is set in the theme object, a name
/// alone written as the string shorthand ([`with_theme_field`]). Whether the
/// file changed.
pub(crate) fn write(
    path: &Path,
    lock_of: &Path,
    key: &Key,
    change: Change,
) -> anyhow::Result<bool> {
    let update =
        |name: &str, change: &mut dyn FnMut(Option<&Value>) -> anyhow::Result<Option<Value>>| {
            crate::user_config::update_setting(path, lock_of, name, &mut *change)
        };
    match (change, key.theme_field()) {
        (Change::UnsetTheme, _) => update("theme", &mut |_| Ok(None)),
        (Change::Set(value), Some(field)) => update("theme", &mut |current| {
            with_theme_field(path, current, field, Some(value.clone()))
        }),
        (Change::Unset, Some(field)) => update("theme", &mut |current| {
            with_theme_field(path, current, field, None)
        }),
        (Change::Set(value), None) => update(key.name, &mut |_| Ok(Some(value.clone()))),
        (Change::Unset, None) => update(key.name, &mut |_| Ok(None)),
        (Change::Add(items), _) => {
            crate::user_config::edit_list(path, lock_of, key.name, items, true)
        }
        (Change::Remove(items), _) => {
            crate::user_config::edit_list(path, lock_of, key.name, items, false)
        }
    }
}

/// The `"theme"` value after setting (`Some`) or removing (`None`) its
/// `field`, from `current`: a name alone is written as the string
/// shorthand, a second field makes it an object that keeps the name, and
/// an object left with its name alone goes back to the string; nothing
/// left is `None`. A theme written in place is edited in the file, so it
/// fails, naming the file at `path`, as does a `"theme"` of another shape.
fn with_theme_field(
    path: &Path,
    current: Option<&Value>,
    field: &str,
    value: Option<Value>,
) -> anyhow::Result<Option<Value>> {
    let mut theme = match current {
        None => serde_json::Map::new(),
        Some(Value::String(name)) => {
            serde_json::Map::from_iter([("name".to_owned(), Value::String(name.clone()))])
        }
        Some(Value::Object(theme)) if crate::config_json::is_inline_theme(theme) => anyhow::bail!(
            "{} {} is a theme written in place; edit the file to change it, or `aspect settings \
             unset theme` first; nothing written",
            crate::config_json::tilde(path),
            crate::config_json::spelled("theme")
        ),
        Some(Value::Object(theme)) => theme.clone(),
        Some(other) => {
            return Err(crate::config_json::ShapeError {
                path: path.to_path_buf(),
                breaks_at: crate::config_json::ShapeBreak::Setting("theme".into()),
                full: format!(
                    "{} {}; nothing written",
                    crate::config_json::tilde(path),
                    crate::config_json::not_a_theme_message(other)
                ),
                brief: format!(
                    "{} {} is not a theme name, a family name or an object",
                    crate::config_json::tilde(path),
                    crate::config_json::spelled("theme")
                ),
            }
            .into());
        }
    };
    match value {
        // A name comes first, where the shorthand had it.
        Some(value) if field == "name" && !theme.contains_key("name") => {
            theme = std::iter::once(("name".to_owned(), value))
                .chain(theme)
                .collect();
        }
        Some(value) => {
            theme.insert(field.to_owned(), value);
        }
        None => {
            theme.shift_remove(field);
        }
    }
    Ok(match (theme.len(), theme.get("name")) {
        (0, _) => None,
        (1, Some(Value::String(name))) => Some(Value::String(name.clone())),
        _ => Some(Value::Object(theme)),
    })
}

/// The repository's `.aspect/config.json` that `--repo` names, whether or
/// not it may be written ([`checked_repo_write_path`]), else why there is
/// none: the working directory is in no repository, or the root found is a
/// home directory ([`repo_write_file`]).
pub(crate) fn repo_write_path() -> Result<PathBuf, String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = crate::project_root::find_aspect_root(&cwd)
        .and_then(|_| crate::config_json::repo_root())
        .ok_or_else(|| {
            format!(
                "--repo means a repository's .aspect/config.json, but {} is not inside one (no \
                 MODULE.aspect, .aspect/version.axl or Bazel workspace file above it); run it \
                 from inside the repository, or drop --repo",
                cwd.display()
            )
        })?;
    repo_write_file(&cwd, &root, &crate::project_root::Homes::of_process())
}

/// The `.aspect/config.json` under `root`, found from `cwd`, for `--repo` to
/// write, else why not: `root` is one of `homes`, whose
/// `.aspect/config.json` is a user's own.
pub(crate) fn repo_write_file(
    cwd: &Path,
    root: &Path,
    homes: &crate::project_root::Homes,
) -> Result<PathBuf, String> {
    if homes.is(root) {
        return Err(format!(
            "--repo means a repository's .aspect/config.json, but the root found from {} is the \
             home directory {}, whose .aspect/config.json is a user's own; run it from inside \
             the repository, or drop --repo",
            cwd.display(),
            root.display()
        ));
    }
    Ok(crate::config_json::repo_file(root))
}

/// Where `--repo` writes: [`repo_write_path`], else why not: no
/// repository, or the file or its `.aspect` folder is a symbolic link,
/// which a cloned repository could point anywhere.
pub(crate) fn checked_repo_write_path() -> Result<PathBuf, String> {
    let path = repo_write_path()?;
    for link in [Some(path.as_path()), path.parent()].into_iter().flatten() {
        if std::fs::symlink_metadata(link).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!(
                "{} is a symbolic link; --repo writes only a file in the repository itself",
                link.display()
            ));
        }
    }
    Ok(path)
}

/// What [`sources`] reads besides the files: the environment, the
/// Console's `file_hyperlink_format` and `write_link_urls` args and the
/// `config.axl` files' `ctx.theme` layers.
pub(crate) struct Context<'a> {
    pub user: Option<&'a Path>,
    pub repo: Option<&'a Path>,
    pub var: &'a dyn Fn(&str) -> Option<String>,
    pub link: crate::out::LinkArgs,
    pub axl: &'a crate::theme::AxlLayers,
}

/// Where `key` is set for this run, each source a JSON object, highest
/// precedence first: `source` (`flag`, `env`, `user_config`, `repo_config`,
/// `config_axl`, `default`), `value`, and where it applies `path` (a
/// file), `name` (the variable, flag or arg; for the default of
/// `theme.show_icons` and `theme.show_logo`, the theme whose own value it is, or `in_place` for a theme
/// written in place), `absent` (an environment
/// variable that decides by being unset or empty) and `ignored` (why the
/// reader skips it, so the next decides; a value holding a number AXL
/// cannot hold, [`axl_types::base::check_json_numbers`], is ignored and
/// listed as `null`; for `theme.name`, a name that
/// cannot be had hands it to the default, which is `christmas` on
/// Christmas Day when nothing names a theme,
/// [`crate::theme::default_family`]). A file's value is its
/// `"settings"` one ([`crate::config_json::setting`],
/// [`crate::config_json::theme_field`]). A list key's sources are the
/// `config.json` files', each its valid ids. `theme.color_depth`'s are for
/// a stream that takes colour, which is `crate::color`'s to decide:
/// `NO_COLOR`, and without `CLICOLOR_FORCE` `CLICOLOR=0` or a `TERM` unset
/// or `dumb` (with neither `CLICOLOR` nor `CI` set), turn it off first, and
/// are listed as a depth of 0; a file's `auto` decides nothing, so the
/// next file, else `COLORTERM` or `TERM`, does. Every key is read from
/// both files, the user's first. And the warnings: a file that cannot be
/// read, a list entry of no use.
pub(crate) fn sources(key: &Key, cx: &Context) -> (Vec<Value>, Vec<crate::config_json::Warning>) {
    let library = library(cx.user, cx.repo, cx.axl);
    let mut out = Vec::new();
    let mut warnings = Vec::new();
    let checked = |mut source: Value, value: &Value, repo: bool| {
        if let Err(why) = axl_types::base::check_json_numbers(value) {
            source["value"] = Value::Null;
            source["ignored"] = json!(why);
        } else if let Err(why) = check(key, value, repo, &library) {
            source["ignored"] = json!(why);
        }
        source
    };
    let env = |name: &str, out: &mut Vec<Value>| {
        if let Some(value) = (cx.var)(name).filter(|v| !v.is_empty()) {
            let value = json!(value);
            out.push(checked(
                json!({"source": "env", "name": name, "value": value}),
                &value,
                false,
            ));
        }
    };
    // The setting a shape warning is about: the `"theme"` for a field of it.
    let read_key = if key.theme_field().is_some() {
        "theme"
    } else {
        key.name
    };
    let file = |which: &str,
                path: Option<&Path>,
                out: &mut Vec<Value>,
                warnings: &mut Vec<crate::config_json::Warning>| {
        let Some(path) = path else { return };
        let warning = |breaks_at: Option<crate::config_json::ShapeBreak>, text: String| {
            crate::config_json::Warning {
                path: path.to_path_buf(),
                breaks_at,
                text,
            }
        };
        let repo = which == "repo_config";
        let object = match crate::config_json::snapshot(path) {
            Ok(Some(object)) => object,
            Ok(None) => return,
            Err(e) => {
                warnings.push(warning(
                    Some(crate::config_json::ShapeBreak::File),
                    format!("{e}; ignoring it"),
                ));
                return;
            }
        };
        let shape = Some(crate::config_json::shape_break(&object, read_key));
        if key.kind == Kind::List {
            match crate::user_config::silence_of(&object, path) {
                Ok((ids, bad, set)) => {
                    warnings.extend(bad.into_iter().map(|text| warning(None, text)));
                    if set {
                        out.push(file_source(which, path, json!(ids)));
                    }
                }
                Err(e) => {
                    let mut source = file_source(which, path, Value::Null);
                    source["ignored"] = json!(e);
                    out.push(source);
                    warnings.push(warning(shape, format!("{e}; ignoring it")));
                }
            }
            return;
        }
        let found = match key.theme_field() {
            Some(field) => crate::config_json::theme_field(&object, field),
            None => crate::config_json::setting(&object, key.name).map(|v| v.cloned()),
        };
        match found {
            Ok(None) => {}
            Ok(Some(value)) => out.push(checked(
                file_source(which, path, value.clone()),
                &value,
                repo,
            )),
            Err(e) => warnings.push(warning(
                shape,
                format!("{} {e}; ignoring it", crate::config_json::tilde(path)),
            )),
        }
    };
    let axl = |out: &mut Vec<Value>| {
        for layer in [&cx.axl.user, &cx.axl.repo] {
            let value = match key.name {
                "theme.name" => layer.theme.clone(),
                "theme.appearance" => layer
                    .appearance
                    .map(|a| json!(a.map(|a| a.name()).unwrap_or("auto"))),
                "theme.bazel_colors" => layer.bazel_colors.map(|b| json!(b.name())),
                "theme.show_icons" => layer.show_icons.map(|b| json!(b)),
                "theme.show_logo" => layer.show_logo.map(|b| json!(b)),
                "theme.roles" if !layer.roles.is_empty() => {
                    Some(Value::Object(layer.roles.clone()))
                }
                "themes" if !layer.themes.is_empty() => Some(Value::Object(
                    layer
                        .themes
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect(),
                )),
                _ => None,
            };
            if let Some(value) = value {
                let path = layer
                    .source
                    .strip_suffix(" ctx.theme")
                    .unwrap_or(&layer.source);
                out.push(checked(
                    json!({"source": "config_axl", "name": "ctx.theme", "path": path, "value": value}),
                    &value,
                    false,
                ));
            }
        }
    };
    match key.name {
        "console.editor" => {
            if let Some(flag) = &cx.link.format_flag {
                let value = json!(flag);
                out.push(checked(
                    json!({"source": "flag", "name": "--console:file-hyperlink-format", "value": value}),
                    &value,
                    false,
                ));
            }
            env("ASPECT_FILE_HYPERLINK_FORMAT", &mut out);
            file("user_config", cx.user, &mut out, &mut warnings);
            file("repo_config", cx.repo, &mut out, &mut warnings);
            if let Some(configured) = &cx.link.format_config_axl {
                let value = json!(configured);
                out.push(checked(
                    json!({"source": "config_axl", "name": "ctx.features[Console].args.file_hyperlink_format", "value": value}),
                    &value,
                    false,
                ));
            }
        }
        "console.write_link_urls" => {
            if let Some(flag) = &cx.link.urls_flag {
                let value = json!(flag);
                out.push(checked(
                    json!({"source": "flag", "name": "--console:write-link-urls", "value": value}),
                    &value,
                    false,
                ));
            }
            env("ASPECT_WRITE_LINK_URLS", &mut out);
            file("user_config", cx.user, &mut out, &mut warnings);
            file("repo_config", cx.repo, &mut out, &mut warnings);
            if let Some(configured) = &cx.link.urls_config_axl {
                let value = json!(configured);
                out.push(checked(
                    json!({"source": "config_axl", "name": "ctx.features[Console].args.write_link_urls", "value": value}),
                    &value,
                    false,
                ));
            }
        }
        "theme.name" => {
            env("ASPECT_THEME", &mut out);
            file("user_config", cx.user, &mut out, &mut warnings);
            file("repo_config", cx.repo, &mut out, &mut warnings);
            axl(&mut out);
        }
        "theme.color_depth" => {
            let set = |name: &str| (cx.var)(name).filter(|v| !v.is_empty());
            let force = set("CLICOLOR_FORCE").is_some();
            let clicolor = (cx.var)("CLICOLOR");
            let off = if set("NO_COLOR").is_some() {
                Some("NO_COLOR")
            } else if !force && clicolor.as_deref() == Some("0") {
                Some("CLICOLOR")
            } else if !force
                && (cx.var)("TERM").map_or(!cfg!(windows), |t| t == "dumb")
                && clicolor.is_none()
                && !crate::ci::ci_value_marks_ci((cx.var)("CI"))
            {
                Some("TERM")
            } else {
                None
            };
            if let Some(name) = off {
                let mut source = json!({"source": "env", "name": name, "value": 0});
                if name == "TERM" && (cx.var)("TERM").is_none() {
                    source["absent"] = json!(true);
                }
                out.push(source);
            }
            file("user_config", cx.user, &mut out, &mut warnings);
            file("repo_config", cx.repo, &mut out, &mut warnings);
            // An explicit `auto` is valid, so not ignored, and decides
            // nothing: the repository's file's depth below it, else the
            // terminal, does.
            let auto = |s: &Value| s["value"] == "auto" && s.get("ignored").is_none();
            let repo_depth = out
                .iter()
                .any(|s| s["source"] == "repo_config" && !auto(s) && s.get("ignored").is_none());
            for source in &mut out {
                let defers = match source["source"].as_str() {
                    Some("user_config") if repo_depth => "the repository's file decides",
                    Some("user_config" | "repo_config") => "the terminal decides",
                    _ => continue,
                };
                if auto(source) {
                    source["defers"] = json!(defers);
                }
            }
            let colorterm = (cx.var)("COLORTERM").filter(|v| !v.is_empty());
            let term = (cx.var)("TERM").filter(|v| !v.is_empty());
            // The variable that decides `auto`'s depth: `COLORTERM` when it
            // says 24-bit, else `TERM`, set or not (none, or empty, is 256).
            let truecolor = colorterm
                .as_deref()
                .is_some_and(|c| c == "truecolor" || c == "24bit");
            if off.is_none() {
                let depth = aspect_theme::Depth::detect(colorterm.as_deref(), term.as_deref());
                let name = if truecolor { "COLORTERM" } else { "TERM" };
                let mut source = json!({"source": "env", "name": name, "value": depth.number()});
                if !truecolor && term.is_none() {
                    source["absent"] = json!(true);
                }
                out.push(source);
            }
        }
        "theme.appearance" | "theme.bazel_colors" | "theme.show_icons" | "theme.show_logo"
        | "theme.roles" | "themes" => {
            file("user_config", cx.user, &mut out, &mut warnings);
            file("repo_config", cx.repo, &mut out, &mut warnings);
            axl(&mut out);
        }
        _ => {
            file("user_config", cx.user, &mut out, &mut warnings);
            file("repo_config", cx.repo, &mut out, &mut warnings);
        }
    }
    if let Some(own) = theme_flag(key.name) {
        // Unset, the theme decides: the one the sources above pick, else
        // the key's default when that theme cannot be had.
        let name_key = KEYS
            .iter()
            .find(|k| k.name == "theme.name")
            .expect("theme.name is a setting");
        let (theme, _) = sources(name_key, cx);
        let fallback = key.default == Some("true");
        let source = match theme
            .iter()
            .find(|s| s.get("ignored").is_none())
            .map(|s| &s["value"])
        {
            Some(def @ Value::Object(_)) => json!({
                "source": "default",
                "in_place": true,
                "value": own(&library.inline(def)),
            }),
            Some(Value::String(name)) => json!({
                "source": "default",
                "name": name,
                "value": library
                    .choose(name, None, &mut || aspect_theme::Seen::Unknown)
                    .map_or(fallback, |t| own(&t)),
            }),
            _ => json!({"source": "default", "value": fallback}),
        };
        out.push(source);
    } else if key.name == "theme.name" {
        // A name above, had or not, turns Christmas Day off: one that cannot
        // be had falls back to the `aspect` family (`aspect_theme::select`).
        let named = out
            .iter()
            .any(|s| s.get("ignored").is_none() || s["value"].is_string());
        let default = if named {
            aspect_theme::DEFAULT_FAMILY
        } else {
            crate::theme::default_family(cx.var, !cfg!(test))
        };
        out.push(json!({"source": "default", "value": default}));
        falls_back(&mut out);
    } else if let Some(default) = key.default {
        out.push(json!({"source": "default", "value": default}));
    }
    (out, warnings)
}

/// The theme's own value of the boolean setting `name` (`theme.show_icons`,
/// `theme.show_logo`), which decides while no source sets it; None for any
/// other setting.
fn theme_flag(name: &str) -> Option<fn(&aspect_theme::Theme) -> bool> {
    match name {
        "theme.show_icons" => Some(|t| t.show_icons),
        "theme.show_logo" => Some(|t| t.show_logo),
        _ => None,
    }
}

/// The first source its reader keeps (a name, or a theme written in place)
/// decides the theme; a value that is no name at all is left out by
/// `aspect_theme::Layer::from_config_json`. When that name cannot be had,
/// the default family decides (`aspect_theme::select`), so every source
/// below it but the default is out of play.
fn falls_back(sources: &mut [Value]) {
    let Some(first) = sources
        .iter()
        .position(|s| s.get("ignored").is_none() || s["value"].is_string())
    else {
        return;
    };
    if sources[first]["source"] == "default" || sources[first].get("ignored").is_none() {
        return;
    }
    let why = sources[first]["ignored"].as_str().unwrap_or_default();
    let why = if why.ends_with('?') {
        format!("{why} The default applies.")
    } else {
        format!("{why}; the default applies")
    };
    sources[first]["ignored"] = json!(why);
    for source in &mut sources[first + 1..] {
        if source["source"] != "default" {
            source["ignored"] =
                json!("below a theme name that cannot be had, so the default applies");
        }
    }
}

/// An object setting's value for this run, from its `sources` (highest
/// first): `theme.roles`' overrides merged as the theme lays them
/// (`aspect_theme::merged_roles`), `themes`' themes by name, a higher
/// source's over a lower's. A source ignored, or not an object, adds none.
pub(crate) fn merged(key: &Key, sources: &[Value]) -> Value {
    let objects: Vec<&serde_json::Map<String, Value>> = sources
        .iter()
        .filter(|s| s.get("ignored").is_none())
        .filter_map(|s| s["value"].as_object())
        .rev()
        .collect();
    if key.name == "theme.roles" {
        return Value::Object(aspect_theme::merged_roles(objects));
    }
    let mut out = serde_json::Map::new();
    for object in objects {
        for (name, value) in object {
            out.insert(name.clone(), value.clone());
        }
    }
    Value::Object(out)
}

/// A `config.json` source of a key.
fn file_source(which: &str, path: &Path, value: Value) -> Value {
    json!({
        "source": which,
        "path": path.display().to_string(),
        "value": value,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> aspect_theme::Library {
        aspect_theme::Library::default()
    }
    #[test]
    fn an_unknown_key_names_the_closest_and_every_key() {
        let err = key("console.editr").unwrap_err();
        assert!(
            err.contains(
                "unknown setting \"console.editr\"; did you mean \"console.editor\"? The \
                 settings are console.tui, console.editor, console.write_link_urls, theme.name"
            ),
            "{err}"
        );
        let err = key("zzzzzz").unwrap_err();
        assert!(
            err.contains("unknown setting \"zzzzzz\"; the settings are console.tui"),
            "{err}"
        );
        let err = key("console.edtor").unwrap_err();
        assert!(
            err.starts_with(
                "unknown setting \"console.edtor\"; did you mean \"console.editor\"? The \
                 settings are console.tui, console.editor,"
            ),
            "{err}"
        );
        let err = key("deployments").unwrap_err();
        assert!(
            err.contains("deployments is not a setting") && err.contains("aspect auth"),
            "{err}"
        );
        for (typed, meant) in [
            ("thme", "theme"),
            ("tui", "console.tui"),
            ("colour_depth", "theme.color_depth"),
        ] {
            assert!(
                key(typed).unwrap_err().starts_with(&format!(
                    "unknown setting {typed:?}; did you mean {meant:?}?"
                )),
                "{typed}"
            );
        }
        assert!(key("tips.silence").is_ok());
        assert_eq!(key("theme").unwrap().name, "theme.name");
        assert!(key("settings.console.tui").is_err());
    }
    /// A hyphen for an underscore is named, however many there are, and is
    /// no alias.
    #[test]
    fn a_hyphen_for_an_underscore_is_suggested_not_accepted() {
        let err = key("theme.color-depth").unwrap_err();
        assert!(
            err.starts_with(
                "unknown setting \"theme.color-depth\"; did you mean \"theme.color_depth\"? \
                 The settings are console.tui,"
            ),
            "{err}"
        );
        // Three edits as typed, two once `-` reads as `_`.
        let err = key("theme.colour-dept").unwrap_err();
        assert!(err.contains("did you mean \"theme.color_depth\"?"), "{err}");
        let names = ["editor", "write_link_urls_when_far"];
        let err = unknown("write-link-urls-when-far", &names);
        assert!(
            err.contains("did you mean \"write_link_urls_when_far\"?"),
            "found though four edits away: {err}"
        );
    }

    /// Each name an earlier build used names the setting it is now, as typed
    /// or with a hyphen, as does a key's last word, exact or close; none is
    /// an alias.
    #[test]
    fn an_earlier_name_names_the_setting_it_is_now() {
        for (old, new) in [
            ("editor", "console.editor"),
            ("tui", "console.tui"),
            ("appearance", "theme.appearance"),
            ("color_depth", "theme.color_depth"),
            ("color-depth", "theme.color_depth"),
            ("bazel", "theme.bazel_colors"),
            ("bazel_colors", "theme.bazel_colors"),
            ("bazel-colors", "theme.bazel_colors"),
            ("tips", "tips.silence"),
            ("Roles", "theme.roles"),
            ("silence", "tips.silence"),
            ("theme.bazel", "theme.bazel_colors"),
            ("colour_depth", "theme.color_depth"),
        ] {
            let err = key(old).unwrap_err();
            assert!(
                err.starts_with(&format!(
                    "unknown setting {old:?}; did you mean {new:?}? The settings are "
                )),
                "{old}: {err}"
            );
        }
    }

    #[test]
    fn values_are_checked_by_each_readers_rules() {
        let get = |name| key(name).unwrap();
        assert_eq!(
            parse(get("console.tui"), "auto", false, &lib()),
            Ok(json!("auto"))
        );
        let err = parse(get("console.tui"), "aut", false, &lib()).unwrap_err();
        assert!(
            err.starts_with("console.tui: ") && err.ends_with("; did you mean \"auto\"?"),
            "{err}"
        );
        assert_eq!(
            parse(get("theme.color_depth"), "256", false, &lib()),
            Ok(json!(256))
        );
        assert_eq!(
            parse(get("theme.color_depth"), "auto", false, &lib()),
            Ok(json!("auto"))
        );
        assert!(parse(get("theme.color_depth"), "8", false, &lib()).is_err());
        assert!(parse(get("theme.appearance"), "light", false, &lib()).is_ok());
        assert_eq!(
            parse(get("theme.appearance"), "dim", false, &lib()),
            Err("theme.appearance: \"dim\" is not auto, light or dark".into())
        );
        for repo in [false, true] {
            let urls = get("console.write_link_urls");
            assert_eq!(parse(urls, "never", repo, &lib()), Ok(json!("never")));
            assert_eq!(
                parse(urls, "sometimes", repo, &lib()),
                Err("console.write_link_urls: \"sometimes\" is neither auto nor never".into())
            );
            assert_eq!(
                parse(urls, "nevr", repo, &lib()),
                Err(
                    "console.write_link_urls: \"nevr\" is neither auto nor never; did you mean \
                     \"never\"?"
                        .into()
                )
            );
        }
        assert!(parse(get("theme.bazel_colors"), "bazel", false, &lib()).is_ok());
        let err = parse(get("theme.bazel_colors"), "tool", false, &lib()).unwrap_err();
        assert!(
            err == "theme.bazel_colors: \"tool\" is neither theme nor bazel",
            "{err}"
        );
        assert!(
            parse(get("theme"), "colorblind", false, &lib()).is_ok(),
            "a family"
        );
        assert!(
            parse(get("theme"), "aspect-light", false, &lib()).is_ok(),
            "a theme"
        );
        let err = parse(get("theme"), "colorblnd", false, &lib()).unwrap_err();
        assert!(err.ends_with("did you mean \"colorblind\"?"), "{err}");
        let err = parse(get("theme"), "zzzzzz", false, &lib()).unwrap_err();
        assert!(
            err.contains("; it takes a theme or family name: aspect, "),
            "{err}"
        );
        for object in ["themes", "theme.roles"] {
            let err = parse(get(object), "{}", false, &lib()).unwrap_err();
            assert!(
                err.starts_with(&format!(
                    "{object} is an object, which set does not write: edit {} in ",
                    crate::config_json::spelled(object)
                )),
                "{err}"
            );
        }
        let err = parse(get("tips.silence"), "x", false, &lib()).unwrap_err();
        assert!(
            err.starts_with(
                "tips.silence is a list: add to it with `aspect settings add tips.silence <value>`"
            ),
            "{err}"
        );
        assert_eq!(
            parse(get("themes"), "{}", false, &lib()),
            Err(
                "themes is an object, which set does not write: edit \"settings\".\"themes\" \
                 in ~/.aspect/config.json"
                    .into()
            )
        );
    }

    /// The editor takes a URL template in the user's file alone, and a
    /// file:// one nowhere.
    #[test]
    fn the_editor_takes_a_template_only_in_the_users_file() {
        let editor = key("console.editor").unwrap();
        for ok in ["auto", "none", "zed", "myeditor://open?f={path}"] {
            assert!(parse(editor, ok, false, &lib()).is_ok(), "{ok}");
        }
        for ok in ["auto", "none", "zed"] {
            assert!(parse(editor, ok, true, &lib()).is_ok(), "--repo {ok}");
        }
        let err = parse(editor, "myeditor://open?f={path}", true, &lib()).unwrap_err();
        assert!(err.contains("a URL template belongs in your own"), "{err}");
        assert!(parse(editor, "file://{path}", false, &lib()).is_err());
        let err = parse(editor, "vscod", false, &lib()).unwrap_err();
        assert!(err.contains("did you mean \"vscode\""), "{err}");
    }

    /// `theme.show_icons` and `theme.show_logo` take true or false, as
    /// JSON; `theme.icons` and `theme.marks`, and any name under them, are a
    /// theme's own, and say how to write one.
    #[test]
    fn show_icons_is_a_setting_and_icons_and_marks_are_a_themes() {
        for name in ["theme.show_icons", "theme.show_logo"] {
            let show = key(name).unwrap();
            assert_eq!(parse(show, "true", false, &lib()), Ok(json!(true)));
            assert_eq!(parse(show, "false", false, &lib()), Ok(json!(false)));
            assert_eq!(
                parse(show, "yes", false, &lib()),
                Err(format!("{name}: \"yes\" is not true or false"))
            );
        }
        for (name, part) in [
            ("theme.icons", "icons"),
            ("theme.icons.lint", "icons"),
            ("theme.marks", "marks"),
            ("theme.marks.passed", "marks"),
        ] {
            assert_eq!(
                key(name).unwrap_err(),
                format!(
                    "\"settings\".\"theme\".\"{part}\" is part of a theme, not a setting: put \
                     \"{part}\" in a theme of your own under \"settings\".\"themes\" in \
                     ~/.aspect/config.json (one that extends a theme such as \"aspect-dark\"), and \
                     select it; see \
                     https://aspect.build/go/cli-theme-icons"
                ),
                "{name}"
            );
        }
        assert!(
            key("theme.iconz")
                .unwrap_err()
                .starts_with("unknown setting")
        );
    }

    /// `theme.show_icons`' and `theme.show_logo`'s own defaults are the
    /// default family's, which decide when the selected theme cannot be had.
    #[test]
    fn show_icons_default_is_the_default_familys_own() {
        let family = lib()
            .choose(aspect_theme::DEFAULT_FAMILY, None, &mut || {
                aspect_theme::Seen::Unknown
            })
            .unwrap();
        for name in ["theme.show_icons", "theme.show_logo"] {
            let own = theme_flag(name).unwrap()(&family);
            assert_eq!(
                key(name).unwrap().default,
                Some(if own { "true" } else { "false" }),
                "{name}"
            );
        }
    }

    /// Unset, `theme.show_icons` and `theme.show_logo` are the theme's own:
    /// the default source names the theme the sources pick, and holds its
    /// value.
    #[test]
    fn show_icons_defaults_to_the_themes_own() {
        for field in ["show_icons", "show_logo"] {
            let dir = tempfile::tempdir().unwrap();
            let user = dir.path().join("user.json");
            let repo = dir.path().join("repo.json");
            let var = |_: &str| None;
            let axl = crate::theme::AxlLayers::default();
            let cx = context(&user, &repo, &var, &axl);
            let show = key(&format!("theme.{field}")).unwrap();
            let last = || sources(show, &cx).0.last().cloned().unwrap();
            std::fs::write(&user, "{}").unwrap();
            assert_eq!(
                last(),
                json!({"source": "default", "name": "aspect", "value": false})
            );
            std::fs::write(
                &user,
                format!(
                    r#"{{"settings": {{"theme": "lit", "themes": {{"lit": {{"extends": "aspect-dark", "{field}": true}}}}}}}}"#
                ),
            )
            .unwrap();
            assert_eq!(
                last(),
                json!({"source": "default", "name": "lit", "value": true}),
                "{field}"
            );
            std::fs::write(
                &user,
                format!(
                    r#"{{"settings": {{"theme": {{"name": "lit", "{field}": false}},
                    "themes": {{"lit": {{"extends": "aspect-dark", "{field}": true}}}}}}}}"#
                ),
            )
            .unwrap();
            let (found, _) = sources(show, &cx);
            assert_eq!(found[0]["source"], "user_config");
            assert_eq!(found[0]["value"], false, "{field}: {found:?}");
            std::fs::write(
                &user,
                format!(
                    r#"{{"settings": {{"theme": {{"extends": "aspect-dark", "{field}": true}}}}}}"#
                ),
            )
            .unwrap();
            assert_eq!(
                last(),
                json!({"source": "default", "in_place": true, "value": true}),
                "{field}"
            );
        }
    }

    #[test]
    fn list_items_must_be_tip_ids() {
        let silence = key("tips.silence").unwrap();
        assert!(check_items(silence, &["a".into(), "b-c".into()]).is_ok());
        assert_eq!(
            check_items(silence, &["a".into(), "b c".into()]),
            Err("\"b c\" is not a tip id".into())
        );
        assert_eq!(
            check_items(key("console.editor").unwrap(), &["x".into()]),
            Err(
                "console.editor is not a list: set it with `aspect settings set console.editor \
                 <value>`"
                    .into()
            )
        );
        assert_eq!(
            check_items(key("theme.roles").unwrap(), &["x".into()]),
            Err(
                "theme.roles is an object, which add and remove do not edit: edit \
                 \"settings\".\"theme\".\"roles\" in ~/.aspect/config.json"
                    .into()
            )
        );
    }

    fn context<'a>(
        user: &'a Path,
        repo: &'a Path,
        var: &'a dyn Fn(&str) -> Option<String>,
        axl: &'a crate::theme::AxlLayers,
    ) -> Context<'a> {
        Context {
            user: Some(user),
            repo: Some(repo),
            var,
            link: crate::out::LinkArgs {
                format_config_axl: Some("zed".into()),
                ..Default::default()
            },
            axl,
        }
    }
    #[test]
    fn sources_come_highest_first() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        std::fs::write(
            &user,
            r#"{"settings": {"console": {"editor": "cursor", "tui": "auto"}}}"#,
        )
        .unwrap();
        std::fs::write(
            &repo,
            r#"{"settings": {"console": {"editor": "myeditor://{path}", "tui": "off"}}}"#,
        )
        .unwrap();
        let var = |name: &str| (name == "ASPECT_FILE_HYPERLINK_FORMAT").then(|| "none".to_owned());
        let axl = crate::theme::AxlLayers::default();
        let cx = context(&user, &repo, &var, &axl);
        let (found, warnings) = sources(key("console.editor").unwrap(), &cx);
        assert!(warnings.is_empty(), "{warnings:?}");
        let kinds: Vec<&str> = found
            .iter()
            .map(|s| s["source"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            ["env", "user_config", "repo_config", "config_axl", "default"]
        );
        assert_eq!(found[1]["value"], "cursor");
        assert!(
            found[2]["ignored"]
                .as_str()
                .unwrap()
                .contains("a URL template belongs in your own"),
            "{found:?}"
        );
        let (found, _) = sources(key("console.tui").unwrap(), &cx);
        let found: Vec<(&str, &str)> = found
            .iter()
            .map(|s| (s["source"].as_str().unwrap(), s["value"].as_str().unwrap()))
            .collect();
        assert_eq!(
            found,
            [
                ("user_config", "auto"),
                ("repo_config", "off"),
                ("default", "off")
            ]
        );
    }

    /// Every setting is read from the repository's file, below the user's
    /// and above a `config.axl`'s: each source decides once every one above
    /// it is gone, and a valid value from it is kept.
    #[test]
    fn every_setting_reads_the_repositorys_file_below_the_users() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        // (key, the user's, the repository's, as each file holds it)
        let cases = [
            ("console.tui", json!("auto"), json!("off")),
            ("console.editor", json!("zed"), json!("idea")),
            ("console.write_link_urls", json!("never"), json!("auto")),
            ("theme.name", json!("ansi"), json!("colorblind")),
            ("theme.appearance", json!("dark"), json!("light")),
            ("theme.bazel_colors", json!("bazel"), json!("theme")),
            ("theme.show_icons", json!(true), json!(false)),
            ("theme.show_logo", json!(false), json!(true)),
            ("theme.color_depth", json!(16), json!(256)),
            ("theme.roles", json!({"accent": 1}), json!({"accent": 2})),
            ("themes", json!({"u": {}}), json!({"r": {}})),
            ("tips.silence", json!(["u"]), json!(["r"])),
        ];
        assert_eq!(
            cases.iter().map(|c| c.0).collect::<Vec<_>>(),
            KEYS.iter().map(|k| k.name).collect::<Vec<_>>(),
            "a case for every setting"
        );
        let mut axl = crate::theme::AxlLayers::default();
        axl.repo.source = "/r/.aspect/config.axl ctx.theme".into();
        axl.repo.theme = Some(json!("mono"));
        axl.repo.appearance = Some(Some(aspect_theme::Appearance::Dark));
        let var = |name: &str| (name == "TERM").then(|| "xterm-256color".to_owned());
        let cx = context(&user, &repo, &var, &axl);
        let settings = |name: &str, value: &Value| {
            let mut here = value.clone();
            for part in name.split('.').rev() {
                here = json!({ part: here });
            }
            json!({ "settings": here }).to_string()
        };
        for (name, mine, team) in &cases {
            let key = key(name).unwrap();
            let decides = |found: &[Value]| {
                found
                    .iter()
                    .find(|s| s.get("ignored").is_none() && s.get("defers").is_none())
                    .map(|s| (s["source"].as_str().unwrap().to_owned(), s["value"].clone()))
                    .unwrap()
            };
            std::fs::write(&user, settings(name, mine)).unwrap();
            std::fs::write(&repo, settings(name, team)).unwrap();
            let (found, warnings) = sources(key, &cx);
            assert!(warnings.is_empty(), "{name}: {warnings:?}");
            let files: Vec<(&str, &Value)> = found
                .iter()
                .filter(|s| {
                    s.get("path")
                        .is_some_and(|p| !p.as_str().unwrap().contains("axl"))
                })
                .map(|s| (s["source"].as_str().unwrap(), &s["value"]))
                .collect();
            assert_eq!(
                files,
                [("user_config", mine), ("repo_config", team)],
                "{name}: both files, the user's first"
            );
            assert!(
                found.iter().all(|s| s.get("ignored").is_none()),
                "{name}: {found:?}"
            );
            assert_eq!(
                found[found
                    .iter()
                    .position(|s| s["source"] == "repo_config")
                    .unwrap()]["path"],
                repo.display().to_string(),
                "{name}"
            );
            if key.kind == Kind::Value {
                assert_eq!(
                    decides(&found),
                    ("user_config".into(), mine.clone()),
                    "{name}"
                );
                std::fs::write(&user, "{}").unwrap();
                let (found, _) = sources(key, &cx);
                assert_eq!(
                    decides(&found),
                    ("repo_config".into(), team.clone()),
                    "{name}: the repository's, over a config.axl's and the default"
                );
            } else if *name == "theme.roles" {
                assert_eq!(
                    merged(key, &found),
                    json!({"accent": 1}),
                    "the user's on top"
                );
            } else if *name == "themes" {
                assert_eq!(merged(key, &found), json!({"u": {}, "r": {}}));
            }
        }
    }

    #[test]
    fn a_list_source_holds_its_valid_ids_and_warns_of_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        std::fs::write(
            &user,
            r#"{"settings": {"tips": {"silence": ["a", "b c"]}}}"#,
        )
        .unwrap();
        std::fs::write(&repo, "{").unwrap();
        let var = |_: &str| None;
        let axl = crate::theme::AxlLayers::default();
        let cx = context(&user, &repo, &var, &axl);
        let (found, warnings) = sources(key("tips.silence").unwrap(), &cx);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["value"], json!(["a"]));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }

    #[test]
    fn a_config_axl_theme_is_a_source_naming_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        let var = |name: &str| (name == "ASPECT_THEME").then(|| "mono".to_owned());
        let mut axl = crate::theme::AxlLayers::default();
        axl.repo.source = "/r/.aspect/config.axl ctx.theme".into();
        axl.repo.theme = Some(json!("ansi"));
        axl.repo.appearance = Some(Some(aspect_theme::Appearance::Light));
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme").unwrap(), &cx);
        let kinds: Vec<&str> = found
            .iter()
            .map(|s| s["source"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["env", "config_axl", "default"]);
        assert_eq!(found[1]["path"], "/r/.aspect/config.axl");
        let (found, _) = sources(key("theme.appearance").unwrap(), &cx);
        assert_eq!(found[0]["value"], "light");
    }

    /// On Christmas Day the default is `christmas` unless a name is given,
    /// had or not (one that cannot be had falls back to `aspect`), as
    /// `aspect_theme::select` decides; a value that is no name names none.
    #[test]
    fn the_default_theme_on_christmas_day() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        let axl = crate::theme::AxlLayers::default();
        for (config, aspect_theme, default) in [
            ("{}", None, "christmas"),
            (r#"{"settings": {"theme": 5}}"#, None, "christmas"),
            (
                r#"{"settings": {"theme": {"appearance": "light"}}}"#,
                None,
                "christmas",
            ),
            ("{}", Some("bogus"), "aspect"),
            (r#"{"settings": {"theme": "aspect"}}"#, None, "aspect"),
        ] {
            std::fs::write(&user, config).unwrap();
            let var = |name: &str| match name {
                "ASPECT_TEST_TODAY" => Some("12-25".to_owned()),
                "ASPECT_THEME" => aspect_theme.map(str::to_owned),
                _ => None,
            };
            let cx = context(&user, &repo, &var, &axl);
            let (found, _) = sources(key("theme").unwrap(), &cx);
            let last = found.last().unwrap();
            assert_eq!(last["source"], "default", "{config}: {found:?}");
            assert_eq!(
                last["value"], default,
                "{config} {aspect_theme:?}: {found:?}"
            );
        }
    }

    /// An unknown theme name falls back to the default family, as
    /// `aspect_theme::select` does, never to the next source.
    #[test]
    fn a_theme_that_cannot_be_had_falls_back_to_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        std::fs::write(&user, r#"{"settings": {"theme": "colorblind"}}"#).unwrap();
        let var = |name: &str| (name == "ASPECT_THEME").then(|| "bogus".to_owned());
        let axl = crate::theme::AxlLayers::default();
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme").unwrap(), &cx);
        let used: Vec<&Value> = found
            .iter()
            .filter(|s| s.get("ignored").is_none())
            .collect();
        assert_eq!(used[0]["source"], "default", "{found:?}");
        assert!(
            found[0]["ignored"]
                .as_str()
                .unwrap()
                .ends_with("the default applies")
        );
        assert!(
            found[1]["ignored"]
                .as_str()
                .unwrap()
                .contains("below a theme name")
        );
        let var = |_: &str| None;
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme").unwrap(), &cx);
        assert_eq!(found[0]["value"], "colorblind", "a good name decides");
    }
    /// Each `theme.*` key is its field of the theme object, and the string
    /// shorthand is the name alone.
    #[test]
    fn a_theme_key_is_its_field_of_the_theme() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        std::fs::write(
            &user,
            r#"{"settings": {"theme": {"name": "ansi", "appearance": "dark",
                "color_depth": 16, "roles": {"error": 1}}}}"#,
        )
        .unwrap();
        let var = |name: &str| (name == "TERM").then(|| "xterm".to_owned());
        let axl = crate::theme::AxlLayers::default();
        let cx = context(&user, &repo, &var, &axl);
        let first = |name: &str| sources(key(name).unwrap(), &cx).0[0].clone();
        assert_eq!(first("theme")["value"], "ansi");
        assert_eq!(first("theme.appearance")["value"], "dark");
        assert_eq!(first("theme.color_depth")["value"], 16);
        assert_eq!(first("theme.roles")["value"], json!({"error": 1}));
        assert_eq!(first("theme.bazel_colors")["source"], "default");
        let (found, _) = sources(key("theme").unwrap(), &cx);
        assert_eq!(
            found.len(),
            2,
            "the theme once, then the default: {found:?}"
        );
        std::fs::write(&user, r#"{"settings": {"theme": "ansi"}}"#).unwrap();
        assert_eq!(first("theme")["value"], "ansi");
        assert_eq!(first("theme.appearance")["source"], "default");
        assert!(
            sources(key("theme.roles").unwrap(), &cx).0.is_empty(),
            "no roles"
        );
    }
    /// Setting `theme` over an object sets its name and keeps the rest; over
    /// a theme written in place it refuses rather than drop it; alone it is
    /// the string shorthand. A top-level `"theme"` is left as it is.
    #[test]
    fn setting_a_theme_keeps_the_object_and_refuses_an_inline_theme() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let theme = key("theme").unwrap();
        let written =
            || -> Value { serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap() };
        std::fs::write(
            &path,
            r#"{"settings": {"theme": {"name": "ansi", "roles": {"error": 1}}}}"#,
        )
        .unwrap();
        assert!(write(&path, &path, theme, Change::Set(json!("mono"))).unwrap());
        assert_eq!(
            written(),
            json!({"settings": {"theme": {"name": "mono", "roles": {"error": 1}}}})
        );
        let inline = r#"{"settings": {"theme": {"extends": "aspect-dark"}}}"#;
        std::fs::write(&path, inline).unwrap();
        for (key, value) in [(theme, "mono"), (key("theme.appearance").unwrap(), "dark")] {
            let err = write(&path, &path, key, Change::Set(json!(value)))
                .unwrap_err()
                .to_string();
            assert!(err.contains("a theme written in place"), "{err}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), inline);
        }
        std::fs::write(&path, r#"{"theme": "old"}"#).unwrap();
        assert!(write(&path, &path, theme, Change::Set(json!("mono"))).unwrap());
        assert_eq!(
            written(),
            json!({"theme": "old", "settings": {"theme": "mono"}})
        );
    }

    /// A second field makes the string shorthand an object that keeps the
    /// name; removing all but the name makes it the string again.
    #[test]
    fn a_theme_name_alone_is_the_string_shorthand() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let get = |name| key(name).unwrap();
        let written =
            || -> Value { serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap() };
        std::fs::write(&path, r#"{"settings": {"theme": "mono"}}"#).unwrap();
        assert!(
            write(
                &path,
                &path,
                get("theme.appearance"),
                Change::Set(json!("dark"))
            )
            .unwrap()
        );
        assert_eq!(
            written(),
            json!({"settings": {"theme": {"name": "mono", "appearance": "dark"}}}),
            "expanded"
        );
        assert!(
            write(
                &path,
                &path,
                get("theme.color_depth"),
                Change::Set(json!(256))
            )
            .unwrap()
        );
        assert!(write(&path, &path, get("theme.appearance"), Change::Unset).unwrap());
        assert!(write(&path, &path, get("theme.color_depth"), Change::Unset).unwrap());
        assert_eq!(
            written(),
            json!({"settings": {"theme": "mono"}}),
            "collapsed"
        );
        std::fs::write(&path, "{}").unwrap();
        assert!(
            write(
                &path,
                &path,
                get("theme.bazel_colors"),
                Change::Set(json!("bazel"))
            )
            .unwrap()
        );
        assert_eq!(
            written(),
            json!({"settings": {"theme": {"bazel_colors": "bazel"}}}),
            "no name: an object"
        );
        std::fs::write(&path, "{}").unwrap();
        assert!(
            write(
                &path,
                &path,
                get("theme.color_depth"),
                Change::Set(json!(256))
            )
            .unwrap()
        );
        assert_eq!(
            written(),
            json!({"settings": {"theme": {"color_depth": 256}}}),
            "a number, in the theme object"
        );
        std::fs::write(
            &path,
            r#"{"settings": {"theme": {"bazel_colors": "bazel"}}}"#,
        )
        .unwrap();
        assert!(write(&path, &path, get("theme"), Change::Set(json!("ansi"))).unwrap());
        assert!(write(&path, &path, get("theme.bazel_colors"), Change::Unset).unwrap());
        assert_eq!(written(), json!({"settings": {"theme": "ansi"}}));
        assert!(
            write(
                &path,
                &path,
                get("theme.appearance"),
                Change::Set(json!("dark"))
            )
            .unwrap()
        );
        assert!(write(&path, &path, get("theme.name"), Change::Unset).unwrap());
        assert!(write(&path, &path, get("theme"), Change::Set(json!("mono"))).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\n  \"settings\": {\n    \"theme\": {\n      \"name\": \"mono\",\n      \"appearance\": \"dark\"\n    }\n  }\n}\n",
            "a name set again comes first"
        );
        assert!(write(&path, &path, get("theme"), Change::UnsetTheme).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
    }

    /// A list of the wrong shape is a source the reader ignores, so a
    /// command can tell it is set.
    #[test]
    fn a_list_of_the_wrong_shape_is_an_ignored_source() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        std::fs::write(&user, r#"{"settings": {"tips": {"silence": "x"}}}"#).unwrap();
        let var = |_: &str| None;
        let axl = crate::theme::AxlLayers::default();
        let cx = context(&user, &repo, &var, &axl);
        let (found, warnings) = sources(key("tips.silence").unwrap(), &cx);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0]["ignored"]
                .as_str()
                .unwrap()
                .contains("is \"x\", not a list of tip ids")
        );
        assert_eq!(warnings.len(), 1);
    }

    /// A theme value that is no name at all is left out by its reader, so
    /// the next source decides, not the default.
    #[test]
    fn a_theme_that_is_no_name_lets_the_next_decide() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        let var = |_: &str| None;
        let mut axl = crate::theme::AxlLayers::default();
        axl.repo.source = "/r/.aspect/config.axl ctx.theme".into();
        axl.repo.theme = Some(json!("ansi"));
        for text in [
            r#"{"settings": {"theme": 5}}"#,
            r#"{"settings": {"theme": {"name": 5}}}"#,
            r#"{"theme": "mono"}"#,
        ] {
            std::fs::write(&user, text).unwrap();
            let cx = context(&user, &repo, &var, &axl);
            let (found, _) = sources(key("theme").unwrap(), &cx);
            let used: Vec<&Value> = found
                .iter()
                .filter(|s| s.get("ignored").is_none())
                .collect();
            assert_eq!(used[0]["value"], "ansi", "{text}: {found:?}");
        }
    }
    /// `unset theme.name` removes the name alone, and `unset theme` (the
    /// whole theme) every field.
    #[test]
    fn unsetting_the_name_keeps_the_rest_of_the_theme() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let name = key("theme.name").unwrap();
        let written =
            || -> Value { serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap() };
        let both = r#"{"settings": {"theme": {"name": "ansi", "roles": {"error": 1}}}}"#;
        std::fs::write(&path, both).unwrap();
        assert!(write(&path, &path, name, Change::Unset).unwrap());
        assert_eq!(
            written(),
            json!({"settings": {"theme": {"roles": {"error": 1}}}})
        );
        assert!(
            !write(&path, &path, name, Change::Unset).unwrap(),
            "no name left to remove"
        );
        std::fs::write(&path, both).unwrap();
        assert!(write(&path, &path, name, Change::UnsetTheme).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n");
        for one in [
            r#"{"settings": {"theme": {"name": "ansi"}}}"#,
            r#"{"settings": {"theme": "ansi"}}"#,
        ] {
            std::fs::write(&path, one).unwrap();
            assert!(write(&path, &path, name, Change::Unset).unwrap());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}\n", "{one}");
        }
    }

    /// A non-name first source is passed over: the next name decides, and
    /// when that one cannot be had, the default does.
    #[test]
    fn a_bad_name_after_a_non_name_still_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        std::fs::write(&user, r#"{"settings": {"theme": {"name": 5}}}"#).unwrap();
        let var = |_: &str| None;
        let mut axl = crate::theme::AxlLayers::default();
        axl.user.source = "/h/.aspect/config.axl ctx.theme".into();
        axl.user.theme = Some(json!("bogus"));
        axl.repo.source = "/r/.aspect/config.axl ctx.theme".into();
        axl.repo.theme = Some(json!("ansi"));
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme").unwrap(), &cx);
        let used: Vec<&Value> = found
            .iter()
            .filter(|s| s.get("ignored").is_none())
            .collect();
        assert_eq!(used[0]["source"], "default", "{found:?}");
        let ignored = |i: usize| found[i]["ignored"].as_str().unwrap();
        assert!(
            ignored(0).starts_with("5 is not a theme or family name"),
            "{found:?}"
        );
        assert!(!ignored(0).contains("default"), "its own reason alone");
        assert!(ignored(1).ends_with("the default applies"));
        assert!(ignored(2).contains("below a theme name"));
    }
    /// A malformed list under `"settings"` is an ignored source; one at the
    /// top level is not read at all.
    #[test]
    fn a_malformed_list_is_an_ignored_source() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        let var = |_: &str| None;
        let axl = crate::theme::AxlLayers::default();
        for text in [
            r#"{"settings": {"tips": 5}}"#,
            r#"{"settings": {"tips": {"silence": 5}}}"#,
        ] {
            std::fs::write(&user, text).unwrap();
            let cx = context(&user, &repo, &var, &axl);
            let (found, _) = sources(key("tips.silence").unwrap(), &cx);
            assert!(found[0].get("ignored").is_some(), "{text}: {found:?}");
        }
        std::fs::write(&user, r#"{"tips": 5}"#).unwrap();
        let cx = context(&user, &repo, &var, &axl);
        let (found, warnings) = sources(key("tips.silence").unwrap(), &cx);
        assert!(
            found.is_empty() && warnings.is_empty(),
            "{found:?} {warnings:?}"
        );
    }
    /// A top-level copy of a setting is no source: settings are read under
    /// `"settings"` alone.
    #[test]
    fn a_top_level_copy_is_no_source() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        std::fs::write(
            &user,
            r#"{"editor": "zed", "tips": {"silence": ["old"]},
                "settings": {"console": {"editor": "none"}, "tips": {"silence": ["new"]}}}"#,
        )
        .unwrap();
        let var = |_: &str| None;
        let axl = crate::theme::AxlLayers::default();
        let cx = context(&user, &repo, &var, &axl);
        for (name, kept) in [
            ("console.editor", json!("none")),
            ("tips.silence", json!(["new"])),
        ] {
            let (found, _) = sources(key(name).unwrap(), &cx);
            let users: Vec<&Value> = found
                .iter()
                .filter(|s| s["source"] == "user_config")
                .collect();
            assert_eq!(users.len(), 1, "{found:?}");
            assert_eq!(users[0]["value"], kept, "{found:?}");
            assert!(users[0].get("top_level").is_none(), "{found:?}");
        }
    }

    #[test]
    fn color_depth_names_no_color_and_the_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        let axl = crate::theme::AxlLayers::default();
        let var = |name: &str| match name {
            "NO_COLOR" => Some("1".to_owned()),
            "COLORTERM" => Some("truecolor".to_owned()),
            _ => None,
        };
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        let named: Vec<(&str, &Value)> = found
            .iter()
            .map(|s| (s["name"].as_str().unwrap_or("default"), &s["value"]))
            .collect();
        assert_eq!(
            named,
            [("NO_COLOR", &json!(0)), ("default", &json!("auto"))],
            "colour off: no depth to give"
        );
        let var = |name: &str| match name {
            "COLORTERM" => Some("truecolor".to_owned()),
            "TERM" => Some("xterm".to_owned()),
            _ => None,
        };
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        assert_eq!(
            (&found[0]["name"], &found[0]["value"]),
            (&json!("COLORTERM"), &json!(24))
        );
        let var = |name: &str| match name {
            "CLICOLOR" => Some("0".to_owned()),
            "COLORTERM" => Some("yes".to_owned()),
            "TERM" => Some("xterm-256color".to_owned()),
            _ => None,
        };
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        let named: Vec<&str> = found
            .iter()
            .map(|s| s["name"].as_str().unwrap_or("default"))
            .collect();
        assert_eq!(named, ["CLICOLOR", "default"], "{found:?}");
        let var = |name: &str| match name {
            "CLICOLOR" => Some("0".to_owned()),
            "CLICOLOR_FORCE" => Some("1".to_owned()),
            "COLORTERM" => Some("yes".to_owned()),
            _ => None,
        };
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        let named: Vec<(&str, &Value)> = found
            .iter()
            .map(|s| (s["name"].as_str().unwrap_or("default"), &s["value"]))
            .collect();
        assert_eq!(
            named,
            [("TERM", &json!(256)), ("default", &json!("auto"))],
            "CLICOLOR_FORCE wins over CLICOLOR=0; with no TERM the depth is 256: {found:?}"
        );
    }

    /// `--repo` refuses a root that is either home, the account's under a
    /// `$HOME` set elsewhere too, and writes under any other root.
    #[test]
    fn repo_writes_no_home_directorys_file() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("scratch");
        let account = dir.path().join("account");
        let repo = dir.path().join("repo");
        for d in [&env, &account, &repo] {
            std::fs::create_dir_all(d).unwrap();
        }
        let homes = crate::project_root::Homes::of(Some(&env), &[&account]);
        let cwd = account.join("plain");
        for home in [&env, &account] {
            let err = repo_write_file(&cwd, home, &homes).unwrap_err();
            assert!(err.contains("is the home directory"), "{err}");
            assert!(err.contains(&home.display().to_string()), "{err}");
        }
        assert_eq!(
            repo_write_file(&cwd, &repo, &homes),
            Ok(repo.join(".aspect/config.json"))
        );
    }

    #[test]
    fn the_editors_named_are_the_link_formats() {
        let accepts = key("console.editor").unwrap().accepts();
        for (name, _, _) in bazel::console::links::LinkFormat::ALIASES {
            assert!(accepts.contains(name), "{name}: {accepts}");
        }
        assert!(!accepts.contains("{editors}"));
        let repo = key("console.editor").unwrap().repo_accepts();
        assert!(
            repo.starts_with("auto, none or an editor's name (vscode"),
            "{repo}"
        );
        assert!(!repo.contains("URL template"), "{repo}");
        let silence = key("tips.silence").unwrap();
        assert_eq!(silence.repo_accepts(), silence.accepts());
        for key in KEYS.iter().filter(|k| k.name != "console.editor") {
            assert_eq!(key.repo_accepts(), key.accepts(), "{}", key.name);
        }
    }

    #[test]
    fn the_theme_families_named_are_the_built_in_ones() {
        let accepts = key("theme.name").unwrap().accepts();
        for family in aspect_theme::FAMILIES {
            assert!(
                accepts.contains(&format!(" {family},")),
                "{family}: {accepts}"
            );
        }
        assert!(accepts.contains("christmas"), "{accepts}");
        assert!(!accepts.contains("{families}"));
    }

    /// No `TERM` is no colour on a terminal, as `crate::color` has it,
    /// unless `CLICOLOR` or `CI` is set.
    #[cfg(not(windows))]
    #[test]
    fn color_depth_with_no_term() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        let axl = crate::theme::AxlLayers::default();
        let var = |name: &str| (name == "COLORTERM").then(|| "truecolor".to_owned());
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        assert_eq!(
            (&found[0]["name"], &found[0]["value"]),
            (&json!("TERM"), &json!(0))
        );
        assert_eq!(found[0]["absent"], true, "{found:?}");
        let var = |name: &str| match name {
            "COLORTERM" => Some("truecolor".to_owned()),
            "CI" => Some("true".to_owned()),
            _ => None,
        };
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        assert_eq!(found[0]["value"], json!(24), "{found:?}");
        assert!(
            found[0].get("absent").is_none(),
            "COLORTERM decides: {found:?}"
        );
        for term in [None, Some("")] {
            let var = |name: &str| match name {
                "CI" => Some("true".to_owned()),
                "TERM" => term.map(str::to_owned),
                _ => None,
            };
            let cx = context(&user, &repo, &var, &axl);
            let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
            assert_eq!(found[0]["absent"], true, "TERM {term:?}: {found:?}");
        }
        let var = |name: &str| match name {
            "CI" => Some("true".to_owned()),
            "TERM" => Some("xterm".to_owned()),
            _ => None,
        };
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        assert!(found[0].get("absent").is_none(), "{found:?}");
        let var = |name: &str| (name == "CI").then(|| "true".to_owned());
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        assert_eq!(
            (&found[0]["name"], &found[0]["value"]),
            (&json!("TERM"), &json!(256)),
            "colour on with no TERM or COLORTERM: {found:?}"
        );
        let var = |name: &str| match name {
            "CI" => Some("0".to_owned()),
            "TERM" => Some("dumb".to_owned()),
            _ => None,
        };
        let cx = context(&user, &repo, &var, &axl);
        let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
        assert_eq!(
            (&found[0]["name"], &found[0]["value"]),
            (&json!("TERM"), &json!(0)),
            "CI=0 is not CI: {found:?}"
        );
    }

    /// `unset theme.name` keeps the theme's other keys in their order.
    #[test]
    fn unsetting_a_theme_keeps_the_selections_key_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"settings": {"theme": {"name": "ansi", "roles": {"error": 1}, "appearance": "dark", "bazel_colors": "bazel"}}}"#,
        )
        .unwrap();
        assert!(write(&path, &path, key("theme.name").unwrap(), Change::Unset).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        let roles = text.find("roles").unwrap();
        let appearance = text.find("appearance").unwrap();
        let bazel = text.find("bazel_colors").unwrap();
        assert!(roles < appearance && appearance < bazel, "{text}");
        assert!(!text.contains("name"), "{text}");
    }

    /// A file's `auto` leaves the depth to the terminal; `TERM=dumb` turns
    /// colour off unless `CLICOLOR` or `CI` is set.
    #[test]
    fn color_depth_auto_defers_and_a_dumb_terminal_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        std::fs::write(&user, r#"{"settings": {"theme": {"color_depth": "auto"}}}"#).unwrap();
        let axl = crate::theme::AxlLayers::default();
        let used = |var: &dyn Fn(&str) -> Option<String>| {
            let cx = context(&user, &repo, var, &axl);
            let (found, _) = sources(key("theme.color_depth").unwrap(), &cx);
            found
        };
        let found = used(&|name| (name == "TERM").then(|| "xterm-256color".to_owned()));
        assert_eq!(found[0]["source"], "user_config");
        assert_eq!(found[0]["defers"], "the terminal decides");
        assert!(found[0].get("ignored").is_none(), "{found:?}");
        assert_eq!(
            (&found[1]["name"], &found[1]["value"]),
            (&json!("TERM"), &json!(256))
        );
        let found = used(&|name| (name == "TERM").then(|| "dumb".to_owned()));
        assert_eq!(
            (&found[0]["name"], &found[0]["value"]),
            (&json!("TERM"), &json!(0))
        );
        assert_eq!(
            found.len(),
            3,
            "off, the file's auto, the default: {found:?}"
        );
        for extra in ["CLICOLOR", "CI"] {
            let found = used(&|name| match name {
                "TERM" => Some("dumb".to_owned()),
                n if n == extra => Some("1".to_owned()),
                _ => None,
            });
            assert_ne!(found[0]["value"], json!(0), "{extra}: {found:?}");
        }
    }
}
