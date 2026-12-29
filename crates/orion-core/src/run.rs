//! One run of the pipeline: the core's stages, which an AXL driver composes.
//!
//! [`run`] sets a run up (the repository root, its name and `MODULE.bazel`'s
//! apparent names, the directories to update and the walk mode) and calls
//! the driver the options name, by default `fix_update` of
//! `@aspect//generate/driver.axl`, Gazelle v2's fix-update. The driver gets the run as
//! a `generate.Run` ([`orion_axl::Pipeline`]), whose stages are:
//!
//! 1. **Walk** the repository ([`crate::walk`]), configuring each visited
//!    directory with the core's directives.
//! 2. **Configure** each language's typed directives and `configure`
//!    callback, top-down, a directory after its parent, on worker threads.
//! 3. **Extract**: list the files each language's source groups claim in
//!    the directories to update. A source's extractions run, through the
//!    extraction cache ([`orion_extract`]), when a `generate_rules` callback first
//!    reads its `.extracted`, on that callback's worker thread, so a file
//!    nobody reads is never parsed; a failure is reported then, once per
//!    file and extraction.
//! 4. **Generate**, a directory after every directory below it, directories
//!    with no such ordering concurrently: each language's `fix`, then each
//!    language in run order generates rules, seeing the rules earlier
//!    languages generated as `ctx.other_gen`, what its own `generate_rules`
//!    contributed below as `ctx.contributions` and the directories below in
//!    which a language generated a rule (`ctx.generates_rules`), and
//!    `map_kind` applies. The directories languages ask to index with
//!    `ctx.index_dirs` come back.
//! 5. **Merge** the generated rules into the BUILD files before resolution.
//! 6. **Index** the rules of the directories, updated or only indexed.
//! 7. **Visit** the directories lazy indexing asked for, which the driver
//!    then configures and indexes.
//! 8. **Resolve**: the index is finished, each generated rule's language
//!    resolves it (its `resolve` callback, or the AXL library's default chain
//!    for `generate.Import` placeholders), and the resolve attributes merge.
//! 9. **Emit**: loads are fixed and each file is written, printed or diffed,
//!    the root's last, so that a run switching the repository's globs to the
//!    generator writes the root's directive only after every other file.
//!
//! The lifecycle callbacks `on_start`, `on_resolve` and `on_finish` are
//! stages too.
//!
//! [`generate_rules`] runs steps 1 to 3 and then only each language's
//! `generate_rules`, in the order of step 4, rendering what the directories
//! holding a `BUILD.want` generated alone, as Gazelle's `TestGenerateRules`
//! does.
//!
//! Callbacks ask the core questions through an [`orion_axl::Host`]: the
//! apparent names of modules, which existing rule a generated rule would
//! merge into, and, when resolving, `resolve` directive overrides and the
//! index.
//!
//! A cycle of a watch session ([`crate::watch`]) runs the driver the same
//! way, each stage reusing a directory's result of the previous cycle when
//! what it was computed from is the same (the `memo` module).
//!
//! What directories say is collected per directory and reported in the
//! order Gazelle reports it, whatever order directories ran in: each
//! directory's messages in visit order, then the walk's, then configuration's
//! and the walk errors, when resolution starts (or emission, or the run's
//! end). Errors follow Gazelle's severities: an error fails the run under
//! `strict` (a walk error also under `aspect_gazelle`), a critical
//! error (a callback that fails) always does, and a run that has failed
//! when emission starts writes nothing. An error of severity failing,
//! which a language reports as gazelle_cc collects the errors it exits 1
//! for after Gazelle v2 writes, fails only the exit code: the run writes,
//! prints or diffs every file first, except under `aspect_gazelle`, where one
//! a language reported makes it write nothing, as gazelle_cc exits before
//! Gazelle v1 writes. Each error carries the failure codes of its causes
//! ([`crate::failure`]), which the output collects.
//!
//! With `ASPECT_GENERATE_TIMINGS` set, [`run`] times its setup, each stage and its
//! end, and the extraction stage notes the cache's counts
//! ([`orion_axl::timing`]); the caller prints the report.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use orion_axl::report::CodedFailure;
use orion_axl::values::{ImportSpec, Symbol, lang_name};
use orion_axl::{
    AttrValue, BuildFileView, ConfigureRequest, Contribution, DirInfo, ExprValue, Extracted,
    FileEdit, Files, FindAnswer, FindQuery, Finder, FixRequest, Found, GenerateRequest,
    GeneratedDirs, Hook, Host, HostRef, LanguageSpec, LifecycleRequest, LoadView, Message,
    OtherConfigs, Pipeline, Provider, RuleRequest, RuleView, Worker, with_worker,
};
use orion_extract::bazel_glob::{Glob, Tree};
use orion_extract::{Cache, FileJob, Outcome};

use crate::config::{
    self, Config, Index, LangConfig, MappedKind, Mode, Options, Recursive, Resolution,
    ResolveConfig, configure_core, typed_values,
};
use crate::diff;
use crate::directive::{Directive, Prefix};
use crate::errno;
use crate::failure::{self, Coded};
use crate::index::{Deferred, FindResult, Lacking, Origin, Record, RuleIndex, Scope};
use crate::kind_change;
use crate::label::Label;
use crate::language::{
    Language, Languages, apply_kind_mappings, lookup_keyed_map_kind, lookup_map_kind,
    map_kind_steps, resolution_of, resolve_alias_map,
};
use crate::lookup;
use crate::merge::{self, GlobMode, Globs, MergeOptions};
use crate::merger::{GenRule, LoadFixer, MergeArgs, Phase, find_match, merge_file};
use crate::pool;
use crate::provides;
use crate::rule::{File, KindInfo, Load, LoadError, Rule, expr_from_value, generic_kind};
use crate::walk::{self, DirCache, Visit, WalkConfig, WalkMode, Walker};

mod memo;

pub(crate) use memo::{Changed, Memo, Tables};
use memo::{Read, Rec};

/// What a run printed and how it ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
    /// The failure codes ([`crate::failure`]) of the errors of severity
    /// error, failing or critical the run reported, and of whatever else
    /// failed it.
    pub failure_codes: BTreeSet<String>,
    /// Every coded message the run reported, errors, warnings and coded
    /// `info` messages, one per code of each message, sorted, a message
    /// reported twice listed twice: what a caller holds to another
    /// generator's messages by cause.
    pub diagnostics: Vec<failure::Diagnostic>,
}

/// How serious an error is, as Gazelle's severities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Output may be wrong; the run fails under `strict`.
    Error,
    /// Output may be wrong; the run writes all of it and then fails, with
    /// or without `strict`.
    Failing,
    /// Output is right; the run never fails for it.
    Warning,
    /// The run fails.
    Critical,
}

/// Something a run reports, in order.
#[derive(Debug, Clone)]
enum Event {
    /// A log line.
    Log(String),
    /// A line for stdout that is also logged.
    StdoutAndLog(String),
    /// A log line with the codes of what it is about and the directory it
    /// is about, if known: a coded `info` report, or a core message that
    /// mirrors a line a reference generator logs. A `plain` one is written
    /// without the log prefix, as a printed line.
    Note {
        text: String,
        codes: Vec<String>,
        subject: Option<String>,
        plain: bool,
    },
    /// A line a callback printed.
    Print(String),
    /// An error, from a language when `lang` is set, with the failure
    /// codes of its causes and the directory it is about, if known;
    /// `reported` when a language's callback reported it ([`said`]) rather
    /// than the core on its behalf.
    Error {
        severity: Severity,
        lang: Option<String>,
        text: String,
        codes: Vec<String>,
        subject: Option<String>,
        reported: bool,
    },
    /// The run fails without a message: diff mode found a file to change.
    Fail,
}

impl From<walk::Logged> for Event {
    fn from(l: walk::Logged) -> Event {
        match l {
            walk::Logged::Log(t) => Event::Log(t),
            walk::Logged::StdoutAndLog(t) => Event::StdoutAndLog(t),
            walk::Logged::Note(n) => Event::logged(n, None),
        }
    }
}

impl Event {
    fn error(e: Coded) -> Event {
        Event::Error {
            severity: Severity::Error,
            lang: None,
            text: e.text,
            codes: e.codes,
            subject: e.subject,
            reported: false,
        }
    }

    /// The event of a line a stage logged about the directory `rel`, if it
    /// is about one: a note when it is coded, else a log line.
    fn logged(n: failure::Note, rel: Option<&str>) -> Event {
        match n.code {
            None => Event::Log(n.text),
            Some(code) => Event::Note {
                text: n.text,
                codes: vec![code.to_owned()],
                subject: n.subject.or_else(|| rel.map(str::to_owned)),
                plain: false,
            },
        }
    }

    fn is_critical(&self) -> bool {
        matches!(
            self,
            Event::Error {
                severity: Severity::Critical,
                ..
            }
        )
    }

    fn critical(lang: &str, code: &str, text: impl Into<String>) -> Event {
        Event::Error {
            severity: Severity::Critical,
            lang: Some(lang.to_owned()),
            text: text.into(),
            codes: vec![code.to_owned()],
            subject: None,
            reported: false,
        }
    }
}

/// The events of what a callback of language `lang` (None for the driver)
/// said, run for directory `dir` (None for a callback of no directory):
/// prints as they are, `info` reports as log lines (notes, when coded) and
/// warnings and errors with their severity, each after the absolute path of
/// the file or directory it is about (`""` is the repository root), which
/// is the directory, or the file's, the event is about
/// ([`failure::subject_of`]); a report with no path is about `dir`. A
/// `plain` report is written as a print, its message alone. A report's
/// codes are qualified with the language, `driver` for the driver; an
/// error, of severity error or failing, reported without one gets
/// [`failure::REPORT_ERROR`].
fn said(root: &Path, lang: Option<&str>, dir: Option<&str>, messages: Vec<Message>) -> Vec<Event> {
    messages
        .into_iter()
        .map(|m| match m {
            Message::Print(t) => Event::Print(t),
            Message::Report {
                severity,
                message,
                path,
                mut codes,
                plain,
            } => {
                if codes.is_empty()
                    && matches!(
                        severity,
                        orion_axl::Severity::Error | orion_axl::Severity::Failing
                    )
                {
                    codes.push(failure::REPORT_ERROR.to_owned());
                }
                let codes: Vec<String> = codes
                    .iter()
                    .map(|c| failure::qualified(lang.unwrap_or("driver"), c))
                    .collect();
                let subject = match path.as_deref() {
                    Some(p) => Some(failure::subject_of(root, p)),
                    None => dir.map(str::to_owned),
                };
                let text = match path {
                    _ if plain => message,
                    Some(p) if p.is_empty() => format!("{}: {message}", root.display()),
                    Some(p) => format!("{}: {message}", root.join(p).display()),
                    None => message,
                };
                let severity = match severity {
                    orion_axl::Severity::Info if codes.is_empty() && plain => {
                        return Event::Print(text);
                    }
                    orion_axl::Severity::Info if codes.is_empty() => return Event::Log(text),
                    orion_axl::Severity::Info => {
                        return Event::Note {
                            text,
                            codes,
                            subject,
                            plain,
                        };
                    }
                    orion_axl::Severity::Warning => Severity::Warning,
                    orion_axl::Severity::Error => Severity::Error,
                    orion_axl::Severity::Failing => Severity::Failing,
                };
                Event::Error {
                    severity,
                    lang: lang.map(str::to_owned),
                    text,
                    codes,
                    subject,
                    reported: true,
                }
            }
        })
        .collect()
}

/// The events of a callback run for directory `dir` that failed: what it
/// said, then the failure, about `dir`, with the codes its `fail()` gave,
/// else [`failure::CALLBACK_ERROR`], each qualified with the language. The
/// failure's text names the language, so its line reads
/// ``: critical: language `<lang>`: <hook> failed: <message>`` wherever the
/// callback ran, `on_finish` too, whose errors name no language.
fn failed_call(root: &Path, dir: Option<&str>, e: orion_axl::CallbackError) -> Vec<Event> {
    let mut events = said(root, Some(&e.language), dir, e.messages.clone());
    let codes = if e.codes.is_empty() {
        vec![failure::qualified(&e.language, failure::CALLBACK_ERROR)]
    } else {
        e.codes
            .iter()
            .map(|c| failure::qualified(&e.language, c))
            .collect()
    };
    events.push(Event::Error {
        severity: Severity::Critical,
        lang: None,
        text: format!(": {e}"),
        codes,
        subject: dir.map(str::to_owned),
        reported: false,
    });
    events
}

/// The directive aspect-gazelle's runner refuses, pointing at its
/// `--gitignore` flag.
const REMOVED_GITIGNORE: &str = "gitignore";

/// An error of severity failing that [`Reporter`] holds until it is logged.
struct Held {
    text: String,
    codes: Vec<String>,
    subject: Option<String>,
}

/// Writes events as Gazelle's error handler logs them and tracks failure:
/// `failed`, a failed run, which writes nothing when it has failed by the
/// time emission starts, `stopped`, a critical or fatal error, which ends
/// the run where it is, `failing`, an error of severity failing, and
/// `diffed`, a file diff mode would change, the last two failing only the
/// exit code; `reported_failing` marks an error of severity failing that a
/// language's callback reported. `finishing` marks that the run went past
/// Gazelle's check for a failure before it emits
/// ([`Reporter::pass_write_check`]): from there an error fails the run but,
/// unless critical, lets it write the other files and call every language's
/// `on_finish`, as Gazelle's error handler goes on.
/// The messages of errors of severity failing are held back, by language
/// (None for the driver) in the order first reported, until
/// [`Reporter::log_held`] or the run's output logs them together; a run
/// that stops, or fails before that check, logs none of them
/// ([`Reporter::logs_held`]), as Gazelle prints none of the errors a
/// language collected when it returns before `OnFinish`, while their
/// failure codes stay in the output. A held error's diagnostics are
/// recorded when its message is logged, so the run's diagnostics list only
/// what it printed.
struct Reporter {
    prefix: String,
    strict: bool,
    fail_on_walk_errors: bool,
    failed: bool,
    stopped: bool,
    finishing: bool,
    failing: bool,
    reported_failing: bool,
    diffed: bool,
    held: Vec<(Option<String>, Vec<Held>)>,
    stdout: Vec<u8>,
    stderr: String,
    codes: BTreeSet<String>,
    diagnostics: Vec<failure::Diagnostic>,
}

impl Reporter {
    fn new(options: &Options) -> Reporter {
        Reporter {
            prefix: options.log_prefix.clone(),
            strict: options.strict,
            fail_on_walk_errors: options.aspect_gazelle,
            failed: false,
            stopped: false,
            finishing: false,
            failing: false,
            reported_failing: false,
            diffed: false,
            held: Vec::new(),
            stdout: Vec::new(),
            stderr: String::new(),
            codes: BTreeSet::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Records a diagnostic of `level` per code of `codes`.
    fn diagnose(&mut self, level: failure::Level, codes: &[String], subject: &Option<String>) {
        for code in codes {
            self.diagnostics.push(failure::Diagnostic {
                level,
                code: code.clone(),
                subject: subject.clone(),
            });
        }
    }

    fn report(&mut self, e: Event) {
        match e {
            Event::Log(t) => self.line(&t),
            Event::StdoutAndLog(t) => {
                self.stdout.extend_from_slice(t.as_bytes());
                self.stdout.push(b'\n');
                self.line(&t);
            }
            Event::Note {
                text,
                codes,
                subject,
                plain,
            } => {
                self.diagnose(failure::Level::Info, &codes, &subject);
                if plain {
                    self.print(&text);
                } else {
                    self.line(&text);
                }
            }
            Event::Print(t) => self.print(&t),
            Event::Fail => {
                self.diffed = true;
                self.codes.insert(failure::DIFF.to_owned());
            }
            Event::Error {
                severity,
                lang,
                text,
                codes,
                subject,
                reported,
            } => {
                match severity {
                    Severity::Warning => self.diagnose(failure::Level::Warning, &codes, &subject),
                    Severity::Failing => {}
                    _ => self.diagnose(failure::Level::Error, &codes, &subject),
                }
                match severity {
                    Severity::Critical => {
                        self.failed = true;
                        self.stopped = true;
                    }
                    Severity::Error if self.strict => self.failed = true,
                    Severity::Failing => {
                        self.failing = true;
                        self.reported_failing |= reported;
                    }
                    Severity::Error | Severity::Warning => {}
                }
                if severity != Severity::Warning {
                    self.codes.extend(codes.iter().cloned());
                }
                let qualifier = lang
                    .as_deref()
                    .map(|l| format!(": {l}"))
                    .unwrap_or_default();
                let line = match severity {
                    Severity::Failing => {
                        return self.hold(
                            lang,
                            Held {
                                text,
                                codes,
                                subject,
                            },
                        );
                    }
                    Severity::Error => format!("{qualifier}{text}"),
                    Severity::Warning => format!(": warning{qualifier}{text}"),
                    Severity::Critical => format!(": critical{qualifier}{text}"),
                };
                self.line(&line);
            }
        }
    }

    fn hold(&mut self, lang: Option<String>, held: Held) {
        match self.held.iter_mut().find(|(l, _)| *l == lang) {
            Some((_, all)) => all.push(held),
            None => self.held.push((lang, vec![held])),
        }
    }

    /// The held messages of errors of severity failing that `lang` reported.
    fn held_by(&self, lang: Option<&str>) -> Vec<String> {
        self.held
            .iter()
            .find(|(l, _)| l.as_deref() == lang)
            .map_or_else(Vec::new, |(_, all)| {
                all.iter().map(|h| h.text.clone()).collect()
            })
    }

    /// Logs the held errors of severity failing that `lang` reported, each
    /// as it was reported, as gazelle_cc logs the errors it collects rather
    /// than through Gazelle's error handler, and records their diagnostics.
    fn log_held(&mut self, lang: Option<&str>) {
        if let Some(i) = self.held.iter().position(|(l, _)| l.as_deref() == lang) {
            for h in self.held.remove(i).1 {
                self.log_one_held(h);
            }
        }
    }

    fn log_one_held(&mut self, h: Held) {
        self.line(&h.text);
        self.diagnose(failure::Level::Error, &h.codes, &h.subject);
    }

    /// Logs `e` and stops the run for it.
    fn fail(&mut self, e: Coded) {
        self.line(&e.text);
        self.failed = true;
        self.stopped = true;
        self.diagnose(failure::Level::Error, &e.codes, &e.subject);
        self.codes.extend(e.codes);
    }

    /// Marks the point at which Gazelle checks for a failure before it
    /// emits: a run that has not failed by then goes on to write and to
    /// call every language's `on_finish`, whatever error comes after,
    /// unless a critical one stops it.
    fn pass_write_check(&mut self) {
        self.finishing |= !self.failed;
    }

    /// Whether the held errors of severity failing are still logged: the
    /// run has not stopped, and has not failed before
    /// [`Reporter::pass_write_check`].
    fn logs_held(&self) -> bool {
        !self.stopped && (self.finishing || !self.failed)
    }

    /// Writes `text` as a callback's `print()` writes it, without the log
    /// prefix.
    fn print(&mut self, text: &str) {
        self.stderr.push_str(text);
        self.stderr.push('\n');
    }

    fn line(&mut self, text: &str) {
        self.stderr.push_str(&self.prefix);
        self.stderr.push_str(text);
        if !text.ends_with('\n') {
            self.stderr.push('\n');
        }
    }

    /// What the run printed, the held messages logged last if
    /// [`Reporter::logs_held`], and how it ended.
    fn output(mut self) -> Output {
        if self.logs_held() {
            for (_, all) in std::mem::take(&mut self.held) {
                for h in all {
                    self.log_one_held(h);
                }
            }
        }
        Output {
            exit_code: i32::from(self.failed || self.failing || self.diffed),
            stdout: self.stdout,
            stderr: self.stderr,
            failure_codes: self.codes,
            diagnostics: {
                self.diagnostics.sort();
                self.diagnostics
            },
        }
    }
}

/// The private datum `generate_rules` renders as an attribute: Gazelle's
/// `config.GazelleImportsKey`, the imports a language resolves a rule from.
pub const GAZELLE_IMPORTS_KEY: &str = "_gazelle_imports";

/// Runs the pipeline with `specs`, the languages in run order, by calling
/// the driver `options.driver` names.
pub fn run(specs: &[LanguageSpec], options: &Options) -> Output {
    let setup = orion_axl::timing::stage("setup");
    let session = Session::new(specs, options, false);
    drop(setup);
    let session = match session {
        Ok(s) => Arc::new(s),
        Err((mut rep, message)) => {
            rep.fail(Coded::new(failure::SETUP, message));
            return rep.output();
        }
    };
    let result = orion_axl::driver::run(session.clone(), &options.driver);
    let _timed = orion_axl::timing::stage("finish");
    session.finish(result)
}

/// A run's directory listing started ahead of the run, on other threads,
/// while the caller loads the run's languages: [`Prefetch::start`] with the
/// run's options, then pass it as [`Options::prefetch`]. The listing needs
/// only the options, so the walk finds every directory listed and its BUILD
/// file parsed. Only a run of the whole repository (no directories given)
/// prefetches; a run whose repository root comes out differently, or that
/// never takes the listing, lists as it would without it.
pub struct Prefetch {
    /// The listing's root, the formatting profile it parses with, and the
    /// listing.
    #[allow(clippy::type_complexity)]
    listing: Mutex<Option<std::thread::JoinHandle<Option<(PathBuf, String, DirCache)>>>>,
}

impl std::fmt::Debug for Prefetch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Prefetch")
    }
}

impl Prefetch {
    /// Starts listing the repository `options` run over.
    pub fn start(options: &Options) -> Arc<Prefetch> {
        let listing = options.dirs.is_empty().then(|| {
            let options = options.clone();
            std::thread::spawn(move || {
                let (work_dir, _) = work_dirs(&options).ok()?;
                let root = repo_root(&options, &work_dir).ok()?;
                let profile =
                    config::pinned_profile(&root, &options.build_file_names, &options.profile)
                        .ok()?;
                let root_walk = Arc::new(WalkConfig::root(
                    &root,
                    &options.excludes,
                    &options.build_file_names,
                    options.gitignore,
                    &mut Vec::new(),
                ));
                let cache = DirCache::new(&root, root_walk, &profile, options.inherit_git_env)
                    .with_threads(threads(&options));
                cache.prefetch(&[String::new()]);
                Some((root, profile.name.clone(), cache))
            })
        });
        Arc::new(Prefetch {
            listing: Mutex::new(listing),
        })
    }

    /// The listing, once finished, when it is of the repository at `root`,
    /// parsed with the profile named `profile`.
    fn take(&self, root: &Path, profile: &str) -> Option<DirCache> {
        let handle = self.listing.lock().unwrap().take()?;
        let (listed_root, listed_profile, cache) = handle.join().ok()??;
        (listed_root == root && listed_profile == profile).then_some(cache)
    }
}

/// The worker threads `options` ask for: `jobs`, or with 0 the machine's
/// performance cores ([`performance_cores`]), at most [`DEFAULT_THREADS`].
fn threads(options: &Options) -> usize {
    if options.jobs == 0 {
        performance_cores().min(DEFAULT_THREADS)
    } else {
        options.jobs
    }
}

/// The most worker threads a run starts by default. Past eight, a thread
/// adds its worker heap and allocator pages to the peak memory but no speed:
/// on an M3 Max cockroach ran in 0.61 s on 8 threads and 0.65 s on 12, with
/// a peak RSS of 384 MB against 426 MB; on 4 it took 0.77 s.
pub const DEFAULT_THREADS: usize = 8;

/// The cores a run's threads use by default: the available parallelism,
/// less, on a Mac with efficiency cores, those cores. A thread on an
/// efficiency core finishes its directories several times later than one on
/// a performance core, which holds up the stage, and every thread costs
/// memory; on an M3 Max (12 performance and 4 efficiency cores) cockroach
/// ran as fast on 12 threads as on 16, with less peak memory.
pub fn performance_cores() -> usize {
    let available = std::thread::available_parallelism().map_or(4, |n| n.get());
    #[cfg(target_os = "macos")]
    {
        let mut n: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: the name is NUL-terminated and `n` is a c_int of `len` bytes.
        let rc = unsafe {
            libc::sysctlbyname(
                c"hw.perflevel0.logicalcpu".as_ptr(),
                (&mut n as *mut libc::c_int).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && n > 0 {
            return available.min(n as usize);
        }
    }
    available
}

/// Gazelle's `TestGenerateRules` for `specs`: walks and configures every
/// directory as a run does, then in every updated directory calls each
/// language's `generate_rules` alone (no fix, `map_kind`, merge or resolution), a
/// directory after those below it, and for each directory holding a
/// `BUILD.want` renders the rules generated there, rules marked empty left
/// out, into an empty BUILD file: each rule's private
/// [`GAZELLE_IMPORTS_KEY`] as an attribute, loads fixed, formatted. Returns
/// the renderings by directory (`""` for the root) and the run's output.
pub fn generate_rules(
    specs: &[LanguageSpec],
    options: &Options,
) -> (BTreeMap<String, Vec<u8>>, Output) {
    let session = match Session::new(specs, options, true) {
        Ok(s) => s,
        Err((mut rep, message)) => {
            rep.fail(Coded::new(failure::SETUP, message));
            return (BTreeMap::new(), rep.output());
        }
    };
    let mut rendered = BTreeMap::new();
    let walked = session.walk().and_then(|dirs| {
        let ids: Vec<usize> = dirs.iter().map(|d| d.id).collect();
        session.configure(&ids)?;
        session.extract(&ids)?;
        Ok(ids)
    });
    let Session { base, state, .. } = session;
    let mut state = state.into_inner().unwrap();
    match walked {
        Err(_) if state.stopped => {}
        Err(message) => {
            let e = state
                .fatal
                .take()
                .unwrap_or_else(|| Coded::new(failure::DRIVER, message));
            state.rep.fail(e);
        }
        Ok(ids) => {
            for (events, errs) in std::mem::take(&mut state.config_events) {
                for e in events {
                    state.rep.report(e);
                }
                for e in errs {
                    state.rep.report(Event::error(e));
                }
            }
            render_generated(
                &base.run,
                &base.root_config,
                base.threads,
                &mut state,
                &ids,
                &mut rendered,
            );
        }
    }
    (rendered, state.rep.output())
}

/// Sets up the runs of a watch session, or returns the output of a run
/// that cannot run.
pub(crate) fn setup(specs: &[LanguageSpec], options: &Options) -> Result<Arc<Base>, Output> {
    match Base::new(specs, options, false) {
        Ok(base) => Ok(Arc::new(base)),
        Err((mut rep, message)) => {
            rep.fail(Coded::new(failure::SETUP, message));
            Err(rep.output())
        }
    }
}

/// What one cycle of a watch session did.
pub(crate) struct CycleRun {
    pub output: Output,
    /// The cycle's results, for the next cycle.
    pub tables: Tables,
    /// How many directories the cycle updates.
    pub updated: usize,
    /// The updated directories generated anew.
    pub regenerated: Vec<String>,
    /// The files written, relative to the root, with their content.
    pub written: Vec<(String, Vec<u8>)>,
}

/// Runs the driver once over setup `base`, reusing the previous cycle's
/// results that `memo` holds.
pub(crate) fn cycle(base: &Arc<Base>, memo: Memo) -> CycleRun {
    let session = Arc::new(Session::with(base.clone(), Some(memo)));
    let result = orion_axl::driver::run(session.clone(), &base.options.driver);
    let output = session.finish(result);
    let tables = session.memo.as_ref().map(Memo::take).unwrap_or_default();
    let mut st = session.state();
    CycleRun {
        output,
        tables,
        updated: st.dirs.iter().filter(|d| d.visit.update).count(),
        regenerated: std::mem::take(&mut st.regenerated),
        written: std::mem::take(&mut st.written),
    }
}

/// `p` against `dir` as Go's `filepath.Join` gives a relative path, such
/// as Gazelle's `-patch` or a directory argument, against its working
/// directory: joined and cleaned lexically, `.` and `name/..` gone without
/// reading the file system, so a link stays as named. An absolute `p`
/// stays as it is, as Gazelle leaves it.
fn go_join(dir: &Path, p: &Path) -> PathBuf {
    use std::path::Component;
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let mut out: Vec<Component> = Vec::new();
    for c in dir.components().chain(p.components()) {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(c),
            },
            _ => out.push(c),
        }
    }
    if out.is_empty() {
        return PathBuf::from(".");
    }
    out.into_iter().collect()
}

/// The working directory of a run over `options` twice. First as named,
/// Gazelle's `WorkDir`, which `-repo_root`, directory arguments and
/// `-patch` join lexically ([`go_join`]), so `..` goes up from a link's
/// name. Then resolved, as the process's working directory that Gazelle
/// opens `-repo_config` from, so `..` goes up from the link's target. A
/// relative `work_dir` names no link, so both are its resolved form. Fails
/// when `work_dir` names no directory.
fn work_dirs(options: &Options) -> Result<(PathBuf, PathBuf), String> {
    let resolved = canonical(&options.work_dir, &options.work_dir.to_string_lossy())?;
    let named = if options.work_dir.is_absolute() {
        go_join(&options.work_dir, Path::new(""))
    } else {
        resolved.clone()
    };
    Ok((named, resolved))
}

/// The repository root of a run over `options` from `work_dir`, as
/// Gazelle's `RepoRoot`: `repo_root` joined lexically to `work_dir`, or
/// without one the nearest directory at or above `work_dir`, walking up
/// its names, that marks a root ([`config::find_repo_root`]); then with
/// every link resolved.
fn repo_root(options: &Options, work_dir: &Path) -> Result<PathBuf, String> {
    let (root, arg) = match &options.repo_root {
        Some(r) => (go_join(work_dir, r), r.to_string_lossy().into_owned()),
        None => {
            let r = config::find_repo_root(work_dir).ok_or(
                "-repo_root not specified, and WORKSPACE cannot be found: file does not exist",
            )?;
            let arg = r.to_string_lossy().into_owned();
            (r, arg)
        }
    };
    canonical(&root, &arg)
}

fn canonical(p: &Path, arg: &str) -> Result<PathBuf, String> {
    p.canonicalize()
        .map_err(|e| format!("{arg}: failed to resolve symlinks: {e}"))
}

/// The state of a directory's rules that indexing, resolution and the
/// ownership query read: Gazelle's meta-resolver for one package, and the
/// directory's `map_kind` and `alias_kind` as its merge applies them.
struct KindState<'a> {
    alias_map: &'a BTreeMap<String, String>,
    kind_map: &'a BTreeMap<String, MappedKind>,
    /// The mappings the meta-resolver looks a kind up in.
    mapped: Vec<MappedKind>,
    /// Whom the run's merge gives a value holding a glob, which the
    /// ownership query answers with.
    globs: GlobMode,
}

impl<'a> KindState<'a> {
    /// No `map_kind` or `alias_kind`: every kind is the one its language
    /// knows, in a run whose merge gives a value holding a glob to `globs`.
    fn none(globs: GlobMode) -> KindState<'static> {
        static NO_ALIASES: BTreeMap<String, String> = BTreeMap::new();
        static NO_MAPPINGS: BTreeMap<String, MappedKind> = BTreeMap::new();
        KindState {
            alias_map: &NO_ALIASES,
            kind_map: &NO_MAPPINGS,
            mapped: Vec::new(),
            globs,
        }
    }

    /// The state `c`'s `map_kind` and `alias_kind` give, for rules as the
    /// file has them.
    fn of(c: &'a Config) -> KindState<'a> {
        KindState::with(c, c.kind_map.values().cloned().collect())
    }

    /// The state of `c`'s directory with `mapped` for the meta-resolver.
    fn with(c: &'a Config, mapped: Vec<MappedKind>) -> KindState<'a> {
        KindState {
            alias_map: &c.alias_map,
            kind_map: &c.kind_map,
            mapped,
            globs: c.globs,
        }
    }

    /// The kind its language knows a rule of kind `kind` by for indexing
    /// and resolution, as Gazelle's meta-resolver looks it up: the kind an
    /// `alias_kind` wrapper wraps, then the kind one `map_kind` step maps
    /// from.
    fn known_kind(&self, kind: &str) -> String {
        let mut kind = self.alias_map.get(kind).map_or(kind, String::as_str);
        if let Some(m) = self.mapped.iter().find(|m| m.kind_name == kind) {
            kind = &m.from_kind;
        }
        kind.to_owned()
    }

    /// The kind the merge renames a rule of kind `kind` to: the end of its
    /// `map_kind` chain as [`lookup_map_kind`] follows it, or `kind` itself
    /// when it has none or the chain loops, which leaves the rule as it is.
    fn merged_as(&self, kind: &str) -> String {
        match lookup_map_kind(self.kind_map, kind) {
            Ok(Some(m)) => m.kind_name,
            Ok(None) | Err(_) => kind.to_owned(),
        }
    }

    /// The kind the merge renames rule `r` to: [`merged_as`](Self::merged_as)
    /// of its `map_kind_key` when a directive maps the key, else of its kind.
    fn rule_merged_as(&self, r: &Rule) -> String {
        match lookup_keyed_map_kind(self.kind_map, r.private.map_kind_key.as_deref(), r.kind()) {
            Ok(Some(m)) => m.kind_name,
            Ok(None) | Err(_) => r.kind().to_owned(),
        }
    }

    /// The kind the merge matches a rule of kind `kind` with generated rules
    /// of: the kind it [merges as](Self::merged_as), or for an `alias_kind`
    /// wrapper the kind it wraps, renamed the same way.
    fn merge_target(&self, kind: &str) -> String {
        let kind = self.merged_as(kind);
        match self.alias_map.get(&kind) {
            Some(w) => self.merged_as(w),
            None => kind,
        }
    }

    /// The kind info the merge uses for `r`, which answers its ownership
    /// query: its language's, when generated, else that of the generated
    /// rules the merge matches `r` with, from `kinds`. The merge renames
    /// every rule to the kind it [merges as](Self::merged_as) and matches a
    /// rule with generated rules of that kind or, for an `alias_kind`
    /// wrapper, of the kind it wraps, renamed the same way. Those are the
    /// rules of the declared kind a `map_kind` key renames to it (the kind
    /// before the `:` of a qualified key), else of that kind itself; `None`
    /// when no declared kind merges as either.
    fn kind_info(
        &self,
        kinds: &BTreeMap<String, Arc<KindInfo>>,
        r: &Rule,
    ) -> Option<Arc<KindInfo>> {
        if let Some(info) = &r.private.kind {
            return Some(info.clone());
        }
        let kind = self.merged_as(r.kind());
        let wrapped = self.alias_map.get(&kind).map(|w| self.merged_as(w));
        wrapped.into_iter().chain([kind]).find_map(|target| {
            let from = self
                .kind_map
                .iter()
                .filter(|(_, m)| m.from_kind != target && kinds.contains_key(&m.from_kind))
                .find(|(key, _)| self.merged_as(key) == target)
                .map(|(_, m)| &m.from_kind);
            kinds.get(from.unwrap_or(&target)).cloned()
        })
    }

    /// The language that indexes and resolves `r` and, when `map_kind` or
    /// `alias_kind` changed its kind, the kind its language knows it by.
    fn resolver(&self, langs: &Languages, r: &Rule) -> Option<(usize, Option<String>)> {
        let kind = self.known_kind(r.kind());
        let lang = r
            .private
            .lang
            .or_else(|| langs.builtins.get(&kind).copied())?;
        Some((lang, (kind != r.kind()).then_some(kind)))
    }
}

/// `r` as a callback sees it, with kind `kind`, its ownership query
/// answered with `info`, the kind info the merge uses for it (none for a
/// kind no language declares, whose attributes no merge touches), in a run
/// whose merge gives a value holding a glob to `globs`.
fn rule_view(r: &Rule, kind: &str, info: Option<&KindInfo>, globs: GlobMode) -> Arc<RuleView> {
    let undeclared = KindInfo::default();
    let info = info.unwrap_or(&undeclared);
    let mut attrs: Vec<(String, AttrValue)> = r
        .attr_keys()
        .into_iter()
        .map(|k| {
            let e = r.attr(&k).cloned().expect("a listed key is an attribute");
            (k, AttrValue::Expr(ExprValue::new(e)))
        })
        .collect();
    attrs.extend(r.private.pending.iter().cloned());
    Arc::new(RuleView {
        kind: kind.to_owned(),
        name: r.name(),
        index: r.index(),
        attrs,
        args: r
            .args()
            .iter()
            .map(|e| AttrValue::Expr(ExprValue::new(e.clone())))
            .collect(),
        private: r.private.data.clone(),
        ownership: r
            .attr_keys()
            .into_iter()
            .map(|k| {
                let o = r
                    .ownership(&k, info, globs)
                    .expect("a listed key is an attribute");
                (k, o)
            })
            .collect(),
        keep: r.should_keep(),
    })
}

/// `f` as a callback sees it, each rule's ownership query answered with the
/// kind info `kinds` finds for it in `state`.
fn build_file_view(
    f: &File,
    root: &Path,
    kinds: &BTreeMap<String, Arc<KindInfo>>,
    state: &KindState,
) -> Arc<BuildFileView> {
    Arc::new(BuildFileView {
        path: f
            .path
            .strip_prefix(root)
            .unwrap_or(&f.path)
            .to_string_lossy()
            .into_owned(),
        rules: f
            .rules
            .iter()
            .map(|r| {
                let info = state.kind_info(kinds, r);
                rule_view(r, r.kind(), info.as_deref(), state.globs)
            })
            .collect(),
        stmt_count: f.stmt_count(),
        loads: f
            .loads
            .iter()
            .map(|l| LoadView {
                name: l.name().to_owned(),
                symbols: l.symbols(),
                index: l.index(),
            })
            .collect(),
    })
}

/// Applies the edits of a `fix` callback to `f`, then syncs it so the next
/// language sees them. Edits name rules and loads by their position in the
/// view `fix` got, which is their position in `f`. A squash that fails
/// leaves both rules as they are and adds its message to `log`.
fn apply_fix(f: &mut File, edits: Vec<FileEdit>, log: &mut Vec<String>) -> Result<(), String> {
    if edits.is_empty() {
        return Ok(());
    }
    let path = f.path.to_string_lossy().into_owned();
    let missing =
        |what: &str, pos: usize| format!("fix edited {what} {pos}, which the file does not have");
    for edit in edits {
        match edit {
            FileEdit::DeleteRule(i) => f
                .rules
                .get_mut(i)
                .ok_or_else(|| missing("rule", i))?
                .delete(),
            FileEdit::SetKind(i, kind) => f
                .rules
                .get_mut(i)
                .ok_or_else(|| missing("rule", i))?
                .set_kind(&kind),
            FileEdit::SetAttr(i, key, value) => {
                let r = f.rules.get_mut(i).ok_or_else(|| missing("rule", i))?;
                match expr_from_value(&value) {
                    Some(e) => r.set_attr(&key, e),
                    None => r.del_attr(&key),
                }
            }
            FileEdit::DelAttr(i, key) => f
                .rules
                .get_mut(i)
                .ok_or_else(|| missing("rule", i))?
                .del_attr(&key),
            FileEdit::FlattenAttr(i, key) => {
                let r = f.rules.get_mut(i).ok_or_else(|| missing("rule", i))?;
                if let Some(flat) = r.attr(&key).and_then(crate::merge::flatten_expr) {
                    r.set_attr(&key, starlark_cst::Expr::List(Box::new(flat)));
                }
            }
            FileEdit::Squash { src, dst } => {
                let from = f
                    .rules
                    .get(src)
                    .ok_or_else(|| missing("rule", src))?
                    .clone();
                let to = f.rules.get_mut(dst).ok_or_else(|| missing("rule", dst))?;
                match crate::merge::squash_rules(&from, to, &path) {
                    Ok(()) => f.rules[src].delete(),
                    Err(e) => log.push(e),
                }
            }
            FileEdit::DeleteLoad(i) => f
                .loads
                .get_mut(i)
                .ok_or_else(|| missing("load", i))?
                .delete(),
            FileEdit::AddSymbol(i, s) => f
                .loads
                .get_mut(i)
                .ok_or_else(|| missing("load", i))?
                .add(&s),
            FileEdit::RemoveSymbol(i, s) => f
                .loads
                .get_mut(i)
                .ok_or_else(|| missing("load", i))?
                .remove(&s),
            FileEdit::InsertLoad {
                name,
                symbols,
                index,
            } => {
                let mut l = Load::new(&name);
                for s in &symbols {
                    l.add(s);
                }
                f.insert_load(l, index);
            }
        }
    }
    f.sync();
    Ok(())
}

/// The files of a directory each of `spec`'s source groups claims
/// ([`orion_axl::values::SourceMatcher::matches`]), in the directory's file
/// order. The directory's BUILD file, any of `build_file_names`, is no source
/// of any group.
fn sources(
    spec: &LanguageSpec,
    files: &[String],
    build_file_names: &[String],
) -> Vec<(String, Vec<String>)> {
    spec.sources
        .iter()
        .map(|(group, m)| {
            let claimed = files
                .iter()
                .filter(|f| !build_file_names.contains(f))
                .filter(|f| m.matches(f))
                .cloned()
                .collect();
            (group.clone(), claimed)
        })
        .collect()
}

/// What generation left of an updated directory: its rules and its file
/// after `fix` and `map_kind`.
#[derive(Clone)]
struct Generated {
    rules_gen: Vec<Rule>,
    empty: Vec<Rule>,
    file: Option<File>,
    /// `map_kind` replacements applied here.
    mapped_kinds: Vec<MappedKind>,
    /// Kind info of the kinds replacements map to.
    mapped_kind_info: BTreeMap<String, Arc<KindInfo>>,
    /// `alias_kind` with replacements applied.
    aliased: BTreeMap<String, String>,
    /// Every replacement in effect here, for indexing and resolution.
    state_mapped: Vec<MappedKind>,
}

/// An updated directory's merged state.
#[derive(Clone)]
struct Visited {
    rel: String,
    config: Arc<Config>,
    rules_gen: Vec<GenRule>,
    empty: Vec<Rule>,
    file: File,
    mapped_kinds: Vec<MappedKind>,
    mapped_kind_info: BTreeMap<String, Arc<KindInfo>>,
    aliased: BTreeMap<String, String>,
    state_mapped: Vec<MappedKind>,
    /// The package's regular files, `ctx.files` of `resolve`.
    files: Arc<Vec<String>>,
}

/// A directory the run visited.
struct Dir {
    visit: Visit<Config>,
    /// What generation reads of its sources, per language.
    srcs: Arc<Vec<LangSources>>,
    /// Boxed, as `visited` is, since a run holds every directory's `Dir` and
    /// a directory holds at most one of the two at a time.
    generated: Option<Box<Generated>>,
    visited: Option<Box<Visited>>,
    /// Messages to report when the walk's are.
    events: Vec<Event>,
    /// `map_kind` lookup errors, reported with the walk's.
    walk_errors: Vec<Coded>,
    /// The index records of what languages provided here, indexed before
    /// the directory's rules; a one-shot run's indexing takes them.
    provided: Vec<Record>,
    /// Its results in a cycle of a watch session.
    entries: memo::Entries,
}

/// The run's shared, read-only state.
struct Run {
    langs: Languages,
    files: Arc<RepoFiles>,
    profile: Arc<bazel_starlark::Profile>,
    root: PathBuf,
    merge: MergeOptions,
    should_fix: bool,
    /// Module name to apparent repository name, from `MODULE.bazel`.
    apparent: Arc<BTreeMap<String, String>>,
    /// The repositories of the repository configuration, `ctx.repos`.
    repos: Arc<Vec<Arc<RuleView>>>,
    /// Whether the repository builds with Bzlmod, `ctx.bzlmod`.
    bzlmod: bool,
    /// `ctx.index`: `all`, `lazy` or `none`.
    index: &'static str,
    /// Whom the merge gives an existing value holding a glob, as every
    /// directory's configuration says.
    globs: GlobMode,
}

/// The base name of directory `rel` of the repository at `root`, as Go's
/// `filepath.Base` of the directory's absolute path.
fn dir_name(root: &Path, rel: &str) -> String {
    match rel.rsplit('/').next() {
        Some(base) if !rel.is_empty() => base.to_owned(),
        _ => root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_owned()),
    }
}

/// What callbacks may read of the repository's files: the walk's listing,
/// extended on demand, each language's extractions, run through the
/// extraction cache, and the file system as it is, for `ctx.list_dir`,
/// `ctx.read_build_file` and `ctx.glob`.
struct RepoFiles {
    root: PathBuf,
    cache: Arc<Cache>,
    /// The walk's directory listings, shared with the walk.
    dirs: DirCache,
    /// Each language's extractions by key, in run order.
    extract: Vec<Vec<(String, Arc<orion_extract::Compiled>)>>,
    /// How `ctx.read_build_file` parses.
    profile: Arc<bazel_starlark::Profile>,
    /// The languages' kind info by kind, which answers the ownership query
    /// on the rules of a file `ctx.read_build_file` reads, their kinds as
    /// written.
    kinds: BTreeMap<String, Arc<KindInfo>>,
    /// Whom the run's merge gives a value holding a glob, which the
    /// ownership query on those rules answers with.
    globs: GlobMode,
}

impl RepoFiles {
    /// `ctx.extract(key, path)` for language `li`: the extraction runs on any
    /// file, whatever its filter.
    fn extract(
        &self,
        li: usize,
        key: &str,
        path: &str,
    ) -> Result<Option<Arc<orion_extract::Value>>, String> {
        let Some((_, compiled)) = self.extract[li].iter().find(|(k, _)| k == key) else {
            let keys: Vec<&str> = self.extract[li].iter().map(|(k, _)| k.as_str()).collect();
            return Err(format!(
                "ctx.extract: no extraction {key:?} is declared (declared: {})",
                keys.join(", ")
            ));
        };
        let clean = walk::clean(path);
        if clean == ".." || clean.starts_with("../") || clean.starts_with('/') {
            return Ok(None);
        }
        let abs = self.root.join(&clean);
        if !abs.is_file() {
            return Ok(None);
        }
        self.dirs.note_read(&clean);
        let mut unfiltered = (**compiled).clone();
        unfiltered.spec.filter = None;
        let job = FileJob {
            path: abs,
            rel: clean,
            extractions: vec![Arc::new(unfiltered)],
        };
        match orion_extract::extract(&self.cache, std::slice::from_ref(&job), 1)
            .pop()
            .and_then(|mut r| r.pop())
            .flatten()
        {
            Some(Outcome::Value(v)) => Ok(Some(v)),
            Some(Outcome::Error(e)) => Err(format!("extract {key:?} of {path}: {e}")),
            Some(Outcome::Skipped) | None => Ok(None),
        }
    }

    /// `ctx.has_file(path)`.
    fn has_file(&self, path: &str) -> bool {
        self.dirs.has_file(path)
    }

    /// `ctx.glob` in package `pkg`, whose directory's walk configuration
    /// `wc` says which directories Bazel ignores: `g` expanded as Bazel
    /// expands it, each directory it read recorded in `rec`.
    fn glob(&self, wc: &WalkConfig, pkg: &str, g: &Glob, rec: &Rec) -> Vec<String> {
        let ignored = |p: &str| wc.bazel_ignores_dir(p);
        let tree = Tree {
            root: &self.root,
            pkg,
            ignored_dir: &ignored,
        };
        let mut note = |d: &str| {
            let rel = walk::join(pkg, d);
            self.dirs.note_read(&rel);
            memo::note(rec, || Read::Dir(rel));
        };
        tree.expand_noting(g, &mut note).into_iter().collect()
    }

    /// `ctx.dir(rel, ignore_errors)`.
    fn dir(&self, rel: &str, ignore_errors: bool) -> Option<Files> {
        self.dirs.listing(rel, ignore_errors).map(|info| Files {
            regular: info.regular_files.clone(),
            subdirs: info.subdirs.clone(),
            generated: info.gen_files.clone(),
            build_file_name: info.build_file_name.clone(),
        })
    }

    /// `rel` under the root, refusing absolute paths and `..`.
    fn path(&self, rel: &str) -> Result<PathBuf, String> {
        let p = Path::new(rel);
        if p.is_absolute()
            || p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!("{rel:?} is not a path inside the repository"));
        }
        Ok(self.root.join(p))
    }

    /// `ctx.list_dir(rel)`: the directory as the file system has it.
    fn list_dir(&self, rel: &str) -> Result<Option<orion_axl::DirListing>, String> {
        let path = self.path(rel)?;
        self.dirs.note_read(rel);
        let entries = match std::fs::read_dir(&path) {
            Ok(e) => e,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut listing = orion_axl::DirListing::default();
        for e in entries {
            let e = e.map_err(|e| format!("{}: {e}", path.display()))?;
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                listing.dirs.push(name);
            } else {
                listing.files.push(name);
            }
        }
        listing.files.sort();
        listing.dirs.sort();
        Ok(Some(listing))
    }

    /// `ctx.read_build_file(path)`: the file parsed, or None.
    fn read_build_file(&self, rel: &str) -> Result<Option<Arc<BuildFileView>>, String> {
        let path = self.path(rel)?;
        if !path.is_file() {
            return Ok(None);
        }
        self.dirs.note_read(rel);
        let pkg = walk::parent(rel);
        Ok(File::load(&path, pkg, &self.profile)
            .ok()
            .map(|f| build_file_view(&f, &self.root, &self.kinds, &KindState::none(self.globs))))
    }
}

/// A host answering `ctx.apparent_name` only.
struct NamesHost(Arc<BTreeMap<String, String>>);

impl Host for NamesHost {
    fn apparent_name(&self, module: &str) -> String {
        self.0.get(module).cloned().unwrap_or_default()
    }
}

/// The host of a `configure` call of language `lang`.
struct ConfigureHost {
    names: Arc<BTreeMap<String, String>>,
    files: Arc<RepoFiles>,
    lang: usize,
    rec: Rec,
}

impl Host for ConfigureHost {
    fn apparent_name(&self, module: &str) -> String {
        self.names.get(module).cloned().unwrap_or_default()
    }

    fn extract(&self, key: &str, path: &str) -> Result<Option<Arc<orion_extract::Value>>, String> {
        memo::note(&self.rec, || Read::File(memo::rel_path(path)));
        self.files.extract(self.lang, key, path)
    }

    fn has_file(&self, path: &str) -> Result<bool, String> {
        memo::note(&self.rec, || Read::File(memo::rel_path(path)));
        Ok(self.files.has_file(path))
    }

    fn list_dir(&self, rel: &str) -> Result<Option<orion_axl::DirListing>, String> {
        memo::note(&self.rec, || Read::Dir(memo::rel_path(rel)));
        self.files.list_dir(rel)
    }

    fn read_build_file(&self, path: &str) -> Result<Option<Arc<BuildFileView>>, String> {
        memo::note(&self.rec, || Read::File(memo::rel_path(path)));
        self.files.read_build_file(path)
    }
}

/// The host of a `generate_rules` call: `ctx.match` matches against the
/// directory's BUILD file as the merge will.
struct GenerateHost {
    names: Arc<BTreeMap<String, String>>,
    files: Arc<RepoFiles>,
    lang: usize,
    /// The language's name and the directory generated, for reporting.
    lang_name: String,
    rel: String,
    /// Extraction failures of the directory's sources, reported once per
    /// file and extraction whichever language reads them first.
    extract_errors: Arc<Mutex<ExtractErrors>>,
    rules: Arc<Vec<Rule>>,
    kinds: Vec<Arc<KindInfo>>,
    alias_map: BTreeMap<String, String>,
    kind_map: BTreeMap<String, MappedKind>,
    /// The directory's walk configuration, for `ctx.glob`.
    walk: Arc<WalkConfig>,
    rec: Rec,
}

impl Host for GenerateHost {
    fn apparent_name(&self, module: &str) -> String {
        self.names.get(module).cloned().unwrap_or_default()
    }

    fn match_rule(
        &self,
        kind: &str,
        name: &str,
        attrs: &[(String, AttrValue)],
    ) -> Result<Option<usize>, String> {
        let info = self
            .kinds
            .iter()
            .find(|k| k.name == kind)
            .map(|k| (**k).clone())
            .or_else(|| generic_kind(kind))
            .unwrap_or_default();
        let mut r = Rule::new(kind, name);
        for (k, v) in attrs {
            if let Some(e) = expr_from_value(v) {
                r.set_attr(k, e);
            }
        }
        Ok(find_match(&self.rules, &r, &info, true, &self.alias_map).unwrap_or(None))
    }

    fn extract(&self, key: &str, path: &str) -> Result<Option<Arc<orion_extract::Value>>, String> {
        memo::note(&self.rec, || Read::File(memo::rel_path(path)));
        self.files.extract(self.lang, key, path)
    }

    fn extract_source(&self, path: &str) -> Extracted {
        let rel_path = walk::join(&self.rel, path);
        memo::note(&self.rec, || Read::File(rel_path.clone()));
        let compiled = &self.files.extract[self.lang];
        if compiled.is_empty() {
            return Vec::new();
        }
        let job = FileJob {
            path: self.files.root.join(&self.rel).join(path),
            rel: path.to_owned(),
            extractions: compiled.iter().map(|(_, c)| c.clone()).collect(),
        };
        let results = orion_extract::extract(&self.files.cache, std::slice::from_ref(&job), 1)
            .pop()
            .unwrap_or_default();
        compiled
            .iter()
            .zip(results)
            .map(|((key, c), outcome)| {
                let value = match outcome {
                    Some(Outcome::Value(v)) => Some(v),
                    Some(Outcome::Error(e)) => {
                        let mut errs = self.extract_errors.lock().unwrap();
                        if errs.reported.insert((rel_path.clone(), *c.key())) {
                            errs.events.push(Event::error(Coded::new(
                                failure::EXTRACT,
                                format!(
                                    "{rel_path}: extract {key:?} of language {}: {e}",
                                    self.lang_name
                                ),
                            )));
                        }
                        None
                    }
                    Some(Outcome::Skipped) | None => None,
                };
                (key.clone(), value)
            })
            .collect()
    }

    fn has_file(&self, path: &str) -> Result<bool, String> {
        memo::note(&self.rec, || Read::File(memo::rel_path(path)));
        Ok(self.files.has_file(path))
    }

    fn map_kind(&self, kind: &str) -> Result<Option<String>, String> {
        Ok(self.kind_map.get(kind).map(|m| m.kind_name.clone()))
    }

    fn alias_kind(&self, kind: &str) -> Result<Option<String>, String> {
        Ok(self.alias_map.get(kind).cloned())
    }

    fn dir(&self, rel: &str, ignore_errors: bool) -> Result<Option<Files>, String> {
        memo::note(&self.rec, || Read::Dir(memo::rel_path(rel)));
        Ok(self.files.dir(rel, ignore_errors))
    }

    fn glob(&self, g: &Glob) -> Result<Vec<String>, String> {
        Ok(self.files.glob(&self.walk, &self.rel, g, &self.rec))
    }

    fn list_dir(&self, rel: &str) -> Result<Option<orion_axl::DirListing>, String> {
        memo::note(&self.rec, || Read::Dir(memo::rel_path(rel)));
        self.files.list_dir(rel)
    }

    fn read_build_file(&self, path: &str) -> Result<Option<Arc<BuildFileView>>, String> {
        memo::note(&self.rec, || Read::File(memo::rel_path(path)));
        self.files.read_build_file(path)
    }
}

/// The host of an `imports` or `resolve` call for the rule `from` of
/// language `lang_index`; `ctx.find` needs the finished index.
struct RuleHost {
    names: Arc<BTreeMap<String, String>>,
    files: Arc<RepoFiles>,
    lang_index: usize,
    resolve: Arc<ResolveConfig>,
    /// How each language resolves, by name, for `ctx.override` of this
    /// language and of the `find` callbacks it calls.
    resolution: Arc<BTreeMap<String, Resolution>>,
    index: Option<Arc<RuleIndex>>,
    from: Label,
    /// The walk configuration of `from`'s directory, for `ctx.glob`.
    walk: Arc<WalkConfig>,
    rec: Rec,
}

impl Host for RuleHost {
    fn apparent_name(&self, module: &str) -> String {
        self.names.get(module).cloned().unwrap_or_default()
    }

    fn override_label(
        &self,
        lang: &str,
        imp: &str,
        from_lang: &str,
    ) -> Result<Option<String>, String> {
        let m = self.resolution.get(from_lang).copied().unwrap_or_default();
        Ok(self
            .resolve
            .find(lang, imp, from_lang, m)
            .map(|l| l.to_string()))
    }

    fn find(&self, q: &FindQuery<'_>) -> Result<FindAnswer, CodedFailure> {
        let Some(index) = &self.index else {
            return Err(q.unavailable().into());
        };
        let scope = find_scope(q.provider, q.from_lang);
        let answer = find_in(
            index, q.lang, q.imp, scope, &self.from, q.multiple, q.lacking,
        );
        memo::note_lookup(&self.rec, || memo::Lookup {
            lang: q.lang.to_owned(),
            imp: q.imp.to_owned(),
            provider: q.provider.map(str::to_owned),
            from_lang: q.from_lang.to_owned(),
            from: self.from.clone(),
            multiple: q.multiple,
            lacking: q.lacking,
            answer: answer.clone(),
        });
        answer.map(|(a, _)| a)
    }

    fn relative(&self, label: &str) -> Result<String, String> {
        let l =
            Label::parse_unchecked(label).map_err(|e| format!("ctx.relative({label:?}): {e}"))?;
        Ok(l.rel(&self.from.repo, &self.from.pkg).to_string())
    }

    fn is_self(&self, label: &str) -> Result<bool, String> {
        let l =
            Label::parse_unchecked(label).map_err(|e| format!("ctx.is_self({label:?}): {e}"))?;
        Ok(self.from.same(&l))
    }

    fn extract(&self, key: &str, path: &str) -> Result<Option<Arc<orion_extract::Value>>, String> {
        memo::note(&self.rec, || Read::File(memo::rel_path(path)));
        self.files.extract(self.lang_index, key, path)
    }

    fn has_file(&self, path: &str) -> Result<bool, String> {
        memo::note(&self.rec, || Read::File(memo::rel_path(path)));
        Ok(self.files.has_file(path))
    }

    fn dir(&self, rel: &str, ignore_errors: bool) -> Result<Option<Files>, String> {
        memo::note(&self.rec, || Read::Dir(memo::rel_path(rel)));
        Ok(self.files.dir(rel, ignore_errors))
    }

    fn glob(&self, g: &Glob) -> Result<Vec<String>, String> {
        Ok(self.files.glob(&self.walk, &self.from.pkg, g, &self.rec))
    }
}

/// Whose records `ctx.find` of language `from_lang` reads: those language
/// `provider` indexed, or with no provider, those a lookup of `from_lang`
/// reads.
pub(crate) fn find_scope<'a>(provider: Option<&'a str>, from_lang: &'a str) -> Scope<'a> {
    match provider {
        Some(p) => Scope::Of(p),
        None => Scope::For(from_lang),
    }
}

/// What `ctx.find` answers a callback resolving `from` for the rules of
/// `index` a lookup in `scope` reads that provide `imp` of import language
/// `lang` (see [`lookup::find`]), with the imports the deferred providers
/// it met looked up; with `lacking`, the rules lacking `imp` instead
/// ([`RuleIndex::lacking`]), which meet no deferred provider.
fn find_in(
    index: &RuleIndex,
    lang: &str,
    imp: &str,
    scope: Scope<'_>,
    from: &Label,
    multiple: bool,
    lacking: bool,
) -> Result<(FindAnswer, Vec<ImportSpec>), CodedFailure> {
    let found = |r: &FindResult| Found {
        self_import: r.is_self_import(from),
        label: r.label.to_string(),
        embeds: r.embeds.iter().map(Label::to_string).collect(),
        lacks: None,
        lacks_in: Vec::new(),
    };
    if lacking {
        let spec = ImportSpec {
            lang: lang_name(lang),
            imp: imp.to_owned(),
        };
        let found = index
            .lacking(&spec, scope)
            .map(|(r, l)| Found {
                lacks: Some(l.file.clone()),
                lacks_in: l.attrs.clone(),
                ..found(&r)
            })
            .collect();
        return Ok((
            FindAnswer {
                found,
                unresolved: Vec::new(),
            },
            Vec::new(),
        ));
    }
    let a = lookup::find(index, lang, imp, scope, from, multiple)?;
    let found = a.found.iter().map(found).collect();
    Ok((
        FindAnswer {
            found,
            unresolved: a.unresolved,
        },
        a.specs,
    ))
}

/// Saves the extraction cache, which generation's reads of sources filled,
/// and notes its counts in the timings.
fn save_extract_cache(cache: &Cache, st: &mut State) {
    orion_axl::timing::note(|| {
        let c = cache.take_counts();
        format!(
            "extraction cache: {} hits, {} misses, {} stat hits",
            c.hits, c.misses, c.stat_hits
        )
    });
    let _timed = orion_axl::timing::stage("generate.save");
    if let Err(e) = cache.save() {
        st.rep
            .report(Event::Log(format!("saving the extraction cache: {e}")));
    }
}

/// What generation reads of a directory's sources for one language: the
/// files each source group claims. Their extractions run when a callback
/// first reads them ([`GenerateHost`]'s `extract_source`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LangSources {
    groups: Vec<(String, Vec<String>)>,
}

/// The extraction failures a directory's generation reported, and which
/// (file, extraction) they were, so each is reported once.
#[derive(Default)]
struct ExtractErrors {
    reported: BTreeSet<(String, [u8; 32])>,
    events: Vec<Event>,
}

/// Each visit's sources per language: for a directory to update and a
/// language enabled there, the files its source groups claim. Nothing is
/// read or extracted here: a source's extractions run when a callback
/// first reads them, so a file nobody reads is never parsed.
fn extract_sources(run: &Run, visits: &[&Visit<Config>]) -> Vec<Vec<LangSources>> {
    let n = run.langs.langs.len();
    let mut out = vec![vec![LangSources::default(); n]; visits.len()];
    for (vi, v) in visits.iter().enumerate() {
        if !v.update {
            continue;
        }
        for (li, lang) in run.langs.langs.iter().enumerate() {
            if !v.config.runs(li, &lang.spec.name) {
                continue;
            }
            out[vi][li].groups = sources(
                &lang.spec,
                &v.regular_files,
                &v.config.valid_build_file_names,
            );
        }
    }
    out
}

/// What a session changes as its stages run.
struct State {
    rep: Reporter,
    walker: Walker<Config>,
    /// Every directory visited, by id, in visit order.
    dirs: Vec<Dir>,
    /// Every directory configured, parents first.
    configured: Vec<String>,
    /// Each language's configuration of each configured directory.
    lang_of: BTreeMap<String, Vec<Arc<LangConfig>>>,
    /// What configuring languages said, and its directive errors, in
    /// configuration order, until reported.
    config_events: Vec<(Vec<Event>, Vec<Coded>)>,
    /// Errors listing and configuring directories.
    walk_errors: Vec<Coded>,
    /// What the walks logged after their last visits.
    walk_log: Vec<walk::Logged>,
    /// How many directories' messages were reported.
    reported_dirs: usize,
    index: RuleIndex,
    finished: Option<Arc<RuleIndex>>,
    patch: String,
    /// Why the run could not go on.
    fatal: Option<Coded>,
    /// Whether the run stopped on a failure it has reported, as a language
    /// whose `configure` failed stops it.
    stopped: bool,
    /// The updated directories generated anew rather than carried over from
    /// the previous cycle.
    regenerated: Vec<String>,
    /// The files written, relative to the root, with what was written.
    written: Vec<(String, Vec<u8>)>,
    /// Whether the walk could not list a directory or parse its BUILD file,
    /// so the run may not have reached every BUILD file.
    walk_failed: bool,
    /// Whether every language's `on_finish` has run, so a later call of the
    /// stage does nothing.
    finished_langs: bool,
}

/// Why a migration run withholds the directive when it could not write a
/// file.
const COULD_NOT_WRITE: &str = "the run could not write every file: fix the errors logged above";

/// What the migration's scan of the BUILD files a run does not regenerate
/// found ([`Base::unregenerated_globs`]).
#[derive(Default)]
struct Scan {
    /// The files to mark, each by path from the root with the file and its
    /// content marked in place ([`merge::keep_globs_in_source`]).
    marked: Vec<(String, File, Vec<u8>)>,
    /// The files with a glob to mark that the run does not write, each as
    /// a line naming it, why, and what the user can do instead.
    unwritten: Vec<String>,
    /// Why a file or directory could not be read.
    errors: Vec<String>,
}

/// The first of the directories from the root down to `rel`, relative to
/// `root`, whose path resolves outside `real_root`: the link through which
/// the package `rel` lies outside the repository, or `rel` itself when only
/// its BUILD file links out.
fn outside_link(root: &Path, real_root: &Path, rel: &str) -> String {
    let mut prefix = String::new();
    for c in rel.split('/') {
        prefix = walk::join(&prefix, c);
        if root
            .join(&prefix)
            .canonicalize()
            .is_ok_and(|p| !p.starts_with(real_root))
        {
            return prefix;
        }
    }
    rel.to_owned()
}

/// `items` as a list in prose: `a`, `a and b`, `a, b and c`.
fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// A run's read-only setup, which the cycles of a watch session share.
pub(crate) struct Base {
    run: Run,
    options: Options,
    mode: WalkMode,
    threads: usize,
    root_config: Config,
    /// Each language's root configuration, before the root's directives.
    root_lang: Vec<Arc<LangConfig>>,
    /// Every directive a reader knows; see [`Languages::known_directives`].
    known: BTreeMap<String, bool>,
    extract_cache: Arc<Cache>,
    /// The directories to update, relative to the root.
    rels: Vec<String>,
    /// The directory listings, shared with `run.files`.
    dir_cache: DirCache,
    /// What setting up logged, which every run reports first.
    setup_log: Vec<String>,
    /// The files the repository configuration was read from, absolute.
    setup_files: Vec<PathBuf>,
    /// The profile the run was asked to format with, which a root
    /// `format_profile` directive replaces in `options`.
    requested_profile: Arc<bazel_starlark::Profile>,
}

impl Base {
    /// The repository root.
    pub(crate) fn root(&self) -> &Path {
        &self.run.root
    }

    /// The directory listings.
    pub(crate) fn dir_cache(&self) -> &DirCache {
        &self.dir_cache
    }

    /// The extraction cache.
    pub(crate) fn extract_cache(&self) -> &Cache {
        &self.extract_cache
    }

    /// The BUILD files Bazel reads, other than `regenerated`, in which
    /// [`merge::keep_globs`] marks a glob value in an attribute of `attrs`.
    /// A file read through links is the one at its resolved path, so a file
    /// that two packages read, or that the run regenerates under another
    /// path, is scanned at most once. The run writes no file outside the
    /// repository, whatever links lead to it, and none it cannot open for
    /// writing (checked in every mode, so a diff shows what a fix would
    /// do): such a file is left as it is and named in [`Scan::unwritten`]
    /// by every path Bazel reads it through, in sorted order, each of which
    /// `.bazelignore` would have to leave out.
    fn unregenerated_globs(&self, regenerated: &HashSet<&Path>, attrs: &BTreeSet<String>) -> Scan {
        let mut scan = Scan::default();
        let ignored = |p: &str| self.root_config.walk.bazel_ignores_dir(p);
        let real_root = self
            .run
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.run.root.clone());
        let mut seen: HashSet<PathBuf> = regenerated
            .iter()
            .map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
            .collect();
        let files = walk::bazel_build_files(&self.run.root, &ignored, &mut scan.errors);
        let mut reached: HashMap<&Path, Vec<&walk::BazelBuildFile>> = HashMap::new();
        for b in &files {
            reached.entry(&b.real).or_default().push(b);
        }
        for b in &files {
            if !seen.insert(b.real.clone()) {
                continue;
            }
            let path = self.run.root.join(&b.rel).join(b.name);
            let f = match File::load(&path, &b.rel, &self.run.profile) {
                Ok(f) => f,
                Err(LoadError::Io(e)) => {
                    scan.errors.push(format!("{}: {e}", path.display()));
                    continue;
                }
                Err(e) => {
                    scan.errors.push(e.to_string());
                    continue;
                }
            };
            let Some(content) = merge::keep_globs_in_source(&f, attrs) else {
                continue;
            };
            let rel = walk::join(&b.rel, b.name);
            let paths = &reached[b.real.as_path()];
            let names: Vec<String> = paths.iter().map(|p| walk::join(&p.rel, p.name)).collect();
            let outside = !b.real.starts_with(&real_root);
            let (why, writable) = if outside {
                (
                    format!(
                        "{} {} {}, and the run writes no file outside the repository",
                        and_list(&names),
                        if names.len() == 1 { "is" } else { "are" },
                        b.real.display()
                    ),
                    false,
                )
            } else {
                match std::fs::OpenOptions::new().write(true).open(&b.real) {
                    Ok(_) => {
                        scan.marked.push((rel, f, content));
                        continue;
                    }
                    Err(e) => (
                        format!("{} cannot be written ({e})", and_list(&names)),
                        true,
                    ),
                }
            };
            let mut ignore: Vec<String> = Vec::new();
            for p in paths {
                let dir = if outside {
                    outside_link(&self.run.root, &real_root, &p.rel)
                } else {
                    p.rel.clone()
                };
                if !dir.is_empty() && !ignore.contains(&dir) {
                    ignore.push(dir);
                }
            }
            let at: Vec<String> = merge::globs_to_keep_in(&f, attrs)
                .into_iter()
                .map(|(k, line)| format!("{k} (line {line})"))
                .collect();
            let mut fixes = Vec::new();
            if writable {
                fixes.push("make it writable".to_owned());
            }
            fixes.push(format!("add # keep to {} there yourself", at.join(", ")));
            if !ignore.is_empty() {
                fixes.push(format!("add {} to .bazelignore", and_list(&ignore)));
            }
            let last = fixes.pop().expect("one fix at least");
            let fixes = if fixes.is_empty() {
                last
            } else {
                format!("{}, or {last}", fixes.join(", "))
            };
            scan.unwritten.push(format!("{why}: {fixes}"));
        }
        scan
    }

    /// Whether a change of `rel`, relative to the root, changes the setup
    /// itself: `rel` is `MODULE.bazel`, `REPO.bazel`, `.bazelignore`, a
    /// WORKSPACE file or a file the repository configuration was read from,
    /// a root BUILD file that now pins another formatting profile or
    /// gains or loses the `glob_ownership` directive, or one of the
    /// directories to update or a directory above one.
    pub(crate) fn changes_setup(&self, rel: &str) -> bool {
        const FILES: &[&str] = &[
            "MODULE.bazel",
            "REPO.bazel",
            ".bazelignore",
            "WORKSPACE",
            "WORKSPACE.bazel",
            "WORKSPACE.bzlmod",
        ];
        let repins = || {
            self.options.build_file_names.iter().any(|n| n == rel)
                && (config::pinned_profile(
                    &self.run.root,
                    &self.options.build_file_names,
                    &self.requested_profile,
                )
                .map_or(true, |p| p.name != self.options.profile.name)
                    || config::root_globs(
                        &self.run.root,
                        &self.options.build_file_names,
                        &self.options.profile,
                    ) != (self.root_config.globs == GlobMode::Generator))
        };
        FILES.contains(&rel)
            || repins()
            || self.setup_files.iter().any(|f| {
                f.strip_prefix(&self.run.root)
                    .is_ok_and(|p| p == Path::new(rel))
            })
            || self
                .rels
                .iter()
                .any(|d| d == rel || d.strip_prefix(rel).is_some_and(|r| r.starts_with('/')))
    }
}

/// One run: its setup, the previous cycle's results when it is a cycle of a
/// watch session, and its state.
struct Session {
    base: Arc<Base>,
    memo: Option<memo::Memo>,
    state: Mutex<State>,
}

impl std::ops::Deref for Session {
    type Target = Base;

    fn deref(&self) -> &Base {
        &self.base
    }
}

impl Session {
    /// Sets a run up, or returns why it cannot run with what was reported
    /// so far.
    fn new(
        specs: &[LanguageSpec],
        options: &Options,
        render: bool,
    ) -> Result<Session, (Reporter, String)> {
        let base = Base::new(specs, options, render)?;
        Ok(Session::with(Arc::new(base), None))
    }

    /// A run with setup `base`, reusing what `memo` holds of the previous
    /// cycle's results.
    fn with(base: Arc<Base>, memo: Option<memo::Memo>) -> Session {
        let mut rep = Reporter::new(&base.options);
        for l in &base.setup_log {
            rep.report(Event::Log(l.clone()));
        }
        let walker = Walker::new(base.dir_cache.clone(), &base.rels);
        Session {
            base,
            memo,
            state: Mutex::new(State {
                rep,
                walker,
                dirs: Vec::new(),
                configured: Vec::new(),
                lang_of: BTreeMap::new(),
                config_events: Vec::new(),
                walk_errors: Vec::new(),
                walk_log: Vec::new(),
                reported_dirs: 0,
                index: RuleIndex::default(),
                finished: None,
                patch: String::new(),
                fatal: None,
                stopped: false,
                regenerated: Vec::new(),
                written: Vec::new(),
                walk_failed: false,
                finished_langs: false,
            }),
        }
    }
}

impl Base {
    /// Sets a run up, or returns why it cannot run with what was reported
    /// so far.
    fn new(
        specs: &[LanguageSpec],
        options: &Options,
        render: bool,
    ) -> Result<Base, (Reporter, String)> {
        let mut rep = Reporter::new(options);
        macro_rules! check {
            ($e:expr) => {
                match $e {
                    Ok(v) => v,
                    Err(e) => return Err((rep, e.into())),
                }
            };
        }
        let (work_dir, resolved_work_dir) = check!(work_dirs(options));
        let root = check!(repo_root(options, &work_dir));
        let profile = check!(config::pinned_profile(
            &root,
            &options.build_file_names,
            &options.profile
        ));
        let requested_profile = options.profile.clone();
        let pinned;
        let options = if Arc::ptr_eq(&profile, &options.profile) {
            options
        } else {
            pinned = Options {
                profile,
                ..options.clone()
            };
            &pinned
        };
        let repo_name = check!(
            config::repo_name(&root).map_err(|e| format!("failed to extract repository name: {e}"))
        );
        let apparent = check!(
            config::apparent_names(&root).map_err(|e| format!("failed to parse MODULE.bazel: {e}"))
        );
        let main_repo_names = check!(
            config::main_repo_names(&root)
                .map_err(|e| format!("failed to parse MODULE.bazel: {e}"))
        );

        if options.patch.is_some() && options.mode != Mode::Diff {
            let mode = match options.mode {
                Mode::Fix => "fix",
                Mode::Print => "print",
                Mode::Diff => "diff",
            };
            return Err((rep, format!("-patch set but -mode is {mode}, not diff")));
        }
        let dirs: Vec<String> = if options.dirs.is_empty() {
            vec![".".to_owned()]
        } else {
            options.dirs.clone()
        };
        let mut rels = Vec::new();
        for arg in &dirs {
            let dir = check!(canonical(&go_join(&work_dir, Path::new(arg)), arg));
            let Ok(rel) = dir.strip_prefix(&root) else {
                return Err((
                    rep,
                    format!("{arg}: not a subdirectory of repo root {}", root.display()),
                ));
            };
            rels.push(rel.to_string_lossy().replace('\\', "/"));
        }
        let index_all = options.index == Index::All;
        let recurse = match options.recursive {
            Recursive::True => true,
            Recursive::False => false,
            Recursive::Auto => options.dirs.is_empty(),
        };
        let mode = match (recurse, index_all) {
            _ if render => WalkMode::VisitAllUpdateSubdirs,
            (true, true) => WalkMode::VisitAllUpdateSubdirs,
            (false, true) => WalkMode::VisitAllUpdateDirs,
            (true, false) => WalkMode::UpdateSubdirs,
            (false, false) => WalkMode::UpdateDirs,
        };

        let langs = check!(
            Languages::new(
                specs,
                &orion_extract::Context {
                    starlark: options.profile.features
                }
            )
            .map_err(|e| e.to_string())
        );
        let globs = if config::root_globs(&root, &options.build_file_names, &options.profile) {
            GlobMode::Generator
        } else if !render
            && recurse
            && rels.iter().any(String::is_empty)
            && options.langs.is_empty()
            && options.excludes.is_empty()
            && langs.langs.iter().any(|l| l.spec.generates_globs)
        {
            GlobMode::Migrate
        } else {
            GlobMode::User
        };
        let mut setup_log = Vec::new();
        let root_walk = Arc::new(WalkConfig::root(
            &root,
            &options.excludes,
            &options.build_file_names,
            options.gitignore,
            &mut setup_log,
        ));
        for l in &setup_log {
            rep.report(Event::Log(l.clone()));
        }
        let flags: Vec<Directive> = options
            .flag_directives
            .iter()
            .map(|(key, value)| Directive {
                key: key.clone(),
                value: value.clone(),
                prefix: Prefix::Aspect,
            })
            .collect();
        let mut root_lang: Vec<Arc<LangConfig>> = Vec::with_capacity(langs.langs.len());
        for l in &langs.langs {
            let (values, errs) = typed_values(&l.spec.directives, &[], &flags);
            if let Some(e) = errs.into_iter().next() {
                return Err((rep, e));
            }
            root_lang.push(Arc::new(LangConfig {
                values: Arc::new(values),
                data: orion_axl::Data::default(),
                disabled: false,
            }));
        }
        let apparent = Arc::new(apparent);
        let root_config = Config {
            repo_root: root.clone(),
            repo_name,
            valid_build_file_names: options.build_file_names.clone(),
            should_fix: options.fix,
            strict: options.strict,
            index_libraries: options.index != Index::None,
            index_lazy: options.index == Index::Lazy,
            kind_map: BTreeMap::new(),
            alias_map: BTreeMap::new(),
            langs: options.langs.clone(),
            apparent_names: apparent.clone(),
            main_repo_names: Arc::new(main_repo_names),
            walk: root_walk.clone(),
            resolve: Arc::default(),
            lang: root_lang.clone(),
            globs,
        };
        let threads = threads(options);
        let mut known = langs.known_directives();
        if options.aspect_gazelle {
            known.insert(REMOVED_GITIGNORE.to_owned(), true);
        }
        let cache = match options
            .prefetch
            .as_ref()
            .and_then(|p| p.take(&root, &options.profile.name))
        {
            Some(cache) => cache,
            None => DirCache::new(&root, root_walk, &options.profile, options.inherit_git_env)
                .with_threads(threads),
        };
        let extract_cache = options
            .extract_cache
            .clone()
            .unwrap_or_else(|| Arc::new(Cache::in_memory()));
        let files = Arc::new(RepoFiles {
            root: root.clone(),
            cache: extract_cache.clone(),
            dirs: cache.clone(),
            extract: langs.langs.iter().map(|l| l.extract.clone()).collect(),
            profile: options.profile.clone(),
            kinds: langs.kinds.clone(),
            globs,
        });
        let bzlmod = options
            .bzlmod
            .unwrap_or_else(|| root.join("MODULE.bazel").is_file());
        let (repos, setup_files) = match &options.repo_config {
            Some(p) => {
                let path = resolved_work_dir.join(p);
                (
                    check!(crate::repos::load(&path, &options.profile)),
                    vec![path],
                )
            }
            None if bzlmod => {
                let derived = check!(crate::go_deps::config(&root).map_err(|e| format!(
                    "reading the Go repositories MODULE.bazel declares: {e:#}"
                )));
                let repos = check!(crate::repos::load_data(
                    &root.join("MODULE.bazel"),
                    derived.config.into_bytes(),
                    &options.profile
                ));
                (repos, derived.files)
            }
            None => {
                let path = config::workspace_file(&root);
                (
                    check!(crate::repos::load(&path, &options.profile)),
                    vec![path],
                )
            }
        };
        Ok(Base {
            run: Run {
                langs,
                files,
                profile: options.profile.clone(),
                root: root.clone(),
                merge: MergeOptions {
                    remove_noop_keep_comments: options.remove_noop_keep_comments
                        || (options.fix && !options.aspect_gazelle),
                    v1: options.aspect_gazelle,
                },
                should_fix: options.fix,
                apparent,
                repos: Arc::new(repos),
                bzlmod,
                index: match options.index {
                    Index::All => "all",
                    Index::Lazy => "lazy",
                    Index::None => "none",
                },
                globs,
            },
            options: options.clone(),
            mode,
            threads,
            root_config,
            root_lang,
            known,
            extract_cache,
            rels,
            dir_cache: cache,
            setup_log,
            setup_files,
            requested_profile,
        })
    }
}

impl Session {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Records why the run cannot go on, and returns its message for the
    /// driver.
    fn fatal(&self, e: Coded) -> String {
        let message = e.text.clone();
        self.state().fatal = Some(e);
        message
    }

    /// The core's configuration of directory `rel`: its parent's, plus its
    /// own core directives, with its errors and what to log. A directive no
    /// reader knows is an error, except under `aspect_gazelle` without
    /// `strict`: aspect-gazelle's Gazelle v1 core logs it and goes on, failing
    /// only under `-strict`. A malformed core directive is an error too,
    /// except under `aspect_gazelle`, where v1 logs it ([`configure_core`]).
    /// Under `aspect_gazelle`, the directive [`REMOVED_GITIGNORE`] stops the
    /// run, as aspect-gazelle's runner does.
    fn configure_core(
        &self,
        parent: &Config,
        rel: &str,
        f: Option<&File>,
        wc: &Arc<WalkConfig>,
    ) -> Result<(Config, Vec<Coded>, Vec<failure::Note>), Coded> {
        let mut c = parent.clone();
        c.walk = wc.clone();
        c.valid_build_file_names = wc.valid_build_file_names.clone();
        let mut errs = Vec::new();
        let mut log = Vec::new();
        if let Some(f) = f {
            if self.options.aspect_gazelle
                && f.directives.iter().any(|d| d.key == REMOVED_GITIGNORE)
            {
                return Err(Coded::new(
                    failure::REMOVED_DIRECTIVE,
                    format!(
                        "the # gazelle:{REMOVED_GITIGNORE} directive has been removed (found in //{rel}). Use the --gitignore[=true|false] command-line flag instead (default: true)."
                    ),
                ));
            }
            let unknown = crate::language::directive_errors(f, &self.known);
            if self.options.aspect_gazelle && !self.options.strict {
                log.extend(unknown.into_iter().map(|e| failure::Note {
                    subject: Some(rel.to_owned()),
                    ..failure::Note::coded(failure::UNKNOWN_DIRECTIVE, e)
                }));
            } else {
                errs.extend(
                    unknown
                        .into_iter()
                        .map(|e| Coded::new(failure::UNKNOWN_DIRECTIVE, e).about(rel)),
                );
            }
            let (core, logged) = configure_core(
                &mut c,
                rel,
                &f.directives,
                self.options.aspect_gazelle,
                &self.run.langs.kinds,
            );
            errs.extend(
                core.into_iter()
                    .map(|e| Coded::new(failure::INVALID_DIRECTIVE, e).about(rel)),
            );
            log.extend(logged.into_iter().map(|e| failure::Note {
                subject: Some(rel.to_owned()),
                ..failure::Note::coded(failure::INVALID_DIRECTIVE, e)
            }));
        }
        Ok((c, errs, log))
    }

    /// Fills `d`'s own fields from the entries it carries over from the
    /// previous cycle, for a stage that computes anew.
    fn materialize(d: &mut Dir) {
        let e = &mut d.entries;
        if !e.carried {
            return;
        }
        e.carried = false;
        if let Some(r) = &e.resolved {
            d.visited = Some(Box::new(r.visited.clone()));
        } else if let Some(m) = &e.merged {
            d.visited = Some(Box::new(m.visited.clone()));
        } else if let Some(g) = &e.generated {
            d.generated = g.generated.clone().map(Box::new);
        }
    }

    /// Adds what a walk found to the state, returning the new directories.
    fn add_walked(&self, st: &mut State, walked: walk::WalkResult<Config>) -> Vec<DirInfo> {
        st.walk_errors.extend(walked.errors);
        st.walk_log.extend(walked.log);
        st.configured.extend(walked.configured);
        let mut out = Vec::with_capacity(walked.visits.len());
        st.dirs.reserve(walked.visits.len());
        for visit in walked.visits {
            out.push(DirInfo {
                id: st.dirs.len(),
                rel: visit.rel.clone(),
                update: visit.update,
            });
            st.dirs.push(Dir {
                visit,
                srcs: Arc::default(),
                generated: None,
                visited: None,
                events: Vec::new(),
                walk_errors: Vec::new(),
                provided: Vec::new(),
                entries: memo::Entries::default(),
            });
        }
        out
    }

    /// Reports the messages of the directories visited so far, then the
    /// walk's, configuration's and the walk errors, as Gazelle orders them.
    fn flush(st: &mut State) {
        let st = &mut *st;
        st.walk_failed |= !st.walk_errors.is_empty();
        let mut walk_errors = std::mem::take(&mut st.walk_errors);
        for d in &mut st.dirs[st.reported_dirs..] {
            for l in std::mem::take(&mut d.visit.log) {
                st.rep.report(l.into());
            }
            for e in std::mem::take(&mut d.events) {
                st.rep.report(e);
            }
            walk_errors.append(&mut d.walk_errors);
        }
        st.reported_dirs = st.dirs.len();
        for l in std::mem::take(&mut st.walk_log) {
            st.rep.report(l.into());
        }
        for (events, errs) in std::mem::take(&mut st.config_events) {
            for e in events {
                st.rep.report(e);
            }
            walk_errors.extend(errs);
        }
        for e in walk_errors {
            st.rep.report(Event::error(e));
            if st.rep.fail_on_walk_errors {
                st.rep.failed = true;
            }
        }
    }

    /// Calls every language's `on_finish` ([`Session::lifecycle`]) unless
    /// they have run.
    fn finish_langs(&self) -> Result<(), String> {
        if std::mem::replace(&mut self.state().finished_langs, true) {
            return Ok(());
        }
        self.lifecycle(Hook::OnFinish)
    }

    /// Calls every language's lifecycle callback `hook`, in run order, and
    /// reports what they say; after `on_finish`, each language's what it
    /// said and then its held errors of severity failing, which every
    /// language logs then, whether it has an `on_finish` or not.
    ///
    /// A run that does not log its held errors ([`Reporter::logs_held`])
    /// gives the callbacks none in `ctx.failing`. When one language's
    /// `on_finish` stops the run, what later languages' callbacks said is
    /// not reported either, as a critical error in one `OnFinish` ends
    /// Gazelle's run; any other error, under `strict` too, lets every
    /// language's `on_finish` run and log its held errors, as Gazelle's
    /// error handler goes on. An `on_finish` error names no language, as
    /// Gazelle's error handler is given none for an `OnFinish` error; one of
    /// severity failing is held by its language all the same.
    fn lifecycle(&self, hook: Hook) -> Result<(), String> {
        let (logged_before, held): (bool, Vec<Vec<String>>) = {
            let st = self.state();
            let langs = &self.run.langs.langs;
            let logs = st.rep.logs_held();
            let held = langs
                .iter()
                .map(|l| {
                    if logs {
                        st.rep.held_by(Some(&l.spec.name))
                    } else {
                        Vec::new()
                    }
                })
                .collect();
            (logs, held)
        };
        let mut events = Vec::new();
        with_worker(|worker| {
            for (li, lang) in self.run.langs.langs.iter().enumerate() {
                if lang.spec.callback(hook).is_none() {
                    events.push(Vec::new());
                    continue;
                }
                let request = LifecycleRequest {
                    config: self.root_lang[li].values.to_vec(),
                    failing: held[li].clone(),
                    host: HostRef::new(NamesHost(self.run.apparent.clone())),
                };
                events.push(match worker.lifecycle(&lang.spec, hook, &request) {
                    Ok(o) => said(&self.run.root, Some(&lang.spec.name), None, o.messages),
                    Err(e) => failed_call(&self.run.root, None, e),
                });
            }
        });
        let mut st = self.state();
        for (lang, events) in self.run.langs.langs.iter().zip(events) {
            let finishing = hook == Hook::OnFinish;
            if finishing && logged_before && !st.rep.logs_held() {
                break;
            }
            for mut e in events {
                if let Event::Error { severity, lang, .. } = &mut e
                    && finishing
                    && *severity != Severity::Failing
                {
                    *lang = None;
                }
                st.rep.report(e);
            }
            if finishing && st.rep.logs_held() {
                st.rep.log_held(Some(&lang.spec.name));
            }
        }
        Ok(())
    }

    /// Ends the run the driver ended with `result`: reports what is left,
    /// and why the run could not go on or the driver failed.
    fn finish(&self, result: Result<(), String>) -> Output {
        let mut st = self.state();
        if let Some(e) = st.fatal.take() {
            st.rep.fail(e);
        } else {
            Session::flush(&mut st);
            if let Err(e) = result
                && !st.stopped
            {
                st.rep.fail(Coded::new(
                    failure::DRIVER,
                    format!("the driver failed: {e}"),
                ));
            }
        }
        std::mem::replace(&mut st.rep, Reporter::new(&self.options)).output()
    }
}

impl Pipeline for Session {
    fn on_start(&self) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("on_start");
        self.lifecycle(Hook::OnStart)
    }

    fn walk(&self) -> Result<Vec<DirInfo>, String> {
        let _timed = orion_axl::timing::stage("walk");
        let mut st = self.state();
        let mut configure = |parent: &Config, rel: &str, f: Option<&File>, wc: &Arc<WalkConfig>| {
            self.configure_core(parent, rel, f, wc)
        };
        let walked = match st.walker.walk(&self.root_config, self.mode, &mut configure) {
            Ok(w) => w,
            Err(e) => {
                drop(st);
                return Err(self.fatal(e));
            }
        };
        Ok(self.add_walked(&mut st, walked))
    }

    fn configure(&self, dirs: &[usize]) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("configure");
        let mut st = self.state();
        let wanted: BTreeSet<&str> = dirs
            .iter()
            .map(|&i| st.dirs[i].visit.rel.as_str())
            .collect();
        let batch: Vec<String> = st
            .configured
            .iter()
            .filter(|r| wanted.contains(r.as_str()) && !st.lang_of.contains_key(*r))
            .cloned()
            .collect();
        let configured: BTreeSet<&str> = st.configured.iter().map(String::as_str).collect();
        let in_batch: BTreeMap<&str, usize> = batch
            .iter()
            .enumerate()
            .map(|(i, r)| (r.as_str(), i))
            .collect();
        fn nearest<'s>(configured: &BTreeSet<&'s str>, rel: &str) -> Option<&'s str> {
            let mut r = rel;
            while !r.is_empty() {
                r = walk::parent(r);
                if let Some(p) = configured.get(r) {
                    return Some(p);
                }
            }
            None
        }
        enum Parent {
            Root,
            Done(Vec<Arc<LangConfig>>),
            Batch(usize),
        }
        let parents: Vec<Parent> = batch
            .iter()
            .map(|rel| match nearest(&configured, rel) {
                None => Parent::Root,
                Some(p) => match in_batch.get(p) {
                    Some(&i) => Parent::Batch(i),
                    None => Parent::Done(
                        st.lang_of
                            .get(p)
                            .cloned()
                            .unwrap_or_else(|| self.root_lang.clone()),
                    ),
                },
            })
            .collect();
        let deps: Vec<Vec<usize>> = parents
            .iter()
            .map(|p| match p {
                Parent::Batch(i) => vec![*i],
                _ => Vec::new(),
            })
            .collect();
        let mut files = Vec::with_capacity(batch.len());
        for rel in &batch {
            let (info, _) = st
                .walker
                .cache()
                .get(rel, &mut Vec::new())
                .map_err(|e| e.text)?;
            files.push(info);
        }
        drop(st);
        type LangOut = (Vec<Arc<LangConfig>>, Vec<Event>, Vec<Coded>);
        let outs: Vec<LangOut> = pool::run(
            batch.len(),
            &deps,
            self.threads,
            &|i, done: &[OnceLock<LangOut>], worker: &mut Worker| {
                let parent: &[Arc<LangConfig>] = match &parents[i] {
                    Parent::Root => &self.root_lang,
                    Parent::Done(p) => p,
                    Parent::Batch(p) => &done[*p].get().expect("a parent is configured first").0,
                };
                let Some(memo) = &self.memo else {
                    return configure_languages(
                        &self.run,
                        &batch[i],
                        files[i].file.as_ref(),
                        &files[i].walk.valid_build_file_names,
                        parent,
                        worker,
                        &None,
                    );
                };
                let entry = match memo.configured(&batch[i], &files[i], parent) {
                    Some(e) => e,
                    None => {
                        let rec: Rec = Some(Arc::default());
                        let out = configure_languages(
                            &self.run,
                            &batch[i],
                            files[i].file.as_ref(),
                            &files[i].walk.valid_build_file_names,
                            parent,
                            worker,
                            &rec,
                        );
                        memo.configure_entry(&batch[i], &files[i], parent, &rec, out)
                    }
                };
                memo.keep_configure(&batch[i], entry.clone());
                entry.out.clone()
            },
        );
        let mut st = self.state();
        for (rel, (configs, events, errs)) in batch.iter().zip(outs) {
            let failed = events.iter().any(Event::is_critical);
            st.lang_of.insert(rel.clone(), configs);
            st.config_events.push((events, errs));
            if failed {
                Session::flush(&mut st);
                st.stopped = true;
                return Err(format!("a language could not configure {rel:?}"));
            }
        }
        for &i in dirs {
            let mut r = st.dirs[i].visit.rel.clone();
            let configs = loop {
                if let Some(c) = st.lang_of.get(&r) {
                    break Some(c.clone());
                }
                if r.is_empty() {
                    break None;
                }
                r = walk::parent(&r).to_owned();
            };
            if let Some(c) = configs {
                st.dirs[i].visit.config.lang = c;
            }
        }
        Ok(())
    }

    fn extract(&self, dirs: &[usize]) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("extract");
        let mut st = self.state();
        let enabled = |c: &Config| -> Vec<bool> {
            self.run
                .langs
                .langs
                .iter()
                .enumerate()
                .map(|(li, l)| c.runs(li, &l.spec.name))
                .collect()
        };
        let mut todo = Vec::with_capacity(dirs.len());
        for &i in dirs {
            let d = &st.dirs[i];
            let carried = self.memo.as_ref().and_then(|m| {
                m.extracted(&d.visit.rel, &d.visit.infos, &enabled(&d.visit.config))
                    .filter(|_| d.visit.update)
            });
            match carried {
                Some(e) => {
                    self.memo
                        .as_ref()
                        .unwrap()
                        .keep_extract_entry(&d.visit.rel, e.clone());
                    let d = &mut st.dirs[i];
                    d.srcs = e.srcs.clone();
                }
                None => todo.push(i),
            }
        }
        let visits: Vec<&Visit<Config>> = todo.iter().map(|&i| &st.dirs[i].visit).collect();
        let srcs = extract_sources(&self.run, &visits);
        for (&i, s) in todo.iter().zip(srcs) {
            let s = Arc::new(s);
            if let Some(m) = &self.memo
                && st.dirs[i].visit.update
            {
                let d = &st.dirs[i];
                m.keep_extract(
                    &d.visit.rel,
                    &d.visit.infos,
                    enabled(&d.visit.config),
                    s.clone(),
                );
            }
            st.dirs[i].srcs = s;
        }
        Ok(())
    }

    fn generate(&self, dirs: &[usize]) -> Result<Vec<String>, String> {
        let _timed = orion_axl::timing::stage("generate");
        let mut st = self.state();
        let ids: Vec<usize> = dirs
            .iter()
            .copied()
            .filter(|&i| st.dirs[i].visit.update)
            .collect();
        // A one-shot run reads an updated directory's BUILD file only in
        // the copy generation makes, so generation takes it rather than
        // copying it; a watch session's listings outlive the cycle.
        let taken: Vec<Mutex<Option<File>>> = ids
            .iter()
            .map(|&i| {
                let st = &mut *st;
                let d = &mut st.dirs[i];
                let file = match (&self.memo, d.visit.infos.first_mut()) {
                    (None, Some(info)) => st.walker.take_file(&d.visit.rel, info),
                    _ => None,
                };
                Mutex::new(file)
            })
            .collect();
        let all = std::mem::take(&mut st.dirs);
        drop(st);
        let pos: BTreeMap<&str, usize> = ids
            .iter()
            .enumerate()
            .map(|(k, &i)| (all[i].visit.rel.as_str(), k))
            .collect();
        let mut deps = vec![Vec::new(); ids.len()];
        for (k, &i) in ids.iter().enumerate() {
            let mut r = all[i].visit.rel.as_str();
            while !r.is_empty() {
                r = walk::parent(r);
                if let Some(&p) = pos.get(r) {
                    deps[p].push(k);
                    break;
                }
            }
        }
        let n_langs = self.run.langs.langs.len();
        type Out = (GenOut, Option<Arc<memo::GenerateEntry>>, bool);
        let outs: Vec<Out> = pool::run(
            ids.len(),
            &deps,
            self.threads,
            &|k, done: &[OnceLock<Out>], worker: &mut Worker| {
                let d = &all[ids[k]];
                let children = deps[k].iter().map(|&j| {
                    done[j]
                        .get()
                        .expect("a child generates first")
                        .0
                        .pending
                        .as_slice()
                });
                let (contributions, up) = gather_contributions(&d.visit.rel, n_langs, children);
                let generated_dirs = GeneratedDirs::below(
                    &d.visit.rel,
                    deps[k].iter().map(|&j| {
                        &done[j]
                            .get()
                            .expect("a child generates first")
                            .0
                            .generated_dirs
                    }),
                );
                let v = &d.visit;
                let below = Below {
                    contributions: &contributions,
                    generated_dirs: &generated_dirs,
                };
                let Some(memo) = &self.memo else {
                    let file = taken[k].lock().unwrap().take();
                    let mut out = generate_dir(&self.run, v, file, &d.srcs, &below, worker, &None);
                    out.pending.extend(up);
                    return (out, None, false);
                };
                let carried =
                    memo.generated(&v.rel, &v.infos, &v.config, v.update, &d.srcs, &below);
                let (mut out, entry, hit) = match carried {
                    Some(e) => {
                        let out = GenOut {
                            events: e.events.clone(),
                            walk_errors: e.walk_errors.clone(),
                            generated: None,
                            index_dirs: e.index_dirs.clone(),
                            provided: e.provided.clone(),
                            pending: e.pending.clone(),
                            generated_dirs: e.generated_dirs_out.clone(),
                        };
                        (out, e, true)
                    }
                    None => {
                        let rec: Rec = Some(Arc::default());
                        let out = generate_dir(&self.run, v, None, &d.srcs, &below, worker, &rec);
                        let e = memo.generate_entry(
                            &v.infos, &v.config, v.update, &d.srcs, &below, &rec, &out,
                        );
                        (out, e, false)
                    }
                };
                memo.keep_generate(&v.rel, entry.clone());
                out.pending.extend(up);
                (out, Some(entry), hit)
            },
        );
        let mut st = self.state();
        st.dirs = all;
        let mut requested = Vec::new();
        let mut seen = BTreeSet::new();
        for (&i, (out, entry, hit)) in ids.iter().zip(outs) {
            if !hit {
                let rel = st.dirs[i].visit.rel.clone();
                st.regenerated.push(rel);
            }
            let d = &mut st.dirs[i];
            d.events.extend(out.events);
            d.walk_errors.extend(out.walk_errors);
            d.generated = out.generated.map(Box::new);
            d.provided = out.provided;
            d.entries = memo::Entries {
                generated: entry,
                merged: None,
                resolved: None,
                carried: hit,
            };
            if d.visit.config.index_libraries {
                for rel in out.index_dirs {
                    if seen.insert(rel.clone()) {
                        requested.push(rel);
                    }
                }
            }
        }
        save_extract_cache(&self.extract_cache, &mut st);
        Ok(requested)
    }

    fn merge(&self, dirs: &[usize]) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("merge");
        let mut st = self.state();
        let mut ids: Vec<usize> = Vec::with_capacity(dirs.len());
        for &i in dirs {
            let d = &mut st.dirs[i];
            if d.entries.carried && d.entries.merged.is_none() {
                let g = d
                    .entries
                    .generated
                    .clone()
                    .expect("a carried directory has its generation");
                if g.generated.is_none() {
                    continue;
                }
                let memo = self.memo.as_ref().expect("carried in a watch cycle");
                match memo.merged(&d.visit.rel, &g) {
                    Some(m) => {
                        memo.keep_merge_entry(&d.visit.rel, m.clone());
                        d.events.extend(m.events.iter().cloned());
                        d.entries.merged = Some(m);
                        continue;
                    }
                    None => Session::materialize(d),
                }
            }
            if d.generated.is_some() {
                ids.push(i);
            }
        }
        let slots: Vec<Mutex<Option<Generated>>> = ids
            .iter()
            .map(|&i| Mutex::new(st.dirs[i].generated.take().map(|g| *g)))
            .collect();
        let all = std::mem::take(&mut st.dirs);
        drop(st);
        let no_deps = vec![Vec::new(); ids.len()];
        let outs: Vec<(Visited, Vec<Event>)> = pool::run(
            ids.len(),
            &no_deps,
            self.threads,
            &|k, _: &[OnceLock<(Visited, Vec<Event>)>], _: &mut Worker| {
                let g = slots[k]
                    .lock()
                    .unwrap()
                    .take()
                    .expect("each directory merges once");
                merge_dir(&self.run, &all[ids[k]].visit, g)
            },
        );
        let mut st = self.state();
        st.dirs = all;
        for (&i, (visited, events)) in ids.iter().zip(outs) {
            let d = &mut st.dirs[i];
            if let Some(memo) = &self.memo
                && let Some(g) = d.entries.generated.clone()
            {
                d.entries.merged = Some(memo.keep_merge(&d.visit.rel, g, &visited, events.clone()));
            }
            d.events.extend(events);
            d.visited = Some(Box::new(visited));
        }
        Ok(())
    }

    fn index(&self, dirs: &[usize]) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("index");
        let mut st = self.state();
        if st.finished.is_some() {
            return Err("run.index: the index is finished once resolution starts".to_owned());
        }
        let mut carried: Vec<Option<Arc<memo::IndexEntry>>> = vec![None; dirs.len()];
        if let Some(memo) = &self.memo {
            for (k, &i) in dirs.iter().enumerate() {
                let d = &mut st.dirs[i];
                let v = &d.visit;
                carried[k] = memo.indexed(
                    &v.rel,
                    &v.infos,
                    &v.config,
                    v.update,
                    &d.entries.generated,
                    &d.entries.merged,
                );
                if carried[k].is_none() {
                    Session::materialize(d);
                }
            }
        }
        // A one-shot run reads a directory's provided records only here, so
        // indexing takes them rather than copying them; a watch session
        // keeps them for the next cycle.
        let taken: Vec<Mutex<Vec<Record>>> = dirs
            .iter()
            .map(|&i| match &self.memo {
                None => Mutex::new(std::mem::take(&mut st.dirs[i].provided)),
                Some(_) => Mutex::default(),
            })
            .collect();
        let all = std::mem::take(&mut st.dirs);
        drop(st);
        let no_deps = vec![Vec::new(); dirs.len()];
        let outs: Vec<(Vec<Record>, Vec<Event>)> = pool::run(
            dirs.len(),
            &no_deps,
            self.threads,
            &|k, _: &[OnceLock<(Vec<Record>, Vec<Event>)>], worker: &mut Worker| {
                let d = &all[dirs[k]];
                let Some(memo) = &self.memo else {
                    let provided = std::mem::take(&mut *taken[k].lock().unwrap());
                    return index_dir(&self.run, d, provided, worker, &None);
                };
                let v = &d.visit;
                let entry = match &carried[k] {
                    Some(e) => e.clone(),
                    None => {
                        let rec: Rec = Some(Arc::default());
                        let (records, events) =
                            index_dir(&self.run, d, d.provided.clone(), worker, &rec);
                        memo.index_entry(
                            &v.infos,
                            &v.config,
                            v.update,
                            &d.entries.generated,
                            &d.entries.merged,
                            &rec,
                            &records,
                            &events,
                        )
                    }
                };
                memo.keep_index(&v.rel, entry.clone());
                (entry.records.clone(), entry.events.clone())
            },
        );
        let mut st = self.state();
        st.dirs = all;
        for (&i, (records, events)) in dirs.iter().zip(outs) {
            st.dirs[i].events.extend(events);
            for r in records {
                st.index.add(r);
            }
        }
        Ok(())
    }

    fn visit(&self, rels: &[String]) -> Result<Vec<DirInfo>, String> {
        let _timed = orion_axl::timing::stage("visit");
        if rels.is_empty() {
            return Ok(Vec::new());
        }
        let mut st = self.state();
        let mut configure = |parent: &Config, rel: &str, f: Option<&File>, wc: &Arc<WalkConfig>| {
            self.configure_core(parent, rel, f, wc)
        };
        let walked = match st.walker.visit_rels(rels, &mut configure) {
            Ok(w) => w,
            Err(e) => {
                drop(st);
                return Err(self.fatal(e));
            }
        };
        Ok(self.add_walked(&mut st, walked))
    }

    fn on_resolve(&self) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("on_resolve");
        Session::flush(&mut self.state());
        self.lifecycle(Hook::OnResolve)
    }

    fn resolve(&self, dirs: &[usize]) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("resolve");
        let mut st = self.state();
        Session::flush(&mut st);
        // A critical error ends the run where it is, as a fatal error ends
        // Gazelle's: nothing after it resolves or reports.
        if st.rep.stopped {
            return Ok(());
        }
        let index = match &st.finished {
            Some(ix) => ix.clone(),
            None => {
                let mut index = std::mem::take(&mut st.index);
                index.set_private(
                    self.run
                        .langs
                        .resolution
                        .iter()
                        .filter(|(_, r)| **r == Resolution::Gazelle)
                        .map(|(n, _)| n.clone()),
                );
                let (ix, log) = match &self.memo {
                    Some(memo) => {
                        let f = memo.finish(index);
                        (f.index.clone(), f.log.clone())
                    }
                    None => {
                        let mut index = index;
                        let mut log = Vec::new();
                        index.finish(&mut log);
                        (Arc::new(index), log)
                    }
                };
                for l in log {
                    st.rep.report(Event::logged(l, None));
                }
                st.finished = Some(ix.clone());
                ix
            }
        };
        let mut ids: Vec<usize> = Vec::with_capacity(dirs.len());
        let mut carried: Vec<Option<Arc<memo::ResolveEntry>>> = Vec::with_capacity(dirs.len());
        for &i in dirs {
            let d = &mut st.dirs[i];
            if d.entries.carried
                && d.entries.resolved.is_none()
                && let Some(m) = &d.entries.merged
            {
                let memo = self.memo.as_ref().expect("carried in a watch cycle");
                match memo.resolved(&d.visit.rel, m, &index) {
                    Some(r) => {
                        ids.push(i);
                        carried.push(Some(r));
                        continue;
                    }
                    None => Session::materialize(d),
                }
            }
            if d.visited.is_some() {
                ids.push(i);
                carried.push(None);
            }
        }
        let slots: Vec<Mutex<Option<Visited>>> = ids
            .iter()
            .map(|&i| Mutex::new(st.dirs[i].visited.take().map(|v| *v)))
            .collect();
        let merged: Vec<Option<Arc<memo::MergeEntry>>> = ids
            .iter()
            .map(|&i| st.dirs[i].entries.merged.clone())
            .collect();
        drop(st);
        type Out = (Option<Visited>, Vec<Event>, Option<Arc<memo::ResolveEntry>>);
        let no_deps = vec![Vec::new(); ids.len()];
        let outs: Vec<Out> = pool::run(
            ids.len(),
            &no_deps,
            self.threads,
            &|k, _: &[OnceLock<Out>], worker: &mut Worker| {
                if let Some(r) = &carried[k] {
                    return (None, r.events.clone(), Some(r.clone()));
                }
                let v = slots[k]
                    .lock()
                    .unwrap()
                    .take()
                    .expect("each directory resolves once");
                let (Some(memo), Some(m)) = (&self.memo, &merged[k]) else {
                    let (v, events) = resolve_dir(&self.run, &index, v, worker, &None);
                    return (Some(v), events, None);
                };
                let rec: Rec = Some(Arc::default());
                let (v, events) = resolve_dir(&self.run, &index, v, worker, &rec);
                let r = memo.keep_resolve(&v.rel, m.clone(), &rec, &v, &events);
                (Some(v), events, Some(r))
            },
        );
        let mut st = self.state();
        for (&i, (v, events, entry)) in ids.iter().zip(outs) {
            for e in events {
                st.rep.report(e);
            }
            let d = &mut st.dirs[i];
            if let Some(r) = entry {
                if v.is_none() {
                    self.memo
                        .as_ref()
                        .unwrap()
                        .keep_resolve_entry(&d.visit.rel, r.clone());
                }
                d.entries.resolved = Some(r);
            }
            if v.is_some() {
                d.visited = v.map(Box::new);
            }
        }
        Ok(())
    }

    /// Writes, prints or diffs the BUILD files of `dirs`, the root's last,
    /// unless the run has failed by then ([`Reporter::pass_write_check`]).
    ///
    /// Under `aspect_gazelle`, a run holding an error of severity failing
    /// that a language reported writes nothing: it calls every language's
    /// `on_finish` first, which logs the held errors, and then fails, as
    /// Gazelle v1's fix-update calls `AfterResolvingDeps`, where gazelle_cc
    /// logs the errors it collected and exits 1, before it emits; the
    /// `on_finish` stage then does nothing. The core's own error of severity
    /// failing, [`failure::DUPLICATE_RULE`], has no v1 counterpart and fails
    /// only the exit code there too.
    ///
    /// A migration run ([`GlobMode::Migrate`]) also gives the user, with
    /// `# keep`, every glob value no merge decided ([`merge::keep_globs`]),
    /// in an attribute a loaded language's kinds merge: in the rules of
    /// these files the merge did not merge into, and in every other BUILD
    /// file Bazel reads ([`walk::bazel_build_files`]), which the walk left
    /// out or the run does not update and which gains only the marks, unless
    /// it is outside the repository or cannot be written. It then writes the
    /// `glob_ownership` directive into the root BUILD file, creating it when
    /// there is none, only when the walk and that scan read every BUILD
    /// file, every file with a value to mark could be marked, and every
    /// other file was written; otherwise it logs each reason with what the
    /// user can do about it.
    fn emit(&self, dirs: &[usize]) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("emit");
        let mut st = self.state();
        Session::flush(&mut st);
        if self.options.aspect_gazelle && st.rep.reported_failing && !st.rep.failed {
            drop(st);
            self.finish_langs()?;
            self.state().rep.failed = true;
            return Ok(());
        }
        st.rep.pass_write_check();
        if st.rep.failed {
            return Ok(());
        }
        let loads = self.run.langs.loads(&self.root_config);
        let fixer = LoadFixer::new(&loads);
        let st = &mut *st;
        let migrating = self.root_config.globs == GlobMode::Migrate;
        let mut withheld: Vec<String> = Vec::new();
        let mut read_all = !st.walk_failed;
        let mut order = dirs.to_vec();
        order.sort_by_key(|&i| st.dirs[i].visit.rel.is_empty());
        let mut glob_attrs = BTreeSet::new();
        let mut wrote_all = true;
        if migrating {
            glob_attrs = self
                .run
                .langs
                .langs
                .iter()
                .flat_map(|l| &l.kinds)
                .flat_map(|k| k.mergeable.iter().chain(&k.resolve))
                .cloned()
                .collect();
            for &i in dirs {
                Session::materialize(&mut st.dirs[i]);
            }
            let regenerated: HashSet<&Path> = dirs
                .iter()
                .filter_map(|&i| st.dirs[i].visited.as_ref())
                .map(|v| v.file.path.as_path())
                .collect();
            let scan = self.unregenerated_globs(&regenerated, &glob_attrs);
            read_all &= scan.errors.is_empty();
            for e in scan.errors {
                st.rep.report(Event::Log(e));
            }
            if !read_all {
                withheld.push(
                    "the run could not read every BUILD file: fix the errors logged above".into(),
                );
            }
            withheld.extend(scan.unwritten);
            for (rel, mut f, content) in scan.marked {
                let emitted = emit_content(&self.options, &self.run.root, &mut f, content);
                wrote_all &= emitted.is_ok();
                if let Ok(Emission {
                    wrote: Some(content),
                    ..
                }) = &emitted
                {
                    st.written.push((rel, content.clone()));
                }
                st.apply(emitted);
            }
        }
        let (mut root_emitted, mut root_file) = (false, false);
        for i in order {
            let d = &mut st.dirs[i];
            let root = d.visit.rel.is_empty();
            root_emitted |= root;
            if d.entries.carried {
                let memo = self.memo.as_ref().expect("carried in a watch cycle");
                let emitted = d
                    .entries
                    .resolved
                    .as_ref()
                    .and_then(|r| memo.emitted(&d.visit.rel, r));
                match emitted {
                    Some(e) => {
                        memo.keep_emit_entry(&d.visit.rel, e.clone());
                        st.apply(e.emitted.clone());
                        continue;
                    }
                    None => Session::materialize(d),
                }
            }
            let Some(v) = d.visited.as_mut() else {
                continue;
            };
            root_file |= root;
            if v.mapped_kinds.is_empty() {
                fixer.fix(&mut v.file);
            } else {
                LoadFixer::new(&apply_kind_mappings(&v.mapped_kinds, &loads)).fix(&mut v.file);
            }
            if migrating {
                for r in v.file.rules.iter_mut().filter(|r| r.private.lang.is_none()) {
                    merge::keep_globs(r, &glob_attrs);
                }
                if root {
                    if !wrote_all {
                        withheld.push(COULD_NOT_WRITE.into());
                    }
                    if withheld.is_empty() {
                        v.file.add_directive(
                            config::GLOB_OWNERSHIP,
                            config::GLOB_OWNERSHIP_GENERATOR,
                        );
                    }
                }
            }
            let emitted = emit(&self.options, &self.run.root, &mut v.file);
            wrote_all &= emitted.is_ok();
            if let Some(memo) = &self.memo
                && let Some(r) = &d.entries.resolved
                && emitted.as_ref().is_ok_and(|e| e.wrote.is_none())
            {
                memo.keep_emit(&d.visit.rel, r.clone(), emitted.clone());
            }
            if let Ok(Emission {
                wrote: Some(content),
                ..
            }) = &emitted
            {
                let rel = v
                    .file
                    .path
                    .strip_prefix(&self.run.root)
                    .unwrap_or(&v.file.path);
                st.written
                    .push((rel.to_string_lossy().replace('\\', "/"), content.clone()));
            }
            st.apply(emitted);
        }
        let no_root_file = || {
            self.root_config
                .valid_build_file_names
                .iter()
                .all(|n| !self.run.root.join(n).is_file())
        };
        if migrating && root_emitted && !root_file && no_root_file() {
            if !wrote_all {
                withheld.push(COULD_NOT_WRITE.into());
            }
            if withheld.is_empty() {
                let name = self.root_config.default_build_file_name();
                let mut f = File::empty(self.run.root.join(name), "");
                f.profile = self.run.profile.clone();
                f.add_directive(config::GLOB_OWNERSHIP, config::GLOB_OWNERSHIP_GENERATOR);
                let emitted = emit(&self.options, &self.run.root, &mut f);
                if let Ok(Emission {
                    wrote: Some(content),
                    ..
                }) = &emitted
                {
                    st.written.push((name.to_owned(), content.clone()));
                }
                st.apply(emitted);
            }
        }
        if migrating && !withheld.is_empty() {
            st.rep.report(Event::Log(format!(
                "not writing # aspect:{} {}, so every glob stays the user's:",
                config::GLOB_OWNERSHIP,
                config::GLOB_OWNERSHIP_GENERATOR
            )));
            for why in withheld {
                st.rep.report(Event::Log(format!("  {why}")));
            }
            st.rep.report(Event::Log(
                "then run again over the whole repository".into(),
            ));
        }
        if let Some(p) = &self.options.patch {
            let p = go_join(&self.options.work_dir, p);
            if let Err(e) = std::fs::write(&p, st.patch.as_bytes()) {
                st.rep.report(Event::error(Coded::new(
                    failure::EMIT,
                    format!("open {}: {}", p.display(), errno::go_io_error(&e)),
                )));
            }
        }
        Ok(())
    }

    fn on_finish(&self) -> Result<(), String> {
        let _timed = orion_axl::timing::stage("on_finish");
        {
            let mut st = self.state();
            Session::flush(&mut st);
            st.rep.pass_write_check();
        }
        self.finish_langs()
    }

    fn failed(&self) -> bool {
        let st = self.state();
        st.rep.failed || st.rep.diffed
    }

    fn build_file(&self, dir: usize) -> Result<Option<Arc<BuildFileView>>, String> {
        let st = self.state();
        let d = st
            .dirs
            .get(dir)
            .ok_or_else(|| format!("no directory {dir}"))?;
        let e = &d.entries;
        let file = match (&d.visited, &d.generated) {
            (Some(v), _) => Some(&v.file),
            (None, Some(g)) => g.file.as_ref(),
            (None, None) if e.carried => match (&e.resolved, &e.merged, &e.generated) {
                (Some(r), _, _) => Some(&r.visited.file),
                (None, Some(m), _) => Some(&m.visited.file),
                (None, None, Some(g)) => g
                    .generated
                    .as_ref()
                    .and_then(|g| g.file.as_ref())
                    .or(d.visit.file()),
                (None, None, None) => d.visit.file(),
            },
            (None, None) => d.visit.file(),
        };
        let state = KindState::of(&d.visit.config);
        Ok(file.map(|f| build_file_view(f, &self.run.root, &self.run.langs.kinds, &state)))
    }

    fn say(&self, messages: Vec<Message>) {
        let mut st = self.state();
        for e in said(&self.run.root, None, None, messages) {
            st.rep.report(e);
        }
    }
}

/// The renderings of [`generate_rules`]: every updated directory of `ids`
/// generates, after the updated directories below it as in a run, and for
/// each one holding a `BUILD.want`, its languages' generated rules alone in
/// an empty BUILD file, with their [`GAZELLE_IMPORTS_KEY`] private data as
/// an attribute and loads fixed for every language's kinds. Messages go to
/// the reporter, the extraction errors first, then each directory's, in
/// visit order.
fn render_generated(
    run: &Run,
    root: &Config,
    threads: usize,
    st: &mut State,
    ids: &[usize],
    rendered: &mut BTreeMap<String, Vec<u8>>,
) {
    let updated: Vec<usize> = ids
        .iter()
        .copied()
        .filter(|&i| st.dirs[i].visit.update)
        .collect();
    let pos: BTreeMap<&str, usize> = updated
        .iter()
        .enumerate()
        .map(|(k, &i)| (st.dirs[i].visit.rel.as_str(), k))
        .collect();
    let mut deps = vec![Vec::new(); updated.len()];
    for (k, &i) in updated.iter().enumerate() {
        let mut r = st.dirs[i].visit.rel.as_str();
        while !r.is_empty() {
            r = walk::parent(r);
            if let Some(&p) = pos.get(r) {
                deps[p].push(k);
                break;
            }
        }
    }
    let fixer = LoadFixer::new(&run.langs.loads(root));
    let n_langs = run.langs.langs.len();
    let dirs = &st.dirs;
    type Out = (
        Vec<Event>,
        Option<Vec<u8>>,
        Vec<Pending>,
        Arc<GeneratedDirs>,
    );
    let outs: Vec<Out> = pool::run(
        updated.len(),
        &deps,
        threads,
        &|k, done: &[OnceLock<Out>], worker: &mut Worker| {
            let d = &dirs[updated[k]];
            let children = deps[k]
                .iter()
                .map(|&j| done[j].get().expect("a child generates first").2.as_slice());
            let (contributions, mut up) = gather_contributions(&d.visit.rel, n_langs, children);
            let generated_dirs = GeneratedDirs::below(
                &d.visit.rel,
                deps[k]
                    .iter()
                    .map(|&j| &done[j].get().expect("a child generates first").3),
            );
            let mut events = Vec::new();
            let out = generate_langs(
                run,
                &d.visit,
                d.visit.file(),
                &d.srcs,
                &Below {
                    contributions: &contributions,
                    generated_dirs: &generated_dirs,
                },
                false,
                worker,
                &mut events,
                &None,
            );
            up.extend(out.pending);
            let generated_dirs = generated_dirs.with_own(!out.rules.is_empty());
            if !d.visit.regular_files.iter().any(|f| f == "BUILD.want") {
                return (events, None, up, generated_dirs);
            }
            let mut f = File::empty(run.root.join(&d.visit.rel).join("BUILD.want"), "");
            f.profile = run.profile.clone();
            for mut r in out.rules {
                let imports = r
                    .private
                    .data
                    .iter()
                    .find(|(key, _)| key == GAZELLE_IMPORTS_KEY);
                if let Some(e) = imports.and_then(|(_, value)| expr_from_value(value)) {
                    r.set_attr(GAZELLE_IMPORTS_KEY, e);
                }
                f.insert_rule(r);
            }
            fixer.fix(&mut f);
            (events, Some(f.format()), up, generated_dirs)
        },
    );
    for &i in ids {
        for e in std::mem::take(&mut st.dirs[i].events) {
            st.rep.report(e);
        }
    }
    for (k, (events, content, _, _)) in outs.into_iter().enumerate() {
        for e in events {
            st.rep.report(e);
        }
        if let Some(content) = content {
            rendered.insert(st.dirs[updated[k]].visit.rel.clone(), content);
        }
    }
}

/// Each language's configuration of directory `rel`, from its parent's:
/// typed directive values, its on/off directive, then the `configure`
/// callback, which a language turned off here does not get: its data stays
/// its parent's, as aspect-gazelle skipped a disabled extension's
/// `prepare`. What the callbacks read through their hosts goes to `rec`.
///
/// A callback sees the other languages' values as Gazelle's languages see
/// each other's configuration (see [`orion_axl::OtherConfigs`]), and a value
/// it sets with `ctx.set_other_config` is this directory's: it replaces the
/// value of a language configured earlier in run order, and is the value a
/// later language starts from, before its own directives here. Unlike
/// Gazelle, where a language that runs first writes into the parent
/// directory's configuration, a write never reaches the parent directory or
/// its other subdirectories.
fn configure_languages(
    run: &Run,
    rel: &str,
    file: Option<&File>,
    build_file_names: &[String],
    parent: &[Arc<LangConfig>],
    worker: &mut Worker,
    rec: &Rec,
) -> (Vec<Arc<LangConfig>>, Vec<Event>, Vec<Coded>) {
    let mut events = Vec::new();
    let mut errs = Vec::new();
    let directives = file.map(|f| f.directives.as_slice()).unwrap_or(&[]);
    let view =
        file.map(|f| build_file_view(f, &run.root, &run.langs.kinds, &KindState::none(run.globs)));
    let n = run.langs.langs.len();
    let mut out: Vec<Arc<LangConfig>> = Vec::with_capacity(n);
    // The values each language not yet configured starts from: its parent's,
    // with what earlier callbacks set for it.
    let mut bases: Vec<Arc<Vec<(String, AttrValue)>>> =
        parent.iter().map(|p| p.values.clone()).collect();
    for (li, lang) in run.langs.langs.iter().enumerate() {
        let own: Vec<Directive> = directives
            .iter()
            .filter(|d| run.langs.reads(li, d))
            .cloned()
            .collect();
        let values = if own.is_empty() {
            bases[li].clone()
        } else {
            let (values, e) = typed_values(&lang.spec.directives, &bases[li], &own);
            errs.extend(
                e.into_iter()
                    .map(|e| Coded::new(failure::INVALID_DIRECTIVE, e)),
            );
            Arc::new(values)
        };
        let (disabled, e) = crate::config::language_switch(
            &lang.spec.name,
            parent[li].disabled,
            &run.langs.switch_lines(li, directives),
        );
        errs.extend(
            e.into_iter()
                .map(|e| Coded::new(failure::INVALID_DIRECTIVE, e)),
        );
        if disabled {
            let cfg = LangConfig {
                values,
                data: parent[li].data.clone(),
                disabled,
            };
            out.push(if cfg == *parent[li] {
                parent[li].clone()
            } else {
                Arc::new(cfg)
            });
            continue;
        }
        let others = OtherConfigs {
            names: run.langs.names.clone(),
            values: out
                .iter()
                .map(|c| c.values.clone())
                .chain(std::iter::once(values.clone()))
                .chain(bases[li + 1..].iter().cloned())
                .collect(),
        };
        let request = ConfigureRequest {
            rel: rel.to_owned(),
            config: values.to_vec(),
            directives: own.into_iter().map(|d| (d.key, d.value)).collect(),
            data: parent[li].data.clone(),
            build_file: view.clone(),
            should_fix: run.should_fix,
            repos: run.repos.clone(),
            bzlmod: run.bzlmod,
            build_file_names: build_file_names.to_vec(),
            index: run.index.to_owned(),
            repo_root: run.root.to_string_lossy().into_owned(),
            others,
            host: HostRef::new(ConfigureHost {
                names: run.apparent.clone(),
                files: run.files.clone(),
                lang: li,
                rec: rec.clone(),
            }),
        };
        let data = match worker.configure(&lang.spec, &request) {
            Ok(o) => {
                events.extend(said(
                    &run.root,
                    Some(&lang.spec.name),
                    Some(rel),
                    o.messages,
                ));
                for w in o.writes {
                    let Some(target) = run.langs.names.iter().position(|n| *n == w.lang) else {
                        continue;
                    };
                    if target < li {
                        let c = &mut out[target];
                        if let Some(values) = with_value(&c.values, &w.key, w.value) {
                            *c = Arc::new(LangConfig {
                                values,
                                data: c.data.clone(),
                                disabled: c.disabled,
                            });
                        }
                    } else if let Some(values) = with_value(&bases[target], &w.key, w.value) {
                        bases[target] = values;
                    }
                }
                o.data
            }
            Err(e) => {
                events.extend(failed_call(&run.root, Some(rel), e));
                parent[li].data.clone()
            }
        };
        let cfg = LangConfig {
            values,
            data,
            disabled,
        };
        out.push(if cfg == *parent[li] {
            parent[li].clone()
        } else {
            Arc::new(cfg)
        });
    }
    (out, events, errs)
}

/// `values` with `key` set to `value`, or None when it has no `key`.
fn with_value(
    values: &[(String, AttrValue)],
    key: &str,
    value: AttrValue,
) -> Option<Arc<Vec<(String, AttrValue)>>> {
    let mut values = values.to_vec();
    values.iter_mut().find(|(k, _)| k == key)?.1 = value;
    Some(Arc::new(values))
}

/// Runs each enabled language's `fix` on `file`, in run order, each seeing
/// the edits of the languages before it. Failures and what the callbacks
/// said go to `events`.
fn fix_langs(
    run: &Run,
    v: &Visit<Config>,
    file: &mut File,
    worker: &mut Worker,
    events: &mut Vec<Event>,
) {
    let c = &v.config;
    for (li, lang) in run.langs.langs.iter().enumerate() {
        if !c.runs(li, &lang.spec.name) || lang.spec.callback(Hook::Fix).is_none() {
            continue;
        }
        let request = FixRequest {
            rel: v.rel.clone(),
            config: c.lang[li].values.to_vec(),
            data: c.lang[li].data.clone(),
            build_file: build_file_view(file, &run.root, &run.langs.kinds, &KindState::of(c)),
            should_fix: run.should_fix,
            host: HostRef::new(NamesHost(run.apparent.clone())),
        };
        match worker.fix(&lang.spec, &request) {
            Err(e) => events.extend(failed_call(&run.root, Some(&v.rel), e)),
            Ok(o) => {
                events.extend(said(
                    &run.root,
                    Some(&lang.spec.name),
                    Some(&v.rel),
                    o.messages,
                ));
                let mut log = Vec::new();
                let applied = apply_fix(file, o.edits, &mut log);
                events.extend(log.into_iter().map(Event::Log));
                if let Err(e) = applied {
                    events.push(Event::critical(&lang.spec.name, failure::FIX_EDIT, e));
                }
            }
        }
    }
}

/// A contribution on its way up to the directory it is for.
#[derive(Debug, Clone)]
struct Pending {
    lang: usize,
    target: String,
    contribution: Contribution,
}

/// The contributions of `children` for directory `rel`, by language, each
/// ordered by contributing directory, and the rest, passed further up.
fn gather_contributions<'a>(
    rel: &str,
    n_langs: usize,
    children: impl Iterator<Item = &'a [Pending]>,
) -> (Vec<Arc<Vec<Contribution>>>, Vec<Pending>) {
    let mut mine: Vec<Vec<Contribution>> = vec![Vec::new(); n_langs];
    let mut up = Vec::new();
    for p in children.flatten() {
        if p.target == rel {
            mine[p.lang].push(p.contribution.clone());
        } else {
            up.push(p.clone());
        }
    }
    let mine = mine
        .into_iter()
        .map(|mut cs| {
            cs.sort_by(|a, b| a.rel.cmp(&b.rel));
            Arc::new(cs)
        })
        .collect();
    (mine, up)
}

/// What the directories below a directory pass its generation: each
/// language's contributions, and the directories in which a language
/// generated a rule (`ctx.generates_rules`), which, unlike whether the run
/// creates a BUILD file there, a cycle reading back its own writes leaves
/// as it was.
pub(super) struct Below<'a> {
    pub contributions: &'a [Arc<Vec<Contribution>>],
    pub generated_dirs: &'a Arc<GeneratedDirs>,
}

/// What the languages generating one directory emitted.
#[derive(Default)]
struct LangsOut {
    rules: Vec<Rule>,
    empty: Vec<Rule>,
    /// The directories languages asked to index, in order.
    index_dirs: Vec<String>,
    /// What `ctx.targets.provide` indexed: the language, the provider and
    /// what it provides.
    provided: Vec<(usize, Provider, Vec<Symbol>)>,
    /// Contributions for directories above.
    pending: Vec<Pending>,
}

/// Runs each enabled language's `generate_rules` in directory `v`, whose BUILD
/// file is `file`, in run order, each seeing the rules the languages before
/// it generated and marked empty, its own contributions from directories
/// below and the directories below in which a language generated a rule
/// (`below`); with `to_index`, only the languages that index with
/// `generate_rules` (`index_with_generate_rules`). Failures and what the
/// callbacks said go to `events`; what they read through their hosts to
/// `rec`.
#[allow(clippy::too_many_arguments)]
fn generate_langs(
    run: &Run,
    v: &Visit<Config>,
    file: Option<&File>,
    srcs: &[LangSources],
    below: &Below<'_>,
    to_index: bool,
    worker: &mut Worker,
    events: &mut Vec<Event>,
    rec: &Rec,
) -> LangsOut {
    let c = &v.config;
    let langs = &run.langs;
    let state = KindState::of(c);
    let view = file.map(|f| build_file_view(f, &run.root, &langs.kinds, &state));
    let existing = Arc::new(file.map(|f| f.rules.clone()).unwrap_or_default());
    let files = Files {
        regular: v.regular_files.clone(),
        subdirs: v.subdirs.clone(),
        generated: v.gen_files.clone(),
        build_file_name: v.infos[0].build_file_name.clone(),
    };
    let mut out = LangsOut::default();
    let extract_errors: Arc<Mutex<ExtractErrors>> = Arc::default();
    for (li, lang) in langs.langs.iter().enumerate() {
        if !c.runs(li, &lang.spec.name) || to_index && !lang.spec.index_with_generate_rules {
            continue;
        }
        let LangSources { groups } = srcs.get(li).cloned().unwrap_or_default();
        let request = GenerateRequest {
            rel: v.rel.clone(),
            repo_name: c.repo_name.clone(),
            main_repo_names: c.main_repo_names.clone(),
            dir_name: dir_name(&run.root, &v.rel),
            config: c.lang[li].values.to_vec(),
            data: c.lang[li].data.clone(),
            files: files.clone(),
            build_file: view.clone(),
            sources: groups,
            other_gen: out
                .rules
                .iter()
                .map(|r| rule_view(r, r.kind(), r.private.kind.as_deref(), c.globs))
                .collect(),
            other_empty: out
                .empty
                .iter()
                .map(|r| rule_view(r, r.kind(), r.private.kind.as_deref(), c.globs))
                .collect(),
            contributions: below.contributions.get(li).cloned().unwrap_or_default(),
            generated_dirs: below.generated_dirs.clone(),
            host: HostRef::new(GenerateHost {
                names: run.apparent.clone(),
                files: run.files.clone(),
                lang: li,
                rules: existing.clone(),
                kinds: lang.kinds.clone(),
                alias_map: c.alias_map.clone(),
                kind_map: c.kind_map.clone(),
                walk: c.walk.clone(),
                rec: rec.clone(),
                lang_name: lang.spec.name.clone(),
                rel: v.rel.clone(),
                extract_errors: extract_errors.clone(),
            }),
        };
        let result = worker.generate(&lang.spec, &request);
        events.append(&mut extract_errors.lock().unwrap().events);
        match result {
            Err(e) => events.extend(failed_call(&run.root, Some(&v.rel), e)),
            Ok(o) => {
                events.extend(said(
                    &run.root,
                    Some(&lang.spec.name),
                    Some(&v.rel),
                    o.messages,
                ));
                out.index_dirs.extend(o.index_dirs);
                for t in o.targets {
                    let mut r = Rule::new(&t.kind, &t.name);
                    let kind = langs.kind_of(li, &t.kind);
                    let merged_as = kind.clone().or_else(|| langs.kinds.get(&t.kind).cloned());
                    for (k, val) in t.attrs {
                        if matches!(val, AttrValue::Glob(_))
                            && !lang.spec.generates_globs
                            && merged_as.as_ref().is_some_and(|i| i.merges(&k))
                        {
                            events.push(Event::critical(
                                &lang.spec.name,
                                failure::UNDECLARED_GLOB,
                                format!(
                                    ": rule {:?} of kind {:?}: attribute {k:?}, which the kind merges, is a generate.Glob; declare the language with generates_globs = True",
                                    t.name, t.kind
                                ),
                            ));
                        }
                        if val.has_import() {
                            r.private.pending.push((k, val));
                        } else if let Some(e) = expr_from_value(&val) {
                            r.set_attr(&k, e);
                        }
                    }
                    r.private.lang = Some(li);
                    r.private.kind = kind;
                    r.private.insert_at = t.insert_at;
                    r.private.change_kind = t.change_kind;
                    r.private.lacks = t.lacks;
                    r.private.map_kind_key = t.map_kind_key;
                    r.private.provides = t.provides.into();
                    r.private.file_attrs = provides::file_attrs(&r, &v.rel).into();
                    r.private.data = t.private.into();
                    events.extend(name_clash(langs, li, &state, file, &v.rel, &r));
                    out.rules.push(r);
                }
                for e in o.empty {
                    let mut r = Rule::new(&e.kind, &e.name);
                    r.private.lang = Some(li);
                    r.private.kind = langs.kind_of(li, &e.kind);
                    r.private.change_kind = e.change_kind;
                    r.private.map_kind_key = e.map_kind_key;
                    r.private.declared_only = e.declared_only;
                    out.empty.push(r);
                }
                out.provided.extend(
                    o.provided
                        .into_iter()
                        .map(|(provider, symbols)| (li, provider, symbols)),
                );
                for (target, key, value) in o.contributed {
                    out.pending.push(Pending {
                        lang: li,
                        target,
                        contribution: Contribution {
                            rel: v.rel.clone(),
                            key,
                            value,
                        },
                    });
                }
            }
        }
    }
    out
}

/// What generating one updated directory produced.
struct GenOut {
    events: Vec<Event>,
    /// Errors reported with the walk's.
    walk_errors: Vec<Coded>,
    /// None when the directory has no BUILD file and nothing was generated.
    generated: Option<Generated>,
    index_dirs: Vec<String>,
    /// The index records of what languages provided.
    provided: Vec<Record>,
    /// Contributions for directories above, this one's and those it passes
    /// on.
    pending: Vec<Pending>,
    /// The directories in which a language generated a rule: this one, when
    /// one did, and those below.
    generated_dirs: Arc<GeneratedDirs>,
}

/// The index records of what the languages of directory `v` provided
/// (`ctx.targets.provide`); a provider label that does not parse fails the
/// run, reported to `events`.
fn provided_records(
    run: &Run,
    v: &Visit<Config>,
    provided: Vec<(usize, Provider, Vec<Symbol>)>,
    events: &mut Vec<Event>,
) -> Vec<Record> {
    let c = &v.config;
    let langs = &run.langs;
    let mut out = Vec::with_capacity(provided.len());
    for (li, provider, symbols) in provided {
        let lang = langs.langs[li].spec.name.clone();
        let (label, origin) = match provider {
            Provider::Label(name)
                if name.starts_with("//") || (name.starts_with('@') && name.contains("//")) =>
            {
                match Label::parse(&name) {
                    Ok(mut l) => {
                        if l.repo.is_empty() || l.repo == "@" {
                            l.repo = c.repo_name.clone();
                        }
                        (l, Origin::Provided)
                    }
                    Err(e) => {
                        events.push(Event::critical(
                            &lang,
                            failure::INVALID_LABEL,
                            format!("language `{lang}`: ctx.targets.provide: {e}"),
                        ));
                        continue;
                    }
                }
            }
            Provider::Label(name) => (Label::new(&c.repo_name, &v.rel, &name), Origin::Provided),
            Provider::Import(import) => (
                Label::new(&c.repo_name, &v.rel, ""),
                Origin::Deferred(Arc::new(Deferred {
                    import,
                    resolve: c.resolve.clone(),
                    resolution: resolution_of(&langs.langs[li].spec),
                })),
            ),
        };
        out.push(Record {
            label,
            kind: String::new(),
            imported_as: symbols
                .into_iter()
                .map(|s| ImportSpec {
                    lang: s.lang,
                    imp: s.imp,
                })
                .collect(),
            embeds: Vec::new(),
            lang,
            origin,
            lacking: Vec::new(),
        });
    }
    out
}

/// Fixes and generates updated directory `v` and applies `map_kind`
/// ([`apply_map_kind`]); `below` is what the directories below pass it.
/// `taken` is the directory's BUILD file when the run took it from the
/// listing (see [`Walker::take_file`]); otherwise generation works on a copy
/// of the listing's. What the callbacks read through their hosts goes to
/// `rec`.
fn generate_dir(
    run: &Run,
    v: &Visit<Config>,
    taken: Option<File>,
    srcs: &[LangSources],
    below: &Below<'_>,
    worker: &mut Worker,
    rec: &Rec,
) -> GenOut {
    let c = &v.config;
    let langs = &run.langs;
    let mut out = GenOut {
        events: Vec::new(),
        walk_errors: Vec::new(),
        generated: None,
        index_dirs: Vec::new(),
        provided: Vec::new(),
        pending: Vec::new(),
        generated_dirs: below.generated_dirs.clone(),
    };
    let mut file = taken.or_else(|| v.file().cloned());
    if let Some(f) = &mut file {
        f.keep_deleted_directives = !run.merge.v1;
        fix_langs(run, v, f, worker, &mut out.events);
    }
    let LangsOut {
        rules: mut rules_gen,
        mut empty,
        index_dirs,
        provided,
        pending,
    } = generate_langs(
        run,
        v,
        file.as_ref(),
        srcs,
        below,
        false,
        worker,
        &mut out.events,
        rec,
    );
    out.index_dirs = index_dirs;
    out.pending = pending;
    if c.index_libraries {
        out.provided = provided_records(run, v, provided, &mut out.events);
    }
    out.generated_dirs = below.generated_dirs.with_own(!rules_gen.is_empty());
    if file.is_none() && rules_gen.is_empty() {
        return out;
    }
    if let Some(f) = &mut file {
        change_kinds(run, v, f, &rules_gen, &empty, &mut out.events);
    }

    let KindMapping {
        mapped_kinds,
        mapped_kind_info,
        errors,
    } = apply_map_kind(c, langs, &mut rules_gen, file.as_mut(), &mut empty);
    out.walk_errors.extend(errors);
    // The meta-resolver reads a mapped kind as the first mapping to it: the
    // directory's plain ones, then those applied here, then those of keys
    // that qualify a kind, which a rule's own keyed mapping states more
    // exactly.
    let (qualified, plain): (Vec<_>, Vec<_>) =
        c.kind_map.iter().partition(|(key, m)| **key != m.from_kind);
    let mut state_mapped: Vec<MappedKind> = plain.into_iter().map(|(_, m)| m.clone()).collect();
    state_mapped.extend(mapped_kinds.iter().cloned());
    state_mapped.extend(qualified.into_iter().map(|(_, m)| m.clone()));
    let (aliased, errs) = resolve_alias_map(&c.alias_map, &c.kind_map);
    out.walk_errors.extend(
        errs.into_iter()
            .map(|e| Coded::new(failure::MAP_KIND, format!("looking up mapped kind: {e}"))),
    );
    out.generated = Some(Generated {
        rules_gen,
        empty,
        file,
        mapped_kinds,
        mapped_kind_info,
        aliased,
        state_mapped,
    });
    out
}

/// What applying `map_kind` to a directory's rules recorded.
struct KindMapping {
    /// The replacements applied, in order.
    mapped_kinds: Vec<MappedKind>,
    /// The kind info of each kind a replacement maps to: that of the kind
    /// last mapped to it.
    mapped_kind_info: BTreeMap<String, Arc<KindInfo>>,
    /// Failed lookups: a loop of replacements.
    errors: Vec<Coded>,
}

/// Applies `map_kind` to the generated rules `rules_gen`, the rules of
/// `file` and the rules marked empty `empty`, as Gazelle's update does
/// before its merge, and records each kind a replacement maps to with the
/// kind info of the kind mapped. A generated or existing rule takes the
/// whole chain, by its `map_kind_key` when a directive maps it, and so does
/// a known kind in a rule's first argument (`maybe(kind, ...)`): a kind a
/// language declares or a generic `filegroup` or `alias`, as Gazelle's kind
/// table holds its generic kinds.
///
/// An empty rule takes one step, as in Gazelle, unless it asks for the
/// kind-change step or a directive maps its key: it then follows the whole
/// chain, as `add`'s rules do and as the step compared it, so it matches
/// the existing rule the step changed. Its earlier steps are recorded too,
/// so the load fix-up knows the `.bzl` file of each, as Gazelle's one step
/// makes the first one's known, and drops the symbols the deleted rule
/// leaves unused.
///
/// A `ctx.targets.remove` mark ([`crate::rule::Private::declared_only`])
/// then takes the kind info aspect-gazelle's merge used for it, whose kind
/// table held only the kinds its languages declared: that of the kind last
/// mapped to the mark's kind when a replacement maps one there, else that
/// of the mark's kind, and none when that kind is not declared, a generic
/// `filegroup` or `alias` included. A first argument naming a generic kind
/// no language declares maps no kind for a mark, as aspect-gazelle's
/// update, whose table lacked the kind, left the argument alone. With none,
/// the merge empties no attribute and deletes the rule only when it is a
/// `filegroup` without `srcs` or an `alias` without `actual`
/// ([`Rule::is_empty`]).
///
/// An empty rule whose kind, mapped, is an `alias_kind` wrapper also takes
/// the info of the kind it wraps, as the directive names it, by which the
/// merge decides whether the rule it empties is left empty, as Gazelle's
/// does ([`crate::rule::Private::wrapped_kind`]): for a mark, as for its own
/// kind, else by kind, mapped kinds included.
fn apply_map_kind(
    c: &Config,
    langs: &Languages,
    rules_gen: &mut [Rule],
    file: Option<&mut File>,
    empty: &mut [Rule],
) -> KindMapping {
    let mut out = KindMapping {
        mapped_kinds: Vec::new(),
        mapped_kind_info: BTreeMap::new(),
        errors: Vec::new(),
    };
    // The kind last mapped to each mapped kind by a mapping aspect-gazelle's
    // update makes too, which a mark's kind info follows.
    let mut last_from: BTreeMap<String, String> = BTreeMap::new();
    let mut map_info = |out: &mut KindMapping, to: &str, from: &str, for_marks: bool| {
        out.mapped_kind_info.insert(
            to.to_owned(),
            langs.kinds.get(from).cloned().unwrap_or_default(),
        );
        if for_marks {
            last_from.insert(to.to_owned(), from.to_owned());
        }
    };
    let lookup_error =
        |e: String| Coded::new(failure::MAP_KIND, format!("looking up mapped kind: {e}"));
    let mut record =
        |out: &mut KindMapping, key: Option<&str>, kind: &str, for_marks: bool| -> Option<String> {
            match lookup_keyed_map_kind(&c.kind_map, key, kind) {
                Err(e) => {
                    out.errors.push(lookup_error(e));
                    None
                }
                Ok(None) => None,
                Ok(Some(repl)) => {
                    map_info(out, &repl.kind_name, kind, for_marks);
                    out.mapped_kinds.push(repl.clone());
                    Some(repl.kind_name)
                }
            }
        };
    let existing = file.into_iter().flat_map(|f| f.rules.iter_mut());
    for r in rules_gen.iter_mut().chain(existing) {
        let key = r.private.map_kind_key.clone();
        if let Some(name) = record(&mut out, key.as_deref(), r.kind(), true) {
            r.set_kind(&name);
        }
        let first = r
            .args()
            .first()
            .and_then(|a| a.as_ident())
            .map(str::to_owned);
        if let Some(ident) = first
            && langs.kinds.contains_key(&ident)
            && let Some(name) = record(&mut out, None, &ident, langs.builtins.contains_key(&ident))
        {
            r.update_arg(0, starlark_cst::Expr::ident(name));
        }
    }
    for r in empty.iter_mut() {
        let key = r.private.map_kind_key.as_deref();
        let chained = r.private.change_kind || key.is_some_and(|k| c.kind_map.contains_key(k));
        if chained {
            let start = key
                .filter(|k| c.kind_map.contains_key(*k))
                .unwrap_or(r.kind());
            let mut steps = map_kind_steps(&c.kind_map, start).unwrap_or_default();
            steps.pop();
            for step in steps {
                map_info(&mut out, &step.kind_name, r.kind(), true);
                out.mapped_kinds.push(step);
            }
        }
        let repl = if chained {
            lookup_keyed_map_kind(&c.kind_map, key, r.kind()).unwrap_or_else(|e| {
                out.errors.push(lookup_error(e));
                None
            })
        } else {
            c.kind_map.get(r.kind()).cloned()
        };
        if let Some(repl) = repl {
            map_info(&mut out, &repl.kind_name, r.kind(), true);
            out.mapped_kinds.push(repl.clone());
            r.set_kind(&repl.kind_name);
        }
    }
    let declared_info = |kind: &str| {
        let kind = last_from.get(kind).map_or(kind, String::as_str);
        langs.declared(kind).unwrap_or_default()
    };
    for r in empty.iter_mut() {
        if r.private.declared_only {
            r.private.kind = Some(declared_info(r.kind()));
        }
        if let Some(wrapped) = c.alias_map.get(r.kind()) {
            r.private.wrapped_kind = Some(if r.private.declared_only {
                declared_info(wrapped)
            } else {
                out.mapped_kind_info
                    .get(wrapped)
                    .or_else(|| langs.kinds.get(wrapped))
                    .cloned()
                    .unwrap_or_default()
            });
        }
    }
    out
}

/// The critical error, from language `li`, for a rule `r` it generates in
/// directory `rel` whose name the first rule of `file` of that name holds
/// with a kind the merge does not match `r` with and that no language
/// declared without `gazelle_resolution` declares, `map_kind` applied:
/// aspect-gazelle's host failed the run there, where the merge would leave
/// the existing rule as it is and drop `r`. None for a language declared
/// with `gazelle_resolution`, whose rule Gazelle's merge drops without a
/// word, and for a rule that asks for the kind-change step.
fn name_clash(
    langs: &Languages,
    li: usize,
    state: &KindState,
    file: Option<&File>,
    rel: &str,
    r: &Rule,
) -> Option<Event> {
    let lang = &langs.langs[li];
    if lang.spec.gazelle_resolution || r.private.change_kind || !r.private.lacks.is_empty() {
        return None;
    }
    let name = r.name();
    if name.is_empty() {
        return None;
    }
    let existing = file?.rules.iter().find(|e| e.name() == name)?;
    let kind = state.rule_merged_as(r);
    let target = state.merge_target(existing.kind());
    if target == kind {
        return None;
    }
    let declared = langs
        .langs
        .iter()
        .filter(|l| !l.spec.gazelle_resolution)
        .flat_map(|l| &l.kinds)
        .any(|k| state.merged_as(&k.name) == target);
    if declared {
        return None;
    }
    Some(Event::critical(
        &lang.spec.name,
        &failure::qualified(&lang.spec.name, failure::NAME_CLASH),
        format!(
            ": failed to generate target {:?} of kind {kind:?}: a target of kind {:?} with the same name already exists; rename one of them",
            Label::new("", rel, &name).to_string(),
            existing.kind(),
        ),
    ))
}

/// Runs the kind-change step ([`kind_change`]) for each generated or empty
/// rule of directory `v` that asks for it, on the one rule of `f` with its
/// name, before `map_kind` renames either. The two kinds are compared as the
/// merge matches them, at the end of their `map_kind` chains (from the
/// rule's `map_kind_key` when a directive maps it), which an empty rule
/// that asks for the step follows too, with an
/// `alias_kind` wrapper read as the kind it wraps, and the old kind's merge
/// info is the one the ownership query answers with. A rule whose kind
/// changes takes the generated rule's `map_kind_key` too, so `map_kind`
/// renames the two alike. A rule the step cannot reconcile stays as it was
/// and fails the run, with an error from the generating language.
fn change_kinds(
    run: &Run,
    v: &Visit<Config>,
    f: &mut File,
    rules_gen: &[Rule],
    empty: &[Rule],
    events: &mut Vec<Event>,
) {
    let state = KindState::of(&v.config);
    for g in rules_gen.iter().chain(empty) {
        if !g.private.change_kind && g.private.lacks.is_empty() {
            continue;
        }
        let name = g.name();
        let mut same_name = f
            .rules
            .iter()
            .enumerate()
            .filter(|(_, r)| !name.is_empty() && r.name() == name);
        let (Some((i, existing)), None) = (same_name.next(), same_name.next()) else {
            continue;
        };
        let Some(new) = &g.private.kind else { continue };
        let changes_kind =
            g.private.change_kind && state.merge_target(existing.kind()) != state.rule_merged_as(g);
        let old = state.kind_info(&run.langs.kinds, existing);
        let change = kind_change::Change {
            kind: g.kind(),
            changes_kind,
            old: old.as_deref(),
            new,
            lacks: &g.private.lacks,
            globs: v.config.globs,
        };
        match kind_change::reconcile(existing, change) {
            Ok(None) => {}
            Ok(Some(mut r)) => {
                if changes_kind {
                    r.private.map_kind_key = g.private.map_kind_key.clone();
                }
                f.rules[i] = r;
            }
            Err(refusals) => {
                let lang = g
                    .private
                    .lang
                    .map(|li| run.langs.langs[li].spec.name.clone())
                    .unwrap_or_default();
                let label = Label::new("", &v.rel, &name).to_string();
                let message = kind_change::refusal_message(
                    &label,
                    &state.rule_merged_as(g),
                    changes_kind,
                    &refusals,
                );
                events.push(Event::critical(
                    &lang,
                    failure::KIND_CHANGE_REFUSED,
                    format!(": {message}"),
                ));
            }
        }
    }
}

/// Merges a directory's generated rules into its BUILD file, or a new one,
/// before resolution.
fn merge_dir(run: &Run, v: &Visit<Config>, g: Generated) -> (Visited, Vec<Event>) {
    let c = &v.config;
    let mut events = Vec::new();
    let mut rules_gen: Vec<GenRule>;
    let file = match g.file {
        None => {
            let path = run.root.join(&v.rel).join(c.default_build_file_name());
            let mut f = File::empty(path, &v.rel);
            f.profile = run.profile.clone();
            rules_gen = g
                .rules_gen
                .into_iter()
                .map(|rule| GenRule::Inserted(f.insert_rule(rule)))
                .collect();
            f
        }
        Some(mut f) => {
            rules_gen = g.rules_gen.into_iter().map(GenRule::Generated).collect();
            let mut log = Vec::new();
            let kind_info = kind_info_fn(&run.langs, &g.mapped_kind_info);
            let ignored = |p: &str| c.walk.bazel_ignores_dir(p);
            let tree = Tree {
                root: &run.root,
                pkg: &v.rel,
                ignored_dir: &ignored,
            };
            let errs = merge_file(
                &mut f,
                MergeArgs {
                    phase: Phase::PreResolve,
                    empty: &g.empty,
                    generated: &mut rules_gen,
                    kind_info: &kind_info,
                    aliased: &g.aliased,
                    opts: run.merge,
                    globs: Globs {
                        mode: c.globs,
                        tree: Some(&tree),
                    },
                },
                &mut log,
            );
            events.extend(log.into_iter().map(|n| Event::logged(n, Some(&v.rel))));
            events.extend(errs.into_iter().map(|e| Event::error(e.about(&v.rel))));
            f
        }
    };
    events.extend(duplicate_rules(run, &v.rel, &file, &rules_gen));
    (
        Visited {
            rel: v.rel.clone(),
            config: Arc::new(c.clone()),
            rules_gen,
            empty: g.empty,
            file,
            mapped_kinds: g.mapped_kinds,
            mapped_kind_info: g.mapped_kind_info,
            aliased: g.aliased,
            state_mapped: g.state_mapped,
            files: Arc::new(v.regular_files.clone()),
        },
        events,
    )
}

/// An error of severity failing for each name that, once a directory's
/// generated rules are merged into `file`, more than one rule has, one of
/// them a rule the merge appended (`rules_gen`, as [`GenRule::Inserted`]):
/// Gazelle appends two generated rules of one name that match no existing
/// rule, as a language may generate them, and Bazel rejects the package. The
/// file is written all the same, as the reference writes it, and the run
/// exits 1. The error is the appending language's
/// ([`failure::DUPLICATE_RULE`]) and names the package, the name and the
/// rules' kinds. Rules that matched existing ones of other names are not
/// counted, nor a file's own rules of one name that no generated rule joins.
fn duplicate_rules(run: &Run, rel: &str, file: &File, rules_gen: &[GenRule]) -> Vec<Event> {
    let inserted: HashSet<u64> = rules_gen
        .iter()
        .filter_map(|g| match g {
            GenRule::Inserted(id) => Some(*id),
            GenRule::Generated(_) => None,
        })
        .collect();
    let mut by_name: BTreeMap<String, Vec<&Rule>> = BTreeMap::new();
    for r in &file.rules {
        let name = r.name();
        if !name.is_empty() {
            by_name.entry(name).or_default().push(r);
        }
    }
    let mut events = Vec::new();
    for (name, rules) in by_name {
        if rules.len() < 2 {
            continue;
        }
        let Some(appended) = rules.iter().find(|r| inserted.contains(&r.id())) else {
            continue;
        };
        let lang = appended
            .private
            .lang
            .map(|li| run.langs.langs[li].spec.name.clone())
            .unwrap_or_default();
        let kinds: Vec<&str> = rules.iter().map(|r| r.kind()).collect();
        events.push(Event::Error {
            severity: Severity::Failing,
            lang: Some(lang.clone()),
            text: format!(
                "//{rel}: {} rules are named {name} ({}), which Bazel rejects; give all but one of them another name",
                rules.len(),
                kinds.join(", ")
            ),
            codes: vec![failure::qualified(&lang, failure::DUPLICATE_RULE)],
            subject: Some(rel.to_owned()),
            reported: false,
        });
    }
    events
}

/// The kind info merging uses for a rule: its language's, when generated,
/// else by kind, mapped kinds included.
fn kind_info_fn<'a>(
    langs: &'a Languages,
    mapped: &'a BTreeMap<String, Arc<KindInfo>>,
) -> impl Fn(&Rule) -> KindInfo + 'a {
    move |r: &Rule| {
        if let Some(k) = &r.private.kind {
            return (**k).clone();
        }
        mapped
            .get(r.kind())
            .or_else(|| langs.kinds.get(r.kind()))
            .map(|k| (**k).clone())
            .unwrap_or_default()
    }
}

/// A directory's records for the index: `provided`, the records of what its
/// languages provided, then, when its configuration indexes libraries, those
/// of its rules, the merged rules of an updated directory, the rules as read
/// of one only indexed. In a directory only indexed, the languages that
/// index with `generate_rules` generate first ([`index_by_generating`]).
/// What the callbacks read through their hosts goes to `rec`.
fn index_dir(
    run: &Run,
    d: &Dir,
    provided: Vec<Record>,
    worker: &mut Worker,
    rec: &Rec,
) -> (Vec<Record>, Vec<Event>) {
    let v = &d.visit;
    let c = &v.config;
    let mut records = provided;
    let mut events = Vec::new();
    if !c.index_libraries {
        return (records, events);
    }
    let files = Arc::new(v.regular_files.clone());
    let (file, state) = if v.update {
        let Some(visited) = &d.visited else {
            return (records, events);
        };
        (
            &visited.file,
            KindState::with(c, visited.state_mapped.clone()),
        )
    } else {
        let Some(f) = v.file() else {
            return (records, events);
        };
        (f, KindState::of(c))
    };
    let handled = if v.update {
        HashSet::new()
    } else {
        index_by_generating(run, v, file, &state, worker, &mut records, &mut events, rec)
    };
    // Bazel resolves a name a rule of the package has to the rule, even when
    // a regular file shares it.
    let rules: HashSet<String> = file.rules.iter().map(Rule::name).collect();
    let regular: HashSet<&str> = v
        .regular_files
        .iter()
        .map(String::as_str)
        .filter(|f| !rules.contains(*f))
        .collect();
    for r in file.rules.iter().filter(|r| !handled.contains(&r.name())) {
        index_rule(
            run,
            c,
            &v.rel,
            &files,
            r,
            &regular,
            &state,
            worker,
            &mut records,
            &mut events,
            rec,
        );
    }
    (records, events)
}

/// Indexes directory `v`, which the run indexes but does not update, whose
/// BUILD file is `file`, by calling the `generate_rules` of each language
/// enabled there that indexes with it (`index_with_generate_rules`), as
/// aspect-gazelle's orion host indexed a package it did not generate: only
/// when `file` has a rule of a kind a language not declared with
/// `gazelle_resolution` indexes, as the host ran only when Gazelle asked it
/// for the imports of a rule of an extension's kind. What the languages
/// provide (`ctx.targets.provide`) goes to `records`, and so does each
/// rule of `file` a generated rule of its name and kind matches, with what
/// the generated rule provides; the generated rules are dropped. Each
/// language sees the rules the languages before it generated, and no
/// contributions from below. Returns the names of the rules indexed so, and
/// of those a language removed or emptied (`ctx.targets.remove`,
/// `ctx.targets.empty`) that no generated rule matches and that the merge
/// of an update would delete, which no `imports` callback indexes: the
/// marks and a copy of `file` take `map_kind` as an update's do
/// ([`apply_map_kind`]) and go through the merge's emptying, though not
/// through `fix` or the kind-change step.
#[allow(clippy::too_many_arguments)]
fn index_by_generating(
    run: &Run,
    v: &Visit<Config>,
    file: &File,
    state: &KindState,
    worker: &mut Worker,
    records: &mut Vec<Record>,
    events: &mut Vec<Event>,
    rec: &Rec,
) -> HashSet<String> {
    let c = &v.config;
    let langs = &run.langs.langs;
    let to_index =
        |(li, l): (usize, &Language)| l.spec.index_with_generate_rules && c.runs(li, &l.spec.name);
    let extension_rule = |r: &Rule| {
        state
            .resolver(&run.langs, r)
            .is_some_and(|(li, _)| !langs[li].spec.gazelle_resolution)
    };
    if !langs.iter().enumerate().any(to_index) || !file.rules.iter().any(extension_rule) {
        return HashSet::new();
    }
    let srcs: Vec<LangSources> = langs
        .iter()
        .enumerate()
        .map(|(li, l)| LangSources {
            groups: if to_index((li, l)) {
                sources(&l.spec, &v.regular_files, &c.valid_build_file_names)
            } else {
                Vec::new()
            },
        })
        .collect();
    let out = generate_langs(
        run,
        v,
        Some(file),
        &srcs,
        &Below {
            contributions: &[],
            generated_dirs: &Arc::default(),
        },
        true,
        worker,
        events,
        rec,
    );
    records.extend(provided_records(run, v, out.provided, events));
    let existing = |g: &Rule| {
        let name = g.name();
        file.rules.iter().find(move |r| {
            r.name() == name
                && state
                    .resolver(&run.langs, r)
                    .is_some_and(|(_, inverse)| inverse.as_deref().unwrap_or(r.kind()) == g.kind())
        })
    };
    let mut indexed = HashSet::new();
    for g in out.rules.iter().filter(|g| !g.private.provides.is_empty()) {
        let name = g.name();
        let matched = existing(g);
        let (Some(r), Some(li)) = (matched, g.private.lang) else {
            continue;
        };
        if !indexed.insert(name.clone()) {
            continue;
        }
        records.push(Record {
            label: Label::new(&c.repo_name, &v.rel, &name),
            kind: r.kind().to_owned(),
            imported_as: g
                .private
                .provides
                .iter()
                .map(|s| ImportSpec {
                    lang: s.lang.clone(),
                    imp: s.imp.clone(),
                })
                .collect(),
            embeds: Vec::new(),
            lang: langs[li].spec.name.clone(),
            origin: Origin::Rule,
            lacking: Vec::new(),
        });
    }
    let generated: HashSet<String> = out.rules.iter().map(Rule::name).collect();
    let mut empty: Vec<Rule> = out
        .empty
        .into_iter()
        .filter(|e| !generated.contains(&e.name()))
        .collect();
    if empty.is_empty() {
        return indexed;
    }
    let mut merged = file.clone();
    let mut rules_gen = out.rules;
    let mapping = apply_map_kind(c, &run.langs, &mut rules_gen, Some(&mut merged), &mut empty);
    let (aliased, _) = resolve_alias_map(&c.alias_map, &c.kind_map);
    merge_file(
        &mut merged,
        MergeArgs {
            phase: Phase::PreResolve,
            empty: &empty,
            generated: &mut [],
            kind_info: &kind_info_fn(&run.langs, &mapping.mapped_kind_info),
            aliased: &aliased,
            opts: run.merge,
            globs: Globs {
                mode: c.globs,
                tree: None,
            },
        },
        &mut Vec::new(),
    );
    let count = |f: &File, name: &str| f.rules.iter().filter(|r| r.name() == name).count();
    for e in &empty {
        let name = e.name();
        if count(&merged, &name) < count(file, &name) {
            indexed.insert(name);
        }
    }
    indexed
}

/// Adds `r`, a rule of directory `rel`, whose package's regular files, by
/// path from the package, are `files` and, as a set less those a rule of the
/// package is named like, `regular`, to the index when its language says how
/// it is imported: a generated rule by the `provides` it still backs as
/// merged, with those it lacks ([`provides::backing`]), else through the
/// `imports` hook of the language that indexes its kind in the directory
/// ([`Languages::indexer`]), as Gazelle indexes a rule by its kind, but for
/// a rule a language generated of a kind it declares and another owns, or
/// that none declares, which that language indexes.
#[allow(clippy::too_many_arguments)]
fn index_rule(
    run: &Run,
    c: &Config,
    rel: &str,
    files: &Arc<Vec<String>>,
    r: &Rule,
    regular: &HashSet<&str>,
    state: &KindState,
    worker: &mut Worker,
    records: &mut Vec<Record>,
    events: &mut Vec<Event>,
    rec: &Rec,
) {
    let Some((li, inverse)) = state.resolver(&run.langs, r) else {
        return;
    };
    let kind = inverse.as_deref().unwrap_or(r.kind());
    let by_kind = run.langs.builtins.get(kind).is_some_and(|&owner| {
        owner == li || r.private.provides.is_empty() && run.langs.kind_of(li, kind).is_none()
    });
    let li = if by_kind {
        match run.langs.indexer(kind, |i, name| c.runs(i, name)) {
            Some(i) => i,
            None => return,
        }
    } else {
        li
    };
    let lang = &run.langs.langs[li];
    if !c.runs(li, &lang.spec.name) {
        return;
    }
    let label = Label::new(&c.repo_name, rel, &r.name());
    let spec = |s: &Symbol| ImportSpec {
        lang: s.lang.clone(),
        imp: s.imp.clone(),
    };
    let mut lacking = Vec::new();
    let (imported_as, embeds) = if r.private.lang == Some(li) && !r.private.provides.is_empty() {
        let info = state.kind_info(&run.langs.kinds, r).unwrap_or_default();
        let b = provides::backing(r, rel, &info, regular, c.globs);
        lacking = b
            .lacking
            .into_iter()
            .map(|(s, attrs)| Lacking {
                import: spec(s),
                file: s.file.clone().unwrap_or_default(),
                attrs,
            })
            .collect();
        (b.held.into_iter().map(spec).collect(), Vec::new())
    } else {
        let request = RuleRequest {
            rel: rel.to_owned(),
            config: c.lang[li].values.to_vec(),
            data: c.lang[li].data.clone(),
            rule: rule_view(
                r,
                inverse.as_deref().unwrap_or(r.kind()),
                state.kind_info(&run.langs.kinds, r).as_deref(),
                c.globs,
            ),
            label: label.to_string(),
            files: files.clone(),
            finders: Arc::default(),
            host: HostRef::new(RuleHost {
                names: run.apparent.clone(),
                files: run.files.clone(),
                lang_index: li,
                resolve: c.resolve.clone(),
                resolution: run.langs.resolution.clone(),
                index: None,
                from: label.clone(),
                walk: c.walk.clone(),
                rec: rec.clone(),
            }),
        };
        match worker.imports(&lang.spec, &request) {
            Err(e) => {
                events.extend(failed_call(&run.root, Some(rel), e));
                return;
            }
            Ok(o) => {
                events.extend(said(
                    &run.root,
                    Some(&lang.spec.name),
                    Some(rel),
                    o.messages,
                ));
                let Some(ix) = o.indexed.filter(|ix| ix.importable) else {
                    return;
                };
                let mut embeds = Vec::new();
                for e in &ix.embeds {
                    match Label::parse(e) {
                        Ok(l) => embeds.push(l.abs(&label.repo, &label.pkg)),
                        Err(err) => events.push(Event::error(Coded::new(
                            failure::INVALID_LABEL,
                            format!("language {}: {err}", lang.spec.name),
                        ))),
                    }
                }
                (ix.imports, embeds)
            }
        }
    };
    records.push(Record {
        label,
        kind: r.kind().to_owned(),
        imported_as,
        embeds,
        lang: lang.spec.name.clone(),
        origin: Origin::Rule,
        lacking,
    });
}

/// The languages enabled in configuration `c` with a `find` callback, with
/// their configuration there, for `ctx.finders`.
fn finders(langs: &Languages, c: &Config) -> Arc<Vec<Finder>> {
    Arc::new(
        langs
            .langs
            .iter()
            .enumerate()
            .filter(|(li, l)| c.runs(*li, &l.spec.name) && l.spec.callback(Hook::Find).is_some())
            .map(|(li, l)| Finder {
                language: l.spec.clone(),
                config: c.lang[li].values.to_vec(),
                data: c.lang[li].data.clone(),
            })
            .collect(),
    )
}

/// Resolves directory `v`'s generated rules and merges their resolve
/// attributes into its file. A rule is resolved by its language's `resolve`
/// callback, or, when it holds placeholders and its language has none, by
/// the AXL library's default chain. What the callbacks read through their
/// hosts, index lookups included, goes to `rec`.
fn resolve_dir(
    run: &Run,
    index: &Arc<RuleIndex>,
    mut v: Visited,
    worker: &mut Worker,
    rec: &Rec,
) -> (Visited, Vec<Event>) {
    let mut events = Vec::new();
    let c = v.config.clone();
    let state = KindState::with(&c, v.state_mapped.clone());
    let finders = finders(&run.langs, &c);
    for g in &mut v.rules_gen {
        let target: &mut Rule = match g {
            GenRule::Inserted(id) => v
                .file
                .rule_mut(*id)
                .expect("an inserted rule is in its file"),
            GenRule::Generated(rule) => rule,
        };
        let Some((li, inverse)) = state.resolver(&run.langs, target) else {
            continue;
        };
        let lang = &run.langs.langs[li];
        if lang.spec.callback(Hook::Resolve).is_none() && target.private.pending.is_empty() {
            continue;
        }
        let from = Label::new(&c.repo_name, &v.rel, &target.name());
        let request = RuleRequest {
            rel: v.rel.clone(),
            config: c.lang[li].values.to_vec(),
            data: c.lang[li].data.clone(),
            rule: rule_view(
                target,
                inverse.as_deref().unwrap_or(target.kind()),
                state.kind_info(&run.langs.kinds, target).as_deref(),
                c.globs,
            ),
            label: from.to_string(),
            files: v.files.clone(),
            finders: finders.clone(),
            host: HostRef::new(RuleHost {
                names: run.apparent.clone(),
                files: run.files.clone(),
                lang_index: li,
                resolve: c.resolve.clone(),
                resolution: run.langs.resolution.clone(),
                index: Some(index.clone()),
                from: from.clone(),
                walk: c.walk.clone(),
                rec: rec.clone(),
            }),
        };
        match worker.resolve(&lang.spec, &request) {
            Err(e) => events.extend(failed_call(&run.root, Some(&v.rel), e)),
            Ok(o) => {
                events.extend(said(
                    &run.root,
                    Some(&lang.spec.name),
                    Some(&v.rel),
                    o.messages,
                ));
                for (k, val) in o.attrs {
                    set_resolved(target, &k, val);
                }
            }
        }
    }
    let mut log = Vec::new();
    let mapped_kind_info = std::mem::take(&mut v.mapped_kind_info);
    let kind_info = kind_info_fn(&run.langs, &mapped_kind_info);
    let empty = std::mem::take(&mut v.empty);
    let ignored = |p: &str| c.walk.bazel_ignores_dir(p);
    let tree = Tree {
        root: &run.root,
        pkg: &v.rel,
        ignored_dir: &ignored,
    };
    let errs = merge_file(
        &mut v.file,
        MergeArgs {
            phase: Phase::PostResolve,
            empty: &empty,
            generated: &mut v.rules_gen,
            kind_info: &kind_info,
            aliased: &v.aliased,
            opts: run.merge,
            globs: Globs {
                mode: c.globs,
                tree: Some(&tree),
            },
        },
        &mut log,
    );
    drop(kind_info);
    v.empty = empty;
    v.mapped_kind_info = mapped_kind_info;
    events.extend(log.into_iter().map(|n| Event::logged(n, Some(&v.rel))));
    events.extend(errs.into_iter().map(|e| Event::error(e.about(&v.rel))));
    (v, events)
}

/// Sets attribute `key` of `r` to `value`, removing it when the value is
/// None or an empty list.
fn set_resolved(r: &mut Rule, key: &str, value: AttrValue) {
    match &value {
        AttrValue::None => r.del_attr(key),
        AttrValue::List(items) if items.is_empty() => r.del_attr(key),
        _ => match expr_from_value(&value) {
            Some(e) => r.set_attr(key, e),
            None => r.del_attr(key),
        },
    }
}

/// What emitting a file printed, and what it wrote.
#[derive(Debug, Clone, Default)]
struct Emission {
    stdout: Vec<u8>,
    /// The diff, in diff mode with a patch file.
    patch: String,
    /// Whether the run fails for it: a diff that is not empty.
    fail: bool,
    /// The content written, in fix mode.
    wrote: Option<Vec<u8>>,
}

impl State {
    /// Reports what emitting a file printed, or why it failed.
    fn apply(&mut self, emitted: Result<Emission, String>) {
        match emitted {
            Err(e) => self.rep.report(Event::error(Coded::new(failure::EMIT, e))),
            Ok(e) => {
                self.rep.stdout.extend_from_slice(&e.stdout);
                self.patch.push_str(&e.patch);
                if e.fail {
                    self.rep.report(Event::Fail);
                }
            }
        }
    }
}

/// Writes, prints or diffs `f`, formatted, as `options.mode` says.
fn emit(options: &Options, root: &Path, f: &mut File) -> Result<Emission, String> {
    let content = f.format();
    emit_content(options, root, f, content)
}

/// Writes, prints or diffs `content` as `f`'s new content, as
/// `options.mode` says.
fn emit_content(
    options: &Options,
    root: &Path,
    f: &mut File,
    content: Vec<u8>,
) -> Result<Emission, String> {
    let mut out = Emission::default();
    let old = f.content.clone().unwrap_or_default();
    match options.mode {
        Mode::Print => {
            out.stdout
                .extend_from_slice(format!(">>> {}\n", f.path.display()).as_bytes());
            out.stdout.extend_from_slice(&content);
        }
        Mode::Fix => {
            if old == content {
                return Ok(out);
            }
            if let Some(parent) = f.path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    format!("mkdir {}: {}", parent.display(), errno::go_io_error(&e))
                })?;
            }
            std::fs::write(&f.path, &content)
                .map_err(|e| format!("open {}: {}", f.path.display(), errno::go_io_error(&e)))?;
            if options.print0 {
                out.stdout
                    .extend_from_slice(f.path.to_string_lossy().as_bytes());
                out.stdout.push(0);
            }
            out.wrote = Some(content.clone());
            f.content = Some(content);
        }
        Mode::Diff => {
            if old == content {
                return Ok(out);
            }
            let rel = f
                .path
                .strip_prefix(root)
                .unwrap_or(&f.path)
                .to_string_lossy()
                .replace('\\', "/");
            let from = if f.path.exists() {
                rel.as_str()
            } else {
                "/dev/null"
            };
            let a = if old.is_empty() {
                Vec::new()
            } else {
                diff::split_lines(&String::from_utf8_lossy(&old))
            };
            let b = diff::split_lines(&String::from_utf8_lossy(&content));
            let trim = |mut lines: Vec<String>| {
                if lines.last().is_some_and(|l| l == "\n") {
                    lines.pop();
                }
                lines
            };
            let text = diff::unified_diff(
                &trim(a.clone()),
                &trim(b.clone()),
                from,
                &rel,
                "1970-01-01 00:00:00.000000001 +0000",
                3,
            );
            if options.patch.is_some() {
                out.patch.push_str(&text);
            } else {
                out.stdout.extend_from_slice(text.as_bytes());
            }
            out.fail = !diff::unified_diff(&a, &b, from, &rel, "", 3).is_empty();
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_join_cleans_lexically_and_keeps_an_absolute_path() {
        let join = |dir: &str, p: &str| go_join(Path::new(dir), Path::new(p)).display().to_string();
        assert_eq!(join("/w/lnk", "./a/x.patch"), "/w/lnk/a/x.patch");
        assert_eq!(join("/w/lnk", "missing/../a/x.patch"), "/w/lnk/a/x.patch");
        assert_eq!(join("/w", "../../x.patch"), "/x.patch");
        assert_eq!(join("w", "../../x.patch"), "../x.patch");
        assert_eq!(join("/w", "/abs/./x.patch"), "/abs/./x.patch");
    }
}
