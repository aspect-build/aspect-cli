//! Writing a `config.json`: the user's `~/.aspect/config.json`, or a
//! repository's `.aspect/config.json` (`aspect settings --repo`), and the
//! `tips.silence` setting of both.
//!
//! [`update`] is the one writer (`aspect auth` and `aspect settings` both go
//! through it). It runs a read-modify-write while holding an exclusive
//! `flock` of a lock file beside the config as named (`.config.json.lock` in
//! `~/.aspect`, also when the config is a symlink), so concurrent CLIs never
//! lose each other's changes; a repository's file is written under the
//! user's lock ([`update_locked_by`]), which leaves no lock file in the
//! checkout. Where no lock can be taken (some NFS and FUSE homes) it writes
//! without one, with a warning once when that write succeeds; on Windows it
//! takes none. It writes a temp file beside the config and renames it over,
//! then syncs the directory, keeping the file's mode and every key the change
//! does not touch. The JSON is rewritten with two-space indents, the keys in
//! their order. A symlinked file, dangling or not, is written through to its
//! target. A file that is read-only, owned by another user (the rename would
//! replace it with one of this user's) or not a JSON object is refused; an
//! empty file is `{}`.
//!
//! [`update_setting`] writes one setting under `"settings"`, where every
//! setting lives (`crate::config_json::setting`); [`edit_list`] edits a
//! list setting there. Where no lock can be taken, or the folder of another
//! file's lock cannot be made (a repository's file under the user's lock),
//! the write goes on without it, with the warning; for the user's own file,
//! a folder that cannot be made is an error.
//! `tips.silence` is a list of tip ids: `{"settings": {"tips": {"silence":
//! ["<id>", ...]}}}` silences those tips. Both the user's file and a
//! repository's may set it, and their lists join a task's `--tips:silence`
//! and its `config.axl`'s ([`config_silence`]).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// Apply `change` to the top-level object of the `config.json` at `path` and
/// write it back when `change` returns true (the file changed), all under the
/// file's lock (see the module docs). Creates the directory and the file when
/// missing. Fails, writing nothing, when the file is read-only, another
/// user's or not a JSON object, since its other keys could not be kept, or
/// when `change` fails. Returns what `change` did.
pub(crate) fn update(
    path: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> anyhow::Result<bool>,
) -> anyhow::Result<bool> {
    update_locked_by(path, path, change)
}

/// [`update`], under the lock of the config at `lock_of` rather than
/// `path`'s own.
pub(crate) fn update_locked_by(
    path: &Path,
    lock_of: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> anyhow::Result<bool>,
) -> anyhow::Result<bool> {
    update_warning(path, lock_of, change, |w| {
        if crate::config_json::not_yet_warned(w) {
            crate::diag::warn(w)
        }
    })
}

/// [`update_locked_by`], handing `warn` what it would warn about: only that
/// it wrote without a lock, and only once the write succeeded, so a write
/// that fails says so alone.
fn update_warning(
    path: &Path,
    lock_of: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> anyhow::Result<bool>,
    warn: impl FnOnce(&str),
) -> anyhow::Result<bool> {
    let target = target(path);
    for dir in [path.parent(), target.parent()].into_iter().flatten() {
        create_dir(dir)?;
    }
    // Another file's lock (a repository's file under the user's): its
    // folder is made where it can be, and otherwise the write goes on
    // without the lock, as for any lock that cannot be taken.
    if let Some(dir) = lock_of.parent().filter(|d| Some(*d) != target.parent()) {
        let _ = create_dir(dir);
    }
    let (_lock, unlocked) = match lock(lock_of) {
        Ok(lock) => (Some(lock), None),
        Err(e) => (None, Some(e)),
    };
    if let Ok(meta) = fs::metadata(&target) {
        refuse(&target, &meta, None)?;
    }
    // From disk, never the run's snapshot: a concurrent edit is kept.
    let mut object = crate::config_json::parse_from_disk(&target)
        .map_err(|e| crate::config_json::ShapeError {
            path: path.to_path_buf(),
            breaks_at: crate::config_json::ShapeBreak::File,
            full: format!("{}; nothing written", e.text),
            brief: crate::config_json::file_brief(path, e.kind),
        })?
        .unwrap_or_default();
    if !change(&mut object)? {
        return Ok(false);
    }
    let text = serde_json::to_string_pretty(&object)
        .map_err(|e| anyhow::anyhow!("failed to serialize {}: {e}", target.display()))?
        + "\n";
    replace(&target, text.as_bytes())?;
    for written in [path, target.as_path()] {
        crate::config_json::replace_snapshot(written, &object);
    }
    if let Some(e) = unlocked {
        warn(&format!(
            "cannot lock {} ({e}), so {} was written without a lock; a concurrent change may be lost",
            lock_path(lock_of).display(),
            target.display()
        ));
    }
    Ok(true)
}

/// Make `dir` and its parents; a dangling symbolic link in the way is
/// named as one, rather than as a file that exists.
fn create_dir(dir: &Path) -> anyhow::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| {
        let dangling = dir
            .ancestors()
            .find(|a| fs::symlink_metadata(a).is_ok_and(|m| m.is_symlink()) && !a.exists());
        match dangling {
            Some(link) => anyhow::anyhow!(
                "failed to create {}: {} is a symbolic link to nothing ({})",
                dir.display(),
                link.display(),
                fs::read_link(link)
                    .map(|t| t.display().to_string())
                    .unwrap_or_default()
            ),
            None => anyhow::anyhow!("failed to create {}: {e}", dir.display()),
        }
    })
}

/// Set the setting `key` (dotted, `tips.silence`) of the `config.json` at
/// `path` to what `change` makes of its value under `"settings"` now
/// (`None` when unset; it returns `None` to remove it), in one
/// [`update_locked_by`] under `lock_of`'s lock. An object a removal leaves
/// empty goes too, `"settings"` included. Returns whether the file
/// changed. Fails, writing nothing, when `change` fails or the file's shape
/// on the way to `key` is not objects (`crate::config_json::setting`).
pub(crate) fn update_setting(
    path: &Path,
    lock_of: &Path,
    key: &str,
    change: impl FnOnce(Option<&Value>) -> anyhow::Result<Option<Value>>,
) -> anyhow::Result<bool> {
    update_locked_by(path, lock_of, |object| {
        let current = crate::config_json::setting(object, key)
            .map_err(|e| {
                let breaks_at = crate::config_json::shape_break(object, key);
                crate::config_json::ShapeError {
                    path: path.to_path_buf(),
                    full: format!("{} {e}; nothing written", crate::config_json::tilde(path)),
                    brief: format!(
                        "{} {} is not an object",
                        crate::config_json::tilde(path),
                        crate::config_json::shape_spelled(&breaks_at)
                    ),
                    breaks_at,
                }
            })?
            .cloned();
        let new = change(current.as_ref())?;
        if new == current {
            return Ok(false);
        }
        let parts: Vec<&str> = key.split('.').collect();
        let settings = object
            .entry("settings")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(settings) = settings {
            match new {
                Some(value) => insert(settings, &parts, value),
                None => remove(settings, &parts),
            }
            if settings.is_empty() {
                object.shift_remove("settings");
            }
        }
        Ok(true)
    })
}

/// Put `value` at `parts` under `object`, making the objects on the way;
/// each step is an object or missing ([`update_setting`] checked).
fn insert(object: &mut Map<String, Value>, parts: &[&str], value: Value) {
    let (last, steps) = parts.split_last().expect("a key has a part");
    let mut here = object;
    for step in steps {
        let next = here
            .entry(step.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(next) = next else {
            return;
        };
        here = next;
    }
    here.insert(last.to_string(), value);
}

/// Remove `parts` from `object`, then each object on the way it leaves
/// empty, the other keys kept in their order.
fn remove(object: &mut Map<String, Value>, parts: &[&str]) {
    let Some((first, rest)) = parts.split_first() else {
        return;
    };
    if rest.is_empty() {
        object.shift_remove(*first);
        return;
    }
    if let Some(Value::Object(next)) = object.get_mut(*first) {
        remove(next, rest);
        if next.is_empty() {
            object.shift_remove(*first);
        }
    }
}

/// Why the existing file at `path` (`meta`) must not be replaced by a file
/// owned by `uid` (`None` to skip that check): it is read-only, or another
/// user's.
fn refuse(path: &Path, meta: &fs::Metadata, uid: Option<u32>) -> anyhow::Result<()> {
    if meta.permissions().readonly() {
        anyhow::bail!(
            "{} is read-only; nothing written",
            crate::config_json::tilde(path)
        );
    }
    #[cfg(unix)]
    if let Some(uid) = uid {
        let owner = std::os::unix::fs::MetadataExt::uid(meta);
        if owner != uid {
            anyhow::bail!(
                "{} is owned by another user (uid {owner}); nothing written",
                crate::config_json::tilde(path)
            );
        }
    }
    let _ = uid;
    Ok(())
}

/// The file `path` names: itself, or, through each symlink, what it points
/// at, whether or not that exists.
fn target(path: &Path) -> PathBuf {
    let mut path = path.to_path_buf();
    for _ in 0..40 {
        let Ok(link) = fs::read_link(&path) else {
            break;
        };
        path = match path.parent() {
            Some(parent) => parent.join(link),
            None => link,
        };
    }
    path
}

/// The lock file of the config at `path`: `.<name>.lock` beside it, as
/// named rather than as resolved, so a config linked into a dotfiles
/// checkout leaves nothing there.
fn lock_path(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.lock"))
}

/// A held [`lock`]: released on drop.
#[cfg(unix)]
pub(crate) type FileLock = nix::fcntl::Flock<fs::File>;
#[cfg(not(unix))]
pub(crate) type FileLock = ();

/// An exclusive advisory `flock` of [`lock_path`], opened read-write (an NFS
/// lock needs a writable descriptor) and created readable by this user
/// alone; released on drop. Else why none can be taken.
///
/// `flock` belongs to the open file description, so two calls block each other
/// even from threads of one process, not only across processes.
#[cfg(unix)]
pub(crate) fn lock(path: &Path) -> Result<FileLock, String> {
    nix::fcntl::Flock::lock(open_lock_file(path)?, nix::fcntl::FlockArg::LockExclusive)
        .map_err(|(_, e)| e.to_string())
}

#[cfg(not(unix))]
pub(crate) fn lock(_path: &Path) -> Result<FileLock, String> {
    Ok(())
}

/// [`lock`] without waiting: `None` while another holder has it.
#[cfg(unix)]
pub(crate) fn try_lock(path: &Path) -> Result<Option<FileLock>, String> {
    match nix::fcntl::Flock::lock(
        open_lock_file(path)?,
        nix::fcntl::FlockArg::LockExclusiveNonblock,
    ) {
        Ok(held) => Ok(Some(held)),
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => Ok(None),
        Err((_, e)) => Err(e.to_string()),
    }
}

#[cfg(not(unix))]
pub(crate) fn try_lock(_path: &Path) -> Result<Option<FileLock>, String> {
    Ok(Some(()))
}

/// [`lock_path`] of `path`, opened for [`lock`].
#[cfg(unix)]
fn open_lock_file(path: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path(path))
        .map_err(|e| e.to_string())
}

/// Replace `path` whole with `bytes` through a temp file in its directory,
/// given `path`'s mode when it exists, then sync the directory so the rename
/// is durable. Refuses to replace a file whose owner is not the temp file's
/// ([`refuse`]): this process's user.
fn replace(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let failed = |e: std::io::Error| anyhow::anyhow!("failed to write {}: {e}", path.display());
    let result = (|| {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(failed)?;
        if let Ok(meta) = fs::metadata(path) {
            #[cfg(unix)]
            let ours = Some(std::os::unix::fs::MetadataExt::uid(
                &file.metadata().map_err(failed)?,
            ));
            #[cfg(not(unix))]
            let ours = None;
            refuse(path, &meta, ours)?;
            file.set_permissions(meta.permissions()).map_err(failed)?;
        }
        file.write_all(bytes).map_err(failed)?;
        file.sync_all().map_err(failed)?;
        fs::rename(&temp, path).map_err(failed)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
        return result;
    }
    // Not every filesystem syncs a directory; the file is written either way.
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

/// The user's `config.json`, or `path` when given.
pub(crate) fn path_or_user(path: Option<&str>) -> anyhow::Result<PathBuf> {
    match path {
        Some(path) => Ok(PathBuf::from(path)),
        None => crate::config_json::user_path(),
    }
}

/// The ids in the `tips.silence` setting of the `config.json` at `path`
/// (`crate::config_json::setting`), and a warning naming the file for each
/// entry that is not a tip id ([`valid_id`]), which is left out, the rest
/// kept. Empty when the file or a key is missing, else an error naming the
/// file: the file's own (`crate::config_json::snapshot`), or that a step on
/// the way is not an object or `silence` not a list.
pub(crate) fn read_silence(path: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let Some(object) = crate::config_json::snapshot(path)? else {
        return Ok(Default::default());
    };
    silence_of(&object, path).map(|(ids, warnings, _)| (ids, warnings))
}

/// [`read_silence`] of the top-level `object` of the `config.json` at
/// `path`, and whether the file sets the list at all.
pub(crate) fn silence_of(
    object: &Map<String, Value>,
    path: &Path,
) -> Result<(Vec<String>, Vec<String>, bool), String> {
    let shown = crate::config_json::tilde(path);
    let (entries, set) = silence_list(object).map_err(|e| format!("{shown} {e}"))?;
    let mut ids = Vec::new();
    let mut warnings = Vec::new();
    for entry in entries {
        match entry.as_str().filter(|id| valid_id(id)) {
            Some(id) => ids.push(id.to_owned()),
            None => {
                let hint = match entry.as_str() {
                    Some(id) if id.contains(',') => "; split it into list items ([\"x\", \"y\"])",
                    _ => "",
                };
                warnings.push(format!(
                    "{shown} {} {entry} is not a tip id, so it silences nothing{hint}",
                    crate::config_json::spelled(SILENCE)
                ));
            }
        }
    }
    Ok((ids, warnings, set))
}

/// The ids [`read_silence`] reads, its warnings dropped.
#[cfg(test)]
pub(crate) fn tips_silence(path: &Path) -> Result<Vec<String>, String> {
    read_silence(path).map(|(ids, _)| ids)
}

/// The tips silenced by the `config.json` files: `tips.silence` of `user`
/// and of `repo`, each empty when its path is `None`, and a warning for each
/// invalid file, whose ids are left out, and for each entry that is not a
/// tip id. A file's own warning is worded as every reader of it words it,
/// so it shows once.
pub(crate) struct ConfigSilence {
    pub user: Vec<String>,
    pub repo: Vec<String>,
    pub warnings: Vec<crate::config_json::Warning>,
}

pub(crate) fn config_silence(user: Option<&Path>, repo: Option<&Path>) -> ConfigSilence {
    let mut warnings = Vec::new();
    let mut read = |path: Option<&Path>| {
        let Some(path) = path else {
            return Vec::new();
        };
        let warning = |breaks_at, text| crate::config_json::Warning {
            path: path.to_path_buf(),
            breaks_at,
            text,
        };
        match read_silence(path) {
            Ok((ids, bad)) => {
                warnings.extend(bad.into_iter().map(|text| warning(None, text)));
                ids
            }
            Err(e) => {
                warnings.push(warning(
                    Some(crate::config_json::file_shape_break(path, SILENCE)),
                    format!("{e}; ignoring it"),
                ));
                Vec::new()
            }
        }
    };
    let (user, repo) = (read(user), read(repo));
    ConfigSilence {
        user,
        repo,
        warnings,
    }
}

/// The setting that silences tips.
pub(crate) const SILENCE: &str = "tips.silence";

/// `object`'s `tips.silence` entries, as written, and whether it has the
/// list; or what is wrong with its shape: a step on the way not an object,
/// or `silence` not a list.
fn silence_list(object: &Map<String, Value>) -> Result<(Vec<Value>, bool), String> {
    match crate::config_json::setting(object, SILENCE)? {
        None => Ok((Vec::new(), false)),
        Some(Value::Array(entries)) => Ok((entries.clone(), true)),
        Some(other) => Err(format!(
            "{} is {other}, not a list of tip ids",
            crate::config_json::spelled(SILENCE)
        )),
    }
}

/// Whether `id` can be a tip's id: not empty, and no whitespace or comma
/// (`--tips:silence=a,b` is one id, so a comma there is always a mistake).
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c == ',')
}

/// Add `ids` to (`add`) or remove them from (`!add`) the list setting `key`
/// of the `config.json` at `path`, in one [`update_setting`] under
/// `lock_of`'s lock. A list left empty is removed. Returns whether the
/// file changed: false when each id was already in (or out of) the list.
/// Fails, writing nothing, on a value that is not a list, and on a file
/// whose shape it cannot keep. Entries the list holds that are of no use are kept
/// as written: they are the user's to fix, and the reader warns about them.
pub(crate) fn edit_list(
    path: &Path,
    lock_of: &Path,
    key: &str,
    ids: &[String],
    add: bool,
) -> anyhow::Result<bool> {
    update_setting(path, lock_of, key, |current| {
        let mut list = match current {
            None => Vec::new(),
            Some(Value::Array(list)) => list.clone(),
            Some(other) => {
                let what = if key == SILENCE {
                    "a list of tip ids"
                } else {
                    "a list"
                };
                let at = format!(
                    "{} {}",
                    crate::config_json::tilde(path),
                    crate::config_json::spelled(key)
                );
                return Err(crate::config_json::ShapeError {
                    path: path.to_path_buf(),
                    breaks_at: crate::config_json::ShapeBreak::Setting(key.to_owned()),
                    full: format!("{at} is {other}, not {what}; nothing written"),
                    brief: format!("{at} is not {what}"),
                }
                .into());
            }
        };
        for id in ids {
            let listed = list.iter().any(|i| i.as_str() == Some(id));
            if add && !listed {
                list.push(Value::String(id.clone()));
            } else if !add && listed {
                list.retain(|i| i.as_str() != Some(id));
            }
        }
        Ok((!list.is_empty()).then_some(Value::Array(list)))
    })
}

/// Add `ids` to (`silence`) or remove them from (`!silence`) `tips.silence`
/// of the `config.json` at `path` ([`edit_list`], under its own lock).
/// Fails, writing nothing, on any id that is empty or holds whitespace or a
/// comma, and on a file whose shape it cannot keep.
pub(crate) fn set_tips_silenced(
    path: &Path,
    ids: &[String],
    silence: bool,
) -> anyhow::Result<bool> {
    if let Some(bad) = ids.iter().find(|id| !valid_id(id)) {
        anyhow::bail!("{bad:?} is not a tip id; nothing written");
    }
    edit_list(path, path, SILENCE, ids, silence)
}

/// [`set_tips_silenced`] of one id.
#[cfg(test)]
fn set_tip_silenced(path: &Path, id: &str, silence: bool) -> anyhow::Result<bool> {
    set_tips_silenced(path, &[id.to_owned()], silence)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn tips_silence_reads_the_list_and_reports_a_missing_file_or_key_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert_eq!(tips_silence(&path), Ok(vec![]), "missing file");
        fs::write(&path, r#"{"settings": {"console": {"editor": "zed"}}}"#).unwrap();
        assert_eq!(tips_silence(&path), Ok(vec![]), "missing tips");
        fs::write(&path, r#"{"settings": {"tips": {}}}"#).unwrap();
        assert_eq!(tips_silence(&path), Ok(vec![]), "missing silence");
        fs::write(&path, r#"{"tips": {"silence": ["top"]}}"#).unwrap();
        assert_eq!(tips_silence(&path), Ok(vec![]), "the top level is not read");
        fs::write(&path, r#"{"settings": {"tips": {"silence": ["a", "b"]}}}"#).unwrap();
        assert_eq!(tips_silence(&path), Ok(vec!["a".into(), "b".into()]));
    }

    #[test]
    fn tips_silence_refuses_an_invalid_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for (text, wanted) in [
            (
                r#"{"settings": {"tips": ["a"]}}"#,
                "\"settings\".\"tips\" is [\"a\"], not an object",
            ),
            (
                r#"{"settings": {"tips": {"silence": "a"}}}"#,
                "is \"a\", not a list of tip ids",
            ),
            ("[]", "is not a JSON object"),
            ("{", "failed to parse"),
        ] {
            fs::write(&path, text).unwrap();
            let err = tips_silence(&path).unwrap_err();
            assert!(err.contains(wanted), "{text}: {err}");
            assert!(err.contains(&path.display().to_string()), "{text}: {err}");
        }
    }

    /// One entry that is not a tip id is dropped with a warning naming the
    /// file, as a bad flag or config.axl id is; the list's other ids count.
    #[test]
    fn a_bad_entry_drops_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{"settings": {"tips": {"silence": ["a", 1, "", "b c", "x,y", "d"]}}}"#,
        )
        .unwrap();
        let (ids, warnings) = read_silence(&path).unwrap();
        assert_eq!(ids, ["a", "d"]);
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        for w in &warnings {
            assert!(w.contains(&path.display().to_string()), "{w}");
            assert!(w.contains("is not a tip id, so it silences nothing"), "{w}");
        }
        assert!(
            warnings[3].contains("\"x,y\"") && warnings[3].contains("split it into list items")
        );
        assert!(!warnings[0].contains("split"), "{}", warnings[0]);
        let found = config_silence(Some(&path), None);
        assert_eq!(found.user, ["a", "d"]);
        assert_eq!(found.warnings.len(), 4);

        // The writer keeps the bad entries as written, for the user to fix.
        assert!(set_tip_silenced(&path, "e", true).unwrap());
        assert!(set_tip_silenced(&path, "a", false).unwrap());
        assert_eq!(
            read_json(&path),
            serde_json::json!({"settings": {"tips": {"silence": [1, "", "b c", "x,y", "d", "e"]}}})
        );
    }

    #[test]
    fn config_silence_reads_both_files_and_warns_on_an_invalid_one() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let repo = dir.path().join("repo.json");
        fs::write(&user, r#"{"settings": {"tips": {"silence": ["a", "b"]}}}"#).unwrap();
        fs::write(&repo, r#"{"settings": {"tips": {"silence": ["b", "c"]}}}"#).unwrap();
        let found = config_silence(Some(&user), Some(&repo));
        assert_eq!(found.user, ["a", "b"]);
        assert_eq!(found.repo, ["b", "c"]);
        assert!(found.warnings.is_empty());
        fs::write(&repo, r#"{"settings": {"tips": {"silence": "c"}}}"#).unwrap();
        let found = config_silence(Some(&user), Some(&repo));
        assert_eq!(found.user, ["a", "b"], "the valid one kept");
        assert!(found.repo.is_empty());
        assert!(
            found.warnings[0].text.contains("repo.json"),
            "{:?}",
            found.warnings
        );
        assert!(found.warnings[0].text.ends_with("; ignoring it"));
        let found = config_silence(None, None);
        assert!(found.user.is_empty() && found.repo.is_empty() && found.warnings.is_empty());
    }

    #[test]
    fn silencing_creates_a_missing_file_and_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("home").join(".aspect").join("config.json");
        assert!(set_tip_silenced(&path, "remote-miss", true).unwrap());
        assert_eq!(
            read_json(&path),
            serde_json::json!({"settings": {"tips": {"silence": ["remote-miss"]}}})
        );
    }

    #[test]
    fn silencing_is_idempotent_and_unsilencing_removes_the_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(set_tip_silenced(&path, "a", true).unwrap());
        assert!(
            !set_tip_silenced(&path, "a", true).unwrap(),
            "already silenced"
        );
        assert!(set_tip_silenced(&path, "b", true).unwrap());
        assert_eq!(tips_silence(&path), Ok(vec!["a".into(), "b".into()]));
        assert!(set_tip_silenced(&path, "a", false).unwrap());
        assert!(!set_tip_silenced(&path, "a", false).unwrap(), "already out");
        assert_eq!(tips_silence(&path), Ok(vec!["b".into()]));
        let missing = dir.path().join("missing.json");
        assert!(!set_tip_silenced(&missing, "a", false).unwrap());
        assert!(!missing.exists(), "an unsilence of nothing writes nothing");
    }

    #[test]
    fn silencing_keeps_the_other_keys_and_the_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{"deployments": [{"name": "x"}], "settings": {"console": {"editor": "zed"}, "tips": {"later": 1}}}"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(set_tip_silenced(&path, "a", true).unwrap());
        assert_eq!(
            read_json(&path),
            serde_json::json!({
                "deployments": [{"name": "x"}],
                "settings": {"console": {"editor": "zed"}, "tips": {"later": 1, "silence": ["a"]}},
            })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != "config.json" && n != ".config.json.lock")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn silencing_refuses_a_file_or_tips_it_cannot_keep() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for text in [
            "[]",
            "{",
            r#"{"settings": {"tips": {"silence": "a"}}}"#,
            r#"{"settings": {"tips": 1}}"#,
        ] {
            fs::write(&path, text).unwrap();
            let err = set_tip_silenced(&path, "a", true).unwrap_err().to_string();
            assert!(err.contains("nothing written"), "{text}: {err}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text, "left as it was");
        }
        assert!(set_tip_silenced(&path, "", true).is_err());
        assert!(set_tip_silenced(&path, "a b", true).is_err());
    }

    #[test]
    fn the_lock_file_is_the_users_alone_and_an_unlockable_one_still_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(set_tip_silenced(&path, "a", true).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let lock = dir.path().join(".config.json.lock");
            let mode = fs::metadata(&lock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            // A lock that cannot be opened read-write, as on a home whose
            // filesystem refuses locks: the write goes on without it.
            fs::remove_file(&lock).unwrap();
            fs::create_dir(&lock).unwrap();
            let mut warned = Vec::new();
            let add = |object: &mut Map<String, Value>| {
                object.insert("k".into(), 1.into());
                Ok(true)
            };
            assert!(update_warning(&path, &path, add, |w| warned.push(w.to_owned())).unwrap());
            assert!(
                warned[0].contains("was written without a lock"),
                "{warned:?}"
            );
            assert!(set_tip_silenced(&path, "b", true).unwrap());
            assert_eq!(tips_silence(&path), Ok(vec!["a".into(), "b".into()]));
        }
    }

    /// A read-only `~/.aspect` can neither be locked nor written: one error,
    /// no warning about the lock.
    #[cfg(unix)]
    #[test]
    fn a_read_only_directory_is_one_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let aspect = dir.path().join(".aspect");
        fs::create_dir(&aspect).unwrap();
        fs::set_permissions(&aspect, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(aspect.join("probe"), "").is_ok() {
            // Root writes a read-only directory anyway.
            return;
        }
        let path = aspect.join("config.json");
        let mut warned = Vec::new();
        let add = |object: &mut Map<String, Value>| {
            object.insert("k".into(), 1.into());
            Ok(true)
        };
        let err = update_warning(&path, &path, add, |w| warned.push(w.to_owned()));
        fs::set_permissions(&aspect, fs::Permissions::from_mode(0o755)).unwrap();
        let err = err.unwrap_err().to_string();
        assert!(err.contains("failed to write"), "{err}");
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[cfg(unix)]
    #[test]
    fn another_users_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "{}").unwrap();
        let meta = fs::metadata(&path).unwrap();
        let owner = std::os::unix::fs::MetadataExt::uid(&meta);
        assert!(refuse(&path, &meta, Some(owner)).is_ok());
        assert!(refuse(&path, &meta, None).is_ok());
        let err = refuse(&path, &meta, Some(owner + 1))
            .unwrap_err()
            .to_string();
        assert!(err.contains("is owned by another user"), "{err}");
        assert!(err.contains(&path.display().to_string()), "{err}");
    }

    /// The lock stays in `~/.aspect` beside the link, not in the dotfiles
    /// checkout the link points into.
    #[cfg(unix)]
    #[test]
    fn the_lock_is_beside_a_symlink_not_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let aspect = dir.path().join(".aspect");
        let dotfiles = dir.path().join("dotfiles");
        fs::create_dir_all(&aspect).unwrap();
        fs::create_dir_all(&dotfiles).unwrap();
        let link = aspect.join("config.json");
        std::os::unix::fs::symlink(dotfiles.join("aspect.json"), &link).unwrap();
        assert!(set_tip_silenced(&link, "a", true).unwrap());
        assert!(aspect.join(".config.json.lock").exists());
        let in_dotfiles: Vec<_> = fs::read_dir(&dotfiles)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(in_dotfiles, ["aspect.json"]);
    }

    #[test]
    fn a_comma_is_no_tip_id() {
        assert!(!valid_id("a,b"));
        assert!(!valid_id("a b"));
        assert!(!valid_id(""));
        assert!(valid_id("remote-miss"));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let err = set_tip_silenced(&path, "a,b", true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"a,b\" is not a tip id"), "{err}");
    }

    #[test]
    fn an_empty_file_is_an_empty_object_and_a_bom_or_comment_is_refused_saying_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, " \n").unwrap();
        assert_eq!(tips_silence(&path), Ok(vec![]));
        assert!(set_tip_silenced(&path, "a", true).unwrap());
        assert_eq!(
            read_json(&path),
            serde_json::json!({"settings": {"tips": {"silence": ["a"]}}})
        );
        for (text, why) in [
            ("\u{feff}{}", "byte order mark"),
            ("{\n  // mine\n}", "holds a comment"),
        ] {
            fs::write(&path, text).unwrap();
            let err = set_tip_silenced(&path, "b", true).unwrap_err().to_string();
            assert!(
                err.contains(why) && err.contains("nothing written"),
                "{err}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text, "left as it was");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_file_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let err = set_tip_silenced(&path, "a", true).unwrap_err().to_string();
        assert!(err.contains("is read-only"), "{err}");
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
    }

    #[test]
    fn one_bad_id_writes_none_of_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let ids = ["a".to_owned(), "b c".to_owned(), "d".to_owned()];
        let err = set_tips_silenced(&path, &ids, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"b c\" is not a tip id"), "{err}");
        assert!(!path.exists(), "nothing written");
        let ids = ["a".to_owned(), "d".to_owned(), "a".to_owned()];
        assert!(set_tips_silenced(&path, &ids, true).unwrap());
        assert_eq!(tips_silence(&path), Ok(vec!["a".into(), "d".into()]));
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_is_written_through_to_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("config.json");
        std::os::unix::fs::symlink("dotfiles/aspect.json", &link).unwrap();
        assert!(set_tip_silenced(&link, "a", true).unwrap());
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let target = dir.path().join("dotfiles/aspect.json");
        assert_eq!(tips_silence(&target), Ok(vec!["a".into()]));
    }

    #[test]
    fn silencing_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles.json");
        fs::write(&target, r#"{"editor": "zed"}"#).unwrap();
        let link = dir.path().join("config.json");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(set_tip_silenced(&link, "a", true).unwrap());
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(tips_silence(&target), Ok(vec!["a".into()]));
        }
    }

    /// Writers in parallel threads each add their own id; none is lost. The
    /// lock is a `flock`, which is per open file, so threads contend as
    /// processes do.
    #[test]
    fn concurrent_writers_lose_no_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".aspect").join("config.json");
        let ids: Vec<String> = (0..32).map(|i| format!("tip-{i}")).collect();
        std::thread::scope(|s| {
            for id in &ids {
                let path = &path;
                s.spawn(move || set_tip_silenced(path, id, true).unwrap());
            }
        });
        let mut got = tips_silence(&path).unwrap();
        got.sort();
        let mut wanted = ids.clone();
        wanted.sort();
        assert_eq!(got, wanted);
    }
    /// A write goes under `"settings"`, the other keys kept; a top-level
    /// copy is not read and is left alone; setting what is already there
    /// writes nothing, and an emptied `"settings"` goes.
    #[test]
    fn a_setting_is_written_under_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"deployments": {"d": {}}, "editor": "zed"}"#).unwrap();
        let set = |key: &str, value: Option<Value>| {
            update_setting(&path, &path, key, |_| Ok(value)).unwrap()
        };
        assert!(set("console.editor", Some("none".into())));
        assert_eq!(
            read_json(&path),
            serde_json::json!({
                "deployments": {"d": {}},
                "editor": "zed",
                "settings": {"console": {"editor": "none"}},
            })
        );
        assert!(!set("console.editor", Some("none".into())), "already so");
        assert!(set("console.editor", None));
        assert!(!set("console.editor", None), "nothing left to unset");
        assert_eq!(
            read_json(&path),
            serde_json::json!({"deployments": {"d": {}}, "editor": "zed"}),
            "an emptied settings object goes too"
        );
    }

    #[test]
    fn a_settings_that_is_not_an_object_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for text in [r#"{"settings": 1}"#, r#"{"settings": {"tips": []}}"#] {
            fs::write(&path, text).unwrap();
            let err = set_tip_silenced(&path, "a", true).unwrap_err().to_string();
            assert!(
                err.contains("not an object") && err.ends_with("nothing written"),
                "{err}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text, "left as it was");
        }
    }

    /// A repository's file is written under another file's lock, so the
    /// checkout gets no lock file of its own.
    #[test]
    fn a_file_written_under_another_lock_leaves_no_lock_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo/.aspect/config.json");
        let user = dir.path().join("home/.aspect/config.json");
        assert!(edit_list(&repo, &user, SILENCE, &["a".into()], true).unwrap());
        let beside: Vec<_> = fs::read_dir(repo.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(beside, ["config.json"]);
        #[cfg(unix)]
        assert!(dir.path().join("home/.aspect/.config.json.lock").exists());
        assert!(!user.exists(), "the user's own file untouched");
    }

    /// Removing a key keeps the others in their order, as written.
    #[test]
    fn a_write_keeps_the_order_of_the_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"a": 1, "settings": {"x": 1, "y": 2}, "b": 2}"#).unwrap();
        assert!(update_setting(&path, &path, "x", |_| Ok(None)).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"a\": 1,\n  \"settings\": {\n    \"y\": 2\n  },\n  \"b\": 2\n}\n"
        );
        fs::write(
            &path,
            r#"{"settings": {"x": 1, "tui": "auto", "y": 2}, "z": 3}"#,
        )
        .unwrap();
        assert!(update_setting(&path, &path, "tui", |_| Ok(None)).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"settings\": {\n    \"x\": 1,\n    \"y\": 2\n  },\n  \"z\": 3\n}\n"
        );
    }

    /// Another file's lock whose folder cannot be made (a read-only home)
    /// is no lock: the write goes on, with the warning.
    #[cfg(unix)]
    #[test]
    fn a_lock_whose_folder_cannot_be_made_is_no_lock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(home.join("probe"), "").is_ok() {
            fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let repo = dir.path().join("repo/.aspect/config.json");
        let lock_of = home.join(".aspect/config.json");
        let mut warned = Vec::new();
        let add = |object: &mut Map<String, Value>| {
            object.insert("k".into(), 1.into());
            Ok(true)
        };
        let written = update_warning(&repo, &lock_of, add, |w| warned.push(w.to_owned()));
        fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(written.unwrap());
        assert!(
            warned[0].contains("was written without a lock"),
            "{warned:?}"
        );
        assert_eq!(read_json(&repo), serde_json::json!({"k": 1}));
    }

    /// A dangling symbolic link in the way is named as one.
    #[cfg(unix)]
    #[test]
    fn a_dangling_aspect_folder_link_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let aspect = dir.path().join(".aspect");
        std::os::unix::fs::symlink(dir.path().join("gone"), &aspect).unwrap();
        let err = set_tip_silenced(&aspect.join("config.json"), "a", true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("is a symbolic link to nothing"), "{err}");
    }

    /// Each key a write removes keeps the others in their order: an
    /// emptied `"settings"` dropped ahead of later keys, and an emptied
    /// `tips` dropped ahead of later keys under `"settings"`.
    #[test]
    fn emptied_objects_go_without_reordering_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{"a": 1, "settings": {"tui": "auto"}, "b": 2, "c": 3}"#,
        )
        .unwrap();
        assert!(update_setting(&path, &path, "tui", |_| Ok(None)).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": 3\n}\n"
        );
        fs::write(
            &path,
            r#"{"a": 1, "settings": {"tips": {"silence": ["x"]}, "z": 1}, "b": 2}"#,
        )
        .unwrap();
        assert!(set_tip_silenced(&path, "x", false).unwrap());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"a\": 1,\n  \"settings\": {\n    \"z\": 1\n  },\n  \"b\": 2\n}\n"
        );
    }
}
