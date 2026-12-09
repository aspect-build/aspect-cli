//! `config.json`: the user's `~/.aspect/config.json` and a repository's
//! `.aspect/config.json`, each read once per run and kept ([`snapshot`]:
//! an empty file is `{}`).
//!
//! Both files hold `deployments` at the top level (see
//! `crate::engine::aspect::auth`, which merges the two), and settings
//! (`crate::settings`) under a top-level `"settings"` object, grouped by
//! what they set:
//!
//! ```json
//! {"deployments": [...], "settings": {
//!   "console": {"tui": "auto", "editor": "zed"},
//!   "theme": "colorblind",
//!   "themes": {...},
//!   "tips": {"silence": ["x"]}}}
//! ```
//!
//! `"theme"` is a name, shorthand for `{"name": ...}`, or that object with
//! any of `appearance`, `bazel_colors`, `color_depth` and `roles`, or a
//! theme written in place (`extends` or `family`) ([`theme_field`]).
//! Settings are read from `"settings"` alone ([`setting`]); any other
//! top-level key but `deployments` is unknown and ignored. Both files hold
//! `console.editor`: what a link to a file opens ([`editor`]), the
//! repository's a team's default that the user's overrides (see
//! `crate::out::config_link_format`), and `tips.silence`, unioned (see
//! `crate::user_config`). Only the user's file holds the theme
//! ([`theme`]): what a user's terminal looks like is theirs, and
//! `console.tui` ([`tui_mode`]): whether the terminal UI, the full screen
//! that runs tasks, opens for a command. A file that is not a JSON object
//! is one warning however many of its keys are read ([`not_yet_warned`]).
//!
//! A file is read the first time a run asks for it, and every reader after
//! that gets the same snapshot, so a run reads each file once and its
//! readers agree. The loader prints nothing (the theme's resolution reads
//! the file, so a warning printed from here would ask for the theme while
//! it is being resolved). So a long-running process, the terminal UI or a
//! `--watch` session, does not see an edit made to the file by hand until
//! it restarts. Its own writes it does see: the locked writer
//! (`crate::user_config`) reads the file from disk under the lock, never
//! the snapshot, and puts what it wrote in the snapshot
//! ([`replace_snapshot`]); a write through `std.fs` drops the file's
//! snapshot ([`forget`]), so the next read is from disk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A `config.json`'s top-level object, as [`snapshot`] gives it.
pub(crate) type Object = serde_json::Map<String, serde_json::Value>;

/// `~/.aspect/config.json`.
pub(crate) fn user_path() -> anyhow::Result<PathBuf> {
    let home =
        dirs::home_dir().ok_or_else(|| anyhow::anyhow!("unable to determine home directory"))?;
    Ok(home.join(".aspect").join("config.json"))
}

/// A repository's `.aspect/config.json`: under the task's resolved root, else
/// the root found from the working directory; `None` outside a repository.
pub(crate) fn repo_path() -> Option<PathBuf> {
    let root = match crate::engine::store::resolved_aspect_root() {
        Some(root) => root.to_path_buf(),
        None => crate::project_root::aspect_root_from_cwd()?,
    };
    Some(
        root.join(crate::project_root::DOT_ASPECT_FOLDER)
            .join("config.json"),
    )
}

/// The text of the `config.json` at `path`, `None` when there is no such file.
fn read(path: &Path) -> anyhow::Result<Option<String>> {
    #[cfg(test)]
    tests::count_read(path);
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("failed to read {}: {}", path.display(), e)),
    }
}

/// What [`snapshot`] keeps of each file, by the path it was asked for.
static SNAPSHOTS: Mutex<Option<HashMap<PathBuf, Result<Option<Object>, String>>>> =
    Mutex::new(None);

/// The top-level object of the `config.json` at `path`, as this run first
/// read it ([`load`]); see the module docs for when it is read again.
pub(crate) fn snapshot(path: &Path) -> Result<Option<Object>, String> {
    if !caching() {
        return load(path);
    }
    let mut snapshots = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner());
    snapshots
        .get_or_insert_with(HashMap::new)
        .entry(path.to_path_buf())
        .or_insert_with(|| load(path))
        .clone()
}

/// Make `object` the snapshot of the `config.json` at `path`: what a
/// writer just wrote there.
pub(crate) fn replace_snapshot(path: &Path, object: &Object) {
    let mut snapshots = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(snapshots) = snapshots.as_mut() {
        snapshots.insert(path.to_path_buf(), Ok(Some(object.clone())));
    }
}

/// Drop the snapshot of `path`, if any, so the next reader reads it from
/// disk: for a write this process made to it some other way.
pub(crate) fn forget(path: &Path) {
    let mut snapshots = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(snapshots) = snapshots.as_mut() {
        snapshots.remove(path);
    }
}

/// Whether [`snapshot`] keeps what it reads: always, but in this crate's
/// own tests only where a test asks ([`tests::caching_on`]), as most of
/// them rewrite one file between reads.
fn caching() -> bool {
    #[cfg(test)]
    return tests::CACHING.with(|c| c.get());
    #[cfg(not(test))]
    true
}

/// The top-level object of the `config.json` at `path`, read from disk now:
/// `None` when there is no such file, empty for a file of only whitespace.
/// Else why not, naming the file and no key, so every reader of the file
/// words it alike: it cannot be read, is not JSON (saying so when it starts
/// with a byte order mark or holds a comment, which JSON allows neither),
/// or is not an object. Readers go through [`snapshot`]; a writer reads
/// with this, under its lock.
pub(crate) fn load(path: &Path) -> Result<Option<Object>, String> {
    let Some(text) = read(path).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        return Ok(Some(serde_json::Map::new()));
    }
    match serde_json::from_str(&text) {
        Ok(serde_json::Value::Object(object)) => Ok(Some(object)),
        Ok(_) => Err(format!("{} is not a JSON object", path.display())),
        Err(e) => {
            let why = if text.starts_with('\u{feff}') {
                " (it starts with a byte order mark, which JSON does not allow)"
            } else if text.lines().any(|l| {
                let l = l.trim_start();
                l.starts_with("//") || l.starts_with("/*")
            }) {
                " (it holds a comment, which JSON does not allow)"
            } else {
                ""
            };
            Err(format!("failed to parse {}{why}: {e}", path.display()))
        }
    }
}

/// Whether `warning` is new to this process, so each shows once however
/// many readers meet it.
pub(crate) fn not_yet_warned(warning: &str) -> bool {
    static SEEN: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
        std::sync::Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.get_or_insert_with(Default::default)
        .insert(warning.to_owned())
}

/// The names an earlier build gave settings, each with the setting it is
/// now, for a "did you mean" when one is typed as a key.
const RENAMED: [(&str, &str); 7] = [
    ("editor", "console.editor"),
    ("tui", "console.tui"),
    ("appearance", "theme.appearance"),
    ("color_depth", "theme.color_depth"),
    ("bazel", "theme.bazel_colors"),
    ("bazel_colors", "theme.bazel_colors"),
    ("tips", "tips.silence"),
];

/// The setting an earlier build called `old` (`editor` is
/// `console.editor`), if it is one.
pub(crate) fn renamed(old: &str) -> Option<&'static str> {
    RENAMED.iter().find(|(o, _)| *o == old).map(|(_, new)| *new)
}

/// `path` with the home directory written `~`, as a person reads it.
pub(crate) fn tilde(path: &Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// `key`, dotted, as a reader names it in a warning:
/// `"settings"."tips"."silence"`.
pub(crate) fn spelled(key: &str) -> String {
    aspect_theme::spelled_setting(key)
}

/// The `"settings"` object of `object`, `None` when it has none, else why
/// it cannot be read.
pub(crate) fn settings_object(object: &Object) -> Result<Option<&Object>, String> {
    match object.get("settings") {
        None => Ok(None),
        Some(serde_json::Value::Object(settings)) => Ok(Some(settings)),
        Some(other) => Err(format!("\"settings\" must be an object, got {other}")),
    }
}

/// The setting `key` (dotted, `tips.silence`) under `"settings"` in a
/// `config.json`'s top-level `object`: `None` when it is not there, else
/// what is wrong with the shape on the way (no file named): `"settings"`
/// or a step of `key` that is not an object. A `theme.*` key is read with
/// [`theme_field`].
pub(crate) fn setting<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<Option<&'a serde_json::Value>, String> {
    let Some(settings) = settings_object(object)? else {
        return Ok(None);
    };
    let parts: Vec<&str> = key.split('.').collect();
    let mut here = settings;
    for (i, part) in parts.iter().enumerate() {
        let Some(value) = here.get(*part) else {
            return Ok(None);
        };
        if i + 1 == parts.len() {
            return Ok(Some(value));
        }
        let serde_json::Value::Object(next) = value else {
            return Err(format!(
                "{} must be an object, got {value}",
                spelled(&parts[..=i].join("."))
            ));
        };
        here = next;
    }
    Ok(None)
}

/// Whether a `theme` object is a theme written in place (`extends` or
/// `family`), rather than a selection of one
/// (`aspect_theme::Layer::from_config_json`).
pub(crate) fn is_inline_theme(theme: &serde_json::Map<String, serde_json::Value>) -> bool {
    theme.contains_key("extends") || theme.contains_key("family")
}

/// The theme's `field` (`name`, `appearance`, `bazel_colors`,
/// `color_depth`, `roles`) in `object`: a string `"theme"` is its `name`,
/// a selection object holds each field, and a theme written in place is
/// its `name` whole. `None` when unset, else why `"theme"` cannot be read.
pub(crate) fn theme_field(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> Result<Option<serde_json::Value>, String> {
    Ok(match setting(object, "theme")? {
        None => None,
        Some(serde_json::Value::String(name)) => {
            (field == "name").then(|| serde_json::Value::String(name.clone()))
        }
        Some(serde_json::Value::Object(theme)) if is_inline_theme(theme) => {
            (field == "name").then(|| serde_json::Value::Object(theme.clone()))
        }
        Some(serde_json::Value::Object(theme)) => theme.get(field).cloned(),
        Some(other) => {
            return Err(format!(
                "{} must be a theme name or an object, got {other}",
                spelled("theme")
            ));
        }
    })
}

/// When the terminal UI, the full screen that runs tasks as its children,
/// opens for a command: the user's `console.tui` setting ([`tui_mode`]). A
/// bare `aspect` on a terminal opens it either way, and `--tui` or
/// `--tui=false` decides for one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMode {
    /// A command runs plainly unless `--tui`: the default.
    Off,
    /// A command that keeps history opens it too, on a terminal it can
    /// take, unless `--tui=false`.
    Auto,
}

/// `console.tui`'s value: `off` or `auto`, else why not.
pub(crate) fn parse_tui(value: &serde_json::Value) -> Result<TuiMode, String> {
    match value.as_str() {
        Some("off") => Ok(TuiMode::Off),
        Some("auto") => Ok(TuiMode::Auto),
        _ => Err(format!("got {value}")),
    }
}

/// The user's `console.tui` setting ([`TuiMode`]), `Off` when it is not set or the file
/// cannot be read (its own readers say what is wrong with it). Any other
/// value is warned about once and means `Off`. Read from the user's file
/// alone: whether a screen takes their terminal is theirs.
pub fn tui_mode() -> TuiMode {
    let path = match user_path() {
        Ok(path) => path,
        Err(_) => return TuiMode::Off,
    };
    let (mode, warning) = tui_mode_at(&path);
    if let Some(warning) = warning
        && not_yet_warned(&warning)
    {
        crate::diag::warn(&warning);
    }
    mode
}

/// [`tui_mode`] for the `config.json` at `path`, and what is wrong with
/// its `console.tui` (or what holds it), if anything.
fn tui_mode_at(path: &Path) -> (TuiMode, Option<String>) {
    let Some(json) = snapshot(path).ok().flatten() else {
        return (TuiMode::Off, None);
    };
    let found = match setting(&json, "console.tui") {
        Ok(found) => found,
        Err(e) => {
            return (
                TuiMode::Off,
                Some(format!("{} {e}; ignoring it", path.display())),
            );
        }
    };
    match found {
        None => (TuiMode::Off, None),
        Some(value) => match parse_tui(value) {
            Ok(mode) => (mode, None),
            Err(_) => (
                TuiMode::Off,
                Some(format!(
                    "{} {} must be \"off\" or \"auto\", got {value}; using \"off\"",
                    path.display(),
                    spelled("console.tui")
                )),
            ),
        },
    }
}

/// The `console.editor` setting of the `config.json` at `path`, as a
/// string: `None` when the file or the key is missing, else an error naming
/// the file: the file's own ([`snapshot`]), a step on the way that is not an
/// object, or a value that is not a string.
pub(crate) fn editor(path: &Path) -> Result<Option<String>, String> {
    let Some(json) = snapshot(path)? else {
        return Ok(None);
    };
    match setting(&json, "console.editor").map_err(|e| format!("{} {e}", path.display()))? {
        None => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        Some(other) => Err(format!(
            "{} {} must be a string, got {other}",
            path.display(),
            spelled("console.editor")
        )),
    }
}

/// The theme settings of the user's `config.json`, as written; see
/// `crate::theme` for what each means. `theme` is `"theme"` as
/// `aspect_theme::Layer::from_config_json` takes it: a name, a selection
/// (`color_depth` taken out of it), or a theme written in place.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ThemeKeys {
    pub theme: Option<serde_json::Value>,
    pub themes: std::collections::BTreeMap<String, serde_json::Value>,
    pub color_depth: Option<serde_json::Value>,
    /// What was wrong with a key that was dropped, the rest kept.
    pub warnings: Vec<String>,
}

/// The `theme` and `themes` settings of the `config.json` at `path`: empty
/// when the file or a key is missing, else the file's own error
/// ([`snapshot`]) or that its `"settings"` is not an object. A `themes` that
/// is not an object, or a `"theme"` that is neither a name nor an object,
/// is left out with a warning in [`ThemeKeys::warnings`], the rest kept.
pub(crate) fn theme(path: &Path) -> Result<ThemeKeys, String> {
    let Some(json) = snapshot(path)? else {
        return Ok(ThemeKeys::default());
    };
    settings_object(&json).map_err(|e| format!("{} {e}", path.display()))?;
    let shown = tilde(path);
    let mut warnings = Vec::new();
    let themes = match setting(&json, "themes").ok().flatten() {
        None => Default::default(),
        Some(serde_json::Value::Object(map)) => map.clone().into_iter().collect(),
        Some(other) => {
            warnings.push(format!(
                "{shown} {}: {other} is not an object of themes by name; ignoring it",
                spelled("themes")
            ));
            Default::default()
        }
    };
    let (theme, color_depth) = match setting(&json, "theme").ok().flatten() {
        None => (None, None),
        Some(serde_json::Value::Object(theme)) if !is_inline_theme(theme) => {
            let mut selection = theme.clone();
            let depth = selection.shift_remove("color_depth");
            (Some(serde_json::Value::Object(selection)), depth)
        }
        Some(value @ (serde_json::Value::String(_) | serde_json::Value::Object(_))) => {
            (Some(value.clone()), None)
        }
        Some(other) => {
            warnings.push(format!(
                "{shown} {}: {other} is neither a theme name nor an object; ignoring it",
                spelled("theme")
            ));
            (None, None)
        }
    };
    Ok(ThemeKeys {
        warnings,
        theme,
        themes,
        color_depth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// Whether [`snapshot`] keeps what it reads on this test's thread.
        pub(super) static CACHING: Cell<bool> = const { Cell::new(false) };
    }

    /// How many times each file was read from disk, for the tests that
    /// count.
    static READS: Mutex<Option<HashMap<PathBuf, usize>>> = Mutex::new(None);

    pub(super) fn count_read(path: &Path) {
        let mut reads = READS.lock().unwrap_or_else(|e| e.into_inner());
        *reads
            .get_or_insert_with(HashMap::new)
            .entry(path.to_path_buf())
            .or_default() += 1;
    }

    pub(crate) fn reads(path: &Path) -> usize {
        let reads = READS.lock().unwrap_or_else(|e| e.into_inner());
        reads
            .as_ref()
            .and_then(|r| r.get(path).copied())
            .unwrap_or(0)
    }

    /// Keep snapshots on this test's thread, as a run does.
    pub(crate) fn caching_on() {
        CACHING.with(|c| c.set(true));
    }

    fn tui_file(path: &Path, value: &str) {
        std::fs::write(
            path,
            format!(r#"{{"settings": {{"console": {{"tui": {value}}}}}}}"#),
        )
        .unwrap();
    }

    #[test]
    fn tui_mode_reads_off_or_auto() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(tui_mode_at(&path), (TuiMode::Off, None), "no file");
        std::fs::write(&path, r#"{"settings": {"console": {"editor": "zed"}}}"#).unwrap();
        assert_eq!(tui_mode_at(&path), (TuiMode::Off, None), "no key");
        for (text, mode) in [("off", TuiMode::Off), ("auto", TuiMode::Auto)] {
            tui_file(&path, &format!("{text:?}"));
            assert_eq!(tui_mode_at(&path), (mode, None), "{text}");
        }
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(
            tui_mode_at(&path),
            (TuiMode::Off, None),
            "a broken file means off, its own readers saying why"
        );
        for wrong in [r#""always""#, r#""never""#, "false", r#""Auto""#, "null"] {
            tui_file(&path, wrong);
            let (mode, warning) = tui_mode_at(&path);
            assert_eq!(mode, TuiMode::Off, "{wrong}");
            assert!(
                warning.is_some_and(
                    |w| w.contains(r#""settings"."console"."tui" must be "off" or "auto""#)
                ),
                "{wrong}"
            );
        }
    }

    /// Settings are read from `"settings"` alone: a top-level copy is an
    /// unknown key.
    #[test]
    fn the_top_level_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"editor": "zed", "tui": "auto", "theme": "ansi", "themes": {"x": {}}}"#,
        )
        .unwrap();
        assert_eq!(editor(&path), Ok(None));
        assert_eq!(tui_mode_at(&path), (TuiMode::Off, None));
        assert_eq!(theme(&path), Ok(ThemeKeys::default()));
    }

    #[test]
    fn editor_reads_the_key_and_reports_a_missing_file_or_key_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(editor(&path), Ok(None), "missing file");
        std::fs::write(&path, r#"{"deployments": []}"#).unwrap();
        assert_eq!(editor(&path), Ok(None), "missing key");
        std::fs::write(
            &path,
            r#"{"settings": {"console": {"editor": "zed"}}, "deployments": []}"#,
        )
        .unwrap();
        assert_eq!(editor(&path), Ok(Some("zed".into())));
    }

    #[test]
    fn editor_refuses_a_non_string_or_malformed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"settings": {"console": {"editor": 1}}}"#).unwrap();
        let err = editor(&path).unwrap_err();
        assert!(
            err.contains(r#""settings"."console"."editor" must be a string"#),
            "{err}"
        );
        assert!(err.contains(&path.display().to_string()), "{err}");
        std::fs::write(&path, r#"{"settings": {"console": 1}}"#).unwrap();
        let err = editor(&path).unwrap_err();
        assert!(
            err.contains(r#""settings"."console" must be an object"#),
            "{err}"
        );
        std::fs::write(&path, "{").unwrap();
        let err = editor(&path).unwrap_err();
        assert!(err.starts_with("failed to parse"), "{err}");
        for root in ["[]", r#""zed""#, "null"] {
            std::fs::write(&path, root).unwrap();
            let err = editor(&path).unwrap_err();
            assert!(err.contains("is not a JSON object"), "{root}: {err}");
        }
    }

    #[test]
    fn load_reads_an_empty_file_as_empty_and_says_why_a_file_is_not_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(load(&path), Ok(None), "missing file");
        for empty in ["", "  \n\t"] {
            std::fs::write(&path, empty).unwrap();
            assert_eq!(load(&path), Ok(Some(Default::default())), "{empty:?}");
        }
        std::fs::write(&path, "\u{feff}{}").unwrap();
        let err = load(&path).unwrap_err();
        assert!(err.contains("byte order mark"), "{err}");
        std::fs::write(&path, "{\n  // mine\n  \"deployments\": {}\n}").unwrap();
        let err = load(&path).unwrap_err();
        assert!(err.contains("holds a comment"), "{err}");
        std::fs::write(&path, r#"{"x": "https://x"}"#).unwrap();
        assert!(load(&path).is_ok(), "a URL is no comment");
        std::fs::write(&path, "{").unwrap();
        let err = load(&path).unwrap_err();
        assert!(
            !err.contains("comment") && !err.contains("byte order"),
            "{err}"
        );
        assert!(err.contains(&path.display().to_string()), "{err}");
    }

    #[test]
    fn not_yet_warned_is_once_per_warning() {
        assert!(not_yet_warned("config_json test warning a"));
        assert!(!not_yet_warned("config_json test warning a"));
        assert!(not_yet_warned("config_json test warning b"));
    }

    /// Every reader of a file shares one read of it a run: the file is
    /// read once, and an edit by hand is not seen until a write of this
    /// process's own, which every reader sees at once.
    #[test]
    fn a_run_reads_each_file_once_and_sees_its_own_writes() {
        caching_on();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"settings": {"console": {"editor": "zed", "tui": "auto"}, "theme": "ansi"}}"#,
        )
        .unwrap();
        assert_eq!(editor(&path), Ok(Some("zed".into())));
        assert_eq!(tui_mode_at(&path), (TuiMode::Auto, None));
        assert_eq!(theme(&path).unwrap().theme, Some(serde_json::json!("ansi")));
        assert!(crate::user_config::tips_silence(&path).is_ok());
        assert_eq!(reads(&path), 1, "one read for every reader");
        std::fs::write(&path, r#"{"settings": {"console": {"editor": "cursor"}}}"#).unwrap();
        assert_eq!(editor(&path), Ok(Some("zed".into())), "a hand edit unseen");
        assert!(
            crate::user_config::update_setting(&path, &path, "console.editor", |_| {
                Ok(Some("vscode".into()))
            })
            .unwrap()
        );
        assert_eq!(
            editor(&path),
            Ok(Some("vscode".into())),
            "its own write seen"
        );
        assert_eq!(
            tui_mode_at(&path),
            (TuiMode::Off, None),
            "the writer read the file from disk, the hand edit included"
        );
        assert_eq!(reads(&path), 2, "the snapshot, and the writer's own read");
        forget(&path);
        assert_eq!(editor(&path), Ok(Some("vscode".into())));
        assert_eq!(reads(&path), 3, "read again once forgotten");
    }

    #[test]
    fn theme_reads_a_name_or_a_selection_and_the_themes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(theme(&path), Ok(ThemeKeys::default()), "missing file");
        std::fs::write(
            &path,
            r#"{"deployments": [], "settings": {"theme": "colorblind",
                "themes": {"mine-dark": {"extends": "aspect-dark"}}}}"#,
        )
        .unwrap();
        let keys = theme(&path).unwrap();
        assert_eq!(keys.theme, Some(serde_json::json!("colorblind")));
        assert_eq!(keys.themes.keys().collect::<Vec<_>>(), ["mine-dark"]);
        assert_eq!(keys.color_depth, None);
        std::fs::write(
            &path,
            r#"{"settings": {"theme": {"name": "ansi", "appearance": "light",
                "bazel_colors": "bazel", "color_depth": 16}}}"#,
        )
        .unwrap();
        let keys = theme(&path).unwrap();
        assert_eq!(
            keys.theme,
            Some(
                serde_json::json!({"name": "ansi", "appearance": "light", "bazel_colors": "bazel"})
            ),
            "color_depth taken out"
        );
        assert_eq!(keys.color_depth, Some(serde_json::json!(16)));
        std::fs::write(&path, "[]").unwrap();
        assert!(theme(&path).unwrap_err().contains("is not a JSON object"));
        std::fs::write(&path, r#"{"settings": {"themes": [], "theme": "ansi"}}"#).unwrap();
        let keys = theme(&path).unwrap();
        assert!(
            keys.warnings[0].contains(r#""settings"."themes": [] is not an object of themes"#),
            "{keys:?}"
        );
        assert!(keys.themes.is_empty());
        assert_eq!(keys.theme, Some(serde_json::json!("ansi")), "the rest kept");
        std::fs::write(&path, r#"{"settings": {"theme": 5}}"#).unwrap();
        let keys = theme(&path).unwrap();
        assert_eq!(keys.theme, None);
        assert!(keys.warnings[0].contains("5 is neither a theme name nor an object"));
        std::fs::write(&path, r#"{"settings": 1}"#).unwrap();
        assert!(
            theme(&path)
                .unwrap_err()
                .contains(r#""settings" must be an object"#)
        );
        std::fs::write(&path, "{").unwrap();
        assert_eq!(theme(&path).unwrap_err(), load(&path).unwrap_err());
        std::fs::write(&path, " \n").unwrap();
        assert_eq!(theme(&path), Ok(ThemeKeys::default()), "only whitespace");
    }

    #[test]
    fn a_theme_field_reads_the_shorthand_a_selection_or_a_theme_in_place() {
        let object = |text: &str| match serde_json::from_str(text).unwrap() {
            serde_json::Value::Object(o) => o,
            _ => unreachable!(),
        };
        let name = object(r#"{"settings": {"theme": "ansi"}}"#);
        assert_eq!(
            theme_field(&name, "name"),
            Ok(Some(serde_json::json!("ansi")))
        );
        assert_eq!(theme_field(&name, "appearance"), Ok(None));
        let selection =
            object(r#"{"settings": {"theme": {"name": "ansi", "appearance": "dark"}}}"#);
        assert_eq!(
            theme_field(&selection, "appearance"),
            Ok(Some(serde_json::json!("dark")))
        );
        let inline = object(r#"{"settings": {"theme": {"extends": "aspect-dark"}}}"#);
        assert_eq!(
            theme_field(&inline, "name"),
            Ok(Some(serde_json::json!({"extends": "aspect-dark"})))
        );
        assert_eq!(theme_field(&inline, "appearance"), Ok(None));
        let bad = object(r#"{"settings": {"theme": 5}}"#);
        assert!(
            theme_field(&bad, "name")
                .unwrap_err()
                .contains("must be a theme name")
        );
        let nested = object(r#"{"settings": {"tips": 1}}"#);
        assert_eq!(
            setting(&nested, "tips.silence"),
            Err(r#""settings"."tips" must be an object, got 1"#.into())
        );
    }
}
