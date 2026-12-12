//! `ctx.std.history`: the task history's records of past runs (each entry's
//! `task.json`; see `engine::task_record`), newest first (`list`, `get`),
//! how many it keeps (`census`, which reads them all once for `list` to
//! answer from), the workspaces it keeps runs of and their git repositories
//! (`workspaces`), the git checkout a directory is in (`git`), which runs
//! a list shows when nothing else is asked for
//! (`default_filter`), a run's
//! kept output read back (`read_output`), a run as a command to run it
//! again (`command`, its arguments never handed back), how many of a task's
//! newest builds it keeps (`builds_kept`), and the current run's entry
//! (`entry`, None for a task that keeps no history) and links. `aspect gc`
//! removes the folders of workspaces since removed (`dead_workspaces`,
//! `remove_workspace`).
//!
//! The history keeps one folder per Aspect workspace (`engine::history`).
//! `list` and `census` read one workspace's at a time, the current run's
//! unless given a directory in another, or every one's for `workspace =
//! "*"`; `get` finds a run by its ID, or the start of one, in any.
//!
//! A record is handed out as a dict, its command line redacted, with keys of
//! the reader's own: `dir`, the entry's folder; `outcome`, how it ended in a
//! word ([`outcome_of`]); each build's `build_events`, the stream its folder
//! kept, for `bazel.build_events.read`, and its `option_origins_file`, the
//! JSON its folder kept of its options and where each came from
//! (`engine::option_origins`); and, for a run whose
//! record says `running`, `status` set to `abandoned` once its process is no
//! longer running (gone, or silent for a week), as after a crash. Records of
//! a newer schema are skipped by `list`; `get` gives one as only its folder,
//! the version that wrote it and `newer`.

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

use crate::engine::history::{self as engine_history, Scope, by_name};
use crate::engine::store::Env as RuntimeEnv;
use crate::engine::task_record::{TaskIdentity, TaskRecord};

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

/// What `workspace` names, for `list` and `census`, and the root it is for:
/// None this run's workspace's folder, `*` every workspace's (no root), else
/// the folder for runs in that directory, however spelled: the Aspect
/// workspace it is in, else the directory itself, as the CLI files its own
/// runs ([`engine_history::workspace_key`]). An empty one is
/// an error.
fn scope_of(
    history: &engine_history::History,
    workspace: Option<String>,
) -> anyhow::Result<(Scope, Option<std::path::PathBuf>)> {
    Ok(match workspace.as_deref() {
        None => (
            Scope::Folder(history.folder()),
            Some(history.workspace().root.clone()),
        ),
        Some(ALL_WORKSPACES) => (Scope::All, None),
        Some("") => anyhow::bail!(
            "workspace is empty: give a directory, or history.ALL (\"{ALL_WORKSPACES}\") for every workspace"
        ),
        Some(word @ CLI_ALL) if !std::path::Path::new(word).is_dir() => anyhow::bail!(
            "\"{CLI_ALL}\" is not a directory here; every workspace is history.ALL (\"{ALL_WORKSPACES}\")"
        ),
        Some(path) => {
            let path = std::path::Path::new(path);
            (
                Scope::Folder(history.folder_of(path)),
                Some(engine_history::workspace_key(path)),
            )
        }
    })
}

/// The `workspace` that names every workspace's folder (`history.ALL`).
const ALL_WORKSPACES: &str = "*";

/// The word `aspect history list --workspace` takes for every workspace,
/// refused as a `workspace` here unless it names a directory, so a caller
/// passing the CLI's word on reads every workspace or fails, never one
/// folder of that name.
const CLI_ALL: &str = "all";

/// A record's task as typed after `aspect`: its groups, then its kind
/// (`build`, `history list`).
fn typed(task: &TaskIdentity) -> String {
    task.group
        .iter()
        .chain(std::iter::once(&task.kind))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Which runs `list` keeps, beside their scope: those that pass every
/// filter given.
#[derive(Debug, Default, Clone, PartialEq)]
struct Filter {
    /// Only runs of this task: its kind, or as typed ([`typed`]).
    kind: Option<String>,
    outcome: Option<String>,
    branch: Option<String>,
    /// Only runs that started Bazel.
    builds: bool,
    /// Only runs of these tasks, each as typed ([`typed`]).
    tasks: Option<Vec<String>>,
}

impl Filter {
    /// Whether `record`, `abandoned` as [`abandoned`] reads it, passes.
    fn keeps(&self, record: &TaskRecord, abandoned: bool) -> bool {
        self.kind
            .as_ref()
            .is_none_or(|k| &record.task.kind == k || &typed(&record.task) == k)
            && self
                .outcome
                .as_ref()
                .is_none_or(|o| outcome_of(record, abandoned) == o)
            && self
                .branch
                .as_ref()
                .is_none_or(|b| record.git.as_ref().and_then(|g| g.branch.as_ref()) == Some(b))
            && (!self.builds || record.builds_run() > 0)
            && self
                .tasks
                .as_ref()
                .is_none_or(|tasks| tasks.contains(&typed(&record.task)))
    }

    /// The runs a list shows when nothing else is asked for: those of
    /// `tasks` (as typed, empty names left out) when it names any, as
    /// `config.axl` may through the History feature, else those that started
    /// Bazel.
    fn default_of(tasks: Vec<String>) -> Filter {
        let tasks: Vec<String> = tasks
            .into_iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect();
        if tasks.is_empty() {
            Filter {
                builds: true,
                ..Filter::default()
            }
        } else {
            Filter {
                tasks: Some(tasks),
                ..Filter::default()
            }
        }
    }

    /// The `list` keyword arguments that ask for it: only those it sets.
    fn as_kwargs(&self) -> serde_json::Value {
        let mut kwargs = serde_json::Map::new();
        if let Some(tasks) = &self.tasks {
            kwargs.insert("tasks".into(), tasks.clone().into());
        }
        if self.builds {
            kwargs.insert("builds".into(), true.into());
        }
        kwargs.into()
    }
}

/// A workspace's folder as `workspaces` hands it out: its
/// `workspace.json`, `workspace` added as True when a file that reads leaves
/// it out, with `dir`, its folder, `newest`, its newest run's entry, and
/// `newest_started`, when that started (UTC, as a record's `started`), both
/// None for a folder with no run; and `gone`, whether its root is gone, by
/// the rule `aspect gc` goes by (`Folder::gone`: a root it cannot look at,
/// or on a volume not mounted, is not). A folder whose file does not read
/// has only those four.
fn shown_folder(folder: &engine_history::Folder) -> serde_json::Value {
    let mut value = serde_json::Value::Object(folder.info.clone());
    if !folder.info.is_empty() && value.get("workspace").is_none() {
        value["workspace"] = true.into();
    }
    value["gone"] = folder.gone().into();
    value["dir"] = folder.dir.to_string_lossy().into_owned().into();
    let (newest, started) = match &folder.newest {
        Some((dir, at)) => (
            serde_json::Value::from(dir.to_string_lossy().into_owned()),
            serde_json::Value::from(crate::engine::task_record::timestamp(*at)),
        ),
        None => (serde_json::Value::Null, serde_json::Value::Null),
    };
    value["newest"] = newest;
    value["newest_started"] = started;
    value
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
/// and each build's kept stream (`build_events`) and options
/// (`option_origins_file`) where its folder has them; a
/// build folder that would leave the entry (`within_entry`), or a stream
/// reached through a symbolic link (`unlinked`), is not looked in; a dropped
/// build's folder, though still there, is named by no build, nor by the
/// dropped builds' own bookkeeping (`removing`), which is left out.
fn shown(dir: &std::path::Path, record: &TaskRecord, abandoned: bool) -> serde_json::Value {
    let mut value = serde_json::to_value(record.redacted()).unwrap_or_default();
    value["dir"] = dir.to_string_lossy().into_owned().into();
    if abandoned {
        value["status"] = "abandoned".into();
    }
    value["outcome"] = outcome_of(record, abandoned).into();
    if let Some(dropped) = value.get_mut("dropped").and_then(|d| d.as_object_mut()) {
        dropped.remove("removing");
    }
    // Each build's stream and options, where its folder kept them, for
    // `bazel.build_events.read` and the Details tab.
    if let Some(builds) = value.get_mut("bazel").and_then(|b| b.as_array_mut()) {
        for (build, kept) in builds.iter_mut().zip(&record.bazel) {
            for (key, name) in [
                ("build_events", bazel::bes::binary_file::FILE_NAME),
                (
                    "option_origins_file",
                    crate::engine::option_origins::FILE_NAME,
                ),
            ] {
                let file = kept
                    .folder
                    .as_ref()
                    .filter(|f| within_entry(f) && unlinked(dir, &format!("{f}/{name}")))
                    .map(|f| dir.join(f).join(name))
                    .filter(|f| f.is_file());
                if let Some(file) = file {
                    build[key] = file.to_string_lossy().into_owned().into();
                }
            }
        }
    }
    value
}

/// Whether a record saying `running` is of a run no longer going (a crash's).
fn abandoned(dir: &std::path::Path, record: &TaskRecord) -> bool {
    if record.status != "running" || record.pid == std::process::id() {
        return false;
    }
    let written = std::fs::metadata(dir.join(crate::engine::task_record::FILE_NAME))
        .and_then(|m| m.modified())
        .ok();
    !crate::engine::task_record::still_running(record, written)
}

/// How a run ended, in a word: `ok`, `failed` (a non-zero exit, not
/// cancelled), `error` (an error ended it), `cancelled` (a non-zero exit once
/// the run was cancelled, by the verdict's rule; a cancelled run that exits 0
/// is `ok`), `replaced` (it became another command, `Command.exec()`, and
/// was not stopped with a non-zero exit, whatever that command's code, or
/// it never saw one), `running` or `abandoned` (`abandoned`, read by the
/// caller). The record stores the raw cancel reading, so this applies its
/// own copy of the rule (`Outcome::cancelled` applies the runtime's);
/// `aspect history` shows this one.
fn outcome_of(record: &TaskRecord, abandoned: bool) -> &'static str {
    if record.status == "running" {
        return if abandoned { "abandoned" } else { "running" };
    }
    let failed = record.exit_code.unwrap_or(0) != 0;
    if !record.error.is_empty() {
        "error"
    } else if record.handed_over {
        if record.cancelled && failed {
            "cancelled"
        } else {
            "replaced"
        }
    } else if !failed {
        "ok"
    } else if record.cancelled {
        "cancelled"
    } else {
        "failed"
    }
}

/// The most of a run's output `read_output` reads: its end.
const OUTPUT_READ_MAX: u64 = 16 << 20;

/// The lines `read_output` gives without a `limit` or `head`.
const READ_OUTPUT_LIMIT: u32 = 5000;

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

/// The most of one line `read_output` keeps of a file read with `head`:
/// a line longer is cut there.
const OUTPUT_LINE_MAX: usize = 256 << 10;

/// Each line `reader` reads from where it is, its newline left out and cut
/// at [`OUTPUT_LINE_MAX`] bytes, an unended last one too, handed to `keep`
/// until it says to stop (false).
fn each_line(
    reader: impl std::io::Read,
    mut keep: impl FnMut(Vec<u8>) -> bool,
) -> std::io::Result<()> {
    let mut reader = std::io::BufReader::with_capacity(256 << 10, reader);
    let mut line = vec![];
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = std::io::Read::read(&mut reader, &mut buf)?;
        if n == 0 {
            break;
        }
        let mut chunk = &buf[..n];
        while let Some(i) = chunk.iter().position(|&b| b == b'\n') {
            let room = OUTPUT_LINE_MAX.saturating_sub(line.len());
            line.extend_from_slice(&chunk[..i.min(room)]);
            if !keep(std::mem::take(&mut line)) {
                return Ok(());
            }
            chunk = &chunk[i + 1..];
        }
        let room = OUTPUT_LINE_MAX.saturating_sub(line.len());
        line.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    if !line.is_empty() {
        keep(line);
    }
    Ok(())
}

/// An output's first lines, its last after them, and how many lines came
/// between ([`output_ends`]).
type OutputEnds = (Vec<Vec<u8>>, Vec<Vec<u8>>, u64);

/// `file`'s first `head` lines and the last `tail` lines after them, each
/// cut at [`OUTPUT_LINE_MAX`] bytes, and how many lines came between: the
/// file read once, start to end, keeping only those, so the count is exact
/// whatever its length and what is held stays bounded.
fn output_ends(file: std::fs::File, head: usize, tail: usize) -> std::io::Result<OutputEnds> {
    let mut first: Vec<Vec<u8>> = vec![];
    let mut last: std::collections::VecDeque<Vec<u8>> = std::collections::VecDeque::new();
    let mut between = 0u64;
    each_line(file, |line| {
        if first.len() < head {
            first.push(line);
            return true;
        }
        last.push_back(line);
        if last.len() > tail {
            last.pop_front();
            between += 1;
        }
        true
    })?;
    Ok((first, last.into(), between))
}

/// The newlines in `file` from byte `from` to byte `to`, read in chunks:
/// no further than `to` though the file grows meanwhile, as a running
/// task's output does.
fn line_ends_between(file: &mut std::fs::File, from: u64, to: u64) -> std::io::Result<u64> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(from))?;
    let mut bounded = file.take(to.saturating_sub(from));
    let mut ends = 0u64;
    let mut buf = vec![0u8; 256 << 10];
    loop {
        let n = bounded.read(&mut buf)?;
        if n == 0 {
            return Ok(ends);
        }
        ends += buf[..n].iter().filter(|&&b| b == b'\n').count() as u64;
    }
}

/// Where in `file`'s first `before` bytes the line starts that has `lines`
/// newlines after it: just past the `lines`th newline back from `before`,
/// read backwards in chunks; None when there are fewer.
fn start_of_last_lines(
    file: &mut std::fs::File,
    before: u64,
    lines: u64,
) -> std::io::Result<Option<u64>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut end = before;
    let mut seen = 0u64;
    let mut buf = vec![0u8; 64 << 10];
    while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let chunk = &mut buf[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(chunk)?;
        for (i, &b) in chunk.iter().enumerate().rev() {
            if b == b'\n' {
                seen += 1;
                if seen == lines {
                    return Ok(Some(start + i as u64 + 1));
                }
            }
        }
        end = start;
    }
    Ok(None)
}

/// [`output_ends`] read from the file's two ends alone, the lines between
/// counted from what its record keeps (`counted`: its first `bytes` hold
/// `line_ends` newlines, [`TaskRecord::output_count`]) and what follows
/// those bytes. None where that cannot hold (the file is shorter than the
/// count says) or the head and the tail would meet, for the caller to read
/// the whole file instead.
fn output_ends_counted(
    mut file: std::fs::File,
    head: usize,
    tail: usize,
    counted: crate::engine::task_record::OutputCount,
) -> std::io::Result<Option<OutputEnds>> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata()?.len();
    if len < counted.bytes || len == 0 {
        return Ok(None);
    }
    let ends = counted.line_ends + line_ends_between(&mut file, counted.bytes, len)?;
    let mut last = [0u8; 1];
    file.seek(SeekFrom::Start(len - 1))?;
    file.read_exact(&mut last)?;
    let ended = last[0] == b'\n';
    let total = ends + u64::from(!ended);
    let (head_n, tail_n) = (head as u64, tail as u64);
    if total <= head_n + tail_n {
        return Ok(None);
    }
    let mut first = vec![];
    file.seek(SeekFrom::Start(0))?;
    each_line(&mut file, |line| {
        first.push(line);
        first.len() < head
    })?;
    let mut lasts = vec![];
    if tail > 0 {
        // The newline that ends the last line, if it has one, starts none.
        let before = if ended { len - 1 } else { len };
        let Some(from) = start_of_last_lines(&mut file, before, tail_n)? else {
            return Ok(None);
        };
        file.seek(SeekFrom::Start(from))?;
        each_line(&mut file, |line| {
            lasts.push(line);
            lasts.len() < tail
        })?;
    }
    Ok(Some((first, lasts, total - head_n - tail_n)))
}

/// A run's command line as typed (`argv`, the program first) as arguments to
/// run it again, by their indices in it: without the program; before a
/// `--`, without the flags `drop` names, each a flag that takes a value:
/// `--x=…`, and `--x` with the argument after it.
fn again_indices(argv: &[String], drop: &[String]) -> Vec<usize> {
    let end = argv
        .iter()
        .skip(1)
        .position(|a| a == "--")
        .map_or(argv.len(), |p| p + 1);
    let mut out = vec![];
    let mut skip = false;
    for (i, arg) in argv.iter().enumerate().take(end).skip(1) {
        if std::mem::take(&mut skip) {
            continue;
        }
        if drop.iter().any(|d| arg == d) {
            skip = true;
            continue;
        }
        let with_value = drop.iter().any(|d| {
            arg.strip_prefix(d.as_str())
                .is_some_and(|rest| rest.starts_with('='))
        });
        if !with_value {
            out.push(i);
        }
    }
    out.extend(end..argv.len());
    out
}

/// A checkout ([`engine_history::checkout_of`]) as `git` gives it.
fn shown_checkout(
    (repo, origin, branch): (std::path::PathBuf, Option<String>, Option<String>),
) -> serde_json::Value {
    serde_json::json!({
        "repo": repo.to_string_lossy(),
        "origin": origin,
        "branch": branch,
    })
}

/// The outcomes `list` filters by.
const OUTCOMES: &[&str] = &[
    "ok",
    "failed",
    "error",
    "cancelled",
    "replaced",
    "running",
    "abandoned",
];

#[starlark_module]
fn history_methods(registry: &mut MethodsBuilder) {
    /// The `workspace` that names every workspace's runs for `list` and
    /// `census` (`"*"`); `aspect history list --workspace=all` passes it.
    #[starlark(attribute)]
    fn ALL<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<&'static str> {
        Ok(ALL_WORKSPACES)
    }

    /// How many of a task's newest Bazel invocations it keeps
    /// (`Retention::builds_kept`), their folders and their records; the
    /// record counts the older ones as one (`dropped`).
    fn builds_kept<'v>(
        #[allow(unused)] this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<i32> {
        let builds = RuntimeEnv::from_eval(eval)?.history.retention().builds_kept;
        Ok(builds.min(i32::MAX as usize) as i32)
    }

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

    /// The records of past runs in one workspace, newest first: at most
    /// `limit` of them, of the workspace `workspace` names: this run's own by
    /// default; for a directory, however spelled, the Aspect workspace it is
    /// in (as `std.env.aspect_root_dir()` finds one), else the directory
    /// itself, as the CLI files a run there; every workspace's for `workspace = "*"`; an empty
    /// one is an error. Only those of task `kind` (its kind, or as typed
    /// after `aspect`: `build`, `worktree add`), those that ended `outcome` (`ok`, `failed`, `error`,
    /// `cancelled`, `replaced`, `running`, `abandoned`), those run on git `branch` and
    /// those of `tasks` (each as typed after `aspect`: `build`, `history
    /// list`), when given, and with `builds`, only those that started Bazel;
    /// `default_filter()` gives the ones a list shows when nothing else is
    /// asked for. Each is a dict, as `task.json` has it, its command line
    /// redacted, with `dir` (the entry's folder), `outcome`, and each build's
    /// `build_events` (its kept stream, for `bazel.build_events.read`) where
    /// its folder has one. The current run's own record is among them,
    /// `running`, unless its task keeps no history (`task(keep_history =
    /// False)`). Once `census()` has read the workspace's history, the
    /// records come from that read, each checked again.
    fn list<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = 50)] limit: u32,
        #[starlark(require = named, default = NoneOr::None)] kind: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] outcome: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] branch: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] workspace: NoneOr<String>,
        #[starlark(require = named, default = false)] builds: bool,
        #[starlark(require = named, default = NoneOr::None)] tasks: NoneOr<UnpackList<String>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Vec<Value<'v>>> {
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        let (scope, _) = scope_of(&history, workspace.into_option())?;
        let filter = Filter {
            kind: kind.into_option(),
            outcome: outcome.into_option(),
            branch: branch.into_option(),
            builds,
            tasks: tasks.into_option().map(|t| t.items),
        };
        if let Some(o) = &filter.outcome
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
        let records = history.records(limit as usize, &scope, |dir, r| {
            let gone = abandoned(dir, r);
            seen.borrow_mut().insert(dir.to_path_buf(), gone);
            filter.keeps(r, gone)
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

    /// The `list` keyword arguments for the runs a list shows when nothing
    /// else is asked for, as a dict: `{"tasks": tasks}` when `tasks` (each
    /// as typed after `aspect`) names any, as the History feature's
    /// `main_tasks` does when `config.axl` sets it, else `{"builds":
    /// True}`, the runs that started Bazel. Used so:
    /// `history.list(**history.default_filter(tasks = names))`.
    fn default_filter<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = UnpackList::default())] tasks: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        Ok(eval
            .heap()
            .alloc(Filter::default_of(tasks.items).as_kwargs()))
    }

    /// How many runs one workspace's history keeps (the scope `workspace`
    /// names, as `list` reads it), as a dict: `runs`, those with a record
    /// that reads, which `list` lists; `without_record`, folders with no
    /// `task.json` (yet: a run starting); `newer`, records a newer CLI
    /// wrote, of a schema this one skips; and `unreadable`, those whose
    /// record is there but does not read; and `workspace`, the root of the
    /// workspace read, resolved (None for `"*"`). It reads every record in
    /// the scope once, and `list` and later calls over it answer from that read,
    /// a record rewritten since (a run that ended) read again. With `since`
    /// (an entry's folder, as a record's `dir` names it), only the entries
    /// from the newest down to it, read for this answer alone: what a `list`
    /// that stopped there passed.
    fn census<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] since: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] workspace: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let history = &RuntimeEnv::from_eval(eval)?.history;
        let (scope, root) = scope_of(history, workspace.into_option())?;
        let scan = match since.into_option() {
            Some(since) => history.scan_since(&scope, std::path::Path::new(&since)),
            None => history.scan(&scope),
        };
        Ok(eval.heap().alloc(serde_json::json!({
            "runs": scan.records.len(),
            "without_record": scan.without_record,
            "newer": scan.newer,
            "unreadable": scan.unreadable,
            "workspace": root.map(|r| r.to_string_lossy().into_owned()),
        })))
    }

    /// Every workspace the history keeps runs of, the one used most recently
    /// first, each a dict: its folder's `workspace.json`, `root` (the
    /// workspace's root, or the directory a run outside any ran in),
    /// `created` (UTC), `mount` (the mount point the root is under, for
    /// telling a removed root from one whose volume is not mounted) and, for
    /// one in a git repository, `repo` (its common
    /// git directory, the same for a clone and its worktrees; None while git
    /// could not tell, with `checked`, when it was asked) and `origin` (its
    /// `remote.origin.url` without credentials, when it has one), beside
    /// `git_link`, the history's own note of where the checkout's `.git`
    /// leads, for telling when to ask git again; with
    /// `workspace` (False for a directory outside any workspace),
    /// `dir` (its folder), `newest` (its newest run's entry folder, a
    /// record's `dir`) and `newest_started` (when that started, UTC), both
    /// None for a folder with no run, and `gone` (its root gone, by `aspect
    /// gc`'s rule). A folder whose `workspace.json` does not read has only
    /// those four. With `dirs` (workspaces' folders, as records' `dir`s are
    /// in them), only those, read alone, so a list names the folders its
    /// runs came from without reading every one. An empty `repo` is an error;
    /// with one, only the workspaces of that git repository: its common git
    /// directory as `repo` holds it, or any checkout of it (a clone's or a
    /// worktree's root, a folder in one, `std.env.git_root_dir()`).
    fn workspaces<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] repo: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] dirs: NoneOr<UnpackList<String>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Vec<Value<'v>>> {
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        let repo = repo.into_option();
        if repo.as_deref() == Some("") {
            anyhow::bail!("repo is empty: give a checkout of the repository, or its git directory");
        }
        let listed = match dirs.into_option() {
            Some(dirs) => {
                let dirs: Vec<_> = dirs.items.iter().map(std::path::PathBuf::from).collect();
                history.workspaces_of(&dirs)
            }
            None => history.workspaces(),
        };
        let folders = match repo {
            Some(repo) => engine_history::in_repo(listed, std::path::Path::new(&repo)),
            None => listed,
        };
        Ok(folders
            .iter()
            .map(|folder| eval.heap().alloc(shown_folder(folder)))
            .collect())
    }

    /// The git checkout directory `dir` is in, as a dict: `repo`, its
    /// common git directory, resolved (the same for a clone and each of its
    /// worktrees, as `workspaces` names a workspace's); `origin`, its
    /// `remote.origin.url` with any login left out, as `workspaces` gives it
    /// (None without one); and `branch`, the branch checked out (None when
    /// `HEAD` is detached). None outside a checkout, or where git does not
    /// answer. Runs git.
    fn git<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] dir: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<Value<'v>>> {
        Ok(NoneOr::from_option(
            engine_history::checkout_of(std::path::Path::new(dir))
                .map(|checkout| eval.heap().alloc(shown_checkout(checkout))),
        ))
    }

    /// The folders of workspaces since removed, which `aspect gc` removes,
    /// as a dict: `max_age_days`, how long a run is kept (the records' age,
    /// which a dead workspace's newest run is past), and `workspaces`, each
    /// as `workspaces` gives it with its `size` in bytes. A folder is dead
    /// when the system says the root its `workspace.json` names is not there
    /// (a root it cannot look at, or under a volume not mounted, is not
    /// gone), its newest run (else its making) is past that age, nothing in
    /// it was written within the hour, and no run in it is still going.
    fn dead_workspaces<'v>(
        #[allow(unused)] this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        let workspaces: Vec<serde_json::Value> = history
            .dead_workspaces()
            .iter()
            .map(|(folder, size)| {
                let mut value = shown_folder(folder);
                value["size"] = (*size).into();
                value
            })
            .collect();
        let days = history.retention().record_age.as_secs() / (24 * 60 * 60);
        Ok(eval.heap().alloc(serde_json::json!({
            "max_age_days": days,
            "workspaces": workspaces,
        })))
    }

    /// Remove a dead workspace's folder (`dir`, as `dead_workspaces` gives
    /// it), checked again now: whether it was removed (or another `aspect gc`
    /// at once had), False when it is no longer dead (a run used it since).
    /// An error for a path that is no
    /// workspace's folder in the history, or a removal that failed.
    fn remove_workspace<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] dir: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<bool> {
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        history
            .remove_workspace(std::path::Path::new(dir))
            .map_err(|e| anyhow::anyhow!("cannot remove {dir}: {e}"))
    }

    /// The output a run (`record`, as `list` gives it) kept, as it was shown
    /// (`output.ansi`, colour kept), read back as a live build's
    /// `build.output_feed()` gives lines; None when it kept none (no such
    /// file), an error when it is there but cannot be opened or read
    /// (`cannot read <path>: <why>`). Only the file's last 16 MiB is read,
    /// from its first whole line. A dict: `lines`, its last `limit` lines
    /// (5000 when not given), oldest first, each a dict of `text` (escape
    /// sequences stripped), `links` (`[start, end, url]` by character of
    /// `text`) and `colour` (the same text, its colour kept); `dropped`,
    /// how many lines of what was read came before those; `dropped_bytes`,
    /// how much of the file before what was read; and `head`, empty. With
    /// `head`, the whole file is read instead, holding only its first
    /// `head` lines (`head`, as `lines` are) and the last `limit` lines
    /// after them (`lines`, `head` of them when `limit` is not given), each
    /// cut at 256 KiB: `dropped` is then exactly how many lines came
    /// between, and `dropped_bytes` 0. Where the record says how much of
    /// the file was counted as its run ended (`output_count`), only the
    /// file's two ends and what was written after that count are read.
    fn read_output<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] record: Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] limit: NoneOr<u32>,
        #[starlark(require = named, default = 0)] head: u32,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<Value<'v>>> {
        let limit = match limit {
            NoneOr::Other(limit) => limit,
            NoneOr::None if head > 0 => head,
            NoneOr::None => READ_OUTPUT_LIMIT,
        };
        let dict = starlark::values::dict::DictRef::from_value(record);
        let dir = dict
            .as_ref()
            .and_then(|d| d.get_str("dir"))
            .and_then(|v| v.unpack_str().map(str::to_owned))
            .ok_or_else(|| {
                anyhow::anyhow!("read_output: expected a record from list() or get()")
            })?;
        let record_value = dict
            .and_then(|d| d.get_str("output_count"))
            .and_then(|v| v.to_json_value().ok())
            .map(|counted| serde_json::json!({"output_count": counted}))
            .unwrap_or_default();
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
        let shown = |raw: &[u8]| {
            let (text, links, colour) = bazel::console::feed::line_of(raw);
            serde_json::json!({"text": text, "links": links, "colour": colour})
        };
        if head > 0 {
            let counted = record_value["output_count"].as_object().and_then(|c| {
                Some(crate::engine::task_record::OutputCount {
                    bytes: c.get("bytes")?.as_u64()?,
                    line_ends: c.get("line_ends")?.as_u64()?,
                })
            });
            let read = match counted {
                Some(counted) => {
                    let copy = file.try_clone().map_err(fail)?;
                    output_ends_counted(copy, head as usize, limit as usize, counted)
                        .map_err(fail)?
                }
                None => None,
            };
            let (first, last, between) = match read {
                Some(read) => read,
                None => {
                    use std::io::Seek;
                    let mut file = file;
                    file.rewind().map_err(fail)?;
                    output_ends(file, head as usize, limit as usize).map_err(fail)?
                }
            };
            return Ok(NoneOr::Other(eval.heap().alloc(serde_json::json!({
                "head": first.iter().map(|l| shown(l)).collect::<Vec<_>>(),
                "lines": last.iter().map(|l| shown(l)).collect::<Vec<_>>(),
                "dropped": between,
                "dropped_bytes": 0,
            }))));
        }
        let (bytes, dropped_bytes) = output_tail(file, OUTPUT_READ_MAX).map_err(fail)?;
        let text = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let all: Vec<&[u8]> = if text.is_empty() {
            vec![]
        } else {
            text.split(|&b| b == b'\n').collect()
        };
        let skip = all.len().saturating_sub(limit as usize);
        let lines: Vec<serde_json::Value> = all[skip..].iter().map(|raw| shown(raw)).collect();
        Ok(NoneOr::Other(eval.heap().alloc(serde_json::json!({
            "head": [],
            "lines": lines,
            "dropped": skip,
            "dropped_bytes": dropped_bytes,
        }))))
    }

    /// The record of the run with task ID `id`, in any workspace, or whose
    /// entry's folder is named `id`, or whose ID alone starts with `id`, as
    /// `list` gives it; None when it is not kept. This run's own record has
    /// its `git` details as far as they have come, which its file gets only
    /// as it ends. A record a newer CLI wrote, of a schema this one cannot
    /// read, is a dict of only `dir`,
    /// `cli_version` (the version that wrote it, "" when unknown) and `newer`
    /// (True); one whose record does not read, or that has none yet, of only
    /// `dir` and `unreadable` (True); and a start of several runs' IDs a dict
    /// of only `ambiguous` (True) and `matches`, their task IDs, newest first.
    fn get<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] id: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<Value<'v>>> {
        use engine_history::{Found, Kept};
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        let value = match history.find(id) {
            Found::None => return Ok(NoneOr::None),
            Found::Several(dirs) => serde_json::json!({
                "ambiguous": true,
                "matches": dirs
                    .iter()
                    .filter_map(|d| engine_history::entry_task_id(d))
                    .collect::<Vec<_>>(),
            }),
            Found::One(dir) => match engine_history::read_entry(&dir) {
                Kept::Record(mut record) => {
                    // A running record gets its git details only as it
                    // ends; this run's own has them already.
                    if record.git.is_none() && history.entry().as_deref() == Some(dir.as_path()) {
                        record.git = history.running_git();
                    }
                    let gone = abandoned(&dir, &record);
                    shown(&dir, &record, gone)
                }
                Kept::Newer(version) => serde_json::json!({
                    "dir": dir.to_string_lossy(),
                    "cli_version": version,
                    "newer": true,
                }),
                Kept::Unreadable => serde_json::json!({
                    "dir": dir.to_string_lossy(),
                    "unreadable": true,
                }),
            },
        };
        Ok(NoneOr::Other(eval.heap().alloc(value)))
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

    /// The folder of this run's entry in the history, as a record's `dir`
    /// names it; None when it keeps none: its task sets
    /// `task(keep_history = False)`, or the history could not be written.
    /// What points a reader at `aspect history info` or `open` checks it first.
    fn entry<'v>(
        #[allow(unused)] this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<String>> {
        Ok(NoneOr::from_option(
            RuntimeEnv::from_eval(eval)?
                .history
                .entry()
                .map(|dir| dir.to_string_lossy().into_owned()),
        ))
    }

    /// The error `aspect history open <id>` prints where the terminal UI
    /// could not open for it, as the CLI judged it at its start (the whole
    /// reason: `--tui=false`, then the terminal's, which
    /// `std.term.tui_can_open` says alone); None where it could.
    fn open_refusal<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] id: &str,
    ) -> anyhow::Result<NoneOr<String>> {
        Ok(NoneOr::from_option(
            engine_history::tui_refusal_reason().map(|why| engine_history::open_refusal(id, &why)),
        ))
    }

    /// The run with task ID `id` (or whose entry's folder is named `id`)
    /// as a command to run it again: this CLI's own binary with the run's
    /// arguments as typed, not redacted, which the command never hands back
    /// (`std.process.Command`, ready for `current_dir`, streams and
    /// `spawn`). Before a `--` (the CLI's flags, not Bazel's arguments), the
    /// flags `drop` names, each a flag that takes a value, are left out with
    /// it: `--x=…`, and `--x` with the argument after it. A run the TUI
    /// typed with variables (`$TOKEN`, its record's `typed_argv`) has them
    /// expanded anew: bash's generated ones (`$RANDOM` and the like) to new
    /// values, as `std.env.generated_var` gives them, the rest from this
    /// process's environment, as its record keeps none of their values;
    /// the command tells the run its words as typed and the environment's
    /// values (`ASPECT_TUI_TYPED`), its secrets; an error
    /// names a variable that is unset now. With
    /// `task_id`, the run again is given that ID: `--task:id=<task_id>`
    /// before its first flag (before any `--`), as the TUI gives a command
    /// typed at its prompt one, and in its typed words at the same place.
    /// None when the run is not kept, or its record's command line was
    /// redacted on disk (once its files were pruned, or from the start,
    /// where its typed words could not be matched), as running that would
    /// pass the redactions on.
    fn command<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] id: &str,
        #[starlark(require = named, default = UnpackList::default())] drop: UnpackList<String>,
        #[starlark(require = named, default = NoneOr::None)] task_id: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<crate::engine::std::process::Command>> {
        let history = RuntimeEnv::from_eval(eval)?.history.clone();
        let Some((_, record)) = history.record(id).filter(|(_, r)| !r.argv_redacted) else {
            return Ok(NoneOr::None);
        };
        use crate::engine::task_record::{TYPED_VAR, TypedLine, expand_typed, names_variable};
        let mut argv = record.argv.clone();
        let mut values = vec![];
        let typed = record.typed_argv.len() == argv.len()
            && record.typed_argv.iter().any(|t| names_variable(t));
        if typed {
            for (word, typed) in argv.iter_mut().zip(&record.typed_argv) {
                if names_variable(typed) {
                    let (expanded, gave) = expand_typed(typed, |name| std::env::var(name).ok())?;
                    *word = expanded;
                    values.extend(gave);
                }
            }
        }
        let kept = again_indices(&argv, &drop.items);
        let mut args: Vec<String> = kept.iter().map(|&i| argv[i].clone()).collect();
        let mut typed_words: Vec<String> = if typed {
            kept.iter().map(|&i| record.typed_argv[i].clone()).collect()
        } else {
            vec![]
        };
        if let NoneOr::Other(task_id) = task_id {
            // Before its first flag: its words, the task's name, come first.
            let at = args
                .iter()
                .position(|a| a.starts_with('-'))
                .unwrap_or(args.len());
            let flag = format!("--task:id={task_id}");
            if typed {
                typed_words.insert(at, crate::engine::task_record::typed_form(&flag));
            }
            args.insert(at, flag);
        }
        let exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(&args);
        if typed {
            // The run again records its words as typed, and its variables'
            // values as its secrets, as the run the TUI typed did.
            let words = std::iter::once(crate::engine::task_record::typed_form(
                &exe.to_string_lossy(),
            ))
            .chain(typed_words)
            .collect();
            cmd.env(TYPED_VAR, TypedLine { words, values }.to_json());
        }
        Ok(NoneOr::Other(
            crate::engine::std::process::Command::from_std(cmd),
        ))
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
    /// reads it: a cancelled run that exits 0 is `ok`. A run that handed
    /// over is `replaced` unless it was stopped and its program's code is
    /// not 0.
    #[test]
    fn a_cancel_names_only_a_failed_run() {
        for (record, want) in [
            (ended(Some(0), "", false), "ok"),
            (ended(Some(3), "", false), "failed"),
            (ended(Some(8), "", true), "cancelled"),
            (ended(Some(0), "", true), "ok"),
            (ended(None, "boom", true), "error"),
            (
                TaskRecord {
                    handed_over: true,
                    ..ended(None, "", false)
                },
                "replaced",
            ),
            (
                TaskRecord {
                    handed_over: true,
                    ..ended(Some(3), "", false)
                },
                "replaced",
            ),
            (
                TaskRecord {
                    handed_over: true,
                    ..ended(Some(0), "", true)
                },
                "replaced",
            ),
            (
                TaskRecord {
                    handed_over: true,
                    ..ended(Some(130), "", true)
                },
                "cancelled",
            ),
            (
                TaskRecord {
                    handed_over: true,
                    ..ended(None, "boom", true)
                },
                "error",
            ),
        ] {
            assert_eq!(outcome_of(&record, false), want, "{record:?}");
        }
    }

    /// `workspace` reads this run's folder by default, every one for `*`,
    /// and a directory's as the CLI files a run there; an empty one is an
    /// error.
    #[test]
    fn a_workspace_names_its_scope() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("MODULE.aspect"), "").unwrap();
        std::fs::create_dir_all(ws.path().join("a/b")).unwrap();
        let h = engine_history::History::at(root.path().to_path_buf(), Default::default())
            .in_workspace(ws.path(), true);
        let folder = h.folder();
        assert_eq!(scope_of(&h, None).unwrap().0, Scope::Folder(folder.clone()));
        assert_eq!(scope_of(&h, Some("*".into())).unwrap(), (Scope::All, None));
        let sub = ws.path().join("a/b").to_string_lossy().into_owned();
        let (scope, key) = scope_of(&h, Some(sub)).unwrap();
        assert_eq!(scope, Scope::Folder(folder));
        assert_eq!(key, Some(std::fs::canonicalize(ws.path()).unwrap()));
        assert!(scope_of(&h, Some(String::new())).is_err());
        assert!(
            scope_of(&h, Some("all".into())).is_err(),
            "the CLI's word, no directory here"
        );
    }

    /// A record of task `kind` in `group`, with `builds` Bazel invocations.
    fn run(group: &[&str], kind: &str, builds: usize) -> TaskRecord {
        TaskRecord {
            status: "ended".into(),
            exit_code: Some(0),
            task: TaskIdentity {
                kind: kind.into(),
                group: group.iter().map(|g| g.to_string()).collect(),
                ..Default::default()
            },
            bazel: vec![Default::default(); builds],
            ..TaskRecord::default()
        }
    }

    /// With no tasks named, a list shows by default the runs that started
    /// Bazel; with some, the runs of those tasks, each named as typed.
    #[test]
    fn the_default_filter_is_builds_unless_tasks_are_named() {
        let build = run(&[], "build", 1);
        let worktree = run(&["worktree"], "add", 0);
        let deploy = run(&[], "deploy", 0);
        let quiet = Filter::default_of(vec![]);
        assert_eq!(quiet.as_kwargs(), serde_json::json!({"builds": true}));
        assert_eq!(
            [&build, &worktree, &deploy].map(|r| quiet.keeps(r, false)),
            [true, false, false]
        );
        let named = Filter::default_of(vec!["deploy".into(), "worktree add".into()]);
        assert_eq!(
            named.as_kwargs(),
            serde_json::json!({"tasks": ["deploy", "worktree add"]})
        );
        assert_eq!(
            [&build, &worktree, &deploy].map(|r| named.keeps(r, false)),
            [false, true, true]
        );
        assert_eq!(super::typed(&worktree.task), "worktree add");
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

    /// The builds a task dropped are handed out as one (`dropped`), the
    /// folder of one still being removed not looked in; the kept ones carry
    /// their numbers and streams.
    #[test]
    fn dropped_builds_are_handed_out_as_one() {
        let root = tempfile::tempdir().unwrap();
        let entry = root.path().join("entry");
        let stream = bazel::bes::binary_file::FILE_NAME;
        for n in [1, 12] {
            let folder = entry.join(format!("bazel/{n}"));
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(stream), b"").unwrap();
        }
        let mut record = TaskRecord::default();
        for n in [1, 12] {
            record.bazel.push(crate::engine::task_record::BazelRecord {
                number: n,
                folder: Some(format!("bazel/{n}")),
                exit_code: Some(1),
                ..Default::default()
            });
        }
        assert!(record.drop_build(1, Some(1)));
        let shown = super::shown(&entry, &record, false);
        assert_eq!(shown["bazel"].as_array().map(Vec::len), Some(1), "{shown}");
        assert_eq!(shown["bazel"][0]["number"], 12, "{shown}");
        assert!(shown["bazel"][0].get("build_events").is_some(), "{shown}");
        assert!(
            shown["bazel"][0].get("option_origins_file").is_none(),
            "{shown}"
        );
        std::fs::write(
            entry
                .join("bazel/12")
                .join(crate::engine::option_origins::FILE_NAME),
            b"{}",
        )
        .unwrap();
        let shown = super::shown(&entry, &record, false);
        assert!(
            shown["bazel"][0]["option_origins_file"]
                .as_str()
                .is_some_and(|f| f.ends_with("bazel/12/option_origins.json")),
            "{shown}"
        );
        let dropped = &shown["dropped"];
        assert_eq!(
            (&dropped["builds"], &dropped["first"], &dropped["failed"]),
            (&1.into(), &1.into(), &1.into()),
            "{shown}"
        );
        assert!(dropped.get("removing").is_none(), "bookkeeping: {shown}");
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
        let workspace_root = |w: &str| {
            crate::engine::history::resolved_root(std::path::Path::new(w))
                .to_string_lossy()
                .into_owned()
        };
        let root = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(root.path()).unwrap().join("ws");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, root.path().join("link")).unwrap();
        let want = real.to_string_lossy().into_owned();
        let linked = format!("{}/link/", root.path().display());
        assert_eq!(workspace_root(&linked), want);
        assert_eq!(workspace_root(&want), want);
        assert_eq!(workspace_root(&format!("{want}/")), want);
        assert_eq!(workspace_root("/gone/ws/"), "/gone/ws");
        let gone = format!("{}/nope/../gone/", root.path().display());
        let want_gone = std::fs::canonicalize(root.path()).unwrap().join("gone");
        assert_eq!(workspace_root(&gone), want_gone.to_string_lossy());
        assert_eq!(workspace_root("/gone/x/../ws"), "/gone/ws");
        assert_eq!(workspace_root("/"), "/");
        let here = std::fs::canonicalize(".").unwrap();
        assert_eq!(workspace_root("."), here.to_string_lossy());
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

    /// A dropped flag goes with its value, written with `=` or as the next
    /// argument; a flag it starts (`--task:idle`), and a word after a `--`,
    /// stay.
    #[test]
    fn a_dropped_flag_goes_with_its_value() {
        let v = |s: &[&str]| s.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let drop = v(&["--task:id"]);
        let again = |argv: &[String], drop: &[String]| -> Vec<String> {
            super::again_indices(argv, drop)
                .into_iter()
                .map(|i| argv[i].clone())
                .collect()
        };
        assert_eq!(
            again(
                &v(&[
                    "/bin/aspect",
                    "build",
                    "--task:id",
                    "abc",
                    "//x",
                    "--task:id=def",
                    "--task:idle=1",
                    "--task:name",
                    "n",
                    "//y"
                ]),
                &drop,
            ),
            v(&["build", "//x", "--task:idle=1", "--task:name", "n", "//y"])
        );
    }

    /// A run's arguments to run it again: the program and the dropped
    /// flags left out before a `--`, Bazel's arguments after it as they
    /// were.
    #[test]
    fn a_runs_arguments_again() {
        let v = |s: &[&str]| s.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let drop = v(&["--task:id"]);
        let again = |argv: &[String], drop: &[String]| -> Vec<String> {
            super::again_indices(argv, drop)
                .into_iter()
                .map(|i| argv[i].clone())
                .collect()
        };
        assert_eq!(
            again(
                &v(&[
                    "/bin/aspect",
                    "test",
                    "--task:id=abc",
                    "//a",
                    "--",
                    "--task:id",
                    "x"
                ]),
                &drop,
            ),
            v(&["test", "//a", "--", "--task:id", "x"])
        );
        assert_eq!(
            again(&v(&["/bin/aspect", "test", "--task:id"]), &drop),
            v(&["test"]),
            "a flag with no value left is dropped alone"
        );
        assert_eq!(again(&[], &drop), Vec::<String>::new());
    }

    /// `git` gives a checkout as a dict of its repo, origin and branch, and
    /// None for a directory in no checkout.
    #[test]
    fn git_gives_a_checkout_or_none() {
        assert_eq!(
            shown_checkout((
                std::path::PathBuf::from("/w/.git"),
                None,
                Some("main".into())
            )),
            serde_json::json!({"repo": "/w/.git", "origin": null, "branch": "main"})
        );
        let plain = tempfile::tempdir().unwrap();
        let code = format!(
            r#"
def _impl(ctx):
    return 0 if ctx.std.history.git("{}") == None else 1

t = task(implementation = _impl)
"#,
            plain.path().display()
        );
        assert_eq!(crate::test::eval(&code).run_task(0).unwrap(), Some(0));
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

    /// Read with a head, an output gives its first lines, its last after
    /// them and exactly how many came between, however long; a short one
    /// is all head and tail; a line past the cap is cut.
    #[test]
    fn an_outputs_ends_count_what_is_between() {
        let ends = |text: &[u8], head, tail| {
            let mut f = tempfile::tempfile().unwrap();
            std::io::Write::write_all(&mut f, text).unwrap();
            std::io::Seek::rewind(&mut f).unwrap();
            let (first, last, between) = super::output_ends(f, head, tail).unwrap();
            let text = |v: Vec<Vec<u8>>| {
                v.into_iter()
                    .map(|l| String::from_utf8(l).unwrap())
                    .collect::<Vec<_>>()
            };
            (text(first), text(last), between)
        };
        let lines: String = (1..=600).map(|i| format!("line {i}\n")).collect();
        let (first, last, between) = ends(lines.as_bytes(), 40, 3);
        assert_eq!(
            (first.len(), first[0].as_str(), first[39].as_str()),
            (40, "line 1", "line 40")
        );
        assert_eq!(last, ["line 598", "line 599", "line 600"]);
        assert_eq!(between, 557);
        assert_eq!(
            ends(b"a\nb\n\nc", 2, 3),
            (vec!["a".into(), "b".into()], vec!["".into(), "c".into()], 0)
        );
        assert_eq!(ends(b"", 2, 3), (vec![], vec![], 0));
        let long = [vec![b'x'; super::OUTPUT_LINE_MAX + 10], b"\nend\n".to_vec()].concat();
        let (first, last, between) = ends(&long, 1, 1);
        assert_eq!(
            (first[0].len(), last, between),
            (super::OUTPUT_LINE_MAX, vec!["end".to_owned()], 0)
        );
    }

    /// Read from its ends with a kept count, an output gives what the whole
    /// read gives, the count only of what its record counted (a prefix,
    /// what was written after it counted anew), ended or not, a line past
    /// the cap included; a count the file is shorter than, or ends that
    /// would meet, is left to the whole read.
    #[test]
    fn an_outputs_ends_read_with_a_kept_count_agree_with_the_whole_read() {
        use crate::engine::task_record::OutputCount;
        let file = |text: &[u8]| {
            let mut f = tempfile::tempfile().unwrap();
            std::io::Write::write_all(&mut f, text).unwrap();
            std::io::Seek::rewind(&mut f).unwrap();
            f
        };
        let count = |text: &[u8], bytes: usize| OutputCount {
            bytes: bytes as u64,
            line_ends: text[..bytes].iter().filter(|&&b| b == b'\n').count() as u64,
        };
        let long = [vec![b'x'; super::OUTPUT_LINE_MAX + 10], b"\n".to_vec()].concat();
        let many: Vec<u8> = (1..=600)
            .flat_map(|i| format!("line {i}\n").into_bytes())
            .collect();
        let unended = [many.clone(), b"last".to_vec()].concat();
        let with_long = [many.clone(), long.clone(), many.clone()].concat();
        for text in [&many, &unended, &with_long] {
            for (head, tail) in [(40, 3), (1, 1), (40, 0), (5, 200)] {
                let whole = super::output_ends(file(text), head, tail).unwrap();
                for at in [text.len(), text.len() / 2, 0] {
                    let counted =
                        super::output_ends_counted(file(text), head, tail, count(text, at))
                            .unwrap();
                    assert_eq!(counted.as_ref(), Some(&whole), "{head} {tail} at {at}");
                }
            }
        }
        let short = b"a\nb\nc\n";
        assert_eq!(
            super::output_ends_counted(file(short), 2, 1, count(short, 6)).unwrap(),
            None,
            "the ends meet"
        );
        let past = OutputCount {
            bytes: 1 << 20,
            line_ends: 3,
        };
        assert_eq!(
            super::output_ends_counted(file(&many), 2, 1, past).unwrap(),
            None,
            "a count the file is shorter than"
        );
    }
}
