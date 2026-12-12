//! A Bazel JSON trace profile, summarized in one streaming pass.
//!
//! [`read`] opens a profile (gzipped or not, told by its magic bytes) and
//! folds its `traceEvents` one at a time into a [`Summary`]: the phases, the
//! critical path, where action time went, actions by mnemonic, remote and
//! sandbox time, GC and memory, parallelism, repository fetches and the
//! slowest actions. The whole event array is never held: memory is the
//! per-thread pending children, the caps below, and the action index the
//! critical path is joined against, itself capped.
//!
//! Notes on the format, as Bazel 7 to 9.3 write it:
//!
//! - Times are microseconds from the profile's origin; `Launch Blaze` starts
//!   before it (a negative `ts`). Every time in the summary is in
//!   milliseconds from the start of `Launch Blaze`, or from the origin when
//!   the profile has none.
//! - Events arrive in completion order: an action's children (its cache
//!   check, sandbox setup, `subprocess.run`) before the action itself, and
//!   the critical path's rows after every action.
//! - "Thread time" adds up durations across threads.
//! - A field is `None` when the events it is computed from are absent,
//!   never a misleading 0.
//!
//! The names the summary reads live in one alias table ([`child_row`]), so a
//! name a version does not write counts nothing rather than something wrong.
//!
//! The critical path's rows name their action only by its description, and
//! carry the thread that recorded them rather than the action's. A step can
//! also start before its action does (Bazel 7 counts the wait for it), so a
//! step is joined to the longest action with the same description that lies
//! inside it, give or take [`JOIN_TOLERANCE_US`] at either end.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Critical-path steps kept, in order; the rest are counted.
pub const MAX_STEPS: usize = 50;
/// Mnemonics kept, by total time.
pub const MAX_MNEMONICS: usize = 15;
/// The mnemonics kept by their sandboxes' overhead, the most first.
pub const MAX_SANDBOX_MNEMONICS: usize = 5;
/// Slowest actions kept.
pub const MAX_SLOWEST: usize = 20;
/// Low-parallelism windows kept, by estimated gain.
pub const MAX_WINDOWS: usize = 5;
/// Actions named per low-parallelism window.
pub const MAX_WINDOW_ACTIONS: usize = 5;
/// Slowest repository fetches kept.
pub const MAX_REPOSITORIES: usize = 10;
/// Repositories whose download time is tracked; past this, a new one's is
/// left out.
const MAX_REPOSITORY_DOWNLOADS: usize = 10_000;
/// Points in the downsampled `action count` series.
pub const SERIES_POINTS: usize = 60;
/// Actions the critical path is joined against; past this many, a step keeps
/// its description and duration only.
pub const MAX_INDEXED_ACTIONS: usize = 1_000_000;
/// The longest actions kept as they stream, for naming those that overlap a
/// low-parallelism window.
const LONGEST_KEPT: usize = 2_000;
/// Children waiting on each thread for the action that encloses them; past
/// this, the oldest is let go.
const MAX_PENDING: usize = 128;
/// Distinct labels and mnemonics interned; past this, an action's label is
/// left out.
const MAX_INTERNED: usize = 1_000_000;
/// Critical-path components, `action count` samples and repository fetches
/// held each, so a pathological profile stays bounded.
const MAX_ROWS: usize = 1_000_000;
/// The longest string the summary keeps, in characters.
const MAX_TEXT: usize = 512;
/// How far a critical-path step and its action may disagree on their bounds.
pub const JOIN_TOLERANCE_US: i64 = 1_000;
/// A sample below this share of the capacity is a low one.
const LOW_SHARE: f64 = 0.9;
/// The shortest low-parallelism window reported.
const MIN_WINDOW_US: i64 = 5_000_000;
/// The smallest estimated gain a low-parallelism window is reported with, in
/// percent of the wall time.
const MIN_GAIN_PCT: f64 = 5.0;
/// Events between two looks at the deadline.
const DEADLINE_EVERY: u64 = 1_024;

/// The largest compressed profile summarized: about 3 GB of JSON at the
/// usual 11:1 ratio.
pub const MAX_BYTES: u64 = 256 << 20;
/// How long a pass may take before it is cut short.
pub const DEADLINE: Duration = Duration::from_secs(10);

/// How to summarize a profile.
#[derive(Debug, Clone)]
pub struct Options {
    /// The build's `--jobs`, the parallelism capacity; the host's cores when
    /// unknown.
    pub jobs: Option<Jobs>,
    /// The cores of the host that ran the build, for
    /// [`Parallelism::host_cores`]: [`this_host_cores`] when the CLI
    /// summarizes a build it ran, else what the caller of
    /// `bazel.profile.read` passes; None leaves them out.
    pub host_cores: Option<u32>,
    /// When to stop reading and summarize what was read
    /// ([`Summary::cut`]); None reads to the end.
    pub deadline: Option<Duration>,
    /// The largest profile file read at all, in bytes on disk.
    pub max_bytes: u64,
    /// Values every kept string is scrubbed of, before it is cut to its most
    /// characters, so a cut never keeps part of one: the run's secrets.
    pub secrets: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            jobs: None,
            host_cores: None,
            deadline: Some(DEADLINE),
            max_bytes: MAX_BYTES,
            secrets: vec![],
        }
    }
}

/// Why a profile could not be summarized. Each names the file.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} is not a regular file")]
    NotRegular(PathBuf),
    #[error(
        "{path} is {size} bytes, over the {max}-byte limit for summarizing a profile; open it in https://ui.perfetto.dev instead"
    )]
    TooLarge { path: PathBuf, size: u64, max: u64 },
    #[error("could not read {0}: {1}")]
    Io(PathBuf, io::Error),
    /// It ends before its events: one that ends among them is summarized
    /// as far as it goes ([`Summary::cut`]).
    #[error("{0} is cut short ({1}): Bazel did not finish writing it")]
    Truncated(PathBuf, String),
    #[error("{0} is not a Bazel JSON trace profile: {1}")]
    NotAProfile(PathBuf, String),
}

/// What a profile says about its build. See the module docs for units.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Summary {
    /// Bazel's version, `otherData.bazel_version` without its `release `.
    pub bazel_version: Option<String>,
    /// The build's id, which is its build event stream's
    /// `BuildStarted.uuid`.
    pub build_id: Option<String>,
    /// When the summary's times start (`Launch Blaze`, or the profile's
    /// origin without it), in milliseconds since the Unix epoch, by the
    /// profile's own clock. None when the profile does not say.
    pub start_epoch_ms: Option<i64>,
    /// Whether the profile was read to its end and Bazel finished it
    /// (`Finishing` is in it).
    pub complete: bool,
    /// Why the pass stopped early: `deadline`, or `truncated` when the file
    /// ends inside its events (a build interrupted or a server that
    /// crashed). None when it did not.
    pub cut: Option<String>,
    /// Whether Bazel merged short events (`--slim_profile`), which makes
    /// the per-action numbers approximate.
    pub slimmed: bool,
    /// Whether actions carry their target's label
    /// (`--experimental_profile_include_target_label`).
    pub has_labels: bool,
    /// From the start of `Launch Blaze` to `Finishing`.
    pub wall_ms: Option<u64>,
    /// Whether analysis and execution interleaved (Skymeld).
    pub skymeld: Option<bool>,
    pub phases: Vec<Phase>,
    /// The actions Bazel ran or checked (`action processing` rows).
    pub actions: Option<u64>,
    pub critical_path: Option<CriticalPath>,
    /// Thread time per category of the work inside actions.
    pub time: Option<ActionTime>,
    /// How actions ran, as the profile alone tells it; the build event
    /// stream's runner counts are the source of truth where there is one.
    pub classified: Option<Classified>,
    pub mnemonics: Vec<Mnemonic>,
    pub remote: Option<Remote>,
    pub sandbox: Option<Sandbox>,
    pub gc: Option<Gc>,
    pub memory: Option<Memory>,
    pub parallelism: Option<Parallelism>,
    pub cpu: Option<Cpu>,
    pub repositories: Option<Repositories>,
    pub slowest: Vec<SlowAction>,
}

/// One phase of the command, from its marker to the next.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Phase {
    pub name: String,
    pub start_ms: i64,
    /// None for the last phase of a profile Bazel did not finish.
    pub ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CriticalPath {
    /// Its components' durations added up, as Bazel reports it.
    pub ms: u64,
    /// Its share of the execution phase.
    pub share_of_execution: Option<f64>,
    /// Its first [`MAX_STEPS`] steps, in order.
    pub steps: Vec<Step>,
    /// The steps past [`MAX_STEPS`].
    pub steps_omitted: u64,
    /// Where its last step ends, those past [`MAX_STEPS`] too.
    pub end_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Step {
    /// The action's description (`Compiling foo.c`).
    pub description: String,
    /// From the action the step was joined to; None when none was.
    pub mnemonic: Option<String>,
    pub label: Option<String>,
    pub ms: u64,
    pub start_ms: i64,
    pub breakdown: Option<Breakdown>,
}

/// Where one action's time went, in thread milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Breakdown {
    pub queue_ms: u32,
    pub cache_check_ms: u32,
    pub download_ms: u32,
    pub upload_ms: u32,
    pub remote_execute_ms: u32,
    pub local_ms: u32,
    /// Sandbox setup, output copies and its deletion.
    pub sandbox_ms: u32,
}

/// Thread milliseconds per category of the work inside actions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionTime {
    pub cache_check_ms: u64,
    pub download_ms: u64,
    pub upload_ms: u64,
    pub queue_ms: u64,
    pub remote_setup_ms: u64,
    pub remote_execute_ms: u64,
    pub local_ms: u64,
    pub sandbox_setup_ms: u64,
    pub sandbox_copy_ms: u64,
    pub sandbox_delete_ms: u64,
    pub resource_wait_ms: u64,
    pub dependency_check_ms: u64,
    pub merkle_tree_ms: u64,
    pub input_mapping_ms: u64,
}

/// Actions by how they ran: executed remotely, run locally, a cache hit
/// (checked or downloaded, never executed), internal (no spawn at all), or
/// none of those.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Classified {
    pub cache_hit: u64,
    pub local: u64,
    pub remote: u64,
    pub internal: u64,
    pub unknown: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mnemonic {
    pub mnemonic: String,
    pub count: u64,
    pub ms: u64,
    pub max_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Remote {
    pub check_ms: u64,
    pub download_ms: u64,
    pub upload_ms: u64,
    pub queue_ms: u64,
    pub execute_ms: u64,
    /// Their share of action thread time: (download + upload) / all.
    pub transfer_share: Option<f64>,
    /// Remote time (check, transfer, queue, execution) on the critical path.
    pub critical_path_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sandbox {
    /// Actions that set up a sandbox.
    pub actions: u64,
    pub setup_ms: u64,
    pub copy_ms: u64,
    pub delete_ms: u64,
    /// Their processes' run time.
    pub run_ms: u64,
    /// (setup + copy + delete) / run.
    pub overhead_ratio: Option<f64>,
    /// The mnemonics whose sandboxes cost most, the first
    /// [`MAX_SANDBOX_MNEMONICS`].
    pub mnemonics: Vec<SandboxMnemonic>,
}

/// One mnemonic's sandboxes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxMnemonic {
    pub mnemonic: String,
    /// Its actions that set up a sandbox.
    pub actions: u64,
    /// Their setup, output copies and deletion, added up.
    pub ms: u64,
    /// Their processes' run time, added up.
    pub run_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Gc {
    pub major_count: u64,
    pub major_ms: u64,
    pub minor_count: u64,
    pub minor_ms: u64,
    /// Major GC's share of the wall time.
    pub major_share: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    pub bazel_peak_mb: Option<f64>,
    pub system_peak_mb: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Parallelism {
    /// The actions Bazel could run at once.
    pub capacity: u32,
    /// Where [`capacity`](Self::capacity) came from: `jobs`, a `--jobs` count
    /// the user chose, or `host_cores`, the host's (`--jobs=auto`,
    /// `HOST_CPUS`, or no `--jobs` the CLI could read).
    pub capacity_from: String,
    /// The cores of the host that ran the build, when the reader knows them
    /// ([`Options::host_cores`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_cores: Option<u32>,
    /// The execution phase the counter is read over: from `Build artifacts`
    /// to the next marker, or under Skymeld from the first action to
    /// `Complete build`.
    pub execution_ms: u64,
    /// The mean of the `action count` counter over the execution phase.
    pub mean_actions: f64,
    /// [`mean_actions`](Self::mean_actions) / capacity.
    pub utilization: f64,
    pub low_windows: Vec<LowWindow>,
    /// The `action count` counter over the execution phase, in
    /// [`SERIES_POINTS`] means.
    pub series: Vec<f64>,
}

/// A stretch of the execution phase that ran well under capacity.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LowWindow {
    pub start_ms: i64,
    pub ms: u64,
    /// The mean number of actions running.
    pub mean_actions: f64,
    /// The share of the wall time the window would save at full capacity.
    pub est_gain_pct: f64,
    /// The actions that ran for most of it, the most first: those that held
    /// it, from the [`LONGEST_KEPT`] longest of the build.
    pub actions: Vec<WindowAction>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowAction {
    pub description: String,
    pub mnemonic: Option<String>,
    pub label: Option<String>,
    pub ms: u64,
    /// When it started, from the summary's origin as the window's
    /// `start_ms` is: before the window's for one already running.
    pub start_ms: i64,
    /// How much of the window it ran for.
    pub overlap_ms: u64,
    /// How much of the window it ran for with no other action beside it:
    /// what splitting it alone can save. Judged against the first
    /// [`MAX_INDEXED_ACTIONS`] actions Bazel wrote, and None for a window
    /// that ends after the start of any it left out, which may run beside
    /// it; a window's actions are among the [`LONGEST_KEPT`] longest.
    pub alone_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cpu {
    /// Bazel's mean CPU use, in cores.
    pub bazel_mean: Option<f64>,
    /// The system's mean CPU use, in cores.
    pub total_mean: Option<f64>,
    pub load_peak: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Repositories {
    pub fetched: u64,
    /// Thread time, the fetches' durations added up.
    pub thread_ms: u64,
    /// Wall time while any fetch ran.
    pub wall_ms: u64,
    pub slowest: Vec<Fetch>,
    /// Wall time while any download a repository rule asked for ran
    /// (`download`, `download_and_extract`): what a repository cache, a
    /// vendored copy or a mirror can save, unlike the rest of a fetch.
    pub download_ms: u64,
    /// The repositories whose downloads took longest, the first
    /// [`MAX_REPOSITORIES`], named as their fetches are (`@@rules_java+`).
    pub slowest_downloads: Vec<Fetch>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fetch {
    pub name: String,
    pub ms: u64,
    /// Whether it is a WORKSPACE repository, not a Bzlmod one: its download
    /// was a `//external:` repository function call's (Bazel 7 and 8). Only
    /// `slowest_downloads` says; a fetch (`slowest`) is never marked.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub workspace: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlowAction {
    pub description: String,
    pub mnemonic: Option<String>,
    pub label: Option<String>,
    /// Its primary output, when it has no label to name it.
    pub out: Option<String>,
    pub ms: u64,
    pub start_ms: i64,
    pub breakdown: Breakdown,
    /// Whether it is one of the critical path's steps.
    pub critical: bool,
}

impl Summary {
    /// The summary with each of `secrets` replaced in every string it holds
    /// (its descriptions, labels, outputs and repository names), as the
    /// build event stream's copies and spans are scrubbed
    /// (`crate::bes::redact`); None when it does not read back so, for the
    /// caller to keep and show nothing rather than an unscrubbed summary.
    pub fn scrubbed(&self, secrets: &[String]) -> Option<Summary> {
        fn walk(v: &mut serde_json::Value, secrets: &[String]) {
            match v {
                serde_json::Value::String(s) => {
                    if let Some(out) = crate::bes::redact::redact_bytes(s.as_bytes(), secrets) {
                        *s = String::from_utf8_lossy(&out).into_owned();
                    }
                }
                serde_json::Value::Array(items) => items.iter_mut().for_each(|v| walk(v, secrets)),
                serde_json::Value::Object(map) => map.values_mut().for_each(|v| walk(v, secrets)),
                _ => {}
            }
        }
        if secrets.iter().all(String::is_empty) {
            return Some(self.clone());
        }
        let mut json = serde_json::to_value(self).ok()?;
        walk(&mut json, secrets);
        serde_json::from_value(json).ok()
    }
}

/// How many actions Bazel may run at once, and whether that is the host's
/// cores (`--jobs=auto`, `HOST_CPUS`, an expression of it) rather than a
/// count the user chose: a parallelism tip says "more cores" for the one
/// and "a larger `--jobs`" for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Jobs {
    pub count: u32,
    pub from_host: bool,
}

impl Jobs {
    /// A count the user chose.
    pub fn count(count: u32) -> Self {
        Self {
            count,
            from_host: false,
        }
    }
}

/// This host's cores, as Bazel counts them for `HOST_CPUS`.
pub fn this_host_cores() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u32)
}

/// The actions a `--jobs` value lets Bazel run at once: a count, or
/// `auto` or `HOST_CPUS`, the host's cores, optionally scaled as Bazel's
/// resource expressions are (`HOST_CPUS*0.5`, `HOST_CPUS-1`), at least 1.
/// None for what it cannot tell, `HOST_RAM` among them: a memory size is no
/// count of jobs.
pub fn jobs_capacity(value: &str) -> Option<Jobs> {
    let value = value.trim();
    if let Ok(n) = value.parse::<u32>() {
        return (n > 0).then_some(Jobs::count(n));
    }
    let cores = || std::thread::available_parallelism().map_or(1.0, |n| n.get() as f64);
    let host = |count: u32| Jobs {
        count,
        from_host: true,
    };
    let rest = match value {
        "auto" | "HOST_CPUS" => return Some(host(cores() as u32)),
        _ => value.strip_prefix("HOST_CPUS")?,
    };
    let (op, by) = rest.split_at_checked(1)?;
    let by: f64 = by.parse().ok().filter(|b: &f64| b.is_finite())?;
    let jobs = match op {
        "*" => cores() * by,
        "-" => cores() - by,
        _ => return None,
    };
    Some(host(jobs.floor().max(1.0) as u32))
}

/// Summarize the profile at `path`. A file over `options.max_bytes`, or one
/// that is not a regular file, is refused before it is read; one that ends
/// inside its events is summarized as far as it goes.
pub fn read(path: &Path, options: &Options) -> Result<Summary, Error> {
    let meta = std::fs::metadata(path).map_err(|e| Error::Io(path.to_path_buf(), e))?;
    if !meta.is_file() {
        return Err(Error::NotRegular(path.to_path_buf()));
    }
    if meta.len() > options.max_bytes {
        return Err(Error::TooLarge {
            path: path.to_path_buf(),
            size: meta.len(),
            max: options.max_bytes,
        });
    }
    let file = std::fs::File::open(path).map_err(|e| Error::Io(path.to_path_buf(), e))?;
    from_reader(file, path, options)
}

/// Summarize a profile read from `reader`, gzipped or plain JSON, as
/// [`read`] does; `name` names it in errors.
pub fn from_reader(reader: impl Read, name: &Path, options: &Options) -> Result<Summary, Error> {
    let mut buffered = BufReader::with_capacity(256 << 10, reader);
    let head = buffered
        .fill_buf()
        .map_err(|e| Error::Io(name.to_path_buf(), e))?;
    if head.is_empty() {
        return Err(Error::NotAProfile(
            name.to_path_buf(),
            "the file is empty".into(),
        ));
    }
    let gzipped = head.starts_with(&[0x1f, 0x8b]);
    let mut summarizer = Summarizer::new(options);
    let result = if gzipped {
        parse(flate2::bufread::GzDecoder::new(buffered), &mut summarizer)
    } else {
        parse(buffered, &mut summarizer)
    };
    match result {
        Ok(()) | Err(Scan::Cut) => {}
        // Ended inside its events: what was read is summarized.
        Err(e) if summarizer.saw_events && e.is_truncation() => summarizer.cut = Some("truncated"),
        Err(e) => return Err(e.into_error(name, gzipped)),
    }
    if !summarizer.saw_events {
        return Err(Error::NotAProfile(
            name.to_path_buf(),
            "it has no traceEvents".into(),
        ));
    }
    Ok(summarizer.finish())
}

/// Why [`parse`] stopped.
#[derive(Debug)]
enum Scan {
    /// The deadline passed.
    Cut,
    /// The input ended inside the profile.
    Eof,
    Io(io::Error),
    /// The input is not a JSON object, or not the shape of a profile.
    Shape(String),
}

impl Scan {
    /// Whether the input ended early: the JSON, or the gzip stream.
    fn is_truncation(&self) -> bool {
        match self {
            Scan::Eof => true,
            Scan::Io(e) => e.kind() == io::ErrorKind::UnexpectedEof,
            _ => false,
        }
    }

    fn into_error(self, name: &Path, gzipped: bool) -> Error {
        let name = name.to_path_buf();
        match self {
            Scan::Cut => unreachable!("a cut pass is summarized"),
            Scan::Eof => Error::Truncated(name, "the JSON ends early".into()),
            Scan::Io(e) => match e.kind() {
                io::ErrorKind::UnexpectedEof => {
                    Error::Truncated(name, "the gzip stream ends early".into())
                }
                io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData if gzipped => {
                    Error::NotAProfile(name, format!("the gzip stream is corrupt: {e}"))
                }
                _ => Error::Io(name, e),
            },
            Scan::Shape(what) if what.is_empty() => {
                let what = if gzipped {
                    "its gzip content is not a JSON object"
                } else {
                    "it is neither gzip nor a JSON object"
                };
                Error::NotAProfile(name, what.into())
            }
            Scan::Shape(what) => Error::NotAProfile(name, what),
        }
    }
}

impl From<io::Error> for Scan {
    fn from(e: io::Error) -> Self {
        Scan::Io(e)
    }
}

/// Fold the profile `reader` holds into `summarizer`.
///
/// The top-level object is walked by hand, and each element of
/// `traceEvents`, once its bytes are found, is handed to serde as a slice of
/// its own: its strings are borrowed from the buffer rather than copied,
/// and nothing of it is held past the fold. The buffer holds one value at a
/// time, plus what was read ahead.
fn parse(reader: impl Read, summarizer: &mut Summarizer) -> Result<(), Scan> {
    let mut s = Scanner {
        reader,
        buf: vec![],
        filled: 0,
        pos: 0,
    };
    if s.peek()? != Some(b'{') {
        return Err(Scan::Shape(String::new()));
    }
    s.pos += 1;
    if s.peek()? == Some(b'}') {
        return Ok(());
    }
    loop {
        let end = s.value_end()?;
        let key: String =
            serde_json::from_slice(&s.buf[s.pos..end]).map_err(|_| Scan::Shape(String::new()))?;
        s.pos = end;
        s.expect(b':')?;
        match key.as_str() {
            "traceEvents" => events(&mut s, summarizer)?,
            "otherData" => {
                let end = s.value_end()?;
                summarizer.other = serde_json::from_slice(&s.buf[s.pos..end])
                    .map_err(|e| Scan::Shape(format!("its otherData does not read: {e}")))?;
                s.pos = end;
            }
            _ => s.pos = s.value_end()?,
        }
        match s.peek()? {
            Some(b',') => s.pos += 1,
            Some(b'}') => return Ok(()),
            None => return Err(Scan::Eof),
            Some(_) => return Err(Scan::Shape(String::new())),
        }
    }
}

/// Fold the elements of the `traceEvents` array the scanner is at.
fn events(s: &mut Scanner<impl Read>, summarizer: &mut Summarizer) -> Result<(), Scan> {
    s.expect(b'[')?;
    summarizer.saw_events = true;
    if s.peek()? == Some(b']') {
        s.pos += 1;
        return Ok(());
    }
    let mut n: u64 = 0;
    loop {
        let end = s.value_end()?;
        let event: RawEvent = serde_json::from_slice(&s.buf[s.pos..end])
            .map_err(|e| Scan::Shape(format!("event {n} does not read as a trace event: {e}")))?;
        summarizer.event(event);
        s.pos = end;
        n += 1;
        if n.is_multiple_of(DEADLINE_EVERY)
            && summarizer.deadline.is_some_and(|d| Instant::now() >= d)
        {
            summarizer.cut = Some("deadline");
            return Err(Scan::Cut);
        }
        match s.peek()? {
            Some(b',') => s.pos += 1,
            Some(b']') => {
                s.pos += 1;
                return Ok(());
            }
            None => return Err(Scan::Eof),
            Some(_) => {
                return Err(Scan::Shape(format!(
                    "traceEvents is not a list of objects after event {n}"
                )));
            }
        }
    }
}

/// A read-ahead buffer over the profile's bytes, how much of it is read,
/// and where in it the walk is.
struct Scanner<R> {
    reader: R,
    buf: Vec<u8>,
    filled: usize,
    pos: usize,
}

/// How much [`Scanner::fill`] reads at a time.
const READ_CHUNK: usize = 256 << 10;

impl<R: Read> Scanner<R> {
    /// Read more, first dropping what the walk is past. False at the end.
    /// The buffer's bytes past `filled` are spare room, zeroed only when it
    /// grows.
    fn fill(&mut self) -> Result<bool, Scan> {
        if self.pos > 0 {
            self.buf.copy_within(self.pos..self.filled, 0);
            self.filled -= self.pos;
            self.pos = 0;
        }
        if self.buf.len() - self.filled < READ_CHUNK {
            self.buf.resize(self.filled + READ_CHUNK, 0);
        }
        let n = loop {
            match self.reader.read(&mut self.buf[self.filled..]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                other => break other?,
            }
        };
        self.filled += n;
        Ok(n > 0)
    }

    /// The next byte past whitespace, without taking it; None at the end.
    fn peek(&mut self) -> Result<Option<u8>, Scan> {
        loop {
            while let Some(b) = self.buf[..self.filled].get(self.pos) {
                if !b.is_ascii_whitespace() {
                    return Ok(Some(*b));
                }
                self.pos += 1;
            }
            if !self.fill()? {
                return Ok(None);
            }
        }
    }

    fn expect(&mut self, want: u8) -> Result<(), Scan> {
        match self.peek()? {
            Some(b) if b == want => {
                self.pos += 1;
                Ok(())
            }
            Some(_) => Err(Scan::Shape(String::new())),
            None => Err(Scan::Eof),
        }
    }

    /// Where the JSON value the walk is at ends, once the buffer holds all
    /// of it: an object or array to its closing bracket, a string to its
    /// closing quote, a number or literal to the byte after it.
    ///
    /// Only the value's own kind of bracket is counted: the other kind nests
    /// inside it balanced, outside strings, so it cannot end the value.
    /// That lets the scan jump between quotes and brackets with `memchr`
    /// rather than look at every byte.
    fn value_end(&mut self) -> Result<usize, Scan> {
        let first = self.peek()?.ok_or(Scan::Eof)?;
        let (open, close) = match first {
            b'{' => (b'{', b'}'),
            b'[' => (b'[', b']'),
            b'"' => (b'"', b'"'),
            _ => return self.scalar_end(),
        };
        let (mut depth, mut in_string) = (0u32, false);
        let mut off = 0;
        loop {
            let bytes = &self.buf[self.pos..self.filled];
            while off < bytes.len() {
                if in_string {
                    let Some(i) = memchr::memchr2(b'"', b'\\', &bytes[off..]) else {
                        off = bytes.len();
                        break;
                    };
                    if bytes[off + i] == b'\\' {
                        // The escaped byte may be in the next read.
                        if off + i + 1 >= bytes.len() {
                            off += i;
                            break;
                        }
                        off += i + 2;
                        continue;
                    }
                    off += i + 1;
                    in_string = false;
                    if first == b'"' {
                        return Ok(self.pos + off);
                    }
                    continue;
                }
                let Some(i) = memchr::memchr3(b'"', open, close, &bytes[off..]) else {
                    off = bytes.len();
                    break;
                };
                let b = bytes[off + i];
                off += i + 1;
                if b == b'"' {
                    in_string = true;
                } else if b == open {
                    depth += 1;
                } else {
                    depth = depth.checked_sub(1).ok_or(Scan::Shape(String::new()))?;
                    if depth == 0 {
                        return Ok(self.pos + off);
                    }
                }
            }
            if !self.fill()? {
                return Err(Scan::Eof);
            }
        }
    }

    /// Where the number or literal the walk is at ends.
    fn scalar_end(&mut self) -> Result<usize, Scan> {
        let mut off = 0;
        loop {
            let bytes = &self.buf[self.pos..self.filled];
            if let Some(i) = bytes[off..]
                .iter()
                .position(|b| matches!(b, b',' | b'}' | b']') || b.is_ascii_whitespace())
            {
                return Ok(self.pos + off + i);
            }
            off = bytes.len();
            if !self.fill()? {
                return Ok(self.pos + off);
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct OtherData {
    bazel_version: Option<String>,
    build_id: Option<String>,
    /// When the profile's origin was, in milliseconds since the Unix epoch
    /// (Bazel 8 and later).
    profile_start_ts: Option<i64>,
    /// The same as RFC 3339, to the microsecond (Bazel 7 has no
    /// `profile_start_ts`, and its `profile_finish_ts` is to the second).
    date: Option<String>,
}

impl OtherData {
    /// The profile's origin in milliseconds since the Unix epoch, as Bazel
    /// wrote it: `profile_start_ts`, else `date`.
    fn origin_epoch_ms(&self) -> Option<i64> {
        self.profile_start_ts.or_else(|| {
            let date = chrono::DateTime::parse_from_rfc3339(self.date.as_deref()?).ok()?;
            Some(date.timestamp_millis())
        })
    }
}

#[derive(Debug, Deserialize)]
struct RawEvent<'a> {
    ph: Option<char>,
    #[serde(borrow)]
    cat: Option<Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    ts: Option<f64>,
    dur: Option<f64>,
    tid: Option<i64>,
    #[serde(borrow)]
    out: Option<Cow<'a, str>>,
    #[serde(borrow)]
    args: Option<Args<'a>>,
}

/// The `args` the summary reads: an action's, and the counters' series.
#[derive(Debug, Default, Deserialize)]
struct Args<'a> {
    #[serde(borrow)]
    mnemonic: Option<Cow<'a, str>>,
    #[serde(borrow)]
    target: Option<Cow<'a, str>>,
    action: Option<f64>,
    memory: Option<f64>,
    #[serde(rename = "system memory")]
    system_memory: Option<f64>,
    cpu: Option<f64>,
    #[serde(rename = "system cpu")]
    system_cpu: Option<f64>,
    load: Option<f64>,
}

/// The categories of work inside an action, as [`ActionTime`] names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Category {
    CacheCheck,
    Download,
    Upload,
    Queue,
    RemoteSetup,
    RemoteExecute,
    Local,
    SandboxSetup,
    SandboxCopy,
    SandboxDelete,
    ResourceWait,
    DependencyCheck,
    MerkleTree,
    InputMapping,
}

const CATEGORIES: usize = 14;

/// The alias table: the category a row inside an action counts toward, by
/// its `cat` or, for a `general information` row, its name, for every
/// version from 7 to 10.0. An inner row (the second field true) is one that
/// can sit inside an outer row of the same category, as `Remote.download`
/// sits inside `remote output download` and `subprocess.run` inside
/// `local action execution`; it counts only where no outer row encloses it.
fn child_row(cat: &str, name: &str) -> Option<(Category, bool)> {
    use Category::*;
    let by_cat = match cat {
        "remote action cache check" => Some((CacheCheck, false)),
        "remote output download" => Some((Download, false)),
        "Remote execution upload time" => Some((Upload, false)),
        "Remote execution queuing time" => Some((Queue, false)),
        "Remote execution setup" => Some((RemoteSetup, false)),
        "remote action execution" => Some((RemoteExecute, false)),
        "local action execution" => Some((Local, false)),
        // Waiting for the CPU and memory an action reserves; the category
        // holds other locks too, such as rewinding's.
        "action resource lock" if name.starts_with("Acquiring resources") => {
            Some((ResourceWait, false))
        }
        "action dependency checking" => Some((DependencyCheck, false)),
        _ => None,
    };
    by_cat.or(match name {
        "Remote.download" => Some((Download, true)),
        "subprocess.run" => Some((Local, true)),
        // 10.0's names, and the 7 to 9.3 rows they enclose.
        "Sandbox setup" => Some((SandboxSetup, false)),
        "sandbox.createFileSystem" => Some((SandboxSetup, true)),
        "Sandbox copying outputs" => Some((SandboxCopy, false)),
        "sandbox.copyOutputs" => Some((SandboxCopy, true)),
        "sandbox.delete" => Some((SandboxDelete, false)),
        "MerkleTreeComputer.buildForSpawn" => Some((MerkleTree, false)),
        "AbstractSpawnStrategy.getInputMapping" => Some((InputMapping, false)),
        _ => None,
    })
}

/// The names of Bazel's phase markers: each phase runs from its marker to
/// the next.
const SKYMELD_PHASE: &str = "Load, analyze dependencies and build artifacts";
const EXECUTION_PHASE: &str = "Build artifacts";
const COMPLETE_PHASE: &str = "Complete build";
const LAUNCH: &str = "Launch Blaze";
const FINISHING: &str = "Finishing";

/// A row inside an action, waiting on its thread for the action.
#[derive(Debug, Clone, Copy)]
struct Child {
    category: Category,
    inner: bool,
    ts: i64,
    end: i64,
}

/// One action, as the critical path is joined against it: 64 bytes.
#[derive(Debug, Clone, Copy)]
struct Indexed {
    key: u64,
    ts: i64,
    dur: i64,
    mnemonic: u32,
    label: u32,
    breakdown: Breakdown,
}

/// An action kept whole: one of the slowest, or of the longest for the
/// low-parallelism windows.
#[derive(Debug, Clone)]
struct Kept {
    dur: i64,
    ts: i64,
    key: u64,
    description: String,
    mnemonic: u32,
    label: u32,
    out: Option<String>,
    breakdown: Breakdown,
}

impl PartialEq for Kept {
    fn eq(&self, other: &Self) -> bool {
        (self.dur, self.ts, self.key) == (other.dur, other.ts, other.key)
    }
}
impl Eq for Kept {}
impl PartialOrd for Kept {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Kept {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.dur, self.ts, self.key).cmp(&(other.dur, other.ts, other.key))
    }
}

/// Strings many actions share (mnemonics, labels), each held once.
#[derive(Default)]
struct Interner {
    ids: HashMap<String, u32>,
    names: Vec<String>,
}

const NONE: u32 = u32::MAX;

impl Interner {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(id) = self.ids.get(s) {
            return *id;
        }
        if self.names.len() >= MAX_INTERNED {
            return NONE;
        }
        let id = self.names.len() as u32;
        self.names.push(s.to_string());
        self.ids.insert(s.to_string(), id);
        id
    }

    fn get(&self, id: u32) -> Option<&str> {
        self.names.get(id as usize).map(String::as_str)
    }
}

/// Keeps the `n` largest of what it is offered.
struct TopN<T: Ord> {
    n: usize,
    heap: BinaryHeap<Reverse<T>>,
}

impl<T: Ord> TopN<T> {
    fn new(n: usize) -> Self {
        Self {
            n,
            heap: BinaryHeap::with_capacity(n + 1),
        }
    }

    /// Whether something ranking `probe` would be kept, so a caller can skip
    /// building what it would offer.
    fn admits(&self, probe: impl FnOnce(&T) -> bool) -> bool {
        self.heap.len() < self.n || self.heap.peek().is_some_and(|Reverse(min)| probe(min))
    }

    fn offer(&mut self, item: T) {
        self.heap.push(Reverse(item));
        if self.heap.len() > self.n {
            self.heap.pop();
        }
    }

    /// Largest first.
    fn into_sorted(self) -> Vec<T> {
        let mut v: Vec<T> = self.heap.into_iter().map(|Reverse(t)| t).collect();
        v.sort_by(|a, b| b.cmp(a));
        v
    }
}

#[derive(Default, Clone, Copy)]
struct Stat {
    count: u64,
    total: i64,
    max: i64,
    /// Its sandboxed actions, and their sandboxes' setup, copies and
    /// deletion.
    sandboxed: u64,
    sandbox: i64,
    sandbox_run: i64,
}

#[derive(Default)]
struct Mean {
    sum: f64,
    n: u64,
}

impl Mean {
    fn add(&mut self, v: f64) {
        self.sum += v;
        self.n += 1;
    }

    fn get(&self) -> Option<f64> {
        (self.n > 0).then(|| self.sum / self.n as f64)
    }
}

fn peak(slot: &mut Option<f64>, v: f64) {
    if slot.is_none_or(|p| v > p) {
        *slot = Some(v);
    }
}

/// The fold over the event stream; [`Summarizer::finish`] does what needs
/// the rows that come last.
struct Summarizer {
    jobs: Option<Jobs>,
    host_cores: Option<u32>,
    /// [`Options::secrets`].
    secrets: Vec<String>,
    deadline: Option<Instant>,
    /// Why the pass stopped early, as [`Summary::cut`] says it.
    cut: Option<&'static str>,
    saw_events: bool,
    other: OtherData,

    launch: Option<(i64, i64)>,
    markers: Vec<(String, i64)>,
    finishing: Option<i64>,
    first_action: Option<i64>,

    slimmed: bool,
    has_labels: bool,
    actions: u64,
    strings: Interner,
    pending: HashMap<i64, VecDeque<Child>>,
    time: [i64; CATEGORIES],
    classified: Classified,
    mnemonics: HashMap<u32, Stat>,
    sandbox_actions: u64,
    sandbox_run: i64,
    index: Vec<Indexed>,
    /// The most actions indexed, [`MAX_INDEXED_ACTIONS`] but in tests, and
    /// the earliest start of an action the full index left out: Bazel
    /// writes an action when it ends, so one left out may have started
    /// long before the index filled.
    max_indexed: usize,
    unindexed_from: Option<i64>,
    slowest: TopN<Kept>,
    longest: TopN<Kept>,

    critical: Vec<(String, i64, i64)>,
    /// Where the critical path's last component ends, over every one of
    /// them, the steps past [`MAX_STEPS`] too.
    critical_end: Option<i64>,
    critical_total: i64,
    critical_count: u64,

    action_samples: Vec<(i64, f64)>,
    bazel_cpu: Mean,
    total_cpu: Mean,
    load_peak: Option<f64>,
    bazel_memory: Option<f64>,
    system_memory: Option<f64>,

    gc: [Stat; 2],

    fetches: Vec<(i64, i64)>,
    fetch_total: i64,
    fetch_count: u64,
    slowest_fetches: TopN<(i64, String)>,
    /// Repository downloads: every one's span (for their wall time), those
    /// not yet claimed by the repository function call around them on their
    /// thread, and each repository's claimed time.
    downloads: Vec<(i64, i64)>,
    pending_downloads: HashMap<i64, Vec<(i64, i64)>>,
    repository_downloads: HashMap<String, i64>,
}

fn description_key(description: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    description.hash(&mut h);
    h.finish()
}

fn us(v: Option<f64>) -> Option<i64> {
    v.filter(|v| v.is_finite()).map(|v| v.round() as i64)
}

fn ms(us: i64) -> u64 {
    (us.max(0) as u64 + 500) / 1_000
}

fn ms_u32(us: i64) -> u32 {
    ms(us).min(u32::MAX as u64) as u32
}

/// Milliseconds from `origin` to `ts`, both in microseconds.
fn since(origin: i64, ts: i64) -> i64 {
    (ts - origin).div_euclid(1_000)
}

fn round3(v: f64) -> f64 {
    (v * 1_000.0).round() / 1_000.0
}

/// `s` with the credentials of any URL in it hidden as the history hides
/// them and each of `secrets` replaced, then held to [`MAX_TEXT`]
/// characters: hidden first, so a cut that splits a URL's login or a secret
/// cannot keep part of it.
fn kept_text(s: &str, secrets: &[String]) -> String {
    let s = crate::bes::redact::redact_url_creds(s);
    let s = match crate::bes::redact::redact_bytes(s.as_bytes(), secrets) {
        Some(out) => String::from_utf8_lossy(&out).into_owned(),
        None => s.into_owned(),
    };
    match s.char_indices().nth(MAX_TEXT) {
        Some((i, _)) => s[..i].to_string(),
        None => s,
    }
}

/// Whether `name` is a slim profile's merged row: `12x subprocess.run`, or
/// Bazel 6's `merged 12 events`.
fn merged_row(name: &str) -> bool {
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    (digits > 0 && name[digits..].starts_with("x "))
        || (name.starts_with("merged ") && name.ends_with(" events"))
}

impl Summarizer {
    fn new(options: &Options) -> Self {
        Self {
            jobs: options.jobs,
            host_cores: options.host_cores,
            secrets: options.secrets.clone(),
            deadline: options.deadline.map(|d| Instant::now() + d),
            cut: None,
            saw_events: false,
            other: OtherData::default(),
            launch: None,
            markers: vec![],
            finishing: None,
            first_action: None,
            slimmed: false,
            has_labels: false,
            actions: 0,
            strings: Interner::default(),
            pending: HashMap::new(),
            time: [0; CATEGORIES],
            classified: Classified::default(),
            mnemonics: HashMap::new(),
            sandbox_actions: 0,
            sandbox_run: 0,
            index: vec![],
            max_indexed: MAX_INDEXED_ACTIONS,
            unindexed_from: None,
            slowest: TopN::new(MAX_SLOWEST),
            longest: TopN::new(LONGEST_KEPT),
            critical: vec![],
            critical_end: None,
            critical_total: 0,
            critical_count: 0,
            action_samples: vec![],
            bazel_cpu: Mean::default(),
            total_cpu: Mean::default(),
            load_peak: None,
            bazel_memory: None,
            system_memory: None,
            gc: [Stat::default(); 2],
            fetches: vec![],
            fetch_total: 0,
            fetch_count: 0,
            slowest_fetches: TopN::new(MAX_REPOSITORIES),
            downloads: vec![],
            pending_downloads: HashMap::new(),
            repository_downloads: HashMap::new(),
        }
    }

    fn event(&mut self, e: RawEvent) {
        let cat = e.cat.as_deref().unwrap_or("");
        let name = e.name.as_deref().unwrap_or("");
        let Some(ts) = us(e.ts) else {
            return;
        };
        match e.ph {
            Some('X') => {
                let dur = us(e.dur).unwrap_or(0).max(0);
                self.complete_event(&e, cat, name, ts, dur);
            }
            Some('i') | Some('I') => match cat {
                "build phase marker" => {
                    if self.markers.len() < MAX_ROWS {
                        self.markers.push((name.to_string(), ts));
                    }
                }
                "general information" if name == FINISHING => self.finishing = Some(ts),
                _ => {}
            },
            Some('C') => {
                let Some(args) = &e.args else {
                    return;
                };
                match name {
                    // Bazel writes `{}` when no action is running.
                    "action count" => {
                        if self.action_samples.len() < MAX_ROWS {
                            self.action_samples.push((ts, args.action.unwrap_or(0.0)));
                        }
                    }
                    "CPU usage (Bazel)" => args.cpu.into_iter().for_each(|v| self.bazel_cpu.add(v)),
                    "CPU usage (total)" => args
                        .system_cpu
                        .into_iter()
                        .for_each(|v| self.total_cpu.add(v)),
                    "System load average" => args
                        .load
                        .into_iter()
                        .for_each(|v| peak(&mut self.load_peak, v)),
                    "Memory usage (Bazel)" => args
                        .memory
                        .into_iter()
                        .for_each(|v| peak(&mut self.bazel_memory, v)),
                    "Memory usage (total)" => args
                        .system_memory
                        .into_iter()
                        .for_each(|v| peak(&mut self.system_memory, v)),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn complete_event(&mut self, e: &RawEvent, cat: &str, name: &str, ts: i64, dur: i64) {
        match cat {
            "action processing" => return self.action(e, name, ts, dur),
            "critical path component" => {
                self.critical_total += dur;
                self.critical_count += 1;
                self.critical_end = self.critical_end.max(Some(ts + dur));
                if self.critical.len() < MAX_ROWS {
                    let description = name
                        .strip_prefix("action '")
                        .and_then(|d| d.strip_suffix('\''))
                        .unwrap_or(name);
                    self.critical.push((description.to_string(), ts, dur));
                }
                return;
            }
            "build phase marker" if name == LAUNCH => {
                self.launch = Some((ts, dur));
                return;
            }
            "gc notification" => {
                let slot = match name {
                    "major GC" => 0,
                    "minor GC" => 1,
                    _ => return,
                };
                let stat = &mut self.gc[slot];
                stat.count += 1;
                stat.total += dur;
                return;
            }
            "Starlark builtin function call"
                if name == "download" || name == "download_and_extract" =>
            {
                if self.downloads.len() < MAX_ROWS {
                    self.downloads.push((ts, ts + dur));
                }
                if let Some(tid) = e.tid {
                    let pending = self.pending_downloads.entry(tid).or_default();
                    if pending.len() < MAX_PENDING {
                        pending.push((ts, ts + dur));
                    }
                }
                return;
            }
            // A repository rule's call, around its downloads on its thread
            // (they complete first); a `local:` one is a command it ran.
            "Starlark repository function call" => {
                let Some(pending) = e.tid.and_then(|tid| self.pending_downloads.get_mut(&tid))
                else {
                    return;
                };
                let end = ts + dur;
                let mut claimed = 0;
                pending.retain(|(s, f)| {
                    let inside = *s >= ts - JOIN_TOLERANCE_US && *f <= end + JOIN_TOLERANCE_US;
                    if inside {
                        claimed += f - s;
                    }
                    !inside
                });
                if pending.is_empty()
                    && let Some(tid) = e.tid
                {
                    self.pending_downloads.remove(&tid);
                }
                if claimed > 0
                    && (self.repository_downloads.len() < MAX_REPOSITORY_DOWNLOADS
                        || self.repository_downloads.contains_key(name))
                {
                    *self
                        .repository_downloads
                        .entry(name.to_string())
                        .or_default() += claimed;
                }
                return;
            }
            "Fetching repository" => {
                self.fetch_count += 1;
                self.fetch_total += dur;
                if self.fetches.len() < MAX_ROWS {
                    self.fetches.push((ts, ts + dur));
                }
                if self.slowest_fetches.admits(|(min, _)| dur > *min) {
                    let kept = kept_text(name, &self.secrets);
                    self.slowest_fetches.offer((dur, kept));
                }
                return;
            }
            _ => {}
        }
        if !self.slimmed && merged_row(name) {
            self.slimmed = true;
        }
        if let (Some((category, inner)), Some(tid)) = (child_row(cat, name), e.tid) {
            let pending = self.pending.entry(tid).or_default();
            if pending.len() >= MAX_PENDING {
                pending.pop_front();
            }
            pending.push_back(Child {
                category,
                inner,
                ts,
                end: ts + dur,
            });
        }
    }

    /// The children on the action's thread that lie inside it, taken off
    /// the thread's pending list, as thread time per category.
    fn claim(&mut self, tid: Option<i64>, ts: i64, end: i64) -> [i64; CATEGORIES] {
        let mut out = [0; CATEGORIES];
        let Some(pending) = tid.and_then(|tid| self.pending.get_mut(&tid)) else {
            return out;
        };
        let mut claimed: Vec<Child> = vec![];
        pending.retain(|c| {
            let inside = c.ts >= ts - JOIN_TOLERANCE_US && c.end <= end + JOIN_TOLERANCE_US;
            if inside {
                claimed.push(*c);
            }
            !inside
        });
        for c in &claimed {
            if c.inner
                && claimed
                    .iter()
                    .any(|o| !o.inner && o.category == c.category && o.ts <= c.ts && o.end >= c.end)
            {
                continue;
            }
            // The `local` strategy waits for resources inside its execution
            // row, the sandboxed ones before their process: a process's
            // time is without the wait.
            let waited: i64 = match c.category {
                Category::Local => claimed
                    .iter()
                    .filter(|o| {
                        o.category == Category::ResourceWait && o.ts >= c.ts && o.end <= c.end
                    })
                    .map(|o| o.end - o.ts)
                    .sum(),
                _ => 0,
            };
            out[c.category as usize] += (c.end - c.ts - waited).max(0);
        }
        out
    }

    fn action(&mut self, e: &RawEvent, name: &str, ts: i64, dur: i64) {
        use Category::*;
        self.actions += 1;
        self.first_action = Some(self.first_action.map_or(ts, |f| f.min(ts)));
        let parts = self.claim(e.tid, ts, ts + dur);
        for (total, part) in self.time.iter_mut().zip(parts) {
            *total += part;
        }
        let at = |c: Category| parts[c as usize];
        let breakdown = Breakdown {
            queue_ms: ms_u32(at(Queue)),
            cache_check_ms: ms_u32(at(CacheCheck)),
            download_ms: ms_u32(at(Download)),
            upload_ms: ms_u32(at(Upload)),
            remote_execute_ms: ms_u32(at(RemoteExecute)),
            local_ms: ms_u32(at(Local)),
            sandbox_ms: ms_u32(at(SandboxSetup) + at(SandboxCopy) + at(SandboxDelete)),
        };
        let class = &mut self.classified;
        if at(RemoteExecute) > 0 {
            class.remote += 1;
        } else if at(Local) > 0 {
            class.local += 1;
        } else if at(Download) > 0 || at(CacheCheck) > 0 {
            class.cache_hit += 1;
        } else if parts.iter().all(|p| *p == 0) {
            class.internal += 1;
        } else {
            class.unknown += 1;
        }
        if at(SandboxSetup) > 0 {
            self.sandbox_actions += 1;
            self.sandbox_run += at(Local);
        }

        let args = e.args.as_ref();
        let mnemonic = args
            .and_then(|a| a.mnemonic.as_deref())
            .map_or(NONE, |m| self.strings.intern(m));
        let label = match args.and_then(|a| a.target.as_deref()) {
            Some(target) => {
                self.has_labels = true;
                self.strings.intern(target)
            }
            None => NONE,
        };
        if mnemonic != NONE {
            let stat = self.mnemonics.entry(mnemonic).or_default();
            stat.count += 1;
            stat.total += dur;
            stat.max = stat.max.max(dur);
            if at(SandboxSetup) > 0 {
                stat.sandboxed += 1;
                stat.sandbox += at(SandboxSetup) + at(SandboxCopy) + at(SandboxDelete);
                stat.sandbox_run += at(Local);
            }
        }
        let key = description_key(name);
        if self.index.len() < self.max_indexed {
            self.index.push(Indexed {
                key,
                ts,
                dur,
                mnemonic,
                label,
                breakdown,
            });
        } else {
            self.unindexed_from = Some(self.unindexed_from.map_or(ts, |from| from.min(ts)));
        }
        let secrets = &self.secrets;
        let kept = |out: Option<&str>| Kept {
            dur,
            ts,
            key,
            description: kept_text(name, secrets),
            mnemonic,
            label,
            out: out.map(|o| kept_text(o, secrets)),
            breakdown,
        };
        let rank = |min: &Kept| (dur, ts, key) > (min.dur, min.ts, min.key);
        if self.slowest.admits(rank) {
            self.slowest.offer(kept(e.out.as_deref()));
        }
        if self.longest.admits(rank) {
            self.longest.offer(kept(None));
        }
    }

    fn string(&self, id: u32) -> Option<String> {
        (id != NONE)
            .then(|| self.strings.get(id).map(|s| kept_text(s, &self.secrets)))
            .flatten()
    }

    fn finish(mut self) -> Summary {
        self.markers.sort_by_key(|(_, ts)| *ts);
        let origin = self
            .launch
            .map(|(ts, _)| ts)
            .or_else(|| self.markers.first().map(|(_, ts)| *ts))
            .unwrap_or(0);
        let at = |ts: i64| since(origin, ts);
        let wall = self.finishing.map(|f| f - origin);

        let mut phases = vec![];
        if let Some((_, dur)) = self.launch {
            phases.push(Phase {
                name: LAUNCH.into(),
                start_ms: 0,
                ms: Some(ms(dur)),
            });
        }
        for (i, (name, ts)) in self.markers.iter().enumerate() {
            let end = self.markers.get(i + 1).map(|(_, t)| *t).or(self.finishing);
            phases.push(Phase {
                name: name.clone(),
                start_ms: at(*ts),
                ms: end.map(|end| ms(end - ts)),
            });
        }
        let skymeld = (!self.markers.is_empty())
            .then(|| self.markers.iter().any(|(n, _)| n == SKYMELD_PHASE));
        let execution = self.execution_window();

        let critical_path = self.critical_path(origin, execution);
        let on_path: Vec<(u64, i64)> = critical_path
            .as_ref()
            .map(|(_, joined)| joined.clone())
            .unwrap_or_default();
        let critical_breakdowns: Vec<Breakdown> = critical_path
            .as_ref()
            .map(|(cp, _)| cp.steps.iter().filter_map(|s| s.breakdown).collect())
            .unwrap_or_default();
        let critical_path = critical_path.map(|(cp, _)| cp);

        let time = (self.actions > 0).then(|| self.action_time());
        let remote = self.remote(&critical_breakdowns, critical_path.is_some());
        let sandbox = (self.sandbox_actions > 0).then(|| {
            let t = |c: Category| self.time[c as usize];
            let (setup, copy, delete) = (
                t(Category::SandboxSetup),
                t(Category::SandboxCopy),
                t(Category::SandboxDelete),
            );
            Sandbox {
                actions: self.sandbox_actions,
                setup_ms: ms(setup),
                copy_ms: ms(copy),
                delete_ms: ms(delete),
                run_ms: ms(self.sandbox_run),
                overhead_ratio: (self.sandbox_run > 0)
                    .then(|| round3((setup + copy + delete) as f64 / self.sandbox_run as f64)),
                mnemonics: self.sandbox_mnemonics(),
            }
        });

        let gc = (self.gc[0].count + self.gc[1].count > 0).then(|| Gc {
            major_count: self.gc[0].count,
            major_ms: ms(self.gc[0].total),
            minor_count: self.gc[1].count,
            minor_ms: ms(self.gc[1].total),
            major_share: wall
                .filter(|w| *w > 0)
                .map(|w| round3(self.gc[0].total as f64 / w as f64)),
        });
        let memory =
            (self.bazel_memory.is_some() || self.system_memory.is_some()).then(|| Memory {
                bazel_peak_mb: self.bazel_memory.map(round3),
                system_peak_mb: self.system_memory.map(round3),
            });
        let cpu =
            (self.bazel_cpu.n + self.total_cpu.n > 0 || self.load_peak.is_some()).then(|| Cpu {
                bazel_mean: self.bazel_cpu.get().map(round3),
                total_mean: self.total_cpu.get().map(round3),
                load_peak: self.load_peak.map(round3),
            });
        let parallelism = self.parallelism(origin, execution, wall);
        let repositories = self.repositories();

        let mut mnemonics: Vec<(u32, Stat)> =
            self.mnemonics.iter().map(|(k, v)| (*k, *v)).collect();
        mnemonics.sort_by(|a, b| b.1.total.cmp(&a.1.total).then(a.0.cmp(&b.0)));
        let mnemonics = mnemonics
            .into_iter()
            .take(MAX_MNEMONICS)
            .map(|(id, stat)| Mnemonic {
                mnemonic: self.string(id).unwrap_or_default(),
                count: stat.count,
                ms: ms(stat.total),
                max_ms: ms(stat.max),
            })
            .collect();

        let slowest = std::mem::replace(&mut self.slowest, TopN::new(0))
            .into_sorted()
            .into_iter()
            .map(|k| {
                let label = self.string(k.label);
                SlowAction {
                    critical: on_path.contains(&(k.key, k.ts)),
                    mnemonic: self.string(k.mnemonic),
                    // The label names what it built; its output stands in only
                    // without one.
                    out: k.out.filter(|_| label.is_none()),
                    label,
                    description: k.description,
                    ms: ms(k.dur),
                    start_ms: at(k.ts),
                    breakdown: k.breakdown,
                }
            })
            .collect();

        Summary {
            bazel_version: self
                .other
                .bazel_version
                .as_deref()
                .map(|v| v.strip_prefix("release ").unwrap_or(v).to_string()),
            build_id: self.other.build_id.clone(),
            start_epoch_ms: self
                .other
                .origin_epoch_ms()
                .map(|epoch| epoch + origin.div_euclid(1_000)),
            complete: self.cut.is_none() && self.finishing.is_some(),
            cut: self.cut.map(str::to_string),
            slimmed: self.slimmed,
            has_labels: self.has_labels,
            wall_ms: wall.map(ms),
            skymeld,
            phases,
            actions: (self.actions > 0).then_some(self.actions),
            critical_path,
            time,
            classified: (self.actions > 0).then(|| self.classified.clone()),
            mnemonics,
            remote,
            sandbox,
            gc,
            memory,
            parallelism,
            cpu,
            repositories,
            slowest,
        }
    }

    /// The execution phase's bounds: `Build artifacts` to the next marker,
    /// or under Skymeld, from the first action to `Complete build`.
    fn execution_window(&self) -> Option<(i64, i64)> {
        let find = |name: &str| self.markers.iter().position(|(n, _)| n == name);
        let end_after = |i: usize| self.markers.get(i + 1).map(|(_, t)| *t).or(self.finishing);
        if let Some(i) = find(EXECUTION_PHASE) {
            return end_after(i).map(|end| (self.markers[i].1, end));
        }
        let i = find(SKYMELD_PHASE)?;
        let start = self.first_action.unwrap_or(self.markers[i].1);
        let end = find(COMPLETE_PHASE)
            .map(|c| self.markers[c].1)
            .or(self.finishing)?;
        (end > start).then_some((start, end))
    }

    /// The critical path, and the (description key, start) of each action a
    /// step was joined to.
    fn critical_path(
        &mut self,
        origin: i64,
        execution: Option<(i64, i64)>,
    ) -> Option<(CriticalPath, Vec<(u64, i64)>)> {
        if self.critical_count == 0 {
            return None;
        }
        self.critical.sort_by_key(|(_, ts, _)| *ts);
        self.index.sort_unstable_by_key(|a| (a.key, a.ts));
        let mut joined = vec![];
        let mut steps = vec![];
        for (description, ts, dur) in self.critical.iter().take(MAX_STEPS) {
            let key = description_key(description);
            let first = self.index.partition_point(|a| a.key < key);
            let action = self.index[first..]
                .iter()
                .take_while(|a| a.key == key)
                .filter(|a| {
                    a.ts >= ts - JOIN_TOLERANCE_US && a.ts + a.dur <= ts + dur + JOIN_TOLERANCE_US
                })
                .max_by_key(|a| a.dur);
            if let Some(a) = action {
                joined.push((a.key, a.ts));
            }
            steps.push(Step {
                description: kept_text(description, &self.secrets),
                mnemonic: action.and_then(|a| self.string(a.mnemonic)),
                label: action.and_then(|a| self.string(a.label)),
                ms: ms(*dur),
                start_ms: since(origin, *ts),
                breakdown: action.map(|a| a.breakdown),
            });
        }
        let share = execution
            .map(|(start, end)| end - start)
            .filter(|e| *e > 0)
            .map(|e| round3(self.critical_total as f64 / e as f64));
        Some((
            CriticalPath {
                ms: ms(self.critical_total),
                share_of_execution: share,
                steps,
                steps_omitted: self.critical_count.saturating_sub(MAX_STEPS as u64),
                end_ms: self.critical_end.map(|end| since(origin, end)),
            },
            joined,
        ))
    }

    /// The mnemonics whose sandboxes cost most, the first
    /// [`MAX_SANDBOX_MNEMONICS`].
    fn sandbox_mnemonics(&self) -> Vec<SandboxMnemonic> {
        let mut by: Vec<(u32, Stat)> = self
            .mnemonics
            .iter()
            .filter(|(_, s)| s.sandboxed > 0)
            .map(|(k, v)| (*k, *v))
            .collect();
        by.sort_by(|a, b| b.1.sandbox.cmp(&a.1.sandbox).then(a.0.cmp(&b.0)));
        by.into_iter()
            .take(MAX_SANDBOX_MNEMONICS)
            .map(|(id, stat)| SandboxMnemonic {
                mnemonic: self.string(id).unwrap_or_default(),
                actions: stat.sandboxed,
                ms: ms(stat.sandbox),
                run_ms: ms(stat.sandbox_run),
            })
            .collect()
    }

    fn action_time(&self) -> ActionTime {
        use Category::*;
        let t = |c: Category| ms(self.time[c as usize]);
        ActionTime {
            cache_check_ms: t(CacheCheck),
            download_ms: t(Download),
            upload_ms: t(Upload),
            queue_ms: t(Queue),
            remote_setup_ms: t(RemoteSetup),
            remote_execute_ms: t(RemoteExecute),
            local_ms: t(Local),
            sandbox_setup_ms: t(SandboxSetup),
            sandbox_copy_ms: t(SandboxCopy),
            sandbox_delete_ms: t(SandboxDelete),
            resource_wait_ms: t(ResourceWait),
            dependency_check_ms: t(DependencyCheck),
            merkle_tree_ms: t(MerkleTree),
            input_mapping_ms: t(InputMapping),
        }
    }

    fn remote(&self, critical: &[Breakdown], has_critical_path: bool) -> Option<Remote> {
        use Category::*;
        let t = |c: Category| self.time[c as usize];
        let remote = [
            CacheCheck,
            Download,
            Upload,
            Queue,
            RemoteSetup,
            RemoteExecute,
        ];
        if remote.iter().all(|c| t(*c) == 0) {
            return None;
        }
        let all: i64 = self.time.iter().sum();
        Some(Remote {
            check_ms: ms(t(CacheCheck)),
            download_ms: ms(t(Download)),
            upload_ms: ms(t(Upload)),
            queue_ms: ms(t(Queue)),
            execute_ms: ms(t(RemoteExecute)),
            transfer_share: (all > 0)
                .then(|| round3((t(Download) + t(Upload)) as f64 / all as f64)),
            critical_path_ms: has_critical_path.then(|| {
                critical
                    .iter()
                    .map(|b| {
                        (b.cache_check_ms + b.download_ms + b.upload_ms + b.queue_ms) as u64
                            + b.remote_execute_ms as u64
                    })
                    .sum()
            }),
        })
    }

    fn parallelism(
        &mut self,
        origin: i64,
        execution: Option<(i64, i64)>,
        wall: Option<i64>,
    ) -> Option<Parallelism> {
        if self.action_samples.is_empty() {
            return None;
        }
        self.action_samples.sort_by_key(|(ts, _)| *ts);
        let (capacity, capacity_from) = match self.jobs.filter(|j| j.count > 0) {
            Some(jobs) => (
                jobs.count,
                if jobs.from_host { "host_cores" } else { "jobs" },
            ),
            None => (
                std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
                "host_cores",
            ),
        };
        let (start, end) = execution.unwrap_or((
            self.action_samples[0].0,
            self.action_samples[self.action_samples.len() - 1].0,
        ));
        let samples: Vec<(i64, f64)> = self
            .action_samples
            .iter()
            .copied()
            .filter(|(ts, _)| *ts >= start && *ts <= end)
            .collect();
        if samples.is_empty() {
            return None;
        }
        let mean = samples.iter().map(|(_, v)| v).sum::<f64>() / samples.len() as f64;
        let period = sample_period(&samples);

        let total = wall.or(Some(end - start)).filter(|t| *t > 0);
        let threshold = LOW_SHARE * capacity as f64;
        let mut windows: Vec<(f64, LowWindow)> = vec![];
        let mut run: Option<(usize, usize)> = None;
        let close = |from: usize, to: usize, windows: &mut Vec<(f64, LowWindow)>| {
            let w_start = samples[from].0;
            let w_end = samples[to].0 + period;
            let dur = w_end - w_start;
            if dur < MIN_WINDOW_US {
                return;
            }
            let Some(total) = total else {
                return;
            };
            let w_mean =
                samples[from..=to].iter().map(|(_, v)| v).sum::<f64>() / (to - from + 1) as f64;
            let best = dur as f64 * w_mean.ceil() / capacity as f64;
            let gain = 100.0 * (dur as f64 - best) / total as f64;
            if gain < MIN_GAIN_PCT {
                return;
            }
            windows.push((
                gain,
                LowWindow {
                    start_ms: since(origin, w_start),
                    ms: ms(dur),
                    mean_actions: round3(w_mean),
                    est_gain_pct: round3(gain),
                    actions: vec![],
                },
            ));
        };
        for (i, (_, v)) in samples.iter().enumerate() {
            if *v < threshold {
                run = Some(run.map_or((i, i), |(from, _)| (from, i)));
            } else if let Some((from, to)) = run.take() {
                close(from, to, &mut windows);
            }
        }
        if let Some((from, to)) = run {
            close(from, to, &mut windows);
        }
        windows.sort_by(|a, b| b.0.total_cmp(&a.0));
        windows.truncate(MAX_WINDOWS);
        let longest = std::mem::replace(&mut self.longest, TopN::new(0)).into_sorted();
        let mut low_windows: Vec<LowWindow> = windows.into_iter().map(|(_, w)| w).collect();
        for w in &mut low_windows {
            let w_start = origin + w.start_ms * 1_000;
            let w_end = w_start + w.ms as i64 * 1_000;
            // The actions that held the window most, not the longest that
            // touch it.
            let mut held: Vec<(i64, &Kept)> = longest
                .iter()
                .filter(|k| k.ts < w_end && k.ts + k.dur > w_start)
                .map(|k| ((k.ts + k.dur).min(w_end) - k.ts.max(w_start), k))
                .collect();
            held.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.dur.cmp(&a.1.dur)));

            // Every indexed action running in the window, clipped to it,
            // for each kept one's time with none beside it; unknown where
            // the window runs past the start of an action the index lacks.
            let in_window = |a: &&Indexed| a.dur > 0 && a.ts < w_end && a.ts + a.dur > w_start;
            let known = self.unindexed_from.is_none_or(|from| w_end <= from);
            let mut beside: Vec<(i64, i64, u64, i64)> = Vec::with_capacity(if known {
                self.index.iter().filter(in_window).count()
            } else {
                0
            });
            if known {
                beside.extend(
                    self.index
                        .iter()
                        .filter(in_window)
                        .map(|a| (a.ts.max(w_start), (a.ts + a.dur).min(w_end), a.key, a.ts)),
                );
                beside.sort_unstable();
            }
            w.actions = held
                .into_iter()
                .take(MAX_WINDOW_ACTIONS)
                .map(|(overlap, k)| WindowAction {
                    description: k.description.clone(),
                    mnemonic: self.string(k.mnemonic),
                    label: self.string(k.label),
                    ms: ms(k.dur),
                    start_ms: since(origin, k.ts),
                    overlap_ms: ms(overlap),
                    alone_ms: known.then(|| {
                        ms(alone_us(
                            &beside,
                            (k.key, k.ts),
                            k.ts.max(w_start),
                            (k.ts + k.dur).min(w_end),
                        ))
                    }),
                })
                .collect();
        }
        low_windows.sort_by_key(|w| w.start_ms);

        Some(Parallelism {
            capacity,
            capacity_from: capacity_from.into(),
            host_cores: self.host_cores,
            execution_ms: ms(end - start),
            mean_actions: round3(mean),
            utilization: round3(mean / capacity as f64),
            low_windows,
            series: downsample(&samples, start, end),
        })
    }

    fn repositories(&mut self) -> Option<Repositories> {
        if self.fetch_count == 0 {
            return None;
        }
        let wall = union_us(&mut self.fetches);
        let download = union_us(&mut self.downloads);
        let mut by: Vec<(i64, String)> = self
            .repository_downloads
            .drain()
            .map(|(name, us)| (us, name))
            .collect();
        by.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let slowest_downloads = by
            .into_iter()
            .take(MAX_REPOSITORIES)
            .map(|(us, name)| Fetch {
                name: kept_text(&repository_name(&name), &self.secrets),
                ms: ms(us),
                workspace: name.starts_with("//external:"),
            })
            .collect();
        let slowest = std::mem::replace(&mut self.slowest_fetches, TopN::new(0))
            .into_sorted()
            .into_iter()
            .map(|(dur, name)| Fetch {
                name,
                ms: ms(dur),
                workspace: false,
            })
            .collect();
        Some(Repositories {
            fetched: self.fetch_count,
            thread_ms: ms(self.fetch_total),
            wall_ms: ms(wall),
            slowest,
            download_ms: ms(download),
            slowest_downloads,
        })
    }
}

/// A repository function call's name (`//:rules_java+` in Bazel 7 and 8,
/// `//external:<name>` for a WORKSPACE repository there, `platforms` in 9)
/// as the fetches name the repository: `@@rules_java+`.
fn repository_name(call: &str) -> String {
    let name = call
        .strip_prefix("//:")
        .or_else(|| call.strip_prefix("//external:"))
        .unwrap_or(call);
    if name.starts_with('@') {
        name.to_string()
    } else {
        format!("@@{name}")
    }
}

/// How much of `from..to` no span of `spans` (sorted `(start, end, key,
/// ts)`) covers but the one of `itself`, its `(key, ts)`.
fn alone_us(spans: &[(i64, i64, u64, i64)], itself: (u64, i64), from: i64, to: i64) -> i64 {
    let mut covered = 0;
    let mut current: Option<(i64, i64)> = None;
    for &(start, end, key, ts) in spans {
        let (start, end) = (start.max(from), end.min(to));
        if (key, ts) == itself || end <= start {
            continue;
        }
        match &mut current {
            Some((_, e)) if start <= *e => *e = (*e).max(end),
            _ => {
                if let Some((s, e)) = current {
                    covered += e - s;
                }
                current = Some((start, end));
            }
        }
    }
    if let Some((s, e)) = current {
        covered += e - s;
    }
    (to - from - covered).max(0)
}

/// The time any of `spans` covers, each counted once where they overlap.
fn union_us(spans: &mut [(i64, i64)]) -> i64 {
    spans.sort_unstable();
    let mut total = 0;
    let mut current: Option<(i64, i64)> = None;
    for &(start, end) in spans.iter() {
        match &mut current {
            Some((_, e)) if start <= *e => *e = (*e).max(end),
            _ => {
                if let Some((s, e)) = current {
                    total += e - s;
                }
                current = Some((start, end));
            }
        }
    }
    if let Some((s, e)) = current {
        total += e - s;
    }
    total
}

/// The counter's sampling period: the median gap between samples, 200 ms
/// with fewer than two.
fn sample_period(samples: &[(i64, f64)]) -> i64 {
    let mut gaps: Vec<i64> = samples.windows(2).map(|w| w[1].0 - w[0].0).collect();
    if gaps.is_empty() {
        return 200_000;
    }
    gaps.sort_unstable();
    gaps[gaps.len() / 2]
}

/// `samples` over `[start, end]` as [`SERIES_POINTS`] bucket means, a bucket
/// with no sample repeating the one before.
fn downsample(samples: &[(i64, f64)], start: i64, end: i64) -> Vec<f64> {
    let span = (end - start).max(1) as f64;
    let mut sums = [0.0; SERIES_POINTS];
    let mut counts = [0u32; SERIES_POINTS];
    for (ts, v) in samples {
        let i = (((ts - start) as f64 / span) * SERIES_POINTS as f64) as usize;
        let i = i.min(SERIES_POINTS - 1);
        sums[i] += v;
        counts[i] += 1;
    }
    let mut last = 0.0;
    (0..SERIES_POINTS)
        .map(|i| {
            if counts[i] > 0 {
                last = round3(sums[i] / counts[i] as f64);
            }
            last
        })
        .collect()
}

#[cfg(test)]
#[path = "summary_tests.rs"]
mod tests;
