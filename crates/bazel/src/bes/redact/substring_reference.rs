//! The shown and stream redaction `crates/bazel/src/bes/redact.rs` had at
//! commit 49a3c7d11 (lines 37-782), copied as the reference the
//! differential tests in `redact.rs` hold the current rules to: they hide
//! at least what this does. Test-only. Copied literally but for the
//! commit keys the current rules show ([`super::NOT_SECRET_KEYS`]), each
//! change marked `NOT_SECRET_KEYS:`:
//!
//! - `secret_name` is false for one of those keys;
//! - `hide_secret_setting` hides nothing of a setting so named, and reads
//!   neither the inner setting's name nor the first word of a value whose
//!   inner setting is so named.
#![allow(dead_code, clippy::all)]

use axl_proto::build_event_stream::BuildEvent;
use axl_proto::build_event_stream::build_event::Payload;
use axl_proto::command_line::command_line_section::SectionType;
use axl_proto::command_line::{CommandLine, Option as CmdOption};
use std::borrow::Cow;

pub const REDACTED: &str = "<REDACTED>";

/// Bazel flag names whose values carry gRPC/HTTP headers — always redacted
/// since headers routinely carry bearer tokens, API keys, cookies, etc.
const HEADER_OPTION_NAMES: &[&str] = &[
    "remote_header",
    "remote_cache_header",
    "remote_exec_header",
    "remote_downloader_header",
    "bes_header",
];

/// Bazel flag names of the `--foo=KEY=VALUE` env-passthrough form. The VALUE
/// portion is redacted unless the KEY matches the ALLOW_ENV allowlist.
const ENV_VAR_OPTION_NAMES: &[&str] = &[
    "action_env",
    "client_env",
    "host_action_env",
    "repo_env",
    "test_env",
];

/// Env var names whose value is expected to be a git repository URL. The URL
/// itself is informative, but any user:password prefix gets scrubbed.
const KNOWN_GIT_REPO_URL_KEYS: &[&str] = &[
    "REPO_URL",
    "GIT_URL",
    "TRAVIS_REPO_SLUG",
    "BUILDKITE_REPO",
    "GIT_REPOSITORY_URL",
    "CIRCLE_REPOSITORY_URL",
    "GITHUB_REPOSITORY",
    "CI_REPOSITORY_URL",
];

/// Metadata key used by some CI runners to store the original command line
/// as a JSON-encoded list of strings. When present, we decode, redact each
/// flag, and re-encode — otherwise any secrets nested inside
/// (`--remote_header=...`, `--action_env=TOKEN=...`) slip through on the
/// BuildMetadata event untouched.
const EXPLICIT_COMMAND_LINE_KEY: &str = "EXPLICIT_COMMAND_LINE";

/// Curated CI/VCS identifiers that are publicly safe to surface (commit SHA,
/// branch, PR number, run ID, repo URL — the kind of info that typically ends
/// up in the commit message or CI job name anyway). Values of env vars we
/// don't recognize are redacted by default.
const DEFAULT_ALLOW_ENV: &[&str] = &[
    // Who ran the build.
    "USER",
    "GITHUB_ACTOR",
    "BUILDKITE_BUILD_CREATOR",
    "GITLAB_USER_NAME",
    "CIRCLE_USERNAME",
    // Repo URLs (stripped of credentials separately).
    "GITHUB_REPOSITORY",
    "BUILDKITE_REPO",
    "TRAVIS_REPO_SLUG",
    "GIT_URL",
    "GIT_REPOSITORY_URL",
    "CI_REPOSITORY_URL",
    "REPO_URL",
    "CIRCLE_REPOSITORY_URL",
    // Commit SHAs.
    "GITHUB_SHA",
    "CIRCLE_SHA1",
    "BUILDKITE_COMMIT",
    "TRAVIS_COMMIT",
    "BITRISE_GIT_COMMIT",
    "GIT_COMMIT",
    "VOLATILE_GIT_COMMIT",
    "CI_COMMIT_SHA",
    "COMMIT_SHA",
    // Run identifiers.
    "GITHUB_RUN_ID",
    "BUILDKITE_BUILD_URL",
    "BUILDKITE_JOB_ID",
    // Branches / refs.
    "GITHUB_HEAD_REF",
    "GITHUB_REF",
    "CIRCLE_BRANCH",
    "BUILDKITE_BRANCH",
    "TRAVIS_BRANCH",
    "BITRISE_GIT_BRANCH",
    "GIT_BRANCH",
    "CI_COMMIT_BRANCH",
    "CI_MERGE_REQUEST_SOURCE_BRANCH_NAME",
    // Generic CI flags.
    "CI",
    "CI_RUNNER",
];

/// Values that are always safe to surface regardless of allowlist: no-op
/// markers and booleans that never carry secrets.
const SAFE_ENV_VALUES: &[&str] = &[
    "", "0", "1", "true", "false", "True", "False", "TRUE", "FALSE",
];

/// Case-insensitive glob match with `*` and `?` support. Iterative with
/// backtracking — no regex dependency. Matches the AXL `_glob_match`
/// semantics so a pattern that works in AXL works here too.
fn glob_match(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.to_lowercase().chars().collect();
    let nm: Vec<char> = name.to_lowercase().chars().collect();
    let mut pi = 0usize;
    let mut ni = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ni = 0usize;
    loop {
        if ni < nm.len() && pi < pat.len() && (pat[pi] == '?' || pat[pi] == nm[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ni = ni;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ni += 1;
            ni = star_ni;
        } else {
            return false;
        }
        if ni >= nm.len() {
            // Eat any trailing '*'s in the pattern.
            while pi < pat.len() && pat[pi] == '*' {
                pi += 1;
            }
            return pi == pat.len();
        }
    }
}

/// True if `name` matches any allowlist entry (exact or glob).
fn is_allowed_env(name: &str, allow_env: &[&str]) -> bool {
    allow_env.iter().any(|pat| {
        if pat.contains('*') || pat.contains('?') {
            glob_match(pat, name)
        } else {
            pat.eq_ignore_ascii_case(name)
        }
    })
}

/// Extract the user's `--build_metadata=ALLOW_ENV=...` patterns from any flag
/// string that looks like `--build_metadata=ALLOW_ENV=A,B,C_*`, bare or wrapped in a
/// `--default_override`. Case-insensitive on the key portion because Bazel
/// preserves user casing.
fn parse_allow_env_flag(flag: &str) -> Option<Vec<String>> {
    let flag = crate::rc::override_payload(flag).unwrap_or(flag);
    let rest = flag.strip_prefix("--build_metadata=")?;
    let (key, value) = rest.split_once('=')?;
    if !key.eq_ignore_ascii_case("ALLOW_ENV") {
        return None;
    }
    Some(
        value
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    )
}

/// Walk an iterator of flag strings and return every ALLOW_ENV pattern the
/// user supplied (later --build_metadata=ALLOW_ENV=... flags accumulate rather
/// than replace, matching Bazel's own repeated-flag semantics).
fn collect_allow_env<'a>(flags: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    for f in flags {
        if let Some(v) = parse_allow_env_flag(f) {
            out.extend(v);
        }
    }
    out
}

/// Build the effective allowlist for a single event: default + user-provided.
/// The resulting Vec is owned but short-lived (one allocation per redacted
/// event; typically ~1-2 user patterns on top of the default set).
fn effective_allow_env<'a>(user_patterns: &'a [String]) -> Vec<&'a str> {
    let mut out: Vec<&str> = DEFAULT_ALLOW_ENV.to_vec();
    out.extend(user_patterns.iter().map(|s| s.as_str()));
    out
}

/// Rewrite `event` in place with credentials/secrets redacted. Returns true
/// if any field was modified (caller can skip re-encode on false).
///
/// Only a small set of event payload types carry sensitive values, so the
/// common case is a cheap payload-kind check that returns false immediately.
pub fn redact_event(event: &mut BuildEvent) -> bool {
    let Some(payload) = event.payload.as_mut() else {
        return false;
    };
    match payload {
        Payload::Started(started) => {
            // options_description is a free-form shell-style summary of non-
            // default options, including quoted values with embedded spaces
            // (`--repo_env='JAVA_HOME=../bazel_tools/jdk'`). Token-level
            // redaction here would need a real shell-quote-aware tokenizer,
            // which is brittle and error-prone — a miss leaks a secret.
            //
            // StructuredCommandLine and OptionsParsed carry the same flags in
            // structured form, which we do redact precisely. No consumer in
            // this codebase reads options_description, so clearing it is the
            // simplest safe choice.
            if started.options_description.is_empty() {
                false
            } else {
                started.options_description = String::new();
                true
            }
        }
        Payload::UnstructuredCommandLine(ucl) => {
            let user_patterns = collect_allow_env(ucl.args.iter().map(|s| s.as_str()));
            let allow_env = effective_allow_env(&user_patterns);
            redact_string_vec(&mut ucl.args, &allow_env)
        }
        Payload::StructuredCommandLine(cl) => {
            let user_patterns = collect_allow_env_from_command_line(cl);
            let allow_env = effective_allow_env(&user_patterns);
            redact_command_line(cl, &allow_env)
        }
        Payload::OptionsParsed(op) => {
            // ALLOW_ENV can appear in any of the four lists; collect from all.
            let user_patterns: Vec<String> = {
                let mut v = collect_allow_env(op.startup_options.iter().map(|s| s.as_str()));
                v.extend(collect_allow_env(
                    op.explicit_startup_options.iter().map(|s| s.as_str()),
                ));
                v.extend(collect_allow_env(op.cmd_line.iter().map(|s| s.as_str())));
                v.extend(collect_allow_env(
                    op.explicit_cmd_line.iter().map(|s| s.as_str()),
                ));
                v
            };
            let allow_env = effective_allow_env(&user_patterns);
            let a = redact_string_vec(&mut op.startup_options, &allow_env);
            let b = redact_string_vec(&mut op.explicit_startup_options, &allow_env);
            let c = redact_string_vec(&mut op.cmd_line, &allow_env);
            let d = redact_string_vec(&mut op.explicit_cmd_line, &allow_env);
            a || b || c || d
        }
        Payload::WorkspaceStatus(ws) => {
            // Workspace status is user-provided via the workspace_status_command.
            // Keys (usually BUILD_*, STABLE_*) aren't secrets; values typically
            // carry git info. Strip URL credentials but leave values intact —
            // redacting them entirely would break the Aspect Web UI which reads
            // these for display.
            let mut modified = false;
            for item in ws.item.iter_mut() {
                if let Cow::Owned(s) = strip_url_creds(&item.value) {
                    item.value = s;
                    modified = true;
                }
            }
            modified
        }
        Payload::BuildMetadata(bm) => {
            // User-provided --build_metadata=KEY=VALUE entries. Two passes:
            //
            //   1. Only scrub URL creds from keys known to carry git URLs.
            //      Doing it unconditionally risks false positives on arbitrary
            //      metadata values that happen to contain `://...@`.
            //   2. Special-case EXPLICIT_COMMAND_LINE: some CI runners stuff
            //      the original command line into metadata as a JSON-encoded
            //      list of strings. Decode, redact each flag, re-encode —
            //      otherwise nested secrets (--remote_header=, --action_env=)
            //      slip through untouched.
            //
            // Users who put a bare secret in `--build_metadata=X=secret`
            // accepted that risk by passing it explicitly; we don't have
            // enough signal to redact arbitrary values.
            let mut modified = false;
            for key in KNOWN_GIT_REPO_URL_KEYS {
                if let Some(value) = bm.metadata.get_mut(*key) {
                    if let Cow::Owned(s) = strip_url_creds(value) {
                        *value = s;
                        modified = true;
                    }
                }
            }
            if let Some(raw) = bm.metadata.get_mut(EXPLICIT_COMMAND_LINE_KEY) {
                // Parse ALLOW_ENV from the embedded command line first so user
                // overrides apply to this payload (same self-describing pattern
                // as the command-line events).
                if let Ok(mut tokens) = serde_json::from_str::<Vec<String>>(raw) {
                    let user_patterns = collect_allow_env(tokens.iter().map(|s| s.as_str()));
                    let allow_env = effective_allow_env(&user_patterns);
                    let mut tokens_modified = false;
                    for t in tokens.iter_mut() {
                        if let Cow::Owned(new) = redact_flag(t, &allow_env) {
                            *t = new;
                            tokens_modified = true;
                        }
                    }
                    if tokens_modified {
                        if let Ok(encoded) = serde_json::to_string(&tokens) {
                            *raw = encoded;
                            modified = true;
                        }
                    }
                }
            }
            modified
        }
        _ => false,
    }
}

/// Extract ALLOW_ENV patterns from a structured command line by walking the
/// `--build_metadata` options nested inside OptionList sections.
fn collect_allow_env_from_command_line(cl: &CommandLine) -> Vec<String> {
    let mut out = Vec::new();
    for section in &cl.sections {
        let Some(section_type) = section.section_type.as_ref() else {
            continue;
        };
        match section_type {
            SectionType::ChunkList(cl) => {
                out.extend(collect_allow_env(cl.chunk.iter().map(|s| s.as_str())));
            }
            SectionType::OptionList(ol) => {
                for opt in &ol.option {
                    if let Some(v) = parse_allow_env_flag(&opt.combined_form) {
                        out.extend(v);
                    }
                    // Also check option_name/option_value in case combined_form
                    // is empty (e.g. canonical form).
                    if opt.option_name.eq_ignore_ascii_case("build_metadata") {
                        if let Some((key, val)) = opt.option_value.split_once('=') {
                            if key.eq_ignore_ascii_case("ALLOW_ENV") {
                                out.extend(
                                    val.split(',')
                                        .map(|s| s.trim().to_string())
                                        .filter(|s| !s.is_empty()),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn redact_string_vec(v: &mut Vec<String>, allow_env: &[&str]) -> bool {
    let mut modified = false;
    for s in v.iter_mut() {
        if let Cow::Owned(new) = redact_flag(s, allow_env) {
            *s = new;
            modified = true;
        }
    }
    modified
}

fn redact_command_line(cl: &mut CommandLine, allow_env: &[&str]) -> bool {
    let mut modified = false;
    for section in cl.sections.iter_mut() {
        let Some(section_type) = section.section_type.as_mut() else {
            continue;
        };
        match section_type {
            SectionType::ChunkList(cl) => {
                if redact_string_vec(&mut cl.chunk, allow_env) {
                    modified = true;
                }
            }
            SectionType::OptionList(ol) => {
                for opt in ol.option.iter_mut() {
                    if redact_option(opt, allow_env) {
                        modified = true;
                    }
                }
            }
        }
    }
    modified
}

fn redact_option(opt: &mut CmdOption, allow_env: &[&str]) -> bool {
    let name = opt.option_name.as_str();
    let new_value = redact_option_value(name, &opt.option_value, allow_env);
    let new_combined = redact_flag(&opt.combined_form, allow_env);

    let mut modified = false;
    if let Cow::Owned(s) = new_value {
        opt.option_value = s;
        modified = true;
    }
    if let Cow::Owned(s) = new_combined {
        opt.combined_form = s;
        modified = true;
    }
    modified
}

/// Redact a whole command-line arg list for safe display, returning each arg
/// scrubbed by [`redact_flag`]. The `ALLOW_ENV` allowlist is collected from the
/// same args (`--build_metadata=ALLOW_ENV=…`), so callers needn't thread it.
///
/// Use when echoing a bazel command to a log (e.g. `--announce-bazel-command`)
/// — it applies the same header / env-var / URL-credential rules the BES sink
/// redaction uses, from one source of truth.
///
/// A header or env-passthrough flag with no `=` takes the next argument as
/// its value, which is redacted as that flag's would be.
pub fn redact_command_args<'a>(args: impl IntoIterator<Item = &'a str> + Clone) -> Vec<String> {
    let user_patterns = collect_allow_env(args.clone());
    let allow_env = effective_allow_env(&user_patterns);
    let mut takes_value: Option<&str> = None;
    args.into_iter()
        .map(|a| {
            if let Some(name) = takes_value.take() {
                return redact_option_value(name, a, &allow_env).into_owned();
            }
            if let Some(name) = a.strip_prefix("--")
                && (HEADER_OPTION_NAMES.contains(&name) || ENV_VAR_OPTION_NAMES.contains(&name))
            {
                takes_value = Some(name);
            }
            redact_flag(a, &allow_env).into_owned()
        })
        .collect()
}

/// Words that mark a setting's name as one whose value may be a secret,
/// matched lowercased as substrings.
const SECRET_WORDS: &[&str] = &[
    "header",
    "token",
    "password",
    "passwd",
    "pwd",
    "secret",
    "credential",
    "auth",
    "key",
    "cookie",
    "session",
];

/// Whether a flag's or a setting's `name` reads as one that may hold a
/// secret (`SECRET_WORDS`).
fn secret_name(name: &str) -> bool {
    // NOT_SECRET_KEYS: never a secret's name.
    if super::NOT_SECRET_KEYS.contains(&name) {
        return false;
    }
    let lower = name.to_lowercase();
    SECRET_WORDS.iter().any(|w| lower.contains(w))
}

/// [`redact_command_args`] for a screen that shows the args, which also
/// hides what a setting named like a secret (`SECRET_WORDS`) holds,
/// whatever flag carries it (`hide_secret_setting`): `--client_secret=x`,
/// `--define=API_TOKEN=x`, `--test_arg=--password=x`, `--copt=-DKEY=x`,
/// `--test_arg=--token x`, and a positional `API_TOKEN=x` (a workspace
/// status or build metadata entry, given as `key=value`). A flag whose value
/// is a secret-named flag with none of its own (`--test_arg=--password`)
/// hides the next arg's value when that is the same flag again
/// (`--test_arg=hunter2`). A bare flag never takes the next arg: a boolean
/// one (`--google_default_credentials`) has none.
pub fn redact_shown_args<'a>(args: impl IntoIterator<Item = &'a str> + Clone) -> Vec<String> {
    let user_patterns = collect_allow_env(args.clone());
    let allow_env = effective_allow_env(&user_patterns);
    let mut owner: Option<String> = None;
    redact_command_args(args)
        .into_iter()
        .map(|arg| {
            let (name, value) = arg.split_once('=').unwrap_or((&arg, ""));
            if let Some(o) = owner.take()
                && arg.contains('=')
                && name == o
            {
                return format!("{name}={REDACTED}");
            }
            if arg.contains('=')
                && !value.contains(['=', ' '])
                && value.starts_with('-')
                && secret_name(value)
            {
                owner = Some(name.to_string());
            }
            hide_secret_setting(&arg, &allow_env).into_owned()
        })
        .collect()
}

/// `arg`, a `name=value` flag or setting, with what a secret-named setting
/// in it holds hidden: its whole value when `name` reads as a secret's;
/// else, when its value is a setting (`API_TOKEN=x`, `--password=x`,
/// `-DKEY=x`) or a flag and its value (`--token x`) whose name reads as
/// one, that setting's value. A header flag keeps the name [`redact_flag`]
/// leaves it, and a flag whose name ends in `_env` takes the
/// env-passthrough rule, `allow_env` included, but for a variable whose
/// name reads as a secret's, hidden whatever `allow_env` lets through; a
/// `--default_override`'s option is hidden as itself; a URL is never read
/// as a name.
fn hide_secret_setting<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    if let Some(payload) = crate::rc::override_payload(arg) {
        let wrapper = &arg[..arg.len() - payload.len()];
        return match hide_secret_setting(payload, allow_env) {
            Cow::Owned(hidden) => Cow::Owned(format!("{wrapper}{hidden}")),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        };
    }
    let Some((name, value)) = arg.split_once('=') else {
        return Cow::Borrowed(arg);
    };
    // NOT_SECRET_KEYS: a setting so named hides nothing.
    if super::NOT_SECRET_KEYS.contains(&name) {
        return Cow::Borrowed(arg);
    }
    let bare = name.strip_prefix("--").unwrap_or(name);
    if HEADER_OPTION_NAMES.contains(&bare) {
        return Cow::Borrowed(arg);
    }
    if name.starts_with("--") && name.to_lowercase().ends_with("_env") {
        if let Some((key, _)) = value.split_once('=')
            && secret_name(key)
        {
            return Cow::Owned(format!("{name}={key}={REDACTED}"));
        }
        return match redact_env_value(value, allow_env) {
            Cow::Owned(v) => Cow::Owned(format!("{name}={v}")),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        };
    }
    if secret_name(name) {
        return Cow::Owned(format!("{name}={REDACTED}"));
    }
    // NOT_SECRET_KEYS: a value whose inner setting is so named is not read.
    if let Some((inner, _)) = value.split_once('=')
        && super::NOT_SECRET_KEYS.contains(&inner)
    {
        return Cow::Borrowed(arg);
    }
    if let Some((inner, _)) = value.split_once('=')
        && !inner.contains("://")
        && secret_name(inner)
    {
        return Cow::Owned(format!("{name}={inner}={REDACTED}"));
    }
    if let Some((head, _)) = value.split_once(' ')
        && !head.contains("://")
        && secret_name(head)
    {
        return Cow::Owned(format!("{name}={head} {REDACTED}"));
    }
    Cow::Borrowed(arg)
}

/// Build a redactor closure that scrubs a single flag string via [`redact_flag`].
///
/// The `ALLOW_ENV` allowlist is collected once from `flags` (which should be
/// the full set the closure will be applied across, so inline
/// `--build_metadata=ALLOW_ENV=…` is honored). Use when flags are redacted
/// one at a time rather than as a list — e.g. the `--announce-bazel-rc`
/// disclosure, which renders each rc option individually.
pub fn redactor<'a>(flags: impl IntoIterator<Item = &'a str>) -> impl Fn(&str) -> String {
    let user_patterns = collect_allow_env(flags);
    move |flag: &str| {
        let allow_env = effective_allow_env(&user_patterns);
        redact_flag(flag, &allow_env).into_owned()
    }
}

/// Scrub a single flag string (`--name=value` / `--name value` / positional).
///
/// - Name-only flags (no `=`): leave untouched.
/// - `--header-like=VALUE`: redact entire VALUE.
/// - `--env-like=KEY=VALUE`: redact VALUE unless KEY is on `allow_env` or
///   is a known-safe literal; strip URL creds when KEY is a known git URL var.
/// - Other `--name=value`: strip URL creds from VALUE, or, when VALUE is a
///   flag itself (`--bazel-flag=--remote_header=…`), redact it as one.
/// - `--default_override=N:section=<option>`: `<option>` by the rules above,
///   since that is how the CLI restates rc-file entries.
pub fn redact_flag<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    if let Some(payload) = crate::rc::override_payload(arg) {
        let wrapper = &arg[..arg.len() - payload.len()];
        return match redact_flag(payload, allow_env) {
            Cow::Owned(redacted) => Cow::Owned(format!("{wrapper}{redacted}")),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        };
    }
    // Positional / non-flag: only URL-creds scrub.
    if !arg.starts_with("--") {
        return strip_url_creds(arg);
    }
    let Some(eq) = arg.find('=') else {
        // `--flag` with no value — nothing to redact.
        return Cow::Borrowed(arg);
    };
    let name = &arg[2..eq];
    let value = &arg[eq + 1..];

    if HEADER_OPTION_NAMES.contains(&name) {
        return Cow::Owned(format!("--{}={}", name, redact_header_value(value)));
    }
    if ENV_VAR_OPTION_NAMES.contains(&name) {
        let new_value = redact_env_value(value, allow_env);
        return match new_value {
            Cow::Owned(v) => Cow::Owned(format!("--{}={}", name, v)),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        };
    }
    // A flag carried as another's value is redacted as itself.
    if value.starts_with("--") {
        return match redact_flag(value, allow_env) {
            Cow::Owned(v) => Cow::Owned(format!("--{}={}", name, v)),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        };
    }
    // Other flags: strip URL creds from the value.
    match strip_url_creds(value) {
        Cow::Owned(v) => Cow::Owned(format!("--{}={}", name, v)),
        Cow::Borrowed(_) => Cow::Borrowed(arg),
    }
}

/// The raw value portion of a structured command-line option. Uses the same
/// rules as `redact_flag` but starting from the `option_value` directly; only a
/// `--default_override`, whose value wraps a whole option, is rebuilt into a
/// token and redacted as one.
fn redact_option_value<'a>(name: &str, value: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    if name == crate::rc::DEFAULT_OVERRIDE_OPTION {
        let token = format!("--{name}={value}");
        return match redact_flag(&token, allow_env) {
            Cow::Owned(redacted) => Cow::Owned(redacted[token.len() - value.len()..].to_owned()),
            Cow::Borrowed(_) => Cow::Borrowed(value),
        };
    }
    if HEADER_OPTION_NAMES.contains(&name) {
        return Cow::Owned(redact_header_value(value));
    }
    if ENV_VAR_OPTION_NAMES.contains(&name) {
        return redact_env_value(value, allow_env);
    }
    strip_url_creds(value)
}

/// For `KEY=VALUE` env-passthrough values: redact VALUE unless KEY is on the
/// allowlist, or the value is a known safe literal, or KEY is a known git-URL
/// var (in which case we just strip URL creds).
fn redact_env_value<'a>(value: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    let Some(eq) = value.find('=') else {
        // No KEY=VALUE shape — just strip URL creds from the whole thing.
        return strip_url_creds(value);
    };
    let key = &value[..eq];
    let val = &value[eq + 1..];

    if SAFE_ENV_VALUES.contains(&val) {
        return Cow::Borrowed(value);
    }
    if is_allowed_env(key, allow_env) {
        // Allowlisted — keep the value, but still scrub URL creds from it.
        return match strip_url_creds(val) {
            Cow::Owned(v) => Cow::Owned(format!("{}={}", key, v)),
            Cow::Borrowed(_) => Cow::Borrowed(value),
        };
    }
    if KNOWN_GIT_REPO_URL_KEYS.contains(&key) {
        return match strip_url_creds(val) {
            Cow::Owned(v) => Cow::Owned(format!("{}={}", key, v)),
            Cow::Borrowed(_) => Cow::Borrowed(value),
        };
    }
    Cow::Owned(format!("{}={}", key, REDACTED))
}

/// Redact a request-header flag value, keeping the header name and hiding only
/// the value. Bazel accepts both `Name=Value` and `Name: Value` forms, so we
/// split on the first `=` or `:` (whichever comes first) and replace the rest:
///   `X-Aspect=tok`            → `X-Aspect=<REDACTED>`
///   `Authorization: Bearer t` → `Authorization:<REDACTED>`
/// A value with no separator has nothing to keep and is fully redacted.
fn redact_header_value(value: &str) -> String {
    let sep = [value.find('='), value.find(':')]
        .into_iter()
        .flatten()
        .min();
    match sep {
        Some(i) => format!("{}{}{}", &value[..i], &value[i..=i], REDACTED),
        None => REDACTED.to_string(),
    }
}

/// Replace the login of every URL in `s`, `scheme://user:password@host/...`,
/// with `scheme://<REDACTED>@host/...` (see [`login_end`] for where a login
/// ends). No-op when no URL in it has one.
pub fn strip_url_creds(s: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut search = 0;
    while let Some(found) = s[search..].find("://") {
        let start = search + found + 3;
        let end = s[start..]
            .find(char::is_whitespace)
            .map_or(s.len(), |i| start + i);
        // A `://` within a login already redacted is none of its own.
        search = start;
        if let Some(at) = login_end(&s[start..end]) {
            out.push_str(&s[copied..start]);
            out.push_str(REDACTED);
            copied = start + at;
            search = copied;
        }
    }
    if copied == 0 {
        return Cow::Borrowed(s);
    }
    out.push_str(&s[copied..]);
    Cow::Owned(out)
}

/// Where the login of the URL whose text after `://` is `url` ends: the
/// offset of its closing `@`, or None for a URL with none.
///
/// The login is up to the last `@` before the first `/`, `?` or `#`, so a
/// raw `@` in a password is part of it. With no `@` there, a later one still
/// closes a login when what comes before it reads as `user:password` with a
/// raw `/`, `?` or `#` in the password: a `:` before the first of those, not
/// starting a port (`host:8080/path@x` is a path), and no `=` or `&` (a
/// query's `?user=me@corp.com`; a bracketed IPv6 host, `[::1]:8080`, is
/// none); then the last `@` before the next `/`, `?` or `#` closes it.
/// Mirrored in `bazel_results.axl`'s `strip_url_creds`.
pub fn login_end(url: &str) -> Option<usize> {
    let breaks = ['/', '?', '#'];
    let authority = url.find(breaks).unwrap_or(url.len());
    if let Some(at) = url[..authority].rfind('@') {
        return Some(at);
    }
    // A bracketed IPv6 host (`[::1]:8080`) has no login before it.
    if url.starts_with('[') {
        return None;
    }
    let colon = url[..authority].find(':')?;
    let port = &url[colon + 1..authority];
    if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let first = authority + url[authority..].find('@')?;
    if url[..first].contains(['=', '&']) {
        return None;
    }
    let next = url[first + 1..]
        .find(breaks)
        .map_or(url.len(), |i| first + 1 + i);
    url[..next].rfind('@')
}
