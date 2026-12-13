//! `bazel.profile`: a Bazel JSON trace profile, summarized
//! (`bazel::profile::summary`), as the `bazel.profile.Summary` value AXL
//! reads.
//!
//! * `bazel.profile.read(path)` summarizes any profile file.
//! * `bazel.profile.Summary` is the type, and `Summary.from_dict(d)` makes
//!   one from what `to_dict()` gave, such as a summary the history kept.
//! * A build's own comes from `build.profile()`: [`BuildProfile`] follows
//!   it from the spawn, where its path is decided, to that call.
//!
//! A summary's attributes are the fields `bazel::profile::summary::Summary`
//! serializes, each read as plain values: a nested object as a `struct`, a
//! list as a list, an absent value as `None`.

use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::SystemTime;

use allocative::Allocative;
use derive_more::Display;
use either::Either;
use starlark::environment::{GlobalsBuilder, Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::typing::Ty;
use starlark::values::list::AllocList;
use starlark::values::none::NoneOr;
use starlark::values::structs::AllocStruct;
use starlark::values::{
    AllocValue, Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, Value, ValueLike,
    starlark_value,
};

use bazel::profile::summary::{self, Summary};

/// A summarized profile: `bazel.profile.Summary`.
#[derive(Debug, Clone, Display, ProvidesStaticType, Trace, NoSerialize, Allocative)]
#[display("<bazel.profile.Summary>")]
pub struct ProfileSummary {
    #[allocative(skip)]
    summary: Arc<Summary>,
    #[allocative(skip)]
    json: Arc<serde_json::Map<String, serde_json::Value>>,
}

impl ProfileSummary {
    pub fn new(summary: Arc<Summary>) -> Self {
        let json = match serde_json::to_value(summary.as_ref()) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        Self {
            summary,
            json: Arc::new(json),
        }
    }
}

impl<'v> AllocValue<'v> for ProfileSummary {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

/// `v` as a plain Starlark value: an object as a `struct`, so a nested
/// field reads as an attribute (`s.critical_path.ms`).
fn plain<'v>(heap: Heap<'v>, v: &serde_json::Value) -> Value<'v> {
    match v {
        serde_json::Value::Object(map) => {
            let fields: Vec<(&str, Value<'v>)> = map
                .iter()
                .map(|(k, v)| (k.as_str(), plain(heap, v)))
                .collect();
            heap.alloc(AllocStruct(fields))
        }
        serde_json::Value::Array(items) => {
            let items: Vec<Value<'v>> = items.iter().map(|v| plain(heap, v)).collect();
            heap.alloc(AllocList(items))
        }
        scalar => heap.alloc(scalar.clone()),
    }
}

#[starlark_value(type = "bazel.profile.Summary")]
impl<'v> StarlarkValue<'v> for ProfileSummary {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("profile_summary_methods", summary_methods);
        Some(RES.methods())
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        self.json.get(attribute).map(|v| plain(heap, v))
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        self.json.contains_key(attribute)
    }

    fn dir_attr(&self) -> Vec<String> {
        let mut names: Vec<String> = self.json.keys().cloned().collect();
        names.push("to_dict".into());
        names
    }
}

#[starlark_module]
fn summary_methods(registry: &mut MethodsBuilder) {
    /// The summary as a dict of plain values, as the task history stores it
    /// and `--output=json` prints it; `bazel.profile.Summary.from_dict`
    /// makes it a summary again.
    fn to_dict<'v>(this: Value<'v>, heap: Heap<'v>) -> anyhow::Result<Value<'v>> {
        let s = this
            .downcast_ref::<ProfileSummary>()
            .ok_or_else(|| anyhow::anyhow!("not a bazel.profile.Summary"))?;
        Ok(heap.alloc(serde_json::Value::Object((*s.json).clone())))
    }
}

/// `bazel.profile.Summary`: the type of a summary, which makes one from a
/// dict with `from_dict`.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("bazel.profile.Summary")]
pub struct SummaryType;

starlark_simple_value!(SummaryType);

#[starlark_value(type = "bazel.profile.SummaryType")]
impl<'v> StarlarkValue<'v> for SummaryType {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("profile_summary_type_methods", summary_type_methods);
        Some(RES.methods())
    }

    fn eval_type(&self) -> Option<Ty> {
        Some(<ProfileSummary as StarlarkValue>::get_type_starlark_repr())
    }
}

#[starlark_module]
fn summary_type_methods(registry: &mut MethodsBuilder) {
    /// A summary from `d`, a dict `to_dict()` gave (one the task history
    /// kept, say). A field it leaves out reads as `None`, or empty.
    fn from_dict<'v>(
        #[starlark(this)] _this: Value<'v>,
        #[starlark(require = pos)] d: Value<'v>,
    ) -> anyhow::Result<ProfileSummary> {
        let json = d.to_json_value()?;
        if !json.is_object() {
            anyhow::bail!("from_dict takes a dict, got {}", d.get_type());
        }
        let summary: Summary = serde_json::from_value(json)
            .map_err(|e| anyhow::anyhow!("not a profile summary: {e}"))?;
        Ok(ProfileSummary::new(Arc::new(summary)))
    }
}

#[starlark_module]
pub(crate) fn register_profile(globals: &mut GlobalsBuilder) {
    const Summary: SummaryType = SummaryType;

    /// Summarize the Bazel JSON trace profile at `path` (gzipped or not):
    /// any profile, such as an artifact or a build's `command.profile.gz`
    /// in the task history. `jobs` is the build's `--jobs`, the capacity
    /// parallelism is measured against: a count, or a value as Bazel takes
    /// it (`"auto"`, `"HOST_CPUS*.5"`), which counts as the host's cores
    /// (`capacity_from = "host_cores"`); the host's cores when None.
    /// `host_cores` is the cores of the host that ran the build, for
    /// `parallelism.host_cores`, left out when None: the reader cannot tell
    /// which host a profile came from. A file
    /// over 256 MiB is refused, and a pass past 10 seconds is cut short
    /// (`cut = "deadline"`), unless `deadline = False`, which reads it to
    /// the end however long that takes; a file that ends inside its events, as an
    /// interrupted build's can, is summarized as far as it goes (`cut =
    /// "truncated"`). Fails naming `path` when it is not a profile, or ends
    /// before its events.
    fn read(
        #[starlark(require = pos)] path: &str,
        #[starlark(require = named, default = NoneOr::None)] jobs: NoneOr<Either<i32, String>>,
        #[starlark(require = named, default = NoneOr::None)] host_cores: NoneOr<i32>,
        #[starlark(require = named, default = true)] deadline: bool,
    ) -> anyhow::Result<ProfileSummary> {
        let jobs = match jobs.into_option() {
            Some(Either::Left(n)) => u32::try_from(n)
                .ok()
                .filter(|n| *n > 0)
                .map(summary::Jobs::count),
            Some(Either::Right(value)) => summary::jobs_capacity(&value),
            None => None,
        };
        let options = summary::Options {
            jobs,
            host_cores: host_cores
                .into_option()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0),
            deadline: if deadline {
                summary::Options::default().deadline
            } else {
                None
            },
            ..summary::Options::default()
        };
        let summary = summary::read(std::path::Path::new(path), &options)?;
        Ok(ProfileSummary::new(Arc::new(summary)))
    }
}

/// A build's profile, from its spawn to `build.profile()`.
///
/// The profile is whole once the client exits, so a build asked to
/// summarize it (`profile = True`) starts reading it on a thread of its own
/// then ([`reaped`](Self::reaped)), alongside the rest of the build's
/// wind-down; any other build reads it on the first
/// [`summary`](Self::summary). Either way the summary is read once.
#[derive(Debug)]
pub(crate) enum BuildProfile {
    /// The build writes no profile the CLI can find: profiling is off, or
    /// left to Bazel's own default path.
    Unplaced,
    /// Not read yet: where Bazel writes it, how to read it (the build's
    /// `--jobs`, the run's secrets every kept string is scrubbed of before it
    /// is cut), whether the read starts when the client exits, and when the
    /// client was spawned.
    Pending {
        path: PathBuf,
        options: summary::Options,
        background: bool,
        spawned: SystemTime,
    },
    Reading {
        handle: JoinHandle<Result<Summary, summary::Error>>,
        path: PathBuf,
        spawned: SystemTime,
    },
    Read(Option<Arc<Summary>>),
}

impl BuildProfile {
    /// The client exited: start the read a build asked for.
    pub(crate) fn reaped(&mut self) {
        let Self::Pending {
            path,
            options,
            background,
            spawned,
        } = self
        else {
            return;
        };
        if !std::mem::take(background) {
            return;
        }
        let (read, options, path, spawned) =
            (path.clone(), options.clone(), path.clone(), *spawned);
        // A thread that cannot be started leaves the read to `summary`.
        if let Ok(handle) = std::thread::Builder::new()
            .name("bazel-profile-summary".into())
            .spawn(move || summary::read(&read, &options))
        {
            *self = Self::Reading {
                handle,
                path,
                spawned,
            };
        }
    }

    /// The summary, read now if it was not yet, once the client has
    /// `exited`, and whether this call read it. None when there is no
    /// profile, it could not be read (a warning says why, unless Bazel wrote
    /// none or the build was `interrupted`, whose profile may well be cut
    /// short), or it is another build's: its `build_id` is not `build_id`,
    /// the build event stream's `BuildStarted.uuid`, when that is known,
    /// and otherwise the file was last written before the client was
    /// spawned (`written_since`). Read, it is scrubbed of `secrets`, the
    /// run's (`Summary::scrubbed`), once for every reader: the hooks, the
    /// task's record and its telemetry; None when it does not read back so.
    pub(crate) fn summary(
        &mut self,
        exited: bool,
        build_id: Option<&str>,
        interrupted: bool,
        secrets: &[String],
    ) -> anyhow::Result<(Option<Arc<Summary>>, bool)> {
        let (read, written) = match std::mem::replace(self, Self::Unplaced) {
            Self::Unplaced => (None, None),
            Self::Read(summary) => {
                *self = Self::Read(summary.clone());
                return Ok((summary, false));
            }
            pending @ Self::Pending { .. } if !exited => {
                *self = pending;
                anyhow::bail!("build.profile() needs the build to have ended: call wait() first");
            }
            Self::Pending {
                path,
                options,
                spawned,
                ..
            } => (
                Some(summary::read(&path, &options)),
                Some(written_since(&path, spawned)),
            ),
            Self::Reading {
                handle,
                path,
                spawned,
            } => (
                Some(handle.join().unwrap_or_else(|_| {
                    Err(summary::Error::Io(
                        path.clone(),
                        std::io::Error::other("the profile summary panicked"),
                    ))
                })),
                Some(written_since(&path, spawned)),
            ),
        };
        let summary = match read {
            None => None,
            Some(Ok(summary)) => Some(summary),
            Some(Err(e)) => {
                if let Some(warning) = unread_warning(&e, interrupted) {
                    crate::diag::warn(&warning);
                }
                None
            }
        };
        let summary = summary
            .filter(|s| match (build_id, s.build_id.as_deref()) {
                (Some(want), Some(got)) => want == got,
                _ => written != Some(false),
            })
            .and_then(|s| s.scrubbed(secrets))
            .map(Arc::new);
        *self = Self::Read(summary.clone());
        Ok((summary, true))
    }
}

/// What to warn of a profile that could not be read: nothing when Bazel
/// wrote none, or the build was `interrupted`, whose profile may well be cut
/// short.
fn unread_warning(e: &summary::Error, interrupted: bool) -> Option<String> {
    match e {
        summary::Error::Io(_, io) if io.kind() == std::io::ErrorKind::NotFound => None,
        _ if interrupted => None,
        e => Some(format!("no profile summary: {e}")),
    }
}

/// Whether the file at `path` was last written at or after `spawned`, to
/// the second, as a coarse file system keeps it: a profile from an earlier
/// command is not. True when its time cannot be read.
fn written_since(path: &std::path::Path, spawned: SystemTime) -> bool {
    let floor = spawned
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(d.as_secs()))
        .unwrap_or(spawned);
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .is_none_or(|modified| modified >= floor)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile of build `b1` with one action, at a fresh path.
    fn profile(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("command.profile.json");
        std::fs::write(
            &path,
            r#"{"otherData":{"build_id":"b1"},"traceEvents":[
                {"cat":"action processing","name":"A","ph":"X","ts":0,"dur":5,"tid":1,"args":{"mnemonic":"M"}},
                {"cat":"general information","name":"Finishing","ph":"i","ts":9,"tid":1}]}"#,
        )
        .unwrap();
        path
    }

    fn pending(path: PathBuf, background: bool) -> BuildProfile {
        BuildProfile::Pending {
            path,
            options: summary::Options::default(),
            background,
            spawned: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn a_build_that_asked_starts_reading_when_its_client_exits() {
        let dir = tempfile::tempdir().unwrap();
        let mut asked = pending(profile(&dir), true);
        assert!(
            asked.summary(false, None, false, &[]).is_err(),
            "not before the exit"
        );
        asked.reaped();
        assert!(matches!(asked, BuildProfile::Reading { .. }));
        assert_eq!(
            asked
                .summary(true, None, false, &[])
                .unwrap()
                .0
                .unwrap()
                .actions,
            Some(1)
        );

        let mut unasked = pending(profile(&dir), false);
        unasked.reaped();
        assert!(matches!(unasked, BuildProfile::Pending { .. }));
        assert!(unasked.summary(true, None, false, &[]).unwrap().0.is_some());
    }

    #[test]
    fn a_profile_is_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = profile(&dir);
        let mut p = pending(path.clone(), false);
        let (first, read) = p.summary(true, None, false, &[]).unwrap();
        assert!(read && first.is_some());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(p.summary(true, None, false, &[]).unwrap(), (first, false));
    }

    #[test]
    fn another_builds_profile_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let ours = pending(profile(&dir), false).summary(true, Some("b1"), false, &[]);
        assert!(ours.unwrap().0.is_some());
        let theirs = pending(profile(&dir), false).summary(true, Some("b2"), false, &[]);
        assert!(theirs.unwrap().0.is_none());
        let unknown = pending(profile(&dir), false).summary(true, None, false, &[]);
        assert!(
            unknown.unwrap().0.is_some(),
            "kept when the build's id is unknown"
        );
    }

    /// With the build's id unknown, a profile last written before the client
    /// was spawned is an earlier command's: no summary.
    #[test]
    fn with_no_id_a_file_older_than_the_spawn_is_no_summary() {
        let dir = tempfile::tempdir().unwrap();
        let path = profile(&dir);
        let at = |spawned: SystemTime| BuildProfile::Pending {
            path: path.clone(),
            options: summary::Options::default(),
            background: false,
            spawned,
        };
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        assert!(
            at(later)
                .summary(true, None, false, &[])
                .unwrap()
                .0
                .is_none()
        );
        assert!(
            at(later)
                .summary(true, Some("b1"), false, &[])
                .unwrap()
                .0
                .is_some(),
            "the id decides when known"
        );
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            at(written)
                .summary(true, None, false, &[])
                .unwrap()
                .0
                .is_some(),
            "written as the client was spawned"
        );
    }

    #[test]
    fn an_interrupted_builds_unreadable_profile_warns_of_nothing() {
        let cut =
            summary::Error::Truncated(PathBuf::from("p.gz"), "the gzip stream ends early".into());
        assert_eq!(unread_warning(&cut, true), None);
        assert_eq!(
            unread_warning(&cut, false).as_deref(),
            Some(
                "no profile summary: p.gz is cut short (the gzip stream ends early): Bazel did not finish writing it"
            )
        );
        let missing =
            summary::Error::Io(PathBuf::from("p.gz"), std::io::ErrorKind::NotFound.into());
        assert_eq!(unread_warning(&missing, false), None);
    }

    #[test]
    fn no_profile_written_is_no_summary() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = pending(dir.path().join("missing.gz"), true);
        p.reaped();
        assert!(p.summary(true, None, false, &[]).unwrap().0.is_none());
        assert!(
            BuildProfile::Unplaced
                .summary(false, None, false, &[])
                .unwrap()
                .0
                .is_none()
        );
    }
}
