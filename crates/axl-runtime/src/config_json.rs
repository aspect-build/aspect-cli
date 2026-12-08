//! `config.json`: the user's `~/.aspect/config.json` and a repository's
//! `.aspect/config.json`, read as JSON ([`object`]: an empty file is `{}`).
//!
//! Both files hold `deployments` (see `crate::engine::aspect::auth`, which
//! merges the two) and `editor`: what a link to a file opens ([`editor`]), the
//! repository's a team's default that the user's overrides (see
//! `crate::out::config_link_format`). Both hold `tips` too, unioned (see
//! `crate::user_config`, which also writes the user's file). Only the user's
//! file holds the colour keys ([`theme`]): what a user's terminal looks like
//! is theirs, and `tui` ([`tui_mode`]): whether the terminal UI, the
//! full screen that runs tasks, opens for a command. A file that is not a
//! JSON object is one warning however many of its keys are read
//! ([`first_time`]).

use std::path::{Path, PathBuf};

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
pub(crate) fn read(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("failed to read {}: {}", path.display(), e)),
    }
}

/// The top-level object of the `config.json` at `path`: `None` when there is
/// no such file, empty for a file of only whitespace. Else why not, naming
/// the file and no key, so every reader of the file words it alike: it cannot
/// be read, is not JSON (saying so when it starts with a byte order mark or
/// holds a comment, which JSON allows neither), or is not an object.
pub(crate) fn object(
    path: &Path,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, String> {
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

/// The warnings this process has shown ([`first_time`]).
static SEEN: std::sync::Mutex<Option<std::collections::HashSet<String>>> =
    std::sync::Mutex::new(None);

/// Whether `warning` is new to this process, so each shows once however
/// many readers meet it.
pub(crate) fn first_time(warning: &str) -> bool {
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.get_or_insert_with(Default::default)
        .insert(warning.to_owned())
}

/// Whether this process has shown `warning` ([`first_time`]).
pub(crate) fn shown(warning: &str) -> bool {
    let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.as_ref().is_some_and(|seen| seen.contains(warning))
}

/// When the terminal UI, the full screen that runs tasks as its children,
/// opens for a command: the user's `config.json` `"tui"` ([`tui_mode`]). A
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

/// The user's `"tui"` ([`TuiMode`]), `Off` when it is not set or the file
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
        && first_time(&warning)
    {
        crate::diag::warn(&warning);
    }
    mode
}

/// [`tui_mode`] for the `config.json` at `path`, and what is wrong with
/// its `tui`, if anything.
fn tui_mode_at(path: &Path) -> (TuiMode, Option<String>) {
    let value = object(path)
        .ok()
        .flatten()
        .and_then(|json| json.get("tui").cloned());
    match value.as_ref().map(|v| v.as_str()) {
        None => (TuiMode::Off, None),
        Some(Some("off")) => (TuiMode::Off, None),
        Some(Some("auto")) => (TuiMode::Auto, None),
        Some(_) => (
            TuiMode::Off,
            Some(format!(
                "{} \"tui\" must be \"off\" or \"auto\", got {}; using \"off\"",
                path.display(),
                value.unwrap_or_default()
            )),
        ),
    }
}

/// The top-level `editor` string of the `config.json` at `path`: `None` when
/// the file or the key is missing, else an error naming the file: the
/// file's own ([`object`]), or that the value is not a string.
pub(crate) fn editor(path: &Path) -> Result<Option<String>, String> {
    let Some(json) = object(path)? else {
        return Ok(None);
    };
    match json.get("editor") {
        None => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        Some(other) => Err(format!(
            "{} \"editor\" must be a string, got {other}",
            path.display()
        )),
    }
}

/// The colour keys of the user's `config.json`, as written; see
/// `crate::theme` for what each means.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ThemeKeys {
    pub theme: Option<serde_json::Value>,
    pub appearance: Option<serde_json::Value>,
    pub themes: std::collections::BTreeMap<String, serde_json::Value>,
    pub bazel: Option<serde_json::Value>,
    pub color_depth: Option<serde_json::Value>,
    /// What was wrong with a key that was dropped, the rest kept.
    pub warnings: Vec<String>,
}

/// The top-level `theme`, `appearance`, `themes`, `bazel` and `color_depth`
/// of the `config.json` at `path`: empty when the file or a key is missing,
/// else the file's own error ([`object`]). A `themes` that is not an object
/// is left out with a warning in [`ThemeKeys::warnings`], the other keys
/// kept.
pub(crate) fn theme(path: &Path) -> Result<ThemeKeys, String> {
    let Some(mut json) = object(path)? else {
        return Ok(ThemeKeys::default());
    };
    let mut take = |key: &str| json.remove(key);
    let mut warnings = Vec::new();
    let themes = match take("themes") {
        None => Default::default(),
        Some(serde_json::Value::Object(map)) => map.into_iter().collect(),
        Some(other) => {
            warnings.push(format!(
                "{} \"themes\" must be an object of themes by name, got {other}; ignoring it",
                path.display()
            ));
            Default::default()
        }
    };
    Ok(ThemeKeys {
        warnings,
        theme: take("theme"),
        appearance: take("appearance"),
        themes,
        bazel: take("bazel"),
        color_depth: take("color_depth"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_mode_reads_off_or_auto() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(tui_mode_at(&path), (TuiMode::Off, None), "no file");
        std::fs::write(&path, r#"{"editor": "zed"}"#).unwrap();
        assert_eq!(tui_mode_at(&path), (TuiMode::Off, None), "no key");
        for (text, mode) in [("off", TuiMode::Off), ("auto", TuiMode::Auto)] {
            std::fs::write(&path, format!(r#"{{"tui": "{text}"}}"#)).unwrap();
            assert_eq!(tui_mode_at(&path), (mode, None), "{text}");
        }
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(
            tui_mode_at(&path),
            (TuiMode::Off, None),
            "a broken file means off, its own readers saying why"
        );
        for wrong in [
            r#"{"tui": "always"}"#,
            r#"{"tui": "never"}"#,
            r#"{"tui": false}"#,
            r#"{"tui": "Auto"}"#,
            r#"{"tui": null}"#,
        ] {
            std::fs::write(&path, wrong).unwrap();
            let (mode, warning) = tui_mode_at(&path);
            assert_eq!(mode, TuiMode::Off, "{wrong}");
            assert!(
                warning.is_some_and(|w| w.contains(r#""tui" must be "off" or "auto""#)),
                "{wrong}"
            );
        }
    }

    #[test]
    fn editor_reads_the_key_and_reports_a_missing_file_or_key_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(editor(&path), Ok(None), "missing file");
        std::fs::write(&path, r#"{"deployments": []}"#).unwrap();
        assert_eq!(editor(&path), Ok(None), "missing key");
        std::fs::write(&path, r#"{"editor": "zed", "deployments": []}"#).unwrap();
        assert_eq!(editor(&path), Ok(Some("zed".into())));
    }

    #[test]
    fn editor_refuses_a_non_string_or_malformed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"editor": 1}"#).unwrap();
        let err = editor(&path).unwrap_err();
        assert!(err.contains("\"editor\" must be a string"), "{err}");
        assert!(err.contains(&path.display().to_string()), "{err}");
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
    fn object_reads_an_empty_file_as_empty_and_says_why_a_file_is_not_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(object(&path), Ok(None), "missing file");
        for empty in ["", "  \n\t"] {
            std::fs::write(&path, empty).unwrap();
            assert_eq!(object(&path), Ok(Some(Default::default())), "{empty:?}");
        }
        std::fs::write(&path, "\u{feff}{}").unwrap();
        let err = object(&path).unwrap_err();
        assert!(err.contains("byte order mark"), "{err}");
        std::fs::write(&path, "{\n  // mine\n  \"editor\": \"zed\"\n}").unwrap();
        let err = object(&path).unwrap_err();
        assert!(err.contains("holds a comment"), "{err}");
        std::fs::write(&path, r#"{"editor": "https://x"}"#).unwrap();
        assert!(object(&path).is_ok(), "a URL is no comment");
        std::fs::write(&path, "{").unwrap();
        let err = object(&path).unwrap_err();
        assert!(
            !err.contains("comment") && !err.contains("byte order"),
            "{err}"
        );
        assert!(err.contains(&path.display().to_string()), "{err}");
    }

    #[test]
    fn first_time_is_once_per_warning() {
        assert!(first_time("config_json test warning a"));
        assert!(!first_time("config_json test warning a"));
        assert!(first_time("config_json test warning b"));
    }

    #[test]
    fn theme_reads_the_colour_keys_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(theme(&path), Ok(ThemeKeys::default()), "missing file");
        std::fs::write(
            &path,
            r#"{"deployments": [], "editor": "zed", "theme": "colorblind",
                "appearance": "light", "themes": {"mine-dark": {"extends": "aspect-dark"}},
                "color_depth": 16, "bazel": "tool"}"#,
        )
        .unwrap();
        let keys = theme(&path).unwrap();
        assert_eq!(keys.theme, Some(serde_json::json!("colorblind")));
        assert_eq!(keys.appearance, Some(serde_json::json!("light")));
        assert_eq!(keys.themes.keys().collect::<Vec<_>>(), ["mine-dark"]);
        assert_eq!(keys.color_depth, Some(serde_json::json!(16)));
        assert_eq!(keys.bazel, Some(serde_json::json!("tool")));
        std::fs::write(&path, "[]").unwrap();
        assert!(theme(&path).unwrap_err().contains("is not a JSON object"));
        std::fs::write(&path, r#"{"themes": [], "theme": "ansi", "bazel": "tool"}"#).unwrap();
        let keys = theme(&path).unwrap();
        assert!(
            keys.warnings[0].contains("\"themes\" must be an object"),
            "{keys:?}"
        );
        assert!(keys.themes.is_empty());
        assert_eq!(keys.theme, Some(serde_json::json!("ansi")), "the rest kept");
        assert_eq!(keys.bazel, Some(serde_json::json!("tool")));
        std::fs::write(&path, "{").unwrap();
        assert_eq!(theme(&path).unwrap_err(), object(&path).unwrap_err());
        std::fs::write(&path, " \n").unwrap();
        assert_eq!(theme(&path), Ok(ThemeKeys::default()), "only whitespace");
    }
}
