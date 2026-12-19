//! The Bazel flags `aspect lint` asks for on a GitLab merge request, driven
//! end to end against basil.
//!
//! GitLab lint comments post fixes as suggestions, so a run that can post
//! asks Bazel for rules_lint's patches. One that can't (no credentials) must
//! not: the fix flag names a rules_lint label that a repository's rules_lint
//! may not have, and Bazel fails the build on it. Every run also passes the
//! download regex for rules_lint outputs bare, beside the user's own, and it
//! matches rules_lint's output names only. basil's argv record shows the
//! flags; a fake GitLab API on a local port answers the credentialed run.

#![cfg(unix)]

mod common;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};

use common::{base_env, basil_bin};

const PATCH_GROUP: &str = "--output_groups=rules_lint_patch";
const FIX_FLAG: &str = "--@aspect_rules_lint//lint:fix";

/// Serves a GitLab API on 127.0.0.1 until the test ends: the MR's changes
/// carry `diff_refs`, any other GET is an empty list and anything else an
/// empty object. Returns the API base.
fn fake_gitlab() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/api/v4", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0; length];
            let _ = reader.read_exact(&mut body);
            let body = if request_line.contains("/merge_requests/1/changes") {
                r#"{"diff_refs": {"base_sha": "a", "start_sha": "a", "head_sha": "b"}, "changes": []}"#
            } else if request_line.starts_with("GET ") {
                "[]"
            } else {
                "{}"
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

struct Run {
    stderr: String,
    /// basil's argv record, one line per Bazel invocation.
    argv: String,
}

/// `aspect lint --strategy=hard <extra_args> //...` on GitLab merge request
/// 1, in a directory holding `MODULE.bazel` and `MODULE.aspect`, with
/// `extra_env`.
fn lint_on_a_merge_request(extra_args: &[&str], extra_env: &[(&str, &str)]) -> Run {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let repo = root.join("repo");
    for d in ["home", "tmp", "repo"] {
        std::fs::create_dir_all(root.join(d)).expect("mkdir");
    }
    std::fs::write(repo.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(repo.join("MODULE.aspect"), "").expect("MODULE.aspect");
    let argv_log = root.join("argv.log");

    // Stands in for the Bazel server: `bazel info server_pid` names it, and the
    // execution-log reader asks whether it is still alive.
    let mut daemon = Command::new("/bin/sleep")
        .arg("600")
        .spawn()
        .expect("spawning the daemon stand-in");

    let path = |rel: &str| root.join(rel).to_string_lossy().into_owned();
    let env: HashMap<String, String> = base_env();
    let out = common::aspect_command()
        .args(["lint", "--strategy=hard"])
        .args(extra_args)
        .arg("//...")
        .current_dir(&repo)
        .env_clear()
        .envs(env)
        .env("HOME", path("home"))
        .env("GIT_CEILING_DIRECTORIES", path(""))
        .env("CI", "true")
        .env("GITLAB_CI", "true")
        .env("CI_MERGE_REQUEST_IID", "1")
        .env("CI_PROJECT_PATH", "fixture/repo")
        .env("CI_COMMIT_SHA", "head")
        .envs(extra_env.iter().copied())
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_SERVER_PID", daemon.id().to_string())
        .env("BASIL_ARGV_LOG", &argv_log)
        .env("TMPDIR", path("tmp"))
        .env("ASPECT_CREDENTIALS_FILE", path("home/credentials.json"))
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn aspect-cli");
    let _ = daemon.kill();
    let _ = daemon.wait();

    Run {
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        argv: std::fs::read_to_string(&argv_log).unwrap_or_default(),
    }
}

/// `line` without its SGR (colour and weight) escapes.
fn without_sgr(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(start) = rest.find("\x1b[") {
        out.push_str(&rest[..start]);
        match rest[start..].find('m') {
            Some(end) => rest = &rest[start + end + 1..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Whether the parsed-rc disclosure shows `flag` on a `client` line.
fn disclosed(run: &Run, flag: &str) -> bool {
    run.stderr.lines().any(|line| {
        let line = without_sgr(line);
        let mut words = line.split_whitespace();
        words.next() == Some("client") && words.any(|word| word == flag)
    })
}

/// The words of the run's `build` invocation.
fn build_flags(run: &Run) -> Vec<String> {
    let line = run
        .argv
        .lines()
        .find(|line| line.split_whitespace().any(|word| word == "build"))
        .unwrap_or_else(|| panic!("never built:\n{}\n{}", run.argv, run.stderr));
    line.split_whitespace().map(str::to_owned).collect()
}

#[test]
fn lint_passes_the_report_regex_and_user_download_flags_to_bazel() {
    let user_regex = "--remote_download_regex=.*custom-artifact.*";
    let download_outputs = "--remote_download_outputs=minimal";
    let run = lint_on_a_merge_request(&[user_regex, download_outputs], &[]);
    let flags = build_flags(&run);
    let regexes: Vec<_> = flags
        .iter()
        .map(String::as_str)
        .filter(|flag| flag.starts_with("--remote_download_regex="))
        .collect();
    assert_eq!(
        regexes,
        [
            "--remote_download_regex=.*[.]AspectRulesLint[^/]*",
            user_regex
        ],
        "{flags:?}\n{}",
        run.stderr
    );
    assert!(
        flags.iter().any(|flag| flag == download_outputs),
        "{flags:?}"
    );
}

/// The regex lint passes, anchored at both ends as Bazel matches it against an
/// output's whole exec path, takes every rules_lint output name and nothing
/// that merely has the marker in a directory name or without its dot.
#[test]
fn the_lint_download_regex_matches_only_rules_lint_outputs() {
    let run = lint_on_a_merge_request(&[], &[]);
    let flags = build_flags(&run);
    let pattern = flags
        .iter()
        .find_map(|flag| flag.strip_prefix("--remote_download_regex="))
        .unwrap_or_else(|| panic!("no download regex: {flags:?}"));
    let regex = regex::Regex::new(&format!("^(?:{pattern})$")).expect("valid regex");
    let bin = "bazel-out/k8-fastbuild/bin/pkg";
    for name in [
        "hello.AspectRulesLintRuff.report",
        "hello.AspectRulesLintRuff.report.exit_code",
        "hello.AspectRulesLintRuff.out",
        "hello.AspectRulesLintRuff.out.exit_code",
        "hello.AspectRulesLintRuff.patch",
        "x_rules_lint/src/a.py.AspectRulesLintClangTidy.patch",
    ] {
        let path = format!("{bin}/{name}");
        assert!(regex.is_match(&path), "{pattern} misses {path}");
    }
    for name in [
        "AspectRulesLintDir/other.txt",
        "x.AspectRulesLint/other.txt",
        "helloAspectRulesLintRuff.report",
    ] {
        let path = format!("{bin}/{name}");
        assert!(!regex.is_match(&path), "{pattern} matches {path}");
    }
}

#[test]
fn a_merge_request_without_credentials_asks_for_no_patches() {
    let run = lint_on_a_merge_request(&[], &[]);
    assert!(
        run.stderr
            .contains("GitLab lint comments: Authentication failed"),
        "{}",
        run.stderr
    );
    let flags = build_flags(&run);
    assert!(!flags.iter().any(|f| f == PATCH_GROUP), "{flags:?}");
    assert!(!flags.iter().any(|f| f == FIX_FLAG), "{flags:?}");
    assert!(
        disclosed(&run, "--output_groups=rules_lint_machine"),
        "{}",
        run.stderr
    );
    assert!(!disclosed(&run, PATCH_GROUP), "{}", run.stderr);
}

/// The credentials and API base of a run that can post, against a fake
/// GitLab API.
fn can_post(api: &str) -> [(&'static str, String); 2] {
    [
        ("ASPECT_GITLAB_TOKEN", "fixture-token".to_owned()),
        ("ASPECT_GITLAB_API_URL", api.to_owned()),
    ]
}

#[test]
fn a_merge_request_it_can_post_to_asks_for_patches() {
    let env = can_post(&fake_gitlab());
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let run = lint_on_a_merge_request(&[], &env);
    let flags = build_flags(&run);
    assert!(
        flags.iter().any(|f| f == PATCH_GROUP),
        "{flags:?}\n{}",
        run.stderr
    );
    assert!(
        flags.iter().any(|f| f == FIX_FLAG),
        "{flags:?}\n{}",
        run.stderr
    );
    assert!(disclosed(&run, PATCH_GROUP), "{}", run.stderr);
    assert!(disclosed(&run, FIX_FLAG), "{}", run.stderr);
}

#[test]
fn the_users_fix_flag_outranks_the_one_it_asks_for() {
    let env = can_post(&fake_gitlab());
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let user_fix = format!("{FIX_FLAG}=false");
    let run = lint_on_a_merge_request(&[&user_fix], &env);
    let flags = build_flags(&run);
    assert!(
        flags.iter().any(|f| f == PATCH_GROUP),
        "{flags:?}\n{}",
        run.stderr
    );
    let last_fix = flags.iter().rev().find(|f| f.starts_with(FIX_FLAG));
    assert_eq!(last_fix, Some(&user_fix), "{flags:?}\n{}", run.stderr);
}

#[test]
fn the_added_flags_stay_undisclosed_with_the_disclosure_off() {
    let env = can_post(&fake_gitlab());
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let run = lint_on_a_merge_request(&["--announce-bazel-rc=false"], &env);
    let flags = build_flags(&run);
    assert!(
        flags.iter().any(|f| f == PATCH_GROUP),
        "{flags:?}\n{}",
        run.stderr
    );
    assert!(!disclosed(&run, PATCH_GROUP), "{}", run.stderr);
    assert!(!disclosed(&run, FIX_FLAG), "{}", run.stderr);
}
