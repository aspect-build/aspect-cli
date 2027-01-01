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
//! any of `appearance`, `bazel_colors`, `show_icons`, `show_logo`, `color_depth` and `roles`, or a
//! theme written in place (`extends` or `family`) ([`theme_field`]).
//! Settings are read from `"settings"` alone ([`setting`]); any other
//! top-level key but `deployments` is unknown and ignored, unsaid.
//!
//! Both files hold every setting, the repository's a team's default that
//! the user's overrides: `console.editor` ([`editor`], what a link to a
//! file opens; see `crate::out::config_link_format`), the theme ([`theme`],
//! read from each file by `crate::theme`), `console.tui` ([`tui_mode`],
//! whether the terminal UI, the full screen that runs tasks, opens for a
//! command), and the rest. `tips.silence` is the tips silenced, the two
//! files' lists joined (see `crate::user_config`). The repository's file
//! comes with a clone, so it is read as untrusted: its `console.editor`
//! takes no URL template, its themes are checked as the user's are, and a
//! value a warning quotes is escaped ([`aspect_theme::quoted`]). A file that
//! is not a JSON object is one warning however many of its keys are read
//! ([`not_yet_warned`]).
//!
//! A file is read the first time a run asks for it, and every reader after
//! that gets the same snapshot, so a run reads each file once and its
//! readers agree. Neither the loader nor any reader prints: the theme's
//! resolution reads the file, so a warning printed from there would ask
//! for the theme while it is being resolved. Every reader queues what it
//! finds wrong ([`queue_warning`]), as does the loader for a key under
//! `"settings"` that is no setting ([`unknown_settings`]), and the run
//! prints them ([`flush_warnings`]); a write a shape stops says it once
//! ([`write_error`]). A long-running process, the terminal UI or a
//! `--watch` session, does not see an edit made to the file by hand until
//! it restarts. Its own writes it does see: the locked writer
//! (`crate::user_config`) reads the file from disk under the lock, never
//! the snapshot, and puts what it wrote in the snapshot
//! ([`replace_snapshot`]); `std.fs`'s `write`, `try_append`, `create`
//! (when it opens the file: what is written through its handle later is
//! not seen), `copy` and `hard_link` (to the file), `rename` (from or to
//! it), `remove_file` and `remove_dir_all` (of a folder holding it) drop
//! its snapshot ([`forget`]), so the next read is from disk. A path through
//! `..`, or through a symbolic link among its folders, names the same
//! snapshot; a `config.json` that is itself a symbolic link is not followed,
//! so a write to its target by the target's own path is not seen.
//! `create_dir` and `create_dir_all` make no file, so they need none.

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

/// The root a repository's `.aspect/config.json` is under: the task's
/// resolved root (the working directory where no marker is found), else the
/// root found from the working directory. `None` only with neither.
pub(crate) fn repo_root() -> Option<PathBuf> {
    match crate::engine::store::resolved_aspect_root() {
        Some(root) => Some(root.to_path_buf()),
        None => crate::project_root::aspect_root_from_cwd(),
    }
}

/// The `.aspect/config.json` under `root`.
pub(crate) fn repo_file(root: &Path) -> PathBuf {
    root.join(crate::project_root::DOT_ASPECT_FOLDER)
        .join("config.json")
}

/// The repository's `.aspect/config.json` that every reader reads, under
/// [`repo_root`]; `None` without a root, and where it is a user's own
/// ([`repo_path_in`]).
pub(crate) fn repo_path() -> Option<PathBuf> {
    repo_path_in(
        &repo_root()?,
        user_path().ok().as_deref(),
        &crate::project_root::is_env_home,
        &|root| crate::project_root::Homes::of_process().is_account(root),
    )
}

/// [`repo_path`], for a command to name: also `None` under an account's
/// home where the file does not exist, which [`repo_path`] leaves unasked
/// as there is nothing to read. Naming a file is no start-up path, so it
/// asks of every root.
pub(crate) fn repo_named_path() -> Option<PathBuf> {
    let root = repo_root()?;
    if crate::project_root::Homes::of_process().is_account(&root) {
        return None;
    }
    repo_path()
}

/// The repository's `.aspect/config.json` under `root`, `None` where it is
/// a user's own: the root is `$HOME` (`is_env_home`), as the working
/// directory or holding a Bazel workspace file; its `.aspect` folder is the
/// one of `user`, the user's file, through a symbolic link (a repository's
/// `.aspect` linked to `~/.aspect`), whether or not the file exists yet; or
/// the root is an account's home under a `$HOME` set elsewhere
/// (`is_account_home`), whatever markers it holds. Looking the account's
/// home up can take milliseconds, so it is asked only where the file
/// exists (or whether it does is unknown): a missing one has nothing to
/// read.
fn repo_path_in(
    root: &Path,
    user: Option<&Path>,
    is_env_home: &dyn Fn(&Path) -> bool,
    is_account_home: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if is_env_home(root) {
        return None;
    }
    let path = repo_file(root);
    let folder = |file: &Path| {
        file.parent()
            .and_then(|dir| std::fs::canonicalize(dir).ok())
    };
    if user
        .and_then(folder)
        .is_some_and(|user| folder(&path) == Some(user))
    {
        return None;
    }
    if path.try_exists().unwrap_or(true) && is_account_home(root) {
        return None;
    }
    Some(path)
}

/// The text of the `config.json` at `path`, `None` when there is no such file.
fn read(path: &Path) -> anyhow::Result<Option<String>> {
    #[cfg(test)]
    tests::count_read(path);
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("failed to read {}: {}", tilde(path), e)),
    }
}

/// What [`snapshot`] keeps of a file: [`parse_from_disk`]'s object, `None` for
/// no file, or its failure's words ([`LoadError::text`]).
type Loaded = Result<Option<Object>, String>;

/// What [`snapshot`] keeps of each file, by the path it was asked for.
static SNAPSHOTS: Mutex<Option<HashMap<PathBuf, Loaded>>> = Mutex::new(None);

/// The top-level object of the `config.json` at `path`, as this run first
/// read it ([`parse_from_disk`]); see the module docs for when it is read again.
pub(crate) fn snapshot(path: &Path) -> Result<Option<Object>, String> {
    if !caching() {
        return parse_from_disk(path).map_err(|e| e.text);
    }
    let key = snapshot_key(path);
    let mut snapshots = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner());
    snapshots
        .get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| {
            let loaded = parse_from_disk(path).map_err(|e| e.text);
            READS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(tilde(path));
            if let Ok(Some(object)) = &loaded {
                for text in unknown_settings(path, object) {
                    queue_warning(Warning {
                        path: path.to_path_buf(),
                        breaks_at: None,
                        text,
                    });
                }
            }
            loaded
        })
        .clone()
}

/// Where a `config.json`'s shape breaks, so that no reader can read a
/// setting: the file itself (it cannot be read, is not a JSON object, or
/// its `"settings"` is not an object), or a setting under `"settings"`,
/// dotted: a step on the way that is not an object (`"console"` for
/// `{"settings": {"console": 1}}`), or the setting's own value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ShapeBreak {
    File,
    Setting(String),
}

/// A warning about a `config.json`, kept for [`flush_warnings`] to print:
/// the file, its words, and for one about a shape no reader can read,
/// where it breaks ([`shape_break`]), so a write that fails on that shape
/// says it once ([`write_error`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Warning {
    pub path: PathBuf,
    pub breaks_at: Option<ShapeBreak>,
    pub text: String,
}

/// What readers found wrong, not printed yet ([`flush_warnings`]).
static PENDING: Mutex<Vec<Warning>> = Mutex::new(Vec::new());

/// The shapes [`flush_warnings`] printed a warning of, by file
/// ([`snapshot_key`]): a write that fails on one refers back to it.
static PRINTED: Mutex<Vec<(PathBuf, ShapeBreak)>> = Mutex::new(Vec::new());

/// Keep `warning` for [`flush_warnings`]: every reader of a `config.json`
/// warns through this, never by printing, so the theme's resolution never
/// prints and a write's own error can stand for its file's shape warning.
pub(crate) fn queue_warning(warning: Warning) {
    PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(warning);
}

/// A write that a `config.json`'s shape stops: the file, where its shape
/// breaks, the error in full (`full`), and in brief (`brief`, what is wrong
/// with no value: `"settings" is not an object`), for [`write_error`].
#[derive(Debug)]
pub(crate) struct ShapeError {
    pub path: PathBuf,
    pub breaks_at: ShapeBreak,
    pub full: String,
    pub brief: String,
}

impl std::fmt::Display for ShapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.full)
    }
}

impl std::error::Error for ShapeError {}

/// What a write that failed with `error` says, decided now. For one of
/// the run's own files (`run_file`): a shape a reader's warning is still
/// queued for is said once, in the error (the warning taken off the
/// queue); one a warning already printed is referred back to, path and
/// setting kept (`nothing written: ~/.aspect/config.json "settings" is not
/// an object, as warned above`). For a file a caller named (`path`, as the
/// terminal UI's `s` does, whose screen shows no warning above), and for
/// any other error, `error` in full. No warning is lost: one about another
/// shape, or a value, stays queued.
pub(crate) fn write_error(error: &anyhow::Error, run_file: bool) -> String {
    let Some(shape) = error.downcast_ref::<ShapeError>().filter(|_| run_file) else {
        return error.to_string();
    };
    let key = (snapshot_key(&shape.path), shape.breaks_at.clone());
    let same = |w: &Warning| w.breaks_at.as_ref() == Some(&key.1) && snapshot_key(&w.path) == key.0;
    PENDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|w| !same(w));
    let printed = PRINTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&key);
    if printed {
        format!("nothing written: {}, as warned above", shape.brief)
    } else {
        shape.full.clone()
    }
}

/// The `config.json` at `path` that cannot be read at all, in brief, by
/// the `kind` of its [`LoadError`], for an error that refers back to the
/// warning that said it in full: it `cannot be read` ([`LoadErrorKind::Io`]),
/// `is not valid JSON`, or `is not a JSON object`.
pub(crate) fn file_brief(path: &Path, kind: LoadErrorKind) -> String {
    let why = match kind {
        LoadErrorKind::Io => "cannot be read",
        LoadErrorKind::NotJson => "is not valid JSON",
        LoadErrorKind::NotObject => "is not a JSON object",
    };
    format!("{} {why}", tilde(path))
}

/// Where a shape breaks, as a write's brief error names it: `"settings"`
/// for [`ShapeBreak::File`] (a file that cannot be read at all is briefed
/// by [`file_brief`] instead), else the setting spelled.
pub(crate) fn shape_spelled(shape: &ShapeBreak) -> String {
    match shape {
        ShapeBreak::File => "\"settings\"".to_owned(),
        ShapeBreak::Setting(key) => spelled(key),
    }
}

/// Where the shape of `object` breaks on the way to `key` (dotted, under
/// `"settings"`), for a [`Warning`] or a write's [`ShapeError`]:
/// [`ShapeBreak::File`] for `"settings"` itself, else the step that is not an object, or `key` when its own value
/// is wrong.
pub(crate) fn shape_break(object: &Object, key: &str) -> ShapeBreak {
    let Some(serde_json::Value::Object(mut here)) = object.get("settings").cloned() else {
        return ShapeBreak::File;
    };
    let parts: Vec<&str> = key.split('.').collect();
    for (i, part) in parts.iter().enumerate() {
        match here.get(*part) {
            Some(serde_json::Value::Object(next)) if i + 1 < parts.len() => here = next.clone(),
            Some(_) if i + 1 < parts.len() => return ShapeBreak::Setting(parts[..=i].join(".")),
            _ => break,
        }
    }
    ShapeBreak::Setting(key.to_owned())
}

/// The files [`snapshot`] read from disk, not yet said under `ASPECT_DEBUG`
/// ([`flush_warnings`]): one line a read, so a run shows it reads each once.
static READS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Print every warning the `config.json` readers queued
/// ([`queue_warning`]: the theme's, the terminal UI's mode, the console's
/// editor, the tips silenced, `aspect settings`' sources, and a key no
/// reader reads, [`unknown_settings`]), each once a run, and under
/// `ASPECT_DEBUG` each read of a file from disk. No reader prints its own:
/// the theme's resolution reads the user's file, and a warning asks for the
/// theme. The run calls this when its configs have run (`crate::theme`'s
/// refresh), just before the task's body, after `aspect settings` reads a
/// setting's sources, and at its end. A shape it prints is recorded, so a
/// write that fails on it refers back ([`write_error`]). A bridged child
/// prints none: the terminal UI that started it read the same files and
/// said so.
pub fn flush_warnings() {
    #[cfg(unix)]
    if crate::engine::bridge::accepted().is_some() {
        PENDING.lock().unwrap_or_else(|e| e.into_inner()).clear();
        return;
    }
    // Both files, whether or not a reader has asked for them yet, so a key
    // no reader reads is warned of in every run.
    for path in user_path().ok().into_iter().chain(repo_path()) {
        let _ = snapshot(&path);
    }
    let reads = std::mem::take(&mut *READS.lock().unwrap_or_else(|e| e.into_inner()));
    for read in reads {
        crate::diag::debug(&format!("config.json: read {read}"));
    }
    let pending = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|e| e.into_inner()));
    for warning in pending {
        if let Some(shape) = &warning.breaks_at {
            PRINTED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((snapshot_key(&warning.path), shape.clone()));
        }
        if not_yet_warned(&warning.text) {
            crate::diag::warn(&warning.text);
        }
    }
}

/// The keys under `"settings"` of `object`, the `config.json` at `path`,
/// that no reader reads, each a warning naming it as `path` spells it: a
/// key that is no setting (with the setting a flat name is now, `"editor"`
/// for `"console"."editor"`, or the closest). A key written with its dots
/// (`"console.editor"`) is no setting either: a setting's says to nest it,
/// a near one names it nested. A theme written in place, and `themes`, hold
/// what they like; a group or value of the wrong shape is its reader's to
/// warn about. Both files are read for every setting, so they warn alike.
pub(crate) fn unknown_settings(path: &Path, object: &Object) -> Vec<String> {
    let Ok(Some(settings)) = settings_object(object) else {
        return Vec::new();
    };
    let shown = tilde(path);
    let keys: Vec<&str> = crate::settings::KEYS.iter().map(|k| k.name).collect();
    // `key` (dotted, `console.tiu`), which no reader reads, as `typed`
    // spells it where it was found.
    let unknown = |key: &str, typed: &str| {
        if key == "deployments" {
            return format!(
                "{shown} {typed} is not a setting; deployments goes at the top level, where \
                 `aspect auth` keeps it"
            );
        }
        match suggestion(key, &keys) {
            None => format!("{shown} {typed} is not a setting"),
            Some(near) => format!(
                "{shown} {typed} is not a setting; did you mean {}?",
                spelled(near)
            ),
        }
    };
    let mut out = Vec::new();
    // A group's fields: each as a dotted key, and spelled as found, the
    // field whole (`"settings"."console"."editor.x"`).
    let fields = |group: &str, value: &serde_json::Value| -> Vec<(String, String)> {
        match value {
            serde_json::Value::Object(map) => map
                .keys()
                .map(|k| (format!("{group}.{k}"), format!("{}.{k:?}", spelled(group))))
                .collect(),
            _ => Vec::new(),
        }
    };
    let is_key = |name: &str| keys.contains(&name);
    // Whether `group` (`console` for `console.tui`) holds any of the
    // registry's keys.
    let is_group = |group: &str| {
        keys.iter().any(|k| {
            k.strip_prefix(group)
                .is_some_and(|rest| rest.starts_with('.'))
        })
    };
    // `key` nested as `"settings"` holds it: `{"console": {"editor": ...}}`.
    let nested = |key: &str| {
        key.rsplit('.').fold("...".to_owned(), |inner, part| {
            format!("{{{part:?}: {inner}}}")
        })
    };
    // A key written with its dots (`"console.editor"`), which no reader
    // reads: a setting's says to nest it, one near a setting names that one
    // nested.
    let dotted = |key: &str| {
        let typed = format!("\"settings\".{key:?}");
        if is_key(key) {
            return format!(
                "{shown} {typed} is not a setting; write it nested: \"settings\": {}",
                nested(key)
            );
        }
        match suggestion(key, &keys) {
            None => format!("{shown} {typed} is not a setting"),
            Some(near) => format!(
                "{shown} {typed} is not a setting; did you mean \"settings\": {}?",
                nested(near)
            ),
        }
    };
    for (key, value) in settings {
        match key.as_str() {
            _ if key.contains('.') => out.push(dotted(key)),
            "theme" => {
                if let serde_json::Value::Object(theme) = value
                    && !is_inline_theme(theme)
                {
                    for (field, typed) in fields("theme", value) {
                        match field.as_str() {
                            "theme.icons" | "theme.marks" => out.push(format!(
                                "{shown} {}",
                                crate::settings::theme_only_message(&field["theme.".len()..])
                            )),
                            f if !is_key(f) => out.push(unknown(&field, &typed)),
                            _ => {}
                        }
                    }
                }
            }
            _ if is_key(key) => {}
            _ if is_group(key) => {
                for (field, typed) in fields(key, value) {
                    if !is_key(&field) {
                        out.push(unknown(&field, &typed));
                    }
                }
            }
            // A mistyped group (`"tip": {"silence": …}`): its fields are
            // named where one of them finds its setting.
            _ => match value {
                serde_json::Value::Object(fields)
                    if fields
                        .keys()
                        .any(|f| suggestion(&format!("{key}.{f}"), &keys).is_some()) =>
                {
                    for field in fields.keys() {
                        out.push(unknown(
                            &format!("{key}.{field}"),
                            &format!("{}.{field:?}", spelled(key)),
                        ));
                    }
                }
                _ => out.push(unknown(key, &spelled(key))),
            },
        }
    }
    out
}

/// The setting `key`, dotted, that is none of `keys`, most likely means,
/// for every "did you mean" (`crate::settings::key`'s and
/// [`unknown_settings`]'s): the one a flat name is now (`editor`,
/// `console.editor`); the one key whose last word it ends in, case aside
/// (`name`, `theme.name`); the closest of `keys` and `theme`; else the one
/// key whose last word is closest to its own (`colour_depth`,
/// `theme.color_depth`).
pub(crate) fn suggestion(key: &str, keys: &[&'static str]) -> Option<&'static str> {
    let last_word = |k: &str| k.rsplit('.').next().unwrap_or(k).to_owned();
    let last = last_word(key);
    if let Some(new) = renamed(&last).filter(|n| *n != key) {
        return Some(new);
    }
    let unique = |found: Vec<&'static str>| match found[..] {
        [one] => Some(one),
        _ => None,
    };
    // `theme`, `theme.name`'s shorthand, is a key here too.
    let candidates: Vec<&'static str> = keys.iter().copied().chain(["theme"]).collect();
    let same = candidates
        .iter()
        .copied()
        .filter(|k| *k != key && last_word(k).eq_ignore_ascii_case(&last))
        .collect();
    if let Some(one) = unique(same) {
        return Some(one);
    }
    if let Some(near) = crate::suggest::closest(key, candidates.iter().copied()) {
        return candidates.iter().copied().find(|k| *k == near);
    }
    let words: Vec<String> = candidates.iter().map(|k| last_word(k)).collect();
    let near = crate::suggest::closest(&last, words.iter().map(String::as_str))?;
    unique(
        candidates
            .iter()
            .copied()
            .filter(|k| last_word(k) == near)
            .collect(),
    )
}

/// Make `object` the snapshot of the `config.json` at `path`: what a
/// writer just wrote there.
pub(crate) fn replace_snapshot(path: &Path, object: &Object) {
    let key = snapshot_key(path);
    let mut snapshots = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(snapshots) = snapshots.as_mut() {
        snapshots.insert(key, Ok(Some(object.clone())));
    }
}

/// Drop the snapshot of `path`, and of every file under it when it is a
/// directory, so the next reader reads it from disk: for a write this
/// process made some other way. `path` is keyed as the snapshots are
/// ([`snapshot_key`]), so `../home/.aspect/config.json` or a path through
/// a symbolic link names the same file.
pub(crate) fn forget(path: &Path) {
    if SNAPSHOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_none_or(HashMap::is_empty)
    {
        return;
    }
    let path = snapshot_key(path);
    let mut snapshots = SNAPSHOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(snapshots) = snapshots.as_mut() {
        snapshots.retain(|kept, _| !kept.starts_with(&path));
    }
}

/// The file at `path` as the snapshots key it: absolute, its folder's
/// symbolic links and `..` resolved (`canonicalize`), the file's own name
/// kept, so a file that is not there yet, or no longer, keys alike. Where
/// the folder is gone too, `..` is resolved by name alone.
fn snapshot_key(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved = absolute
        .parent()
        .zip(absolute.file_name())
        .and_then(|(dir, name)| std::fs::canonicalize(dir).ok().map(|d| d.join(name)));
    resolved.unwrap_or_else(|| {
        let mut out = PathBuf::new();
        for part in absolute.components() {
            match part {
                std::path::Component::ParentDir => {
                    out.pop();
                }
                std::path::Component::CurDir => {}
                other => out.push(other),
            }
        }
        out
    })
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

/// Why a `config.json` cannot be read at all ([`LoadError`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadErrorKind {
    /// The file cannot be read (an I/O error).
    Io,
    /// It is not JSON.
    NotJson,
    /// It is JSON, but no object.
    NotObject,
}

/// Why [`parse_from_disk`] read no object: the kind, for a write's brief
/// error ([`file_brief`]), and the words every reader of the file shares.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LoadError {
    pub kind: LoadErrorKind,
    pub text: String,
}

/// The top-level object of the `config.json` at `path`, read from disk now:
/// `None` when there is no such file, empty for a file of only whitespace.
/// Else why not ([`LoadError`]): the file cannot be read, is not JSON
/// (saying so when it starts with a byte order mark or holds a comment,
/// which JSON allows neither), or is not an object, worded with the file
/// named and no key, so every reader of the file words it alike. Readers
/// go through [`snapshot`], which keeps the words; a writer reads with
/// this, under its lock, and briefs a failure by its kind.
pub(crate) fn parse_from_disk(path: &Path) -> Result<Option<Object>, LoadError> {
    let fail = |kind, text| LoadError { kind, text };
    let Some(text) = read(path).map_err(|e| fail(LoadErrorKind::Io, e.to_string()))? else {
        return Ok(None);
    };
    if text.trim().is_empty() {
        return Ok(Some(serde_json::Map::new()));
    }
    match serde_json::from_str(&text) {
        Ok(serde_json::Value::Object(object)) => Ok(Some(object)),
        Ok(_) => Err(fail(
            LoadErrorKind::NotObject,
            format!("{} is not a JSON object", tilde(path)),
        )),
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
            Err(fail(
                LoadErrorKind::NotJson,
                format!("failed to parse {}{why}: {e}", tilde(path)),
            ))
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
        Some(other) => Err(format!(
            "\"settings\" is {}, not an object",
            aspect_theme::quoted(other)
        )),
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
                "{} is {}, not an object",
                spelled(&parts[..=i].join(".")),
                aspect_theme::quoted(value)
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
/// `show_icons`, `show_logo`, `color_depth`, `roles`) in `object`: a string `"theme"` is its `name`,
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
        Some(other) => return Err(not_a_theme_message(other)),
    })
}

/// Why `"theme"`, `value`, is none: the one wording [`theme_field`]'s and
/// [`theme`]'s readers share, so the run warns of it once.
pub(crate) fn not_a_theme_message(value: &serde_json::Value) -> String {
    format!(
        "{} is {}, not a theme name, a family name or an object",
        spelled("theme"),
        aspect_theme::quoted(value)
    )
}

/// When the terminal UI, the full screen that runs tasks as its children,
/// opens for a command: the `console.tui` setting ([`tui_mode`]). A bare
/// `aspect` on a terminal opens it either way, and `--tui` or `--tui=false`
/// decides for one run.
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
        _ => Err(format!("got {}", aspect_theme::quoted(value))),
    }
}

/// The `console.tui` setting ([`TuiMode`]): the user's `config.json`'s, else
/// the repository's, else `Off` ([`tui_mode_in`]).
pub fn tui_mode() -> TuiMode {
    let user = user_path().ok();
    let repo = repo_path();
    tui_mode_in(user.iter().chain(&repo).map(PathBuf::as_path))
}

/// The `console.tui` of the first of `files`, highest precedence first,
/// that sets it to a value it takes, else `Off`. A file that cannot be read
/// sets nothing (its own readers say what is wrong with it); any other
/// value is warned about once and sets nothing, so the next file decides.
fn tui_mode_in<'a>(files: impl IntoIterator<Item = &'a Path>) -> TuiMode {
    for path in files {
        let (mode, warning) = tui_mode_at(path);
        if let Some(warning) = warning {
            queue_warning(warning);
        }
        if let Some(mode) = mode {
            return mode;
        }
    }
    TuiMode::Off
}

/// The `console.tui` the `config.json` at `path` sets, `None` when it sets
/// none it takes, and what is wrong with it (or what holds it), if
/// anything.
fn tui_mode_at(path: &Path) -> (Option<TuiMode>, Option<Warning>) {
    let Some(json) = snapshot(path).ok().flatten() else {
        return (None, None);
    };
    let found = match setting(&json, "console.tui") {
        Ok(found) => found,
        Err(e) => {
            return (
                None,
                Some(Warning {
                    path: path.to_path_buf(),
                    breaks_at: Some(shape_break(&json, "console.tui")),
                    text: format!("{} {e}; ignoring it", tilde(path)),
                }),
            );
        }
    };
    match found {
        None => (None, None),
        Some(value) => match parse_tui(value) {
            Ok(mode) => (Some(mode), None),
            Err(_) => (
                None,
                Some(Warning {
                    path: path.to_path_buf(),
                    breaks_at: None,
                    text: format!(
                        "{} {} is {}, not off or auto; ignoring it",
                        tilde(path),
                        spelled("console.tui"),
                        aspect_theme::quoted(value)
                    ),
                }),
            ),
        },
    }
}

/// Where the `config.json` at `path` breaks on the way to `key`
/// ([`shape_break`]), [`ShapeBreak::File`] when the file itself cannot be read.
pub(crate) fn file_shape_break(path: &Path, key: &str) -> ShapeBreak {
    match snapshot(path) {
        Ok(Some(object)) => shape_break(&object, key),
        _ => ShapeBreak::File,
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
    match setting(&json, "console.editor").map_err(|e| format!("{} {e}", tilde(path)))? {
        None => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        Some(other) => Err(format!(
            "{} {} is {}, not a string",
            tilde(path),
            spelled("console.editor"),
            aspect_theme::quoted(other)
        )),
    }
}

/// The theme settings of a `config.json`, as written; see
/// `crate::theme` for what each means. `theme` is `"theme"` as
/// `aspect_theme::Layer::from_config_json` takes it: a name, a selection
/// (`color_depth` taken out of it), or a theme written in place.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ThemeKeys {
    pub theme: Option<serde_json::Value>,
    pub themes: std::collections::BTreeMap<String, serde_json::Value>,
    pub color_depth: Option<serde_json::Value>,
    /// What was wrong with a key that was dropped, the rest kept.
    pub warnings: Vec<Warning>,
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
    let shown = tilde(path);
    settings_object(&json).map_err(|e| format!("{shown} {e}"))?;
    let mut warnings = Vec::new();
    let themes = match setting(&json, "themes").ok().flatten() {
        None => Default::default(),
        Some(serde_json::Value::Object(map)) => map.clone().into_iter().collect(),
        Some(other) => {
            warnings.push(Warning {
                path: path.to_path_buf(),
                breaks_at: Some(ShapeBreak::Setting("themes".into())),
                text: format!(
                    "{shown} {} is {}, not an object of themes by name; ignoring it",
                    spelled("themes"),
                    aspect_theme::quoted(other)
                ),
            });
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
            warnings.push(Warning {
                path: path.to_path_buf(),
                breaks_at: Some(ShapeBreak::Setting("theme".into())),
                text: format!("{shown} {}; ignoring it", not_a_theme_message(other)),
            });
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

    /// No repository file under any home or through a link to the user's
    /// `.aspect`; one under a repository. The account homes are the real
    /// one, faked here with a Bazel marker, and a test's beside it, and
    /// `--repo` refuses both. They are asked only of a root whose
    /// `.aspect/config.json` exists.
    #[test]
    fn the_repository_file_is_never_a_homes() {
        let dir = tempfile::tempdir().unwrap();
        let at = |rel: &str| {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "{}").unwrap();
            path.parent().unwrap().to_path_buf()
        };
        let root_of = |rel: &str| at(rel).parent().unwrap().to_path_buf();
        let env = root_of("scratch/.aspect/version.axl");
        let user = env.join(".aspect/config.json");
        let real = at("real/MODULE.bazel");
        at("real/.aspect/config.json");
        let test = root_of("test/.aspect/config.json");
        let pinned = root_of("pinned/.aspect/version.axl");
        let aspect = at("aspect/MODULE.aspect");
        let bazel = at("bazel/MODULE.bazel");
        let accounts =
            crate::project_root::account_homes(Some(real.clone()), Some(test.clone().into()));
        let accounts: Vec<&Path> = accounts.iter().map(PathBuf::as_path).collect();
        let homes = crate::project_root::Homes::of(Some(&env), &accounts);
        let is_env = |d: &Path| d == env;
        let asked = Cell::new(0);
        let is_account = |d: &Path| {
            asked.set(asked.get() + 1);
            homes.is_account(d)
        };
        let path = |root: &Path| repo_path_in(root, Some(&user), &is_env, &is_account);
        assert_eq!(path(&env), None, "$HOME");
        assert_eq!(
            path(&real),
            None,
            "the real account's home, a Bazel marker in it"
        );
        assert_eq!(path(&test), None, "a test's account home");
        assert_eq!(asked.get(), 2);
        for root in [&real, &test] {
            let err =
                crate::settings::repo_write_file(&root.join("plain"), root, &homes).unwrap_err();
            assert!(err.contains("is the home directory"), "{err}");
        }
        for root in [&pinned, &aspect, &bazel] {
            assert_eq!(path(root), Some(root.join(".aspect/config.json")));
        }
        assert_eq!(asked.get(), 2, "no config.json, nothing to read: not asked");
        at("pinned/.aspect/config.json");
        assert_eq!(path(&pinned), Some(pinned.join(".aspect/config.json")));
        assert_eq!(asked.get(), 3, "a config.json to read: asked");
        #[cfg(unix)]
        {
            let linked = at("linked/MODULE.aspect");
            std::os::unix::fs::symlink(env.join(".aspect"), linked.join(".aspect")).unwrap();
            assert_eq!(path(&linked), None, "linked to the user's .aspect");
        }
    }

    /// A key added to the registry is known to `unknown_settings`, in each
    /// file that reads it.
    #[test]
    fn every_registered_key_is_a_known_setting() {
        let value = |key: &crate::settings::Key| match key.kind {
            crate::settings::Kind::List => serde_json::json!([]),
            crate::settings::Kind::Object => serde_json::json!({}),
            crate::settings::Kind::Value => serde_json::json!(key.default.unwrap_or("x")),
        };
        {
            let mut settings = serde_json::Map::new();
            for key in crate::settings::KEYS {
                let mut here = &mut settings;
                let parts: Vec<&str> = key.name.split('.').collect();
                for part in &parts[..parts.len() - 1] {
                    here = here
                        .entry(*part)
                        .or_insert_with(|| serde_json::json!({}))
                        .as_object_mut()
                        .unwrap();
                }
                here.insert(parts[parts.len() - 1].to_owned(), value(key));
            }
            let object: Object = [("settings".to_owned(), serde_json::Value::Object(settings))]
                .into_iter()
                .collect();
            let path = std::path::Path::new("/c/config.json");
            assert_eq!(super::unknown_settings(path, &object), Vec::<String>::new());
        }
    }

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
        assert_eq!(tui_mode_at(&path), (None, None), "no file");
        std::fs::write(&path, r#"{"settings": {"console": {"editor": "zed"}}}"#).unwrap();
        assert_eq!(tui_mode_at(&path), (None, None), "no key");
        for (text, mode) in [("off", TuiMode::Off), ("auto", TuiMode::Auto)] {
            tui_file(&path, &format!("{text:?}"));
            assert_eq!(tui_mode_at(&path), (Some(mode), None), "{text}");
        }
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(
            tui_mode_at(&path),
            (None, None),
            "a broken file sets nothing, its own readers saying why"
        );
        for wrong in [r#""always""#, r#""never""#, "false", r#""Auto""#, "null"] {
            tui_file(&path, wrong);
            let (mode, warning) = tui_mode_at(&path);
            assert_eq!(mode, None, "{wrong}");
            assert!(
                warning.is_some_and(|w| w.text.contains(r#""settings"."console"."tui" is "#)
                    && w.text.ends_with(", not off or auto; ignoring it")
                    && w.breaks_at.is_none()),
                "{wrong}"
            );
        }
    }

    /// `console.tui` is the user's file's, else the repository's, else off:
    /// a file that sets none, or one it does not take, leaves it to the
    /// next.
    #[test]
    fn tui_mode_is_the_users_then_the_repositorys() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        let mode = || tui_mode_in([user.as_path(), repo.as_path()]);
        assert_eq!(mode(), TuiMode::Off, "neither file");
        tui_file(&repo, r#""auto""#);
        assert_eq!(mode(), TuiMode::Auto, "the repository's");
        tui_file(&user, r#""off""#);
        assert_eq!(mode(), TuiMode::Off, "the user's wins");
        tui_file(&user, r#""always""#);
        assert_eq!(
            mode(),
            TuiMode::Auto,
            "the user's ignored, the repository's"
        );
        std::fs::write(&user, "{}").unwrap();
        assert_eq!(mode(), TuiMode::Auto, "the user's unset");
        tui_file(&repo, r#""sometimes""#);
        assert_eq!(mode(), TuiMode::Off, "neither takes");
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
        assert_eq!(tui_mode_at(&path), (None, None));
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
            err.contains(r#""settings"."console"."editor" is 1, not a string"#),
            "{err}"
        );
        assert!(err.contains(&path.display().to_string()), "{err}");
        std::fs::write(&path, r#"{"settings": {"console": 1}}"#).unwrap();
        let err = editor(&path).unwrap_err();
        assert!(
            err.contains(r#""settings"."console" is 1, not an object"#),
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
    fn parse_from_disk_reads_an_empty_file_as_empty_and_says_why_a_file_is_not_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(parse_from_disk(&path), Ok(None), "missing file");
        for empty in ["", "  \n\t"] {
            std::fs::write(&path, empty).unwrap();
            assert_eq!(
                parse_from_disk(&path),
                Ok(Some(Default::default())),
                "{empty:?}"
            );
        }
        std::fs::write(&path, "\u{feff}{}").unwrap();
        let err = parse_from_disk(&path).unwrap_err().text;
        assert!(err.contains("byte order mark"), "{err}");
        std::fs::write(&path, "{\n  // mine\n  \"deployments\": {}\n}").unwrap();
        let err = parse_from_disk(&path).unwrap_err().text;
        assert!(err.contains("holds a comment"), "{err}");
        std::fs::write(&path, r#"{"x": "https://x"}"#).unwrap();
        assert!(parse_from_disk(&path).is_ok(), "a URL is no comment");
        std::fs::write(&path, "{").unwrap();
        let err = parse_from_disk(&path).unwrap_err().text;
        assert!(
            !err.contains("comment") && !err.contains("byte order"),
            "{err}"
        );
        assert!(err.contains(&path.display().to_string()), "{err}");
    }

    /// A key under `"settings"` that is no setting is named, with the
    /// setting a flat name is now or the closest; every setting is known in
    /// the repository's file as in the user's.
    #[test]
    fn a_key_no_reader_reads_is_named() {
        let object = |text: &str| match serde_json::from_str(text).unwrap() {
            serde_json::Value::Object(o) => o,
            _ => unreachable!(),
        };
        let path = Path::new("/r/.aspect/config.json");
        let user = object(
            r#"{"tui": "auto", "settings": {"editor": "zed", "appearance": "dark",
                "console": {"editor": "zed", "tui": "auto", "edtor": 1},
                "theme": {"name": "ansi", "bazel": "bazel", "colour_depth": 16},
                "themes": {"x": {}}, "tips": {"silence": [], "silense": []}, "zzzzzz": 1}}"#,
        );
        let said = unknown_settings(path, &user);
        let at = |key: &str| format!("/r/.aspect/config.json \"settings\".{key}");
        assert_eq!(
            said,
            [
                format!(
                    "{} is not a setting; did you mean \"settings\".\"console\".\"editor\"?",
                    at("\"editor\"")
                ),
                format!(
                    "{} is not a setting; did you mean \"settings\".\"theme\".\"appearance\"?",
                    at("\"appearance\"")
                ),
                format!(
                    "{} is not a setting; did you mean \"settings\".\"console\".\"editor\"?",
                    at("\"console\".\"edtor\"")
                ),
                format!(
                    "{} is not a setting; did you mean \"settings\".\"theme\".\"bazel_colors\"?",
                    at("\"theme\".\"bazel\"")
                ),
                format!(
                    "{} is not a setting; did you mean \"settings\".\"theme\".\"color_depth\"?",
                    at("\"theme\".\"colour_depth\"")
                ),
                format!(
                    "{} is not a setting; did you mean \"settings\".\"tips\".\"silence\"?",
                    at("\"tips\".\"silense\"")
                ),
                format!("{} is not a setting", at("\"zzzzzz\"")),
            ],
            "a top-level key is unsaid"
        );
        let inline = object(r#"{"settings": {"theme": {"extends": "ansi", "roles": {}, "x": 1}}}"#);
        assert!(unknown_settings(path, &inline).is_empty());
        // A theme's own keys in a selection say how to write a theme.
        let selection = object(
            r#"{"settings": {"theme": {"name": "aspect", "show_icons": true,
                "icons": {"lint": "x"}, "marks": {"passed": "y"}}}}"#,
        );
        assert_eq!(
            unknown_settings(path, &selection),
            ["icons", "marks"].map(|part| format!(
                "/r/.aspect/config.json {}",
                crate::settings::theme_only_message(part)
            ))
        );
        let repo = object(
            r#"{"settings": {"console": {"editor": "zed", "tui": "auto"},
                "theme": "ansi", "themes": {}, "tips": {"silence": []}}}"#,
        );
        assert_eq!(
            unknown_settings(path, &repo),
            Vec::<String>::new(),
            "every setting is read from either file"
        );
        assert!(unknown_settings(path, &object(r#"{"settings": 1}"#)).is_empty());
    }

    /// A key written with its dots under `"settings"` is no setting: a
    /// setting's says to nest it, a near one names it nested; any other is
    /// not a setting.
    #[test]
    fn a_dotted_key_under_settings_says_to_nest_it() {
        let object = |text: &str| match serde_json::from_str(text).unwrap() {
            serde_json::Value::Object(o) => o,
            _ => unreachable!(),
        };
        let path = Path::new("/r/.aspect/config.json");
        let text = r#"{"settings": {"console.editor": "zed", "tips.silence": [],
            "theme.name": "ansi", "foo.bar": 1, "console.edtor": "zed", "theme.nme": "x",
            "console": {"editor.x": 1}, "x.theme": 1, "consol": {"editor.x": 1, "editor": 1},
            "theme.x": 1, "them.e": 1}}"#;
        let ends = [
            r#""settings"."console.editor" is not a setting; write it nested: "settings": {"console": {"editor": ...}}"#,
            r#""settings"."tips.silence" is not a setting; write it nested: "settings": {"tips": {"silence": ...}}"#,
            r#""settings"."theme.name" is not a setting; write it nested: "settings": {"theme": {"name": ...}}"#,
            r#""settings"."foo.bar" is not a setting"#,
            r#""settings"."console.edtor" is not a setting; did you mean "settings": {"console": {"editor": ...}}?"#,
            r#""settings"."theme.nme" is not a setting; did you mean "settings": {"theme": {"name": ...}}?"#,
            r#""settings"."console"."editor.x" is not a setting; did you mean "settings"."console"."editor"?"#,
            r#""settings"."x.theme" is not a setting; did you mean "settings": {"theme": ...}?"#,
            r#""settings"."consol"."editor.x" is not a setting"#,
            r#""settings"."consol"."editor" is not a setting; did you mean "settings"."console"."editor"?"#,
            r#""settings"."theme.x" is not a setting; did you mean "settings": {"theme": ...}?"#,
            r#""settings"."them.e" is not a setting; did you mean "settings": {"theme": ...}?"#,
        ];
        let said = unknown_settings(path, &object(text));
        assert_eq!(said.len(), ends.len(), "{said:?}");
        for (said, end) in said.iter().zip(ends) {
            assert!(said.ends_with(end), "{said} / {end}");
        }
    }

    /// A key under `"settings"` named by a key's last word, case aside,
    /// or close to `theme`, is named with it; and `deployments` is said to
    /// go at the top level.
    #[test]
    fn a_key_directly_under_settings_finds_its_setting() {
        let object = |text: &str| match serde_json::from_str(text).unwrap() {
            serde_json::Value::Object(o) => o,
            _ => unreachable!(),
        };
        let path = Path::new("/r/.aspect/config.json");
        let said = unknown_settings(
            path,
            &object(
                r#"{"settings": {"name": "ansi", "Roles": {}, "silence": [], "thme": "ansi",
                    "deployments": []}}"#,
            ),
        );
        let ends = [
            r#""settings"."name" is not a setting; did you mean "settings"."theme"."name"?"#,
            r#""settings"."Roles" is not a setting; did you mean "settings"."theme"."roles"?"#,
            r#""settings"."silence" is not a setting; did you mean "settings"."tips"."silence"?"#,
            r#""settings"."thme" is not a setting; did you mean "settings"."theme"?"#,
            r#""settings"."deployments" is not a setting; deployments goes at the top level, where `aspect auth` keeps it"#,
        ];
        assert_eq!(said.len(), ends.len(), "{said:?}");
        for (said, end) in said.iter().zip(ends) {
            assert!(said.ends_with(end), "{said} / {end}");
        }
        let said = unknown_settings(path, &object(r#"{"settings": {"colour_depth": 16}}"#));
        assert!(
            said[0].ends_with(r#"did you mean "settings"."theme"."color_depth"?"#),
            "{said:?}"
        );
    }

    /// `theme` is a candidate for a last word too, any case, and a mistyped
    /// group's fields find their settings.
    #[test]
    fn theme_and_mistyped_groups_find_their_settings() {
        let object = |text: &str| match serde_json::from_str(text).unwrap() {
            serde_json::Value::Object(o) => o,
            _ => unreachable!(),
        };
        let path = Path::new("/r/.aspect/config.json");
        let said = unknown_settings(
            path,
            &object(
                r#"{"settings": {"console": {"theme": 1}, "tips": {"theme": 1},
                    "theme": {"theme": 1}, "THEME": 1, "tip": {"silence": []},
                    "consol": {"editor": "zed"}}}"#,
            ),
        );
        for (typed, meant) in [
            (r#""console"."theme""#, r#""theme""#),
            (r#""tips"."theme""#, r#""theme""#),
            (r#""theme"."theme""#, r#""theme""#),
            (r#""THEME""#, r#""theme""#),
            (r#""tip"."silence""#, r#""tips"."silence""#),
            (r#""consol"."editor""#, r#""console"."editor""#),
        ] {
            let end =
                format!(r#""settings".{typed} is not a setting; did you mean "settings".{meant}?"#);
            assert!(said.iter().any(|s| s.ends_with(&end)), "{end}: {said:?}");
        }
    }

    /// Each snapshot read keeps its warnings until they are flushed.
    #[test]
    fn a_snapshot_keeps_its_warnings_for_later() {
        caching_on();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"settings": {"nope": 1}}"#).unwrap();
        assert!(snapshot(&path).is_ok());
        let shown = path.display().to_string();
        let pending = PENDING.lock().unwrap().clone();
        assert!(
            pending
                .iter()
                .any(|w| w.text.starts_with(&shown) && w.text.contains("\"nope\" is not a setting")),
            "{pending:?}"
        );
    }

    /// A write named through `..`, or through the real folder behind a
    /// symbolic link the reader took (a linked `HOME`), drops the same
    /// snapshot; so does removing the folder that holds it.
    #[cfg(unix)]
    #[test]
    fn forget_names_a_file_however_its_path_is_spelled() {
        caching_on();
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(real.join(".aspect")).unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("home")).unwrap();
        let read_as = dir.path().join("home/.aspect/config.json");
        let editor = |value: &str| {
            std::fs::write(
                real.join(".aspect/config.json"),
                format!(r#"{{"settings": {{"console": {{"editor": "{value}"}}}}}}"#),
            )
            .unwrap()
        };
        editor("zed");
        assert_eq!(super::editor(&read_as), Ok(Some("zed".into())));
        let mut before = "zed";
        for (written_as, value) in [
            (real.join(".aspect/../.aspect/config.json"), "vscode"),
            (
                dir.path().join("home/../real/.aspect/config.json"),
                "cursor",
            ),
        ] {
            editor(value);
            assert_eq!(super::editor(&read_as), Ok(Some(before.into())), "unseen");
            forget(&written_as);
            assert_eq!(
                super::editor(&read_as),
                Ok(Some(value.into())),
                "{}",
                written_as.display()
            );
            before = value;
        }
        editor("idea");
        forget(&dir.path().join("real/.aspect/../.aspect"));
        assert_eq!(
            super::editor(&read_as),
            Ok(Some("idea".into())),
            "the folder"
        );
    }

    /// A write a shape stops says it in full while its warning is queued
    /// (taking it off the queue, others kept), and refers back to one
    /// already printed.
    #[test]
    fn a_write_error_says_a_shape_once() {
        let path = PathBuf::from("/write-error-test/.aspect/config.json");
        let shape = ShapeBreak::Setting("console".into());
        let warning = |shape: ShapeBreak, text: &str| Warning {
            path: path.clone(),
            breaks_at: Some(shape),
            text: text.into(),
        };
        let error = || -> anyhow::Error {
            ShapeError {
                path: path.clone(),
                breaks_at: shape.clone(),
                full: "full; nothing written".into(),
                brief: "brief".into(),
            }
            .into()
        };
        queue_warning(warning(shape.clone(), "the shape"));
        queue_warning(warning(ShapeBreak::Setting("tips".into()), "another shape"));
        assert_eq!(write_error(&error(), true), "full; nothing written");
        let pending = PENDING.lock().unwrap().clone();
        assert!(
            !pending.iter().any(|w| w.text == "the shape"),
            "{pending:?}"
        );
        assert!(pending.iter().any(|w| w.text == "another shape"), "kept");
        PRINTED
            .lock()
            .unwrap()
            .push((snapshot_key(&path), shape.clone()));
        assert_eq!(
            write_error(&error(), true),
            "nothing written: brief, as warned above"
        );
        assert_eq!(
            write_error(&anyhow::anyhow!("a value"), true),
            "a value",
            "anything else as it is"
        );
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
        assert_eq!(tui_mode_at(&path), (Some(TuiMode::Auto), None));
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
            (None, None),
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
            keys.warnings[0]
                .text
                .contains(r#""settings"."themes" is [], not an object of themes"#),
            "{keys:?}"
        );
        assert!(keys.themes.is_empty());
        assert_eq!(keys.theme, Some(serde_json::json!("ansi")), "the rest kept");
        std::fs::write(&path, r#"{"settings": {"theme": 5}}"#).unwrap();
        let keys = theme(&path).unwrap();
        assert_eq!(keys.theme, None);
        assert!(keys.warnings[0].text.contains(
            r#""settings"."theme" is 5, not a theme name, a family name or an object; ignoring it"#
        ));
        std::fs::write(&path, r#"{"settings": 1}"#).unwrap();
        assert!(
            theme(&path)
                .unwrap_err()
                .contains(r#""settings" is 1, not an object"#)
        );
        std::fs::write(&path, "{").unwrap();
        assert_eq!(
            theme(&path).unwrap_err(),
            parse_from_disk(&path).unwrap_err().text
        );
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
                .contains("is 5, not a theme name")
        );
        let nested = object(r#"{"settings": {"tips": 1}}"#);
        assert_eq!(
            setting(&nested, "tips.silence"),
            Err(r#""settings"."tips" is 1, not an object"#.into())
        );
    }
}
