//! The lint/format engine's remote result cache against an in-process fake
//! of a Bazel remote cache (REAPI v2 ActionCache, CAS and ByteStream).
//!
//! A second machine (a fresh local cache) reuses another's findings without
//! running the linter; a commit manifest serves every file a branch didn't
//! change; and a cache that is down, fails mid-run, or hands back corrupt
//! blobs is warned about once and changes no result.
//!
//! Spawns the real CLI in scratch git repositories.

mod common;

use axl_proto::build::bazel::remote::execution::v2 as re;
use axl_proto::google::bytestream as bs;
use common::{aspect_cli, base_env, multitool_host, serve};
use re::action_cache_server::{ActionCache, ActionCacheServer};
use re::content_addressable_storage_server::{
    ContentAddressableStorage, ContentAddressableStorageServer,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use tonic::{Request, Response, Status, Streaming};

/// What the fake does wrong.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Every blob read returns bytes that don't match their digest.
    CorruptBlobs,
    /// Every call after the first `n` fails with UNAVAILABLE.
    FailAfter(usize),
    /// Every action result comes back without its stdout.
    NoStdout,
    /// Every write is refused with PERMISSION_DENIED, as a cache refuses a
    /// developer's read-only credentials.
    RefuseWrites,
    /// `BatchUpdateBlobs` refuses each blob with PERMISSION_DENIED in its
    /// response.
    RefuseBlobs,
}

#[derive(Default)]
struct State {
    ac: HashMap<String, re::ActionResult>,
    cas: HashMap<String, Vec<u8>>,
    calls: Vec<&'static str>,
    /// Each `GetActionResult`'s `authorization` metadata, "" when absent.
    authorizations: Vec<String>,
    /// Inline a requested stdout into the action result, as most servers do.
    inline_stdout: bool,
}

#[derive(Clone)]
struct Fake {
    state: Arc<Mutex<State>>,
    fault: Arc<Mutex<Fault>>,
}

impl Fake {
    fn enter(&self, call: &'static str) -> Result<(), Status> {
        let mut s = self.state.lock().unwrap();
        s.calls.push(call);
        match *self.fault.lock().unwrap() {
            Fault::FailAfter(n) if s.calls.len() > n => Err(Status::unavailable("fake: down")),
            Fault::RefuseWrites
                if matches!(
                    call,
                    "UpdateActionResult" | "BatchUpdateBlobs" | "ByteStream.Write"
                ) =>
            {
                Err(Status::permission_denied("fake: read-only"))
            }
            _ => Ok(()),
        }
    }

    fn blob(&self, hash: &str) -> Option<Vec<u8>> {
        let data = self.state.lock().unwrap().cas.get(hash).cloned()?;
        Some(if *self.fault.lock().unwrap() == Fault::CorruptBlobs {
            b"[\"not what was stored\"]".to_vec()
        } else {
            data
        })
    }
}

#[tonic::async_trait]
impl ActionCache for Fake {
    async fn get_action_result(
        &self,
        request: Request<re::GetActionResultRequest>,
    ) -> Result<Response<re::ActionResult>, Status> {
        self.enter("GetActionResult")?;
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let req = request.into_inner();
        let hash = req.action_digest.unwrap_or_default().hash;
        let (found, inline) = {
            let mut s = self.state.lock().unwrap();
            s.authorizations.push(authorization);
            (s.ac.get(&hash).cloned(), s.inline_stdout)
        };
        match found {
            Some(_) if *self.fault.lock().unwrap() == Fault::NoStdout => {
                Ok(Response::new(re::ActionResult::default()))
            }
            Some(mut r) => {
                if inline && req.inline_stdout {
                    let digest = r.stdout_digest.clone().unwrap_or_default();
                    r.stdout_raw = self.blob(&digest.hash).unwrap_or_default();
                }
                Ok(Response::new(r))
            }
            None => Err(Status::not_found("fake: miss")),
        }
    }

    async fn update_action_result(
        &self,
        request: Request<re::UpdateActionResultRequest>,
    ) -> Result<Response<re::ActionResult>, Status> {
        self.enter("UpdateActionResult")?;
        let req = request.into_inner();
        let result = req.action_result.unwrap_or_default();
        self.state
            .lock()
            .unwrap()
            .ac
            .insert(req.action_digest.unwrap_or_default().hash, result.clone());
        Ok(Response::new(result))
    }
}

#[tonic::async_trait]
impl ContentAddressableStorage for Fake {
    async fn find_missing_blobs(
        &self,
        _request: Request<re::FindMissingBlobsRequest>,
    ) -> Result<Response<re::FindMissingBlobsResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }

    async fn batch_update_blobs(
        &self,
        request: Request<re::BatchUpdateBlobsRequest>,
    ) -> Result<Response<re::BatchUpdateBlobsResponse>, Status> {
        self.enter("BatchUpdateBlobs")?;
        let requests = request.into_inner().requests;
        if *self.fault.lock().unwrap() == Fault::RefuseBlobs {
            let responses = requests
                .into_iter()
                .map(|r| re::batch_update_blobs_response::Response {
                    digest: r.digest,
                    status: Some(axl_proto::google::rpc::Status {
                        code: 7,
                        message: "fake: read-only".to_string(),
                        ..Default::default()
                    }),
                })
                .collect();
            return Ok(Response::new(re::BatchUpdateBlobsResponse { responses }));
        }
        let mut s = self.state.lock().unwrap();
        for r in requests {
            s.cas.insert(r.digest.unwrap_or_default().hash, r.data);
        }
        Ok(Response::new(re::BatchUpdateBlobsResponse::default()))
    }

    async fn batch_read_blobs(
        &self,
        request: Request<re::BatchReadBlobsRequest>,
    ) -> Result<Response<re::BatchReadBlobsResponse>, Status> {
        self.enter("BatchReadBlobs")?;
        let responses = request
            .into_inner()
            .digests
            .into_iter()
            .map(|d| {
                let data = self.blob(&d.hash);
                re::batch_read_blobs_response::Response {
                    status: Some(axl_proto::google::rpc::Status {
                        code: if data.is_some() { 0 } else { 5 },
                        ..Default::default()
                    }),
                    data: data.unwrap_or_default(),
                    digest: Some(d),
                    ..Default::default()
                }
            })
            .collect();
        Ok(Response::new(re::BatchReadBlobsResponse { responses }))
    }

    type GetTreeStream =
        Pin<Box<dyn futures::Stream<Item = Result<re::GetTreeResponse, Status>> + Send>>;

    async fn get_tree(
        &self,
        _request: Request<re::GetTreeRequest>,
    ) -> Result<Response<Self::GetTreeStream>, Status> {
        Err(Status::unimplemented("fake"))
    }
}

#[tonic::async_trait]
impl bs::byte_stream_server::ByteStream for Fake {
    type ReadStream = Pin<Box<dyn futures::Stream<Item = Result<bs::ReadResponse, Status>> + Send>>;

    async fn read(
        &self,
        request: Request<bs::ReadRequest>,
    ) -> Result<Response<Self::ReadStream>, Status> {
        self.enter("ByteStream.Read")?;
        // `[{instance}/]blobs/{hash}/{size}`
        let name = request.into_inner().resource_name;
        let hash = name.rsplit('/').nth(1).unwrap_or("").to_string();
        let data = self
            .blob(&hash)
            .ok_or_else(|| Status::not_found("fake: no blob"))?;
        let chunks: Vec<Result<bs::ReadResponse, Status>> = data
            .chunks(64 * 1024)
            .map(|c| Ok(bs::ReadResponse { data: c.to_vec() }))
            .collect();
        Ok(Response::new(Box::pin(futures::stream::iter(chunks))))
    }

    async fn write(
        &self,
        request: Request<Streaming<bs::WriteRequest>>,
    ) -> Result<Response<bs::WriteResponse>, Status> {
        self.enter("ByteStream.Write")?;
        let mut stream = request.into_inner();
        let mut name = String::new();
        let mut data = Vec::new();
        while let Some(req) = stream.message().await? {
            if !req.resource_name.is_empty() {
                name = req.resource_name;
            }
            data.extend_from_slice(&req.data);
        }
        // `[{instance}/]uploads/{uuid}/blobs/{hash}/{size}`, the uuid a
        // version 4 UUID as REAPI asks (some servers check).
        let uuid = name.rsplit('/').nth(3).unwrap_or("");
        let groups: Vec<usize> = uuid.split('-').map(str::len).collect();
        if groups != [8, 4, 4, 4, 12] || uuid.as_bytes()[14] != b'4' {
            return Err(Status::invalid_argument(format!(
                "fake: bad upload uuid in {name}"
            )));
        }
        let hash = name.rsplit('/').nth(1).unwrap_or("").to_string();
        let committed_size = data.len() as i64;
        self.state.lock().unwrap().cas.insert(hash, data);
        Ok(Response::new(bs::WriteResponse { committed_size }))
    }

    async fn query_write_status(
        &self,
        _request: Request<bs::QueryWriteStatusRequest>,
    ) -> Result<Response<bs::QueryWriteStatusResponse>, Status> {
        Err(Status::unimplemented("fake"))
    }
}

/// Serve a fake remote cache on 127.0.0.1; its `grpc://` URI and handle.
/// The server binds its own port, so parallel tests never race for one.
fn fake_cache(fault: Fault) -> (String, Fake) {
    let fake = Fake {
        state: Arc::new(Mutex::new(State::default())),
        fault: Arc::new(Mutex::new(fault)),
    };
    let served = fake.clone();
    let (bound, addr) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async move {
                let incoming =
                    tonic::transport::server::TcpIncoming::bind("127.0.0.1:0".parse().unwrap())
                        .unwrap();
                bound.send(incoming.local_addr().unwrap()).unwrap();
                tonic::transport::Server::builder()
                    .add_service(ActionCacheServer::new(served.clone()))
                    .add_service(ContentAddressableStorageServer::new(served.clone()))
                    .add_service(bs::byte_stream_server::ByteStreamServer::new(served))
                    .serve_with_incoming(incoming)
                    .await
                    .unwrap();
            });
    });
    let addr: std::net::SocketAddr = addr.recv().unwrap();
    (format!("grpc://{addr}"), fake)
}

/// Prints `<file>:<line>:<text>` for every line holding `TODO` in the files
/// it is given and exits 1 when it printed any. Appends its arguments to
/// `$FAKELINT_LOG`.
const FAKELINT: &[u8] = br#"#!/bin/sh
echo "$*" >> "$FAKELINT_LOG"
grep -Hn TODO "$@" && exit 1
exit 0
"#;

const MODULE: &str = r#"
load("@aspect//engine.axl", "engine")

def _parse(stdout, _stderr):
    out = []
    for line in stdout.splitlines():
        file, n, text = line.split(":", 2)
        out.append({
            "tool": "fakelint",
            "file": file,
            "line": int(n),
            "end_line": int(n),
            "rule_id": "todo",
            "severity": "error",
            "message": text.strip(),
            "has_fix": False,
            "related_files": [],
        })
    return out

fakelint = engine.linter(
    name = "fakelint",
    tool = engine.binary("fakelint"),
    srcs = ["**/*.txt"],
    check = lambda files: files,
    parse = _parse,
)
"#;

/// Strips trailing spaces from each file it is given and appends its
/// arguments to `$FAKEFMT_LOG`.
const FAKEFMT: &[u8] = br#"#!/bin/sh
echo "$*" >> "$FAKEFMT_LOG"
for f in "$@"; do perl -pi -e 's/ +$//' "$f"; done
"#;

/// Two formatters running fakefmt: `fmt_a` on `*.a` files, then `fmt_b` on
/// `*.b` files.
const FORMATTERS: &str = r#"
load("@aspect//engine.axl", "engine")

fmt_a = engine.formatter(
    name = "fmt_a",
    tool = engine.binary("fakefmt"),
    srcs = ["**/*.a"],
    format = lambda files: files,
)

fmt_b = engine.formatter(
    name = "fmt_b",
    tool = engine.binary("fakefmt"),
    srcs = ["**/*.b"],
    format = lambda files: files,
)
"#;

/// A `.aspect/tools.lock.json` entry pinning `script`, served over HTTP at
/// `path`.
fn pin(path: &'static str, script: &'static [u8]) -> serde_json::Value {
    let (os, cpu) = multitool_host();
    let sha256: String = Sha256::digest(script)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    serde_json::json!({"binaries": [{
        "kind": "file",
        "url": format!("{}{path}", serve(vec![(path, script.to_vec())]).0),
        "sha256": sha256,
        "os": os,
        "cpu": cpu,
    }]})
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
        .args(args)
        .current_dir(root)
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

/// An origin repository: `main` holds `old.txt` (one TODO), `clean.txt`,
/// `one.a` (formatted), `two.b` (not formatted), fakelint selected for `lint`
/// and `fmt_a` and `fmt_b` for `format`; branch `feature` adds `new.txt` (one
/// TODO).
fn origin(dir: &Path) -> PathBuf {
    let root = dir.join("origin");
    let aspect = root.join(".aspect");
    std::fs::create_dir_all(&aspect).unwrap();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    std::fs::write(aspect.join("fakelint.axl"), MODULE).unwrap();
    std::fs::write(aspect.join("formatters.axl"), FORMATTERS).unwrap();
    std::fs::write(
        aspect.join("config.axl"),
        "load(\"./fakelint.axl\", \"fakelint\")\nload(\"./formatters.axl\", \"fmt_a\", \"fmt_b\")\n\ndef config(ctx):\n    ctx.tasks[\"lint\"].args.linters = [fakelint]\n    ctx.tasks[\"format\"].args.formatters = [fmt_a, fmt_b]\n",
    )
    .unwrap();
    let lock = serde_json::json!({
        "fakelint": pin("/fakelint", FAKELINT),
        "fakefmt": pin("/fakefmt", FAKEFMT),
    });
    std::fs::write(aspect.join("tools.lock.json"), lock.to_string()).unwrap();
    std::fs::write(root.join("old.txt"), "x\nTODO old\n").unwrap();
    std::fs::write(root.join("clean.txt"), "fine\n").unwrap();
    std::fs::write(root.join("one.a"), "a\n").unwrap();
    std::fs::write(root.join("two.b"), "b  \n").unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    git(&root, &["checkout", "-qb", "feature"]);
    std::fs::write(root.join("new.txt"), "TODO new\n").unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "feature"]);
    git(&root, &["checkout", "-q", "main"]);
    root
}

/// A clone of `origin` at `branch`, as another machine would have it, with
/// its own local result cache.
struct Machine {
    root: PathBuf,
    cache: PathBuf,
    log: PathBuf,
}

fn machine(dir: &Path, origin: &Path, name: &str, branch: &str) -> Machine {
    let root = dir.join(name);
    let status = Command::new("git")
        .args(["clone", "-q", "-b", branch])
        .arg(origin)
        .arg(&root)
        .status()
        .unwrap();
    assert!(status.success());
    Machine {
        cache: dir.join(format!("{name}-cache")),
        log: dir.join(format!("{name}-calls.log")),
        root,
    }
}

impl Machine {
    fn lint(&self, args: &[&str]) -> Output {
        self.run("lint", args, &[])
    }

    fn format(&self, args: &[&str]) -> Output {
        self.run("format", args, &[])
    }

    /// `aspect <task> --base-ref=origin/main <args>` with `env` on top of the
    /// test's own environment, clearing the call log first.
    fn run(&self, task: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let _ = std::fs::remove_file(&self.log);
        Command::new(aspect_cli())
            .arg(task)
            .arg("--base-ref=origin/main")
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", &self.cache)
            .env("HOME", self.root.parent().unwrap().join("home"))
            .env(
                "ASPECT_CREDENTIALS_FILE",
                self.root.parent().unwrap().join("home/credentials.json"),
            )
            .env("FAKELINT_LOG", &self.log)
            .env("FAKEFMT_LOG", &self.log)
            .envs(env.iter().copied())
            .output()
            .expect("spawn aspect-cli")
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// The flag that points the task's Bazel calls, and so the result cache, at
/// the cache at `uri`.
fn remote_cache_flag(uri: &str) -> String {
    format!("--bazel-flag=--remote_cache={uri}")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{}", text(output));
}

/// How many `call`s the fake has served since its log was last cleared.
fn count(fake: &Fake, call: &str) -> usize {
    fake.state
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| **c == call)
        .count()
}

#[test]
fn another_machine_reuses_findings_without_linting() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);

    let first = machine(dir.path(), &origin, "a", "feature");
    assert_exit(&first.lint(&[&flag]), 1);
    assert_eq!(first.calls(), ["new.txt"]);

    let second = machine(dir.path(), &origin, "b", "feature");
    let output = second.lint(&[&flag]);
    assert_exit(&output, 1);
    assert!(second.calls().is_empty(), "{:?}", second.calls());
    assert!(
        text(&output).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&output)
    );
    assert!(
        !text(&output).contains("remote result cache"),
        "{}",
        text(&output)
    );
    assert!(
        fake.state
            .lock()
            .unwrap()
            .calls
            .contains(&"UpdateActionResult")
    );
}

#[test]
fn a_commit_manifest_serves_the_files_a_branch_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);

    // main, clean and linted whole (its one commit has nothing to diff
    // against, so the run keeps every finding): every result is known, so
    // its manifest is written.
    let main = machine(dir.path(), &origin, "main", "main");
    assert_exit(&main.lint(&[&flag]), 1);
    assert_eq!(main.calls(), ["clean.txt old.txt"]);

    // The branch lints only what it added, and the manifest answers the
    // rest in one lookup instead of one per file.
    let branch = machine(dir.path(), &origin, "branch", "feature");
    fake.state.lock().unwrap().calls.clear();
    let output = branch.lint(&[&flag, "--strategy=soft"]);
    assert_exit(&output, 0);
    assert_eq!(branch.calls(), ["new.txt"]);
    assert!(
        text(&output).contains("old.txt:2 · fakelint · todo — TODO old"),
        "{}",
        text(&output)
    );
    let lookups = fake
        .state
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| **c == "GetActionResult")
        .count();
    // The branch head's manifest (a miss), main's (a hit), then new.txt's own entry.
    assert_eq!(lookups, 3);
}

#[test]
fn an_unreachable_cache_is_warned_about_once_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let m = machine(dir.path(), &origin, "m", "feature");
    let output = m.lint(&[
        &remote_cache_flag(&format!("grpc://127.0.0.1:{port}")),
        "--strategy=soft",
    ]);
    assert_exit(&output, 0);
    assert_eq!(m.calls(), ["clean.txt new.txt old.txt"]);
    assert_eq!(
        text(&output).matches("remote result cache").count(),
        1,
        "{}",
        text(&output)
    );
}

#[test]
fn a_cache_that_fails_mid_run_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, _fake) = fake_cache(Fault::FailAfter(2));
    let m = machine(dir.path(), &origin, "m", "feature");
    let output = m.lint(&[&remote_cache_flag(&uri), "--strategy=soft"]);
    assert_exit(&output, 0);
    assert_eq!(m.calls(), ["clean.txt new.txt old.txt"]);
    assert_eq!(
        text(&output).matches("remote result cache").count(),
        1,
        "{}",
        text(&output)
    );
}

#[test]
fn a_corrupt_blob_is_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);
    let first = machine(dir.path(), &origin, "a", "feature");
    assert_exit(&first.lint(&[&flag]), 1);

    *fake.fault.lock().unwrap() = Fault::CorruptBlobs;
    let second = machine(dir.path(), &origin, "b", "feature");
    let output = second.lint(&[&flag]);
    assert_exit(&output, 1);
    assert_eq!(second.calls(), ["new.txt"]);
    assert!(
        text(&output).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&output)
    );
}

#[test]
fn the_bazelrc_remote_cache_is_used_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let m = machine(dir.path(), &origin, "m", "feature");
    // A credential helper for another host leaves the cache usable.
    std::fs::write(
        m.root.join(".bazelrc"),
        format!("build --remote_cache={uri} --credential_helper=github.com=/bin/true\n"),
    )
    .unwrap();
    assert_exit(&m.lint(&[]), 1);
    assert!(
        fake.state
            .lock()
            .unwrap()
            .calls
            .contains(&"GetActionResult")
    );

    // --noremote_upload_local_results reads but never writes.
    let n = machine(dir.path(), &origin, "n", "feature");
    std::fs::write(
        n.root.join(".bazelrc"),
        format!("build --remote_cache={uri} --noremote_upload_local_results\n"),
    )
    .unwrap();
    fake.state.lock().unwrap().calls.clear();
    std::fs::write(n.root.join("new.txt"), "TODO changed\n").unwrap();
    assert_exit(&n.lint(&[]), 1);
    assert!(
        !fake
            .state
            .lock()
            .unwrap()
            .calls
            .contains(&"UpdateActionResult")
    );
}

#[test]
fn verify_fails_on_a_wrong_recorded_result() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let m = machine(dir.path(), &origin, "m", "feature");
    assert_exit(&m.lint(&[]), 1);

    // Rewrite the recorded findings: new.txt now "has none".
    let logs = m.cache.join("results/v1");
    for entry in std::fs::read_dir(&logs).unwrap() {
        let path = entry.unwrap().path();
        let content = std::fs::read_to_string(&path).unwrap();
        let doc: serde_json::Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
        let wiped: Vec<serde_json::Value> = doc["e"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| serde_json::json!([e[0], e[1], []]))
            .collect();
        std::fs::write(&path, format!("{}\n", serde_json::json!({ "e": wiped }))).unwrap();
    }
    let trusting = m.lint(&[]);
    assert_exit(&trusting, 0);

    let verified = m.lint(&["--result-cache=verify"]);
    assert_exit(&verified, 1);
    assert!(
        text(&verified).contains("--result-cache=verify: 1 file whose recorded findings differ from a fresh run:\n  fakelint: new.txt"),
        "{}",
        text(&verified)
    );
}

#[test]
fn a_result_over_a_megabyte_streams_through_bytestream() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);

    let (_, second) = linted_pair(dir.path(), &origin, &flag, &big_result("x"));
    assert!(
        fake.state
            .lock()
            .unwrap()
            .calls
            .contains(&"ByteStream.Write")
    );

    let after = second.lint(&[&flag]);
    assert_exit(&after, 1);
    assert!(second.calls().is_empty(), "{:?}", second.calls());
    assert!(
        fake.state
            .lock()
            .unwrap()
            .calls
            .contains(&"ByteStream.Read")
    );
    assert!(text(&after).contains("TODO x 19999"));
    assert!(
        !text(&after).contains("remote result cache"),
        "{}",
        text(&after)
    );
}

#[test]
fn a_long_branch_reaches_the_merge_base_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, _fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);
    let main = machine(dir.path(), &origin, "main", "main");
    assert_exit(&main.lint(&[&flag]), 1);

    // Ten commits past main: further back than HEAD's first parents are walked.
    git(&origin, &["checkout", "-qb", "long", "main"]);
    for i in 0..10 {
        std::fs::write(origin.join("new.txt"), format!("TODO {i}\n")).unwrap();
        git(&origin, &["add", "-A"]);
        git(&origin, &["commit", "-qm", &format!("step {i}")]);
    }
    git(&origin, &["checkout", "-q", "main"]);
    let branch = machine(dir.path(), &origin, "branch", "long");
    let output = branch.lint(&[&flag, "--strategy=soft"]);
    assert_exit(&output, 0);
    assert_eq!(branch.calls(), ["new.txt"]);
}

/// A result big enough to stream through ByteStream: 20,000 findings.
fn big_result(line: &str) -> String {
    (0..20000).map(|i| format!("TODO {line} {i}\n")).collect()
}

/// `first` and `second` clones of `feature` whose `new.txt` holds `content`,
/// with `first` linted (exit 1) against the cache at `flag`.
fn linted_pair(dir: &Path, origin: &Path, flag: &str, content: &str) -> (Machine, Machine) {
    let first = machine(dir, origin, "a", "feature");
    std::fs::write(first.root.join("new.txt"), content).unwrap();
    assert_exit(&first.lint(&[flag]), 1);
    let second = machine(dir, origin, "b", "feature");
    std::fs::write(second.root.join("new.txt"), content).unwrap();
    (first, second)
}

#[test]
fn a_large_result_with_non_ascii_text_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, _fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);
    // Multi-byte characters straddle the server's chunk boundaries.
    let (_, second) = linted_pair(dir.path(), &origin, &flag, &big_result("héllo wörld ✓"));
    let output = second.lint(&[&flag]);
    assert_exit(&output, 1);
    assert!(second.calls().is_empty(), "{:?}", second.calls());
}

#[test]
fn an_evicted_large_blob_is_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);
    let (_, second) = linted_pair(dir.path(), &origin, &flag, &big_result("x"));
    // The action-cache entry outlives its stdout blob.
    fake.state.lock().unwrap().cas.clear();
    let output = second.lint(&[&flag]);
    assert_exit(&output, 1);
    assert_eq!(second.calls(), ["new.txt"]);
    assert!(
        !text(&output).contains("remote result cache"),
        "{}",
        text(&output)
    );
}

#[test]
fn an_action_result_without_stdout_is_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);
    let (_, second) = linted_pair(dir.path(), &origin, &flag, "TODO new\n");
    *fake.fault.lock().unwrap() = Fault::NoStdout;
    let output = second.lint(&[&flag]);
    assert_exit(&output, 1);
    assert_eq!(second.calls(), ["new.txt"], "{}", text(&output));
    assert!(
        text(&output).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&output)
    );
}

#[test]
fn a_bazelrc_cache_the_result_cache_cannot_speak_to_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // Bazel's HTTP cache protocol, and gRPC caches that need credentials
    // only Bazel holds.
    for rc in [
        format!("build --remote_cache=http://127.0.0.1:{port}"),
        format!("build --remote_cache=https://127.0.0.1:{port}"),
        "build --remote_cache=unix:///nonexistent/cache.sock".to_string(),
        "build --remote_cache=unix:/nonexistent/cache.sock".to_string(),
        format!("build --remote_cache=grpc://127.0.0.1:{port} --google_default_credentials"),
        format!(
            "build --remote_cache=grpc://127.0.0.1:{port} --google_credentials=/nonexistent.json"
        ),
        format!(
            "build --remote_cache=grpc://127.0.0.1:{port} --tls_client_certificate=/nonexistent.pem"
        ),
    ] {
        let m = machine(dir.path(), &origin, "m", "feature");
        std::fs::write(m.root.join(".bazelrc"), format!("{rc}\n")).unwrap();
        let output = m.lint(&[]);
        assert_exit(&output, 1);
        assert!(
            !text(&output).contains("remote result cache"),
            "{rc}: {}",
            text(&output)
        );
        std::fs::remove_dir_all(&m.root).unwrap();
        let _ = std::fs::remove_dir_all(&m.cache);
    }
}

#[test]
fn another_machine_skips_files_formatted_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, _fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);

    let first = machine(dir.path(), &origin, "a", "main");
    assert_exit(&first.format(&[&flag, "--scope=all"]), 0);
    assert_eq!(first.calls(), ["one.a", "two.b"]);

    // Its own copy of two.b, formatted as the first machine left it.
    let second = machine(dir.path(), &origin, "b", "main");
    std::fs::write(second.root.join("two.b"), "b\n").unwrap();
    assert_exit(&second.format(&[&flag, "--scope=all"]), 0);
    assert!(second.calls().is_empty(), "{:?}", second.calls());
}

#[test]
fn a_commit_manifest_never_holds_content_a_formatter_changed() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let m = machine(dir.path(), &origin, "m", "main");
    assert_exit(&m.format(&[&remote_cache_flag(&uri), "--scope=all"]), 0);
    assert_eq!(
        std::fs::read_to_string(m.root.join("two.b")).unwrap(),
        "b\n"
    );

    // fmt_a found the tree clean and wrote main's manifest; fmt_b then
    // rewrote two.b, so the tree is no longer main's and gets none.
    let manifests: Vec<String> = fake
        .state
        .lock()
        .unwrap()
        .cas
        .values()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .filter(|b| b.starts_with("[["))
        .collect();
    assert_eq!(manifests.len(), 1, "{manifests:?}");
    assert!(manifests[0].contains("one.a"), "{manifests:?}");
}

#[test]
fn a_refused_write_leaves_reads_on() {
    for fault in [Fault::RefuseWrites, Fault::RefuseBlobs] {
        let dir = tempfile::tempdir().unwrap();
        let origin = origin(dir.path());
        let (uri, fake) = fake_cache(Fault::None);
        let flag = remote_cache_flag(&uri);
        let first = machine(dir.path(), &origin, "a", "main");
        assert_exit(&first.format(&[&flag, "--scope=all"]), 0);

        // fmt_a's upload of one.a is refused; fmt_b still reads two.b's
        // result.
        *fake.fault.lock().unwrap() = fault;
        let second = machine(dir.path(), &origin, "b", "main");
        std::fs::write(second.root.join("one.a"), "a  \n").unwrap();
        std::fs::write(second.root.join("two.b"), "b\n").unwrap();
        let output = second.format(&[&flag, "--scope=all"]);
        assert_exit(&output, 0);
        assert_eq!(second.calls(), ["one.a"], "{}", text(&output));
        assert_eq!(
            text(&output).matches("remote result cache").count(),
            1,
            "{}",
            text(&output)
        );
        assert!(
            text(&output).contains("refused a write"),
            "{}",
            text(&output)
        );
    }
}

#[test]
fn noremote_accept_cached_writes_without_reading() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let first = machine(dir.path(), &origin, "a", "feature");
    assert_exit(&first.lint(&[&remote_cache_flag(&uri)]), 1);

    let second = machine(dir.path(), &origin, "b", "feature");
    std::fs::write(
        second.root.join(".bazelrc"),
        format!("build --remote_cache={uri} --noremote_accept_cached\n"),
    )
    .unwrap();
    fake.state.lock().unwrap().calls.clear();
    assert_exit(&second.lint(&[]), 1);
    assert_eq!(second.calls(), ["new.txt"]);
    assert_eq!(count(&fake, "GetActionResult"), 0);
    assert!(count(&fake, "UpdateActionResult") > 0);
}

#[test]
fn a_merged_manifest_is_not_downloaded_again() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);
    let main = machine(dir.path(), &origin, "main", "main");
    assert_exit(&main.lint(&[&flag]), 1);
    // An untracked file keeps the branch from writing its own manifest.
    let branch = machine(dir.path(), &origin, "branch", "feature");
    std::fs::write(branch.root.join("notes.md"), "").unwrap();
    assert_exit(&branch.lint(&[&flag, "--strategy=soft"]), 0);

    // An edit misses locally, but main's manifest is already merged.
    std::fs::write(branch.root.join("new.txt"), "TODO edited\n").unwrap();
    fake.state.lock().unwrap().calls.clear();
    assert_exit(&branch.lint(&[&flag, "--strategy=soft"]), 0);
    assert_eq!(branch.calls(), ["new.txt"]);
    // The branch head's manifest (a miss), then new.txt's own entry.
    assert_eq!(count(&fake, "GetActionResult"), 2);
    assert_eq!(count(&fake, "BatchReadBlobs"), 0);
}

#[test]
fn a_clean_tree_uploads_its_manifest_once() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = remote_cache_flag(&uri);
    let main = machine(dir.path(), &origin, "main", "main");
    assert_exit(&main.lint(&[&flag]), 1);
    // clean.txt's, old.txt's and the manifest.
    assert_eq!(count(&fake, "UpdateActionResult"), 3);

    fake.state.lock().unwrap().calls.clear();
    assert_exit(&main.lint(&[&flag]), 1);
    let calls = fake.state.lock().unwrap().calls.clone();
    assert!(calls.is_empty(), "{calls:?}");
}

#[test]
fn an_inlined_stdout_is_used() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    fake.state.lock().unwrap().inline_stdout = true;
    let flag = remote_cache_flag(&uri);
    let (_, second) = linted_pair(dir.path(), &origin, &flag, "TODO new\n");
    fake.state.lock().unwrap().calls.clear();
    let output = second.lint(&[&flag]);
    assert_exit(&output, 1);
    assert!(second.calls().is_empty(), "{:?}", second.calls());
    assert_eq!(count(&fake, "BatchReadBlobs"), 0);
}

/// `home`'s `~/.aspect/config.json`, with deployment `acme` owning the host
/// 127.0.0.1, and the credentials file `Machine::run` points at, holding
/// `login` for it when set.
fn deployment_on_localhost(home: &Path, login: Option<serde_json::Value>) {
    std::fs::create_dir_all(home.join(".aspect")).unwrap();
    std::fs::write(
        home.join(".aspect/config.json"),
        r#"{"deployments":[{"name":"acme","default":true,"issuer":"https://auth.example.com","hosts":["127.0.0.1"],"endpoints":{"cache":"127.0.0.1"}}]}"#,
    )
    .unwrap();
    let credentials = match login {
        Some(login) => serde_json::json!({"default": {"acme": login}}),
        None => serde_json::json!({}),
    };
    std::fs::write(home.join("credentials.json"), credentials.to_string()).unwrap();
}

/// A stored login whose bearer is `token`.
fn login(token: &str) -> serde_json::Value {
    serde_json::json!({"access_token": token, "email": "", "name": "", "tenant_id": ""})
}

#[test]
fn a_deployments_cache_gets_the_aspect_login() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    // A JWT without `exp`, which never expires.
    let token = "e30.e30.sig";
    deployment_on_localhost(&dir.path().join("home"), Some(login(token)));
    // As `aspect setup bazelrc` writes it: the CLI is the host's credential
    // helper.
    let rc = format!("build --remote_cache={uri} --credential_helper=127.0.0.1=aspect\n");
    let first = machine(dir.path(), &origin, "a", "feature");
    std::fs::write(first.root.join(".bazelrc"), &rc).unwrap();
    assert_exit(&first.lint(&[]), 1);
    let second = machine(dir.path(), &origin, "b", "feature");
    std::fs::write(second.root.join(".bazelrc"), &rc).unwrap();
    let output = second.lint(&[]);
    assert_exit(&output, 1);
    assert!(second.calls().is_empty(), "{}", text(&output));
    let authorizations = fake.state.lock().unwrap().authorizations.clone();
    assert!(!authorizations.is_empty());
    assert!(
        authorizations
            .iter()
            .all(|a| *a == format!("Bearer {token}")),
        "{authorizations:?}"
    );

    // Not logged in: the cache is skipped, quietly.
    deployment_on_localhost(&dir.path().join("home"), None);
    fake.state.lock().unwrap().calls.clear();
    let third = machine(dir.path(), &origin, "c", "feature");
    std::fs::write(third.root.join(".bazelrc"), &rc).unwrap();
    let output = third.lint(&[]);
    assert_exit(&output, 1);
    assert_eq!(third.calls(), ["new.txt"]);
    assert!(fake.state.lock().unwrap().calls.is_empty());
    assert!(
        !text(&output).contains("remote result cache"),
        "{}",
        text(&output)
    );
}

#[test]
fn the_bazelrc_headers_go_to_its_cache() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let m = machine(dir.path(), &origin, "m", "feature");
    std::fs::write(
        m.root.join(".bazelrc"),
        format!("build --remote_cache={uri} --remote_header=Authorization=secret\n"),
    )
    .unwrap();
    assert_exit(&m.lint(&[]), 1);
    let authorizations = fake.state.lock().unwrap().authorizations.clone();
    assert!(!authorizations.is_empty());
    assert!(
        authorizations.iter().all(|a| a == "secret"),
        "{authorizations:?}"
    );
}

#[test]
fn local_and_off_leave_the_remote_cache_alone() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let m = machine(dir.path(), &origin, "m", "feature");
    let flag = remote_cache_flag(&uri);
    assert_exit(&m.lint(&[&flag, "--result-cache=local"]), 1);
    assert_eq!(m.calls(), ["new.txt"]);
    // The local log answers.
    assert_exit(&m.lint(&[&flag, "--result-cache=local"]), 1);
    assert!(m.calls().is_empty(), "{:?}", m.calls());
    assert_exit(&m.lint(&[&flag, "--result-cache=off"]), 1);
    assert_eq!(m.calls(), ["new.txt"]);
    assert!(fake.state.lock().unwrap().calls.is_empty());
}

#[test]
fn the_cache_a_workflows_environment_names_is_used_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, _fake) = fake_cache(Fault::None);
    // No bazelrc: the Workflows feature adds `--remote_cache` to the task's
    // Bazel flags from the environment.
    let env = [("ASPECT_WORKFLOWS_REMOTE_CACHE", uri.as_str())];
    let first = machine(dir.path(), &origin, "a", "feature");
    assert_exit(&first.run("lint", &[], &env), 1);
    assert_eq!(first.calls(), ["new.txt"]);
    let second = machine(dir.path(), &origin, "b", "feature");
    let output = second.run("lint", &[], &env);
    assert_exit(&output, 1);
    assert!(second.calls().is_empty(), "{}", text(&output));
}

#[test]
fn a_login_that_cannot_refresh_skips_the_cache_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    // Expired, and refreshable only at a token endpoint the deployment
    // doesn't advertise: the refresh is refused, which ends a task that
    // asks for the login itself.
    let mut expired = login("e30.eyJleHAiOjF9.sig");
    expired["refresh_token"] = "refresh".into();
    expired["auth_domain"] = "https://auth.example.com".into();
    expired["auth_client_id"] = "client".into();
    expired["auth_token_endpoint"] = "https://auth.example.com/token".into();
    deployment_on_localhost(&dir.path().join("home"), Some(expired));
    let m = machine(dir.path(), &origin, "m", "feature");
    std::fs::write(
        m.root.join(".bazelrc"),
        format!("build --remote_cache={uri} --credential_helper=127.0.0.1=aspect\n"),
    )
    .unwrap();
    let output = m.lint(&["--strategy=soft"]);
    assert_exit(&output, 0);
    assert_eq!(m.calls(), ["clean.txt new.txt old.txt"]);
    assert!(fake.state.lock().unwrap().calls.is_empty());
    assert!(
        text(&output).contains("needs your Aspect login"),
        "{}",
        text(&output)
    );
    assert_eq!(
        text(&output).matches("remote result cache").count(),
        1,
        "{}",
        text(&output)
    );

    // The local log answers every file, so the login isn't asked for.
    let output = m.lint(&["--strategy=soft"]);
    assert_exit(&output, 0);
    assert!(m.calls().is_empty(), "{:?}", m.calls());
    assert!(
        !text(&output).contains("remote result cache"),
        "{}",
        text(&output)
    );
}
