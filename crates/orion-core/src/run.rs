//! One run of the pipeline, as Gazelle v2's `fix-update` runs it:
//!
//! 1. **Set up**: the repository root, its name and `MODULE.bazel`'s apparent
//!    names, the directories to update and the walk mode.
//! 2. **Walk** the repository ([`crate::walk`]), configuring each visited
//!    directory with the core's directives, then run each language's typed
//!    directives and `configure` callback top-down, a directory after its
//!    parent, on worker threads.
//! 3. **Extract**: run each language's extractions over the files its source
//!    groups claim in the directories to update, in parallel, through the
//!    extraction cache ([`orion_extract`]).
//! 4. **Generate**, a directory after every visited directory below it,
//!    directories with no such ordering concurrently: each language in run
//!    order generates rules, seeing the rules earlier languages generated
//!    as `ctx.other_gen`, `map_kind` applies, the rules merge into the
//!    BUILD file before resolution, and the directory's rules are indexed.
//!    A directory only indexed skips generation.
//! 5. **Resolve**: each generated rule's language resolves it (its `resolve`
//!    callback, or the default chain for `orion.Import` placeholders), and
//!    the resolve attributes merge.
//! 6. **Emit**: loads are fixed and each file is written, printed or diffed.
//!
//! [`generate_rules`] runs steps 1 to 3 and then only each language's
//! `generate` in the directories holding a `BUILD.want`, rendering what they
//! generated alone, as Gazelle's `TestGenerateRules` does.
//!
//! Callbacks ask the core questions through an [`orion_axl::Host`]: the
//! apparent names of modules, which existing rule a generated rule would
//! merge into, and, when resolving, `resolve` directive overrides and the
//! index.
//!
//! Every message is collected per directory and reported in the order
//! Gazelle reports it, whatever order directories ran in. Errors follow
//! Gazelle's severities: an error fails the run under `strict`, a critical
//! error (a callback that fails) always does, and a failed run writes
//! nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use orion_axl::values::{ImportSpec, SourceMatcher};
use orion_axl::{
    AttrValue, BuildFileView, ConfigureRequest, ExprValue, Extracted, Files, Found,
    GenerateRequest, Host, HostRef, LanguageSpec, LoadView, RuleRequest, RuleView, Worker,
};
use orion_extract::{Cache, FileJob, Outcome};

use crate::config::{
    self, Config, Index, LangConfig, MappedKind, Mode, Options, Recursive, ResolveConfig,
    configure_core, typed_values,
};
use crate::diff;
use crate::directive::{Directive, Prefix};
use crate::glob;
use crate::index::{Record, RuleIndex, resolve_import};
use crate::label::Label;
use crate::language::{Languages, apply_kind_mappings, lookup_map_kind, resolve_alias_map};
use crate::merge::MergeOptions;
use crate::merger::{GenRule, LoadFixer, MergeArgs, Phase, find_match, merge_file};
use crate::pool;
use crate::rule::{File, KindInfo, Rule, expr_from_value, generic_kind};
use crate::walk::{self, DirCache, Visit, WalkConfig, WalkMode};

/// What a run printed and how it ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// How serious an error is, as Gazelle's severities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Output may be wrong; the run fails under `strict`.
    Error,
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
    /// A line a callback printed.
    Print(String),
    /// An error, from a language when `lang` is set.
    Error {
        severity: Severity,
        lang: Option<String>,
        text: String,
    },
    /// The run fails without a message.
    Fail,
}

impl Event {
    fn error(text: impl Into<String>) -> Event {
        Event::Error {
            severity: Severity::Error,
            lang: None,
            text: text.into(),
        }
    }

    fn critical(lang: &str, text: impl Into<String>) -> Event {
        Event::Error {
            severity: Severity::Critical,
            lang: Some(lang.to_owned()),
            text: text.into(),
        }
    }
}

/// Writes events as Gazelle's error handler logs them and tracks failure.
struct Reporter {
    prefix: String,
    strict: bool,
    failed: bool,
    stdout: Vec<u8>,
    stderr: String,
}

impl Reporter {
    fn report(&mut self, e: Event) {
        match e {
            Event::Log(t) => self.line(&t),
            Event::Print(t) => {
                self.stderr.push_str(&t);
                self.stderr.push('\n');
            }
            Event::Fail => self.failed = true,
            Event::Error { severity, lang, text } => {
                if severity == Severity::Critical || (severity == Severity::Error && self.strict) {
                    self.failed = true;
                }
                let sev = match severity {
                    Severity::Error => "",
                    Severity::Warning => ": warning",
                    Severity::Critical => ": critical",
                };
                let lang = lang.map(|l| format!(": {l}")).unwrap_or_default();
                self.line(&format!("{sev}{lang}{text}"));
            }
        }
    }

    fn line(&mut self, text: &str) {
        self.stderr.push_str(&self.prefix);
        self.stderr.push_str(text);
        if !text.ends_with('\n') {
            self.stderr.push('\n');
        }
    }

    fn output(self) -> Output {
        Output {
            exit_code: i32::from(self.failed),
            stdout: self.stdout,
            stderr: self.stderr,
        }
    }
}

/// The private datum `generate_rules` renders as an attribute: Gazelle's
/// `config.GazelleImportsKey`, the imports a language resolves a rule from.
pub const GAZELLE_IMPORTS_KEY: &str = "_gazelle_imports";

/// Runs the pipeline with `specs`, the languages in run order.
pub fn run(specs: &[LanguageSpec], options: &Options) -> Output {
    let mut rep = Reporter {
        prefix: options.log_prefix.clone(),
        strict: options.strict,
        failed: false,
        stdout: Vec::new(),
        stderr: String::new(),
    };
    if let Err(message) = run_inner(specs, options, &mut rep, None) {
        rep.line(&message);
        rep.failed = true;
    }
    rep.output()
}

/// Gazelle's `TestGenerateRules` for `specs`: walks and configures every
/// directory as a run does, then in each directory holding a `BUILD.want`
/// calls each language's `generate` alone (no fix, `map_kind`, merge or
/// resolution) and renders the rules generated there, rules marked empty
/// left out, into an empty BUILD file: each rule's private
/// [`GAZELLE_IMPORTS_KEY`] as an attribute, loads fixed, formatted. Returns
/// the renderings by directory (`""` for the root) and the run's output.
pub fn generate_rules(specs: &[LanguageSpec], options: &Options) -> (BTreeMap<String, Vec<u8>>, Output) {
    let mut rep = Reporter {
        prefix: options.log_prefix.clone(),
        strict: options.strict,
        failed: false,
        stdout: Vec::new(),
        stderr: String::new(),
    };
    let mut rendered = BTreeMap::new();
    if let Err(message) = run_inner(specs, options, &mut rep, Some(&mut rendered)) {
        rep.line(&message);
        rep.failed = true;
    }
    (rendered, rep.output())
}

fn canonical(p: &Path, arg: &str) -> Result<PathBuf, String> {
    p.canonicalize()
        .map_err(|e| format!("{arg}: failed to resolve symlinks: {e}"))
}

/// The state of a directory's rules that indexing and resolution read:
/// Gazelle's meta-resolver for one package.
struct KindState<'a> {
    alias_map: &'a BTreeMap<String, String>,
    mapped: Vec<MappedKind>,
}

impl KindState<'_> {
    /// The language that indexes and resolves `r` and, when `map_kind` or
    /// `alias_kind` changed its kind, the kind its language knows it by.
    fn resolver(&self, langs: &Languages, r: &Rule) -> Option<(usize, Option<String>)> {
        let mut kind = r.kind().to_owned();
        if let Some(w) = self.alias_map.get(&kind) {
            kind = w.clone();
        }
        if let Some(m) = self.mapped.iter().find(|m| m.kind_name == kind) {
            kind = m.from_kind.clone();
        }
        let lang = r.private.lang.or_else(|| langs.builtins.get(&kind).copied())?;
        Some((lang, (kind != r.kind()).then_some(kind)))
    }
}

/// `r` as a callback sees it, with kind `kind`.
fn rule_view(r: &Rule, kind: &str) -> Arc<RuleView> {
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
        private: r.private.data.clone(),
        kept: r
            .attr_keys()
            .into_iter()
            .filter(|k| r.attr_assign(k).is_some_and(|a| crate::rule::should_keep(&a.comments)))
            .collect(),
    })
}

fn build_file_view(f: &File, root: &Path) -> Arc<BuildFileView> {
    Arc::new(BuildFileView {
        path: f
            .path
            .strip_prefix(root)
            .unwrap_or(&f.path)
            .to_string_lossy()
            .into_owned(),
        rules: f.rules.iter().map(|r| rule_view(r, r.kind())).collect(),
        stmt_count: f.stmt_count(),
        loads: f
            .loads
            .iter()
            .map(|l| LoadView {
                name: l.name().to_owned(),
                symbols: l.symbols(),
            })
            .collect(),
    })
}

/// The files of a directory each of `spec`'s source groups claims, in the
/// directory's file order.
fn sources(spec: &LanguageSpec, files: &[String]) -> Vec<(String, Vec<String>)> {
    spec.sources
        .iter()
        .map(|(group, m)| {
            let base = |f: &str| f.rsplit('/').next().unwrap_or(f).to_owned();
            let claimed = files
                .iter()
                .filter(|f| match m {
                    SourceMatcher::Extensions(exts) => exts.iter().any(|e| base(f).ends_with(e.as_str())),
                    SourceMatcher::Files(names) => names.contains(&base(f)),
                    SourceMatcher::Globs(globs) => glob::matches_any(globs, f),
                })
                .cloned()
                .collect();
            (group.clone(), claimed)
        })
        .collect()
}

/// A visited directory's merged state after generation.
struct Visited {
    rel: String,
    config: Arc<Config>,
    rules_gen: Vec<GenRule>,
    empty: Vec<Rule>,
    file: File,
    /// `map_kind` replacements applied here.
    mapped_kinds: Vec<MappedKind>,
    /// Kind info of the kinds replacements map to.
    mapped_kind_info: BTreeMap<String, Arc<KindInfo>>,
    /// `alias_kind` with replacements applied.
    aliased: BTreeMap<String, String>,
    /// Every replacement in effect here, for indexing and resolution.
    state_mapped: Vec<MappedKind>,
    /// The package's regular files, `ctx.files` of `resolve`.
    files: Arc<Vec<String>>,
}

/// What generating one directory produced.
struct DirOutput {
    events: Vec<Event>,
    /// Errors reported with the walk's.
    walk_errors: Vec<String>,
    visited: Option<Visited>,
    records: Vec<Record>,
}

/// What callbacks may read of the repository's files: the walk's listing
/// and each language's extractions, run through the extraction cache.
struct RepoFiles {
    root: PathBuf,
    cache: Arc<Cache>,
    /// Every regular file the walk listed, relative to the root.
    walked: BTreeSet<String>,
    /// Each language's extractions by key, in run order.
    extract: Vec<Vec<(String, Arc<orion_extract::Compiled>)>>,
}

impl RepoFiles {
    /// `ctx.extract(key, path)` for language `li`.
    fn extract(&self, li: usize, key: &str, path: &str) -> Result<Option<Arc<orion_extract::Value>>, String> {
        let Some((_, compiled)) = self.extract[li].iter().find(|(k, _)| k == key) else {
            let keys: Vec<&str> = self.extract[li].iter().map(|(k, _)| k.as_str()).collect();
            return Err(format!("ctx.extract: no extraction {key:?} is declared (declared: {})", keys.join(", ")));
        };
        let clean = walk::clean(path);
        if clean == ".." || clean.starts_with("../") || clean.starts_with('/') {
            return Ok(None);
        }
        let abs = self.root.join(&clean);
        if !abs.is_file() {
            return Ok(None);
        }
        let job = FileJob {
            path: abs,
            rel: clean,
            extractions: vec![compiled.clone()],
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
        self.walked.contains(&walk::clean(path))
    }
}

/// The run's shared, read-only state.
struct Run<'a> {
    langs: &'a Languages,
    files: Arc<RepoFiles>,
    buildtools: starlark_cst::Buildtools,
    root: PathBuf,
    merge: MergeOptions,
    should_fix: bool,
    /// Module name to apparent repository name, from `MODULE.bazel`.
    apparent: Arc<BTreeMap<String, String>>,
}

/// The host of a `configure` call of language `lang`.
struct ConfigureHost {
    names: Arc<BTreeMap<String, String>>,
    files: Arc<RepoFiles>,
    lang: usize,
}

impl Host for ConfigureHost {
    fn apparent_name(&self, module: &str) -> String {
        self.names.get(module).cloned().unwrap_or_default()
    }

    fn extract(&self, key: &str, path: &str) -> Result<Option<Arc<orion_extract::Value>>, String> {
        self.files.extract(self.lang, key, path)
    }

    fn has_file(&self, path: &str) -> Result<bool, String> {
        Ok(self.files.has_file(path))
    }
}

/// The host of a `generate` call: `ctx.match` matches against the
/// directory's BUILD file as the merge will.
struct GenerateHost {
    names: Arc<BTreeMap<String, String>>,
    files: Arc<RepoFiles>,
    lang: usize,
    rules: Arc<Vec<Rule>>,
    kinds: Vec<Arc<KindInfo>>,
    alias_map: BTreeMap<String, String>,
    kind_map: BTreeMap<String, MappedKind>,
}

impl Host for GenerateHost {
    fn apparent_name(&self, module: &str) -> String {
        self.names.get(module).cloned().unwrap_or_default()
    }

    fn match_rule(&self, kind: &str, name: &str, attrs: &[(String, AttrValue)]) -> Result<Option<usize>, String> {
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
        self.files.extract(self.lang, key, path)
    }

    fn has_file(&self, path: &str) -> Result<bool, String> {
        Ok(self.files.has_file(path))
    }

    fn map_kind(&self, kind: &str) -> Result<String, String> {
        Ok(self.kind_map.get(kind).map_or_else(|| kind.to_owned(), |m| m.kind_name.clone()))
    }
}

/// The host of an `imports` or `resolve` call for the rule `from` of
/// language `lang`; `ctx.find` needs the finished index.
struct RuleHost {
    names: Arc<BTreeMap<String, String>>,
    files: Arc<RepoFiles>,
    lang_index: usize,
    resolve: Arc<ResolveConfig>,
    index: Option<Arc<RuleIndex>>,
    from: Label,
    lang: String,
}

impl Host for RuleHost {
    fn apparent_name(&self, module: &str) -> String {
        self.names.get(module).cloned().unwrap_or_default()
    }

    fn override_label(&self, lang: &str, imp: &str) -> Result<Option<String>, String> {
        Ok(self.resolve.find(lang, imp, &self.lang).map(|l| l.to_string()))
    }

    fn find(&self, lang: &str, imp: &str) -> Result<Vec<Found>, String> {
        self.find_provided(lang, imp, &self.lang)
    }

    fn find_provided(&self, lang: &str, imp: &str, provider: &str) -> Result<Vec<Found>, String> {
        let Some(index) = &self.index else {
            return Err("ctx.find is available only in resolve".to_owned());
        };
        let spec = ImportSpec {
            lang: lang.to_owned(),
            imp: imp.to_owned(),
        };
        Ok(index
            .find(&spec, provider)
            .into_iter()
            .map(|r| Found {
                self_import: r.is_self_import(&self.from),
                label: r.label.to_string(),
                embeds: r.embeds.iter().map(Label::to_string).collect(),
            })
            .collect())
    }

    fn relative(&self, label: &str) -> Result<String, String> {
        let l = Label::parse(label).map_err(|e| format!("ctx.relative({label:?}): {e}"))?;
        Ok(l.rel(&self.from.repo, &self.from.pkg).to_string())
    }

    fn extract(&self, key: &str, path: &str) -> Result<Option<Arc<orion_extract::Value>>, String> {
        self.files.extract(self.lang_index, key, path)
    }

    fn has_file(&self, path: &str) -> Result<bool, String> {
        Ok(self.files.has_file(path))
    }
}

/// What generation reads of a directory's sources for one language.
#[derive(Debug, Clone, Default)]
struct LangSources {
    /// The files each source group claims.
    groups: Vec<(String, Vec<String>)>,
    /// Extraction results by claimed file.
    extracted: BTreeMap<String, Arc<Extracted>>,
}

/// Each visit's sources per language, extracted: for a directory to update
/// and a language enabled there, the files its source groups claim and the
/// results of its extractions on them, run in parallel through `cache`.
/// Each file is read at most once whichever languages claim it. An
/// extraction that fails is an error reported with its directory, once per
/// file and extraction.
fn extract_sources(
    run: &Run,
    visits: &[Visit<Config>],
    threads: usize,
    cache: &Cache,
) -> (Vec<Vec<LangSources>>, Vec<Vec<Event>>) {
    let n = run.langs.langs.len();
    let mut out = vec![vec![LangSources::default(); n]; visits.len()];
    let mut jobs: Vec<FileJob> = Vec::new();
    let mut job_of: HashMap<PathBuf, usize> = HashMap::new();
    let mut wants: Vec<(usize, usize, String, usize, Vec<usize>)> = Vec::new();
    for (vi, v) in visits.iter().enumerate() {
        if !v.update {
            continue;
        }
        for (li, lang) in run.langs.langs.iter().enumerate() {
            if !v.config.lang_enabled(&lang.spec.name) {
                continue;
            }
            let groups = sources(&lang.spec, &v.regular_files);
            if !lang.extract.is_empty() {
                let mut seen = BTreeSet::new();
                for path in groups.iter().flat_map(|(_, ps)| ps) {
                    if !seen.insert(path.clone()) {
                        continue;
                    }
                    let abs = run.root.join(&v.rel).join(path);
                    let j = *job_of.entry(abs.clone()).or_insert_with(|| {
                        jobs.push(FileJob {
                            path: abs,
                            rel: path.clone(),
                            extractions: Vec::new(),
                        });
                        jobs.len() - 1
                    });
                    let positions = lang
                        .extract
                        .iter()
                        .map(|(_, c)| {
                            let have = &mut jobs[j].extractions;
                            have.iter().position(|e| e.key() == c.key()).unwrap_or_else(|| {
                                have.push(c.clone());
                                have.len() - 1
                            })
                        })
                        .collect();
                    wants.push((vi, li, path.clone(), j, positions));
                }
            }
            out[vi][li].groups = groups;
        }
    }
    let results = orion_extract::extract(cache, &jobs, threads);
    let mut events = vec![Vec::new(); visits.len()];
    let mut reported = BTreeSet::new();
    for (vi, li, path, j, positions) in wants {
        let lang = &run.langs.langs[li];
        let extracted: Extracted = lang
            .extract
            .iter()
            .zip(positions)
            .map(|((key, _), pos)| {
                let value = match &results[j][pos] {
                    Some(Outcome::Value(v)) => Some(v.clone()),
                    Some(Outcome::Error(e)) => {
                        if reported.insert((j, pos)) {
                            events[vi].push(Event::error(format!(
                                "{}: extract {key:?} of language {}: {e}",
                                walk::join(&visits[vi].rel, &path),
                                lang.spec.name
                            )));
                        }
                        None
                    }
                    Some(Outcome::Skipped) | None => None,
                };
                (key.clone(), value)
            })
            .collect();
        out[vi][li].extracted.insert(path, Arc::new(extracted));
    }
    (out, events)
}

fn run_inner(
    specs: &[LanguageSpec],
    options: &Options,
    rep: &mut Reporter,
    rendered: Option<&mut BTreeMap<String, Vec<u8>>>,
) -> Result<(), String> {
    let work_dir = canonical(&options.work_dir, &options.work_dir.to_string_lossy())?;
    let root_arg = match &options.repo_root {
        Some(r) => work_dir.join(r),
        None => config::find_repo_root(&work_dir).ok_or(
            "-repo_root not specified, and WORKSPACE cannot be found: file does not exist",
        )?,
    };
    let root = canonical(&root_arg, &root_arg.to_string_lossy())?;
    let repo_name = config::repo_name(&root).map_err(|e| format!("failed to extract repository name: {e}"))?;
    let apparent = config::apparent_names(&root).map_err(|e| format!("failed to parse MODULE.bazel: {e}"))?;

    if options.patch.is_some() && options.mode != Mode::Diff {
        let mode = match options.mode {
            Mode::Fix => "fix",
            Mode::Print => "print",
            Mode::Diff => "diff",
        };
        return Err(format!("-patch set but -mode is {mode}, not diff"));
    }
    let dirs: Vec<String> = if options.dirs.is_empty() {
        vec![".".to_owned()]
    } else {
        options.dirs.clone()
    };
    let mut rels = Vec::new();
    for arg in &dirs {
        let dir = canonical(&work_dir.join(arg), arg)?;
        let Ok(rel) = dir.strip_prefix(&root) else {
            return Err(format!(
                "{arg}: not a subdirectory of repo root {}",
                root.display()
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
        _ if rendered.is_some() => WalkMode::VisitAllUpdateSubdirs,
        (true, true) => WalkMode::VisitAllUpdateSubdirs,
        (false, true) => WalkMode::VisitAllUpdateDirs,
        (true, false) => WalkMode::UpdateSubdirs,
        (false, false) => WalkMode::UpdateDirs,
    };

    let langs = Languages::new(specs).map_err(|e| e.to_string())?;
    let mut setup_log = Vec::new();
    let root_walk = Arc::new(WalkConfig::root(
        &root,
        &options.excludes,
        &options.build_file_names,
        &mut setup_log,
    ));
    for l in setup_log {
        rep.report(Event::Log(l));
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
            return Err(e);
        }
        root_lang.push(Arc::new(LangConfig {
            values,
            data: Vec::new(),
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
        walk: root_walk.clone(),
        resolve: Arc::default(),
        lang: root_lang.clone(),
    };
    let threads = if options.jobs == 0 {
        std::thread::available_parallelism().map_or(4, |n| n.get())
    } else {
        options.jobs
    };

    // Walk, configuring with the core's directives.
    let known = langs.known_directives();
    let mut cache = DirCache::new(&root, root_walk, options.buildtools);
    let mut configure = |parent: &Config, rel: &str, f: Option<&File>, wc: &Arc<WalkConfig>| {
        let mut c = parent.clone();
        c.walk = wc.clone();
        c.valid_build_file_names = wc.valid_build_file_names.clone();
        let mut errs = Vec::new();
        if let Some(f) = f {
            errs.extend(crate::language::directive_errors(f, &known));
            errs.extend(configure_core(&mut c, rel, &f.directives));
        }
        Ok::<_, String>((c, errs))
    };
    let walked = walk::walk(&mut cache, &root_config, &rels, mode, &mut configure)?;

    let extract_cache: Arc<Cache> = match &options.extract_cache {
        Some(c) => c.clone(),
        None => Arc::new(Cache::in_memory()),
    };
    let files = Arc::new(RepoFiles {
        root: root.clone(),
        cache: extract_cache.clone(),
        walked: cache.walked_files(),
        extract: langs.langs.iter().map(|l| l.extract.clone()).collect(),
    });
    let run = Run {
        langs: &langs,
        files: files.clone(),
        buildtools: options.buildtools,
        root: root.clone(),
        merge: MergeOptions {
            remove_noop_keep_comments: options.remove_noop_keep_comments || options.fix,
        },
        should_fix: options.fix,
        apparent,
    };

    // Configure languages top-down.
    let configured = &walked.configured;
    let position: BTreeMap<&str, usize> = configured.iter().enumerate().map(|(i, r)| (r.as_str(), i)).collect();
    let nearest = |rel: &str, table: &BTreeMap<&str, usize>| -> Option<usize> {
        let mut r = rel;
        while !r.is_empty() {
            r = walk::parent(r);
            if let Some(&i) = table.get(r) {
                return Some(i);
            }
        }
        None
    };
    let parents: Vec<Option<usize>> = configured.iter().map(|r| nearest(r, &position)).collect();
    let deps: Vec<Vec<usize>> = parents.iter().map(|p| p.iter().copied().collect()).collect();
    let mut infos = Vec::with_capacity(configured.len());
    for rel in configured {
        let (info, _) = cache.get(rel, &mut Vec::new())?;
        infos.push(info);
    }
    type LangOut = (Vec<Arc<LangConfig>>, Vec<Event>, Vec<String>);
    let lang_configs: Vec<LangOut> = pool::run(configured.len(), &deps, threads, &|i, done: &[OnceLock<LangOut>], worker: &mut Worker| {
        let parent: &[Arc<LangConfig>] = match parents[i] {
            Some(p) => &done[p].get().expect("a parent is configured first").0,
            None => &root_lang,
        };
        configure_languages(&run, &configured[i], infos[i].file.as_ref(), parent, worker)
    });
    let lang_of: BTreeMap<&str, usize> = position;

    let visits: Vec<Visit<Config>> = walked
        .visits
        .into_iter()
        .map(|mut v| {
            let i = lang_of.get(v.rel.as_str()).copied().or_else(|| nearest(&v.rel, &lang_of));
            if let Some(i) = i {
                v.config.lang = lang_configs[i].0.clone();
            }
            v
        })
        .collect();

    // Extract, in parallel over every claimed file.
    let cache: &Cache = &extract_cache;
    let (srcs, extract_events) = extract_sources(&run, &visits, threads, cache);
    if let Err(e) = cache.save() {
        rep.report(Event::Log(format!("saving the extraction cache: {e}")));
    }

    if let Some(rendered) = rendered {
        for (_, events, errs) in &lang_configs {
            for e in events {
                rep.report(e.clone());
            }
            for e in errs {
                rep.report(Event::error(e.clone()));
            }
        }
        render_generated(&run, &visits, &srcs, extract_events, &root_config, threads, rep, rendered);
        return Ok(());
    }

    // Generate, a directory after the visited directories below it.
    let visit_pos: BTreeMap<&str, usize> = visits.iter().enumerate().map(|(i, v)| (v.rel.as_str(), i)).collect();
    let mut gen_deps = vec![Vec::new(); visits.len()];
    for (j, v) in visits.iter().enumerate() {
        if let Some(k) = nearest(&v.rel, &visit_pos) {
            gen_deps[k].push(j);
        }
    }
    let extract_events: Vec<Mutex<Vec<Event>>> = extract_events.into_iter().map(Mutex::new).collect();
    let outputs: Vec<DirOutput> = pool::run(visits.len(), &gen_deps, threads, &|i, _: &[OnceLock<DirOutput>], worker: &mut Worker| {
        let events = std::mem::take(&mut *extract_events[i].lock().unwrap());
        generate_dir(&run, &visits[i], &srcs[i], events, worker)
    });

    let mut walk_errors = walked.errors;
    let mut index = RuleIndex::default();
    let mut visited = Vec::new();
    for (v, out) in visits.iter().zip(outputs) {
        for l in &v.log {
            rep.report(Event::Log(l.clone()));
        }
        for e in out.events {
            rep.report(e);
        }
        walk_errors.extend(out.walk_errors);
        for r in out.records {
            index.add(r);
        }
        visited.extend(out.visited);
    }
    for l in walked.log {
        rep.report(Event::Log(l));
    }
    for (_, events, errs) in &lang_configs {
        for e in events {
            rep.report(e.clone());
        }
        walk_errors.extend(errs.iter().cloned());
    }
    for e in walk_errors {
        rep.report(Event::error(e));
    }
    let mut log = Vec::new();
    index.finish(&mut log);
    for l in log {
        rep.report(Event::Log(l));
    }
    let index = Arc::new(index);

    // Resolve, then merge the resolve attributes.
    let slots: Vec<Mutex<Option<Visited>>> = visited.into_iter().map(|v| Mutex::new(Some(v))).collect();
    let no_deps = vec![Vec::new(); slots.len()];
    let resolved: Vec<(Visited, Vec<Event>)> = pool::run(slots.len(), &no_deps, threads, &|i, _: &[OnceLock<(Visited, Vec<Event>)>], worker: &mut Worker| {
        let v = slots[i].lock().unwrap().take().expect("each directory resolves once");
        resolve_dir(&run, &index, v, worker)
    });
    let mut visited = Vec::with_capacity(resolved.len());
    for (v, events) in resolved {
        for e in events {
            rep.report(e);
        }
        visited.push(v);
    }
    if rep.failed {
        return Ok(());
    }

    // Fix loads and emit.
    let loads = langs.loads(&root_config);
    let fixer = LoadFixer::new(&loads);
    let mut patch = String::new();
    for mut v in visited {
        if v.mapped_kinds.is_empty() {
            fixer.fix(&mut v.file);
        } else {
            LoadFixer::new(&apply_kind_mappings(&v.mapped_kinds, &loads)).fix(&mut v.file);
        }
        if let Err(e) = emit(options, &root, &mut v.file, rep, &mut patch) {
            rep.report(Event::error(e));
        }
    }
    if let Some(p) = &options.patch
        && let Err(e) = std::fs::write(work_dir.join(p), patch.as_bytes())
    {
        rep.report(Event::error(format!("open {}: {e}", p.display())));
    }
    Ok(())
}

/// The renderings of [`generate_rules`]: for each updated directory holding
/// a `BUILD.want`, its languages' generated rules alone in an empty BUILD
/// file, with their [`GAZELLE_IMPORTS_KEY`] private data as an attribute
/// and loads fixed for every language's kinds. Messages go to `rep`, the
/// extraction errors first, then each directory's, in visit order.
#[allow(clippy::too_many_arguments)]
fn render_generated(
    run: &Run,
    visits: &[Visit<Config>],
    srcs: &[Vec<LangSources>],
    extract_events: Vec<Vec<Event>>,
    root: &Config,
    threads: usize,
    rep: &mut Reporter,
    rendered: &mut BTreeMap<String, Vec<u8>>,
) {
    let wanted: Vec<usize> = (0..visits.len())
        .filter(|&i| visits[i].update && visits[i].regular_files.iter().any(|f| f == "BUILD.want"))
        .collect();
    let fixer = LoadFixer::new(&run.langs.loads(root));
    let no_deps = vec![Vec::new(); wanted.len()];
    let outs: Vec<(Vec<Event>, Vec<u8>)> = pool::run(wanted.len(), &no_deps, threads, &|k, _: &[OnceLock<(Vec<Event>, Vec<u8>)>], worker: &mut Worker| {
        let v = &visits[wanted[k]];
        let mut events = Vec::new();
        let (generated, _, _, _) = generate_langs(run, v, &srcs[wanted[k]], worker, &mut events);
        let mut f = File::empty(run.root.join(&v.rel).join("BUILD.want"), "");
        f.buildtools = run.buildtools;
        for mut r in generated {
            let imports = r.private.data.iter().find(|(key, _)| key == GAZELLE_IMPORTS_KEY);
            if let Some(e) = imports.and_then(|(_, value)| expr_from_value(value)) {
                r.set_attr(GAZELLE_IMPORTS_KEY, e);
            }
            f.insert_rule(r);
        }
        fixer.fix(&mut f);
        (events, f.format())
    });
    for e in extract_events.into_iter().flatten() {
        rep.report(e);
    }
    for (k, (events, content)) in outs.into_iter().enumerate() {
        for e in events {
            rep.report(e);
        }
        rendered.insert(visits[wanted[k]].rel.clone(), content);
    }
}

/// Each language's configuration of directory `rel`, from its parent's:
/// typed directive values, then the `configure` callback.
fn configure_languages(
    run: &Run,
    rel: &str,
    file: Option<&File>,
    parent: &[Arc<LangConfig>],
    worker: &mut Worker,
) -> (Vec<Arc<LangConfig>>, Vec<Event>, Vec<String>) {
    let mut events = Vec::new();
    let mut errs = Vec::new();
    let directives = file.map(|f| f.directives.as_slice()).unwrap_or(&[]);
    let view = file.map(|f| build_file_view(f, &run.root));
    let mut out = Vec::with_capacity(run.langs.langs.len());
    for (li, lang) in run.langs.langs.iter().enumerate() {
        let own: Vec<Directive> = directives
            .iter()
            .filter(|d| run.langs.reads(li, d))
            .cloned()
            .collect();
        let (values, e) = typed_values(&lang.spec.directives, &parent[li].values, &own);
        errs.extend(e);
        let request = ConfigureRequest {
            rel: rel.to_owned(),
            config: values.clone(),
            directives: own.into_iter().map(|d| (d.key, d.value)).collect(),
            data: parent[li].data.clone(),
            build_file: view.clone(),
            should_fix: run.should_fix,
            host: HostRef::new(ConfigureHost {
                names: run.apparent.clone(),
                files: run.files.clone(),
                lang: li,
            }),
        };
        let data = match worker.configure(&lang.spec, &request) {
            Ok(o) => {
                events.extend(o.prints.into_iter().map(Event::Print));
                o.data
            }
            Err(e) => {
                events.extend(e.prints.iter().cloned().map(Event::Print));
                events.push(Event::critical(&lang.spec.name, e.to_string()));
                parent[li].data.clone()
            }
        };
        let cfg = LangConfig { values, data };
        out.push(if cfg == *parent[li] { parent[li].clone() } else { Arc::new(cfg) });
    }
    (out, events, errs)
}

/// Runs each enabled language's `generate` in directory `v`, in run order,
/// each seeing the rules the languages before it generated and marked
/// empty. Returns the generated rules and the rules marked empty; failures
/// and prints go to `events`.
fn generate_langs(
    run: &Run,
    v: &Visit<Config>,
    srcs: &[LangSources],
    worker: &mut Worker,
    events: &mut Vec<Event>,
) -> (Vec<Rule>, Vec<Rule>, Vec<(usize, String, Vec<orion_axl::values::Symbol>)>, Vec<orion_axl::ExistingEdit>) {
    let c = &v.config;
    let langs = run.langs;
    let view = v.file.as_ref().map(|f| build_file_view(f, &run.root));
    let existing = Arc::new(v.file.as_ref().map(|f| f.rules.clone()).unwrap_or_default());
    let files = Files {
        regular: v.regular_files.clone(),
        subdirs: v.subdirs.clone(),
        generated: v.gen_files.clone(),
    };
    let mut rules_gen: Vec<Rule> = Vec::new();
    let mut empty: Vec<Rule> = Vec::new();
    let mut provided = Vec::new();
    let mut edits = Vec::new();
    for (li, lang) in langs.langs.iter().enumerate() {
        if !c.lang_enabled(&lang.spec.name) {
            continue;
        }
        let LangSources { groups, extracted } = srcs[li].clone();
        let request = GenerateRequest {
            rel: v.rel.clone(),
            repo_name: c.repo_name.clone(),
            config: c.lang[li].values.clone(),
            data: c.lang[li].data.clone(),
            files: files.clone(),
            build_file: view.clone(),
            sources: groups,
            extracted,
            other_gen: rules_gen.iter().map(|r| rule_view(r, r.kind())).collect(),
            other_empty: empty.iter().map(|r| rule_view(r, r.kind())).collect(),
            host: HostRef::new(GenerateHost {
                names: run.apparent.clone(),
                files: run.files.clone(),
                lang: li,
                rules: existing.clone(),
                kinds: lang.kinds.clone(),
                alias_map: c.alias_map.clone(),
                kind_map: c.kind_map.clone(),
            }),
        };
        match worker.generate(&lang.spec, &request) {
            Err(e) => {
                events.extend(e.prints.iter().cloned().map(Event::Print));
                events.push(Event::critical(&lang.spec.name, e.to_string()));
            }
            Ok(o) => {
                events.extend(o.prints.into_iter().map(Event::Print));
                for t in o.targets {
                    let mut r = Rule::new(&t.kind, &t.name);
                    for (k, val) in t.attrs {
                        if val.has_import() {
                            r.private.pending.push((k, val));
                        } else if let Some(e) = expr_from_value(&val) {
                            r.set_attr(&k, e);
                        }
                    }
                    r.private.lang = Some(li);
                    r.private.kind = langs.kind_of(li, &t.kind);
                    r.private.insert_at = t.insert_at;
                    r.private.provides = t.provides;
                    r.private.data = t.private;
                    rules_gen.push(r);
                }
                for (kind, name) in o.empty {
                    let mut r = Rule::new(&kind, &name);
                    r.private.lang = Some(li);
                    r.private.kind = langs.kind_of(li, &kind);
                    empty.push(r);
                }
                provided.extend(o.files.into_iter().map(|(name, symbols)| (li, name, symbols)));
                edits.extend(o.edits);
            }
        }
    }
    (rules_gen, empty, provided, edits)
}

/// Generates directory `v`, or only indexes it when it is not updated.
/// `events` are messages that go before the directory's own.
fn generate_dir(run: &Run, v: &Visit<Config>, srcs: &[LangSources], events: Vec<Event>, worker: &mut Worker) -> DirOutput {
    let c = &v.config;
    let langs = run.langs;
    let files = Arc::new(v.regular_files.clone());
    let mut out = DirOutput {
        events,
        walk_errors: Vec::new(),
        visited: None,
        records: Vec::new(),
    };
    let mut state = KindState {
        alias_map: &c.alias_map,
        mapped: c.kind_map.values().cloned().collect(),
    };
    if !v.update {
        if c.index_libraries
            && let Some(f) = &v.file
        {
            for r in &f.rules {
                index_rule(run, c, &v.rel, &files, r, &state, worker, &mut out);
            }
        }
        return out;
    }

    let (mut rules_gen, mut empty, provided, edits) = generate_langs(run, v, srcs, worker, &mut out.events);
    if c.index_libraries {
        for (li, name, symbols) in provided {
            out.records.push(Record {
                label: Label::new(&c.repo_name, &v.rel, &name),
                kind: String::new(),
                imported_as: symbols
                    .into_iter()
                    .map(|s| ImportSpec {
                        lang: s.lang,
                        imp: s.imp,
                    })
                    .collect(),
                embeds: Vec::new(),
                lang: langs.langs[li].spec.name.clone(),
            });
        }
    }
    if v.file.is_none() && rules_gen.is_empty() {
        return out;
    }

    // map_kind applies to generated and existing rules alike.
    let mut file = v.file.clone();
    if let Some(f) = &mut file {
        for e in &edits {
            for r in f.rules.iter_mut().filter(|r| r.name() == e.name) {
                if let Some(k) = &e.kind {
                    r.set_kind(k);
                }
                for a in &e.remove {
                    r.del_attr(a);
                }
            }
        }
    }
    let mut mapped_kinds = Vec::new();
    let mut mapped_kind_info: BTreeMap<String, Arc<KindInfo>> = BTreeMap::new();
    {
        let mut record = |kind: &str, mapped_kinds: &mut Vec<MappedKind>| -> Result<Option<String>, String> {
            let Some(repl) = lookup_map_kind(&c.kind_map, kind)? else {
                return Ok(None);
            };
            mapped_kind_info.insert(
                repl.kind_name.clone(),
                langs.kinds.get(kind).cloned().unwrap_or_default(),
            );
            mapped_kinds.push(repl.clone());
            Ok(Some(repl.kind_name))
        };
        let existing = file.iter_mut().flat_map(|f| f.rules.iter_mut());
        for r in rules_gen.iter_mut().chain(existing) {
            match record(r.kind(), &mut mapped_kinds) {
                Err(e) => out.walk_errors.push(format!("looking up mapped kind: {e}")),
                Ok(Some(name)) => r.set_kind(&name),
                Ok(None) => {}
            }
            let first = r.args().first().and_then(|a| a.as_ident()).map(str::to_owned);
            if let Some(ident) = first
                && langs.kinds.contains_key(&ident)
            {
                match record(&ident, &mut mapped_kinds) {
                    Err(e) => out.walk_errors.push(format!("looking up mapped kind: {e}")),
                    Ok(Some(name)) => r.update_arg(0, starlark_cst::Expr::ident(name)),
                    Ok(None) => {}
                }
            }
        }
        for r in &mut empty {
            if let Some(repl) = c.kind_map.get(r.kind()).cloned() {
                mapped_kind_info.insert(
                    repl.kind_name.clone(),
                    langs.kinds.get(r.kind()).cloned().unwrap_or_default(),
                );
                mapped_kinds.push(repl.clone());
                r.set_kind(&repl.kind_name);
            }
        }
    }
    state.mapped.extend(mapped_kinds.iter().cloned());
    let (aliased, errs) = resolve_alias_map(&c.alias_map, &c.kind_map);
    out.walk_errors.extend(errs.into_iter().map(|e| format!("looking up mapped kind: {e}")));

    let mut rules_gen: Vec<GenRule> = rules_gen.into_iter().map(|rule| GenRule { rule, inserted: None }).collect();
    let file = match file {
        None => {
            let path = run.root.join(&v.rel).join(c.default_build_file_name());
            let mut f = File::empty(path, &v.rel);
            f.buildtools = run.buildtools;
            for g in &mut rules_gen {
                g.inserted = Some(f.insert_rule(g.rule.clone()));
            }
            f
        }
        Some(mut f) => {
            let mut log = Vec::new();
            let kind_info = kind_info_fn(langs, &mapped_kind_info);
            merge_file(
                &mut f,
                MergeArgs {
                    phase: Phase::PreResolve,
                    empty: &empty,
                    generated: &mut rules_gen,
                    kind_info: &kind_info,
                    aliased: &aliased,
                    opts: run.merge,
                },
                &mut log,
            );
            out.events.extend(log.into_iter().map(Event::Log));
            f
        }
    };
    if c.index_libraries {
        for r in &file.rules {
            index_rule(run, c, &v.rel, &files, r, &state, worker, &mut out);
        }
    }
    out.visited = Some(Visited {
        rel: v.rel.clone(),
        config: Arc::new(c.clone()),
        rules_gen,
        empty,
        file,
        mapped_kinds,
        mapped_kind_info,
        aliased,
        state_mapped: state.mapped,
        files,
    });
    out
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

/// Adds `r`, a rule of directory `rel`, to the index when its language says
/// how it is imported.
#[allow(clippy::too_many_arguments)]
fn index_rule(
    run: &Run,
    c: &Config,
    rel: &str,
    files: &Arc<Vec<String>>,
    r: &Rule,
    state: &KindState,
    worker: &mut Worker,
    out: &mut DirOutput,
) {
    let Some((li, inverse)) = state.resolver(run.langs, r) else { return };
    let lang = &run.langs.langs[li];
    if !c.lang_enabled(&lang.spec.name) {
        return;
    }
    let label = Label::new(&c.repo_name, rel, &r.name());
    let (imported_as, embeds) = if r.private.lang == Some(li) && !r.private.provides.is_empty() {
        let imps = r
            .private
            .provides
            .iter()
            .map(|s| ImportSpec {
                lang: s.lang.clone(),
                imp: s.imp.clone(),
            })
            .collect();
        (imps, Vec::new())
    } else {
        let request = RuleRequest {
            rel: rel.to_owned(),
            config: c.lang[li].values.clone(),
            data: c.lang[li].data.clone(),
            rule: rule_view(r, inverse.as_deref().unwrap_or(r.kind())),
            label: label.to_string(),
            files: files.clone(),
            host: HostRef::new(RuleHost {
                names: run.apparent.clone(),
                files: run.files.clone(),
                lang_index: li,
                resolve: c.resolve.clone(),
                index: None,
                from: label.clone(),
                lang: lang.spec.name.clone(),
            }),
        };
        match worker.imports(&lang.spec, &request) {
            Err(e) => {
                out.events.extend(e.prints.iter().cloned().map(Event::Print));
                out.events.push(Event::critical(&lang.spec.name, e.to_string()));
                return;
            }
            Ok(o) => {
                out.events.extend(o.prints.into_iter().map(Event::Print));
                let Some(ix) = o.indexed.filter(|ix| ix.importable) else { return };
                let mut embeds = Vec::new();
                for e in &ix.embeds {
                    match Label::parse(e) {
                        Ok(l) => embeds.push(l.abs(&label.repo, &label.pkg)),
                        Err(err) => out.events.push(Event::error(format!(
                            "language {}: {err}",
                            lang.spec.name
                        ))),
                    }
                }
                (ix.imports, embeds)
            }
        }
    };
    out.records.push(Record {
        label,
        kind: r.kind().to_owned(),
        imported_as,
        embeds,
        lang: lang.spec.name.clone(),
    });
}

/// Resolves directory `v`'s generated rules and merges their resolve
/// attributes into its file.
fn resolve_dir(run: &Run, index: &Arc<RuleIndex>, mut v: Visited, worker: &mut Worker) -> (Visited, Vec<Event>) {
    let mut events = Vec::new();
    let c = v.config.clone();
    let state = KindState {
        alias_map: &c.alias_map,
        mapped: v.state_mapped.clone(),
    };
    for g in &mut v.rules_gen {
        let target: &mut Rule = match g.inserted {
            Some(id) => v.file.rule_mut(id).expect("an inserted rule is in its file"),
            None => &mut g.rule,
        };
        let Some((li, inverse)) = state.resolver(run.langs, target) else { continue };
        let lang = &run.langs.langs[li];
        let from = Label::new(&c.repo_name, &v.rel, &target.name());
        let resolve = |value: &AttrValue| resolve_value(index, &c, &lang.spec.name, &from, value);
        if lang.spec.callback(orion_axl::Hook::Resolve).is_some() {
            let request = RuleRequest {
                rel: v.rel.clone(),
                config: c.lang[li].values.clone(),
                data: c.lang[li].data.clone(),
                rule: rule_view(target, inverse.as_deref().unwrap_or(target.kind())),
                label: from.to_string(),
                files: v.files.clone(),
                host: HostRef::new(RuleHost {
                    names: run.apparent.clone(),
                    files: run.files.clone(),
                    lang_index: li,
                    resolve: c.resolve.clone(),
                    index: Some(index.clone()),
                    from: from.clone(),
                    lang: lang.spec.name.clone(),
                }),
            };
            match worker.resolve(&lang.spec, &request) {
                Err(e) => {
                    events.extend(e.prints.iter().cloned().map(Event::Print));
                    events.push(Event::critical(&lang.spec.name, e.to_string()));
                }
                Ok(o) => {
                    events.extend(o.prints.into_iter().map(Event::Print));
                    for (k, val) in o.attrs {
                        set_resolved(target, &k, resolve(&val));
                    }
                }
            }
        } else {
            for (k, val) in std::mem::take(&mut target.private.pending) {
                set_resolved(target, &k, resolve(&val));
            }
        }
    }
    let mut log = Vec::new();
    let mapped_kind_info = std::mem::take(&mut v.mapped_kind_info);
    let kind_info = kind_info_fn(run.langs, &mapped_kind_info);
    let empty = std::mem::take(&mut v.empty);
    merge_file(
        &mut v.file,
        MergeArgs {
            phase: Phase::PostResolve,
            empty: &empty,
            generated: &mut v.rules_gen,
            kind_info: &kind_info,
            aliased: &v.aliased,
            opts: run.merge,
        },
        &mut log,
    );
    drop(kind_info);
    v.empty = empty;
    v.mapped_kind_info = mapped_kind_info;
    events.extend(log.into_iter().map(Event::Log));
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

/// `value` with each `orion.Import` replaced by the labels the default chain
/// resolves it to: inside a list, by every label; elsewhere, by the first,
/// or None.
fn resolve_value(index: &RuleIndex, c: &Config, lang: &str, from: &Label, value: &AttrValue) -> AttrValue {
    let labels = |i: &orion_axl::values::Import| {
        resolve_import(index, &c.resolve, &i.lang, &i.imp, lang, from, i.multiple)
    };
    match value {
        AttrValue::Import(i) => labels(i).into_iter().next().map_or(AttrValue::None, AttrValue::String),
        AttrValue::List(items) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    AttrValue::Import(i) => out.extend(labels(i).into_iter().map(AttrValue::String)),
                    other => out.push(resolve_value(index, c, lang, from, other)),
                }
            }
            AttrValue::List(out)
        }
        AttrValue::Dict(entries) => AttrValue::Dict(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), resolve_value(index, c, lang, from, v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Writes, prints or diffs `f` as `options.mode` says.
fn emit(
    options: &Options,
    root: &Path,
    f: &mut File,
    rep: &mut Reporter,
    patch: &mut String,
) -> Result<(), String> {
    let content = f.format();
    let old = f.content.clone().unwrap_or_default();
    match options.mode {
        Mode::Print => {
            rep.stdout.extend_from_slice(format!(">>> {}\n", f.path.display()).as_bytes());
            rep.stdout.extend_from_slice(&content);
        }
        Mode::Fix => {
            if old == content {
                return Ok(());
            }
            if let Some(parent) = f.path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
            std::fs::write(&f.path, &content).map_err(|e| format!("open {}: {e}", f.path.display()))?;
            f.content = Some(content);
            if options.print0 {
                rep.stdout.extend_from_slice(f.path.to_string_lossy().as_bytes());
                rep.stdout.push(0);
            }
        }
        Mode::Diff => {
            if old == content {
                return Ok(());
            }
            let rel = f
                .path
                .strip_prefix(root)
                .unwrap_or(&f.path)
                .to_string_lossy()
                .replace('\\', "/");
            let from = if f.path.exists() { rel.as_str() } else { "/dev/null" };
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
                patch.push_str(&text);
            } else {
                rep.stdout.extend_from_slice(text.as_bytes());
            }
            if !diff::unified_diff(&a, &b, from, &rel, "", 3).is_empty() {
                rep.report(Event::Fail);
            }
        }
    }
    Ok(())
}
