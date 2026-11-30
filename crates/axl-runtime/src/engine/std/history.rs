//! `ctx.std.history`: the task history's records of past runs (each entry's
//! `task.json`; see `engine::task_record`), newest first (`list`, `get`),
//! how many it keeps (`census`, which reads them all once for `list` to
//! answer from), a run's kept output read back (`read_output`), a run as a
//! command to run it again (`command`, its arguments never handed back)
//! and those arguments as shown, redacted (`command_line`), and the
//! current run's links.
//!
//! A record is handed out as a dict, its command line redacted, with keys of
//! the reader's own: `dir`, the entry's folder; `outcome`, how it ended in a
//! word ([`outcome_of`]); each build's `build_events`, the stream its folder
//! kept, for `bazel.build_events.read`; and, for a run whose record says
//! `running`, `status` set to `abandoned` once its process is no longer
//! running (gone, or silent for a week), as after a crash. Records of a newer
//! schema are skipped by `list`; `get` gives one as only its folder, the
//! version that wrote it and `newer`.

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::list::UnpackList;
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::{
    self, NoSerialize, ProvidesStaticType, StarlarkValue, Value, starlark_value,
};

use crate::engine::store::Env as RuntimeEnv;
use crate::engine::task_record::TaskRecord;

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.History>")]
pub struct History;

impl History {
    pub fn new() -> Self {
        Self
    }
}

#[starlark_value(type = "std.History")]
impl<'v> StarlarkValue<'v> for History {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("history_methods", history_methods);
        Some(RES.methods())
    }
}

starlark_simple_value!(History);

/// A workspace's root as a record names it (`std.env.bazel_root_dir()`, as
/// the CLI resolves it): absolute, from the current directory, its symbolic
/// links resolved, without a trailing `/`; one that does not resolve (since
/// removed) as far as it does (`resolved_in_part`).
fn workspace_root(workspace: &str) -> String {
    let path = std::path::absolute(workspace).unwrap_or_else(|_| workspace.into());
    let path = std::fs::canonicalize(&path).unwrap_or_else(|_| resolved_in_part(&path));
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        text.into_owned()
    } else {
        trimmed.to_owned()
    }
}

/// The file a link opens, decoded (`%XX` as UTF-8): a plain path as it is;
/// a `file://` link's path, its host (`localhost`) left out; an editor
/// link's, as `std.io.editor_target` reads one; else a `file=` or
/// `url=file://` query value's, or the path after `<scheme>://file`, a
/// line and column after it left out.
fn linked_path(url: &str) -> Option<String> {
    use bazel::bes::percent_decode;
    if url.starts_with('/') {
        return Some(url.to_owned());
    }
    let local = |rest: &str| -> Option<String> {
        let path = &rest[rest.find('/')?..];
        Some(percent_decode(
            path.split(['?', '#']).next().unwrap_or(path),
        ))
    };
    if let Some(rest) = url.strip_prefix("file://") {
        return local(rest);
    }
    if let Some((path, _)) = super::io::target_of(url, &crate::out::link_format()) {
        return Some(path);
    }
    let query = url.split_once('?').map_or("", |(_, q)| q);
    for pair in query.split(['&', '#']) {
        if let Some((key, value)) = pair.split_once('=')
            && (key == "file" || key == "url")
        {
            let value = percent_decode(value);
            return match value.strip_prefix("file://") {
                Some(rest) => local(rest),
                None => Some(value),
            };
        }
    }
    let (_, after) = url.split_once("://file")?;
    let mut path = percent_decode(after.split(['?', '#']).next().unwrap_or(after));
    for _ in 0..2 {
        if let Some((head, tail)) = path.rsplit_once(':')
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            path = head.to_owned();
        }
    }
    path.starts_with('/').then_some(path)
}

/// Where the file `link` names is in the history (`root`): `within`'s
/// answer, from following its path as the system does (`through_history`).
/// A path with a `.` or `..` in it is followed by name too (as an editor
/// takes it), and refused when either way reaches the history: that form
/// with a `..` after it, which no name check passes. The CLI writes no
/// such segment in its links.
fn located(root: &std::path::Path, link: &str) -> Option<std::path::PathBuf> {
    let raw = linked_path(link)?;
    let path = std::path::Path::new(&raw);
    let walked = through_history(root, path);
    if !raw.split('/').any(|name| name == "." || name == "..") {
        return walked;
    }
    through_history(root, &by_name(path))
        .or(walked)
        .map(|inside| inside.join(".."))
}

/// The most symbolic links one path is followed through: the system's own
/// limit, at most (32 on macOS, 40 on Linux).
const MAX_HOPS: usize = 40;

/// A part of a path, owned, as `through_history` takes them.
enum Part {
    Root,
    Up,
    Name(std::ffi::OsString),
}

/// `path`'s parts, its `.` left out.
fn parts_of(path: &std::path::Path) -> Vec<Part> {
    use std::path::Component;
    path.components()
        .filter_map(|c| match c {
            Component::RootDir | Component::Prefix(_) => Some(Part::Root),
            Component::CurDir => None,
            Component::ParentDir => Some(Part::Up),
            Component::Normal(name) => Some(Part::Name(name.to_owned())),
        })
        .collect()
}

/// A folder's identity: its device and inode where there are such, else
/// its resolved path.
fn identity(path: &std::path::Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path).ok()?;
        Some(format!("{}:{}", m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        Some(
            std::fs::canonicalize(path)
                .ok()?
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// Where `path`, followed as the system follows it, first reaches the
/// history (`root`): `root` plus the rest of the path from there, the
/// links in that rest left for the caller's check below the history; None
/// when it never does, or when its links go past `MAX_HOPS`, which the
/// system would not open either. A path that starts with `root` as it is
/// spelled is in it at once. Else a name at a time from the top: a
/// symbolic link is replaced by its target one hop at a time (`read_link`),
/// so a link in the history met between two outside it is seen; a `..`
/// goes up from where the walk is; a name that is not there is taken as it
/// is. The history is told by its folder's identity (`identity`) after
/// every step, however the path spells it: a letter's case on a volume
/// blind to it, a link above it.
fn through_history(root: &std::path::Path, path: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Ok(rest) = path.strip_prefix(root) {
        return Some(root.join(rest));
    }
    let home = identity(root)?;
    let mut pending: std::collections::VecDeque<Part> = parts_of(path).into();
    let mut at = std::path::PathBuf::from("/");
    let mut hops = 0;
    while let Some(part) = pending.pop_front() {
        match part {
            Part::Root => at = std::path::PathBuf::from("/"),
            Part::Up => {
                at.pop();
            }
            Part::Name(name) => {
                let next = at.join(&name);
                if let Ok(target) = std::fs::read_link(&next) {
                    hops += 1;
                    if hops > MAX_HOPS {
                        return None;
                    }
                    for p in parts_of(&target).into_iter().rev() {
                        pending.push_front(p);
                    }
                    continue;
                }
                at = next;
            }
        }
        if identity(&at).is_some_and(|id| id == home) {
            return Some(
                pending
                    .iter()
                    .fold(root.to_path_buf(), |inside, p| match p {
                        Part::Name(name) => inside.join(name),
                        Part::Up => inside.join(".."),
                        Part::Root => inside,
                    }),
            );
        }
    }
    None
}

/// `path` with its `.` and `..` taken by name, as an editor reads a link.
fn by_name(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut named = std::path::PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                named.pop();
            }
            other => named.push(other),
        }
    }
    named
}

/// `path`, which does not resolve whole, with its `.` and `..` taken by
/// name, then its deepest folder that is there resolved (its links), the
/// rest after it as given: a workspace since removed, under a folder
/// reached through a link (`/tmp` for `/private/tmp`).
fn resolved_in_part(path: &std::path::Path) -> std::path::PathBuf {
    let named = by_name(path);
    let mut base = named.clone();
    let mut rest = vec![];
    loop {
        if let Ok(real) = std::fs::canonicalize(&base) {
            return rest.iter().rev().fold(real, |at, name| at.join(name));
        }
        match (base.file_name().map(|n| n.to_owned()), base.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                base = parent.to_path_buf();
            }
            _ => return named,
        }
    }
}

/// Whether `folder`, a build's folder as a record names it, is a path inside
/// its entry: plain names only, none empty, absolute, `.` or `..`.
fn within_entry(folder: &str) -> bool {
    folder
        .split(['/', '\\'])
        .all(|name| !name.is_empty() && name != "." && name != "..")
}

/// Whether `rel`, a path inside the entry `dir`, reaches its file through no
/// symbolic link: one planted in an entry could name a file outside it.
fn unlinked(dir: &std::path::Path, rel: &str) -> bool {
    let mut at = dir.to_path_buf();
    rel.split(['/', '\\']).all(|name| {
        at.push(name);
        !std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink())
    })
}

/// A record as handed out: redacted, with its folder (`dir`), how it ended
/// (`outcome`, from `abandoned`, which the caller reads once per record so
/// the two agree), a `running` one whose process is gone marked `abandoned`,
/// and each build's kept stream (`build_events`) where its folder has one; a
/// build folder that would leave the entry (`within_entry`), or a stream
/// reached through a symbolic link (`unlinked`), is not looked in.
fn shown(dir: &std::path::Path, record: &TaskRecord, abandoned: bool) -> serde_json::Value {
    let mut value = serde_json::to_value(record.redacted()).unwrap_or_default();
    value["dir"] = dir.to_string_lossy().into_owned().into();
    if abandoned {
        value["status"] = "abandoned".into();
    }
    value["outcome"] = outcome_of(record, abandoned).into();
    // Each build's stream, where its folder kept one, for
    // `bazel.build_events.read`.
    if let Some(builds) = value.get_mut("bazel").and_then(|b| b.as_array_mut()) {
        for (build, kept) in builds.iter_mut().zip(&record.bazel) {
            let stream = bazel::bes::binary_file::FILE_NAME;
            let file = kept
                .folder
                .as_ref()
                .filter(|f| within_entry(f) && unlinked(dir, &format!("{f}/{stream}")))
                .map(|f| dir.join(f).join(stream))
                .filter(|f| f.is_file());
            if let Some(file) = file {
                build["build_events"] = file.to_string_lossy().into_owned().into();
            }
        }
    }
    value
}

/// Whether a record saying `running` is of a run no longer going (a crash's).
fn abandoned(dir: &std::path::Path, record: &TaskRecord) -> bool {
    let written = std::fs::metadata(dir.join(crate::engine::task_record::FILE_NAME))
        .and_then(|m| m.modified())
        .ok();
    record.status == "running"
        && record.pid != std::process::id()
        && !crate::engine::task_record::still_running(record, written)
}

/// How a run ended, in a word: `ok`, `failed` (a non-zero exit, not
/// cancelled), `error` (an error ended it), `cancelled` (a non-zero exit once
/// the run was cancelled, by the verdict's rule; a cancelled run that exits 0
/// is `ok`), `running` or `abandoned` (`abandoned`, read by the caller). The
/// record stores the raw cancel reading, so this applies its own copy of the
/// rule (`Outcome::cancelled` applies the runtime's); `aspect history` shows
/// this one.
fn outcome_of(record: &TaskRecord, abandoned: bool) -> &'static str {
    if record.status == "running" {
        return if abandoned { "abandoned" } else { "running" };
    }
    if !record.error.is_empty() {
        "error"
    } else if record.exit_code.unwrap_or(0) == 0 {
        "ok"
    } else if record.cancelled {
        "cancelled"
    } else {
        "failed"
    }
}

/// The most of a run's output `read_output` reads: its end.
const OUTPUT_READ_MAX: u64 = 16 << 20;

/// The end of `file`, from the start of the first whole line in its last
/// `max` bytes, and how many bytes came before that; all of it when that
/// fits.
fn output_tail(mut file: std::fs::File, max: u64) -> std::io::Result<(Vec<u8>, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata()?.len();
    let mut bytes = vec![];
    if len <= max {
        file.read_to_end(&mut bytes)?;
        return Ok((bytes, 0));
    }
    // From the byte before, so a line that starts right at the cut is kept
    // whole: up to the first newline is the line the cut fell in.
    let from = len - max - 1;
    file.seek(SeekFrom::Start(from))?;
    file.take(max + 1).read_to_end(&mut bytes)?;
    let start = bytes
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |i| i + 1);
    bytes.drain(..start);
    Ok((bytes, from + start as u64))
}

/// A run's command line as typed (`argv`, the program first) as arguments to
/// run it again: without the program; before a `--`, without the flags
/// `drop` names (`--x` takes `--x`, `--x=…` and `--x:…`; an entry with `=`
/// only that flag exactly) and the argument after each `drop_with_value`
/// names written without `=`, with `add` in their place. Taken from
/// `shown` where given (the same line redacted, argument for argument), so
/// what is shown of a run again is what runs, but for its secrets; None
/// when `shown` is not as long as `argv`, as no argument of it could then be
/// told to be the redacted one of the line as typed.
fn again_args(
    argv: &[String],
    shown: Option<&[String]>,
    drop: &[String],
    drop_with_value: &[String],
    add: &[String],
) -> Option<Vec<String>> {
    let args = argv.get(1..).unwrap_or_default();
    let from = match shown {
        Some(s) if s.len() != argv.len() => return None,
        Some(s) => s.get(1..).unwrap_or_default(),
        None => args,
    };
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let dropped = |arg: &str| {
        drop.iter().any(|d| {
            if d.contains('=') {
                arg == d
            } else {
                arg == d || arg.starts_with(&format!("{d}=")) || arg.starts_with(&format!("{d}:"))
            }
        })
    };
    let mut out = vec![];
    let mut skip = false;
    for (i, arg) in args[..end].iter().enumerate() {
        if std::mem::take(&mut skip) {
            continue;
        }
        if dropped(arg) {
            skip = drop_with_value.iter().any(|d| d == arg);
            continue;
        }
        out.push(from[i].clone());
    }
    out.extend(add.iter().cloned());
    out.extend(from[end..].iter().cloned());
    Some(out)
}

/// The outcomes `list` filters by.
const OUTCOMES: &[&str] = &["ok", "failed", "error", "cancelled", "running", "abandoned"];

#[starlark_module]
fn history_methods(registry: &mut MethodsBuilder) {
    /// The folder the history is kept in.
    fn root<'v>(
        #[allow(unused)] this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        Ok(RuntimeEnv::from_eval(eval)?
            .history
            .root()
            .to_string_lossy()
            .into_owned())
    }

    /// The records of past runs, newest first: at most `limit` of them, only
    /// those of task `kind`, those that ended `outcome` (`ok`, `failed`,
    /// `error`, `cancelled`, `running`, `abandoned`), those run on git
    /// `branch` and those run in `workspace` (a path to its root, resolved as
    /// `std.env.bazel_root_dir()` gives it: absolute, from the current
    /// directory, links resolved, no trailing `/`), when given, and with `builds`,
    /// only those that started Bazel. Each is a dict, as `task.json` has it,
    /// its command line redacted, with `dir` (the entry's folder), `outcome`,
    /// and each build's `build_events` (its kept stream, for
    /// `bazel.build_events.read`) where its folder has one. The current
    /// run's own record is among them, `running`, unless its task keeps no
    /// history (`task(keep_history = False)`). Once `census()` has read the
    /// history, the records come from that read, each checked again.
    fn list<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = 50)] limit: u32,
        #[starlark(require = named, default = NoneOr::None)] kind: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] outcome: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] branch: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] workspace: NoneOr<String>,
        #[starlark(require = named, default = false)] builds: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Vec<Value<'v>>> {
        let workspace = workspace.into_option().map(|w| workspace_root(&w));
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        let (kind, wanted, branch) = (
            kind.into_option(),
            outcome.into_option(),
            branch.into_option(),
        );
        if let Some(o) = &wanted
            && !OUTCOMES.contains(&o.as_str())
        {
            anyhow::bail!(
                "unknown outcome {o:?}; the outcomes are {}",
                OUTCOMES.join(", ")
            );
        }
        // Whether each record kept is abandoned, read once, so its filter,
        // `status` and `outcome` agree.
        let seen = std::cell::RefCell::new(std::collections::HashMap::new());
        let records = history.records(limit as usize, |dir, r| {
            let gone = abandoned(dir, r);
            let keep = kind.as_ref().is_none_or(|k| &r.task.kind == k)
                && wanted.as_ref().is_none_or(|o| outcome_of(r, gone) == o)
                && branch
                    .as_ref()
                    .is_none_or(|b| r.git.as_ref().and_then(|g| g.branch.as_ref()) == Some(b))
                && workspace
                    .as_ref()
                    .is_none_or(|w| r.workspace.as_ref() == Some(w))
                && (!builds || !r.bazel.is_empty());
            seen.borrow_mut().insert(dir.to_path_buf(), gone);
            keep
        });
        let seen = seen.into_inner();
        Ok(records
            .iter()
            .map(|(dir, record)| {
                let gone = seen.get(dir).copied().unwrap_or(false);
                eval.heap().alloc(shown(dir, record, gone))
            })
            .collect())
    }

    /// How many runs the history keeps, as a dict: `runs`, those with a
    /// record that reads, which `list` lists; `without_record`, folders with
    /// no `task.json` (yet: a run starting); `newer`, records a newer CLI
    /// wrote, of a schema this one skips; and `unreadable`, those whose
    /// record is there but does not read. It reads every record once, and `list` and
    /// later calls answer from that read, a record rewritten since (a run
    /// that ended) read again. With `since` (an entry's folder, as a
    /// record's `dir` names it), only the entries from the newest down to
    /// it, read for this answer alone: what a `list` that stopped there
    /// passed.
    fn census<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] since: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let history = &RuntimeEnv::from_eval(eval)?.history;
        let scan = match since.into_option() {
            Some(since) => history.scan_since(std::path::Path::new(&since)),
            None => history.scan(),
        };
        Ok(eval.heap().alloc(serde_json::json!({
            "runs": scan.records.len(),
            "without_record": scan.without_record,
            "newer": scan.newer,
            "unreadable": scan.unreadable,
        })))
    }

    /// The output a run (`record`, as `list` gives it) kept, as it was shown
    /// (`output.ansi`, colour kept), read back as a live build's
    /// `build.output_feed()` gives lines; None when it kept none (no such
    /// file), an error when it is there but cannot be opened or read
    /// (`cannot read <path>: <why>`). Only the file's last 16 MiB is read,
    /// from its first whole line. A dict: `lines`, its last `limit` lines,
    /// oldest first, each a dict of `text` (escape sequences stripped),
    /// `links` (`[start, end, url]` by character of `text`) and `colour`
    /// (the same text, its colour kept); `dropped`, how many lines of what
    /// was read came before those; and `dropped_bytes`, how much of the file
    /// before what was read.
    fn read_output<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] record: Value<'v>,
        #[starlark(require = named, default = 5000)] limit: u32,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<Value<'v>>> {
        let dir = starlark::values::dict::DictRef::from_value(record)
            .and_then(|d| d.get_str("dir"))
            .and_then(|v| v.unpack_str().map(str::to_owned))
            .ok_or_else(|| {
                anyhow::anyhow!("read_output: expected a record from list() or get()")
            })?;
        let path = std::path::Path::new(&dir).join(crate::out::OUTPUT_ANSI);
        if !unlinked(std::path::Path::new(&dir), crate::out::OUTPUT_ANSI) {
            return Ok(NoneOr::None);
        }
        let fail = |e: std::io::Error| anyhow::anyhow!("cannot read {}: {e}", path.display());
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(NoneOr::None),
            Err(e) => return Err(fail(e)),
        };
        let (bytes, dropped_bytes) = output_tail(file, OUTPUT_READ_MAX).map_err(fail)?;
        let text = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let all: Vec<&[u8]> = if text.is_empty() {
            vec![]
        } else {
            text.split(|&b| b == b'\n').collect()
        };
        let skip = all.len().saturating_sub(limit as usize);
        let lines: Vec<serde_json::Value> = all[skip..]
            .iter()
            .map(|raw| {
                let (text, links, colour) = bazel::console::feed::line_of(raw);
                serde_json::json!({"text": text, "links": links, "colour": colour})
            })
            .collect();
        Ok(NoneOr::Other(eval.heap().alloc(serde_json::json!({
            "lines": lines,
            "dropped": skip,
            "dropped_bytes": dropped_bytes,
        }))))
    }

    /// The record of the run with task ID `id` (or whose entry's folder is
    /// named `id`), as `list` gives it; None when it is not kept. A record a
    /// newer CLI wrote, of a schema this one cannot read, is a dict of only
    /// `dir`, `cli_version` (the version that wrote it, "" when unknown) and
    /// `newer` (True); one whose record does not read, or that has none yet,
    /// of only `dir` and `unreadable` (True).
    fn get<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] id: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<Value<'v>>> {
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        if let Some((dir, record)) = history.record(id) {
            let gone = abandoned(&dir, &record);
            return Ok(NoneOr::Other(eval.heap().alloc(shown(&dir, &record, gone))));
        }
        if let Some((dir, version)) = history.newer_record(id) {
            return Ok(NoneOr::Other(eval.heap().alloc(serde_json::json!({
                "dir": dir.to_string_lossy(),
                "cli_version": version,
                "newer": true,
            }))));
        }
        Ok(NoneOr::from_option(history.unreadable_record(id).map(
            |dir| {
                eval.heap().alloc(serde_json::json!({
                    "dir": dir.to_string_lossy(),
                    "unreadable": true,
                }))
            },
        )))
    }

    /// Where a file a link opens is in the history, when it is in it: a link
    /// (`file://`, an editor's) or a path, as `root()` plus the rest of it,
    /// however the link spells the history's folder (a letter's case on a
    /// volume blind to it, `//`, a link above it or one met on the way in,
    /// `%XX`), its path followed a link at a time as the system follows it;
    /// a path with a `.` or `..` in it that reaches the history either so or
    /// by name, with a `..` after it, for no check to pass (`located`); None
    /// outside it. Nothing below
    /// the history's folder is resolved: a symbolic link there is for the
    /// caller to refuse, as is a name with U+FFFD in it, which is what an
    /// escape that is not UTF-8 decodes to and names no file there.
    fn within<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] link: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<String>> {
        let root = RuntimeEnv::from_eval(eval)?.history.root().to_path_buf();
        Ok(NoneOr::from_option(
            located(&root, link).map(|p| p.to_string_lossy().into_owned()),
        ))
    }

    /// The run with task ID `id` (or whose entry's folder is named `id`)
    /// as a command to run it again: this CLI's own binary with the run's
    /// arguments as typed, not redacted, which the command never hands back
    /// (`std.process.Command`, ready for `current_dir`, streams and
    /// `spawn`). Before a `--` (the CLI's flags, not Bazel's arguments), the
    /// flags `drop` names are left out (`--x` takes `--x`, `--x=…`, `--x:…`;
    /// an entry with `=` only that flag exactly), and so is the argument after
    /// each one `drop_with_value` names, written without `=`; `add` goes in
    /// their place, before the `--`. None when the run is not kept, or its
    /// record's command line was redacted on disk (once its files were
    /// pruned), as running that would pass the redactions on.
    fn command<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] id: &str,
        #[starlark(require = named, default = UnpackList::default())] drop: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] drop_with_value: UnpackList<
            String,
        >,
        #[starlark(require = named, default = UnpackList::default())] add: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<crate::engine::std::process::Command>> {
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        let Some((_, record)) = history.record(id).filter(|(_, r)| !r.argv_redacted) else {
            return Ok(NoneOr::None);
        };
        let args = again_args(
            &record.argv,
            None,
            &drop.items,
            &drop_with_value.items,
            &add.items,
        )
        .unwrap_or_default();
        let mut cmd = std::process::Command::new(std::env::current_exe()?);
        cmd.args(args);
        Ok(NoneOr::Other(
            crate::engine::std::process::Command::from_std(cmd, false),
        ))
    }

    /// What `command(id, drop=, drop_with_value=)` runs, as arguments to
    /// show: the same ones, without the program, taken from the run's
    /// redacted command line, so a secret reads `<REDACTED>`. None where
    /// `command` gives None, or where the redacted line does not match the
    /// typed one argument for argument.
    fn command_line<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] id: &str,
        #[starlark(require = named, default = UnpackList::default())] drop: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] drop_with_value: UnpackList<
            String,
        >,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<Vec<String>>> {
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        let Some((_, record)) = history.record(id).filter(|(_, r)| !r.argv_redacted) else {
            return Ok(NoneOr::None);
        };
        let shown = record.redacted().argv;
        Ok(NoneOr::from_option(again_args(
            &record.argv,
            Some(&shown),
            &drop.items,
            &drop_with_value.items,
            &[],
        )))
    }

    /// Add a link to this run's record: a results page, say, which a history
    /// list then shows. A link already there is not added twice.
    fn link<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] label: &str,
        #[starlark(require = pos)] url: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        RuntimeEnv::from_eval(eval)?.history.link(label, url);
        Ok(NoneType)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(exit_code: Option<u8>, error: &str, cancelled: bool) -> TaskRecord {
        TaskRecord {
            status: "ended".into(),
            exit_code,
            error: error.into(),
            cancelled,
            ..TaskRecord::default()
        }
    }

    /// A cancel names the outcome only of a run that failed, as the verdict
    /// reads it: a cancelled run that exits 0 is `ok`.
    #[test]
    fn a_cancel_names_only_a_failed_run() {
        for (record, want) in [
            (ended(Some(0), "", false), "ok"),
            (ended(Some(3), "", false), "failed"),
            (ended(Some(8), "", true), "cancelled"),
            (ended(Some(0), "", true), "ok"),
            (ended(None, "boom", true), "error"),
        ] {
            assert_eq!(outcome_of(&record, false), want, "{record:?}");
        }
    }

    /// A build's folder is looked in only where it is a path inside its
    /// entry: a record naming `../<another entry>/bazel/1` replays nothing.
    #[test]
    fn a_build_folder_outside_its_entry_is_not_looked_in() {
        for folder in ["bazel/1", "bazel"] {
            assert!(super::within_entry(folder), "{folder}");
        }
        for folder in [
            "",
            "/abs/bazel/1",
            "../other/bazel/1",
            "bazel/../../x",
            "./bazel/1",
            "bazel/./1",
        ] {
            assert!(!super::within_entry(folder), "{folder:?}");
        }
        let root = tempfile::tempdir().unwrap();
        let entry = root.path().join("entry");
        let other = root.path().join("other/bazel/1");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(bazel::bes::binary_file::FILE_NAME), b"").unwrap();
        let record = crate::engine::task_record::TaskRecord {
            bazel: vec![crate::engine::task_record::BazelRecord {
                folder: Some("../other/bazel/1".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let shown = super::shown(&entry, &record, false);
        assert!(shown["bazel"][0].get("build_events").is_none(), "{shown}");
    }

    /// A build folder, or its stream, that is a symbolic link inside the
    /// entry is not looked in either: it could name another entry's.
    #[cfg(unix)]
    #[test]
    fn a_build_folder_through_a_symbolic_link_is_not_looked_in() {
        let root = tempfile::tempdir().unwrap();
        let entry = root.path().join("entry");
        let other = root.path().join("other/bazel/1");
        std::fs::create_dir_all(entry.join("bazel/2")).unwrap();
        std::fs::create_dir_all(entry.join("bazel/3")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let stream = bazel::bes::binary_file::FILE_NAME;
        std::fs::write(other.join(stream), b"").unwrap();
        std::fs::write(entry.join("bazel/3").join(stream), b"").unwrap();
        std::os::unix::fs::symlink(&other, entry.join("bazel/1")).unwrap();
        std::os::unix::fs::symlink(other.join(stream), entry.join("bazel/2").join(stream)).unwrap();
        let build = |folder: &str| crate::engine::task_record::BazelRecord {
            folder: Some(folder.into()),
            ..Default::default()
        };
        let record = crate::engine::task_record::TaskRecord {
            bazel: vec![build("bazel/1"), build("bazel/2"), build("bazel/3")],
            ..Default::default()
        };
        let shown = super::shown(&entry, &record, false);
        assert!(shown["bazel"][0].get("build_events").is_none(), "{shown}");
        assert!(shown["bazel"][1].get("build_events").is_none(), "{shown}");
        assert!(shown["bazel"][2].get("build_events").is_some(), "{shown}");
        assert!(!super::unlinked(&entry, "bazel/1/x"));
        assert!(super::unlinked(&entry, "bazel/3/missing"));
    }

    /// A workspace a list is filtered by reads as its root as a record names
    /// it: absolute, its links resolved, no trailing `/`.
    #[cfg(unix)]
    #[test]
    fn a_workspace_reads_as_its_resolved_root() {
        let root = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(root.path()).unwrap().join("ws");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, root.path().join("link")).unwrap();
        let want = real.to_string_lossy().into_owned();
        let linked = format!("{}/link/", root.path().display());
        assert_eq!(super::workspace_root(&linked), want);
        assert_eq!(super::workspace_root(&want), want);
        assert_eq!(super::workspace_root(&format!("{want}/")), want);
        assert_eq!(super::workspace_root("/gone/ws/"), "/gone/ws");
        let gone = format!("{}/nope/../gone/", root.path().display());
        let want_gone = std::fs::canonicalize(root.path()).unwrap().join("gone");
        assert_eq!(super::workspace_root(&gone), want_gone.to_string_lossy());
        assert_eq!(super::workspace_root("/gone/x/../ws"), "/gone/ws");
        assert_eq!(super::workspace_root("/"), "/");
        let here = std::fs::canonicalize(".").unwrap();
        assert_eq!(super::workspace_root("."), here.to_string_lossy());
    }

    /// A link's file is found in the history however the link spells the
    /// history's folder: `//`, another case where the volume is blind to
    /// it, a non-ASCII name raw or `%XX`-encoded, `file://localhost`, a
    /// `%2F`, an editor's query; a file outside it is not.
    #[cfg(unix)]
    #[test]
    fn a_links_file_is_found_in_the_history_however_spelled() {
        let top = tempfile::tempdir().unwrap();
        let root = top.path().join("历史");
        let entry = root.join("e");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join("out.log"), "x").unwrap();
        let shown = |link: &str| super::located(&root, link);
        let want = Some(root.join("e/out.log"));
        let raw = format!("{}/e/out.log", root.display());
        let encoded = raw.replace("历史", "%E5%8E%86%E5%8F%B2");
        let doubled = raw.replacen('/', "//", 2);
        for link in [
            raw.clone(),
            doubled.clone(),
            format!("file://{encoded}"),
            format!("file://localhost{raw}"),
            format!("cursor://file{encoded}:3:1"),
            format!("vscode://file{}", encoded.replace("/e/", "%2Fe%2F")),
            format!("idea://open?file={encoded}"),
            format!("idea://open?file={encoded}&line=3"),
            format!("mvim://open?url=file://{encoded}&line=3"),
        ] {
            assert_eq!(shown(&link), want, "{link}");
        }
        let link = top.path().join("x");
        assert_eq!(shown(&link.to_string_lossy()), None);
        assert_eq!(shown("/elsewhere/out.log"), None);
        let upper = top.path().to_string_lossy().to_uppercase();
        if std::fs::metadata(&upper).is_ok() {
            // A volume blind to case (APFS, by default).
            assert_eq!(shown(&format!("{upper}/历史/e/out.log")), want);
        }
        let parent = root.parent().unwrap().display().to_string();
        // A `.` or `..`: refused where it reaches the history by name or on
        // disk (a `..` after it), else as any other.
        let refused = |link: &str| shown(link).is_some_and(|p| p.ends_with(".."));
        let missing = format!("cursor://file{parent}/nope/../历史/e/out.log:1");
        assert!(refused(&missing), "a missing folder and `..`");
        std::os::unix::fs::symlink(top.path().join("loop2"), top.path().join("loop1")).unwrap();
        std::os::unix::fs::symlink(top.path().join("loop1"), top.path().join("loop2")).unwrap();
        let looping = format!("file://{parent}/loop1/../历史/./e/out.log");
        assert!(refused(&looping), "a loop and `..`");
        let far = top.path().join("far/a/b");
        std::fs::create_dir_all(&far).unwrap();
        std::fs::write(top.path().join("far/secret2.txt"), "x").unwrap();
        std::os::unix::fs::symlink(&far, entry.join("evil")).unwrap();
        let planted = format!("file://{}/e/evil/../../secret2.txt", root.display());
        assert!(refused(&planted), "a link planted in an entry, then `..`");
        std::fs::create_dir_all(entry.join("sub")).unwrap();
        std::fs::create_dir_all(top.path().join("out")).unwrap();
        std::os::unix::fs::symlink(entry.join("sub"), top.path().join("out/x")).unwrap();
        std::os::unix::fs::symlink(top.path().join("far/secret2.txt"), entry.join("linked.log"))
            .unwrap();
        let mirror = format!("file://{}/out/x/../linked.log", top.path().display());
        assert!(
            refused(&mirror),
            "a link outside into an entry, then `..`, to a planted link"
        );
        std::os::unix::fs::symlink(top.path().join("far"), entry.join("away")).unwrap();
        let back_out = format!("file://{}/out/x/../away/secret2.txt", top.path().display());
        assert!(
            refused(&back_out),
            "into an entry, then out through a link there"
        );
        std::fs::create_dir_all(top.path().join("elsewhere/deep")).unwrap();
        std::os::unix::fs::symlink(top.path().join("elsewhere/deep"), top.path().join("L"))
            .unwrap();
        let editor_only = format!("file://{}/L/../历史/e/out.log", top.path().display());
        assert!(
            refused(&editor_only),
            "a `..` that reaches the history by name alone"
        );
        std::os::unix::fs::symlink(&entry, top.path().join("out/y")).unwrap();
        let no_dots = format!("file://{}/out/y/linked.log", top.path().display());
        assert_eq!(
            shown(&no_dots),
            Some(entry.join("linked.log")),
            "a link outside into an entry"
        );
        std::os::unix::fs::symlink(top.path().join("far"), entry.join("hop")).unwrap();
        std::os::unix::fs::symlink(entry.join("hop"), top.path().join("alt1")).unwrap();
        let alt = |rest: &str| format!("file://{}/alt1/{rest}", top.path().display());
        assert_eq!(
            shown(&alt("secret2.txt")),
            Some(entry.join("hop/secret2.txt")),
            "out, in, out"
        );
        assert!(refused(&alt("./secret2.txt")), "out, in, out, a `.`");
        assert!(refused(&alt("../far/secret2.txt")), "out, in, out, a `..`");
        let outside = format!("file://{}/far/a/../secret2.txt", top.path().display());
        assert_eq!(shown(&outside), None, "a `..` outside the history");
        let bad = format!("file://{encoded}").replace("out.log", "%FF%FEout.log");
        let named = shown(&bad).unwrap();
        assert!(named.to_string_lossy().contains('\u{FFFD}'), "{named:?}");
        let above = top.path().join("above");
        std::os::unix::fs::symlink(&root, &above).unwrap();
        assert_eq!(shown(&format!("{}/e/out.log", above.display())), want);
    }

    /// A dropped flag with a bare form (`--dashboard:stay`) takes a value
    /// only after `=`: the word after it is the command's own, kept; one
    /// that takes a value apart (`--dashboard:actions`) takes it along.
    #[test]
    fn a_dropped_flag_with_a_bare_form_leaves_the_next_word() {
        let v = |s: &[&str]| s.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let drop = v(&["--dashboard", "--bridge"]);
        let with_value = v(&["--dashboard:actions"]);
        assert_eq!(
            super::again_args(
                &v(&[
                    "/bin/aspect",
                    "build",
                    "--dashboard:stay",
                    "//x",
                    "--dashboard:stay=failure",
                    "--dashboard:actions",
                    "failed",
                    "//y"
                ]),
                None,
                &drop,
                &with_value,
                &[]
            ),
            Some(v(&["build", "//x", "//y"]))
        );
    }

    /// A run's arguments to run it again: the program and the dropped
    /// flags left out before a `--`, the added ones in their place, Bazel's
    /// arguments after it as they were; shown, the same ones redacted, or
    /// none from a redacted line of another length.
    #[test]
    fn a_runs_arguments_again() {
        let v = |s: &[&str]| s.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let drop = v(&["--dashboard", "--bridge"]);
        let with_value = v(&["--dashboard:actions"]);
        let add = v(&["--bridge:enabled=true", "--dashboard:enabled=false"]);
        assert_eq!(
            super::again_args(
                &v(&[
                    "/bin/aspect",
                    "test",
                    "--dashboard:actions",
                    "all",
                    "--dashboard",
                    "//a",
                    "--",
                    "--dashboard"
                ]),
                None,
                &drop,
                &with_value,
                &add
            ),
            Some(v(&[
                "test",
                "//a",
                "--bridge:enabled=true",
                "--dashboard:enabled=false",
                "--",
                "--dashboard"
            ]))
        );
        assert_eq!(
            super::again_args(
                &v(&[
                    "/bin/aspect",
                    "build",
                    "--dashboard",
                    "--bridge:enabled=true",
                    "--dashboard:enabled=false",
                    "//a"
                ]),
                None,
                &v(&["--bridge", "--dashboard:enabled=false"]),
                &[],
                &[]
            ),
            Some(v(&["build", "--dashboard", "//a"])),
            "an exact entry drops that flag alone"
        );
        assert_eq!(
            super::again_args(&[], None, &drop, &[], &[]),
            Some(Vec::<String>::new())
        );
        let typed = v(&[
            "/bin/aspect",
            "build",
            "--dashboard:actions",
            "all",
            "--token",
            "s3cret",
            "//a",
        ]);
        let shown = v(&[
            "/bin/aspect",
            "build",
            "--dashboard:actions",
            "all",
            "--token",
            "<REDACTED>",
            "//a",
        ]);
        assert_eq!(
            super::again_args(&typed, Some(&shown), &drop, &with_value, &[]),
            Some(v(&["build", "--token", "<REDACTED>", "//a"])),
            "shown as it runs, its secret redacted"
        );
        assert_eq!(
            super::again_args(&typed, Some(&shown[..5]), &drop, &with_value, &[]),
            None,
            "a redacted line of another length shows nothing, not the line as typed"
        );
    }

    /// A long output is read from its first whole line in the limit, a line
    /// that starts right at the cut included, with how much came before.
    #[test]
    fn a_long_outputs_end_is_read_from_a_line() {
        let tail = |text: &str, max| {
            let mut f = tempfile::tempfile().unwrap();
            std::io::Write::write_all(&mut f, text.as_bytes()).unwrap();
            std::io::Seek::rewind(&mut f).unwrap();
            let (bytes, before) = super::output_tail(f, max).unwrap();
            (String::from_utf8(bytes).unwrap(), before)
        };
        assert_eq!(tail("one\ntwo\n", 8), ("one\ntwo\n".into(), 0));
        assert_eq!(tail("one\ntwo\nsix\n", 8), ("two\nsix\n".into(), 4));
        assert_eq!(tail("one\ntwo\nsix\n", 9), ("two\nsix\n".into(), 4));
        assert_eq!(tail("one\ntwo\nsix\n", 7), ("six\n".into(), 8));
        assert_eq!(tail("abcdefghijkl", 4), ("".into(), 12));
    }
}
