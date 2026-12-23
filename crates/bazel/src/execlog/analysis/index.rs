//! One compact execution log, indexed so its spawns can be compared and
//! summarized without ever expanding every input set.
//!
//! A compact log is a stream of entries that refer to each other by id: a
//! spawn names an input set, a set names files and nested sets, and only a
//! file carries the digest that feeds Bazel's action key. [`Log::read`] keeps
//! each id-carrying entry in a small table and gives it a content hash as it
//! arrives. Bazel writes an entry before anything refers to it, so every hash
//! an entry depends on is already known, and a set's hash covers its whole
//! contents without the set being flattened. Two spawns whose input sets hash
//! the same have the same inputs; only spawns whose hashes differ are ever
//! flattened, by [`Log::inputs`].
//!
//! Sets are not canonical (two structures can hold the same files), so equal
//! hashes prove equal contents but unequal hashes only suggest a difference:
//! flattening is what decides it.
//!
//! Strings that repeat across spawns (paths, flags) are interned, which is
//! most of what keeps a log of tens of thousands of spawns small in memory.

use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::path::Path;
use std::sync::Arc;

use axl_proto::tools::protos::{self as protos, ExecLogEntry, exec_log_entry};

use super::super::compact::CompactLog;

/// An interned string.
pub type Str = Arc<str>;

/// A fast, non-cryptographic hasher for the index's tables, whose keys are
/// ids and paths rather than anything an attacker picks: the multiply-rotate
/// scheme rustc uses for its own tables.
#[derive(Default, Clone, Copy)]
pub struct FxHasher(u64);

impl FxHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = self
            .0
            .wrapping_add(word)
            .wrapping_mul(0xf135_7aea_2e62_a9c5);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.add(u64::from_le_bytes(*chunk));
        }
        if !rest.is_empty() {
            let mut word = [0u8; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(word));
        }
    }
    #[inline]
    fn write_u8(&mut self, v: u8) {
        self.add(u64::from(v));
    }
    #[inline]
    fn write_u32(&mut self, v: u32) {
        self.add(u64::from(v));
    }
    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.add(v);
    }
    #[inline]
    fn write_usize(&mut self, v: usize) {
        self.add(v as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

type Fx = std::hash::BuildHasherDefault<FxHasher>;
/// The index's maps and sets.
pub type Map<K, V> = HashMap<K, V, Fx>;
pub type Set<K> = HashSet<K, Fx>;

/// A 128-bit content hash. Not cryptographic: it only has to tell apart the
/// contents Bazel wrote into one pair of logs, where a chance collision is
/// negligible and nobody chooses the inputs to force one.
pub type ContentHash = u128;

/// Builds a [`ContentHash`] from the parts fed to it: two 64-bit lanes, each
/// folding in a word at a time with a 128-bit multiply (the mixing step of
/// wyhash), seeded and keyed apart so they make independent halves.
pub(crate) struct ContentHasher {
    a: u64,
    b: u64,
}

const SEEDS: [u64; 4] = [
    0xa076_1d64_78bd_642f,
    0xe703_7ed1_a0b4_28db,
    0x8ebc_6af0_9c88_c6e3,
    0x5899_65cc_7537_4cc3,
];

#[inline]
fn mum(x: u64, y: u64) -> u64 {
    let r = u128::from(x).wrapping_mul(u128::from(y));
    (r as u64) ^ ((r >> 64) as u64)
}

impl ContentHasher {
    pub(crate) fn new(tag: u8) -> Self {
        let mut h = Self {
            a: SEEDS[0],
            b: SEEDS[2],
        };
        h.u64(u64::from(tag));
        h
    }
    pub(crate) fn byte(&mut self, b: u8) {
        self.u64(u64::from(b));
    }
    /// Raw bytes, length-prefixed so neighbouring ones cannot run together.
    pub(crate) fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        let (chunks, rest) = b.as_chunks::<8>();
        for chunk in chunks {
            self.u64(u64::from_le_bytes(*chunk));
        }
        if !rest.is_empty() {
            let mut word = [0u8; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.u64(u64::from_le_bytes(word));
        }
    }
    #[inline]
    pub(crate) fn u64(&mut self, w: u64) {
        self.a = mum(self.a ^ w ^ SEEDS[1], SEEDS[3]);
        self.b = mum(self.b ^ w.rotate_left(32) ^ SEEDS[3], SEEDS[1]);
    }
    pub(crate) fn hash(&mut self, v: ContentHash) {
        self.u64(v as u64);
        self.u64((v >> 64) as u64);
    }
    pub(crate) fn finish(&self) -> ContentHash {
        let a = mum(self.a ^ SEEDS[2], self.b ^ SEEDS[0]);
        let b = mum(self.b ^ SEEDS[1], self.a ^ SEEDS[3]);
        (u128::from(a) << 64) | u128::from(b)
    }
}

/// A file's digest as the log records it: Bazel omits it for an empty file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Digest {
    pub hash: Str,
    pub size: i64,
}

/// What a path holds, as far as an action's key is concerned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    /// A file, or a member of a directory; `None` for an empty one.
    File(Option<Digest>),
    /// An unresolved symlink, by the path it points to.
    Symlink(Str),
    /// A whole directory, by the hash of its members: how a spawn's
    /// directory output is compared.
    Directory(ContentHash),
    /// A runfiles tree, by the hash of everything in it. Its members are
    /// compared on their own, once per tree (see [`Log::runfiles`]).
    Runfiles(ContentHash),
    /// A directory with nothing in it.
    EmptyDirectory,
    /// An output Bazel declared that the spawn did not produce.
    Missing,
}

impl Content {
    /// The digest a file or directory member has, if it has one.
    pub fn digest(&self) -> Option<&Digest> {
        match self {
            Content::File(d) => d.as_ref(),
            _ => None,
        }
    }
}

/// One path an action reads or writes, with what it holds.
#[derive(Clone, Debug)]
pub struct Leaf {
    pub content: Content,
    /// For a runfiles member, the exec path of the artifact behind it, which
    /// names the spawn that produced it. The leaf's own path otherwise.
    pub source: Option<Str>,
}

/// An entry another entry can refer to by id.
enum Node {
    File {
        path: Str,
        digest: Option<Digest>,
    },
    Directory {
        path: Str,
        /// Members, by path relative to the directory.
        files: Box<[(Str, Option<Digest>)]>,
    },
    Symlink {
        path: Str,
        target: Str,
    },
    Set {
        direct: Box<[u32]>,
        transitive: Box<[u32]>,
    },
    Runfiles(Box<RunfilesTree>),
    SymlinkEntries {
        direct: Box<[(Str, u32)]>,
        transitive: Box<[u32]>,
    },
}

struct RunfilesTree {
    path: Str,
    input_set: u32,
    symlinks: u32,
    root_symlinks: u32,
    empty_files: Box<[Str]>,
    repo_mapping: Option<Option<Digest>>,
    legacy_external_runfiles: bool,
}

/// The log-wide settings an action's paths depend on.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Invocation {
    pub hash_function: String,
    pub workspace_runfiles_directory: String,
    pub sibling_repository_layout: bool,
}

/// What a spawn is, beyond its mnemonic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpawnKind {
    Action,
    /// The spawn that runs a test.
    Test,
    /// The spawn that turns a test's log into its `test.xml`.
    TestXml,
}

/// One spawn of the log.
#[derive(Debug)]
pub struct Spawn {
    /// What identifies the spawn across two builds: its primary output path.
    /// A test's is its `test.log`, which Bazel does not list among the
    /// outputs. A spawn with no output falls back to `label!mnemonic#n`.
    pub key: Str,
    pub kind: SpawnKind,
    pub mnemonic: Str,
    pub label: Str,
    pub args: Box<[Str]>,
    pub env: Box<[(Str, Str)]>,
    pub platform: Box<[(Str, Str)]>,
    pub input_set: u32,
    pub tool_set: u32,
    pub outputs: Box<[(Str, Content)]>,
    pub exit_code: i32,
    pub status: Str,
    pub runner: Str,
    pub cache_hit: bool,
    pub remotable: bool,
    pub cacheable: bool,
    pub remote_cacheable: bool,
    pub timeout_millis: i64,
    /// The action digest, where Bazel computed one.
    pub digest: Option<Digest>,
    pub total_millis: i64,
    pub input_files: i64,
    pub input_bytes: i64,
    /// How many times the log records this spawn: more than one for a retried
    /// or flaky test. The fields are the last attempt's.
    pub attempts: u32,
    /// The hash of everything compared about the spawn, so two spawns that
    /// match on it need no closer look.
    pub fingerprint: ContentHash,
    /// Whether it runs in an exec configuration: it builds a tool.
    pub as_tool: bool,
}

/// A compact execution log, indexed.
pub struct Log {
    pub invocation: Option<Invocation>,
    nodes: Map<u32, Node>,
    hashes: Map<u32, ContentHash>,
    pub spawns: Vec<Spawn>,
    /// Spawn index by key.
    pub by_key: Map<Str, usize>,
    /// The spawn that wrote each output path.
    pub producers: Map<Str, usize>,
    /// Symlink actions, which run no spawn: each output path to its target.
    pub symlinks: Map<Str, Str>,
    /// The target of each symlink action, by its output path.
    pub symlink_labels: Map<Str, Str>,
    /// How many spawns with no output each `label!mnemonic` has had.
    unnamed: Map<String, usize>,
    /// Runfiles tree id by tree path.
    runfiles_trees: Map<Str, u32>,
    /// Why reading stopped early, if it did.
    pub error: Option<String>,
    pub entries: u64,
    /// The interned strings, while the log is read, each with its content
    /// hash, computed once however often the string recurs.
    strings: Map<Str, ContentHash>,
    /// The same hashes by string address, for strings already interned.
    string_hashes: Map<usize, ContentHash>,
}

/// Whether `path` is under an exec configuration's output directory
/// (`bazel-out/<cpu>-opt-exec-<hash>/`), where Bazel builds tools.
pub fn in_exec_config(path: &str) -> bool {
    path.strip_prefix("bazel-out/")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|config| config.contains("-exec"))
}

impl Log {
    /// Read and index the compact log at `path`. Fails when it cannot be
    /// opened, is empty or is not zstd; a log cut short, or damaged past its
    /// start, is indexed as far as it goes, with [`Log::error`] set.
    ///
    /// Decoding runs on a thread of its own, handing entries over in batches,
    /// so decompressing and decoding one entry overlaps indexing the last.
    pub fn read(path: &Path) -> std::io::Result<Log> {
        const BATCH: usize = 1024;
        let mut compact = CompactLog::open(path)?;
        let (batches, received) = std::sync::mpsc::sync_channel::<Vec<ExecLogEntry>>(16);
        std::thread::scope(|s| {
            let decoding = s.spawn(move || {
                let mut batch = Vec::with_capacity(BATCH);
                for entry in compact.by_ref() {
                    batch.push(entry);
                    if batch.len() == BATCH {
                        let full = std::mem::replace(&mut batch, Vec::with_capacity(BATCH));
                        if batches.send(full).is_err() {
                            break;
                        }
                    }
                }
                if !batch.is_empty() {
                    let _ = batches.send(batch);
                }
                (compact.error().map(str::to_string), compact.entries())
            });
            let mut log = Log::empty();
            for batch in received {
                for entry in batch {
                    log.add(entry);
                }
            }
            let (error, entries) = decoding.join().expect("decoding the log panicked");
            log.error = error;
            log.entries = entries;
            log.finish();
            Ok(log)
        })
    }

    /// Index `entries`, as [`Log::read`] does a file's.
    pub fn from_entries(entries: impl IntoIterator<Item = ExecLogEntry>) -> Log {
        let mut log = Log::empty();
        for entry in entries {
            log.entries += 1;
            log.add(entry);
        }
        log.finish();
        log
    }

    fn empty() -> Log {
        Log {
            invocation: None,
            nodes: Map::default(),
            hashes: Map::default(),
            spawns: Vec::new(),
            by_key: Map::default(),
            producers: Map::default(),
            symlinks: Map::default(),
            symlink_labels: Map::default(),
            unnamed: Map::default(),
            runfiles_trees: Map::default(),
            error: None,
            entries: 0,
            strings: Map::default(),
            string_hashes: Map::default(),
        }
    }

    fn intern(&mut self, s: String) -> Str {
        if let Some((found, _)) = self.strings.get_key_value(s.as_str()) {
            return found.clone();
        }
        let mut h = ContentHasher::new(b'"');
        h.bytes(s.as_bytes());
        let hash = h.finish();
        let s: Str = Arc::from(s);
        self.string_hashes.insert(address(&s), hash);
        self.strings.insert(s.clone(), hash);
        s
    }

    /// The content hash of a string this log interned.
    fn str_hash(&self, s: &Str) -> ContentHash {
        self.string_hashes
            .get(&address(s))
            .copied()
            .unwrap_or_else(|| {
                let mut h = ContentHasher::new(b'"');
                h.bytes(s.as_bytes());
                h.finish()
            })
    }

    fn digest(&mut self, d: Option<protos::Digest>) -> Option<Digest> {
        let d = d?;
        Some(Digest {
            hash: self.intern(d.hash),
            size: d.size_bytes,
        })
    }

    /// The content hash of entry `id`: 0 for id 0, which means "none", and
    /// a hash of the id itself for one no entry defined (a damaged log), so
    /// it never matches real contents.
    fn hash_of(&self, id: u32) -> ContentHash {
        if id == 0 {
            return 0;
        }
        self.hashes.get(&id).copied().unwrap_or_else(|| {
            let mut h = ContentHasher::new(b'?');
            h.u64(u64::from(id));
            h.finish()
        })
    }

    fn add(&mut self, entry: ExecLogEntry) {
        let id = entry.id;
        let Some(payload) = entry.r#type else {
            return;
        };
        let (node, hash) = match payload {
            exec_log_entry::Type::Invocation(inv) => {
                self.invocation = Some(Invocation {
                    hash_function: inv.hash_function_name,
                    workspace_runfiles_directory: inv.workspace_runfiles_directory,
                    sibling_repository_layout: inv.sibling_repository_layout,
                });
                return;
            }
            exec_log_entry::Type::File(f) => {
                let path = self.intern(f.path);
                let digest = self.digest(f.digest);
                let mut h = ContentHasher::new(b'f');
                h.hash(self.str_hash(&path));
                self.hash_digest(&mut h, digest.as_ref());
                (Node::File { path, digest }, h.finish())
            }
            exec_log_entry::Type::Directory(d) => {
                let path = self.intern(d.path);
                let mut h = ContentHasher::new(b'd');
                h.hash(self.str_hash(&path));
                let mut files = Vec::with_capacity(d.files.len());
                for f in d.files {
                    let rel = self.intern(f.path);
                    let digest = self.digest(f.digest);
                    h.hash(self.str_hash(&rel));
                    self.hash_digest(&mut h, digest.as_ref());
                    files.push((rel, digest));
                }
                (
                    Node::Directory {
                        path,
                        files: files.into(),
                    },
                    h.finish(),
                )
            }
            exec_log_entry::Type::UnresolvedSymlink(s) => {
                let path = self.intern(s.path);
                let target = self.intern(s.target_path);
                let mut h = ContentHasher::new(b's');
                h.hash(self.str_hash(&path));
                h.hash(self.str_hash(&target));
                (Node::Symlink { path, target }, h.finish())
            }
            exec_log_entry::Type::InputSet(set) => {
                let mut h = ContentHasher::new(b'S');
                for t in &set.transitive_set_ids {
                    h.hash(self.hash_of(*t));
                }
                h.byte(0);
                for d in &set.input_ids {
                    h.hash(self.hash_of(*d));
                }
                (
                    Node::Set {
                        direct: set.input_ids.into(),
                        transitive: set.transitive_set_ids.into(),
                    },
                    h.finish(),
                )
            }
            exec_log_entry::Type::SymlinkEntrySet(set) => {
                let mut direct: Vec<(Str, u32)> = Vec::with_capacity(set.direct_entries.len());
                for (rel, target) in set.direct_entries {
                    direct.push((self.intern(rel), target));
                }
                // A map: its order on the wire is not meaningful.
                direct.sort();
                let mut h = ContentHasher::new(b'e');
                for t in &set.transitive_set_ids {
                    h.hash(self.hash_of(*t));
                }
                h.byte(0);
                for (rel, target) in &direct {
                    h.hash(self.str_hash(rel));
                    h.hash(self.hash_of(*target));
                }
                (
                    Node::SymlinkEntries {
                        direct: direct.into(),
                        transitive: set.transitive_set_ids.into(),
                    },
                    h.finish(),
                )
            }
            exec_log_entry::Type::RunfilesTree(tree) => {
                let path = self.intern(tree.path);
                let empty_files: Vec<Str> = tree
                    .empty_files
                    .into_iter()
                    .map(|f| self.intern(f))
                    .collect();
                let repo_mapping = tree.repo_mapping_manifest.map(|f| self.digest(f.digest));
                let mut h = ContentHasher::new(b'r');
                h.hash(self.str_hash(&path));
                h.hash(self.hash_of(tree.input_set_id));
                h.hash(self.hash_of(tree.symlinks_id));
                h.hash(self.hash_of(tree.root_symlinks_id));
                for f in &empty_files {
                    h.hash(self.str_hash(f));
                }
                match &repo_mapping {
                    None => h.byte(0),
                    Some(d) => {
                        h.byte(1);
                        self.hash_digest(&mut h, d.as_ref());
                    }
                }
                h.byte(u8::from(tree.legacy_external_runfiles));
                if id != 0 {
                    self.runfiles_trees.insert(path.clone(), id);
                }
                (
                    Node::Runfiles(Box::new(RunfilesTree {
                        path,
                        input_set: tree.input_set_id,
                        symlinks: tree.symlinks_id,
                        root_symlinks: tree.root_symlinks_id,
                        empty_files: empty_files.into(),
                        repo_mapping,
                        legacy_external_runfiles: tree.legacy_external_runfiles,
                    })),
                    h.finish(),
                )
            }
            exec_log_entry::Type::SymlinkAction(action) => {
                let output = self.intern(action.output_path);
                let input = self.intern(action.input_path);
                if !action.target_label.is_empty() {
                    let label = self.intern(action.target_label);
                    self.symlink_labels.insert(output.clone(), label);
                }
                self.symlinks.insert(output, input);
                return;
            }
            exec_log_entry::Type::Spawn(spawn) => {
                self.add_spawn(spawn);
                return;
            }
        };
        if id != 0 {
            self.nodes.insert(id, node);
            self.hashes.insert(id, hash);
        }
    }

    fn add_spawn(&mut self, spawn: exec_log_entry::Spawn) {
        let args: Box<[Str]> = spawn.args.into_iter().map(|a| self.intern(a)).collect();
        let mut env: Vec<(Str, Str)> = spawn
            .env_vars
            .into_iter()
            .map(|v| (self.intern(v.name), self.intern(v.value)))
            .collect();
        env.sort();
        let mut platform: Vec<(Str, Str)> = spawn
            .platform
            .map(|p| p.properties)
            .unwrap_or_default()
            .into_iter()
            .map(|p| (self.intern(p.name), self.intern(p.value)))
            .collect();
        platform.sort();
        let mut outputs = Vec::with_capacity(spawn.outputs.len());
        for output in spawn.outputs {
            match output.r#type {
                Some(exec_log_entry::output::Type::OutputId(id)) => {
                    if let Some((path, content)) = self.output_of(id) {
                        outputs.push((path, content));
                    }
                }
                Some(exec_log_entry::output::Type::InvalidOutputPath(path)) => {
                    outputs.push((self.intern(path), Content::Missing));
                }
                None => {}
            }
        }
        let mnemonic = self.intern(spawn.mnemonic);
        let label = self.intern(spawn.target_label);
        let kind = spawn_kind(&mnemonic, &args, &outputs);
        let key = match kind {
            SpawnKind::Test => outputs
                .iter()
                .find_map(|(p, _)| p.strip_suffix("/test.xml"))
                .map(|dir| format!("{dir}/test.log")),
            _ => outputs.first().map(|(p, _)| p.to_string()),
        };
        let key = match key {
            Some(k) => self.intern(k),
            None => {
                // Numbered in the order Bazel finished them, which can
                // differ between two builds: such spawns pair by that order.
                let base = format!("{label}!{mnemonic}");
                let n = self.unnamed.entry(base.clone()).or_insert(0);
                *n += 1;
                let key = format!("{base}#{n}");
                self.intern(key)
            }
        };
        let digest = self.digest(spawn.digest);
        let metrics = spawn.metrics.unwrap_or_default();
        let total_millis = metrics.total_time.map(millis).unwrap_or(0);
        let mut s = Spawn {
            as_tool: in_exec_config(&key),
            key: key.clone(),
            kind,
            mnemonic,
            label,
            args,
            env: env.into(),
            platform: platform.into(),
            input_set: spawn.input_set_id,
            tool_set: spawn.tool_set_id,
            outputs: outputs.into(),
            exit_code: spawn.exit_code,
            status: self.intern(spawn.status),
            runner: self.intern(spawn.runner),
            cache_hit: spawn.cache_hit,
            remotable: spawn.remotable,
            cacheable: spawn.cacheable,
            remote_cacheable: spawn.remote_cacheable,
            timeout_millis: spawn.timeout_millis,
            digest,
            total_millis,
            input_files: metrics.input_files,
            input_bytes: metrics.input_bytes,
            attempts: 1,
            fingerprint: 0,
        };
        s.fingerprint = self.fingerprint(&s);
        let index = match self.by_key.get(&key) {
            Some(&earlier) => {
                s.attempts = self.spawns[earlier].attempts + 1;
                self.spawns[earlier] = s;
                earlier
            }
            None => {
                self.spawns.push(s);
                self.by_key.insert(key, self.spawns.len() - 1);
                self.spawns.len() - 1
            }
        };
        for (path, _) in self.spawns[index].outputs.iter() {
            self.producers.insert(path.clone(), index);
        }
        let key = self.spawns[index].key.clone();
        self.producers.insert(key, index);
    }

    fn output_of(&self, id: u32) -> Option<(Str, Content)> {
        Some(match self.nodes.get(&id)? {
            Node::File { path, digest } => (path.clone(), Content::File(digest.clone())),
            Node::Directory { path, .. } => (path.clone(), Content::Directory(self.hash_of(id))),
            Node::Symlink { path, target } => (path.clone(), Content::Symlink(target.clone())),
            Node::Runfiles(tree) => (tree.path.clone(), Content::Runfiles(self.hash_of(id))),
            Node::Set { .. } | Node::SymlinkEntries { .. } => return None,
        })
    }

    /// The hash of everything about `s` that two builds are compared on.
    fn fingerprint(&self, s: &Spawn) -> ContentHash {
        let mut h = ContentHasher::new(b'p');
        h.hash(self.str_hash(&s.mnemonic));
        h.hash(self.str_hash(&s.label));
        h.u64(s.args.len() as u64);
        for a in s.args.iter() {
            h.hash(self.str_hash(a));
        }
        h.u64(s.env.len() as u64);
        for (k, v) in s.env.iter() {
            h.hash(self.str_hash(k));
            h.hash(self.str_hash(v));
        }
        h.u64(s.platform.len() as u64);
        for (k, v) in s.platform.iter() {
            h.hash(self.str_hash(k));
            h.hash(self.str_hash(v));
        }
        h.hash(self.hash_of(s.input_set));
        h.hash(self.hash_of(s.tool_set));
        h.u64(s.outputs.len() as u64);
        for (path, content) in s.outputs.iter() {
            h.hash(self.str_hash(path));
            self.hash_content(&mut h, content);
        }
        h.u64(s.exit_code as u64);
        h.byte(
            u8::from(s.remotable) | u8::from(s.cacheable) << 1 | u8::from(s.remote_cacheable) << 2,
        );
        h.u64(s.timeout_millis as u64);
        self.hash_digest(&mut h, s.digest.as_ref());
        h.finish()
    }

    fn finish(&mut self) {
        self.strings = Map::default();
        self.string_hashes = Map::default();
    }

    /// The content hash of the set (or other entry) `id`; 0 for id 0, "none".
    pub fn set_hash(&self, id: u32) -> ContentHash {
        self.hash_of(id)
    }

    /// Every path in the input set `id`, with what it holds. A directory
    /// contributes one leaf per member; a runfiles tree one leaf for the
    /// whole tree. Where a path occurs twice the later occurrence wins, as
    /// Bazel stages it.
    pub fn inputs(&self, id: u32) -> HashMap<Str, Leaf> {
        let mut out = HashMap::new();
        if id == 0 {
            return out;
        }
        // Postorder, as Bazel stages a set: transitive sets, then direct
        // entries. The walk visits each set once.
        let mut seen = HashSet::new();
        let mut order = Vec::new();
        self.postorder(id, &mut seen, &mut order);
        for entry in order {
            self.leaves_of(entry, &mut out);
        }
        out
    }

    fn postorder(&self, root: u32, seen: &mut HashSet<u32>, order: &mut Vec<u32>) {
        // (set id, next child to visit); children are its transitive sets,
        // then its direct entries.
        let mut stack: Vec<(u32, usize)> = vec![(root, 0)];
        seen.insert(root);
        while let Some((set, next)) = stack.pop() {
            let Some(Node::Set { direct, transitive }) = self.nodes.get(&set) else {
                order.push(set);
                continue;
            };
            if next < transitive.len() {
                stack.push((set, next + 1));
                let child = transitive[next];
                if seen.insert(child) {
                    stack.push((child, 0));
                }
                continue;
            }
            for d in direct.iter() {
                order.push(*d);
            }
        }
    }

    fn leaves_of(&self, id: u32, out: &mut HashMap<Str, Leaf>) {
        match self.nodes.get(&id) {
            Some(Node::File { path, digest }) => {
                out.insert(path.clone(), leaf(Content::File(digest.clone())));
            }
            Some(Node::Directory { path, files }) => {
                if files.is_empty() {
                    out.insert(path.clone(), leaf(Content::EmptyDirectory));
                }
                for (rel, digest) in files.iter() {
                    out.insert(
                        Arc::from(format!("{path}/{rel}")),
                        Leaf {
                            content: Content::File(digest.clone()),
                            source: Some(path.clone()),
                        },
                    );
                }
            }
            Some(Node::Symlink { path, target }) => {
                out.insert(path.clone(), leaf(Content::Symlink(target.clone())));
            }
            Some(Node::Runfiles(tree)) => {
                out.insert(tree.path.clone(), leaf(Content::Runfiles(self.hash_of(id))));
            }
            Some(Node::Set { .. }) | Some(Node::SymlinkEntries { .. }) | None => {}
        }
    }

    /// The runfiles tree at `path`, if the log has one.
    pub fn runfiles_tree(&self, path: &str) -> Option<u32> {
        self.runfiles_trees.get(path).copied()
    }

    /// Every path in the runfiles tree `id`, relative to the tree's root,
    /// with what it holds and the exec path behind it. Built as Bazel builds
    /// the tree: custom symlinks, then artifacts at their canonical
    /// locations, then empty files, root symlinks and the repo mapping, a
    /// later one replacing an earlier one at the same path.
    pub fn runfiles(&self, id: u32) -> HashMap<Str, Leaf> {
        let mut out = HashMap::new();
        let Some(Node::Runfiles(tree)) = self.nodes.get(&id) else {
            return out;
        };
        let inv = self.invocation.clone().unwrap_or_default();
        let main = if inv.workspace_runfiles_directory.is_empty() {
            "_main"
        } else {
            inv.workspace_runfiles_directory.as_str()
        };
        self.symlink_entries(tree.symlinks, Some(main), &mut out);
        for (exec, l) in self.inputs(tree.input_set) {
            let rel = runfiles_path(&exec, main, inv.sibling_repository_layout);
            if tree.legacy_external_runfiles
                && let Some(ext) = exec.strip_prefix("external/")
            {
                out.insert(
                    Arc::from(format!("{main}/external/{ext}")),
                    Leaf {
                        content: l.content.clone(),
                        source: Some(l.source.clone().unwrap_or_else(|| exec.clone())),
                    },
                );
            }
            out.insert(
                Arc::from(rel),
                Leaf {
                    content: l.content,
                    source: Some(l.source.unwrap_or(exec)),
                },
            );
        }
        for f in tree.empty_files.iter() {
            out.insert(Arc::from(under_tree(main, f)), leaf(Content::File(None)));
        }
        self.symlink_entries(tree.root_symlinks, None, &mut out);
        if let Some(d) = &tree.repo_mapping {
            out.insert(Arc::from("_repo_mapping"), leaf(Content::File(d.clone())));
        }
        out
    }

    /// The entries of symlink set `id` into `out`: under the workspace's
    /// directory `main` (or another repository's for a `../repo/` entry),
    /// or, with `main` None, at the tree's root.
    fn symlink_entries(&self, id: u32, main: Option<&str>, out: &mut HashMap<Str, Leaf>) {
        if id == 0 {
            return;
        }
        let mut seen = HashSet::new();
        let mut stack = vec![(id, false)];
        while let Some((set, expanded)) = stack.pop() {
            let Some(Node::SymlinkEntries { direct, transitive }) = self.nodes.get(&set) else {
                continue;
            };
            if !expanded {
                if !seen.insert(set) {
                    continue;
                }
                stack.push((set, true));
                for t in transitive.iter().rev() {
                    stack.push((*t, false));
                }
                continue;
            }
            for (rel, target) in direct.iter() {
                let mut found = HashMap::new();
                self.leaves_of(*target, &mut found);
                let target_path = self.node_path(*target);
                for (path, l) in found {
                    let suffix = target_path
                        .as_deref()
                        .and_then(|t| path.strip_prefix(t))
                        .unwrap_or("");
                    let at = match main {
                        Some(main) => under_tree(main, rel),
                        None => rel.to_string(),
                    };
                    out.insert(
                        Arc::from(format!("{at}{suffix}")),
                        Leaf {
                            content: l.content,
                            source: Some(l.source.unwrap_or(path)),
                        },
                    );
                }
            }
        }
    }

    /// Every path the log names: the files, directories and symlinks its
    /// spawns read or wrote.
    pub fn paths(&self) -> HashSet<Str> {
        self.nodes
            .keys()
            .filter_map(|&id| self.node_path(id))
            .collect()
    }

    fn node_path(&self, id: u32) -> Option<Str> {
        match self.nodes.get(&id)? {
            Node::File { path, .. } | Node::Directory { path, .. } | Node::Symlink { path, .. } => {
                Some(path.clone())
            }
            Node::Runfiles(tree) => Some(tree.path.clone()),
            _ => None,
        }
    }

    /// The paths of the tool set `id`, for marking which inputs are tools.
    pub fn tool_paths(&self, id: u32) -> HashSet<Str> {
        self.inputs(id).into_keys().collect()
    }

    /// Every exec path any spawn in `spawns` reads, the artifacts inside
    /// the runfiles trees they read included, expanding each set once
    /// however many of the spawns share it.
    pub fn read_by(&self, spawns: impl IntoIterator<Item = usize>) -> HashSet<Str> {
        let mut seen = HashSet::new();
        let mut paths = HashSet::new();
        let mut roots: Vec<u32> = spawns
            .into_iter()
            .map(|s| self.spawns[s].input_set)
            .collect();
        while let Some(root) = roots.pop() {
            if root == 0 || seen.contains(&root) {
                continue;
            }
            let mut order = Vec::new();
            self.postorder(root, &mut seen, &mut order);
            for id in order {
                if let Some(Node::Runfiles(tree)) = self.nodes.get(&id) {
                    roots.push(tree.input_set);
                }
                if let Some(p) = self.node_path(id) {
                    paths.insert(p);
                }
            }
        }
        paths
    }
}

fn leaf(content: Content) -> Leaf {
    Leaf {
        content,
        source: None,
    }
}

fn millis(d: prost_types::Duration) -> i64 {
    d.seconds * 1000 + i64::from(d.nanos) / 1_000_000
}

/// A string's address: its identity, for a string the log interned.
fn address(s: &Str) -> usize {
    Arc::as_ptr(s) as *const u8 as usize
}

impl Log {
    fn hash_digest(&self, h: &mut ContentHasher, d: Option<&Digest>) {
        match d {
            None => h.byte(0),
            Some(d) => {
                h.byte(1);
                h.hash(self.str_hash(&d.hash));
                h.u64(d.size as u64);
            }
        }
    }

    fn hash_content(&self, h: &mut ContentHasher, c: &Content) {
        match c {
            Content::File(d) => {
                h.byte(1);
                self.hash_digest(h, d.as_ref());
            }
            Content::Symlink(t) => {
                h.byte(2);
                h.hash(self.str_hash(t));
            }
            Content::Runfiles(x) => {
                h.byte(3);
                h.hash(*x);
            }
            Content::EmptyDirectory => h.byte(4),
            Content::Missing => h.byte(5),
            Content::Directory(x) => {
                h.byte(6);
                h.hash(*x);
            }
        }
    }
}

/// What a spawn with `mnemonic`, `args` and `outputs` is. Bazel's test
/// action runs `test-setup.sh` and lists its `test.xml` among several
/// outputs; the spawn that writes the XML runs `generate-xml.sh` and lists
/// only the XML.
fn spawn_kind(mnemonic: &str, args: &[Str], outputs: &[(Str, Content)]) -> SpawnKind {
    if mnemonic != "TestRunner" {
        return SpawnKind::Action;
    }
    let tool = args
        .first()
        .and_then(|a| a.rsplit('/').next())
        .unwrap_or("");
    let lists_xml = outputs.iter().any(|(p, _)| p.ends_with("/test.xml"));
    match tool {
        "generate-xml.sh" => SpawnKind::TestXml,
        "test-setup.sh" if lists_xml => SpawnKind::Test,
        _ => SpawnKind::Action,
    }
}

/// Where the artifact at exec path `exec` sits in a runfiles tree:
/// `<repo>/<path>` for an external repository's, `<main>/<path>` for the
/// main repository's, with the output tree's `bazel-out/<config>/bin/`
/// prefix dropped.
pub fn runfiles_path(exec: &str, main: &str, sibling_repository_layout: bool) -> String {
    // `bazel-out/<config>/<root>/` goes, whatever the root (`bin`,
    // `genfiles`, `testlogs`).
    let rest = match exec.strip_prefix("bazel-out/") {
        Some(out) => match out.splitn(3, '/').collect::<Vec<_>>()[..] {
            [_, _, after_root] => after_root,
            _ => out,
        },
        None => exec,
    };
    if let Some(external) = rest.strip_prefix("external/") {
        return external.to_string();
    }
    if sibling_repository_layout && let Some(sibling) = rest.strip_prefix("../") {
        return sibling.to_string();
    }
    format!("{main}/{rest}")
}

/// Where a runfiles entry named `rel` relative to the workspace's
/// directory `main` goes in the tree: `../repo/x` names another
/// repository's `repo/x`.
fn under_tree(main: &str, rel: &str) -> String {
    match rel.strip_prefix("../") {
        Some(other) => other.to_string(),
        None => format!("{main}/{rel}"),
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Builders for the entries of a compact log, for tests here and in the
    //! diff and summary modules.

    use super::*;

    pub fn entry(id: u32, t: exec_log_entry::Type) -> ExecLogEntry {
        ExecLogEntry {
            id,
            r#type: Some(t),
        }
    }

    pub fn invocation() -> ExecLogEntry {
        entry(
            0,
            exec_log_entry::Type::Invocation(exec_log_entry::Invocation {
                hash_function_name: "SHA-256".into(),
                workspace_runfiles_directory: "_main".into(),
                sibling_repository_layout: false,
            }),
        )
    }

    pub fn file(id: u32, path: &str, hash: &str) -> ExecLogEntry {
        entry(
            id,
            exec_log_entry::Type::File(exec_log_entry::File {
                path: path.into(),
                digest: Some(protos::Digest {
                    hash: hash.into(),
                    size_bytes: hash.len() as i64,
                    hash_function_name: String::new(),
                }),
            }),
        )
    }

    pub fn invocation_with(hash_function: &str, runfiles_directory: &str) -> ExecLogEntry {
        entry(
            0,
            exec_log_entry::Type::Invocation(exec_log_entry::Invocation {
                hash_function_name: hash_function.into(),
                workspace_runfiles_directory: runfiles_directory.into(),
                sibling_repository_layout: false,
            }),
        )
    }

    pub fn runfiles_tree(id: u32, path: &str, inputs: u32) -> ExecLogEntry {
        entry(
            id,
            exec_log_entry::Type::RunfilesTree(exec_log_entry::RunfilesTree {
                path: path.into(),
                input_set_id: inputs,
                ..Default::default()
            }),
        )
    }

    pub fn set(id: u32, direct: &[u32], transitive: &[u32]) -> ExecLogEntry {
        entry(
            id,
            exec_log_entry::Type::InputSet(exec_log_entry::InputSet {
                input_ids: direct.to_vec(),
                transitive_set_ids: transitive.to_vec(),
            }),
        )
    }

    pub struct SpawnSpec<'a> {
        pub label: &'a str,
        pub mnemonic: &'a str,
        pub args: &'a [&'a str],
        pub env: &'a [(&'a str, &'a str)],
        pub inputs: u32,
        pub tools: u32,
        pub outputs: &'a [u32],
        pub exit_code: i32,
        pub digest: Option<&'a str>,
        pub runner: &'a str,
        pub cache_hit: bool,
        pub cacheable: bool,
        pub remotable: bool,
        pub millis: i64,
        pub timeout_millis: i64,
    }

    impl Default for SpawnSpec<'_> {
        fn default() -> Self {
            SpawnSpec {
                label: "//pkg:t",
                mnemonic: "Genrule",
                args: &["/bin/bash", "-c", "true"],
                env: &[],
                inputs: 0,
                tools: 0,
                outputs: &[],
                exit_code: 0,
                digest: None,
                runner: "darwin-sandbox",
                cache_hit: false,
                cacheable: true,
                remotable: true,
                millis: 0,
                timeout_millis: 0,
            }
        }
    }

    pub fn spawn(s: SpawnSpec) -> ExecLogEntry {
        entry(
            0,
            exec_log_entry::Type::Spawn(exec_log_entry::Spawn {
                args: s.args.iter().map(|a| a.to_string()).collect(),
                env_vars: s
                    .env
                    .iter()
                    .map(|(k, v)| protos::EnvironmentVariable {
                        name: k.to_string(),
                        value: v.to_string(),
                    })
                    .collect(),
                input_set_id: s.inputs,
                tool_set_id: s.tools,
                outputs: s
                    .outputs
                    .iter()
                    .map(|id| exec_log_entry::Output {
                        r#type: Some(exec_log_entry::output::Type::OutputId(*id)),
                    })
                    .collect(),
                target_label: s.label.into(),
                mnemonic: s.mnemonic.into(),
                exit_code: s.exit_code,
                runner: s.runner.into(),
                cache_hit: s.cache_hit,
                remotable: s.remotable,
                cacheable: s.cacheable,
                remote_cacheable: s.cacheable,
                digest: s.digest.map(|h| protos::Digest {
                    hash: h.into(),
                    size_bytes: 140,
                    hash_function_name: String::new(),
                }),
                timeout_millis: s.timeout_millis,
                metrics: Some(protos::SpawnMetrics {
                    total_time: Some(prost_types::Duration {
                        seconds: s.millis / 1000,
                        nanos: (s.millis % 1000) as i32 * 1_000_000,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn a_set_hash_covers_its_contents_without_flattening() {
        let a = Log::from_entries([
            invocation(),
            file(1, "a.txt", "aa"),
            file(2, "b.txt", "bb"),
            set(3, &[1], &[]),
            set(4, &[2], &[3]),
        ]);
        let b = Log::from_entries([
            invocation(),
            file(7, "a.txt", "aa"),
            file(9, "b.txt", "bb"),
            set(10, &[7], &[]),
            set(11, &[9], &[10]),
        ]);
        // Different ids, same contents.
        assert_eq!(a.set_hash(4), b.set_hash(11));
        let c = Log::from_entries([
            invocation(),
            file(1, "a.txt", "aa"),
            file(2, "b.txt", "CHANGED"),
            set(3, &[1], &[]),
            set(4, &[2], &[3]),
        ]);
        assert_ne!(a.set_hash(4), c.set_hash(4));
    }

    #[test]
    fn inputs_flatten_nested_sets_once_and_skip_the_empty_set() {
        let log = Log::from_entries([
            file(1, "a", "1"),
            file(2, "b", "2"),
            set(3, &[1], &[]),
            // 3 is reachable twice, and 4 lists itself: neither loops.
            set(4, &[2], &[3, 3, 4]),
        ]);
        let inputs = log.inputs(4);
        let mut paths: Vec<_> = inputs.keys().map(|k| k.to_string()).collect();
        paths.sort();
        assert_eq!(paths, ["a", "b"]);
        assert!(log.inputs(0).is_empty());
    }

    #[test]
    fn a_spawn_is_keyed_by_its_primary_output_and_a_test_by_its_log() {
        let log = Log::from_entries([
            file(1, "bazel-out/k8-fastbuild/bin/out.txt", "o"),
            spawn(SpawnSpec {
                outputs: &[1],
                ..Default::default()
            }),
            file(2, "bazel-out/k8-fastbuild/testlogs/pkg/t/test.xml", "x"),
            spawn(SpawnSpec {
                mnemonic: "TestRunner",
                args: &["external/bazel_tools/tools/test/test-setup.sh", "pkg/t"],
                outputs: &[2, 1],
                ..Default::default()
            }),
            spawn(SpawnSpec {
                mnemonic: "TestRunner",
                args: &["external/bazel_tools/tools/test/generate-xml.sh"],
                outputs: &[2],
                ..Default::default()
            }),
            spawn(SpawnSpec::default()),
        ]);
        let keys: Vec<_> = log
            .spawns
            .iter()
            .map(|s| (s.key.to_string(), s.kind))
            .collect();
        assert_eq!(
            keys,
            [
                (
                    "bazel-out/k8-fastbuild/bin/out.txt".into(),
                    SpawnKind::Action
                ),
                (
                    "bazel-out/k8-fastbuild/testlogs/pkg/t/test.log".into(),
                    SpawnKind::Test
                ),
                (
                    "bazel-out/k8-fastbuild/testlogs/pkg/t/test.xml".into(),
                    SpawnKind::TestXml
                ),
                ("//pkg:t!Genrule#1".into(), SpawnKind::Action),
            ]
        );
    }

    #[test]
    fn a_retried_spawn_keeps_the_last_attempt_and_counts_them() {
        let log = Log::from_entries([
            file(1, "out", "o"),
            spawn(SpawnSpec {
                outputs: &[1],
                exit_code: 1,
                ..Default::default()
            }),
            spawn(SpawnSpec {
                outputs: &[1],
                exit_code: 0,
                ..Default::default()
            }),
        ]);
        assert_eq!(log.spawns.len(), 1);
        assert_eq!(log.spawns[0].attempts, 2);
        assert_eq!(log.spawns[0].exit_code, 0);
    }

    #[test]
    fn runfiles_paths_follow_the_tree_layout() {
        assert_eq!(runfiles_path("pkg/a.sh", "_main", false), "_main/pkg/a.sh");
        assert_eq!(
            runfiles_path("bazel-out/k8-fastbuild/bin/pkg/a", "_main", false),
            "_main/pkg/a"
        );
        assert_eq!(
            runfiles_path("external/rules_x+/lib/x.py", "_main", false),
            "rules_x+/lib/x.py"
        );
        assert_eq!(
            runfiles_path("bazel-out/k8-fastbuild/bin/external/r/gen", "_main", false),
            "r/gen"
        );
        assert_eq!(runfiles_path("../r/f", "_main", true), "r/f");
        assert_eq!(
            runfiles_path("bazel-out/k8-fastbuild/testlogs/pkg/t/out", "_main", false),
            "_main/pkg/t/out"
        );
    }

    #[test]
    fn a_runfiles_tree_is_laid_out_as_bazel_lays_it_out() {
        let log = Log::from_entries([
            invocation(),
            file(1, "pkg/data.txt", "d"),
            file(2, "bazel-out/k8-fastbuild/bin/external/r+/gen.py", "g"),
            set(3, &[1, 2], &[]),
            file(4, "pkg/alias_target.txt", "s"),
            entry(
                5,
                exec_log_entry::Type::SymlinkEntrySet(exec_log_entry::SymlinkEntrySet {
                    direct_entries: [
                        ("pkg/alias".to_string(), 4),
                        ("../other+/link".to_string(), 4),
                    ]
                    .into(),
                    transitive_set_ids: vec![],
                }),
            ),
            entry(
                6,
                exec_log_entry::Type::RunfilesTree(exec_log_entry::RunfilesTree {
                    path: "bazel-out/k8-fastbuild/bin/pkg/t.runfiles".into(),
                    input_set_id: 3,
                    symlinks_id: 5,
                    empty_files: vec!["pkg/__init__.py".into(), "../pip+/__init__.py".into()],
                    ..Default::default()
                }),
            ),
        ]);
        let mut paths: Vec<String> = log.runfiles(6).into_keys().map(|k| k.to_string()).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "_main/pkg/__init__.py",
                "_main/pkg/alias",
                "_main/pkg/data.txt",
                "other+/link",
                "pip+/__init__.py",
                "r+/gen.py",
            ]
        );
    }

    #[test]
    fn exec_config_outputs_are_tools() {
        assert!(in_exec_config(
            "bazel-out/darwin_arm64-opt-exec-ST-d57f47055a04/bin/tool"
        ));
        assert!(!in_exec_config(
            "bazel-out/darwin_arm64-fastbuild/bin/exec/tool"
        ));
        assert!(!in_exec_config("src/-exec/x"));
    }
}
