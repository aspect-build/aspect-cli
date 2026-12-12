//! Bazel's credential helper (`aspect get`), run as Bazel runs it: a process
//! per request, several at once.
//!
//! Every helper of a CI job shares one lookup of its API token: the Buildkite
//! secret store is read, and the token exchanged, once. And a helper ends with
//! an error that names the step that ran out, at its deadline a second short of
//! Bazel's `--credential_helper_timeout` (10s by default, or what
//! `ASPECT_CREDENTIAL_HELPER_TIMEOUT` says it is), whichever step stalls: the
//! secret store, the credential store, or a renewal at a provider that stopped
//! answering.
//!
//! Each runs against a deployment `acme` of its own, whose issuer is a
//! loopback server, with `HOME`, the temp dir and the credential store in a
//! fresh directory, and a fake `buildkite-agent` on `PATH`.

#![cfg(unix)]

mod common;

use std::io::{Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::base_env;

/// The helper's deadline under Bazel's default `--credential_helper_timeout`
/// of 10s, from the start of its process.
const DEADLINE: Duration = Duration::from_secs(9);

/// What a helper that ran out of time may take beyond its deadline, measured
/// from its spawn: starting the process, writing the request, and the test's
/// polling for its exit, on a loaded machine.
const OVERRUN: Duration = Duration::from_secs(3);

/// The longest a test waits for a helper before killing it and failing, so a
/// helper that misses its deadline fails the test rather than hanging it.
const LIMIT: Duration = Duration::from_secs(20);

/// The variable that tells the helper Bazel's `--credential_helper_timeout`.
const TIMEOUT_ENV: &str = "ASPECT_CREDENTIAL_HELPER_TIMEOUT";

/// The request Bazel sends for the deployment's cache.
const REQUEST: &[u8] = br#"{"uri":"https://cache.acme.test/"}"#;

/// A fresh directory for one test: `HOME` with the deployment's config, the
/// temp dir, the credential store's file and the fake agent's `bin`.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    /// One whose deployment `acme` has its issuer at `issuer`.
    fn new(issuer: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let aspect = dir.path().join("home/.aspect");
        std::fs::create_dir_all(&aspect).expect("home");
        let config = serde_json::json!({ "deployments": [{
            "name": "acme",
            "issuer": issuer,
            "client_id": "cli",
            "hosts": ["cache.acme.test"],
        }]});
        std::fs::write(aspect.join("config.json"), config.to_string()).expect("config");
        for sub in ["tmp", "bin"] {
            std::fs::create_dir(dir.path().join(sub)).expect("dir");
        }
        let fixture = Fixture { dir };
        warm_cli(&fixture);
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A fake `buildkite-agent` on the helpers' `PATH`, running the shell
    /// `body`. Run once first to no effect: the first run of a new executable
    /// can wait on the system's security assessment (macOS). That run is tried
    /// again while it fails with `ETXTBSY` (Linux): a helper another test forks
    /// while this one writes the agent holds it open for writing until it
    /// execs.
    fn agent(&self, body: &str) {
        let agent = self.path("bin/buildkite-agent");
        let script = format!("#!/bin/sh\n[ \"$1\" = warm ] && exit 0\n{body}\n");
        std::fs::write(&agent, script).expect("fake agent");
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        for _ in 0..50 {
            match Command::new(&agent).arg("warm").status() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                warmed => {
                    assert!(warmed.expect("run the fake agent").success());
                    return;
                }
            }
        }
        panic!("the fake agent stayed busy");
    }

    /// `aspect get` in this fixture, in Buildkite job `job` when given.
    fn helper(&self, job: Option<&str>) -> Command {
        let mut cmd = common::aspect_command();
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        cmd.arg("get")
            .current_dir(self.dir.path())
            .env_clear()
            .envs(base_env())
            .env("HOME", self.path("home"))
            .env("TMPDIR", self.path("tmp"))
            .env("PATH", path)
            .env("ASPECT_CREDENTIALS_FILE", self.path("credentials.json"))
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(job) = job {
            cmd.env("BUILDKITE_AGENT_ACCESS_TOKEN", "agent-token")
                .env("BUILDKITE_JOB_ID", job);
        }
        cmd
    }
}

/// Run the CLI once, to no effect, before any test times it: the first
/// launch from a test process can wait seconds on the system's security
/// assessment (macOS), which a test would count against the helper. Run in
/// `fixture` with an empty request, which names no deployment, so it reads
/// nothing of the host's and sends nothing.
fn warm_cli(fixture: &Fixture) {
    static WARM: std::sync::Once = std::sync::Once::new();
    WARM.call_once(|| {
        let warmed = fixture
            .helper(None)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        assert!(warmed.expect("run aspect get").success());
    });
}

/// Start `cmd` and send it Bazel's request.
fn start(mut cmd: Command) -> Child {
    let mut child = cmd.spawn().expect("spawn aspect get");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(REQUEST)
        .expect("write the request");
    child
}

/// Wait for `child`, killing it and failing the test if it is still running
/// after [`LIMIT`]. Returns its output and how long it ran.
fn finish(mut child: Child, started: Instant) -> (Output, Duration) {
    let limit = LIMIT;
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for aspect get") {
            break status;
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("aspect get did not end within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let elapsed = started.elapsed();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    (
        Output {
            status,
            stdout,
            stderr,
        },
        elapsed,
    )
}

/// Run one helper to its end.
fn run(cmd: Command) -> (Output, Duration) {
    let started = Instant::now();
    finish(start(cmd), started)
}

/// Assert the helper failed, as Bazel sees it, with an error containing
/// `says`, at its `deadline`: not before, since its deadline counts from its
/// own start, after its spawn, and not long after ([`OVERRUN`]).
fn assert_ran_out(output: &Output, elapsed: Duration, says: &str, deadline: Duration) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the helper succeeded:\n{stderr}");
    assert!(stderr.contains(says), "{stderr}");
    assert!(
        elapsed >= deadline && elapsed < deadline + OVERRUN,
        "took {elapsed:?}:\n{stderr}"
    );
}

/// A JWT with the payload `claims`; only its payload is read.
fn jwt(claims: &str) -> String {
    format!("e30.{}.sig", base64url(claims.as_bytes()))
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A loopback issuer that answers every request with a fresh API-token
/// exchange, counting them. Runs until the test process ends.
fn exchanging_issuer() -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted = exchanges.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            read_request(&mut stream);
            let n = counted.fetch_add(1, Ordering::SeqCst);
            let token = jwt(&format!(r#"{{"jti":"{n}","exp":{}}}"#, now() + 3600));
            let body = format!(r#"{{"accessToken":"{token}"}}"#);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, exchanges)
}

/// A loopback issuer that accepts connections and never answers, holding
/// them open until the test process ends.
fn stalled_issuer() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let held: Vec<_> = listener.incoming().collect();
        drop(held);
    });
    url
}

/// Read one request's headers and body off `stream`.
fn read_request(stream: &mut std::net::TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let Ok(read) = stream.read(&mut chunk) else {
            return;
        };
        if read == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buf).to_lowercase();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + length {
                return;
            }
        }
    }
}

/// The `Authorization` header a successful helper answered with.
fn bearer(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    response["headers"]["Authorization"][0]
        .as_str()
        .expect("a bearer")
        .to_string()
}

/// How many times the fake agent counting into `count` has run.
fn runs(count: &Path) -> usize {
    std::fs::read_to_string(count)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

/// The helpers Bazel starts together in one job read the secret store and
/// exchange the token once; a helper of the next job does both again.
#[test]
fn parallel_helpers_of_a_job_share_one_api_token_lookup() {
    let (issuer, exchanges) = exchanging_issuer();
    let fixture = Fixture::new(&issuer);
    let count = fixture.path("count");
    fixture.agent(&format!(
        "[ \"$*\" = 'secret get ASPECT_API_TOKEN_ACME' ] || exit 1\n\
         echo run >> '{}'\necho client-id:job-secret",
        count.display()
    ));

    let started = Instant::now();
    let helpers: Vec<Child> = (0..6)
        .map(|_| start(fixture.helper(Some("job-1"))))
        .collect();
    let bearers: Vec<String> = helpers
        .into_iter()
        .map(|child| bearer(&finish(child, started).0))
        .collect();

    assert!(bearers.iter().all(|b| b == &bearers[0]), "{bearers:?}");
    assert_eq!(runs(&count), 1, "the secret store is read once");
    assert_eq!(exchanges.load(Ordering::SeqCst), 1, "one exchange");

    let next_job = bearer(&run(fixture.helper(Some("job-2"))).0);
    assert_ne!(next_job, bearers[0]);
    assert_eq!(runs(&count), 2);
    assert_eq!(exchanges.load(Ordering::SeqCst), 2);
}

/// A secret store that fails other than for a secret not defined (the
/// agent's API unavailable, say) fails only the helper that read it: the
/// next helper of the job reads it again and gets the token.
#[test]
fn a_failed_secret_store_read_is_not_shared_with_the_job() {
    let (issuer, exchanges) = exchanging_issuer();
    let fixture = Fixture::new(&issuer);
    let count = fixture.path("count");
    fixture.agent(&format!(
        "echo run >> '{count}'\n\
         if [ \"$(grep -c . '{count}')\" -eq 1 ]; then\n\
         echo 'buildkite-agent: fatal: GET https://agent.buildkite.com/v3/jobs/j/secrets: \
         503 Service Unavailable' >&2\nexit 1\nfi\n\
         echo client-id:job-secret",
        count = count.display()
    ));

    let (failed, _) = run(fixture.helper(Some("job-1")));
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("not logged in"),
        "{}",
        String::from_utf8_lossy(&failed.stderr)
    );

    bearer(&run(fixture.helper(Some("job-1"))).0);
    assert_eq!(runs(&count), 2, "the secret store is read again");
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
}

/// A secret-store read that never returns is killed, and the helper fails
/// saying so, before Bazel would kill it.
#[test]
fn a_helper_whose_secret_store_read_hangs_fails_before_bazel_kills_it() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let pid_file = fixture.path("agent.pid");
    fixture.agent(&format!(
        "echo $$ > '{}'\nexec sleep 60",
        pid_file.display()
    ));

    let (output, elapsed) = run(fixture.helper(Some("job-hangs")));

    assert_ran_out(
        &output,
        elapsed,
        "reading ASPECT_API_TOKEN_ACME from the Buildkite secret store did not finish within ",
        DEADLINE,
    );
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("the agent ran")
        .trim()
        .parse()
        .unwrap();
    // SAFETY: signal 0 only checks whether the process exists.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!alive, "the agent is still running");
}

/// A credential store whose read never returns (a FIFO no one writes, as a
/// keychain waiting on a dialog does) fails the helper before Bazel would
/// kill it.
#[test]
fn a_helper_whose_credential_store_read_blocks_fails_before_bazel_kills_it() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let fifo = std::ffi::CString::new(fixture.path("credentials.json").into_os_string().into_vec())
        .unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

    let (output, elapsed) = run(fixture.helper(None));

    assert_ran_out(
        &output,
        elapsed,
        "reading the stored credential did not finish within ",
        DEADLINE,
    );
}

/// A renewal at a provider that stopped answering ends at the helper's
/// deadline, taken when it started, with the renewal's own error.
#[test]
fn a_helper_renewing_at_a_stalled_provider_fails_before_bazel_kills_it() {
    let issuer = stalled_issuer();
    let fixture = Fixture::new(&issuer);
    let expired = serde_json::json!({ "default": { "acme": {
        "access_token": jwt(r#"{"exp":1}"#),
        "refresh_token": "refresh-token",
        "email": "",
        "name": "",
        "tenant_id": "",
        "auth_domain": issuer,
        "auth_client_id": "cli",
    }}});
    std::fs::write(fixture.path("credentials.json"), expired.to_string()).unwrap();

    let (output, elapsed) = run(fixture.helper(None));

    let said = "ran out of time: it did not finish within ";
    assert_ran_out(&output, elapsed, said, DEADLINE);
    let had = reported_seconds(&output, said);
    assert!(had > 5.0 && had <= 9.0, "had {had}s");
}

/// The time in seconds that the helper's error says after `said`, as in
/// `within 8.95s`.
fn reported_seconds(output: &Output, said: &str) -> f64 {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let at = stderr.find(said).unwrap_or_else(|| panic!("{stderr}")) + said.len();
    stderr[at..]
        .split_once('s')
        .and_then(|(time, _)| time.parse().ok())
        .unwrap_or_else(|| panic!("not a time in seconds: {stderr}"))
}

/// A renewal that runs out of time names the time it had, not the whole
/// deadline's: here a secret store that fails after 2s (the agent's API
/// unavailable) leaves it 7s at most.
#[test]
fn a_renewal_after_a_slow_step_names_the_time_it_had() {
    let issuer = stalled_issuer();
    let fixture = Fixture::new(&issuer);
    fixture.agent(
        "sleep 2\n\
         echo 'buildkite-agent: fatal: GET https://agent.buildkite.com/v3/jobs/j/secrets: \
         503 Service Unavailable' >&2\nexit 1",
    );
    let expired = serde_json::json!({ "default": { "acme": {
        "access_token": jwt(r#"{"exp":1}"#),
        "refresh_token": "refresh-token",
        "email": "",
        "name": "",
        "tenant_id": "",
        "auth_domain": issuer,
        "auth_client_id": "cli",
    }}});
    std::fs::write(fixture.path("credentials.json"), expired.to_string()).unwrap();

    let (output, elapsed) = run(fixture.helper(Some("job-slow-store")));

    let said = "ran out of time: it did not finish within ";
    assert_ran_out(&output, elapsed, said, DEADLINE);
    let had = reported_seconds(&output, said);
    assert!(had > 3.0 && had <= 7.0, "had {had}s");
}

/// `ASPECT_CREDENTIAL_HELPER_TIMEOUT` sets the helper's deadline to a second
/// short of it: a secret store that answers after 4s fails a helper told
/// Bazel waits 3s, at its 2s deadline, and is waited for by one told 12s.
/// Each side has seconds to spare, so neither turns on how fast a loaded
/// machine starts the helper or schedules its wait.
#[test]
fn a_helper_ends_by_the_timeout_it_is_told() {
    let (issuer, exchanges) = exchanging_issuer();
    let fixture = Fixture::new(&issuer);
    fixture.agent("sleep 4\necho client-id:slow-secret");

    let (output, elapsed) = run({
        let mut helper = fixture.helper(Some("job-short"));
        helper.env(TIMEOUT_ENV, "3");
        helper
    });
    assert_ran_out(
        &output,
        elapsed,
        "reading ASPECT_API_TOKEN_ACME from the Buildkite secret store did not finish within ",
        Duration::from_secs(2),
    );

    let mut helper = fixture.helper(Some("job-long"));
    helper.env(TIMEOUT_ENV, "12");
    bearer(&run(helper).0);
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
}

/// A value of `ASPECT_CREDENTIAL_HELPER_TIMEOUT` that is not whole seconds
/// fails the helper with an error naming the variable.
#[test]
fn a_helper_told_an_invalid_timeout_fails_naming_it() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let mut helper = fixture.helper(None);
    helper.env(TIMEOUT_ENV, "30s");

    let (output, _) = run(helper);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the helper succeeded:\n{stderr}");
    assert!(
        stderr.contains(
            "ASPECT_CREDENTIAL_HELPER_TIMEOUT=\"30s\": expected Bazel's \
             --credential_helper_timeout in whole seconds"
        ),
        "{stderr}"
    );
}
