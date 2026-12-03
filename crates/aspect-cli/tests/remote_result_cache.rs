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
use common::{aspect_cli, base_env, basil_bin, multitool_host, serve};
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
}

#[derive(Default)]
struct State {
    ac: HashMap<String, re::ActionResult>,
    cas: HashMap<String, Vec<u8>>,
    calls: Vec<&'static str>,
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
        let hash = request.into_inner().action_digest.unwrap_or_default().hash;
        match self.state.lock().unwrap().ac.get(&hash) {
            Some(r) => Ok(Response::new(r.clone())),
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
        let mut s = self.state.lock().unwrap();
        for r in request.into_inner().requests {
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
        // `[{instance}/]uploads/{uuid}/blobs/{hash}/{size}`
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
fn fake_cache(fault: Fault) -> (String, Fake) {
    let fake = Fake {
        state: Arc::new(Mutex::new(State::default())),
        fault: Arc::new(Mutex::new(fault)),
    };
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}").parse().unwrap();
    let served = fake.clone();
    std::thread::spawn(move || {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async move {
                tonic::transport::Server::builder()
                    .add_service(ActionCacheServer::new(served.clone()))
                    .add_service(ContentAddressableStorageServer::new(served.clone()))
                    .add_service(bs::byte_stream_server::ByteStreamServer::new(served))
                    .serve(addr)
                    .await
                    .unwrap();
            });
    });
    for _ in 0..100 {
        if std::net::TcpStream::connect(addr).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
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

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
        .args(args)
        .current_dir(root)
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

/// An origin repository: `main` holds `old.txt` (one TODO), `clean.txt` and
/// fakelint pinned and selected; branch `feature` adds `new.txt` (one TODO).
fn origin(dir: &Path) -> PathBuf {
    let root = dir.join("origin");
    let aspect = root.join(".aspect");
    std::fs::create_dir_all(&aspect).unwrap();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    std::fs::write(aspect.join("fakelint.axl"), MODULE).unwrap();
    std::fs::write(
        aspect.join("config.axl"),
        "load(\"./fakelint.axl\", \"fakelint\")\n\ndef config(ctx):\n    ctx.tasks[\"lint\"].args.linters = [fakelint]\n",
    )
    .unwrap();
    let (os, cpu) = multitool_host();
    let sha256: String = Sha256::digest(FAKELINT)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let lock = serde_json::json!({
        "fakelint": {"binaries": [{
            "kind": "file",
            "url": format!("{}/fakelint", serve(vec![("/fakelint", FAKELINT.to_vec())]).0),
            "sha256": sha256,
            "os": os,
            "cpu": cpu,
        }]},
    });
    std::fs::write(aspect.join("tools.lock.json"), lock.to_string()).unwrap();
    std::fs::write(root.join("old.txt"), "x\nTODO old\n").unwrap();
    std::fs::write(root.join("clean.txt"), "fine\n").unwrap();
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
        self.command(args).output().expect("spawn aspect-cli")
    }

    /// `lint` with basil, the fake Bazel, for `build` targets, and a
    /// `/bin/sleep` standing in for its server.
    fn lint_with_bazel(&self, args: &[&str]) -> Output {
        let mut daemon = Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .expect("spawning the daemon stand-in");
        let dir = self.root.parent().unwrap();
        let output = self
            .command(args)
            .args([
                "--bazel-startup-flag=--nosystem_rc",
                "--bazel-startup-flag=--nohome_rc",
            ])
            .env("BAZEL_REAL", basil_bin())
            .env("BASIL_SERVER_PID", daemon.id().to_string())
            .env("BASIL_OUTPUT_BASE", dir.join("output_base"))
            .env("ASPECT_CREDENTIALS_FILE", dir.join("credentials.json"))
            .env("ASPECT_HISTORY_DIR", dir.join("history"))
            .output()
            .expect("spawn aspect-cli");
        let _ = daemon.kill();
        let _ = daemon.wait();
        output
    }

    fn command(&self, args: &[&str]) -> Command {
        let _ = std::fs::remove_file(&self.log);
        let mut cmd = Command::new(aspect_cli());
        cmd.arg("lint")
            .arg("--base-ref=origin/main")
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", &self.cache)
            .env("HOME", self.root.parent().unwrap().join("home"))
            .env("FAKELINT_LOG", &self.log);
        cmd
    }

    /// Give fakelint `build` targets and the given `scope`.
    fn build_first(&self, scope: &str) {
        let path = self.root.join(".aspect/fakelint.axl");
        let module = std::fs::read_to_string(&path).unwrap().replace(
            "    parse = _parse,\n)",
            &format!("    parse = _parse,\n    build = [\"//gen:py\"],\n    scope = {scope},\n)"),
        );
        std::fs::write(path, module).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// The results `fake` was asked for.
fn lookups(fake: &Fake) -> usize {
    fake.state
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|c| **c == "GetActionResult")
        .count()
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

#[test]
fn another_machine_reuses_findings_without_linting() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = format!("--remote-result-cache={uri}");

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
    let flag = format!("--remote-result-cache={uri}");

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
    // The branch head's manifest (a miss), main's (a hit), then new.txt's own entry.
    assert_eq!(lookups(&fake), 3);
}

#[test]
fn a_linter_with_build_targets_asks_for_each_result_once() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let (uri, fake) = fake_cache(Fault::None);
    let flag = format!("--remote-result-cache={uri}");

    // Whether to build, then the lint itself, look up the same results.
    let per_file = machine(dir.path(), &origin, "a", "feature");
    per_file.build_first("engine.FILE");
    assert_exit(&per_file.lint_with_bazel(&[&flag]), 1);
    assert_eq!(per_file.calls(), ["new.txt"]);
    // The branch head's manifest, main's, then new.txt's own entry: all misses.
    assert_eq!(lookups(&fake), 3);

    fake.state.lock().unwrap().calls.clear();
    let project = machine(dir.path(), &origin, "b", "feature");
    project.build_first("engine.PROJECT");
    assert_exit(&project.lint_with_bazel(&[&flag]), 1);
    assert_eq!(project.calls(), ["clean.txt new.txt old.txt"]);
    assert_eq!(lookups(&fake), 1);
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
        &format!("--remote-result-cache=grpc://127.0.0.1:{port}"),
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
    let output = m.lint(&[&format!("--remote-result-cache={uri}"), "--strategy=soft"]);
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
    let flag = format!("--remote-result-cache={uri}");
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
    std::fs::write(
        m.root.join(".bazelrc"),
        format!("build --remote_cache={uri}\n"),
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
    assert_exit(&m.lint(&["--remote-result-cache=off"]), 1);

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
    let trusting = m.lint(&["--remote-result-cache=off"]);
    assert_exit(&trusting, 0);

    let verified = m.lint(&["--remote-result-cache=off", "--result-cache=verify"]);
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
    let flag = format!("--remote-result-cache={uri}");

    // 20,000 findings in one file: a result blob of a few MiB.
    let big: String = (0..20000).map(|i| format!("TODO {i}\n")).collect();
    let first = machine(dir.path(), &origin, "a", "feature");
    std::fs::write(first.root.join("new.txt"), &big).unwrap();
    let before = first.lint(&[&flag]);
    assert_exit(&before, 1);
    assert!(
        fake.state
            .lock()
            .unwrap()
            .calls
            .contains(&"ByteStream.Write")
    );

    let second = machine(dir.path(), &origin, "b", "feature");
    std::fs::write(second.root.join("new.txt"), &big).unwrap();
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
    assert!(text(&after).contains("TODO 19999"));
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
    let flag = format!("--remote-result-cache={uri}");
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
