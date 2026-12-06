//! Each task invocation's files, kept for later. The history root holds one
//! folder per Aspect workspace, the root `config.axl` and the task surface
//! hang off (`std.env.aspect_root_dir()`), so a Bazel sub-workspace's runs go
//! in its Aspect workspace's: the folder is named by the MD5 of the
//! workspace root's resolved path, in hex ([`folder_name`]). A run outside
//! any workspace goes in the folder of the directory it ran in. Each folder
//! holds [`WORKSPACE_FILE`], `{"root": <path>, "created": <UTC time>}` with
//! `"workspace": false` added for a directory that is no workspace, and, in a
//! git repository, `repo`, its common git directory, which a clone and all
//! its worktrees share, and `origin`, its `remote.origin.url` with any user
//! information left out ([`shown_origin`]), when it has one ([`repo_of`]),
//! for finding a repository's workspaces ([`History::workspaces_of_repo`]),
//! with where the checkout's `.git` leads (`git_link`); git is asked only
//! when those are due ([`repo_due`]), a failed answer kept as
//! `"repo": null` with when it was asked (`checked`), and all are dropped
//! once the root is in no git checkout ([`History::mark_folder`]); and one
//! entry per task invocation run there, named `<start>-<task-id>` where
//! `<start>` is the UTC start time as `YYYYMMDDTHHMMSSmmmZ`, so the names
//! alone list the history in order, across folders too. Nothing else under
//! the root is read as history or pruned: folders not named so, and entries
//! not in a workspace's folder, are passed over.
//!
//! A task ID names one run, so an explicit one already here, in any
//! workspace's folder, is refused to a task that keeps a history (see
//! [`History::earlier_run`]). A task that keeps a history (every task but one
//! that sets `task(keep_history = False)`) has its entry made when it starts,
//! holding its record, `task.json` (see [`task_record`]): what ran, where,
//! how it ended, and each of its Bazel invocations, with a summary of each
//! one's build event stream; and its output, `output.log` and `output.ansi`
//! (see [`crate::out::keep_output`]). A run that never began its task (a
//! stop ended it in the CLI's start-up, or the TUI that started it was gone)
//! has its entry made as it ends, holding `task.json` alone
//! ([`History::keep_unstarted_run`]). A subfolder per Bazel invocation that
//! keeps a file (`bazel/<n>`, counting only those) is made at its spawn.
//!
//! A Bazel invocation's folder holds its compact execution log, workspace log,
//! trace profile, build event stream and Bazel's raw log (`console.log`, with
//! a `console.collapsed-<n>.log` per kind of message the console folded),
//! each when the build has one, and the action and test logs the build was
//! asked to keep (`actions/` and `testlogs/`, listed in `actions.json` and
//! `testlogs.json`; see `ctx.bazel.build` and `bazel::bes::sink::keep`). The
//! folders are readable by their user alone, since an execution log holds
//! action command lines and environment variables unredacted, and the raw
//! console what a stage redacted; the build event stream is kept as the CLI
//! redacted it.
//!
//! Bazel reads some of these files back after the build (it uploads the
//! compact execution log as a build tool log, possibly after the client has
//! exited), so nothing here is moved or deleted by the Bazel invocation that
//! wrote it, nor while Bazel may still read it. A task invocation keeps its
//! newest [`Retention::builds_kept`] Bazel invocations, their folders and
//! their records, so one that runs Bazel again and again (`--watch`) holds
//! no more however long it runs: as `bazel/<n>` is made, each `bazel/<m>`
//! with `m <= n - builds_kept` goes once its client has exited and its
//! upload is over: its Bazel server has exited, or a Bazel invocation of the
//! task on the same server, started after that, has reached Bazel's command
//! start, which waited for or cancelled the upload ([`trim_builds`]). The
//! record drops it, counting it among those dropped, before its folder goes.
//!
//! A [`prune`] removes old task invocations' files, across every
//! workspace's folder, keeping each one's record with its command line
//! redacted, started in the background by an invocation's Bazel builds that
//! keep a file, the first and then one at least [`Retention::every`] after
//! the last prune (a long `--watch` session's too), unless another task
//! pruned within that: the oldest started first while the history is over
//! [`Retention::budget`], never below [`Retention::keep`] invocations that
//! built, and never one written to within [`Retention::guard`], which may be
//! a build or an upload still running in another workspace, nor one whose
//! record says its run is still going ([`task_record::still_running`]:
//! another live process, the record written within a week). Past that, a run
//! elsewhere that has gone longer than the guard without writing, and is not
//! among the newest kept, can lose its files; its record, written again
//! later, stays evicted. Entries with no build's files (a task that never
//! built, one evicted) do not count toward `keep`; the output they hold
//! counts toward the budget, measured by a stat of each file rather than a
//! walk, and they are capped apart, their output with them, by
//! [`Retention::records`] and [`Retention::record_age`] in each workspace's
//! folder and by [`Retention::records_total`] across them all
//! ([`prune_records`]), also at the end of a run that started no prune.
//! Dotfiles at the root serve the prune: `.pruned` and `.pruned-records`,
//! whose times are the last prune's and the last capping's, and `.sizes`,
//! the sizes of invocations that have settled (and, briefly, its temp file).
//! A write cut off before its rename leaves a temp file a prune sweeps once
//! past the guard ([`sweep_temps`]). A workspace's folder itself goes only by
//! `aspect gc`, once its root is gone and its newest run is past the records'
//! age ([`History::dead_workspaces`]).
//!
//! Reading the history back covers one workspace's folder or all of them
//! ([`Scope`]); a run is found by its ID, or the start of one, in any, in one
//! pass over them ([`History::find`], [`read_entry`]).
//! [`History::scan`] reads every entry's record in its scope once and keeps
//! them, a folder at a time, each entry checked again by its record file's
//! stamp when used, and [`History::records`] answers from that once it is
//! kept. A run whose task keeps no history ([`History::keep_none`]) makes no
//! entry and no build's folder, and starts no prune.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::task_record::{
    self, BazelRecord, BazelSlot, Link, RecordFile, TaskIdentity, TaskRecord,
};

/// The variable that moves the history root (see [`History::default_root`]).
pub const ROOT_ENV: &str = "ASPECT_HISTORY_DIR";

/// The file in a workspace's folder that says which workspace it is.
pub const WORKSPACE_FILE: &str = "workspace.json";

/// The most entries holding no build's files kept across every workspace's
/// folder, beside [`Retention::records`] in each, so many workspaces do not
/// add up without limit.
pub const RECORDS_CEILING: usize = 20000;

/// The folder of a task invocation's entry that holds one subfolder per Bazel
/// invocation.
const BAZEL_DIR: &str = "bazel";

/// The folder of Bazel invocation `n` (counted from 1) in the entry at
/// `invocation`.
pub fn bazel_dir(invocation: &Path, n: u32) -> PathBuf {
    invocation.join(BAZEL_DIR).join(n.to_string())
}

/// Create `dir` and its missing parents readable by this user alone: an
/// execution log holds action command lines and environment variables, and
/// nothing redacts it on disk.
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// A workspace's root as the history names it: absolute, from the current
/// directory, its symbolic links resolved, without a trailing `/`; one that
/// does not resolve (since removed) as far as it does
/// ([`resolved_in_part`]).
pub fn resolved_root(workspace: &Path) -> PathBuf {
    let path = std::path::absolute(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let path = fs::canonicalize(&path).unwrap_or_else(|_| resolved_in_part(&path));
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed.len() == text.len() {
        path
    } else {
        PathBuf::from(trimmed)
    }
}

/// `path` with its `.` and `..` taken by name, as an editor reads a link.
pub(crate) fn by_name(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut named = PathBuf::new();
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
fn resolved_in_part(path: &Path) -> PathBuf {
    let named = by_name(path);
    let mut base = named.clone();
    let mut rest = vec![];
    loop {
        if let Ok(real) = fs::canonicalize(&base) {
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

/// The name of the folder for the workspace at `root`, resolved
/// ([`resolved_root`]): the MD5 of its path, in lowercase hex.
pub fn folder_name(root: &Path) -> String {
    use md5::Digest;
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(root.as_os_str()).to_vec();
    #[cfg(not(unix))]
    let bytes = root.to_string_lossy().into_owned().into_bytes();
    md5::Md5::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether `name` is a workspace's folder's: 32 lowercase hex digits.
fn is_folder_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| {
        n.len() == 32
            && n.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The workspaces' folders under `root`, in no order.
fn folders(root: &Path) -> Vec<PathBuf> {
    let Ok(read) = fs::read_dir(root) else {
        return vec![];
    };
    read.filter_map(|e| e.ok())
        .filter(|e| is_folder_name(&e.file_name()) && e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// The entries in the workspace's folder `folder`, in no order.
fn entries(folder: &Path) -> Vec<PathBuf> {
    let Ok(read) = fs::read_dir(folder) else {
        return vec![];
    };
    read.filter_map(|e| e.ok())
        .filter(|e| is_invocation_name(&e.file_name()) && e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// `dirs` the most recently started first, across folders: by name, which
/// starts with the start time.
fn newest_first(dirs: &mut [PathBuf]) {
    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
}

/// The entries in every workspace's folder under `root`, the most recently
/// started first.
pub(crate) fn all_entries(root: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = folders(root).iter().flat_map(|f| entries(f)).collect();
    newest_first(&mut all);
    all
}

/// What the history keeps.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    /// The size the history is pruned down to, every workspace's entries
    /// together. A prune runs only from a task's Bazel build that keeps a
    /// file, so entries holding only their output are held to it only then,
    /// and otherwise only by [`records`](Self::records),
    /// [`records_total`](Self::records_total) and
    /// [`record_age`](Self::record_age).
    pub budget: u64,
    /// Invocations that built always kept, the most recently started in any
    /// workspace, whatever their size, besides the current one, which a prune
    /// never removes.
    pub keep: usize,
    /// How many of a task invocation's newest Bazel invocations it keeps,
    /// their folders and their records, so one that runs Bazel again and
    /// again (`--watch`) is bounded too ([`trim_builds`]).
    pub builds_kept: usize,
    /// An invocation written to this recently is never pruned.
    pub guard: Duration,
    /// A task skips the prune when any task pruned this recently.
    pub every: Duration,
    /// An invocation idle this long has settled: its size is kept rather than
    /// measured again. Far longer than `guard`, so a build that went quiet and
    /// wrote again is still measured.
    pub settle: Duration,
    /// The most records kept in each workspace's folder of runs with no
    /// build's files (ones that never built, their output with them, and ones
    /// whose files a prune removed), the most recently started first.
    pub records: usize,
    /// The most such records kept across every workspace's folder
    /// ([`RECORDS_CEILING`]).
    pub records_total: usize,
    /// Such a record older than this goes, by its start; and a workspace's
    /// folder whose root is gone goes once its newest run is
    /// ([`History::dead_workspaces`]).
    pub record_age: Duration,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            budget: 5 << 30,
            keep: 10,
            builds_kept: 10,
            guard: Duration::from_secs(60 * 60),
            every: Duration::from_secs(10 * 60),
            settle: Duration::from_secs(24 * 60 * 60),
            records: 5000,
            records_total: RECORDS_CEILING,
            record_age: Duration::from_secs(90 * 24 * 60 * 60),
        }
    }
}

/// The Aspect workspace a run's entry goes under: its root, resolved
/// ([`resolved_root`]), whether it is a workspace at all (a run outside any
/// goes under the directory it ran in, [`workspace_key`]), and the root of
/// the git repository it is in, if any, whose identity its folder notes.
#[derive(Debug, Clone, PartialEq)]
pub struct Workspace {
    pub root: PathBuf,
    pub is_workspace: bool,
    pub git_root: Option<PathBuf>,
}

/// The root a run in `dir` is filed under, as the CLI finds its own
/// (`std.env.aspect_root_dir()`): the Aspect workspace `dir` is in (its
/// `MODULE.aspect` or `.aspect/version.axl`, else its Bazel workspace's
/// root), else `dir` itself, resolved ([`resolved_root`]).
pub fn workspace_key(dir: &Path) -> PathBuf {
    workspace_key_with_home(dir, dirs::home_dir().as_deref())
}

/// [`workspace_key`] with `home` the home directory, whose
/// `.aspect/version.axl` marks no workspace
/// ([`crate::project_root::find_aspect_root`]).
pub fn workspace_key_with_home(dir: &Path, home: Option<&Path>) -> PathBuf {
    let dir = resolved_root(dir);
    crate::project_root::find_aspect_root_with_home(&dir, home)
        .map(|root| resolved_root(&root))
        .unwrap_or(dir)
}

/// `git <args>` in `dir` ([`task_record::git_output`]): trimmed stdout, None
/// when it fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    task_record::git_output(std::process::Command::new("git"), dir, args)
}

/// Why the terminal UI could not open for this command, the whole reason
/// (`--tui=false`, then the terminal's), as the CLI judged it
/// ([`set_tui_refusal_reason`]); None where it could. Unset, it was not
/// judged.
static TUI_REFUSAL_REASON: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Note why the terminal UI could not open for this command, the whole
/// reason (None: it could), as the CLI judged it at its start, for
/// `std.history.open_refusal`. The first note holds.
pub fn set_tui_refusal_reason(why: Option<String>) {
    let _ = TUI_REFUSAL_REASON.set(why);
}

/// Why `aspect history open` cannot open the TUI here ([`TUI_REFUSAL_REASON`]),
/// None where it can.
pub(crate) fn tui_refusal_reason() -> Option<String> {
    TUI_REFUSAL_REASON
        .get()
        .cloned()
        .unwrap_or_else(|| Some("it was not judged here".to_owned()))
}

/// The error `aspect history open <id>` prints where the TUI cannot open
/// for it, `why`: the one wording, the CLI's and the task's.
pub fn open_refusal(id: &str, why: &str) -> String {
    format!(
        "error: aspect history open opens the TUI, which cannot open here ({why}); use `aspect history info {id}`"
    )
}

/// The record of the run that handed over to a program
/// ([`History::end_for_exec`]), for [`hand_over_ended`].
static HANDED_OVER: Mutex<Option<Arc<RecordFile>>> = Mutex::new(None);

/// The program the run handed over to, which this process waited on (a
/// run the TUI shows), has ended, or a stop ended it: the record
/// [`History::end_for_exec`] ended takes the program's `exit_code` (the
/// stop's, 128 + its signal, for one a stop ended), whether the run was
/// stopped (`cancelled`), and when it ended, the program's run counted in.
/// Once; nothing for a run that keeps no record.
pub fn hand_over_ended(exit_code: u8, cancelled: bool) {
    let Some(file) = HANDED_OVER.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        return;
    };
    let duration = file.started().elapsed().unwrap_or_default();
    file.update(|r| {
        r.ended = Some(task_record::timestamp(SystemTime::now()));
        r.duration_ms = Some(duration.as_millis() as u64);
        r.exit_code = Some(exit_code);
        r.cancelled = cancelled;
    });
}

/// The record of the task this process runs, from [`History::begin_task`]
/// until its end is written ([`History::end_task`]), for [`end_forced`].
static RUNNING: Mutex<Option<Arc<RecordFile>>> = Mutex::new(None);

/// The record of the task this process ran, once its end is written
/// ([`History::end_task`]), in a bridged child: written again as its
/// closing line is printed after it ([`record_closing_line`]).
static AWAITING_CLOSING_LINE: Mutex<Option<Arc<RecordFile>>> = Mutex::new(None);

/// The task's closing line was printed, after its record's end was
/// written: the record written again, saying so (`closing_line_printed`). Nothing
/// outside a bridged child, or where no record ended.
pub fn record_closing_line() {
    let ended = AWAITING_CLOSING_LINE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(file) = ended {
        file.update(|_| {});
    }
}

/// The longest a forced exit waits for the record to be written, a record
/// being begun meanwhile included.
const FORCED_WRITE_WAIT: Duration = Duration::from_millis(500);

/// Set while [`History::begin_task`] makes the task's record, until it is
/// published as [`RUNNING`], and while [`History::keep_unstarted_run`]
/// writes an unstarted run's: a forced exit ([`end_forced`]) waits for it.
static BEGINNING: AtomicBool = AtomicBool::new(false);

/// Set while [`History::end_for_exec`] ends the task's record for an exec,
/// from before it claims it from [`RUNNING`] until the record is ended and
/// published for the program's end ([`HANDED_OVER`]): a forced exit
/// ([`end_forced`]) waits for it, as for [`BEGINNING`].
static ENDING_FOR_EXEC: AtomicBool = AtomicBool::new(false);

/// The longest a forced exit waits for a record being ended for an exec
/// ([`ENDING_FOR_EXEC`]): longer than [`FORCED_WRITE_WAIT`], as that end,
/// bounded by its git details' wait and its entry's lock, is what gives
/// the record its code, and the process may not exit under it.
const FORCED_EXEC_END_WAIT: Duration = Duration::from_secs(2);

/// [`ENDING_FOR_EXEC`] cleared when dropped, however `end_for_exec` returns.
struct EndingForExec;

impl Drop for EndingForExec {
    fn drop(&mut self) {
        ENDING_FOR_EXEC.store(false, Ordering::SeqCst);
    }
}

/// How long `end_for_exec` stalls between claiming the record and ending
/// it, in unit tests of a forced exit that comes meanwhile.
#[cfg(test)]
static EXEC_END_STALL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Set once a forced exit began ([`end_forced`]): a record begun after it
/// is not made. With [`BEGINNING`], one of the two always sees the other
/// (both `SeqCst`): a record is either never made or ended.
static FORCED_EXIT: AtomicBool = AtomicBool::new(false);

/// The exit code a forced exit ends the record with, set before [`FORCED_EXIT`].
static FORCED_CODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// How long `begin_task` and `keep_unstarted_run` stall before they make
/// their records, in unit tests of a forced exit that comes meanwhile.
#[cfg(test)]
static BEGIN_STALL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// [`BEGINNING`] cleared when dropped, however `begin_task` or
/// `keep_unstarted_run` returns.
struct Beginning;

impl Drop for Beginning {
    fn drop(&mut self) {
        BEGINNING.store(false, Ordering::SeqCst);
    }
}

/// This process is exiting at once, its task cut short (a second signal, or
/// a body that outlived its stop's grace): the record of the task still
/// running is ended as a stopped run, `cancelled`, with `exit_code`, when
/// it ended, how long it ran and its git details, so no surface reads it
/// as abandoned.
/// A record being begun ([`BEGINNING`], by [`History::begin_task`] or
/// [`History::keep_unstarted_run`]) is waited for, and none is begun from
/// then on ([`FORCED_EXIT`]); one `begin_task` began too slowly for the wait
/// is ended by it as it is published. A record being ended for an exec
/// ([`ENDING_FOR_EXEC`]) is waited for too, [`FORCED_EXEC_END_WAIT`] at
/// most. Written on a thread
/// of its own, all of it within [`FORCED_WRITE_WAIT`]: a record whose
/// folder lock or file is slow to get, or that cannot be written, is left
/// as it was rather than hold up the exit. Nothing where no record is
/// running (none kept, or the task's end already written,
/// [`write_forced_end`]), but for a run that handed over, whose record
/// [`History::end_for_exec`] ended: it takes `exit_code`
/// ([`hand_over_ended`]).
pub fn end_forced(exit_code: u8) {
    let until = std::time::Instant::now() + FORCED_WRITE_WAIT;
    FORCED_CODE.store(exit_code, Ordering::SeqCst);
    FORCED_EXIT.store(true, Ordering::SeqCst);
    while BEGINNING.load(Ordering::SeqCst) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    let exec_until = std::time::Instant::now() + FORCED_EXEC_END_WAIT;
    while ENDING_FOR_EXEC.load(Ordering::SeqCst) && std::time::Instant::now() < exec_until {
        std::thread::sleep(Duration::from_millis(1));
    }
    let Some(file) = RUNNING.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        // None running: where the task ended its record for an exec
        // ([`History::end_for_exec`]), that record takes this code.
        hand_over_ended(exit_code, true);
        return;
    };
    let (done, wait) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("history-forced-end".into())
        .spawn(move || {
            write_forced_end(&file, exit_code);
            let _ = done.send(());
        });
    if spawned.is_ok() {
        let _ = wait.recv_timeout(until.saturating_duration_since(std::time::Instant::now()));
    }
}

/// End `file`'s record as a forced exit's ([`end_forced`]): a stopped run,
/// `cancelled`, with `exit_code`, when it ended, how long it ran and its git
/// details. A record the task's own end got to first ([`History::end_task`],
/// `status` `ended`) is left as it is.
fn write_forced_end(file: &RecordFile, exit_code: u8) {
    let duration = file.started().elapsed().unwrap_or_default();
    // As the task's end keeps them, within its short wait.
    let git = file.git_details();
    file.update(|r| {
        if r.status == "ended" {
            return;
        }
        r.status = "ended".into();
        r.ended = Some(task_record::timestamp(SystemTime::now()));
        r.duration_ms = Some(duration.as_millis() as u64);
        r.exit_code = Some(exit_code);
        r.cancelled = true;
        if git.is_some() {
            r.git = git;
        }
    });
}

/// [`RUNNING`] let go of, where it is `file`: whether it was, so the caller
/// ends `file`'s record, which a forced exit ([`end_forced`]) then finds
/// none of.
fn claim_running(file: &Arc<RecordFile>) -> bool {
    let mut running = RUNNING.lock().unwrap_or_else(|p| p.into_inner());
    if running.as_ref().is_some_and(|r| Arc::ptr_eq(r, file)) {
        *running = None;
        return true;
    }
    false
}

/// The common git directory of the checkout at `dir` (`git rev-parse
/// --git-common-dir`), absolute and resolved: the same for a clone and each
/// of its worktrees. None when git does not answer.
pub fn common_git_dir(dir: &Path) -> Option<PathBuf> {
    let common = git(dir, &["rev-parse", "--git-common-dir"]).filter(|c| !c.is_empty())?;
    Some(resolved_root(&dir.join(common)))
}

/// The repository of the checkout at `dir`: its [`common_git_dir`], and its
/// `remote.origin.url` without credentials ([`shown_origin`]) when it has
/// one. None when git does not answer.
pub fn repo_of(dir: &Path) -> Option<(PathBuf, Option<String>)> {
    let repo = common_git_dir(dir)?;
    let origin = git(dir, &["config", "--get", "remote.origin.url"])
        .filter(|url| !url.is_empty())
        .map(|url| shown_origin(&url));
    Some((repo, origin))
}

/// The git checkout `dir` is in: its repository and origin ([`repo_of`]),
/// and the branch checked out, read from `HEAD` as a task's record reads it
/// (None when `HEAD` is detached or on no commit yet). None outside a
/// checkout, or when git does not answer.
pub fn checkout_of(dir: &Path) -> Option<(PathBuf, Option<String>, Option<String>)> {
    let (repo, origin) = repo_of(dir)?;
    let branch = git(dir, &["rev-parse", "--symbolic-full-name", "HEAD"])
        .and_then(|head| head.strip_prefix("refs/heads/").map(str::to_owned));
    Some((repo, origin, branch))
}

/// A remote's `url` without credentials: a scheme URL's login, found as the
/// build event stream's redaction finds one ([`bazel::bes::redact::login_end`]:
/// a password with a `/` in it too, never an `@` in a query), left out whole
/// (`https://me:token@host/r.git` is `https://host/r.git`), but for an ssh
/// URL's bare user name (`ssh://git@host/r.git`), which names an account
/// rather than proving one; the scp form (`git@host:r.git`) as it is.
pub fn shown_origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let Some(at) = bazel::bes::redact::login_end(rest) else {
        return url.to_owned();
    };
    let ssh = matches!(
        scheme.to_ascii_lowercase().as_str(),
        "ssh" | "git+ssh" | "ssh+git"
    );
    if ssh && !rest[..at].contains(':') {
        return url.to_owned();
    }
    format!("{scheme}://{}", &rest[at + 1..])
}

/// The [`WORKSPACE_FILE`] in `folder`, when it reads as an object naming a
/// root: one with no `root`, or an empty one, is as good as none.
fn read_workspace_file(folder: &Path) -> Option<serde_json::Map<String, serde_json::Value>> {
    let bytes = fs::read(folder.join(WORKSPACE_FILE)).ok()?;
    match serde_json::from_slice::<serde_json::Value>(&bytes).ok()? {
        serde_json::Value::Object(map)
            if map
                .get("root")
                .and_then(|r| r.as_str())
                .is_some_and(|r| !r.is_empty()) =>
        {
            Some(map)
        }
        _ => None,
    }
}

/// How long a failed check of a folder's repository stands before git is
/// asked again, unless the checkout's [`git_link`] changes first.
const REPO_RECHECK: Duration = Duration::from_secs(24 * 60 * 60);

/// The fields of a [`WORKSPACE_FILE`] that [`note_repo`] writes, and that
/// a workspace in no git checkout drops ([`History::mark_folder`]).
const REPO_FIELDS: [&str; 4] = ["repo", "origin", "checked", "git_link"];

/// Where the checkout's `.git` under `git_root` leads, links followed: a
/// file's contents, trimmed (`gitdir: ...`, a worktree's or a submodule's),
/// or a directory's resolved path ([`resolved_root`]), a clone's own
/// repository. None when no `.git` reads: none there, or one that cannot be
/// read.
fn git_link(git_root: &Path) -> Option<String> {
    let dot_git = git_root.join(".git");
    if fs::metadata(&dot_git).ok()?.is_dir() {
        return Some(resolved_root(&dot_git).to_string_lossy().into_owned());
    }
    fs::read_to_string(&dot_git)
        .ok()
        .map(|text| text.trim().to_owned())
}

/// Whether a folder's repository is to be checked again, told by a few
/// stats and a small read, no git: its [`WORKSPACE_FILE`] (`info`,
/// written at `written`) is new or names no repository; the checkout's
/// [`git_link`] (under `git_root`) is not the one noted (`git_link`), as
/// when a worktree, or a link to a `.git` file or directory, is pointed at
/// another repository; the repository it names is gone, or its `config`
/// (where `origin` lives) has changed since; or the last check failed
/// (`"repo": null`) a day ago ([`REPO_RECHECK`]). No time on `.git` counts,
/// so the git commands that touch a clone's `.git` directory, or a
/// worktree's `.git` written again as it was, ask git nothing.
fn repo_due(
    info: Option<&serde_json::Map<String, serde_json::Value>>,
    written: Option<SystemTime>,
    git_root: &Path,
) -> bool {
    let Some(info) = info else {
        return true;
    };
    let noted = info.get("git_link").and_then(|link| link.as_str());
    if noted != git_link(git_root).as_deref() {
        return true;
    }
    match info.get("repo") {
        Some(serde_json::Value::String(repo)) => {
            let repo = Path::new(repo);
            let config = fs::metadata(repo.join("config")).and_then(|m| m.modified());
            !repo.exists() || config.ok() > written
        }
        Some(serde_json::Value::Null) => info
            .get("checked")
            .and_then(|c| c.as_str())
            .and_then(|c| chrono::DateTime::parse_from_rfc3339(c).ok())
            .is_none_or(|at| idle_for(SystemTime::from(at), REPO_RECHECK)),
        _ => true,
    }
}

/// Remove from `info` all that [`note_repo`] writes ([`REPO_FIELDS`]).
fn forget_repo(info: &mut serde_json::Map<String, serde_json::Value>) {
    for key in REPO_FIELDS {
        info.remove(key);
    }
}

/// Note in `info` the repository of the checkout at `root`, in the git
/// checkout at `git_root` ([`repo_of`]): `repo` and `origin`, or, when git
/// does not answer, `"repo": null` and when that was found (`checked`), so
/// the next task does not ask again at once ([`repo_due`]); and either way
/// where the checkout's `.git` leads ([`git_link`]).
fn note_repo(info: &mut serde_json::Map<String, serde_json::Value>, root: &Path, git_root: &Path) {
    forget_repo(info);
    if let Some(link) = git_link(git_root) {
        info.insert("git_link".into(), link.into());
    }
    match repo_of(root) {
        Some((repo, origin)) => {
            info.insert("repo".into(), repo.to_string_lossy().into_owned().into());
            if let Some(origin) = origin {
                info.insert("origin".into(), origin.into());
            }
        }
        None => {
            info.insert("repo".into(), serde_json::Value::Null);
            info.insert(
                "checked".into(),
                task_record::timestamp(SystemTime::now()).into(),
            );
        }
    }
}

/// The device `path` is on (`st_dev`); None where there is no such thing or
/// it cannot be told.
fn device_of(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        fs::metadata(path)
            .ok()
            .map(|m| std::os::unix::fs::MetadataExt::dev(&m))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// The mount point `path` is under: its highest ancestor (itself included)
/// on the same device (`st_dev`); None where that cannot be told. Recorded
/// rather than the device, whose number a remount or a reboot can change.
fn mount_point(path: &Path) -> Option<PathBuf> {
    let device = device_of(path)?;
    path.ancestors()
        .take_while(|a| device_of(a) == Some(device))
        .last()
        .map(Path::to_path_buf)
}

/// Whether `dir` is a mount point now: `/`, or on another device than its
/// parent.
fn is_mount(dir: &Path) -> bool {
    match dir.parent() {
        None => true,
        Some(parent) => device_of(dir).is_some_and(|d| device_of(parent) != Some(d)),
    }
}

/// Whether the workspace root `root`, under the mount point `mount` when it
/// was noted, is gone: the system says there is no such path, and that mount
/// point is there and a mount point still. A root it cannot look at is not
/// gone; nor is one whose mount point is gone or no longer a mount (its
/// volume not mounted: `/Volumes/<name>`, `/mnt/<name>`), whose history stays
/// until it is back. Without a mount point noted, no such path is gone.
/// Two cases read as gone though the volume may come back, both accepted: a
/// root under a bind mount on the same device (Linux) is not told from one
/// under its filesystem's own mount point, so it reads as gone while the
/// bind is not mounted; and a different volume mounted at the same path
/// makes a root missing from it read as gone.
fn root_gone(root: &Path, mount: Option<&Path>) -> bool {
    match fs::symlink_metadata(root) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        _ => return false,
    }
    mount.is_none_or(|m| m.is_dir() && is_mount(m))
}

/// Those of `folders` whose `repo` is the git repository `repo` names, as
/// [`History::workspaces_of_repo`] tells it.
pub fn in_repo(folders: Vec<Folder>, repo: &Path) -> Vec<Folder> {
    let mut wanted = vec![resolved_root(repo)];
    wanted.extend(common_git_dir(repo));
    folders
        .into_iter()
        .filter(|f| {
            f.info
                .get("repo")
                .and_then(|r| r.as_str())
                .is_some_and(|r| wanted.iter().any(|w| w.as_os_str() == r))
        })
        .collect()
}

/// Which workspaces' entries a read covers.
#[derive(Debug, Clone, PartialEq)]
pub enum Scope {
    /// One workspace's folder.
    Folder(PathBuf),
    /// Every workspace's.
    All,
}

/// A workspace's folder, as [`History::workspaces`] lists it.
#[derive(Debug, Clone)]
pub struct Folder {
    pub dir: PathBuf,
    /// Its [`WORKSPACE_FILE`] ([`read_workspace_file`]); empty when it has
    /// none that reads.
    pub info: serde_json::Map<String, serde_json::Value>,
    /// Its newest entry, and when that started; None for a folder with none.
    pub newest: Option<(PathBuf, SystemTime)>,
}

impl Folder {
    fn of(dir: PathBuf) -> Folder {
        let info = read_workspace_file(&dir).unwrap_or_default();
        let newest = entries(&dir)
            .into_iter()
            .filter_map(|e| {
                let started = started(e.file_name()?.to_str()?)?;
                Some((e, started))
            })
            .max_by(|a, b| a.0.file_name().cmp(&b.0.file_name()));
        Folder { dir, info, newest }
    }

    /// The root its [`WORKSPACE_FILE`] names, when that names one plainly:
    /// not empty, and with no U+FFFD, which is what a path that is not UTF-8
    /// was written as and names no file.
    fn root(&self) -> Option<&str> {
        self.info
            .get("root")
            .and_then(|r| r.as_str())
            .filter(|r| !r.is_empty() && !r.contains('\u{FFFD}'))
    }

    /// Whether its root is gone ([`root_gone`]); false for a folder whose
    /// file names no root plainly.
    pub fn gone(&self) -> bool {
        let mount = self
            .info
            .get("mount")
            .and_then(|m| m.as_str())
            .map(Path::new);
        self.root()
            .is_some_and(|root| root_gone(Path::new(root), mount))
    }

    /// When it was last used: its newest run's start, else when it was made.
    fn last_used(&self) -> Option<SystemTime> {
        if let Some((_, started)) = &self.newest {
            return Some(*started);
        }
        let created = self.info.get("created").and_then(|c| c.as_str())?;
        chrono::DateTime::parse_from_rfc3339(created)
            .ok()
            .map(SystemTime::from)
    }
}

/// The history root, and the task invocation whose files go into it.
#[derive(Debug)]
pub struct History {
    root: PathBuf,
    /// The workspace this run's entry goes under; see
    /// [`in_workspace`](Self::in_workspace).
    workspace: Workspace,
    /// This task's output files, as [`crate::out::keep_output`] numbered them.
    output: Mutex<Option<u64>>,
    retention: Retention,
    current: Mutex<Option<Invocation>>,
    /// See [`History::record_every_build`].
    record: AtomicBool,
    /// See [`History::first_failure`].
    failed: AtomicBool,
    /// The last prune a Bazel invocation started, left to run beside the
    /// build; see [`prune`].
    pruning: Mutex<Option<JoinHandle<()>>>,
    /// The removal of this task's older Bazel invocations' folders started by
    /// its latest one, left to run beside the build; see [`trim_builds`].
    trimming: Mutex<Option<Trim>>,
    /// The command line the task was run with; see
    /// [`set_command_line`](Self::set_command_line).
    command_line: Mutex<(Vec<String>, Vec<String>, Vec<String>)>,
    /// How the TUI typed the task with variables; see
    /// [`set_typed`](Self::set_typed).
    typed: Mutex<task_record::TypedLine>,
    /// The task invocation's `task.json`, once [`begin_task`](Self::begin_task)
    /// has written it.
    task_record: Mutex<Option<Arc<RecordFile>>>,
    /// Its Bazel invocations' places in the record, those not yet
    /// summarized ([`BazelSlot::is_summarized`]), for the task's end: the
    /// rest are let go as each build starts.
    slots: Mutex<Vec<Arc<BazelSlot>>>,
    /// Each folder's entries' records, read once by [`scan`](Self::scan) and
    /// kept for it and [`records`](Self::records), each checked again as it
    /// is used.
    scanned: Mutex<Scanned>,
    /// See [`keep_none`](Self::keep_none).
    off: AtomicBool,
}

/// What [`History::scan`] has read: each folder's scan, and whether every
/// folder was read at once.
#[derive(Debug, Default)]
struct Scanned {
    folders: HashMap<PathBuf, Arc<Scan>>,
    whole: bool,
}

/// Every entry in a scope of the history, read at once ([`History::scan`]).
#[derive(Debug, Default)]
pub struct Scan {
    /// The folder's modification time when it was read: an entry added or
    /// removed since changes it. None for a scan of several folders, which
    /// is not kept.
    stamp: Option<SystemTime>,
    /// Each entry, newest first, with its record file's stamp when it was
    /// read (None while it has none) and what it held.
    seen: Vec<(PathBuf, Option<FileStamp>, Held)>,
    /// The entries with a record that reads, newest first.
    pub records: Vec<(PathBuf, TaskRecord)>,
    /// How many entries there are.
    pub entries: usize,
    /// Entries with no record: folders that never got a `task.json`, or
    /// have not yet (a run starting).
    pub without_record: usize,
    /// Entries whose `task.json` is there but does not read.
    pub unreadable: usize,
    /// Entries whose record a newer CLI wrote, of a schema this one skips.
    pub newer: usize,
}

/// What an entry's record file held when it was read.
#[derive(Debug, Clone)]
enum Held {
    Record(Box<TaskRecord>),
    Missing,
    Unreadable,
    Newer,
}

impl Scan {
    /// A scan of `seen`, its counts and records taken from it.
    fn of(stamp: Option<SystemTime>, seen: Vec<(PathBuf, Option<FileStamp>, Held)>) -> Scan {
        let mut scan = Scan {
            stamp,
            entries: seen.len(),
            ..Scan::default()
        };
        for (dir, _, held) in &seen {
            match held {
                Held::Record(record) => scan.records.push((dir.clone(), (**record).clone())),
                Held::Missing => scan.without_record += 1,
                Held::Unreadable => scan.unreadable += 1,
                Held::Newer => scan.newer += 1,
            }
        }
        scan.seen = seen;
        scan
    }
}

/// A record file's identity, modification time and length: what a rewrite
/// in place (a run's end, an eviction) or a replacing rename changes, the
/// inode too where the clock is coarse and the size the same.
type FileStamp = (u64, SystemTime, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let ino = 0;
    Some((ino, meta.modified().ok()?, meta.len()))
}

/// What the record file at `path` holds.
fn read_held(path: &Path) -> Held {
    let Ok(bytes) = fs::read(path) else {
        return if path.exists() {
            Held::Unreadable
        } else {
            Held::Missing
        };
    };
    if let Ok(record) = serde_json::from_slice::<TaskRecord>(&bytes) {
        if record.schema <= task_record::SCHEMA {
            return Held::Record(Box::new(record));
        }
        return Held::Newer;
    }
    // A record of a newer schema may not parse as this one's at all.
    let schema = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| v.get("schema").and_then(|s| s.as_u64()));
    if schema.is_some_and(|s| s > task_record::SCHEMA as u64) {
        Held::Newer
    } else {
        Held::Unreadable
    }
}

/// Each of `dirs` with its record file's stamp and what it holds, read.
fn read_entries(dirs: Vec<PathBuf>) -> Vec<(PathBuf, Option<FileStamp>, Held)> {
    dirs.into_iter()
        .map(|dir| {
            let path = dir.join(task_record::FILE_NAME);
            let now = file_stamp(&path);
            let held = read_held(&path);
            (dir, now, held)
        })
        .collect()
}

/// The entries a run's ID names ([`History::find`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    None,
    One(PathBuf),
    /// Several runs whose IDs start so, newest first.
    Several(Vec<PathBuf>),
}

/// What an entry holds, as [`read_entry`] reads it.
#[derive(Debug, Clone)]
pub enum Kept {
    Record(Box<TaskRecord>),
    /// A record a newer CLI wrote, of a schema this one cannot read, with the
    /// version that wrote it ("" when it does not say).
    Newer(String),
    /// A record that does not read, or none yet (a run starting).
    Unreadable,
}

/// What the entry at `dir` holds.
pub fn read_entry(dir: &Path) -> Kept {
    let path = dir.join(task_record::FILE_NAME);
    match read_held(&path) {
        Held::Record(record) => Kept::Record(record),
        Held::Newer => {
            let version = fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .and_then(|v| v.get("cli_version")?.as_str().map(str::to_owned))
                .unwrap_or_default();
            Kept::Newer(version)
        }
        Held::Missing | Held::Unreadable => Kept::Unreadable,
    }
}

/// What a task's record starts with, beside its command line.
#[derive(Debug, Clone, Default)]
pub struct TaskStart {
    pub name: String,
    pub kind: String,
    pub group: Vec<String>,
    pub cli_version: String,
    pub workspace: Option<PathBuf>,
    /// The repository whose commit, branch and state are noted.
    pub git_root: Option<PathBuf>,
}

#[derive(Debug)]
struct Invocation {
    dir: PathBuf,
    bazel_invocations: u32,
}

impl History {
    /// The history at `root`, which need not exist yet, its runs filed under
    /// the current directory as no workspace until
    /// [`in_workspace`](Self::in_workspace) says otherwise.
    pub fn at(root: PathBuf, retention: Retention) -> Self {
        let here = std::env::current_dir().unwrap_or_default();
        Self {
            root,
            workspace: Workspace {
                root: resolved_root(&here),
                is_workspace: false,
                git_root: None,
            },
            output: Mutex::new(None),
            retention,
            current: Mutex::new(None),
            record: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            pruning: Mutex::new(None),
            trimming: Mutex::new(None),
            command_line: Mutex::new((vec![], vec![], vec![])),
            typed: Mutex::new(task_record::TypedLine::default()),
            task_record: Mutex::new(None),
            slots: Mutex::new(vec![]),
            scanned: Mutex::new(Scanned::default()),
            off: AtomicBool::new(false),
        }
    }

    /// This history with its runs filed under the Aspect workspace at `root`,
    /// or, when `is_workspace` is false, under `root` as the directory a run
    /// outside any workspace is in, resolved ([`resolved_root`]). Its folder
    /// notes the repository of the git checkout `root` is in, if any
    /// ([`mark_folder`](Self::mark_folder)): the root's own, not the current
    /// directory's, which may be another (a submodule, a checkout inside it).
    pub fn in_workspace(mut self, root: &Path, is_workspace: bool) -> Self {
        let root = resolved_root(root);
        let git_root = crate::project_root::find_git_root(&root);
        self.workspace = Workspace {
            root,
            is_workspace,
            git_root,
        };
        self
    }

    /// The workspace this run's entry goes under.
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// What the history keeps.
    pub fn retention(&self) -> Retention {
        self.retention
    }

    /// The folder of this run's workspace.
    pub fn folder(&self) -> PathBuf {
        self.root.join(folder_name(&self.workspace.root))
    }

    /// The folder for runs in `dir`, as a run there is filed: under the
    /// Aspect workspace it is in, else itself ([`workspace_key`]).
    pub fn folder_of(&self, dir: &Path) -> PathBuf {
        self.root.join(folder_name(&workspace_key(dir)))
    }

    /// Make `dir`, in this run's workspace's folder, and note the folder's
    /// workspace ([`mark_folder`](Self::mark_folder)).
    fn make_dir(&self, dir: &Path) -> io::Result<()> {
        create_private_dir(dir)?;
        self.mark_folder();
        Ok(())
    }

    /// Write this run's workspace's folder's [`WORKSPACE_FILE`] when it has
    /// none that reads, with the mount point the root is under (`mount`, for telling
    /// a root removed from one on a volume not mounted, [`root_gone`]), and,
    /// for a workspace whose root is in a git checkout, note its repository
    /// ([`note_repo`]) when that is due ([`repo_due`]): git runs only then,
    /// not for every task. A root in no git checkout never asks git: its
    /// file has none of [`REPO_FIELDS`], which are removed from one that had
    /// them, and is otherwise written only when missing. Best effort: a
    /// folder without the file still holds its runs.
    fn mark_folder(&self) {
        let folder = self.folder();
        let file = folder.join(WORKSPACE_FILE);
        let kept = read_workspace_file(&folder);
        let written = fs::metadata(&file).and_then(|m| m.modified()).ok();
        let git_root = self.workspace.git_root.as_deref();
        let check = match git_root {
            Some(git_root) => repo_due(kept.as_ref(), written, git_root),
            None => kept
                .as_ref()
                .is_some_and(|info| REPO_FIELDS.iter().any(|key| info.contains_key(*key))),
        };
        if kept.is_some() && !check {
            return;
        }
        let mut info = kept.unwrap_or_else(|| {
            let mut info = serde_json::Map::new();
            info.insert(
                "root".into(),
                self.workspace.root.to_string_lossy().into_owned().into(),
            );
            info.insert(
                "created".into(),
                task_record::timestamp(SystemTime::now()).into(),
            );
            if !self.workspace.is_workspace {
                info.insert("workspace".into(), false.into());
            }
            if let Some(mount) = mount_point(&self.workspace.root) {
                info.insert("mount".into(), mount.to_string_lossy().into_owned().into());
            }
            info
        });
        if check {
            match git_root {
                Some(git_root) => note_repo(&mut info, &self.workspace.root, git_root),
                None => forget_repo(&mut info),
            }
        }
        // Another run marking the folder at once writes the same.
        if let Ok(bytes) = serde_json::to_vec_pretty(&info) {
            let _ = task_record::write_private(&file, &bytes);
        }
    }

    /// The command line the task runs with, `argv` as typed (the program
    /// first), the spellings of the flags whose values are secrets, and the
    /// other short flags that take a value, for its record (see
    /// [`task_record`]).
    pub fn set_command_line(
        &self,
        argv: Vec<String>,
        secret_flags: Vec<String>,
        value_shorts: Vec<String>,
    ) {
        *self.command_line.lock().unwrap() = (argv, secret_flags, value_shorts);
    }

    /// For a run typed with variables (`$TOKEN`): its words as typed
    /// (`words`, empty where they do not match the command line), which its
    /// record keeps for the TUI (`typed_argv`), and
    /// the values the variables gave them (`values`), secrets of the run,
    /// redacted wherever its secret flags' values are.
    pub fn set_typed(&self, typed: task_record::TypedLine) {
        *self.typed.lock().unwrap() = typed;
    }

    /// [`begin`](Self::begin) the task invocation `task_id`, and make its
    /// entry with its record, `task.json`, in it. An entry that cannot be made
    /// leaves the task without one, quietly: a history is a convenience, and
    /// a task with no build to keep files for should not warn about it.
    /// Nothing once a forced exit began ([`end_forced`]), which waits for a
    /// record begun before it to be made, its output kept and published as
    /// [`RUNNING`], to end it.
    pub fn begin_task(&self, task_id: &str, start: TaskStart) {
        BEGINNING.store(true, Ordering::SeqCst);
        let _beginning = Beginning;
        if FORCED_EXIT.load(Ordering::SeqCst) {
            return;
        }
        #[cfg(test)]
        std::thread::sleep(Duration::from_millis(BEGIN_STALL_MS.load(Ordering::SeqCst)));
        let started = SystemTime::now();
        self.begin_at(task_id, started);
        let dir = match self.current.lock().unwrap().as_ref() {
            Some(invocation) => invocation.dir.clone(),
            None => return,
        };
        let git_root = start.git_root.clone();
        let record = self.new_record(task_id, start, started);
        let made = self
            .make_dir(&dir)
            .and_then(|()| RecordFile::begin(&dir, record, git_root));
        match made {
            Ok(file) => {
                // Everything the task writes from now on, beside its record.
                match crate::out::keep_output(&dir, file.secrets().to_vec()) {
                    Ok(generation) => *self.output.lock().unwrap() = Some(generation),
                    Err(e) => tracing::debug!("no output files in {}: {e}", dir.display()),
                }
                *RUNNING.lock().unwrap_or_else(|p| p.into_inner()) = Some(file.clone());
                *self.task_record.lock().unwrap() = Some(file.clone());
                // A forced exit that gave up waiting for this record: ended
                // here, as it would have ended it.
                if FORCED_EXIT.load(Ordering::SeqCst) {
                    claim_running(&file);
                    write_forced_end(&file, FORCED_CODE.load(Ordering::SeqCst));
                }
            }
            Err(e) => tracing::debug!("no history record for this task in {}: {e}", dir.display()),
        }
    }

    /// Keep the run `task_id`, which never began its task, in one write:
    /// its entry made with its record alone, `task.json`, already ended
    /// (cancelled, `exit_code`), as started at `started` and lasting
    /// `duration`, with the git details that come within a moment. For a
    /// run a stop ended in the CLI's start-up, with the start-up stage the
    /// stop came in (`stopped_in`), and for a run the TUI was gone before
    /// it began. No output files, and nothing published as [`RUNNING`]: the
    /// record is never seen running. Nothing once a forced exit began
    /// ([`end_forced`]), which waits for one being written ([`BEGINNING`]),
    /// so the record is written whole or not at all. The records are then
    /// capped, as a run's end caps them ([`History::cap_records`]), unless a
    /// forced exit has begun meanwhile.
    pub fn keep_unstarted_run(
        &self,
        task_id: &str,
        start: TaskStart,
        started: SystemTime,
        duration: Duration,
        exit_code: u8,
        stopped_in: Option<&str>,
    ) {
        let dir = {
            BEGINNING.store(true, Ordering::SeqCst);
            let _beginning = Beginning;
            if FORCED_EXIT.load(Ordering::SeqCst) {
                return;
            }
            #[cfg(test)]
            std::thread::sleep(Duration::from_millis(BEGIN_STALL_MS.load(Ordering::SeqCst)));
            self.begin_at(task_id, started);
            let dir = match self.current.lock().unwrap().as_ref() {
                Some(invocation) => invocation.dir.clone(),
                None => return,
            };
            let git_root = start.git_root.clone();
            let mut record = self.new_record(task_id, start, started);
            record.status = "ended".into();
            record.ended = Some(task_record::timestamp(started + duration));
            record.duration_ms = Some(duration.as_millis() as u64);
            record.exit_code = Some(exit_code);
            record.cancelled = true;
            record.stopped_in = stopped_in.map(str::to_owned);
            let written = self
                .make_dir(&dir)
                .and_then(|()| RecordFile::write_ended(&dir, record, git_root));
            if let Err(e) = written {
                tracing::debug!("no history record for this run in {}: {e}", dir.display());
                return;
            }
            dir
        };
        if !FORCED_EXIT.load(Ordering::SeqCst) {
            self.cap_records(&dir);
        }
    }

    /// The record of the task invocation `task_id` as it begins, `running`,
    /// started at `started`, with the command line it runs with.
    fn new_record(&self, task_id: &str, start: TaskStart, started: SystemTime) -> TaskRecord {
        let (argv, secret_flags, value_shorts) = self.command_line.lock().unwrap().clone();
        let typed = self.typed.lock().unwrap().clone();
        let (argv, argv_redacted) = task_record::recorded_argv(&argv, &typed);
        TaskRecord {
            schema: task_record::SCHEMA,
            status: "running".into(),
            cli_version: start.cli_version,
            task: TaskIdentity {
                id: task_id.to_owned(),
                name: start.name,
                kind: start.kind,
                group: start.group,
            },
            pid: std::process::id(),
            argv,
            secret_flags,
            value_shorts,
            argv_redacted,
            typed_argv: typed.words,
            values: typed.values,
            cwd: std::env::current_dir()
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_default(),
            workspace: start.workspace.map(|w| w.to_string_lossy().into_owned()),
            started: task_record::timestamp(started),
            ..Default::default()
        }
    }

    /// Note a Bazel invocation of the task: its command, patterns and flags
    /// (redacted here as any shown command line is,
    /// `bazel::bes::redact::redact_shown_args`, rc entries' alike, and the
    /// values of the task's secret flags scrubbed),
    /// its history `folder` when it keeps files, and the pid of the Bazel
    /// server it runs on ([`BazelRecord::server_pid`]). None without a
    /// record.
    pub fn bazel_started(
        &self,
        command: &str,
        patterns: &[String],
        flags: &[String],
        folder: Option<&Path>,
        server_pid: Option<u32>,
    ) -> Option<Arc<BazelSlot>> {
        let file = self.task_record.lock().unwrap().clone()?;
        let entry = file.path().parent()?.to_path_buf();
        // A secret the task passes on into a flag is redacted there too.
        let secrets = self.secret_values();
        let record = BazelRecord {
            command: command.to_owned(),
            patterns: task_record::scrub(patterns, &secrets),
            flags: bazel::bes::redact::redact_shown_args(
                task_record::scrub(flags, &secrets)
                    .iter()
                    .map(String::as_str),
                &[],
            ),
            folder: folder
                .and_then(|f| f.strip_prefix(&entry).ok())
                .map(|f| f.to_string_lossy().into_owned()),
            started: task_record::timestamp(SystemTime::now()),
            server_pid,
            ..Default::default()
        };
        let slot = BazelSlot::new(file, record, folder.map(Path::to_path_buf));
        let mut slots = self.slots.lock().unwrap();
        slots.retain(|s| !s.is_summarized());
        slots.push(slot.clone());
        Some(slot)
    }

    /// Up to `limit` records in `scope` that `keep` takes (given each one's
    /// entry folder and record), the most recently started first, with their
    /// entries' folders; unreadable ones skipped.
    pub fn records(
        &self,
        limit: usize,
        scope: &Scope,
        keep: impl Fn(&Path, &TaskRecord) -> bool,
    ) -> Vec<(PathBuf, TaskRecord)> {
        // Once scanned, answered from the scan, checked again.
        let scanned = {
            let scanned = self.scanned.lock().unwrap();
            match scope {
                Scope::Folder(dir) => scanned.folders.contains_key(dir),
                Scope::All => scanned.whole,
            }
        };
        if scanned {
            return self
                .scan(scope)
                .records
                .iter()
                .filter(|(dir, r)| keep(dir, r))
                .take(limit)
                .cloned()
                .collect();
        }
        self.entry_dirs(scope)
            .into_iter()
            .filter_map(|dir| {
                let record = task_record::read(&dir.join(task_record::FILE_NAME))?;
                Some((dir, record))
            })
            .filter(|(dir, r)| keep(dir, r))
            .take(limit)
            .collect()
    }

    /// The entries' folders in `scope`, newest first.
    fn entry_dirs(&self, scope: &Scope) -> Vec<PathBuf> {
        match scope {
            Scope::Folder(dir) => {
                let mut dirs = entries(dir);
                newest_first(&mut dirs);
                dirs
            }
            Scope::All => all_entries(&self.root),
        }
    }

    /// Every entry's record in `scope`, read once a folder at a time and kept
    /// for [`records`](Self::records): a folder read whole again when entries
    /// were added to it or removed (its modification time), else each entry
    /// whose record file changed since read anew: a run that ended or an
    /// eviction rewrote it, or a run that was starting has written it.
    pub fn scan(&self, scope: &Scope) -> Arc<Scan> {
        match scope {
            Scope::Folder(dir) => self.scan_folder(dir),
            Scope::All => {
                let scans: Vec<Arc<Scan>> = folders(&self.root)
                    .iter()
                    .map(|dir| self.scan_folder(dir))
                    .collect();
                self.scanned.lock().unwrap().whole = true;
                let mut seen: Vec<_> = scans.iter().flat_map(|s| s.seen.iter().cloned()).collect();
                seen.sort_by(|a, b| b.0.file_name().cmp(&a.0.file_name()));
                Arc::new(Scan::of(None, seen))
            }
        }
    }

    /// [`scan`](Self::scan) of the one folder `dir`, kept.
    fn scan_folder(&self, dir: &Path) -> Arc<Scan> {
        let stamp = fs::metadata(dir).and_then(|m| m.modified()).ok();
        let cached = self.scanned.lock().unwrap().folders.get(dir).cloned();
        let scan = match cached {
            Some(old) if old.stamp.is_some() && old.stamp == stamp => {
                let mut changed = false;
                let seen = old
                    .seen
                    .iter()
                    .map(|(dir, was, held)| {
                        let path = dir.join(task_record::FILE_NAME);
                        let now = file_stamp(&path);
                        if now == *was {
                            return (dir.clone(), now, held.clone());
                        }
                        changed = true;
                        (dir.clone(), now, read_held(&path))
                    })
                    .collect();
                if !changed {
                    return old;
                }
                Scan::of(stamp, seen)
            }
            _ => Scan::of(
                stamp,
                read_entries(self.entry_dirs(&Scope::Folder(dir.into()))),
            ),
        };
        let scan = Arc::new(scan);
        self.scanned
            .lock()
            .unwrap()
            .folders
            .insert(dir.to_path_buf(), scan.clone());
        scan
    }

    /// The entries in `scope` from the newest down to `since` (an entry's
    /// folder), read for this answer alone: what a list that stopped there
    /// passed.
    pub fn scan_since(&self, scope: &Scope, since: &Path) -> Arc<Scan> {
        let since = since.file_name();
        let dirs = self
            .entry_dirs(scope)
            .into_iter()
            .take_while(|dir| since.is_none_or(|s| dir.file_name().is_some_and(|n| n >= s)))
            .collect();
        Arc::new(Scan::of(None, read_entries(dirs)))
    }

    /// Every workspace's folder, the one used most recently first (by its
    /// newest run's start, else when it was made).
    pub fn workspaces(&self) -> Vec<Folder> {
        Self::newest_used_first(folders(&self.root).into_iter().map(Folder::of).collect())
    }

    /// The workspaces' folders of `dirs` alone, as
    /// [`workspaces`](Self::workspaces) orders them: those that are a
    /// workspace's folder in this history (a folder, not a symbolic link,
    /// named so, right under the root), others passed over. Only those are
    /// read, so a list names the folders its runs came from without reading
    /// every folder.
    pub fn workspaces_of(&self, dirs: &[PathBuf]) -> Vec<Folder> {
        let mut seen: Vec<&PathBuf> = vec![];
        for dir in dirs {
            let ours = dir.parent() == Some(self.root.as_path())
                && dir.file_name().is_some_and(is_folder_name)
                && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
            if ours && !seen.contains(&dir) {
                seen.push(dir);
            }
        }
        Self::newest_used_first(seen.into_iter().cloned().map(Folder::of).collect())
    }

    /// `all` the one used most recently first.
    fn newest_used_first(mut all: Vec<Folder>) -> Vec<Folder> {
        all.sort_by(|a, b| {
            b.last_used()
                .cmp(&a.last_used())
                .then_with(|| a.dir.cmp(&b.dir))
        });
        all
    }

    /// The [`workspaces`](Self::workspaces) of the git repository `repo`
    /// names: a common git directory as a folder's `repo` holds it, or any
    /// checkout of the repository (a clone's or a worktree's root, or a
    /// folder in one), whose common git directory git gives
    /// ([`common_git_dir`]).
    pub fn workspaces_of_repo(&self, repo: &Path) -> Vec<Folder> {
        in_repo(self.workspaces(), repo)
    }

    /// The folders of workspaces since removed, each with what it holds, in
    /// bytes, as [`workspaces`](Self::workspaces) orders
    /// them ([`dead`](Self::dead)).
    pub fn dead_workspaces(&self) -> Vec<(Folder, u64)> {
        self.workspaces()
            .into_iter()
            .filter_map(|folder| {
                let size = self.dead(&folder)?;
                Some((folder, size))
            })
            .collect()
    }

    /// The size of `folder` when it is a dead workspace's, else None
    /// ([`dead_as`](Self::dead_as), the folder's own name the one its root's
    /// must be).
    fn dead(&self, folder: &Folder) -> Option<u64> {
        let name = folder.dir.file_name()?.to_str()?.to_owned();
        self.dead_as(folder, &name)
    }

    /// The size of `folder` when it is the dead workspace's whose folder is
    /// named `name` (the folder itself, or renamed aside to be removed),
    /// else None: its [`WORKSPACE_FILE`] names a root ([`Folder::root`])
    /// whose folder is `name` ([`folder_name`]), and that root is gone
    /// ([`Folder::gone`]: a root that cannot be looked at, or on a volume not
    /// mounted, is not); its newest run started over
    /// [`Retention::record_age`] ago (with none, the folder was made that
    /// long ago); nothing in it was written within [`Retention::guard`]; and
    /// no run in it is still going ([`still_going`]). Never this run's
    /// workspace's.
    fn dead_as(&self, folder: &Folder, name: &str) -> Option<u64> {
        let root = folder.root()?;
        if self.root.join(name) == self.folder() || folder_name(Path::new(root)) != name {
            return None;
        }
        if !folder.gone() {
            return None;
        }
        let oldest = SystemTime::now().checked_sub(self.retention.record_age)?;
        if folder.last_used().is_none_or(|t| t >= oldest) {
            return None;
        }
        let (size, newest) = tree_size_and_newest(&folder.dir);
        if newest.is_none_or(|t| !idle_for(t, self.retention.guard)) {
            return None;
        }
        let running = entries(&folder.dir).iter().any(|entry| still_going(entry));
        (!running).then_some(size)
    }

    /// Remove the workspace's folder `dir` when it is still a dead
    /// workspace's ([`dead`](Self::dead)), checked again now; whether this
    /// call removed it (false for one already gone, another `aspect gc` at
    /// once having got there first, or never there). It is first renamed
    /// aside, out of the history's sight, and checked again there: that
    /// check decides. A run that came into the folder before the rename
    /// made it live, so it is put back ([`restore`]) with that run's entry,
    /// though not necessarily the run's record (a run caught between making
    /// its entry and writing its record keeps only the entry). A rename a
    /// process left aside is put back by a later prune ([`sweep_removals`]).
    /// A path that is no workspace's folder in this history, a symbolic link
    /// among them, is refused.
    pub fn remove_workspace(&self, dir: &Path) -> io::Result<bool> {
        let named = dir.file_name().is_some_and(is_folder_name);
        let refused = || {
            io::Error::other(format!(
                "{} is not a workspace's folder in the history at {}",
                dir.display(),
                self.root.display()
            ))
        };
        if !named || dir.parent() != Some(self.root.as_path()) {
            return Err(refused());
        }
        match fs::symlink_metadata(dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_dir() => return Err(refused()),
            Ok(_) => {}
        }
        if self.dead(&Folder::of(dir.to_path_buf())).is_none() {
            return Ok(false);
        }
        self.scanned.lock().unwrap().folders.remove(dir);
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let aside = self.root.join(aside_name(name, SystemTime::now()));
        match fs::rename(dir, &aside) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        // The rename decides: what is aside now is what goes, if it is dead
        // still; a run that came into it before the rename made it live.
        if self.dead_as(&Folder::of(aside.clone()), name).is_none() {
            restore(dir, &aside)?;
            return Ok(false);
        }
        clear_but(&aside, WORKSPACE_FILE)?;
        match fs::remove_dir_all(&aside) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(true),
        }
    }

    /// Keep nothing of this run in the history: no entry, no builds'
    /// folders, no prune; its builds' logs go to the temp dir, as where the
    /// history cannot be written, though with no warning (a task that sets
    /// `keep_history = False`).
    pub fn keep_none(&self) {
        self.off.store(true, Ordering::SeqCst);
    }

    /// Whether [`keep_none`](Self::keep_none) was asked for.
    pub fn keeps_none(&self) -> bool {
        self.off.load(Ordering::SeqCst)
    }

    /// This run's entry, while its record is kept there: from
    /// [`begin_task`](Self::begin_task) to [`end_task`](Self::end_task).
    /// None for a run that keeps no history or whose record could not be
    /// written.
    pub fn entry(&self) -> Option<PathBuf> {
        let file = self.task_record.lock().unwrap();
        file.as_ref()?.path().parent().map(Path::to_path_buf)
    }

    /// The record of the run `id` names ([`find`](Self::find)), when it is
    /// one that reads.
    pub fn record(&self, id: &str) -> Option<(PathBuf, TaskRecord)> {
        let Found::One(dir) = self.find(id) else {
            return None;
        };
        match read_entry(&dir) {
            Kept::Record(record) => Some((dir, *record)),
            _ => None,
        }
    }

    /// The entry of the run `id` names, in any workspace's folder, read in
    /// one pass over them: its task ID ignoring ASCII case, the entry
    /// folder's own name, or else the start of task IDs, which may name
    /// several.
    pub fn find(&self, id: &str) -> Found {
        let prefix = id.to_ascii_lowercase();
        let mut named = None;
        let mut starting = vec![];
        for dir in folders(&self.root).iter().flat_map(|f| entries(f)) {
            let Some(task_id) = entry_task_id(&dir) else {
                continue;
            };
            if task_id.eq_ignore_ascii_case(id) {
                return Found::One(dir);
            }
            if dir.file_name().is_some_and(|n| n == id) {
                named = Some(dir);
            } else if !prefix.is_empty() && task_id.to_ascii_lowercase().starts_with(&prefix) {
                starting.push(dir);
            }
        }
        if let Some(dir) = named {
            return Found::One(dir);
        }
        newest_first(&mut starting);
        match starting.len() {
            0 => Found::None,
            1 => Found::One(starting.remove(0)),
            _ => Found::Several(starting),
        }
    }

    /// The task's command line as its record shows it: the program first,
    /// each secret flag's value redacted ([`task_record::redact_argv`]), and
    /// each variable the TUI typed it with ([`set_typed`](Self::set_typed),
    /// [`task_record::recorded_argv`]).
    pub fn shown_command_line(&self) -> Vec<String> {
        let (argv, secret_flags, value_shorts) = &*self.command_line.lock().unwrap();
        let typed = &*self.typed.lock().unwrap();
        task_record::redact_argv(
            &task_record::recorded_argv(argv, typed).0,
            secret_flags,
            value_shorts,
        )
    }

    /// The task's command line as the TUI typed it, redacted as
    /// [`shown_command_line`](Self::shown_command_line) is but for each word
    /// that names a variable, kept as typed; empty for a run the TUI did not
    /// type with variables.
    pub fn shown_typed_command_line(&self) -> Vec<String> {
        let typed = self.typed.lock().unwrap().words.clone();
        task_record::redact_typed(&typed, &self.shown_command_line())
    }

    /// The task's secret values: those its secret flags were given on its
    /// command line, and those the TUI's variables gave it.
    pub fn secret_values(&self) -> Vec<String> {
        let (argv, secret_flags, value_shorts) = &*self.command_line.lock().unwrap();
        let mut values = task_record::secret_values(argv, secret_flags, value_shorts);
        values.extend(self.typed.lock().unwrap().values.iter().cloned());
        values
    }

    /// Add a link (a results page) to the task's record, kept scrubbed of
    /// the task's secrets' values and with the URL's credentials
    /// (`user:pass@`) stripped.
    pub fn link(&self, label: &str, url: &str) {
        if let Some(file) = self.task_record.lock().unwrap().as_ref() {
            let secrets = self.secret_values();
            let url = bazel::bes::redact::redact_url_creds(url);
            let text = task_record::scrub(&[label.to_owned(), url.into_owned()], &secrets);
            file.update(|r| {
                let link = Link {
                    label: text[0].clone(),
                    url: text[1].clone(),
                };
                if !r.links.contains(&link) {
                    r.links.push(link);
                }
            });
        }
    }

    /// The task has ended: its record says how long it ran (`duration`, as
    /// its closing line says, the screen held for its reader left out) and
    /// how it ended, with the summaries of its builds whose streams are
    /// over (one never waited for may not be), and what its `output.ansi`
    /// holds so far (`output_count`). The temp console folders
    /// not to be kept are removed ([`super::temp_console::end`]).
    pub fn end_task(
        &self,
        duration: Duration,
        exit_code: Option<u8>,
        conclusion: String,
        error: String,
        cancelled: bool,
    ) {
        self.wait_for_trim_drop();
        for slot in self.slots.lock().unwrap().drain(..) {
            slot.summarize(true);
        }
        let generation = self.output.lock().unwrap().take();
        if let Some(generation) = generation {
            crate::out::flush_output(generation);
        }
        super::temp_console::end();
        let Some(file) = self.task_record.lock().unwrap().take() else {
            return;
        };
        if let Some((bytes, line_ends)) = generation.and_then(crate::out::output_ansi_count) {
            file.note_output_count(task_record::OutputCount { bytes, line_ends });
        }
        file.end(duration, exit_code, conclusion, error, cancelled);
        claim_running(&file);
        if super::bridge::accepted().is_some() {
            *AWAITING_CLOSING_LINE
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(file.clone());
        }
        if let Some(current) = file.path().parent() {
            self.cap_records(current);
        }
    }

    /// Cap the records at the end of a run whose entry is `current`, unless
    /// it started a prune, which caps them too: runs that start none (they
    /// keep no build's files, or another task had pruned) add records, so
    /// each caps them, unless one did within `every`; and only past a cap,
    /// which the entries' names alone tell ([`over_a_cap`]), does it look at
    /// them.
    fn cap_records(&self, current: &Path) {
        let pruned = self.pruning.lock().unwrap().is_some();
        if !pruned && claim_marker(&self.root, RECORDS_PRUNED_MARKER, self.retention.every) {
            prune_records(&self.root, self.retention, current);
        }
    }

    /// What the task's end would do before it ends its record, for a task
    /// about to become another command (`Command.exec()`): its builds
    /// summarized, its output files written out whole, and the temp console
    /// folders not to be kept removed, but for those of builds still
    /// running ([`super::temp_console::before_exec`]). Before
    /// [`end_for_exec`](Self::end_for_exec), and before the program is
    /// started, so what a stop waits on while it starts stays short.
    pub fn prepare_for_exec(&self) {
        for slot in self.slots.lock().unwrap().iter() {
            slot.summarize(true);
        }
        if let Some(generation) = *self.output.lock().unwrap() {
            crate::out::flush_output(generation);
        }
        // As the task's end would, but for builds still running: no end
        // follows an exec that replaces the process.
        super::temp_console::before_exec();
    }

    /// The task is about to become another command (`Command.exec()`),
    /// whose process this one turns into, or, in a run the TUI shows, which
    /// it runs and waits on, prepared for it
    /// ([`prepare_for_exec`](Self::prepare_for_exec)): its record ended as
    /// a run that handed over (`handed_over`, no exit code, as the
    /// command's own is not known yet) with `conclusion` saying to what and
    /// its git details, kept open in case the exec fails
    /// ([`exec_failed`](Self::exec_failed)) and for the program's end where
    /// it is waited on ([`hand_over_ended`]).
    ///
    /// Whether the exec is the run's end, as it was: false where a forced
    /// exit ([`end_forced`]) is ending the run instead, for the caller to
    /// start nothing and wait for that end. The two never both end the
    /// record: this marks itself ending one ([`ENDING_FOR_EXEC`]), which the
    /// forced exit waits for, and leaves the record to a forced exit that
    /// came first; one that comes once this claimed the record finds none
    /// running, and its code is given to the record here, after it was
    /// ended, or by the forced exit, where it stopped waiting (the record is
    /// then the program's to end, which a forced exit never lets run).
    /// True for a run that keeps no record.
    pub fn end_for_exec(&self, conclusion: &str) -> bool {
        let Some(file) = self.task_record.lock().unwrap().clone() else {
            return !FORCED_EXIT.load(Ordering::SeqCst);
        };
        ENDING_FOR_EXEC.store(true, Ordering::SeqCst);
        let _ending = EndingForExec;
        if FORCED_EXIT.load(Ordering::SeqCst) {
            return false;
        }
        let claimed = claim_running(&file);
        #[cfg(test)]
        std::thread::sleep(Duration::from_millis(
            EXEC_END_STALL_MS.load(Ordering::SeqCst),
        ));
        if !claimed && FORCED_EXIT.load(Ordering::SeqCst) {
            return false;
        }
        let duration = file.started().elapsed().unwrap_or_default();
        // The git details as the task's end would keep them: no end
        // follows, and the branch is what its run is filed by.
        let git = file.git_details();
        file.update(|r| {
            r.status = "ended".into();
            r.ended = Some(task_record::timestamp(SystemTime::now()));
            r.duration_ms = Some(duration.as_millis() as u64);
            r.exit_code = None;
            r.handed_over = true;
            r.conclusion = conclusion.to_owned();
            if git.is_some() {
                r.git = git;
            }
        });
        *HANDED_OVER.lock().unwrap_or_else(|p| p.into_inner()) = Some(file);
        if FORCED_EXIT.load(Ordering::SeqCst) {
            hand_over_ended(FORCED_CODE.load(Ordering::SeqCst), true);
            return false;
        }
        true
    }

    /// The exec [`end_for_exec`](Self::end_for_exec) ended the record for
    /// failed, so the task goes on: its record running again.
    pub fn exec_failed(&self) {
        HANDED_OVER.lock().unwrap_or_else(|p| p.into_inner()).take();
        let Some(file) = self.task_record.lock().unwrap().clone() else {
            return;
        };
        // A forced exit under way keeps the record as the hand-over ended
        // it: nothing would end it running again.
        if FORCED_EXIT.load(Ordering::SeqCst) {
            return;
        }
        *RUNNING.lock().unwrap_or_else(|p| p.into_inner()) = Some(file.clone());
        file.update(|r| {
            r.status = "running".into();
            r.ended = None;
            r.duration_ms = None;
            r.exit_code = None;
            r.handed_over = false;
            r.conclusion.clear();
        });
    }

    /// Whether this is the first folder the history could not create, so a
    /// history that cannot be written is reported once per run, not per build.
    pub fn first_failure(&self) -> bool {
        !self.failed.swap(true, Ordering::SeqCst)
    }

    /// Have every Bazel build of the task write its compact execution log
    /// here, even with nothing to read it.
    pub fn record_every_build(&self) {
        self.record.store(true, Ordering::SeqCst);
    }

    /// Whether [`record_every_build`](Self::record_every_build) was asked for.
    pub fn records_every_build(&self) -> bool {
        self.record.load(Ordering::SeqCst)
    }

    /// The default root: `$ASPECT_HISTORY_DIR`, else `<cache dir>/aspect/history`,
    /// else `aspect-history` in the temp dir on a machine with no cache dir.
    /// It does not follow `$ASPECT_CLI_CACHE`, which CI points at what its
    /// warming archive keeps: unredacted execution logs stay out of that.
    pub fn default_root() -> PathBuf {
        if let Some(dir) = std::env::var_os(ROOT_ENV).filter(|d| !d.is_empty()) {
            return PathBuf::from(dir);
        }
        dirs::cache_dir()
            .map(|dir| dir.join("aspect").join("history"))
            .unwrap_or_else(|| std::env::temp_dir().join("aspect-history"))
    }

    /// Where the history is kept.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The entry an earlier run of `task_id` left in any workspace's folder,
    /// if it is still kept. IDs are compared ignoring ASCII case, as a UUID
    /// is.
    pub fn earlier_run(&self, task_id: &str) -> Option<PathBuf> {
        folders(&self.root)
            .iter()
            .flat_map(|f| entries(f))
            .find(|dir| entry_task_id(dir).is_some_and(|id| id.eq_ignore_ascii_case(task_id)))
    }

    /// Start the task invocation `task_id`, now, in this run's workspace's
    /// folder. Nothing is created on disk until its first Bazel invocation
    /// asks for a directory, unless [`begin_task`](Self::begin_task) makes
    /// its record.
    pub fn begin(&self, task_id: &str) {
        self.begin_at(task_id, SystemTime::now());
    }

    /// [`begin`](Self::begin) the task invocation `task_id`, as started
    /// `started`.
    fn begin_at(&self, task_id: &str, started: SystemTime) {
        let dir = self.folder().join(format!("{}-{task_id}", stamp(started)));
        *self.current.lock().unwrap() = Some(Invocation {
            dir,
            bazel_invocations: 0,
        });
    }

    /// A new directory for the next Bazel invocation of the current task
    /// invocation, `<invocation>/bazel/<n>`, created. Each one starts a
    /// prune of the history in the background unless a task (this one
    /// included) pruned within [`Retention::every`] or this task's last
    /// prune is still going, so a long `--watch` session keeps the rest of
    /// the history pruned too, its own entry never touched; one past
    /// [`Retention::builds_kept`] starts dropping the task's older
    /// invocations and removing their folders ([`trim_builds`]), also in
    /// the background, unless the last one's is still going (the next one
    /// catches up), so a rebuild never waits on either. A task with no
    /// record ([`begin_task`](Self::begin_task) never made one) cannot tell
    /// which builds ended, and keeps every build's folder. Without
    /// [`begin`](Self::begin) an invocation is begun under a fresh id; after
    /// [`keep_none`](Self::keep_none), none, an error.
    pub fn next_bazel_dir(&self) -> io::Result<PathBuf> {
        if self.keeps_none() {
            return Err(io::Error::other("this task keeps no history"));
        }
        let mut current = self.current.lock().unwrap();
        if current.is_none() {
            drop(current);
            self.begin(&uuid::Uuid::new_v4().to_string());
            current = self.current.lock().unwrap();
        }
        let invocation = current.as_mut().expect("begun above");
        invocation.bazel_invocations += 1;
        let dir = bazel_dir(&invocation.dir, invocation.bazel_invocations);
        // Started before the folder is made, which a full disk can refuse:
        // pruning is what frees space there.
        let mut pruning = self.pruning.lock().unwrap();
        if pruning.as_ref().is_none_or(|last| last.is_finished())
            && claim_prune(&self.root, self.retention.every)
        {
            if let Some(last) = pruning.take() {
                let _ = last.join();
            }
            let (root, retention, current) =
                (self.root.clone(), self.retention, invocation.dir.clone());
            *pruning = std::thread::Builder::new()
                .name("history-prune".into())
                .spawn(move || prune(&root, retention, &current))
                .ok();
        }
        drop(pruning);
        let (newest, builds) = (invocation.bazel_invocations, self.retention.builds_kept);
        let file = self.task_record.lock().unwrap().clone();
        if newest as usize > builds
            && let Some(file) = file
        {
            let mut trimming = self.trimming.lock().unwrap();
            if trimming
                .as_ref()
                .is_none_or(|last| last.handle.is_finished())
            {
                if let Some(last) = trimming.take() {
                    let _ = last.handle.join();
                }
                let (dropped, is_dropped) = std::sync::mpsc::channel::<()>();
                *trimming = std::thread::Builder::new()
                    .name("history-trim".into())
                    .spawn(move || trim_builds(&file, newest, builds, move || drop(dropped)))
                    .ok()
                    .map(|handle| Trim {
                        handle,
                        dropped: is_dropped,
                    });
            }
        }
        self.make_dir(&dir)?;
        Ok(dir)
    }

    /// Wait for the removal [`next_bazel_dir`](Self::next_bazel_dir) started,
    /// if any, to drop from the record the builds whose folders it removes,
    /// so the task's end writes that too, but not for the folders to go: an
    /// end (a Ctrl-C among them) never waits on a deletion. One the process
    /// exits in the middle of leaves part of a folder, among those being
    /// removed, which the entry's prune ([`evict`]) removes with the rest.
    fn wait_for_trim_drop(&self) {
        let trim = self.trimming.lock().unwrap().take();
        if let Some(trim) = trim {
            // Its sender gone: dropped, or the thread gone.
            let _ = trim.dropped.recv();
        }
    }

    /// Wait for the removal [`next_bazel_dir`](Self::next_bazel_dir) started,
    /// if any, to end, its folders gone.
    #[cfg(test)]
    pub(crate) fn wait_for_trim(&self) {
        let trim = self.trimming.lock().unwrap().take();
        if let Some(trim) = trim {
            trim.handle.join().expect("the removal panicked");
        }
    }

    /// Wait for the prune [`next_bazel_dir`](Self::next_bazel_dir) started, if
    /// any.
    #[cfg(test)]
    pub(crate) fn wait_for_prune(&self) {
        if let Some(handle) = self.pruning.lock().unwrap().take() {
            handle.join().expect("the prune panicked");
        }
    }
}

/// What a workspace's folder being removed is renamed to before it goes,
/// after a dot and its name, before when it was renamed (ms since 1970) and
/// a UUID: no workspace's folder name, so nothing reads it as history
/// meanwhile, and a run that starts in that workspace makes a folder of its
/// own ([`aside_name`]).
const REMOVING: &str = ".removing-";

/// The name the workspace's folder `name` is renamed to at `at` to be
/// removed: `.<name>.removing-<ms>-<uuid>`. Its time is in its name, for a
/// renamed folder keeps the time it was last written to.
fn aside_name(name: &str, at: SystemTime) -> String {
    let ms = at
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!(".{name}{REMOVING}{ms}-{}", uuid::Uuid::new_v4())
}

/// The workspace's folder name and when it was renamed aside, from an
/// [`aside_name`]; None for any other name.
fn parse_aside(name: &str) -> Option<(&str, SystemTime)> {
    let (folder, rest) = name.strip_prefix('.')?.split_once(REMOVING)?;
    let ms: u64 = rest.split_once('-')?.0.parse().ok()?;
    is_folder_name(folder.as_ref()).then_some((folder, UNIX_EPOCH + Duration::from_millis(ms)))
}

/// Put the workspace's folder `dir`, renamed to `aside`, back: renamed back
/// while there is no `dir`; else, when `dir` is a folder (never through a
/// symbolic link), its entries moved into the `dir` a run has made since
/// ([`move_in`]) and the rest of it removed; else left aside for a later
/// prune to try again ([`sweep_removals`]). An entry a run of it has written
/// to since (a Bazel invocation's folder, its record) is merged; its record
/// there replaces the one aside, the same run's (an entry's name is
/// unique) and newer, and anything else it has too stays aside, for a later
/// prune to try again.
fn restore(dir: &Path, aside: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if fs::rename(aside, dir).is_ok() {
                return Ok(());
            }
        }
        Ok(meta) if meta.is_dir() => {}
        _ => return Ok(()),
    }
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    let mut all = true;
    for entry in entries(aside) {
        if let Some(name) = entry.file_name() {
            all &= move_in(&entry, &dir.join(name), 2);
        }
    }
    if !all {
        return Ok(());
    }
    clear_but(aside, WORKSPACE_FILE)?;
    match fs::remove_dir_all(aside) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Move `from` to `to`, where there is nothing; where both are folders
/// (neither a symbolic link) and `depth` is above 0, each thing in `from`
/// moved the same way into `to`, a level less deep, and `from` removed once
/// empty. Whether all of `from` moved: what is in the way stays, and one
/// failure does not stop the rest; a record ([`task_record::FILE_NAME`]) in
/// the way is dropped, for the one in `to` is the same run's, written since.
/// [`restore`] merges an entry 2 deep, its files and its `bazel` folder, and
/// no Bazel invocation's folder: a record names its folder by its number
/// (`bazel/2`), so one in the way is never renumbered and stays.
fn move_in(from: &Path, to: &Path, depth: u32) -> bool {
    match fs::symlink_metadata(to) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::rename(from, to).is_ok(),
        Ok(meta)
            if meta.is_dir()
                && depth > 0
                && fs::symlink_metadata(from).is_ok_and(|m| m.is_dir()) =>
        {
            let Ok(read) = fs::read_dir(from) else {
                return false;
            };
            let mut all = true;
            for e in read.filter_map(|e| e.ok()) {
                all &= move_in(&e.path(), &to.join(e.file_name()), depth - 1);
            }
            all && fs::remove_dir(from).is_ok()
        }
        Ok(meta)
            if meta.is_file()
                && from.file_name() == Some(task_record::FILE_NAME.as_ref())
                && fs::symlink_metadata(from).is_ok_and(|m| m.is_file()) =>
        {
            fs::remove_file(from).is_ok()
        }
        _ => false,
    }
}

/// Put back each workspace's folder a removal renamed aside and a process
/// left there ([`restore`]), once renamed longer ago than `guard` (as its
/// name says, [`parse_aside`]; a newer one may be a removal still going):
/// the next `aspect gc` decides again.
fn sweep_removals(root: &Path, guard: Duration) {
    for e in fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
    {
        let name = e.file_name();
        let Some((folder, at)) = name.to_str().and_then(parse_aside) else {
            continue;
        };
        if idle_for(at, guard) && e.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = restore(&root.join(folder), &e.path());
        }
    }
}

/// Marks the last prune of the history, by its modification time.
const PRUNED_MARKER: &str = ".pruned";

/// Marks the last capping of the records by a run that pruned nothing else.
const RECORDS_PRUNED_MARKER: &str = ".pruned-records";

/// The sizes of settled invocations; see [`prune`].
const SIZES_INDEX: &str = ".sizes";

/// Whether this task prunes `root` now: when no task has within `every`, as
/// the marker's time says. A marker ahead of the clock has expired. The marker
/// is touched first, which keeps most tasks started together from each
/// pruning, though two can; a marker that cannot be written prunes anyway, as
/// on a full disk, where pruning is what frees space.
fn claim_prune(root: &Path, every: Duration) -> bool {
    claim_marker(root, PRUNED_MARKER, every)
}

/// [`claim_prune`]'s claim, of the marker `name`.
fn claim_marker(root: &Path, name: &str, every: Duration) -> bool {
    let marker = root.join(name);
    let recent = fs::metadata(&marker)
        .and_then(|m| m.modified())
        .is_ok_and(|t| !idle_for(t, every) && t <= SystemTime::now());
    if recent {
        return false;
    }
    let _ = fs::write(&marker, b"");
    true
}

/// A settled invocation's size, and the newest modification time under it
/// when it was measured.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Settled {
    size: u64,
    newest: u64,
}

/// An entry's key in the [`SIZES_INDEX`]: `<workspace's folder>/<entry>`.
fn index_key(entry: &Path) -> Option<String> {
    let name = entry.file_name()?.to_str()?;
    let folder = entry.parent()?.file_name()?.to_str()?;
    Some(format!("{folder}/{name}"))
}

/// Remove old invocations' files in every workspace's folder under `root` as
/// `retention` says, leaving `current` alone; each one's record stays
/// ([`evict`]), and the records are then capped ([`prune_records`]). Only
/// entries holding files count here, and only those with a build's toward
/// [`Retention::keep`]; one holding only its output is sized by a stat of
/// each output file and never indexed. Best effort: an entry that cannot be
/// read or removed is skipped.
///
/// It runs beside the build and is not waited for: the CLI may exit midway,
/// which leaves only a valid history: part of an entry it was removing, which
/// a later prune that would remove it finishes, once the removals that make
/// it look recent are older than the guard; or an index's temp file, which a
/// prune removes once it is older than the guard. A time ahead of the clock is
/// recent, so an entry written under a clock since set back is kept until the
/// clock catches up: keeping too much is the safe way to be wrong.
///
/// An invocation nothing has written to within [`Retention::settle`] has
/// settled: its size is kept in the [`SIZES_INDEX`] and not measured again
/// while its `bazel` folder, which a further Bazel invocation of it updates,
/// is no newer. So a prune walks only new and live entries, and stats each
/// settled one. An entry the budget would remove is measured first, so one
/// written to since it settled is seen to be live and its own size is never
/// taken on the index's word; the sizes of the newer entries counted before
/// it are, so a file removed by hand from a settled entry leaves the total
/// high until the entry is measured again. The index is a cache, rebuilt
/// whenever it is missing or unreadable, and a prune running elsewhere at
/// once costs at most a walk.
fn prune(root: &Path, retention: Retention, current: &Path) {
    let entries: Vec<PathBuf> = all_entries(root)
        .into_iter()
        .filter(|p| p != current && (holds_build(p) || output_size(p).0 > 0))
        .collect();
    // A write cut off before its rename leaves its temp file behind: the
    // index's, and a workspace's folder's file's.
    sweep_temps(root, SIZES_INDEX, retention.guard);
    sweep_removals(root, retention.guard);
    for folder in folders(root) {
        sweep_temps(&folder, "workspace", retention.guard);
    }
    let index_path = root.join(SIZES_INDEX);
    let index = read_index(&index_path);
    let mut settled = HashMap::new();
    let within_guard = |t: SystemTime| !idle_for(t, retention.guard);
    let mut total = 0u64;
    let mut builds = 0;
    for entry in &entries {
        if !holds_build(entry) {
            let (size, newest) = output_size(entry);
            total += size;
            let idle = newest.is_some_and(|t| idle_for(t, retention.guard));
            if total > retention.budget && idle && matches!(evict(entry), Ok(true)) {
                total -= size;
            }
            continue;
        }
        let protected = builds < retention.keep;
        builds += 1;
        let Some(key) = index_key(entry) else {
            continue;
        };
        let known = index.get(&key).copied().filter(|s| {
            fs::metadata(entry.join(BAZEL_DIR))
                .and_then(|m| m.modified())
                .is_ok_and(|t| secs(t) <= s.newest)
        });
        let measure = || {
            let (size, newest) = tree_size_and_newest(entry);
            let settles = newest.is_some_and(|t| idle_for(t, retention.settle));
            (
                size,
                newest.is_some_and(within_guard),
                settles.then(|| Settled {
                    size,
                    newest: secs(newest.unwrap()),
                }),
            )
        };
        let (mut size, mut recent, mut settles) = match known {
            Some(s) => (s.size, false, Some(s)),
            None => measure(),
        };
        total += size;
        let candidate = !protected && total > retention.budget;
        // Nothing is removed on the index's word: an entry is measured again,
        // so one written to since it settled is seen to be live.
        if candidate && known.is_some() {
            let size_before = size;
            (size, recent, settles) = measure();
            total = total - size_before + size;
        }
        if !candidate || total <= retention.budget || recent {
            if let Some(s) = settles {
                settled.insert(key, s);
            }
            continue;
        }
        // Gone either way, a concurrent prune having got there first.
        match evict(entry) {
            // A run still going is left whole, its files counted, and its
            // size kept if it had settled.
            Ok(false) => {
                if let Some(s) = settles {
                    settled.insert(key, s);
                }
            }
            // Part of it may be gone, so it is measured again next time.
            Err(e) if e.kind() != io::ErrorKind::NotFound => {}
            _ => total -= size,
        }
    }
    if settled != index {
        write_index(&index_path, &settled);
    }
    prune_records(root, retention, current);
}

/// Remove the temp files in `dir` of a write of `<stem>.<ext>` that was cut
/// off before its rename (`<stem>.<uuid>.tmp`, [`task_record::write_private`]
/// and [`write_index`]), once older than `guard`: a newer one may be a write
/// still in flight.
pub(crate) fn sweep_temps(dir: &Path, stem: &str, guard: Duration) {
    for e in fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
    {
        let name = e.file_name();
        let name = name.to_string_lossy();
        // The name first: only a temp file of `stem` is looked at.
        if !(name.starts_with(&format!("{stem}.")) && name.ends_with(".tmp")) {
            continue;
        }
        let stale = e
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| idle_for(t, guard));
        if stale {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Whether the entry at `dir` holds a build's files, or at most its record
/// and output (a task that never built, or one evicted).
fn holds_build(dir: &Path) -> bool {
    dir.join(BAZEL_DIR).is_dir()
}

/// The size of the task's output files in the entry at `dir`, and when they
/// were last written: a stat of each.
fn output_size(dir: &Path) -> (u64, Option<SystemTime>) {
    let mut size = 0;
    let mut newest: Option<SystemTime> = None;
    for name in [crate::out::OUTPUT_LOG, crate::out::OUTPUT_ANSI] {
        if let Ok(meta) = fs::metadata(dir.join(name)) {
            size += meta.len();
            if let Ok(t) = meta.modified() {
                newest = Some(newest.map_or(t, |n| n.max(t)));
            }
        }
    }
    (size, newest)
}

/// A removal of a task's older Bazel invocations' folders ([`trim_builds`])
/// running beside its build.
#[derive(Debug)]
struct Trim {
    handle: JoinHandle<()>,
    /// Disconnected once the removal has dropped from the record the builds
    /// whose folders it removes.
    dropped: std::sync::mpsc::Receiver<()>,
}

/// The number of the Bazel invocation whose folder in its entry is `folder`,
/// as a record names it (`bazel/3`).
fn build_number(folder: &str) -> Option<u32> {
    folder
        .strip_prefix(BAZEL_DIR)?
        .strip_prefix('/')?
        .parse()
        .ok()
}

/// Drop from the record `file` the Bazel invocations of its task that fall
/// out of its newest `builds`, and remove their folders, `newest` being the
/// number of the folder just made: each folder numbered `newest - builds` or
/// below, so a task keeps the folders of its newest `builds` invocations,
/// the one just started among them, and an invocation with no folder once
/// `builds` later ones are recorded. One with a folder goes once its client
/// has exited and its upload is over: its Bazel server has exited (a zombie
/// counts; [`bazel::process::is_pid_alive`]), or a later invocation on the
/// same server proved it over ([`reached_bazel`]: one after it in the
/// record, started after it had ended, reached Bazel's command start). The
/// record drops it first ([`TaskRecord::drop_build`]), its folder among
/// those being removed ([`task_record::DroppedBuilds::removing`]), then
/// `dropped` is called, so a reader never takes a folder going for one
/// kept; a record that cannot be written (a full disk) is put back and
/// nothing is removed this time. One not yet due (a client still going, no proof yet) is
/// caught up with by a later invocation, as is one whose drop could not be
/// written and a folder an error left behind, which stays among those being
/// removed until a later invocation sees it gone; that costs one stat each
/// time. Dropping one never loses a proof a kept one needs: a later
/// invocation that proves an earlier one over makes it due with itself.
///
/// Bazel uploads the compact execution log as a build tool log, and with
/// `--bes_upload_mode=fully_async` or `nowait_for_upload_complete` that
/// upload goes on after the client has exited, in the server; the next
/// command on the same server waits at its start for the last one's events
/// to be sent, for 5 seconds at most, and cancels the upload past that
/// (`BuildEventServiceModule.waitForPreviousInvocation`, in its
/// `beforeCommand`, before it sends `BuildStarted`). A command on another
/// server (another output base) has no such bound, so the proof is taken
/// only from one whose recorded server pid is the same
/// ([`BazelRecord::server_pid`]); a build with a folder and none recorded
/// is never dropped. A later invocation started in the same millisecond its
/// client ended in is no proof: the two cannot be ordered, and two of a
/// task's builds can overlap, the later one in the record running first.
/// The recorded pid is read before the build, so a server another client
/// replaced in between (other startup options on the same output base)
/// leaves the old one's, whose exit then says nothing of the replacement's
/// upload, which the next command there would cancel anyway. The folder
/// Bazel is writing now is never removed, nor the last one to end on a
/// server still running.
///
/// It runs beside the build, its one write of the record each time it has
/// something to drop or to see gone; the task's end waits only for that
/// write. A process that exits midway leaves part of a folder, among those
/// being removed, which the entry's prune ([`evict`]) removes with the
/// rest. The history's own [`prune`] never touches the current entry;
/// another task's spares it while its record says it is running, but a
/// `--watch` silent past a week reads as a crash's
/// ([`task_record::still_running`]) and can have its whole entry evicted:
/// a removal here then finds nothing (`NotFound` is no error), and the
/// record's next write keeps the eviction ([`RecordFile::update`]).
fn trim_builds(file: &RecordFile, newest: u32, builds: usize, dropped: impl FnOnce()) {
    let Some(entry) = file.path().parent() else {
        return;
    };
    let record = file.snapshot();
    let folder_of = |b: &BazelRecord| b.folder.as_deref().and_then(build_number);
    // The latest start of a build after each, on its server, that reached
    // Bazel.
    let mut proved: Vec<Option<&str>> = vec![None; record.bazel.len()];
    let mut latest: HashMap<u32, &str> = HashMap::new();
    for (i, b) in record.bazel.iter().enumerate().rev() {
        let Some(server) = b.server_pid else {
            continue;
        };
        proved[i] = latest.get(&server).copied();
        if reached_bazel(b) {
            let started = latest.entry(server).or_insert(b.started.as_str());
            *started = (*started).max(b.started.as_str());
        }
    }
    let upload_over = |i: usize, b: &BazelRecord| {
        b.ended.as_deref().is_some_and(|ended| {
            proved[i].is_some_and(|p| ended < p)
                || b.server_pid
                    .is_some_and(|pid| !bazel::process::is_pid_alive(pid))
        })
    };
    let last = record.builds_run();
    let due: Vec<(u32, Option<u32>)> = record
        .bazel
        .iter()
        .enumerate()
        .filter(|&(i, b)| match &b.folder {
            Some(_) => folder_of(b)
                .is_some_and(|n| n as u64 + builds as u64 <= newest as u64 && upload_over(i, b)),
            None => b.ended.is_some() && b.number as u64 + builds as u64 <= last as u64,
        })
        .map(|(_, b)| (b.number, folder_of(b)))
        .collect();
    let removing = record
        .dropped
        .as_ref()
        .map(|d| d.removing.clone())
        .unwrap_or_default();
    let gone: Vec<u32> = removing
        .iter()
        .copied()
        .filter(|&n| fs::symlink_metadata(bazel_dir(entry, n)).is_err())
        .collect();
    let mut remove: Vec<u32> = removing.into_iter().filter(|n| !gone.contains(n)).collect();
    if !due.is_empty() || !gone.is_empty() {
        let dropped = file.try_update(|r| {
            for &(number, folder) in &due {
                r.drop_build(number, folder);
            }
            if let Some(d) = r.dropped.as_mut() {
                d.removing.retain(|n| !gone.contains(n));
            }
        });
        match dropped {
            Ok(()) => remove.extend(due.iter().filter_map(|&(_, folder)| folder)),
            Err(e) => tracing::debug!("not removing builds' folders, not dropped: {e}"),
        }
    }
    dropped();
    for n in remove {
        let dir = bazel_dir(entry, n);
        if let Err(e) = fs::remove_dir_all(&dir)
            && e.kind() != io::ErrorKind::NotFound
        {
            tracing::debug!("could not remove {}: {e}", dir.display());
        }
    }
}

/// Whether the Bazel invocation `b` reached Bazel's command start: its build
/// event stream named Bazel's invocation (`BuildStarted`), which Bazel sends
/// only after its build event service has waited for, or cancelled, the last
/// command's upload. One that never got going (a stream that could not be
/// bound, [`BazelSlot::failed`]) or that Bazel refused first (its options)
/// did not.
fn reached_bazel(b: &BazelRecord) -> bool {
    b.summary
        .as_ref()
        .is_some_and(|s| !s.invocation_id.is_empty())
}

/// Remove an entry's files but its record, which is kept, its command line
/// redacted ([`TaskRecord::evict`]); one of a newer schema is kept as it is,
/// and an entry with no record goes whole. Whether it was evicted: a run
/// still running ([`task_record::still_running`]) is left whole (false),
/// since its process would write its record over the eviction's.
fn evict(entry: &Path) -> io::Result<bool> {
    let record_path = entry.join(task_record::FILE_NAME);
    if !record_path.is_file() {
        return fs::remove_dir_all(entry).map(|()| true);
    }
    // Under the entry's lock, which the run's own writes hold too.
    task_record::with_entry_lock(entry, || evict_locked(entry, &record_path))
}

fn evict_locked(entry: &Path, record_path: &Path) -> io::Result<bool> {
    // Its process would write its record over the eviction's at its end.
    let (record, going) = record_and_going(entry);
    if going {
        return Ok(false);
    }
    clear_but(entry, task_record::FILE_NAME)?;
    // A record this CLI cannot read (a newer one's) is left as it is.
    let Some(mut record) = record else {
        return Ok(true);
    };
    record.evict(SystemTime::now());
    let bytes = serde_json::to_vec_pretty(&record).map_err(io::Error::other)?;
    task_record::write_private(record_path, &bytes).map(|()| true)
}

/// The record in the entry at `entry`, when it reads, and whether its run is
/// still going ([`task_record::still_running`], by the record and when it
/// was last written).
fn record_and_going(entry: &Path) -> (Option<TaskRecord>, bool) {
    let path = entry.join(task_record::FILE_NAME);
    let record = task_record::read(&path);
    let written = fs::metadata(&path).and_then(|m| m.modified()).ok();
    let going = record
        .as_ref()
        .is_some_and(|r| task_record::still_running(r, written));
    (record, going)
}

/// Whether the run of the entry at `entry` is still going
/// ([`record_and_going`]).
fn still_going(entry: &Path) -> bool {
    record_and_going(entry).1
}

/// Remove everything in `dir` but its file `keep`; what is already gone (a
/// prune or a `gc` at once got there first) is no error.
fn clear_but(dir: &Path, keep: &str) -> io::Result<()> {
    let read = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        read => read?,
    };
    for e in read.filter_map(|e| e.ok()) {
        if e.file_name() == keep {
            continue;
        }
        let path = e.path();
        let removed = if e.file_type().is_ok_and(|t| t.is_dir()) {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        match removed {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    Ok(())
}

/// Whether the entries' names (`entries`, the most recently started first)
/// put the history past a cap on records: a folder with more than
/// [`Retention::records`] entries, more than [`Retention::records_total`] in
/// all (entries with a build's files counted too, so it is never under when
/// the records are over), or a record among those started over
/// [`Retention::record_age`] ago, walked from the oldest while they are (a
/// name whose start does not read counted as that), each looked at for a
/// build's files ([`holds_build`]): an old build's entry, which the age does
/// not remove, does not keep it over. Within the caps, nothing is looked at
/// but names and those old entries.
fn over_a_cap(entries: &[PathBuf], retention: Retention) -> bool {
    if entries.len() > retention.records_total {
        return true;
    }
    let mut in_folder: HashMap<&Path, usize> = HashMap::new();
    for entry in entries {
        let n = in_folder
            .entry(entry.parent().unwrap_or(entry))
            .or_insert(0);
        *n += 1;
        if *n > retention.records {
            return true;
        }
    }
    let too_old = |entry: &&PathBuf| {
        entry
            .file_name()
            .and_then(|n| started(n.to_str()?))
            .is_none_or(|t| idle_for(t, retention.record_age))
    };
    entries
        .iter()
        .rev()
        .take_while(too_old)
        .any(|e| !holds_build(e))
}

/// How recently an entry must have started for a prune to look in it for
/// a record's temp file a forced exit left ([`sweep_temps`]): as long as a
/// run is taken to be still running ([`task_record::RUNNING_IDLE`]).
const TEMP_SWEEP_AGE: Duration = task_record::RUNNING_IDLE;

/// Remove the records of runs with no build's files, their output with them,
/// the most recently started counted first: those past
/// [`Retention::records`] of them in their workspace's folder, or started
/// over [`Retention::record_age`] ago, and, of the rest, those past
/// [`Retention::records_total`] across every folder. `current`, this run's
/// own, is neither removed nor counted. A record kept anyway, one written to
/// within [`Retention::guard`] or one still running ([`still_going`]),
/// counts toward the total as one kept. They do not count toward
/// [`Retention::keep`], which is for builds. Nothing is looked at but the
/// entries' names unless they are past a cap ([`over_a_cap`]), and their
/// temp files a forced exit left in the last week's ([`sweep_temps`]).
fn prune_records(root: &Path, retention: Retention, current: &Path) {
    let entries: Vec<PathBuf> = all_entries(root)
        .into_iter()
        .filter(|p| p != current)
        .collect();
    // A record a forced exit left half written beside it goes, kept or
    // not: in the recent entries alone (by their names), the only ones a
    // run could have been cut short in since a prune looked.
    let sweep_since = SystemTime::now().checked_sub(TEMP_SWEEP_AGE);
    for entry in &entries {
        let name = entry.file_name().unwrap_or_default().to_string_lossy();
        let recent = match (started(&name), sweep_since) {
            (Some(started), Some(since)) => started >= since,
            _ => false,
        };
        if recent {
            sweep_temps(entry, "task", task_record::STALE_TEMP);
        }
    }
    if !over_a_cap(&entries, retention) {
        return;
    }
    let records: Vec<PathBuf> = entries.into_iter().filter(|p| !holds_build(p)).collect();
    let oldest = SystemTime::now().checked_sub(retention.record_age);
    let mut in_folder: HashMap<PathBuf, usize> = HashMap::new();
    let mut kept = 0;
    for record in &records {
        let rank = in_folder
            .entry(record.parent().unwrap_or(root).to_path_buf())
            .or_insert(0);
        let ranked = *rank;
        *rank += 1;
        let name = record.file_name().unwrap().to_string_lossy().into_owned();
        let too_old = match (started(&name), oldest) {
            (Some(started), Some(oldest)) => started < oldest,
            _ => false,
        };
        if ranked < retention.records && !too_old && kept < retention.records_total {
            kept += 1;
            continue;
        }
        let (_, newest) = tree_size_and_newest(record);
        // Nor a run still going, however long it has been quiet.
        let spared = newest.is_none_or(|t| !idle_for(t, retention.guard)) || still_going(record);
        if spared || fs::remove_dir_all(record).is_err_and(|e| e.kind() != io::ErrorKind::NotFound)
        {
            kept += 1;
        }
    }
}

/// When the entry named `name` started, from its [`stamp`].
fn started(name: &str) -> Option<SystemTime> {
    let stamp = name.get(..STAMP_LEN)?;
    let at = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%S%3fZ").ok()?;
    Some(SystemTime::from(at.and_utc()))
}

/// Whether `time` is at least `long` ago. A time ahead of the clock is not.
fn idle_for(time: SystemTime, long: Duration) -> bool {
    SystemTime::now()
        .duration_since(time)
        .is_ok_and(|ago| ago >= long)
}

/// `time` in whole seconds since the epoch.
fn secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The [`SIZES_INDEX`] at `path`: `<key> <size> <newest>` lines, each key an
/// [`index_key`]. A missing or unreadable index, or a line that does not
/// parse, is as good as none.
fn read_index(path: &Path) -> HashMap<String, Settled> {
    let Ok(text) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split(' ');
            let key = fields.next()?;
            let size = fields.next()?.parse().ok()?;
            let newest = fields.next()?.parse().ok()?;
            let (folder, name) = key.split_once('/')?;
            (is_folder_name(folder.as_ref())
                && is_invocation_name(name.as_ref())
                && fields.next().is_none())
            .then(|| (key.to_owned(), Settled { size, newest }))
        })
        .collect()
}

/// Replace the index at `path` whole, through a temp file renamed over it,
/// so a reader never sees half of one. Best effort, as the index is a cache.
fn write_index(path: &Path, settled: &HashMap<String, Settled>) {
    let mut names: Vec<&String> = settled.keys().collect();
    names.sort();
    let text: String = names
        .into_iter()
        .map(|name| {
            let s = settled[name];
            format!("{name} {} {}\n", s.size, s.newest)
        })
        .collect();
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    if fs::write(&temp, text).is_ok() && fs::rename(&temp, path).is_err() {
        let _ = fs::remove_file(&temp);
    }
}

/// The length of [`stamp`]'s `YYYYMMDDTHHMMSSmmmZ`.
const STAMP_LEN: usize = 19;

/// `time` in UTC as `YYYYMMDDTHHMMSSmmmZ`: sortable as text, readable, and a
/// valid file name everywhere.
fn stamp(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time)
        .format("%Y%m%dT%H%M%S%3fZ")
        .to_string()
}

/// The task ID a history entry's folder is named for (`<stamp>-<id>`), as
/// `aspect history info` takes it; None for a folder that is not one.
pub fn entry_task_id(dir: &Path) -> Option<String> {
    let name = dir.file_name()?;
    is_invocation_name(name).then(|| name.to_str().unwrap_or("")[STAMP_LEN + 1..].to_string())
}

/// An invocation directory's name: a [`stamp`], `-`, and a task ID, which is a
/// UUID. Nothing else in a workspace's folder is the history's to prune.
fn is_invocation_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let b = name.as_bytes();
    b.len() > STAMP_LEN
        && b[..STAMP_LEN].iter().enumerate().all(|(i, c)| match i {
            8 => *c == b'T',
            18 => *c == b'Z',
            _ => c.is_ascii_digit(),
        })
        && b[STAMP_LEN] == b'-'
        && uuid::Uuid::parse_str(&name[STAMP_LEN + 1..]).is_ok()
}

/// The bytes under `dir` and the latest modification time in it, of a file or
/// a directory, `dir` included: a folder a build has just made counts before
/// its first file, as does an entry another task is still creating.
fn tree_size_and_newest(dir: &Path) -> (u64, Option<SystemTime>) {
    let mut size = 0;
    let mut newest: Option<SystemTime> = fs::metadata(dir).and_then(|m| m.modified()).ok();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.filter_map(|e| e.ok()) {
            let Ok(meta) = entry.metadata() else { continue };
            if let Ok(modified) = meta.modified() {
                newest = Some(newest.map_or(modified, |n| n.max(modified)));
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                size += meta.len();
            }
        }
    }
    (size, newest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A forced end that comes after the task's own end leaves the record
    /// as the task ended it; one that comes first ends it as stopped.
    #[test]
    fn a_forced_end_leaves_an_ended_record_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let file = RecordFile::begin(dir.path(), TaskRecord::default(), None).unwrap();
        file.end(
            Duration::from_millis(5),
            Some(0),
            String::new(),
            String::new(),
            false,
        );
        write_forced_end(&file, 130);
        let ended = file.snapshot();
        assert_eq!((ended.exit_code, ended.cancelled), (Some(0), false));

        let other = tempfile::tempdir().unwrap();
        let file = RecordFile::begin(other.path(), TaskRecord::default(), None).unwrap();
        write_forced_end(&file, 130);
        let forced = file.snapshot();
        assert_eq!(
            (forced.status.as_str(), forced.exit_code, forced.cancelled),
            ("ended", Some(130), true)
        );
    }

    /// The `n`th test task ID.
    fn id(n: u32) -> String {
        format!("00000000-0000-0000-0000-{n:012}")
    }

    /// The entry name of task `n`, started `n` seconds after the epoch: a
    /// larger `n` started later.
    fn name(n: u32) -> String {
        format!(
            "{}-{}",
            stamp(UNIX_EPOCH + Duration::from_secs(n as u64)),
            id(n)
        )
    }

    /// An invocation entry for task `n`, holding one file of `size` bytes, all
    /// of it last written `age` ago.
    fn entry(root: &Path, n: u32, size: u64, age: Duration) -> PathBuf {
        let dir = folder(root).join(name(n));
        let log = bazel_dir(&dir, 1).join(bazel::execlog::FILE_NAME);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let file = fs::File::create(&log).unwrap();
        file.set_len(size).unwrap();
        let when = SystemTime::now() - age;
        file.set_modified(when).unwrap();
        for d in [log.parent().unwrap(), &dir.join(BAZEL_DIR), &dir] {
            fs::File::open(d).unwrap().set_modified(when).unwrap();
        }
        dir
    }

    const OLD: Duration = Duration::from_secs(2 * 60 * 60);

    /// The workspace the tests' runs are filed under, which is not there.
    const WS: &str = "/no-such-workspace-for-history-tests";

    /// The tests' workspace's folder in the history at `root`.
    fn folder(root: &Path) -> PathBuf {
        root.join(folder_name(&resolved_root(Path::new(WS))))
    }

    /// Task `n`'s entry's key in the sizes index.
    fn key(n: u32) -> String {
        format!("{}/{}", folder_name(&resolved_root(Path::new(WS))), name(n))
    }

    /// A record's temp file a forced exit left beside another entry of the
    /// last week, older than a writer's moment, goes with a prune; a fresh
    /// one stays, as does one in an entry older than a week (which no run
    /// could have just cut short).
    #[test]
    fn a_prune_removes_a_records_stale_temp_beside_another_entry() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("0".repeat(32));
        let entry = |ago: Duration| {
            folder.join(format!(
                "{}-{}",
                stamp(SystemTime::now() - ago),
                uuid::Uuid::new_v4()
            ))
        };
        let (recent, old, current) = (
            entry(Duration::from_secs(60 * 60)),
            entry(Duration::from_secs(8 * 24 * 60 * 60)),
            entry(Duration::ZERO),
        );
        for d in [&recent, &old, &current] {
            fs::create_dir_all(d).unwrap();
        }
        let stale = |dir: &Path, name: &str| {
            let path = dir.join(name);
            fs::write(&path, b"{").unwrap();
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(120))
                .unwrap();
            path
        };
        let cut = stale(&recent, "task.0000.tmp");
        let left = stale(&old, "task.1111.tmp");
        let fresh = recent.join("task.2222.tmp");
        fs::write(&fresh, b"{").unwrap();
        prune_records(root.path(), Retention::default(), &current);
        assert!(
            !cut.exists(),
            "the stale one beside a recent entry's record"
        );
        assert!(fresh.exists(), "a writer's, maybe");
        assert!(left.exists(), "an entry past the week is not looked at");
    }

    fn history(root: &Path, budget: u64, keep: usize) -> History {
        History::at(
            root.to_path_buf(),
            Retention {
                budget,
                keep,
                builds_kept: 10,
                guard: Duration::from_secs(60 * 60),
                every: Duration::ZERO,
                settle: Duration::from_secs(60 * 60),
                records: 5000,
                records_total: RECORDS_CEILING,
                record_age: Duration::from_secs(90 * 24 * 60 * 60),
            },
        )
        .in_workspace(Path::new(WS), true)
    }

    /// Give the entry at `dir` a record with a secret on its command line,
    /// last written `age` ago.
    fn with_record(dir: &Path, age: Duration) {
        let record = TaskRecord {
            schema: task_record::SCHEMA,
            status: "ended".into(),
            argv: vec!["aspect".into(), "deploy".into(), "--token=s3cret".into()],
            secret_flags: vec!["--token".into()],
            ..Default::default()
        };
        let path = dir.join(task_record::FILE_NAME);
        fs::create_dir_all(dir).unwrap();
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let when = SystemTime::now() - age;
        fs::File::open(&path).unwrap().set_modified(when).unwrap();
        fs::File::open(dir).unwrap().set_modified(when).unwrap();
    }

    /// The next Bazel invocation's folder, once the prune and the removal of
    /// older builds' folders it started are done.
    fn next(h: &History) -> PathBuf {
        let dir = h.next_bazel_dir().unwrap();
        h.wait_for_prune();
        h.wait_for_trim();
        dir
    }

    /// The next Bazel invocation of the task `h` runs, on the Bazel server
    /// whose pid is `server`, in its record, with a file of 1000 bytes in its
    /// folder and a failure with a kept log, its stream having named Bazel's
    /// invocation ([`reached_bazel`]): its place in the record, its client
    /// not yet exited.
    fn build_on(h: &History, server: u32) -> (PathBuf, Arc<BazelSlot>) {
        let dir = next(h);
        fs::write(dir.join(bazel::execlog::FILE_NAME), vec![0u8; 1000]).unwrap();
        let slot = h
            .bazel_started("build", &[], &[], Some(&dir), Some(server))
            .unwrap();
        let log = format!(
            "{}/actions/a.stderr",
            dir.strip_prefix(h.entry().unwrap()).unwrap().display()
        );
        let file = h.task_record.lock().unwrap().clone().unwrap();
        file.update(|r| {
            r.bazel.last_mut().unwrap().summary = Some(bazel::bes::sink::summary::Summary {
                invocation_id: "a-bazel-invocation".into(),
                failures: vec![bazel::bes::sink::summary::Failure {
                    kind: "action".into(),
                    label: "//a:b".into(),
                    detail: "Genrule".into(),
                    attempt: None,
                    logs: vec![log],
                    flaky: false,
                    blocked_by: vec![],
                }],
                ..Default::default()
            });
        });
        (dir, slot)
    }

    /// [`build_on`] a server alive throughout: this process.
    fn build(h: &History) -> (PathBuf, Arc<BazelSlot>) {
        build_on(h, std::process::id())
    }

    /// End the client of the build `slot` with `code`, in a millisecond
    /// before any build started after: one started in the same millisecond
    /// is no proof ([`trim_builds`]).
    fn exit(slot: &BazelSlot, code: i32) {
        slot.exited(Some(code), String::new());
        std::thread::sleep(Duration::from_millis(2));
    }

    /// [`build`], its client exited.
    fn ended_build(h: &History) -> PathBuf {
        let (dir, slot) = build(h);
        exit(&slot, 0);
        dir
    }

    /// The next Bazel invocation of the task `h`, in its record, failed
    /// before Bazel's command start ([`BazelSlot::failed`]), in a
    /// millisecond before any build started after, as [`exit`].
    fn failed_build(h: &History) {
        let dir = next(h);
        let slot = h
            .bazel_started("build", &[], &[], Some(&dir), Some(std::process::id()))
            .unwrap();
        slot.failed("could not bind a stream");
        std::thread::sleep(Duration::from_millis(2));
    }

    /// A process that has exited, not yet waited for: a zombie, its pid
    /// still taken.
    #[cfg(unix)]
    fn zombie() -> std::process::Child {
        let child = std::process::Command::new("true").spawn().unwrap();
        let start = Instant::now();
        while bazel::process::is_pid_alive(child.id()) {
            assert!(start.elapsed() < Duration::from_secs(10), "`true` ran on");
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    }

    /// The record of the task `h` runs, as it stands.
    fn own_record(h: &History) -> TaskRecord {
        h.task_record.lock().unwrap().clone().unwrap().snapshot()
    }

    /// The numbers of the builds the task's record lists, in order, and of
    /// the build folders on disk, in order.
    fn listed_and_on_disk(h: &History) -> (Vec<u32>, Vec<u32>) {
        let entry = h.entry().unwrap();
        let listed = own_record(h).bazel.iter().map(|b| b.number).collect();
        let mut on_disk: Vec<u32> = fs::read_dir(entry.join(BAZEL_DIR))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        on_disk.sort();
        (listed, on_disk)
    }

    /// The task's dropped builds, as its record has them.
    fn dropped(h: &History) -> task_record::DroppedBuilds {
        own_record(h).dropped.unwrap_or_default()
    }

    /// A task keeps its newest `builds_kept` builds: as each later one
    /// starts, the one `builds_kept` below it leaves the record, counted
    /// among those dropped, and its folder goes; the task's end forgets the
    /// folders seen gone.
    #[test]
    fn a_tasks_builds_beyond_its_newest_are_dropped() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 3;
        h.begin_task(&id(1), TaskStart::default());
        for _ in 0..6 {
            ended_build(&h);
        }
        assert_eq!(listed_and_on_disk(&h), (vec![4, 5, 6], vec![4, 5, 6]));
        let d = dropped(&h);
        assert_eq!((d.builds, d.first, d.last, d.failed), (3, 1, 3, 0));
        assert_eq!(d.removing, [3], "seen gone by the next build, or the end");
        let entry = h.entry().unwrap();
        h.end_task(Duration::ZERO, Some(0), String::new(), String::new(), false);
        let ended = task_record::read(&entry.join(task_record::FILE_NAME)).unwrap();
        assert_eq!(
            ended.bazel.iter().map(|b| b.number).collect::<Vec<_>>(),
            [4, 5, 6]
        );
        let d = ended.dropped.unwrap();
        assert_eq!((d.builds, d.removing.len()), (3, 0));
    }

    /// What a dropped build leaves: its number and start counted in, its
    /// exit and summary's counts added up, its patterns kept once; the
    /// numbers go on past 10, never reused.
    #[test]
    fn dropped_builds_are_summed_up_and_numbering_goes_on() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 3;
        h.begin_task(&id(1), TaskStart::default());
        let file = h.task_record.lock().unwrap().clone().unwrap();
        let mut first_started = String::new();
        for n in 1..=13 {
            let (_, slot) = build(&h);
            file.update(|r| {
                let b = r.bazel.last_mut().unwrap();
                b.patterns = vec![format!("//p{}:all", n % 2)];
                let s = b.summary.as_mut().unwrap();
                (s.targets_built, s.tests_failed) = (2, 1);
                s.targets_skipped = 4;
                s.targets_failed_own = Some(3);
                s.targets_blocked = Some(5);
                s.tests_failed_to_build = Some(1);
            });
            if n == 1 {
                first_started = own_record(&h).bazel[0].started.clone();
            }
            exit(&slot, if n % 5 == 0 { 3 } else { 0 });
        }
        next(&h);
        let record = own_record(&h);
        assert_eq!(
            record.bazel.iter().map(|b| b.number).collect::<Vec<_>>(),
            [12, 13],
            "11 dropped once 14's folder was made"
        );
        let d = record.dropped.unwrap();
        assert_eq!((d.builds, d.first, d.last), (11, 1, 11));
        assert_eq!(d.started, first_started);
        assert_eq!(d.failed, 2, "5 and 10 exited 3");
        assert_eq!((d.targets_built, d.tests_failed), (22, 11));
        assert_eq!(
            (
                d.targets_skipped,
                d.targets_failed_own,
                d.targets_blocked,
                d.tests_failed_to_build
            ),
            (44, Some(33), Some(55), Some(11)),
            "what a run's failure count takes of them, summed"
        );
        assert_eq!(d.patterns, ["//p1:all", "//p0:all"]);
        let (_, slot) = build(&h);
        exit(&slot, 0);
        let last = own_record(&h).bazel.last().unwrap().clone();
        assert_eq!(
            (last.number, last.folder.as_deref()),
            (14, Some("bazel/15")),
            "folder 14 recorded no build"
        );
    }

    /// A task's record stays bounded however long it runs: 25 builds, 10
    /// kept, leave the 10 newest, the oldest of them dropped once a later
    /// one proves its upload over.
    #[test]
    fn a_long_tasks_record_stays_bounded() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(1), TaskStart::default());
        for _ in 0..25 {
            ended_build(&h);
            assert!(
                own_record(&h).bazel.len() <= 11,
                "{:?}",
                listed_and_on_disk(&h)
            );
        }
        let (listed, on_disk) = listed_and_on_disk(&h);
        assert_eq!(listed, (16..=25).collect::<Vec<_>>());
        assert_eq!(on_disk, listed);
        assert_eq!(dropped(&h).builds, 15);
    }

    /// A build with no folder (it kept no file) leaves the record once
    /// `builds_kept` later builds are recorded and it has ended; it needs no
    /// proof, having no files to upload.
    #[test]
    fn a_build_without_a_folder_is_dropped_once_ended_and_old() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 2;
        h.begin_task(&id(1), TaskStart::default());
        let bare = h
            .bazel_started("query", &[], &[], None, Some(std::process::id()))
            .unwrap();
        ended_build(&h);
        ended_build(&h);
        next(&h);
        assert_eq!(
            listed_and_on_disk(&h).0,
            [1, 3],
            "1 not ended; 2 proved by 3"
        );
        exit(&bare, 0);
        next(&h);
        assert_eq!(
            listed_and_on_disk(&h).0,
            [3],
            "1 ended, 2 recorded after it"
        );
        assert_eq!(
            dropped(&h).removing,
            Vec::<u32>::new(),
            "no folder to remove"
        );
    }

    /// A build whose record was dropped (here, by hand, before its client
    /// exited) is left alone by its slot's later writes: nothing comes back,
    /// and no other build takes them.
    #[test]
    fn a_dropped_builds_slot_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(1), TaskStart::default());
        let (_, first) = build(&h);
        let (_, second) = build(&h);
        let file = h.task_record.lock().unwrap().clone().unwrap();
        file.update(|r| {
            r.drop_build(1, Some(1));
        });
        first.exited(Some(7), String::new());
        first.failed("late");
        second.exited(Some(0), String::new());
        let record = own_record(&h);
        assert_eq!(record.bazel.len(), 1);
        assert_eq!(
            (record.bazel[0].number, record.bazel[0].exit_code),
            (2, Some(0))
        );
        assert!(record.bazel[0].error.is_empty());
    }

    /// A build's summary that comes after the build was dropped (its stream
    /// joined late, or only at the task's end) is added to the dropped
    /// builds' counts, once; a build ended by a signal counts as failed.
    #[test]
    fn a_summary_after_its_build_was_dropped_is_counted_in() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(1), TaskStart::default());
        let dir = next(&h);
        let slot = h
            .bazel_started("build", &[], &[], Some(&dir), Some(std::process::id()))
            .unwrap();
        slot.summarize_from(std::thread::spawn(|| bazel::bes::sink::summary::Summary {
            targets_built: 5,
            tests_failed: 2,
            ..Default::default()
        }));
        let file = h.task_record.lock().unwrap().clone().unwrap();
        file.update(|r| {
            r.bazel[0].ended = Some(task_record::timestamp(SystemTime::now()));
            r.drop_build(1, Some(1));
        });
        slot.summarize(false);
        slot.summarize(false);
        let d = dropped(&h);
        assert_eq!((d.targets_built, d.tests_failed), (5, 2));
        assert_eq!(d.failed, 1, "ended with no exit code: a signal");
        assert!(own_record(&h).bazel.is_empty(), "nothing comes back");
    }

    /// A build whose folder is not one of the task's numbered ones is never
    /// dropped without the proof a folder needs: it is no folderless build.
    #[cfg(unix)]
    #[test]
    fn a_build_with_an_unnumbered_folder_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        let dir = next(&h);
        let odd = h
            .bazel_started(
                "build",
                &[],
                &[],
                Some(&dir),
                Some(std::os::unix::process::parent_id()),
            )
            .unwrap();
        let file = h.task_record.lock().unwrap().clone().unwrap();
        file.update(|r| r.bazel[0].folder = Some("elsewhere".into()));
        exit(&odd, 0);
        for _ in 0..3 {
            ended_build(&h);
        }
        assert_eq!(listed_and_on_disk(&h).0.first(), Some(&1));
    }

    /// A build that failed to get going (no summary will come) lets its
    /// slot go as the next build starts.
    #[test]
    fn a_failed_builds_slot_goes() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(1), TaskStart::default());
        failed_build(&h);
        failed_build(&h);
        let (_, running) = build(&h);
        assert_eq!(h.slots.lock().unwrap().len(), 1, "only the running one");
        exit(&running, 0);
    }

    /// The task keeps the slots of its builds only until they are
    /// summarized, so a long session holds no more of them.
    #[test]
    fn a_tasks_slots_go_once_summarized() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(1), TaskStart::default());
        for _ in 0..5 {
            let (_, slot) = build(&h);
            exit(&slot, 0);
            slot.summarize(false);
        }
        let (_, running) = build(&h);
        assert_eq!(h.slots.lock().unwrap().len(), 1, "only the running one");
        exit(&running, 0);
    }

    /// A build whose client is still going keeps its files while later
    /// builds come and go, as does the last to end on a server still
    /// running, which no build started since has proved uploaded, however
    /// few the task keeps; once one started after it ended has reached
    /// Bazel, it goes. A folder made for a build never recorded is no
    /// build's, and is left.
    #[test]
    fn a_build_still_going_or_last_to_end_keeps_its_files() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        let (_, live) = build(&h);
        ended_build(&h);
        ended_build(&h);
        let just_made = next(&h);
        assert_eq!(
            listed_and_on_disk(&h),
            (vec![1, 3], vec![1, 3, 4]),
            "1 live, 3 the last to end"
        );
        assert!(just_made.exists());
        exit(&live, 0);
        ended_build(&h);
        assert_eq!(
            listed_and_on_disk(&h).0,
            [1, 3, 4],
            "1 and 3: no build started since they ended has reached Bazel"
        );
        ended_build(&h);
        assert_eq!(
            listed_and_on_disk(&h),
            (vec![4, 5], vec![4, 5, 6]),
            "4 ended last"
        );
    }

    /// A later build that failed before Bazel's command start (a stream
    /// that could not be bound) proves no upload over: Bazel never waited.
    #[test]
    fn a_later_build_that_never_reached_bazel_proves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        ended_build(&h);
        failed_build(&h);
        failed_build(&h);
        assert_eq!(listed_and_on_disk(&h), (vec![1, 2, 3], vec![1, 2, 3]));
        ended_build(&h);
        ended_build(&h);
        assert_eq!(
            listed_and_on_disk(&h),
            (vec![4, 5], vec![4, 5]),
            "4 ended last"
        );
        assert_eq!(dropped(&h).failed, 2, "2 and 3 never got going");
    }

    /// A later build on another Bazel server (another output base) proves
    /// nothing of an upload: that server never waited for it. One later on
    /// the same server does.
    #[cfg(unix)]
    #[test]
    fn a_later_build_on_another_server_proves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        // A server alive throughout, not this process.
        let other = std::os::unix::process::parent_id();
        let (_, slot) = build_on(&h, other);
        exit(&slot, 0);
        ended_build(&h);
        ended_build(&h);
        ended_build(&h);
        assert_eq!(
            listed_and_on_disk(&h).0,
            [1, 3, 4],
            "1's server never waited; 3 ended last on its own"
        );
        let (_, slot) = build_on(&h, other);
        exit(&slot, 0);
        ended_build(&h);
        assert_eq!(
            listed_and_on_disk(&h),
            (vec![4, 5, 6], vec![4, 5, 6]),
            "5 started on 1's server once 1 had ended; 4 and 5 ended last on theirs"
        );
    }

    /// A build whose Bazel server has exited, gone or a zombie, has no
    /// upload left, and goes with no later build to prove it.
    #[cfg(unix)]
    #[test]
    fn a_build_whose_server_exited_needs_no_later_proof() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        let mut gone = zombie();
        let gone_pid = gone.id();
        gone.wait().unwrap();
        let (_, slot) = build_on(&h, gone_pid);
        exit(&slot, 0);
        let mut zombie = zombie();
        let (_, slot) = build_on(&h, zombie.id());
        exit(&slot, 0);
        let just_made = next(&h);
        zombie.wait().unwrap();
        assert_eq!(listed_and_on_disk(&h), (vec![], vec![3]));
        assert!(just_made.exists());
    }

    /// A later build that started in the millisecond the earlier one ended
    /// in proves nothing: the two cannot be ordered.
    #[test]
    fn a_later_build_started_as_the_last_ended_proves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        ended_build(&h);
        let (_, slot) = build(&h);
        let file = h.task_record.lock().unwrap().clone().unwrap();
        file.update(|r| r.bazel[1].started = r.bazel[0].ended.clone().unwrap());
        exit(&slot, 0);
        next(&h);
        assert_eq!(listed_and_on_disk(&h), (vec![1, 2], vec![1, 2, 3]));
    }

    /// A record that cannot be written (here, an entry the task cannot
    /// write in) is put back and its folders kept, so the record never
    /// lists a folder as kept that went; a later build, the record writable
    /// again, drops it and removes it.
    #[cfg(unix)]
    #[test]
    fn a_build_whose_drop_cannot_be_written_keeps_its_files() {
        use std::os::unix::fs::PermissionsExt;
        /// Makes `0` writable again when dropped, a panic included, so the
        /// temp dir can be removed.
        struct Writable<'a>(&'a Path);
        impl Drop for Writable<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        ended_build(&h);
        ended_build(&h);
        let entry = h.entry().unwrap();
        fs::set_permissions(&entry, fs::Permissions::from_mode(0o555)).unwrap();
        let writable = Writable(&entry);
        // Whoever can write it anyway (root, CAP_DAC_OVERRIDE) can't test this.
        let probe = entry.join("probe");
        if fs::File::create(&probe).is_ok() {
            let _ = fs::remove_file(&probe);
            eprintln!("skipped: the read-only entry can be written here (root?)");
            return;
        }
        next(&h);
        let kept = listed_and_on_disk(&h);
        let on_disk = task_record::read(&entry.join(task_record::FILE_NAME)).unwrap();
        drop(writable);
        assert_eq!(kept, (vec![1, 2], vec![1, 2, 3]));
        assert_eq!(on_disk.bazel.len(), 2);
        assert!(on_disk.dropped.is_none());
        next(&h);
        assert_eq!(listed_and_on_disk(&h), (vec![2], vec![2, 3, 4]));
        let on_disk = task_record::read(&entry.join(task_record::FILE_NAME)).unwrap();
        assert_eq!(on_disk.dropped.map(|d| d.builds), Some(1));
    }

    /// A build not dropped when it fell out of the newest (its client still
    /// going, `builds_kept` since lowered) goes with a later build that finds
    /// it due, all at once; each is counted once.
    #[test]
    fn a_tasks_older_builds_are_caught_up_with() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 2;
        h.begin_task(&id(1), TaskStart::default());
        let (_, running) = build(&h);
        for _ in 0..3 {
            ended_build(&h);
        }
        assert_eq!(
            listed_and_on_disk(&h),
            (vec![1, 3, 4], vec![1, 3, 4]),
            "1 still going"
        );
        exit(&running, 1);
        h.retention.builds_kept = 1;
        ended_build(&h);
        ended_build(&h);
        assert_eq!(
            listed_and_on_disk(&h),
            (vec![5, 6], vec![5, 6]),
            "5 ended last"
        );
        let d = dropped(&h);
        assert_eq!((d.builds, d.first, d.last, d.failed), (4, 1, 4, 1));
    }

    /// A build is dropped before its folder goes, so a folder the removal
    /// left behind (an error, or an exit, after the drop) goes with a later
    /// build, and is forgotten once seen gone.
    #[test]
    fn a_dropped_builds_folder_left_behind_is_removed_next_time() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        ended_build(&h);
        ended_build(&h);
        ended_build(&h);
        assert_eq!(listed_and_on_disk(&h), (vec![2, 3], vec![2, 3]));
        assert_eq!(dropped(&h).removing, [1]);
        let left = bazel_dir(&h.entry().unwrap(), 1);
        fs::create_dir_all(left.join("actions")).unwrap();
        fs::write(left.join(bazel::execlog::FILE_NAME), b"x").unwrap();
        ended_build(&h);
        assert!(!left.exists());
        assert_eq!(listed_and_on_disk(&h), (vec![3, 4], vec![3, 4]));
        ended_build(&h);
        assert_eq!(dropped(&h).removing, [3], "1 and 2 seen gone");
    }

    /// A rebuild never waits for the last removal: while it is still going,
    /// the next build starts none (a later one catches up).
    #[test]
    fn a_rebuild_does_not_wait_for_the_last_removal() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin_task(&id(1), TaskStart::default());
        ended_build(&h);
        ended_build(&h);
        // A removal held until released, or for 10 seconds at most, so a
        // rebuild that waits for it fails below rather than hangs.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (dropped, is_dropped) = std::sync::mpsc::channel::<()>();
        *h.trimming.lock().unwrap() = Some(Trim {
            handle: std::thread::spawn(move || {
                let _ = held.recv_timeout(Duration::from_secs(10));
                drop(dropped);
            }),
            dropped: is_dropped,
        });
        let start = Instant::now();
        let made = h.next_bazel_dir().unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the rebuild waited {:?} for the last removal",
            start.elapsed()
        );
        assert!(made.exists());
        assert!(
            bazel_dir(&h.entry().unwrap(), 1).exists(),
            "no removal started"
        );
        release.send(()).unwrap();
        h.wait_for_trim();
        h.wait_for_prune();
        next(&h);
        assert!(!bazel_dir(&h.entry().unwrap(), 1).exists(), "caught up");
    }

    /// The task's end waits for a removal's drop, so its record ends with
    /// it, but not for its folders to go: an end, a Ctrl-C among them,
    /// never waits on a deletion.
    #[test]
    fn a_tasks_end_waits_for_the_drop_not_the_removal() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(1), TaskStart::default());
        ended_build(&h);
        let entry = h.entry().unwrap();
        // A removal that drops its build 200ms in, then holds until
        // released, for 60 seconds at most, so an end that waits for it
        // fails below rather than hangs. Whether it was still held as the
        // end returned says whether the end waited, however slow the host.
        let file = h.task_record.lock().unwrap().clone().unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (dropped, is_dropped) = std::sync::mpsc::channel::<()>();
        let removed = Arc::new(AtomicBool::new(false));
        let removing = removed.clone();
        *h.trimming.lock().unwrap() = Some(Trim {
            handle: std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                file.update(|r| {
                    r.drop_build(1, Some(1));
                });
                drop(dropped);
                let _ = held.recv_timeout(Duration::from_secs(60));
                removing.store(true, Ordering::SeqCst);
            }),
            dropped: is_dropped,
        });
        h.end_task(Duration::ZERO, Some(0), String::new(), String::new(), false);
        let ended = task_record::read(&entry.join(task_record::FILE_NAME)).unwrap();
        assert!(
            !removed.load(Ordering::SeqCst),
            "the end waited for the removal"
        );
        let _ = release.send(());
        assert_eq!(ended.status, "ended");
        assert!(ended.bazel.is_empty(), "the end waited for the drop");
        assert_eq!(
            ended.dropped.map(|d| d.removing),
            Some(vec![1]),
            "its folder not yet gone"
        );
    }

    /// A long task prunes the rest of the history again once `every` has
    /// passed since the last prune, not only at its first build; within
    /// `every` it does not.
    #[test]
    fn a_long_task_prunes_again_once_every_has_passed() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1, 0);
        h.retention.every = Duration::from_secs(60 * 60);
        h.begin_task(&id(9), TaskStart::default());
        ended_build(&h);
        let other = entry(root.path(), 2, 1000, OLD);
        with_record(&other, OLD);
        ended_build(&h);
        assert!(holds_build(&other), "pruned within `every`");
        let marker = root.path().join(PRUNED_MARKER);
        fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(SystemTime::now() - 2 * h.retention.every)
            .unwrap();
        ended_build(&h);
        assert!(!holds_build(&other), "pruned by a later build");
        assert!(holds_build(&h.entry().unwrap()), "its own entry untouched");
    }

    /// A task without a record cannot tell which builds ended, and keeps
    /// every build's files.
    #[test]
    fn a_task_without_a_record_keeps_every_build() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 1;
        h.begin(&id(1));
        let dirs: Vec<_> = (0..3).map(|_| next(&h)).collect();
        assert!(dirs.iter().all(|d| d.exists()));
    }

    /// An entry whose size settled in the index and that then shrank (a
    /// build's folder removed as the next build's is made) is measured
    /// again, not counted at its old size: the removal and the new folder
    /// make its `bazel` folder newer than the index says. The new build's
    /// files are aged here, as though written long ago, so only the `bazel`
    /// folder says so. Once idle again, it settles at its new size.
    #[test]
    fn an_entry_that_shrank_is_measured_again() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1 << 30, 10);
        h.retention.builds_kept = 2;
        h.begin_task(&id(1), TaskStart::default());
        // The task's output files are the process's: whatever another test
        // prints would grow them between two measurements.
        crate::out::begin_early();
        ended_build(&h);
        ended_build(&h);
        let entry = h.entry().unwrap();
        let bazel = entry.join(BAZEL_DIR);
        // Everything in the entry made old, but for `spared`.
        let age = |spared: Option<&Path>| {
            let mut stack = vec![entry.clone()];
            while let Some(dir) = stack.pop() {
                for e in fs::read_dir(&dir).unwrap().map(|e| e.unwrap()) {
                    if e.file_type().unwrap().is_dir() {
                        stack.push(e.path());
                    }
                    if Some(e.path().as_path()) != spared {
                        set_mtime(&e.path(), SystemTime::now() - OLD);
                    }
                }
            }
            set_mtime(&entry, SystemTime::now() - OLD);
        };
        age(None);
        let key = index_key(&entry).unwrap();
        let settled = |root: &Path| -> Option<u64> {
            let index = fs::read_to_string(root.join(SIZES_INDEX)).unwrap_or_default();
            index.lines().find_map(|l| {
                let mut fields = l.split(' ');
                (fields.next() == Some(key.as_str()))
                    .then(|| fields.next().unwrap().parse().unwrap())
            })
        };
        let prune_from_another_task = |n: u32| {
            let other = History::at(root.path().to_path_buf(), h.retention)
                .in_workspace(Path::new(WS), true);
            other.begin(&id(n));
            next(&other);
        };
        prune_from_another_task(98);
        let before = settled(root.path()).expect("settled");
        assert_eq!(before, tree_size_and_newest(&entry).0);
        let (_, slot) = build(&h);
        assert!(!bazel_dir(&entry, 1).exists(), "removed as 3's was made");
        exit(&slot, 0);
        fs::remove_file(bazel_dir(&entry, 3).join(bazel::execlog::FILE_NAME)).unwrap();
        age(Some(&bazel));
        prune_from_another_task(97);
        assert_eq!(
            settled(root.path()),
            None,
            "its bazel folder written since: measured, and not settled"
        );
        age(None);
        prune_from_another_task(96);
        let after = settled(root.path()).expect("settled again");
        assert_eq!(after, tree_size_and_newest(&entry).0);
        assert!(after < before, "{after} < {before}");
    }

    /// A prune over budget removes an entry's files but keeps its record,
    /// its command line redacted.
    #[test]
    fn an_evicted_entry_keeps_its_record_redacted() {
        let root = tempfile::tempdir().unwrap();
        let old = entry(root.path(), 1, 1000, OLD);
        with_record(&old, OLD);
        let h = history(root.path(), 1, 0);
        h.begin(&id(99));
        next(&h);
        assert!(!old.join(BAZEL_DIR).exists(), "its files are gone");
        let record = task_record::read(&old.join(task_record::FILE_NAME)).unwrap();
        assert!(record.evicted.is_some() && record.argv_redacted);
        assert_eq!(record.argv[2], "--token=<REDACTED>");
        let names: Vec<_> = fs::read_dir(&old)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(task_record::FILE_NAME)]);
    }

    /// A run whose record says it is running, in a live process, keeps its
    /// files: that process would write its record over the eviction's.
    #[cfg(unix)]
    #[test]
    fn a_live_run_is_not_evicted() {
        let root = tempfile::tempdir().unwrap();
        let live = entry(root.path(), 1, 1000, OLD);
        let record = TaskRecord {
            schema: task_record::SCHEMA,
            status: "running".into(),
            // The parent stands in for another live process.
            pid: std::os::unix::process::parent_id(),
            ..Default::default()
        };
        fs::write(
            live.join(task_record::FILE_NAME),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        for p in [live.join(task_record::FILE_NAME), live.clone()] {
            fs::File::open(&p)
                .unwrap()
                .set_modified(SystemTime::now() - OLD)
                .unwrap();
        }
        let h = history(root.path(), 1, 0);
        h.begin(&id(99));
        next(&h);
        assert!(live.join(BAZEL_DIR).exists());
    }

    /// The records cap spares a run still going, however quiet.
    #[cfg(unix)]
    #[test]
    fn the_records_cap_spares_a_live_run() {
        let root = tempfile::tempdir().unwrap();
        let live = folder(root.path()).join(name(1));
        with_record(&live, OLD);
        let record = TaskRecord {
            schema: task_record::SCHEMA,
            status: "running".into(),
            pid: std::os::unix::process::parent_id(),
            ..Default::default()
        };
        let path = live.join(task_record::FILE_NAME);
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        for p in [&path, &live] {
            fs::File::open(p)
                .unwrap()
                .set_modified(SystemTime::now() - OLD)
                .unwrap();
        }
        let mut h = history(root.path(), 1 << 30, 0);
        h.retention.records = 0;
        h.begin(&id(99));
        next(&h);
        assert!(live.exists());
    }

    /// The census counts each entry, and those with no record (folders that
    /// never got a `task.json`) apart from those whose record does not read.
    #[test]
    fn the_census_counts_entries() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(2), TaskStart::default());
        assert!(h.record(&id(2)).is_some());
        fs::create_dir_all(folder(root.path()).join(name(3))).unwrap();
        fs::create_dir_all(folder(root.path()).join(name(4))).unwrap();
        fs::write(
            folder(root.path())
                .join(name(4))
                .join(task_record::FILE_NAME),
            "not json",
        )
        .unwrap();
        let scan = h.scan(&Scope::All);
        assert_eq!(
            (
                scan.entries,
                scan.records.len(),
                scan.without_record,
                scan.unreadable
            ),
            (3, 1, 1, 1)
        );
        assert_eq!(
            h.records(10, &Scope::All, |_, _| true).len(),
            1,
            "answered from the scan"
        );
    }

    /// A record rewritten in place since the scan (a run that ended) reads
    /// as it is now, though no entry was added or removed.
    #[test]
    fn a_record_rewritten_since_the_scan_reads_as_it_is_now() {
        let root = tempfile::tempdir().unwrap();
        let dir = folder(root.path()).join(name(1));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(task_record::FILE_NAME);
        let mut record = TaskRecord {
            schema: task_record::SCHEMA,
            status: "running".into(),
            ..Default::default()
        };
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        let h = history(root.path(), 1 << 30, 10);
        assert_eq!(h.scan(&Scope::All).records[0].1.status, "running");
        let stamp = fs::metadata(folder(root.path()))
            .unwrap()
            .modified()
            .unwrap();
        record.status = "ended".into();
        record.exit_code = Some(0);
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        fs::File::open(folder(root.path()))
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert_eq!(h.scan(&Scope::All).records[0].1.status, "ended");
        assert_eq!(h.records(1, &Scope::All, |_, _| true)[0].1.status, "ended");
    }

    /// A folder counted without a record when it was scanned (a run that
    /// was starting) is listed once its record is written, and a record a
    /// newer CLI wrote is counted apart from one that does not read.
    #[test]
    fn a_record_written_after_the_scan_is_listed() {
        let root = tempfile::tempdir().unwrap();
        let dir = folder(root.path()).join(name(1));
        fs::create_dir_all(&dir).unwrap();
        let newer = folder(root.path()).join(name(2));
        fs::create_dir_all(&newer).unwrap();
        fs::write(
            newer.join(task_record::FILE_NAME),
            format!(r#"{{"schema": {}, "status": 7}}"#, task_record::SCHEMA + 1),
        )
        .unwrap();
        let h = history(root.path(), 1 << 30, 10);
        let scan = h.scan(&Scope::All);
        assert_eq!(
            (
                scan.records.len(),
                scan.without_record,
                scan.newer,
                scan.unreadable
            ),
            (0, 1, 1, 0)
        );
        let stamp = fs::metadata(folder(root.path()))
            .unwrap()
            .modified()
            .unwrap();
        let record = TaskRecord {
            schema: task_record::SCHEMA,
            status: "running".into(),
            ..Default::default()
        };
        fs::write(
            dir.join(task_record::FILE_NAME),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        fs::File::open(folder(root.path()))
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let scan = h.scan(&Scope::All);
        assert_eq!((scan.records.len(), scan.without_record), (1, 0));
    }

    /// A record a newer CLI wrote is found by its ID as that, with the
    /// version that wrote it, though `record` cannot read it.
    #[test]
    fn a_newer_record_is_found_as_that() {
        let root = tempfile::tempdir().unwrap();
        let dir = folder(root.path()).join(name(5));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(task_record::FILE_NAME),
            format!(
                r#"{{"schema": {}, "cli_version": "2099.1.0", "status": 7}}"#,
                task_record::SCHEMA + 1
            ),
        )
        .unwrap();
        let h = history(root.path(), 1 << 30, 10);
        assert!(h.record(&id(5)).is_none());
        assert_eq!(h.find(&id(5)), Found::One(dir.clone()));
        assert!(matches!(read_entry(&dir), Kept::Newer(v) if v == "2099.1.0"));
        assert_eq!(h.find(&id(6)), Found::None);
    }

    /// A record that does not read, or none yet, is found by its ID as that;
    /// one that reads is not.
    #[test]
    fn an_unreadable_record_is_found_as_that() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(2), TaskStart::default());
        let dir = folder(root.path()).join(name(4));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(task_record::FILE_NAME), "not json").unwrap();
        let starting = folder(root.path()).join(name(5));
        fs::create_dir_all(&starting).unwrap();
        assert!(h.record(&id(4)).is_none());
        assert_eq!(h.find(&id(4)), Found::One(dir.clone()));
        assert!(matches!(read_entry(&dir), Kept::Unreadable));
        assert!(matches!(read_entry(&starting), Kept::Unreadable));
        let Found::One(kept) = h.find(&id(2)) else {
            panic!("run 2 not found");
        };
        assert!(matches!(read_entry(&kept), Kept::Record(_)));
    }

    /// The start of several runs' IDs names them all, newest first, not one.
    #[test]
    fn the_start_of_several_ids_is_ambiguous() {
        let root = tempfile::tempdir().unwrap();
        let other = workspace_folder(root.path(), "/other-ws", OLD);
        with_record(&folder(root.path()).join(name(11)), OLD);
        with_record(&other.join(name(12)), OLD);
        let h = history(root.path(), 1 << 30, 10);
        assert_eq!(
            h.find("00000000-0000-0000-0000-00000000001"),
            Found::Several(vec![
                other.join(name(12)),
                folder(root.path()).join(name(11))
            ])
        );
        assert_eq!(
            h.find("00000000-0000-0000-0000-000000000012"),
            Found::One(other.join(name(12)))
        );
    }

    /// Scanned down to an entry, only the entries from the newest to it are
    /// counted, the newer CLI's among them.
    #[test]
    fn a_scan_since_an_entry_counts_down_to_it() {
        let root = tempfile::tempdir().unwrap();
        for n in [1, 3] {
            let dir = folder(root.path()).join(name(n));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join(task_record::FILE_NAME),
                format!(r#"{{"schema": {}}}"#, task_record::SCHEMA + 1),
            )
            .unwrap();
        }
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(2), TaskStart::default());
        let scan = h.scan_since(&Scope::All, &folder(root.path()).join(name(2)));
        assert_eq!((scan.entries, scan.newer, scan.records.len()), (2, 1, 1));
        assert_eq!(h.scan(&Scope::All).newer, 2);
    }

    /// A run that keeps no history makes nothing in it, a build's included.
    #[test]
    fn a_run_that_keeps_none_makes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.keep_none();
        assert!(h.next_bazel_dir().is_err());
        assert_eq!(h.entry(), None);
        assert_eq!(fs::read_dir(root.path()).map(|d| d.count()).unwrap_or(0), 0);
    }

    /// A record begun so slowly that a forced exit stopped waiting for it
    /// ([`FORCED_WRITE_WAIT`]) is ended by `begin_task` as it is published,
    /// as the forced exit would have: never left `running`. Run in a process
    /// of its own (this test binary again), as the forced exit's state is
    /// the process's.
    #[test]
    fn a_record_begun_past_a_forced_exits_wait_is_ended_as_stopped() {
        const CHILD: &str = "ASPECT_HISTORY_FORCED_EXIT_TEST";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "engine::history::tests::a_record_begun_past_a_forced_exits_wait_is_ended_as_stopped",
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
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        BEGIN_STALL_MS.store(FORCED_WRITE_WAIT.as_millis() as u64 + 300, Ordering::SeqCst);
        let forced = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            end_forced(130);
        });
        h.begin_task(&id(1), TaskStart::default());
        forced.join().unwrap();
        let record = h.record(&id(1)).unwrap().1;
        assert_eq!(
            (record.status.as_str(), record.exit_code, record.cancelled),
            ("ended", Some(130), true),
            "{record:?}"
        );
    }

    /// A forced exit that comes while the task ends its record for an exec
    /// (stalled between claiming the record and ending it) waits for that
    /// end and gives the record its code, the exec told the run is ending
    /// instead; one that came first ends the record itself, the exec told
    /// so too. Run in a process of its own (this test binary again), as
    /// the forced exit's state is the process's.
    #[test]
    fn a_forced_exit_during_an_execs_record_end_gives_it_its_code() {
        const CHILD: &str = "ASPECT_HISTORY_EXEC_FORCED_EXIT_TEST";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "engine::history::tests::a_forced_exit_during_an_execs_record_end_gives_it_its_code",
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
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(1), TaskStart::default());
        EXEC_END_STALL_MS.store(200, Ordering::SeqCst);
        let forced = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            end_forced(130);
        });
        let exec_ends_run = h.end_for_exec("replaced by sh (exec)");
        forced.join().unwrap();
        EXEC_END_STALL_MS.store(0, Ordering::SeqCst);
        assert!(!exec_ends_run, "the forced exit ends the run");
        let record = h.record(&id(1)).unwrap().1;
        assert_eq!(
            (record.status.as_str(), record.exit_code, record.cancelled),
            ("ended", Some(130), true),
            "{record:?}"
        );
        // A forced exit under way already: the record is its to end.
        h.begin_task(&id(2), TaskStart::default());
        assert!(!h.end_for_exec("replaced by sh (exec)"));
    }

    /// A run that never began its task is kept in one record, already
    /// ended: cancelled, its exit code, the start-up stage a stop came in,
    /// started when it says and lasting as long, and nothing beside it.
    #[test]
    fn an_unstarted_run_is_kept_ended() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        let started = SystemTime::now() - Duration::from_secs(2);
        h.keep_unstarted_run(
            &id(1),
            TaskStart::default(),
            started,
            Duration::from_millis(1500),
            143,
            Some("configs"),
        );
        let (entry, record) = h.record(&id(1)).unwrap();
        assert_eq!(
            (
                record.status.as_str(),
                record.exit_code,
                record.cancelled,
                record.stopped_in.as_deref(),
                record.duration_ms,
            ),
            ("ended", Some(143), true, Some("configs"), Some(1500)),
            "{record:?}"
        );
        assert_eq!(record.started, task_record::timestamp(started));
        let files: Vec<String> = fs::read_dir(&entry)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, [task_record::FILE_NAME], "{files:?}");
    }

    /// A forced exit that comes while an unstarted run's record is being
    /// written waits for it, which is then whole; one that came first
    /// leaves the next unwritten. Run in a process of its own (this test
    /// binary again), as the forced exit's state is the process's.
    #[test]
    fn a_forced_exit_waits_for_an_unstarted_runs_record_or_prevents_it() {
        const CHILD: &str = "ASPECT_HISTORY_UNSTARTED_FORCED_EXIT_TEST";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "engine::history::tests::a_forced_exit_waits_for_an_unstarted_runs_record_or_prevents_it",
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
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        let keep = |n| {
            h.keep_unstarted_run(
                &id(n),
                TaskStart::default(),
                SystemTime::now(),
                Duration::from_millis(5),
                130,
                Some("load"),
            )
        };
        // Within the forced exit's wait: written whole before it returns.
        BEGIN_STALL_MS.store(FORCED_WRITE_WAIT.as_millis() as u64 / 2, Ordering::SeqCst);
        let seen_by_forced_exit = std::thread::scope(|scope| {
            let forced = scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                end_forced(130);
                h.record(&id(1)).is_some()
            });
            keep(1);
            forced.join().unwrap()
        });
        assert!(seen_by_forced_exit, "the forced exit did not wait for it");
        let record = h.record(&id(1)).expect("the record, whole").1;
        assert_eq!(
            (record.status.as_str(), record.stopped_in.as_deref()),
            ("ended", Some("load")),
            "{record:?}"
        );
        // After it: nothing.
        BEGIN_STALL_MS.store(0, Ordering::SeqCst);
        keep(2);
        assert!(h.record(&id(2)).is_none());
    }

    /// A run's entry is the folder its record is in, from its start to its
    /// end.
    #[test]
    fn a_runs_entry_is_its_records_folder_while_it_runs() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        assert_eq!(h.entry(), None, "before the run begins");
        h.begin_task(&id(1), TaskStart::default());
        let entry = h.entry().expect("an entry once begun");
        assert_eq!(entry, h.record(&id(1)).unwrap().0);
        h.end_task(
            Duration::from_millis(5),
            Some(0),
            String::new(),
            String::new(),
            false,
        );
        assert_eq!(h.entry(), None, "after the run ends");
    }

    /// A run that handed over has no exit code until the program it waited
    /// on ends; then its record takes the program's code and whether the
    /// run was stopped, once. One whose exec failed takes none.
    #[test]
    fn a_handed_over_runs_record_takes_its_programs_end() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin_task(&id(1), TaskStart::default());
        h.end_for_exec("replaced by sh (exec)");
        let read = || h.record(&id(1)).unwrap().1;
        let before = read();
        assert!(
            before.handed_over && before.exit_code.is_none(),
            "{before:?}"
        );
        hand_over_ended(130, true);
        let after = read();
        assert_eq!((after.exit_code, after.cancelled), (Some(130), true));
        assert!(after.handed_over && after.ended.is_some() && after.duration_ms.is_some());
        hand_over_ended(0, false);
        assert_eq!(read().exit_code, Some(130), "once");

        h.begin_task(&id(2), TaskStart::default());
        h.end_for_exec("replaced by nothing (exec)");
        h.exec_failed();
        hand_over_ended(7, false);
        let failed = h.record(&id(2)).unwrap().1;
        assert_eq!(
            (failed.status.as_str(), failed.exit_code),
            ("running", None)
        );
    }

    /// A workspace's folder is named by the MD5 of its root's path, in hex.
    #[test]
    fn a_workspaces_folder_is_the_md5_of_its_root() {
        assert_eq!(
            folder_name(Path::new("/ws/a")),
            "8189cf7cba27f454c013dac8895827b4"
        );
        assert!(is_folder_name(folder_name(Path::new("/x")).as_ref()));
        assert!(!is_folder_name("8189CF7CBA27F454C013DAC8895827B4".as_ref()));
        assert!(!is_folder_name(name(1).as_ref()));
    }

    /// A run's entry goes in its workspace's folder, which names the
    /// workspace in its `workspace.json`.
    #[test]
    fn an_entry_goes_in_its_workspaces_folder() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let h = History::at(root.path().to_path_buf(), Retention::default())
            .in_workspace(ws.path(), true);
        h.begin_task(&id(1), TaskStart::default());
        let resolved = fs::canonicalize(ws.path()).unwrap();
        let folder = root.path().join(folder_name(&resolved));
        assert_eq!(h.entry().unwrap().parent(), Some(folder.as_path()));
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join(WORKSPACE_FILE)).unwrap()).unwrap();
        assert_eq!(info["root"], resolved.to_string_lossy().as_ref());
        assert!(info["created"].as_str().is_some_and(|c| c.ends_with('Z')));
        assert!(info.get("workspace").is_none(), "{info}");
    }

    /// A run outside any workspace goes in the folder of the directory it
    /// ran in, whose `workspace.json` says it is no workspace.
    #[test]
    fn a_run_outside_a_workspace_goes_in_its_directorys_folder() {
        let root = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let h = History::at(root.path().to_path_buf(), Retention::default())
            .in_workspace(dir.path(), false);
        h.begin(&id(1));
        let made = next(&h);
        let folder = root
            .path()
            .join(folder_name(&fs::canonicalize(dir.path()).unwrap()));
        assert!(made.starts_with(&folder), "{}", made.display());
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join(WORKSPACE_FILE)).unwrap()).unwrap();
        assert_eq!(info["workspace"], false);
    }

    /// Run git in `dir` with a configuration of the test's own and none of
    /// the caller's repository ([`task_record::git_in`]).
    #[cfg(unix)]
    fn git(dir: &Path, args: &[&str]) {
        let mut cmd = task_record::git_in(std::process::Command::new("git"), dir);
        let status = cmd
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A clone, `clone/`, with a commit, an origin with credentials in it,
    /// and a worktree, `wt/`, under `top`; with `plain/`, in no repository.
    #[cfg(unix)]
    fn clone_and_worktree(top: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let (clone, worktree, plain) = (top.join("clone"), top.join("wt"), top.join("plain"));
        fs::create_dir_all(clone.join("sub")).unwrap();
        fs::create_dir_all(&plain).unwrap();
        git(&clone, &["init", "-q"]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(
            &clone,
            &[
                "remote",
                "add",
                "origin",
                "https://me:s3cret@example.com/r.git",
            ],
        );
        git(&clone, &["worktree", "add", "-q", "--detach", "../wt"]);
        (clone, worktree, plain)
    }

    /// A folder's checkout is its repository, its origin without
    /// credentials and its branch, none for a detached worktree; a folder
    /// in no checkout has none.
    #[cfg(unix)]
    #[test]
    fn a_folders_checkout_names_its_repo_origin_and_branch() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        let (clone, worktree, plain) = clone_and_worktree(&top);
        let repo = clone.join(".git");
        let origin = Some("https://example.com/r.git".to_string());
        assert_eq!(
            checkout_of(&clone.join("sub")),
            Some((repo.clone(), origin.clone(), Some("main".into())))
        );
        assert_eq!(checkout_of(&worktree), Some((repo, origin, None)));
        assert_eq!(checkout_of(&plain), None);
    }

    /// A clone, its worktree and a plain folder in the clone are noted as one
    /// repo, its origin without credentials, a folder written without one
    /// gaining it; a folder in no git checkout asks git nothing and notes no
    /// repo.
    #[cfg(unix)]
    #[test]
    fn a_clone_and_its_worktree_share_a_repo() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        let (clone, worktree, plain) = clone_and_worktree(&top);
        let root = top.join("history");
        let stale = root.join(folder_name(&worktree));
        fs::create_dir_all(&stale).unwrap();
        fs::write(
            stale.join(WORKSPACE_FILE),
            r#"{"root": "x", "created": "y"}"#,
        )
        .unwrap();
        for (n, dir) in [(1, &clone), (2, &worktree), (3, &plain)] {
            let h = History::at(root.clone(), Retention::default()).in_workspace(dir, true);
            h.begin_task(&id(n), TaskStart::default());
        }
        let sub = clone.join("sub");
        History::at(root.clone(), Retention::default())
            .in_workspace(&sub, false)
            .begin_task(&id(4), TaskStart::default());
        let info = |dir: &Path| -> serde_json::Value {
            let file = root.join(folder_name(dir)).join(WORKSPACE_FILE);
            serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
        };
        let repo = clone.join(".git").to_string_lossy().into_owned();
        assert_eq!(
            info(&sub)["workspace"],
            false,
            "a folder outside a workspace"
        );
        for dir in [&clone, &worktree, &sub] {
            assert_eq!(info(dir)["repo"], repo.as_str(), "{}", dir.display());
            assert_eq!(info(dir)["origin"], "https://example.com/r.git");
            assert!(info(dir).get("checked").is_none());
        }
        assert_eq!(info(&worktree)["root"], "x", "the rest of the file kept");
        let none = info(&plain);
        assert!(
            none.get("repo").is_none()
                && none.get("origin").is_none()
                && none.get("checked").is_none(),
            "{none}"
        );

        let h = History::at(root.clone(), Retention::default());
        let found = |repo: &Path| -> Vec<PathBuf> {
            h.workspaces_of_repo(repo)
                .into_iter()
                .map(|f| f.dir)
                .collect()
        };
        let mut both = vec![
            root.join(folder_name(&clone)),
            stale.clone(),
            root.join(folder_name(&sub)),
        ];
        both.sort();
        for repo in [
            clone.join(".git"),
            clone.clone(),
            clone.join("sub"),
            worktree.clone(),
        ] {
            let mut got = found(&repo);
            got.sort();
            assert_eq!(got, both, "{}", repo.display());
        }
        assert!(found(&plain).is_empty());
    }

    /// No folder outside a git repository asks git anything: its file has
    /// no `repo`, and a later run leaves it as it was.
    #[test]
    fn a_folder_outside_git_notes_no_repo() {
        let root = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let h = History::at(root.path().to_path_buf(), Retention::default())
            .in_workspace(dir.path(), true);
        h.begin_task(&id(1), TaskStart::default());
        let info = read_workspace_file(&h.folder()).unwrap();
        assert!(info.get("repo").is_none() && info.get("checked").is_none());
        let file = h.folder().join(WORKSPACE_FILE);
        let hour_ago = an_hour_ago();
        set_mtime(&file, hour_ago);
        run_in(root.path(), dir.path(), 2);
        assert_eq!(modified(&file), hour_ago, "not written again");
    }

    /// Set `path`'s modification time to `at`.
    fn set_mtime(path: &Path, at: SystemTime) {
        fs::File::open(path).unwrap().set_modified(at).unwrap();
    }

    /// `path`'s modification time.
    fn modified(path: &Path) -> SystemTime {
        fs::metadata(path).unwrap().modified().unwrap()
    }

    /// An hour ago, in whole seconds, so any file system stores it exactly.
    fn an_hour_ago() -> SystemTime {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        UNIX_EPOCH + Duration::from_secs(now.as_secs() - 60 * 60)
    }

    /// The [`WORKSPACE_FILE`] of `dir`'s folder in the history at `root`.
    fn workspace_info(root: &Path, dir: &Path) -> serde_json::Value {
        let file = root.join(folder_name(dir)).join(WORKSPACE_FILE);
        serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
    }

    /// Run a task with a history at `root` in the workspace at `dir`.
    fn run_in(root: &Path, dir: &Path, n: u32) {
        History::at(root.to_path_buf(), Retention::default())
            .in_workspace(dir, true)
            .begin_task(&id(n), TaskStart::default());
    }

    /// A worktree whose `.git` is pointed at another repository is noted as
    /// that one's on its next run, though the repository it named is still
    /// there with its `config` unchanged; so is a workspace in a
    /// subdirectory of it, whose git root is not its root, and which, like
    /// the worktree's own, asks git nothing until then.
    #[cfg(unix)]
    #[test]
    fn a_worktree_pointed_at_another_repo_is_noted_again() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        let (clone, worktree, _) = clone_and_worktree(&top);
        let other = top.join("other");
        fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q"]);
        git(&other, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(
            &other,
            &["remote", "add", "origin", "https://example.com/other.git"],
        );
        git(&other, &["worktree", "add", "-q", "--detach", "../wt2"]);
        let below = worktree.join("ws");
        fs::create_dir_all(&below).unwrap();
        let root = top.join("history");
        let repo = clone.join(".git").to_string_lossy().into_owned();
        for (n, dir) in [(1, &worktree), (2, &below)] {
            run_in(&root, dir, n);
            assert_eq!(workspace_info(&root, dir)["repo"], repo.as_str());
        }

        let hour_ago = an_hour_ago();
        let before = hour_ago - Duration::from_secs(60 * 60);
        set_mtime(&clone.join(".git/config"), before);
        set_mtime(&other.join(".git/config"), before);
        for (n, dir) in [(3, &worktree), (4, &below)] {
            let file = root.join(folder_name(dir)).join(WORKSPACE_FILE);
            set_mtime(&file, hour_ago);
            run_in(&root, dir, n);
            assert_eq!(modified(&file), hour_ago, "{} not checked", dir.display());
        }
        fs::write(
            worktree.join(".git"),
            fs::read(top.join("wt2/.git")).unwrap(),
        )
        .unwrap();
        let repo = other.join(".git").to_string_lossy().into_owned();
        for (n, dir) in [(5, &worktree), (6, &below)] {
            run_in(&root, dir, n);
            let info = workspace_info(&root, dir);
            assert_eq!(info["repo"], repo.as_str(), "{}: {info}", dir.display());
            assert_eq!(info["origin"], "https://example.com/other.git");
        }
    }

    /// A clone is checked again when it is cloned again, which writes a new
    /// `config`, and not when git only touches its `.git` directory, as a
    /// commit or a `git status` does: then the file is left as it was, git
    /// not asked.
    #[cfg(unix)]
    #[test]
    fn a_clone_is_checked_again_only_when_cloned_again() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        let (clone, _, _) = clone_and_worktree(&top);
        let root = top.join("history");
        run_in(&root, &clone, 1);
        let hour_ago = an_hour_ago();
        let before = hour_ago - Duration::from_secs(60 * 60);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "y"]);
        set_mtime(&clone.join(".git/config"), before);
        set_mtime(&clone.join(".git"), SystemTime::now());
        let file = root.join(folder_name(&clone)).join(WORKSPACE_FILE);
        set_mtime(&file, hour_ago);
        run_in(&root, &clone, 2);
        assert_eq!(modified(&file), hour_ago, "not checked");

        fs::remove_dir_all(clone.join(".git")).unwrap();
        git(&clone, &["init", "-q"]);
        git(
            &clone,
            &["remote", "add", "origin", "https://example.com/moved.git"],
        );
        run_in(&root, &clone, 3);
        assert!(modified(&file) > hour_ago);
        let info = workspace_info(&root, &clone);
        let repo = clone.join(".git").to_string_lossy().into_owned();
        assert_eq!(info["repo"], repo.as_str(), "{info}");
        assert_eq!(info["origin"], "https://example.com/moved.git");
    }

    /// A worktree slot leased again (removed and added at the same path, in
    /// the same repository) asks git nothing: its `.git` leads where it did.
    #[cfg(unix)]
    #[test]
    fn a_worktree_added_again_asks_git_nothing() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        let (clone, worktree, _) = clone_and_worktree(&top);
        let root = top.join("history");
        run_in(&root, &worktree, 1);
        let hour_ago = an_hour_ago();
        set_mtime(
            &clone.join(".git/config"),
            hour_ago - Duration::from_secs(60),
        );
        let file = root.join(folder_name(&worktree)).join(WORKSPACE_FILE);
        set_mtime(&file, hour_ago);
        git(&clone, &["worktree", "remove", "--force", "../wt"]);
        git(&clone, &["worktree", "add", "-q", "--detach", "../wt"]);
        run_in(&root, &worktree, 2);
        assert_eq!(modified(&file), hour_ago, "not checked");
    }

    /// A checkout whose `.git` is a link to a `.git` file is noted again
    /// when that file, the link left as it is, is pointed at another
    /// repository; one whose `.git` is a link to a `.git` directory, when
    /// the link is pointed at another repository's.
    #[cfg(unix)]
    #[test]
    fn a_linked_git_file_pointed_at_another_repo_is_noted_again() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        let (clone, worktree, _) = clone_and_worktree(&top);
        let other = top.join("other");
        fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q"]);
        git(&other, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(
            &other,
            &["remote", "add", "origin", "https://example.com/other.git"],
        );
        git(&other, &["worktree", "add", "-q", "--detach", "../wt2"]);
        let gitfile = top.join("gitfile");
        fs::copy(worktree.join(".git"), &gitfile).unwrap();
        let linked = top.join("linked");
        fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&gitfile, linked.join(".git")).unwrap();
        let root = top.join("history");
        run_in(&root, &linked, 1);
        let repo = clone.join(".git").to_string_lossy().into_owned();
        assert_eq!(workspace_info(&root, &linked)["repo"], repo.as_str());

        let hour_ago = an_hour_ago();
        let before = hour_ago - Duration::from_secs(60 * 60);
        set_mtime(&clone.join(".git/config"), before);
        set_mtime(&other.join(".git/config"), before);
        let file = root.join(folder_name(&linked)).join(WORKSPACE_FILE);
        set_mtime(&file, hour_ago);
        run_in(&root, &linked, 2);
        assert_eq!(modified(&file), hour_ago, "not checked");
        fs::copy(top.join("wt2/.git"), &gitfile).unwrap();
        run_in(&root, &linked, 3);
        let info = workspace_info(&root, &linked);
        let repo = other.join(".git").to_string_lossy().into_owned();
        assert_eq!(info["repo"], repo.as_str(), "{info}");
        assert_eq!(info["origin"], "https://example.com/other.git");

        let to_dir = top.join("to_dir");
        fs::create_dir_all(&to_dir).unwrap();
        std::os::unix::fs::symlink(clone.join(".git"), to_dir.join(".git")).unwrap();
        run_in(&root, &to_dir, 4);
        let file = root.join(folder_name(&to_dir)).join(WORKSPACE_FILE);
        set_mtime(&file, hour_ago);
        fs::remove_file(to_dir.join(".git")).unwrap();
        std::os::unix::fs::symlink(other.join(".git"), to_dir.join(".git")).unwrap();
        run_in(&root, &to_dir, 5);
        let info = workspace_info(&root, &to_dir);
        assert_eq!(info["repo"], repo.as_str(), "{info}");
        assert_eq!(info["origin"], "https://example.com/other.git");
    }

    /// A checkout git cannot tell about is noted as such (`"repo": null`,
    /// `checked`, its `git_link`) and its file not written again on the next
    /// run.
    #[test]
    fn a_failed_check_is_not_repeated_at_once() {
        let root = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".git"), "gitdir: /no/such\n").unwrap();
        run_in(root.path(), dir.path(), 1);
        let dir = fs::canonicalize(dir.path()).unwrap();
        let info = workspace_info(root.path(), &dir);
        assert!(info["repo"].is_null(), "{info}");
        assert!(info["checked"].is_string(), "{info}");
        assert_eq!(info["git_link"], "gitdir: /no/such");
        let file = root.path().join(folder_name(&dir)).join(WORKSPACE_FILE);
        let hour_ago = an_hour_ago();
        set_mtime(&file, hour_ago);
        run_in(root.path(), &dir, 2);
        assert_eq!(modified(&file), hour_ago, "not checked");
    }

    /// A workspace that is no git checkout any more loses its `repo`,
    /// `origin` and `checked` on its next run, git not asked, and its file
    /// is not written again after that; a failed check's `"repo": null` and
    /// `checked` go the same way.
    #[cfg(unix)]
    #[test]
    fn a_workspace_out_of_git_drops_its_repo() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        let (clone, _, plain) = clone_and_worktree(&top);
        let root = top.join("history");
        run_in(&root, &clone, 1);
        assert!(workspace_info(&root, &clone).get("origin").is_some());
        fs::remove_dir_all(clone.join(".git")).unwrap();
        run_in(&root, &clone, 2);
        let info = workspace_info(&root, &clone);
        for key in REPO_FIELDS {
            assert!(info.get(key).is_none(), "{key}: {info}");
        }
        assert_eq!(info["root"], clone.to_string_lossy().as_ref());
        assert!(info.get("created").is_some(), "{info}");
        let file = root.join(folder_name(&clone)).join(WORKSPACE_FILE);
        let hour_ago = an_hour_ago();
        set_mtime(&file, hour_ago);
        run_in(&root, &clone, 3);
        assert_eq!(modified(&file), hour_ago, "not written again");

        let folder = root.join(folder_name(&plain));
        fs::create_dir_all(&folder).unwrap();
        let failed = serde_json::json!({
            "root": plain.to_string_lossy(),
            "created": task_record::timestamp(SystemTime::now()),
            "repo": null,
            "checked": task_record::timestamp(SystemTime::now()),
        });
        fs::write(folder.join(WORKSPACE_FILE), failed.to_string()).unwrap();
        run_in(&root, &plain, 4);
        let info = workspace_info(&root, &plain);
        assert!(
            info.get("repo").is_none() && info.get("checked").is_none(),
            "{info}"
        );
    }

    /// git is asked again only when what it said may have changed: a new
    /// file, a checkout whose `.git` link is not the one noted, a repository
    /// gone or whose `config` changed since, or a failed check a day old; no
    /// time on `.git` counts.
    #[test]
    fn a_repo_is_checked_again_only_when_due() {
        let top = tempfile::tempdir().unwrap();
        let clone = top.path().join("clone");
        let repo = clone.join(".git");
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("config"), "").unwrap();
        let ago = |secs: u64| SystemTime::now() - Duration::from_secs(secs);
        let set = |p: &Path, at: SystemTime| fs::File::open(p).unwrap().set_modified(at).unwrap();
        set(&repo.join("config"), ago(7200));
        let info = |v: serde_json::Value| v.as_object().unwrap().clone();
        let own = resolved_root(&repo).to_string_lossy().into_owned();
        let found = info(
            serde_json::json!({"root": "/w", "repo": repo.to_string_lossy(), "git_link": own}),
        );
        assert!(repo_due(None, None, &clone), "a new file");
        assert!(repo_due(
            Some(&info(serde_json::json!({"root": "/w"}))),
            None,
            &clone
        ));
        assert!(!repo_due(Some(&found), Some(ago(60)), &clone));
        set(&repo, SystemTime::now() + Duration::from_secs(24 * 60 * 60));
        assert!(
            !repo_due(Some(&found), Some(ago(60)), &clone),
            "a clone's .git touched"
        );
        assert!(
            repo_due(Some(&found), Some(ago(9000)), &clone),
            "config changed since"
        );
        let mut unlinked = found.clone();
        unlinked.remove("git_link");
        assert!(
            repo_due(Some(&unlinked), Some(ago(60)), &clone),
            "no link noted"
        );
        let mut gone = found.clone();
        gone.insert("repo".into(), "/no/such/repo.git".into());
        assert!(repo_due(Some(&gone), Some(ago(60)), &clone));

        let worktree = top.path().join("wt");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join(".git"), "gitdir: /r/.git/worktrees/wt\n").unwrap();
        let mut linked = found.clone();
        linked.insert("git_link".into(), "gitdir: /r/.git/worktrees/wt".into());
        assert!(!repo_due(Some(&linked), Some(ago(60)), &worktree));
        fs::write(worktree.join(".git"), "gitdir: /s/.git/worktrees/wt\n").unwrap();
        assert!(
            repo_due(Some(&linked), Some(ago(60)), &worktree),
            "pointed elsewhere"
        );

        let failed = |at: SystemTime| {
            info(
                serde_json::json!({"root": "/w", "repo": null, "checked": task_record::timestamp(at), "git_link": own}),
            )
        };
        assert!(!repo_due(Some(&failed(ago(60))), Some(ago(60)), &clone));
        assert!(repo_due(
            Some(&failed(ago(2 * 24 * 60 * 60))),
            Some(ago(60)),
            &clone
        ));
        assert!(
            repo_due(Some(&failed(ago(60))), Some(ago(60)), &worktree),
            ".git leads elsewhere since"
        );
    }

    /// An origin keeps no credentials: a scheme URL loses its user
    /// information whole, an ssh URL keeps a bare user name, and the scp form
    /// stays as it is.
    #[test]
    fn an_origin_keeps_no_credentials() {
        for (url, want) in [
            (
                "https://me:s3cret@example.com/r.git",
                "https://example.com/r.git",
            ),
            (
                "https://token@example.com/r.git",
                "https://example.com/r.git",
            ),
            ("https://example.com/r.git", "https://example.com/r.git"),
            ("ssh://git@example.com/r.git", "ssh://git@example.com/r.git"),
            ("ssh://me:pw@example.com/r.git", "ssh://example.com/r.git"),
            ("git@example.com:acme/r.git", "git@example.com:acme/r.git"),
            ("https://example.com/a@b.git", "https://example.com/a@b.git"),
            (
                "https://user:pa/ss@example.com/r.git",
                "https://example.com/r.git",
            ),
            ("https://example.com?u=a@b", "https://example.com?u=a@b"),
        ] {
            assert_eq!(shown_origin(url), want, "{url}");
        }
    }

    /// The history's git calls run in the directory given, whatever
    /// repository the caller's environment (a git hook's) names.
    #[test]
    fn its_git_calls_ignore_the_callers_repository() {
        let cmd = task_record::git_in(std::process::Command::new("git"), Path::new("/w"));
        let envs: HashMap<_, _> = cmd.get_envs().collect();
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
        ] {
            assert_eq!(envs.get(std::ffi::OsStr::new(var)), Some(&None), "{var}");
        }
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_OPTIONAL_LOCKS")),
            Some(&Some(std::ffi::OsStr::new("0")))
        );
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["-C", "/w"]);
    }

    /// A run in a folder of an Aspect workspace is filed under the
    /// workspace, a Bazel sub-workspace's runs with the rest; a Bazel
    /// workspace with no Aspect marker is a workspace too; outside any, a run
    /// is filed under the directory it ran in, a git repository's
    /// subdirectory included.
    #[cfg(unix)]
    #[test]
    fn a_run_is_filed_under_its_workspace_or_directory() {
        let top = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(top.path()).unwrap();
        let project = top.join("proj");
        fs::create_dir_all(project.join("e2e/sub")).unwrap();
        fs::write(project.join("MODULE.aspect"), "").unwrap();
        fs::write(project.join("e2e/MODULE.bazel"), "").unwrap();
        assert_eq!(workspace_key(&project.join("e2e/sub")), project);
        assert_eq!(workspace_key(&project.join("e2e")), project);
        let history = top.join("history");
        let at = |root: &Path| {
            History::at(history.clone(), Retention::default()).in_workspace(root, true)
        };
        assert_eq!(
            at(&project).folder_of(&project.join("e2e/sub")),
            at(&project).folder()
        );
        assert!(crate::project_root::is_aspect_root(&project));
        assert!(!crate::project_root::is_aspect_root(&project.join("e2e")));
        let ws = top.join("ws");
        fs::create_dir_all(ws.join("a/b")).unwrap();
        fs::write(ws.join("MODULE.bazel"), "").unwrap();
        let repo = top.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("sub")).unwrap();
        assert_eq!(workspace_key(&ws.join("a/b")), ws);
        assert_eq!(workspace_key(&repo.join("sub")), repo.join("sub"));
        let h = History::at(top.join("history"), Retention::default())
            .in_workspace(&repo.join("sub"), false);
        assert_eq!(
            h.folder(),
            top.join("history").join(folder_name(&repo.join("sub")))
        );
        assert_eq!(h.folder_of(&repo.join("sub")), h.folder());
    }

    /// The folder of the workspace `ws` under `root`, named by its
    /// `workspace.json`, which is dated `age` ago with the folder.
    fn workspace_folder(root: &Path, ws: &str, age: Duration) -> PathBuf {
        let resolved = resolved_root(Path::new(ws));
        let folder = root.join(folder_name(&resolved));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(WORKSPACE_FILE);
        fs::write(
            &file,
            serde_json::json!({"root": resolved, "created": "1970-01-01T00:00:00.000Z"})
                .to_string(),
        )
        .unwrap();
        let when = SystemTime::now() - age;
        fs::File::open(&file).unwrap().set_modified(when).unwrap();
        fs::File::open(&folder).unwrap().set_modified(when).unwrap();
        folder
    }

    /// A scan of one workspace's folder counts its entries alone; one of
    /// them all, every folder's, newest first across them.
    #[test]
    fn a_scan_covers_its_scope() {
        let root = tempfile::tempdir().unwrap();
        let other = workspace_folder(root.path(), "/other-ws", OLD);
        for n in [1, 3] {
            with_record(&folder(root.path()).join(name(n)), OLD);
        }
        with_record(&other.join(name(2)), OLD);
        let h = history(root.path(), 1 << 30, 10);
        assert_eq!(h.scan(&Scope::Folder(h.folder())).records.len(), 2);
        assert_eq!(h.scan(&Scope::Folder(other.clone())).records.len(), 1);
        let all: Vec<_> = h
            .records(10, &Scope::All, |_, _| true)
            .into_iter()
            .map(|(dir, _)| entry_task_id(&dir).unwrap())
            .collect();
        assert_eq!(all, [id(3), id(2), id(1)]);
        assert_eq!(h.scan(&Scope::All).entries, 3);
        assert_eq!(
            h.records(10, &Scope::Folder(other), |_, _| true).len(),
            1,
            "answered from the scan"
        );
    }

    /// Entries straight under the root, in no workspace's folder, are not
    /// read: not listed, counted or found.
    #[test]
    fn entries_outside_a_workspaces_folder_are_not_read() {
        let root = tempfile::tempdir().unwrap();
        with_record(&root.path().join(name(1)), OLD);
        let h = history(root.path(), 1 << 30, 10);
        assert_eq!(h.scan(&Scope::All).entries, 0);
        assert!(h.records(10, &Scope::All, |_, _| true).is_empty());
        assert!(h.record(&id(1)).is_none());
        assert!(h.earlier_run(&id(1)).is_none());
        assert!(h.workspaces().is_empty());
    }

    /// A run is found by its ID, the start of one, or its folder's name, in
    /// any workspace's folder; an earlier run of an ID too.
    #[test]
    fn a_run_is_found_in_any_workspace() {
        let root = tempfile::tempdir().unwrap();
        let other = workspace_folder(root.path(), "/other-ws", OLD);
        let dir = other.join(name(7));
        with_record(&dir, OLD);
        let h = history(root.path(), 1 << 30, 10);
        assert_eq!(h.record(&id(7)).map(|(d, _)| d), Some(dir.clone()));
        assert_eq!(h.record(&name(7)).map(|(d, _)| d), Some(dir.clone()));
        assert_eq!(
            h.record(&id(7)[..30]).map(|(d, _)| d),
            Some(dir.clone()),
            "the only ID starting so"
        );
        assert_eq!(h.earlier_run(&id(7).to_uppercase()), Some(dir));
    }

    /// Each workspace's folder is listed with its `workspace.json` and its
    /// newest run, the one used most recently first.
    #[test]
    fn workspaces_are_listed_newest_first() {
        let root = tempfile::tempdir().unwrap();
        let older = workspace_folder(root.path(), "/older-ws", OLD);
        let newer = workspace_folder(root.path(), "/newer-ws", OLD);
        let empty = workspace_folder(root.path(), "/empty-ws", OLD);
        for n in [1, 2] {
            with_record(&older.join(name(n)), OLD);
        }
        with_record(&newer.join(name(5)), OLD);
        let h = history(root.path(), 1 << 30, 10);
        let listed = h.workspaces();
        let dirs: Vec<_> = listed.iter().map(|f| f.dir.clone()).collect();
        assert_eq!(dirs, [newer.clone(), older.clone(), empty]);
        assert_eq!(listed[0].info["root"], "/newer-ws");
        assert_eq!(
            listed[1].newest,
            Some((older.join(name(2)), UNIX_EPOCH + Duration::from_secs(2)))
        );
        assert_eq!(listed[2].newest, None);
    }

    /// Records with no build's files are capped in each workspace's folder,
    /// and across all of them, the most recently started kept.
    #[test]
    fn records_are_capped_per_workspace_and_across_them() {
        let kept = |records: usize, records_total: usize| {
            let root = tempfile::tempdir().unwrap();
            let other = workspace_folder(root.path(), "/other-ws", OLD);
            for n in 1..=6 {
                let folder = if n % 2 == 1 {
                    folder(root.path())
                } else {
                    other.clone()
                };
                with_record(&folder.join(name(n)), OLD);
            }
            let mut h = history(root.path(), 1 << 30, 0);
            h.retention.records = records;
            h.retention.records_total = records_total;
            h.retention.record_age = Duration::from_secs(u32::MAX as u64 * 100);
            h.begin_task(&id(99), TaskStart::default());
            h.end_task(
                Duration::from_millis(5),
                Some(0),
                String::new(),
                String::new(),
                false,
            );
            (1..=6)
                .filter(|n| h.earlier_run(&id(*n)).is_some())
                .collect::<Vec<u32>>()
        };
        assert_eq!(kept(2, 100), [3, 4, 5, 6], "two in each folder");
        assert_eq!(kept(100, 3), [4, 5, 6], "three in all");
        assert_eq!(kept(2, 3), [4, 5, 6]);
    }

    /// The ceiling across folders counts only the records the folders' own
    /// caps keep: a folder whose runs are all newer than another's does not
    /// use the other's share up with records its own cap removes.
    #[test]
    fn the_ceiling_counts_only_records_kept() {
        let root = tempfile::tempdir().unwrap();
        let older = workspace_folder(root.path(), "/older-ws", OLD);
        let newer = workspace_folder(root.path(), "/newer-ws", OLD);
        for n in 1..=3 {
            with_record(&older.join(name(n)), OLD);
        }
        for n in 4..=6 {
            with_record(&newer.join(name(n)), OLD);
        }
        let mut h = history(root.path(), 1 << 30, 0);
        h.retention.records = 2;
        h.retention.records_total = 3;
        h.retention.record_age = Duration::from_secs(u32::MAX as u64 * 100);
        h.begin_task(&id(99), TaskStart::default());
        h.end_task(
            Duration::from_millis(5),
            Some(0),
            String::new(),
            String::new(),
            false,
        );
        let kept: Vec<u32> = (1..=6)
            .filter(|n| h.earlier_run(&id(*n)).is_some())
            .collect();
        assert_eq!(
            kept,
            [3, 5, 6],
            "4 over its folder's cap, 1 and 2 over the ceiling"
        );
    }

    /// A workspace's folder whose root is gone: old, idle, no run going.
    fn dead_folder(root: &Path, ws: &str, n: u32) -> PathBuf {
        let folder = workspace_folder(root, ws, OLD);
        with_record(&folder.join(name(n)), OLD);
        fs::File::open(&folder)
            .unwrap()
            .set_modified(SystemTime::now() - OLD)
            .unwrap();
        folder
    }

    /// The folder of a workspace since removed goes, once its newest run is
    /// past the records' age; one whose root is there, or cannot be looked
    /// at, or used lately, written within the guard, with a run going, or
    /// whose file names another root, stays; a symbolic link to a folder is
    /// refused, and one already gone counts as removed.
    #[cfg(unix)]
    #[test]
    fn a_dead_workspaces_folder_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let gone = dead_folder(root.path(), "/gone-ws-for-history-tests", 1);
        let alive = dead_folder(root.path(), &ws.path().to_string_lossy(), 2);
        let recent = workspace_folder(root.path(), "/gone-lately-ws", OLD);
        let lately = recent.join(format!("{}-{}", stamp(SystemTime::now() - OLD), id(3)));
        with_record(&lately, OLD);
        fs::File::open(&recent)
            .unwrap()
            .set_modified(SystemTime::now() - OLD)
            .unwrap();
        let written = dead_folder(root.path(), "/gone-written-ws", 4);
        fs::write(written.join(name(4)).join("output.log"), "late").unwrap();
        let going = dead_folder(root.path(), "/gone-going-ws", 5);
        let record = TaskRecord {
            schema: task_record::SCHEMA,
            status: "running".into(),
            pid: std::os::unix::process::parent_id(),
            ..Default::default()
        };
        let path = going.join(name(5)).join(task_record::FILE_NAME);
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        for p in [&path, &going.join(name(5)), &going] {
            fs::File::open(p)
                .unwrap()
                .set_modified(SystemTime::now() - OLD)
                .unwrap();
        }
        let misnamed = dead_folder(root.path(), "/gone-misnamed-ws", 6);
        fs::write(
            misnamed.join(WORKSPACE_FILE),
            r#"{"root": "/some-other-root", "created": "1970-01-01T00:00:00.000Z"}"#,
        )
        .unwrap();
        fs::File::open(misnamed.join(WORKSPACE_FILE))
            .unwrap()
            .set_modified(SystemTime::now() - OLD)
            .unwrap();
        let locked = tempfile::tempdir().unwrap();
        let unseen = locked.path().join("ws");
        let hidden = dead_folder(root.path(), &unseen.to_string_lossy(), 7);
        let linked = root.path().join(folder_name(Path::new("/linked-ws")));
        std::os::unix::fs::symlink(&gone, &linked).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(locked.path(), fs::Permissions::from_mode(0o000)).unwrap();
        let h = history(root.path(), 1 << 30, 10);
        let dead: Vec<_> = h
            .dead_workspaces()
            .into_iter()
            .map(|(f, size)| (f.dir, size > 0))
            .collect();
        let looked = fs::symlink_metadata(&unseen).is_ok();
        fs::set_permissions(locked.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut want = vec![(gone.clone(), true)];
        if looked {
            // Run as root, which looks anyway: the root is gone after all.
            want.push((hidden.clone(), true));
        }
        want.sort();
        let mut dead = dead;
        dead.sort();
        assert_eq!(dead, want, "only the gone and unseen ones");
        for kept in [&alive, &recent, &written, &going, &misnamed] {
            assert!(
                h.remove_workspace(kept).is_ok_and(|removed| !removed),
                "{}",
                kept.display()
            );
        }
        assert!(h.remove_workspace(&linked).is_err(), "a symbolic link");
        assert!(
            h.remove_workspace(&gone.join(name(1))).is_err(),
            "not a folder"
        );
        assert!(h.remove_workspace(ws.path()).is_err(), "not in the history");
        assert!(h.remove_workspace(&gone).unwrap());
        assert!(!h.remove_workspace(&gone).unwrap(), "already gone");
        let never = root.path().join(folder_name(Path::new("/never-there")));
        assert!(!h.remove_workspace(&never).unwrap(), "never there");
        assert!(!gone.exists() && alive.exists() && recent.exists() && hidden.exists());
    }

    /// A root that is not there is gone only while the mount point it was
    /// under is there and a mount point still, whatever number its device
    /// has now (a remount, a reboot); under one gone or no longer a mount, its
    /// volume is not mounted, and its history stays.
    #[cfg(unix)]
    #[test]
    fn a_root_on_a_volume_not_mounted_is_not_gone() {
        let top = tempfile::tempdir().unwrap();
        let missing = top.path().join("volume/ws");
        let mount = mount_point(top.path()).unwrap();
        assert!(is_mount(&mount), "{}", mount.display());
        assert!(
            root_gone(&missing, Some(&mount)),
            "its volume mounted: gone"
        );
        assert!(
            !root_gone(&missing, Some(top.path())),
            "a folder that is no mount point: the volume not mounted"
        );
        assert!(
            !root_gone(&missing, Some(&top.path().join("nowhere"))),
            "the mount point gone"
        );
        assert!(root_gone(&missing, None), "none noted: gone");
        assert!(!root_gone(top.path(), Some(&mount)), "there");
        let root = tempfile::tempdir().unwrap();
        let unmounted = dead_folder(root.path(), &missing.to_string_lossy(), 1);
        let collected = dead_folder(
            root.path(),
            &top.path().join("deleted").to_string_lossy(),
            2,
        );
        for (folder, at) in [
            (&unmounted, top.path().to_path_buf()),
            (&collected, mount.clone()),
        ] {
            let mut info = read_workspace_file(folder).unwrap();
            info.insert("mount".into(), at.to_string_lossy().into_owned().into());
            fs::write(
                folder.join(WORKSPACE_FILE),
                serde_json::to_vec(&info).unwrap(),
            )
            .unwrap();
            for p in [folder.join(WORKSPACE_FILE), folder.to_path_buf()] {
                fs::File::open(&p)
                    .unwrap()
                    .set_modified(SystemTime::now() - OLD)
                    .unwrap();
            }
        }
        let h = history(root.path(), 1 << 30, 10);
        let dead: Vec<_> = h
            .dead_workspaces()
            .into_iter()
            .map(|(f, _)| f.dir)
            .collect();
        assert_eq!(dead, [collected], "the one on a mounted volume, deleted");
    }

    /// A folder that keeps no run stays while its root is there: a run may
    /// start in it any time.
    #[test]
    fn a_folder_with_no_run_stays_while_its_root_is_there() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let empty = workspace_folder(root.path(), &ws.path().to_string_lossy(), OLD);
        let h = history(root.path(), 1 << 30, 10);
        assert!(h.dead_workspaces().is_empty());
        assert!(!h.remove_workspace(&empty).unwrap());
        assert!(empty.exists());
    }

    /// Only the folders asked for are read, those that are a workspace's.
    #[test]
    fn workspaces_of_reads_only_those_asked_for() {
        let root = tempfile::tempdir().unwrap();
        let a = workspace_folder(root.path(), "/a-ws", OLD);
        workspace_folder(root.path(), "/b-ws", OLD);
        let h = history(root.path(), 1 << 30, 10);
        let got: Vec<_> = h
            .workspaces_of(&[
                a.clone(),
                a.clone(),
                root.path().join("not-ours"),
                PathBuf::from("/elsewhere/x"),
            ])
            .into_iter()
            .map(|f| f.dir)
            .collect();
        assert_eq!(got, [a]);
    }

    /// A removal decides on what it renamed aside: a folder a run came
    /// into before the rename (written within the guard) is put back, else
    /// it goes. Putting one back renames it while no other has been made,
    /// moves its entries into a folder a run made since, and leaves it aside
    /// rather than follow a symbolic link. A prune puts back an aside its
    /// name says is old, and leaves a fresh one, whatever its folder's time.
    #[cfg(unix)]
    #[test]
    fn a_removal_keeps_a_run_that_came_in_meanwhile() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        let dead = dead_folder(root.path(), "/raced-ws", 1);
        let md5 = dead.file_name().unwrap().to_str().unwrap().to_owned();
        let aside = root.path().join(aside_name(&md5, SystemTime::now()));
        fs::rename(&dead, &aside).unwrap();
        with_record(&aside.join(name(2)), Duration::from_secs(60));
        assert!(
            h.dead_as(&Folder::of(aside.clone()), &md5).is_none(),
            "live now"
        );
        restore(&dead, &aside).unwrap();
        assert!(dead.join(name(2)).exists() && !aside.exists(), "put back");

        let aside = root.path().join(aside_name(&md5, SystemTime::now()));
        fs::rename(&dead, &aside).unwrap();
        with_record(&dead.join(name(3)), OLD);
        restore(&dead, &aside).unwrap();
        for n in [1, 2, 3] {
            assert!(dead.join(name(n)).exists(), "{n}: moved into the new one");
        }
        assert!(!aside.exists());

        let elsewhere = tempfile::tempdir().unwrap();
        let linked = root.path().join(folder_name(Path::new("/linked-raced")));
        std::os::unix::fs::symlink(elsewhere.path(), &linked).unwrap();
        let stuck = root.path().join(aside_name(
            "0123456789abcdef0123456789abcdef",
            SystemTime::now(),
        ));
        fs::create_dir_all(stuck.join(name(4))).unwrap();
        restore(&linked, &stuck).unwrap();
        assert!(stuck.join(name(4)).exists(), "left aside, no link followed");
        assert!(fs::read_dir(elsewhere.path()).unwrap().next().is_none());

        let gone = dead_folder(root.path(), "/gone-for-good-ws", 5);
        assert!(
            h.remove_workspace(&gone).unwrap(),
            "dead before and after the rename: gone"
        );
        assert!(!gone.exists());

        let old = dead_folder(root.path(), "/swept-ws", 6);
        let old_name = old.file_name().unwrap().to_str().unwrap().to_owned();
        let stale = root
            .path()
            .join(aside_name(&old_name, SystemTime::now() - OLD));
        fs::rename(&old, &stale).unwrap();
        let other = dead_folder(root.path(), "/fresh-aside-ws", 7);
        let other_name = other.file_name().unwrap().to_str().unwrap().to_owned();
        let fresh = root.path().join(aside_name(&other_name, SystemTime::now()));
        fs::rename(&other, &fresh).unwrap();
        sweep_removals(root.path(), Duration::from_secs(60 * 60));
        assert!(
            old.join(name(6)).exists() && !stale.exists(),
            "an old one put back"
        );
        assert!(
            fresh.exists() && !other.exists(),
            "a fresh one, its folder old, left"
        );
    }

    /// Putting a folder back into one a run has made since merges an entry
    /// both have: its files and Bazel invocations' folders not in the way
    /// move, each other entry comes back, a record written since replaces
    /// the one aside, and only an invocation's folder of the same number
    /// stays aside, until a later try finds it out of the way; with nothing
    /// else in the way, the aside goes at once.
    #[cfg(unix)]
    #[test]
    fn a_put_back_merges_an_entry_a_run_wrote_to_since() {
        let root = tempfile::tempdir().unwrap();
        let dead = dead_folder(root.path(), "/merged-ws", 1);
        with_record(&dead.join(name(2)), OLD);
        with_record(&dead.join(name(3)), OLD);
        let md5 = dead.file_name().unwrap().to_str().unwrap().to_owned();
        let one = dead.join(name(1));
        fs::write(one.join("output.log"), "before").unwrap();
        for n in [1, 2] {
            fs::create_dir_all(bazel_dir(&one, n)).unwrap();
            fs::write(bazel_dir(&one, n).join("old"), "before").unwrap();
        }
        let aside = root.path().join(aside_name(&md5, SystemTime::now()));
        fs::rename(&dead, &aside).unwrap();
        for n in [2, 3] {
            fs::create_dir_all(bazel_dir(&one, n)).unwrap();
        }
        fs::write(one.join(task_record::FILE_NAME), "since").unwrap();

        restore(&dead, &aside).unwrap();
        for n in [2, 3] {
            assert!(
                dead.join(name(n)).join(task_record::FILE_NAME).exists(),
                "{n} back"
            );
        }
        assert_eq!(
            fs::read_to_string(one.join("output.log")).unwrap(),
            "before"
        );
        assert!(
            bazel_dir(&one, 1).join("old").exists(),
            "its first build moved"
        );
        assert!(bazel_dir(&one, 3).exists(), "the build since kept");
        assert!(!bazel_dir(&one, 2).join("old").exists(), "never mixed");
        assert_eq!(
            fs::read_to_string(one.join(task_record::FILE_NAME)).unwrap(),
            "since"
        );
        let left = aside.join(name(1));
        assert!(
            bazel_dir(&left, 2).join("old").exists(),
            "in the way: aside"
        );
        assert!(
            !left.join(task_record::FILE_NAME).exists(),
            "the older record dropped"
        );
        assert!(!left.join("output.log").exists() && !bazel_dir(&left, 1).exists());

        fs::remove_dir_all(bazel_dir(&one, 2)).unwrap();
        restore(&dead, &aside).unwrap();
        assert!(!aside.exists(), "out of the way, put back");
        assert!(bazel_dir(&one, 2).join("old").exists());
        assert_eq!(
            fs::read_to_string(one.join(task_record::FILE_NAME)).unwrap(),
            "since"
        );

        let only = dead_folder(root.path(), "/record-only-ws", 4);
        let only_md5 = only.file_name().unwrap().to_str().unwrap().to_owned();
        let aside = root.path().join(aside_name(&only_md5, SystemTime::now()));
        fs::rename(&only, &aside).unwrap();
        fs::create_dir_all(only.join(name(4))).unwrap();
        fs::write(only.join(name(4)).join(task_record::FILE_NAME), "since").unwrap();
        restore(&only, &aside).unwrap();
        assert!(!aside.exists(), "only its record in the way: gone at once");
        assert_eq!(
            fs::read_to_string(only.join(name(4)).join(task_record::FILE_NAME)).unwrap(),
            "since"
        );
    }

    /// A workspace's file notes the mount point its root is under.
    #[cfg(unix)]
    #[test]
    fn a_workspace_notes_its_mount_point() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let h = History::at(root.path().to_path_buf(), Retention::default())
            .in_workspace(ws.path(), true);
        h.begin_task(&id(1), TaskStart::default());
        let info = read_workspace_file(&h.folder()).unwrap();
        let mount = mount_point(&fs::canonicalize(ws.path()).unwrap()).unwrap();
        assert_eq!(info["mount"], mount.to_string_lossy().as_ref());
        assert!(info.get("device").is_none());
    }

    /// A home directory's `.aspect/version.axl` is no workspace: a Bazel
    /// workspace and a plain folder under it each have their own folder.
    #[test]
    fn the_home_marker_keys_nothing() {
        let home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(home.path()).unwrap();
        fs::create_dir_all(home.join(".aspect")).unwrap();
        fs::write(home.join(".aspect/version.axl"), "").unwrap();
        fs::create_dir_all(home.join("ws/sub")).unwrap();
        fs::write(home.join("ws/MODULE.bazel"), "").unwrap();
        fs::create_dir_all(home.join("plain")).unwrap();
        let ws = workspace_key_with_home(&home.join("ws/sub"), Some(&home));
        let plain = workspace_key_with_home(&home.join("plain"), Some(&home));
        assert_eq!(
            (ws.clone(), plain.clone()),
            (home.join("ws"), home.join("plain"))
        );
        assert_ne!(folder_name(&ws), folder_name(&plain));
    }

    /// The records' cap looks at nothing but names unless they put the
    /// history past one: a folder's count, the total, or the oldest's age.
    #[test]
    fn the_cap_reads_names_first() {
        let root = tempfile::tempdir().unwrap();
        let other = workspace_folder(root.path(), "/other-ws", OLD);
        let now = |n: u64| {
            format!(
                "{}-{}",
                stamp(SystemTime::now() - Duration::from_secs(n)),
                id(n as u32)
            )
        };
        let entries = vec![
            folder(root.path()).join(now(10)),
            other.join(now(100)),
            folder(root.path()).join(now(1000)),
        ];
        let retention = |records, records_total, age: u64| Retention {
            records,
            records_total,
            record_age: Duration::from_secs(age),
            ..Retention::default()
        };
        assert!(
            !over_a_cap(&entries, retention(2, 3, 3600)),
            "within every cap"
        );
        assert!(over_a_cap(&entries, retention(1, 3, 3600)), "a folder's");
        assert!(over_a_cap(&entries, retention(2, 2, 3600)), "the total");
        assert!(
            over_a_cap(&entries, retention(2, 3, 500)),
            "the oldest's age"
        );
        assert!(!over_a_cap(&[], retention(0, 0, 0)));
        // The oldest a build's entry, which the age does not remove.
        fs::create_dir_all(entries[2].join(BAZEL_DIR)).unwrap();
        assert!(
            !over_a_cap(&entries, retention(2, 3, 500)),
            "an old build alone"
        );
        assert!(
            over_a_cap(&entries, retention(2, 3, 50)),
            "a record past it too"
        );
        let unread = folder(root.path()).join(format!("20261399T000000000Z-{}", id(9)));
        let mut odd = entries.clone();
        odd.push(unread);
        assert!(
            over_a_cap(&odd, retention(2, 4, 3600)),
            "a start that does not read"
        );
    }

    /// A link is kept scrubbed of the task's secrets and URL credentials.
    #[test]
    fn a_link_is_kept_without_secrets() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.set_command_line(
            vec!["aspect".into(), "--token=S3CRET".into()],
            vec!["--token".into()],
            vec![],
        );
        h.begin_task(&id(1), TaskStart::default());
        h.link("Deploy S3CRET", "https://user:pw@host/x?t=S3CRET");
        let record = h.record(&id(1)).unwrap().1;
        assert_eq!(
            (record.links[0].label.as_str(), record.links[0].url.as_str()),
            (
                "Deploy <REDACTED>",
                "https://<REDACTED>@host/x?t=<REDACTED>"
            )
        );
    }

    /// A run that builds nothing still caps the records at its end.
    #[test]
    fn a_run_without_a_build_caps_the_records() {
        let root = tempfile::tempdir().unwrap();
        for n in 1..=3 {
            with_record(&folder(root.path()).join(name(n)), OLD);
        }
        let mut h = history(root.path(), 1 << 30, 0);
        h.retention.records = 1;
        h.retention.record_age = Duration::from_secs(u32::MAX as u64 * 100);
        h.begin_task(&id(99), TaskStart::default());
        h.end_task(
            Duration::from_millis(5),
            Some(0),
            String::new(),
            String::new(),
            false,
        );
        let kept: Vec<bool> = (1..=3)
            .map(|n| folder(root.path()).join(name(n)).exists())
            .collect();
        assert_eq!(kept, [false, false, true]);
        assert!(h.root().join(RECORDS_PRUNED_MARKER).exists());
    }

    /// A record this CLI cannot read, a newer one's, is kept as it is.
    #[test]
    fn eviction_keeps_a_newer_record_as_it_is() {
        let root = tempfile::tempdir().unwrap();
        let old = entry(root.path(), 1, 1000, OLD);
        let newer = br#"{"schema": 99, "argv": ["aspect"]}"#;
        fs::write(old.join(task_record::FILE_NAME), newer).unwrap();
        fs::File::open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - OLD)
            .unwrap();
        fs::File::open(old.join(task_record::FILE_NAME))
            .unwrap()
            .set_modified(SystemTime::now() - OLD)
            .unwrap();
        let h = history(root.path(), 1, 0);
        h.begin(&id(99));
        next(&h);
        assert!(!old.join(BAZEL_DIR).exists());
        assert_eq!(fs::read(old.join(task_record::FILE_NAME)).unwrap(), newer);
    }

    /// Records without files count toward neither the budget nor `keep`.
    #[test]
    fn records_alone_take_no_place_from_files() {
        let root = tempfile::tempdir().unwrap();
        let files = entry(root.path(), 1, 100, OLD);
        for n in 2..=4 {
            with_record(&folder(root.path()).join(name(n)), OLD);
        }
        // `keep` 1 protects the newest entry with files, not a newer record.
        // Started at the epoch: no record is too old for this test.
        let mut h = history(root.path(), 1, 1);
        h.retention.record_age = Duration::from_secs(u32::MAX as u64 * 100);
        h.begin(&id(99));
        next(&h);
        assert!(files.join(BAZEL_DIR).exists());
        for n in 2..=4 {
            assert!(
                folder(root.path())
                    .join(name(n))
                    .join(task_record::FILE_NAME)
                    .exists()
            );
        }
    }

    /// An old entry with a record and `size` bytes in each output file, and
    /// no build.
    fn with_output(dir: &Path, size: usize) {
        with_record(dir, OLD);
        let when = SystemTime::now() - OLD;
        for file in [crate::out::OUTPUT_LOG, crate::out::OUTPUT_ANSI] {
            fs::write(dir.join(file), vec![b'x'; size]).unwrap();
            fs::File::open(dir.join(file))
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        fs::File::open(dir).unwrap().set_modified(when).unwrap();
    }

    /// A task's output files are files too: an entry with them and no build
    /// is under the budget, and evicted like one with a build's.
    #[test]
    fn output_files_count_toward_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let old = folder(root.path()).join(name(1));
        with_record(&old, OLD);
        for file in [crate::out::OUTPUT_LOG, crate::out::OUTPUT_ANSI] {
            fs::write(old.join(file), vec![b'x'; 1000]).unwrap();
            let when = SystemTime::now() - OLD;
            fs::File::open(old.join(file))
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        fs::File::open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - OLD)
            .unwrap();
        assert!(!holds_build(&old));
        let h = history(root.path(), 1, 0);
        h.begin(&id(99));
        next(&h);
        assert!(!old.join(crate::out::OUTPUT_LOG).exists());
        assert!(old.join(task_record::FILE_NAME).exists());
    }

    /// Entries with only their output never take `keep` from builds.
    #[test]
    fn output_alone_takes_no_place_in_keep() {
        let root = tempfile::tempdir().unwrap();
        let build = entry(root.path(), 1, 1000, OLD);
        with_record(&build, OLD);
        for n in 2..=4 {
            let dir = folder(root.path()).join(name(n));
            with_output(&dir, 10);
        }
        let mut h = history(root.path(), 1, 1);
        h.retention.record_age = Duration::from_secs(u32::MAX as u64 * 100);
        h.begin(&id(99));
        next(&h);
        assert!(build.join(BAZEL_DIR).exists(), "the newest build is kept");
    }

    /// The records cap and age apply to entries holding only their output,
    /// which go whole.
    #[test]
    fn output_alone_is_capped_with_the_records() {
        let root = tempfile::tempdir().unwrap();
        for n in 1..=3 {
            with_output(&folder(root.path()).join(name(n)), 10);
        }
        let mut h = history(root.path(), 1 << 30, 0);
        h.retention.records = 1;
        h.retention.record_age = Duration::from_secs(u32::MAX as u64 * 100);
        h.begin(&id(99));
        next(&h);
        let kept: Vec<bool> = (1..=3)
            .map(|n| folder(root.path()).join(name(n)).exists())
            .collect();
        assert_eq!(kept, [false, false, true]);
    }

    /// Records past the count, or started too long ago, go; one written
    /// within the guard stays.
    #[test]
    fn records_are_capped_by_count_and_age() {
        let root = tempfile::tempdir().unwrap();
        // Started at the epoch onwards: past any age but the test's.
        for n in 1..=5 {
            with_record(&folder(root.path()).join(name(n)), OLD);
        }
        let live = folder(root.path()).join(name(6));
        with_record(&live, Duration::from_secs(60));
        let mut h = history(root.path(), 1 << 30, 0);
        h.retention.records = 2;
        h.retention.record_age = Duration::from_secs(u32::MAX as u64 * 100);
        h.begin(&id(99));
        next(&h);
        let kept: Vec<bool> = (1..=6)
            .map(|n| folder(root.path()).join(name(n)).exists())
            .collect();
        assert_eq!(
            kept,
            [false, false, false, false, true, true],
            "the newest two by start"
        );
        h.retention.record_age = Duration::from_secs(60 * 60);
        let other =
            History::at(root.path().to_path_buf(), h.retention).in_workspace(Path::new(WS), true);
        other.begin(&id(98));
        next(&other);
        assert!(
            !folder(root.path()).join(name(5)).exists(),
            "started too long ago"
        );
        assert!(live.exists(), "written within the guard");
    }

    #[test]
    fn an_entrys_start_is_read_from_its_name() {
        assert_eq!(started(&name(7)), Some(UNIX_EPOCH + Duration::from_secs(7)));
        assert_eq!(started("logs"), None);
    }

    #[test]
    fn a_stamp_is_utc_with_milliseconds_and_sorts_as_text() {
        let at = |ms: u64| stamp(UNIX_EPOCH + Duration::from_millis(ms));
        assert_eq!(at(0), "19700101T000000000Z");
        // 2000-02-29, a leap day, 03:45:01.123.
        assert_eq!(at(951_795_901_123), "20000229T034501123Z");
        assert!(at(951_795_901_123) < at(951_795_901_124));
        assert_eq!(at(0).len(), STAMP_LEN);
    }

    #[test]
    fn bazel_invocations_get_numbered_folders_under_one_task_invocation() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        h.begin(&id(1));
        let first = next(&h);
        let second = next(&h);
        assert!(first.ends_with("bazel/1") && second.ends_with("bazel/2"));
        assert_eq!(first.parent(), second.parent());
        let entry = first
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .file_name()
            .unwrap();
        assert!(is_invocation_name(entry), "{entry:?}");
        assert!(entry.to_str().unwrap().ends_with(&format!("-{}", id(1))));
    }

    #[test]
    fn nothing_is_created_until_a_bazel_invocation_asks() {
        let root = tempfile::tempdir().unwrap();
        let h = history(&root.path().join("history"), 1 << 30, 10);
        h.begin(&id(1));
        assert!(!h.root().exists());
    }

    #[test]
    fn the_oldest_started_go_first_once_over_budget() {
        let root = tempfile::tempdir().unwrap();
        let entries: Vec<_> = (1..=5).map(|n| entry(root.path(), n, 100, OLD)).collect();
        // Room for three of the five.
        let h = history(root.path(), 300, 0);
        h.begin(&id(99));
        next(&h);
        let kept: Vec<bool> = entries.iter().map(|e| e.exists()).collect();
        assert_eq!(kept, [false, false, true, true, true]);
    }

    #[test]
    fn the_most_recent_are_kept_whatever_their_size() {
        let root = tempfile::tempdir().unwrap();
        let entries: Vec<_> = (1..=4).map(|n| entry(root.path(), n, 1000, OLD)).collect();
        let h = history(root.path(), 1, 2);
        h.begin(&id(99));
        next(&h);
        let kept: Vec<bool> = entries.iter().map(|e| e.exists()).collect();
        assert_eq!(kept, [false, false, true, true]);
    }

    #[test]
    fn an_entry_written_to_within_the_guard_is_never_pruned() {
        let root = tempfile::tempdir().unwrap();
        let recent = entry(root.path(), 1, 1000, Duration::from_secs(60));
        let stale = entry(root.path(), 2, 1000, OLD);
        let h = history(root.path(), 1, 0);
        h.begin(&id(99));
        next(&h);
        assert!(recent.exists(), "still being written or uploaded, maybe");
        assert!(!stale.exists());
    }

    #[test]
    fn a_folder_a_build_has_just_made_is_recent_before_its_first_file() {
        let root = tempfile::tempdir().unwrap();
        // A later-started, recent entry keeps the total over budget when the
        // empty folder is reached, so only the guard can keep it.
        let fresh = bazel_dir(&folder(root.path()).join(name(1)), 1);
        fs::create_dir_all(&fresh).unwrap();
        entry(root.path(), 2, 1000, Duration::from_secs(60));
        let h = history(root.path(), 1, 0);
        h.begin(&id(99));
        next(&h);
        assert!(fresh.exists(), "the build may not have opened its log yet");
    }

    #[test]
    fn nothing_but_invocation_folders_is_pruned() {
        let root = tempfile::tempdir().unwrap();
        let other = root.path().join("not-ours");
        fs::create_dir_all(&other).unwrap();
        let file = other.join("big");
        fs::File::create(&file).unwrap().set_len(1000).unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(SystemTime::now() - OLD)
            .unwrap();
        let h = history(root.path(), 1, 0);
        h.begin(&id(99));
        next(&h);
        assert!(other.exists());
    }

    #[test]
    fn an_invocation_name_is_a_stamp_and_a_task_id() {
        assert!(is_invocation_name(name(1).as_ref()));
        assert!(!is_invocation_name(id(1).as_ref()), "a bare task id");
        assert!(
            !is_invocation_name("20000229T034501123Z-abc".as_ref()),
            "not a uuid"
        );
        assert!(!is_invocation_name("logs".as_ref()));
        assert!(!is_invocation_name("é".as_ref()));
    }

    #[test]
    fn an_entrys_folder_names_its_task_id() {
        assert_eq!(entry_task_id(&Path::new("/h").join(name(1))), Some(id(1)));
        assert_eq!(entry_task_id(Path::new("/h/logs")), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_history_is_readable_by_its_user_alone() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let h = history(&root.path().join("history"), 1 << 30, 10);
        h.begin(&id(1));
        let mut dir = next(&h);
        loop {
            let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
            if dir == root.path().join("history") {
                break;
            }
            dir.pop();
        }
    }

    #[test]
    fn an_earlier_run_of_a_task_id_is_found() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1 << 30, 10);
        assert_eq!(h.earlier_run(&id(1)), None, "no history yet");
        h.begin(&id(1));
        let dir = next(&h);
        let entry = dir.parent().unwrap().parent().unwrap().to_path_buf();
        assert_eq!(h.earlier_run(&id(1)), Some(entry));
        assert_eq!(h.earlier_run(&id(2)), None);
        assert!(
            h.earlier_run(&id(1).to_uppercase()).is_some(),
            "a UUID in another case is the same ID"
        );
    }

    #[test]
    fn another_invocations_prune_spares_one_written_within_the_guard() {
        let root = tempfile::tempdir().unwrap();
        let h = history(root.path(), 1, 0);
        h.begin(&id(1));
        let dir = next(&h);
        fs::write(dir.join(bazel::execlog::FILE_NAME), vec![0u8; 1000]).unwrap();
        let other =
            History::at(root.path().to_path_buf(), h.retention).in_workspace(Path::new(WS), true);
        other.begin(&id(2));
        next(&other);
        assert!(dir.exists(), "written within the guard");
    }

    /// A prune by any task within `every` makes the next one wait.
    #[test]
    fn a_recent_prune_makes_the_next_skip() {
        let root = tempfile::tempdir().unwrap();
        let mut h = history(root.path(), 1, 0);
        h.retention.every = Duration::from_secs(60 * 60);
        h.begin(&id(99));
        next(&h);
        let old = entry(root.path(), 1, 1000, OLD);
        let other =
            History::at(root.path().to_path_buf(), h.retention).in_workspace(Path::new(WS), true);
        other.begin(&id(98));
        next(&other);
        assert!(old.exists(), "pruned too recently to prune again");
    }

    /// A settled entry's size comes from the index, not its files: a newer
    /// one the index says is large pushes an older one out, though the files
    /// of both are small.
    #[test]
    fn a_settled_entry_is_measured_once() {
        let root = tempfile::tempdir().unwrap();
        let older = entry(root.path(), 1, 10, OLD);
        entry(root.path(), 2, 10, OLD);
        // Kept whatever their size: this first task's own entry, and entry 2.
        let h = history(root.path(), 100, 2);
        h.begin(&id(99));
        next(&h);
        assert!(older.exists(), "under budget");
        let index = fs::read_to_string(root.path().join(SIZES_INDEX)).unwrap();
        let inflated = index.replace(&format!("{} 10 ", key(2)), &format!("{} 1000 ", key(2)));
        assert_ne!(index, inflated, "{index}");
        fs::write(root.path().join(SIZES_INDEX), inflated).unwrap();
        let other =
            History::at(root.path().to_path_buf(), h.retention).in_workspace(Path::new(WS), true);
        other.begin(&id(98));
        next(&other);
        assert!(!older.exists(), "the index's size is the one counted");
    }

    /// An entry is never removed on the index's word: one written to in place
    /// since it settled is measured again and found live.
    #[test]
    fn a_settled_entry_written_to_again_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let settled = entry(root.path(), 1, 10, OLD);
        let h = history(root.path(), 100, 0);
        h.begin(&id(99));
        next(&h);
        let log = bazel_dir(&settled, 1).join(bazel::execlog::FILE_NAME);
        let file = fs::File::options().write(true).open(&log).unwrap();
        file.set_len(1000).unwrap();
        file.set_modified(SystemTime::now()).unwrap();
        // Kept whatever its size, with the first task's own entry, so the
        // settled one is what a prune would remove.
        entry(root.path(), 2, 1000, OLD);
        let mut retention = h.retention;
        retention.keep = 2;
        let other =
            History::at(root.path().to_path_buf(), retention).in_workspace(Path::new(WS), true);
        other.begin(&id(98));
        next(&other);
        assert!(settled.exists(), "written within the guard");
    }

    /// An entry idle past the guard but not yet `settle` is measured each
    /// time, not indexed.
    #[test]
    fn an_entry_settles_only_once_idle_long_enough() {
        let root = tempfile::tempdir().unwrap();
        entry(root.path(), 1, 10, OLD);
        let mut h = history(root.path(), 100, 0);
        h.retention.settle = Duration::from_secs(24 * 60 * 60);
        h.begin(&id(99));
        next(&h);
        let index = fs::read_to_string(root.path().join(SIZES_INDEX)).unwrap_or_default();
        assert!(!index.contains(&key(1)), "{index}");
    }

    /// A marker ahead of the clock, as after a clock set back, has expired.
    #[test]
    fn a_marker_from_the_future_does_not_stop_pruning() {
        let root = tempfile::tempdir().unwrap();
        let old = entry(root.path(), 1, 1000, OLD);
        let marker = root.path().join(PRUNED_MARKER);
        fs::write(&marker, b"").unwrap();
        fs::File::open(&marker)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(365 * 24 * 60 * 60))
            .unwrap();
        let mut h = history(root.path(), 1, 0);
        h.retention.every = Duration::from_secs(60 * 60);
        h.begin(&id(99));
        next(&h);
        assert!(!old.exists());
    }

    /// A further Bazel invocation of a settled entry makes a new folder under
    /// its `bazel`, so it is measured again.
    #[test]
    fn a_settled_entry_that_grows_is_measured_again() {
        let root = tempfile::tempdir().unwrap();
        let old = entry(root.path(), 1, 10, OLD);
        let h = history(root.path(), 100, 0);
        h.begin(&id(99));
        next(&h);
        let grown = bazel_dir(&old, 2);
        fs::create_dir_all(&grown).unwrap();
        fs::File::create(grown.join(bazel::execlog::FILE_NAME))
            .unwrap()
            .set_len(1000)
            .unwrap();
        let other =
            History::at(root.path().to_path_buf(), h.retention).in_workspace(Path::new(WS), true);
        other.begin(&id(98));
        next(&other);
        assert!(old.exists(), "written within the guard");
        let index = fs::read_to_string(root.path().join(SIZES_INDEX)).unwrap();
        assert!(
            !index.contains(&key(1)),
            "live again, so not settled: {index}"
        );
    }

    /// An index that does not parse is as good as none.
    #[test]
    fn a_damaged_index_is_rebuilt() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path()).unwrap();
        fs::write(root.path().join(SIZES_INDEX), "not an index\n\0\0").unwrap();
        let old = entry(root.path(), 1, 1000, OLD);
        entry(root.path(), 2, 10, OLD);
        let h = history(root.path(), 100, 0);
        h.begin(&id(99));
        next(&h);
        assert!(!old.exists());
        let index = fs::read_to_string(root.path().join(SIZES_INDEX)).unwrap();
        assert_eq!(
            index,
            format!(
                "{} 10 {}\n",
                key(2),
                index.split(' ').nth(2).unwrap().trim()
            )
        );
    }

    /// An entry the budget would remove is measured first, and one smaller
    /// than the index says is kept when its real size fits.
    #[test]
    fn a_removal_is_decided_on_a_fresh_measure() {
        let root = tempfile::tempdir().unwrap();
        let settled = entry(root.path(), 1, 10, OLD);
        let h = history(root.path(), 100, 0);
        h.begin(&id(99));
        next(&h);
        let index = fs::read_to_string(root.path().join(SIZES_INDEX)).unwrap();
        let inflated = index.replace(&format!("{} 10 ", key(1)), &format!("{} 1000 ", key(1)));
        assert_ne!(index, inflated, "{index}");
        fs::write(root.path().join(SIZES_INDEX), inflated).unwrap();
        let other =
            History::at(root.path().to_path_buf(), h.retention).in_workspace(Path::new(WS), true);
        other.begin(&id(98));
        next(&other);
        assert!(settled.exists(), "10 bytes fit the budget");
    }

    /// An index's temp file, and a workspace's folder's file's, left by a
    /// cut-off write go once past the guard.
    #[test]
    fn a_stale_temp_file_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let folder = workspace_folder(root.path(), "/temps-ws", OLD);
        let (stale, fresh, stale_ws) = (
            root.path().join(format!("{SIZES_INDEX}.a.tmp")),
            root.path().join(format!("{SIZES_INDEX}.b.tmp")),
            folder.join("workspace.c.tmp"),
        );
        for path in [&stale, &fresh, &stale_ws] {
            fs::write(path, b"").unwrap();
        }
        for path in [&stale, &stale_ws] {
            fs::File::open(path)
                .unwrap()
                .set_modified(SystemTime::now() - OLD)
                .unwrap();
        }
        let h = history(root.path(), 100, 0);
        h.begin(&id(99));
        next(&h);
        assert!(!stale.exists() && !stale_ws.exists());
        assert!(fresh.exists(), "may be a write still in flight");
        assert!(folder.join(WORKSPACE_FILE).exists());
    }

    /// An entry another task has made but not yet filled is recent by its own
    /// folder's time.
    #[test]
    fn an_entry_folder_being_made_is_recent() {
        let root = tempfile::tempdir().unwrap();
        let being_made = folder(root.path()).join(name(1));
        fs::create_dir_all(&being_made).unwrap();
        // Kept whatever its size, so the one being made is what a prune
        // would remove.
        entry(root.path(), 2, 1000, OLD);
        let h = history(root.path(), 1, 1);
        h.begin(&id(99));
        next(&h);
        assert!(being_made.exists(), "its bazel folder is not made yet");
    }
}
