//! Secret redaction for Build Event Protocol events and every shown command
//! line.
//!
//! Bazel's BEP stream faithfully echoes back every command-line flag the user
//! (or CI) passed, including values that frequently carry credentials:
//! `--remote_header=Authorization: Bearer <token>`,
//! `--bes_backend=grpcs://user:password@host:port`,
//! `--action_env=DEPLOY_TOKEN=<secret>`, etc. Without redaction, those secrets
//! flow downstream to every BES sink: the gRPC forwarder, file dumps uploaded
//! as artifacts, `bazel.build_events.iterator()` handles. We don't want that.
//!
//! This module rewrites events in place before fan-out ([`redact_event`]), so
//! every downstream consumer sees a scrubbed stream. Secrets never leave the
//! process.
//!
//! User-configurable allowlist: the user can pass
//! `--build_metadata=ALLOW_ENV=MY_VAR,OTHER_*` on the Bazel command to extend
//! (not replace) the default allowlist. We extract that flag from the same
//! event we're redacting - command-line events carry the flag in their own
//! args list, so there's no ordering dependency on BuildMetadata arrival.
//! Glob patterns (`*`, `?`) are supported.
//!
//! A single flag ([`redact_flag`]) is redacted in its `--name=value` form,
//! which is how BEP spells every flag: a header's value, an env var's not on
//! the allowlist, a URL's credentials (its login and any query parameter
//! named like a secret, [`strip_url_creds`]). A flag carried in another's
//! value (`--bazel-flag=--remote_header=…`) is redacted as itself, and so is
//! the flag an rc entry is restated as (`--default_override=N:section=<flag>`,
//! [`on_option`]), the wrapper kept. Anything that shows or keeps a command
//! line (the task history, the `--announce-bazel-*` lines, the terminal UI,
//! check runs, through [`redact_shown_args`], [`redactor`] and
//! `bazel.redact_flags`) also hides what any setting named like a secret
//! holds (`--define=API_TOKEN=…`), which the stream keeps for its backend; a
//! copy of the stream that a screen shows is scrubbed of those values too
//! ([`shown_secrets`], [`scrub_encoded`]).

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
/// backtracking - no regex dependency.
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

/// A whole command-line arg list by the stream's rules, each arg scrubbed by
/// [`redact_flag`], the first pass of [`redact_shown_args`]. The `ALLOW_ENV`
/// allowlist is collected from the same args (`--build_metadata=ALLOW_ENV=…`),
/// so callers needn't thread it.
///
/// A header or env-passthrough flag with no `=` takes the next argument as
/// its value, which is redacted as that flag's would be.
fn redact_command_args<'a>(args: impl IntoIterator<Item = &'a str> + Clone) -> Vec<String> {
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

/// Words that mark a setting's name as one whose value may be a secret
/// ([`secret_name`]).
const SECRET_WORDS: &[&str] = &[
    "header",
    "token",
    "password",
    "passwd",
    "pwd",
    "secret",
    "credential",
    "auth",
    "authorization",
    "key",
    "cookie",
    "session",
];

/// Whether a flag's or a setting's `name` reads as one that may hold a
/// secret: one of its words (split at each character that is no letter or
/// digit, and where a lowercase letter meets an uppercase one), lowercased,
/// with or without a plural `s`, ends with one of `SECRET_WORDS`
/// (`API_TOKEN`, `apiKey`, `-DPASSWORD`, `NPM_AUTHTOKEN`,
/// `google_credentials`). A word that only starts with one is none
/// (`COMMIT_AUTHOR`, `bes_keywords`).
fn secret_name(name: &str) -> bool {
    let mut words: Vec<String> = vec![String::new()];
    let mut after_lower = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || (after_lower && c.is_uppercase()) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words.last_mut().expect("a word").extend(c.to_lowercase());
        }
        after_lower = c.is_lowercase();
    }
    words.iter().filter(|w| !w.is_empty()).any(|word| {
        let single = word.strip_suffix('s').unwrap_or(word);
        SECRET_WORDS
            .iter()
            .any(|w| word.ends_with(w) || single.ends_with(w))
    })
}

/// A command line as anything that shows or keeps it may: Bazel's command
/// line in the task history and in the `--announce-bazel-command` line, the
/// terminal UI's Details tab (through `bazel.redact_flags`). The stream's
/// rules ([`redact_flag`]), then what a setting named like a secret
/// (`SECRET_WORDS`) holds hidden, whatever flag carries it
/// (`hide_secret_setting`): `--client_secret=x`, `--define=API_TOKEN=x`,
/// `--test_arg=--password=x`, `--copt=-DKEY=x`, `--test_arg=--token x`, and
/// a positional `API_TOKEN=x` (a workspace status or build metadata entry,
/// given as `key=value`), which the stream keeps for its backend. A flag
/// whose value is a secret-named flag with none of its own
/// (`--test_arg=--password`) hides the next arg's value when that is the
/// same flag again (`--test_arg=hunter2`). A bare flag never takes the next
/// arg: a boolean one (`--google_default_credentials`) has none. An rc entry
/// (`--default_override=N:section=<option>`) is hidden as its option typed
/// would be ([`on_option`]). One string out per string in.
pub fn redact_shown_args<'a>(args: impl IntoIterator<Item = &'a str> + Clone) -> Vec<String> {
    let user_patterns = collect_allow_env(args.clone());
    let allow_env = effective_allow_env(&user_patterns);
    let mut owner: Option<String> = None;
    redact_command_args(args)
        .into_iter()
        .map(|arg| {
            let owned_by = owner.take();
            on_option(&arg, |option| {
                let (name, value) = option.split_once('=').unwrap_or((option, ""));
                if option.contains('=') && owned_by.as_deref() == Some(name) {
                    return Cow::Owned(format!("{name}={REDACTED}"));
                }
                if option.contains('=')
                    && !value.contains(['=', ' '])
                    && value.starts_with('-')
                    && secret_name(value)
                {
                    owner = Some(name.to_string());
                }
                hide_secret_setting(option, &allow_env)
            })
            .into_owned()
        })
        .collect()
}

/// The values [`redact_shown_args`] hides in `args`, each as it was, but
/// for those always safe to show (`SAFE_ENV_VALUES`): for a copy of what
/// Bazel was given that is scrubbed by value ([`Scrubber`]), such as the
/// task history's copy of the build event stream, which holds them in more
/// than its command line (an option's echo, a build metadata entry).
pub fn shown_secrets<'a>(args: impl IntoIterator<Item = &'a str> + Clone) -> Vec<String> {
    let shown = redact_shown_args(args.clone());
    let mut out: Vec<String> = vec![];
    for (arg, shown) in args.into_iter().zip(&shown) {
        for value in replaced(arg, shown) {
            if !value.is_empty()
                && !SAFE_ENV_VALUES.contains(&value)
                && !out.iter().any(|v| v == value)
            {
                out.push(value.to_owned());
            }
        }
    }
    out
}

/// The text of `original` that each [`REDACTED`] in `redacted` stands for,
/// in order, where `redacted` is `original` with spans each replaced by one
/// (as every redaction here makes it): the text before the first marker
/// starts `original`, the text after the last ends it, and each between is
/// taken at its first place after the span before it. Nothing where
/// `redacted` is no such copy of `original`.
fn replaced<'a>(original: &'a str, redacted: &str) -> Vec<&'a str> {
    let pieces: Vec<&str> = redacted.split(REDACTED).collect();
    let (Some(first), Some(last)) = (pieces.first(), pieces.last()) else {
        return vec![];
    };
    if pieces.len() < 2
        || original.len() < first.len() + last.len()
        || !original.starts_with(first)
        || !original[first.len()..].ends_with(last)
    {
        return vec![];
    }
    let end = original.len() - last.len();
    let mut at = first.len();
    let mut out = vec![];
    for piece in &pieces[1..pieces.len() - 1] {
        let Some(i) = original[at..end].find(piece) else {
            return vec![];
        };
        out.push(&original[at..at + i]);
        at += i + piece.len();
    }
    out.push(&original[at..end]);
    out
}

/// `redact(option)`, its wrapper kept, for the option a
/// `--default_override=N:section=<option>` token carries, which is how the
/// CLI restates an rc-file entry; `redact(arg)` for any other token. Every
/// rule that reads one flag goes through it, so an rc entry is redacted
/// exactly as the same flag typed on the command line.
fn on_option<'a>(arg: &'a str, redact: impl FnOnce(&'a str) -> Cow<'a, str>) -> Cow<'a, str> {
    let Some(option) = crate::rc::override_payload(arg) else {
        return redact(arg);
    };
    let wrapper = &arg[..arg.len() - option.len()];
    match redact(option) {
        Cow::Owned(redacted) => Cow::Owned(format!("{wrapper}{redacted}")),
        Cow::Borrowed(_) => Cow::Borrowed(arg),
    }
}

/// `arg`, a `name=value` flag or setting (not a `--default_override`, which
/// [`on_option`] unwraps first), with what a secret-named setting in it
/// holds hidden: its whole value when `name` reads as a secret's; else,
/// when its value is a setting (`API_TOKEN=x`, `--password=x`, `-DKEY=x`)
/// or a flag and its value (`--token x`) whose name reads as one, that
/// setting's value. A header flag keeps the name [`redact_flag`] leaves it,
/// and a flag whose name ends in `_env` takes the env-passthrough rule,
/// `allow_env` included, but for a variable whose name reads as a
/// secret's, hidden whatever `allow_env` lets through; a URL is never read
/// as a name.
fn hide_secret_setting<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    let Some((name, value)) = arg.split_once('=') else {
        return Cow::Borrowed(arg);
    };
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

/// Build a redactor closure that redacts a single flag string as
/// [`redact_shown_args`] does: the stream's rules ([`redact_flag`]), then a
/// secret-named setting's value hidden (`hide_secret_setting`).
///
/// The `ALLOW_ENV` allowlist is collected once from `flags` (which should be
/// the full set the closure will be applied across, so inline
/// `--build_metadata=ALLOW_ENV=…` is honored). Use when flags are redacted
/// one at a time rather than as a list — e.g. the `--announce-bazel-rc`
/// disclosure, which renders each rc option individually. With no list
/// around it, a flag's value given as the next flag (`--test_arg=--password`
/// then `--test_arg=hunter2`) is not hidden.
pub fn redactor<'a>(flags: impl IntoIterator<Item = &'a str>) -> impl Fn(&str) -> String {
    let user_patterns = collect_allow_env(flags);
    move |flag: &str| {
        let allow_env = effective_allow_env(&user_patterns);
        let redacted = redact_flag(flag, &allow_env);
        on_option(&redacted, |option| hide_secret_setting(option, &allow_env)).into_owned()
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
/// - `--default_override=N:section=<option>`: `<option>` by the rules above
///   ([`on_option`]), since that is how the CLI restates rc-file entries.
pub fn redact_flag<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    on_option(arg, |option| redact_one_flag(option, allow_env))
}

/// [`redact_flag`] for a token that is not a `--default_override`.
fn redact_one_flag<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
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

/// Hide the credentials of every URL in `s`: its login,
/// `scheme://user:password@host/...` becoming `scheme://<REDACTED>@host/...`
/// (see [`login_end`] for where a login ends), and the value of each query
/// or fragment parameter named like a secret ([`query_secrets`]),
/// `?token=t&x=1` becoming `?token=<REDACTED>&x=1`. No-op when no URL in it
/// has either.
pub fn strip_url_creds(s: &str) -> Cow<'_, str> {
    let mut hidden: Vec<std::ops::Range<usize>> = vec![];
    let mut search = 0;
    while let Some(found) = s[search..].find("://") {
        let start = search + found + 3;
        let end = s[start..]
            .find(char::is_whitespace)
            .map_or(s.len(), |i| start + i);
        search = start;
        let mut rest = start;
        if let Some(at) = login_end(&s[start..end]) {
            hidden.push(start..start + at);
            // A `://` within a login is none of its own.
            search = start + at;
            rest = start + at;
        }
        hidden.extend(
            query_secrets(&s[rest..end])
                .into_iter()
                .map(|r| rest + r.start..rest + r.end),
        );
    }
    if hidden.is_empty() {
        return Cow::Borrowed(s);
    }
    // A URL in a parameter's value is read again on its own: its spans may
    // repeat or overlap those of the URL around it.
    hidden.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    for r in hidden {
        if r.start >= copied {
            out.push_str(&s[copied..r.start]);
            out.push_str(REDACTED);
        }
        copied = copied.max(r.end);
    }
    out.push_str(&s[copied..]);
    Cow::Owned(out)
}

/// Where in `url`, a URL's text after its login, the values of its query
/// and fragment parameters named like a secret are, in order: those from
/// its first `?` or `#` on, split at each `?`, `&`, `;` or `#` (a URL in a
/// parameter's value has its parameters read too), whose names read as a
/// secret's (`SECRET_WORDS`: `token`, `access_token`, `api_key`) or a
/// signature's (`sig`, `X-Amz-Signature`), none empty or already redacted.
fn query_secrets(url: &str) -> Vec<std::ops::Range<usize>> {
    const SEPARATORS: [char; 4] = ['?', '&', ';', '#'];
    let Some(from) = url.find(['?', '#']) else {
        return vec![];
    };
    let mut spans = vec![];
    let mut at = from + 1;
    while at <= url.len() {
        let next = url[at..].find(SEPARATORS).map_or(url.len(), |i| at + i);
        if let Some((name, value)) = url[at..next].split_once('=') {
            let lower = name.to_lowercase();
            if !value.is_empty()
                && value != REDACTED
                && (secret_name(name) || lower == "sig" || lower.contains("signature"))
            {
                let start = at + name.len() + 1;
                spans.push(start..next);
            }
        }
        at = next + 1;
    }
    spans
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

/// Where in `hay` a secret is, as sorted byte ranges that do not overlap
/// (overlapping and nested matches merged into one, so no part of a longer
/// secret survives a shorter one inside it). A [`REDACTED`] already there
/// is no text a secret can be found in (a secret `DACT` would split it),
/// so redacting again changes nothing. Ranges in text fall on character
/// boundaries, as each secret is text too.
pub fn redaction_ranges(hay: &[u8], secrets: &[String]) -> Vec<std::ops::Range<usize>> {
    use memchr::memmem;
    let marked: Vec<std::ops::Range<usize>> = memmem::find_iter(hay, REDACTED.as_bytes())
        .map(|i| i..i + REDACTED.len())
        .collect();
    let mut found: Vec<std::ops::Range<usize>> = secrets
        .iter()
        .filter(|s| !s.is_empty())
        .flat_map(|s| memmem::find_iter(hay, s.as_bytes()).map(move |i| i..i + s.len()))
        .filter(|r| !marked.iter().any(|m| r.start < m.end && m.start < r.end))
        .collect();
    found.sort_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<usize>> = vec![];
    for range in found {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// `hay` with each of [`redaction_ranges`] replaced by [`REDACTED`]; None
/// where there is none.
fn redact_bytes(hay: &[u8], secrets: &[String]) -> Option<Vec<u8>> {
    let ranges = redaction_ranges(hay, secrets);
    if ranges.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(hay.len());
    let mut from = 0;
    for r in ranges {
        out.extend_from_slice(&hay[from..r.start]);
        out.extend_from_slice(REDACTED.as_bytes());
        from = r.end;
    }
    out.extend_from_slice(&hay[from..]);
    Some(out)
}

/// The secrets a copy of a stream is scrubbed of ([`scrub_encoded`]), each
/// with its byte search built once, for the copy's every event.
pub struct Scrubber {
    secrets: Vec<String>,
    finders: Vec<memchr::memmem::Finder<'static>>,
}

impl Scrubber {
    /// A scrubber of `secrets`, those that are not empty.
    pub fn new(secrets: Vec<String>) -> Self {
        let secrets: Vec<String> = secrets.into_iter().filter(|s| !s.is_empty()).collect();
        let finders = secrets
            .iter()
            .map(|s| memchr::memmem::Finder::new(s.as_bytes()).into_owned())
            .collect();
        Self { secrets, finders }
    }

    /// Whether any secret is in `bytes`.
    fn holds(&self, bytes: &[u8]) -> bool {
        self.finders.iter().any(|f| f.find(bytes).is_some())
    }

    /// Whether any secret is in `bytes` outside a [`REDACTED`] already
    /// there, so a secret that is part of the marker (`DACT`) does not
    /// count as left in what was just redacted.
    fn left_in(&self, bytes: &[u8]) -> bool {
        self.holds(bytes) && !redaction_ranges(bytes, &self.secrets).is_empty()
    }

    /// Whether there is nothing to scrub.
    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }
}

/// What a copy of the stream does with one event ([`scrub_encoded`]).
#[derive(Debug, PartialEq)]
pub enum Scrubbed {
    /// It holds no secret: written as it came.
    Kept,
    /// It held one: written so, without.
    Rewritten(Vec<u8>),
    /// It holds one no rewrite removes (it does not decode, or a field the
    /// descriptors do not know holds it even without the unknown fields):
    /// left out of the copy, which never has it.
    Dropped,
}

/// `encoded`, one build event's bytes, scrubbed of `scrubber`'s secrets: the
/// values a run must show nowhere (a typed variable's, a secret flag's)
/// that reached Bazel's own command line, for a copy of the stream a screen
/// shows (the task history's). Found by its bytes first, so an event
/// without one costs a scan alone; one with is decoded by its descriptors
/// and every string and bytes field replaced, a map's keys too, however
/// deep ([`redaction_ranges`]: a secret inside another redacts the whole).
/// Fails closed: an event still holding one once rewritten (outside a
/// [`REDACTED`]) is rewritten again without its unknown fields, and one
/// that still does, or does not decode, is dropped.
pub fn scrub_encoded(encoded: &[u8], scrubber: &Scrubber) -> Scrubbed {
    use prost::Message as _;
    use prost_reflect::{DynamicMessage, MapKey, Value};
    if scrubber.is_empty() || !scrubber.holds(encoded) {
        return Scrubbed::Kept;
    }
    let secrets = &scrubber.secrets;
    fn text(s: &str, secrets: &[String]) -> String {
        match redact_bytes(s.as_bytes(), secrets) {
            Some(b) => String::from_utf8(b)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            None => s.to_owned(),
        }
    }
    fn walk(value: &mut Value, secrets: &[String]) {
        match value {
            Value::String(s) => *s = text(s, secrets),
            Value::Bytes(b) => {
                if let Some(out) = redact_bytes(b, secrets) {
                    *b = prost::bytes::Bytes::from(out);
                }
            }
            Value::List(items) => items.iter_mut().for_each(|v| walk(v, secrets)),
            Value::Map(map) => {
                let entries: Vec<(MapKey, Value)> = map.drain().collect();
                for (key, mut v) in entries {
                    walk(&mut v, secrets);
                    let key = match key {
                        MapKey::String(k) => MapKey::String(text(&k, secrets)),
                        other => other,
                    };
                    map.insert(key, v);
                }
            }
            Value::Message(m) => message(m, secrets),
            _ => {}
        }
    }
    fn message(m: &mut DynamicMessage, secrets: &[String]) {
        for (_, v) in m.fields_mut() {
            walk(v, secrets);
        }
    }
    /// `m` without the fields its descriptors do not know, at every level.
    fn known_only(m: &mut DynamicMessage) {
        m.take_unknown_fields().for_each(drop);
        for (_, v) in m.fields_mut() {
            strip(v);
        }
    }
    fn strip(value: &mut Value) {
        match value {
            Value::Message(m) => known_only(m),
            Value::List(items) => items.iter_mut().for_each(strip),
            Value::Map(map) => map.values_mut().for_each(strip),
            _ => {}
        }
    }
    let Some(descriptor) = super::stored::BUILD_EVENT.clone().ok() else {
        return Scrubbed::Dropped;
    };
    let Ok(mut event) = DynamicMessage::decode(descriptor, encoded) else {
        return Scrubbed::Dropped;
    };
    message(&mut event, secrets);
    let out = event.encode_to_vec();
    if !scrubber.left_in(&out) {
        return Scrubbed::Rewritten(out);
    }
    known_only(&mut event);
    let out = event.encode_to_vec();
    if scrubber.left_in(&out) {
        Scrubbed::Dropped
    } else {
        Scrubbed::Rewritten(out)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use axl_proto::build_event_stream::{
        BuildEvent as ProtoBuildEvent, BuildMetadata as ProtoBuildMetadata,
        BuildStarted as ProtoBuildStarted, UnstructuredCommandLine as ProtoUnstructured,
    };
    use prost::Message;

    /// An event holding a secret is scrubbed of it in every string, a
    /// map's keys among them; one without is left alone, found so by its
    /// bytes.
    #[test]
    fn scrub_encoded_replaces_a_secret_everywhere_and_skips_an_event_without() {
        let scrubber = Scrubber::new(vec!["s3cr3tVal".to_string()]);
        let rewritten = |bytes: Vec<u8>| match scrub_encoded(&bytes, &scrubber) {
            Scrubbed::Rewritten(out) => ProtoBuildEvent::decode(out.as_slice()).expect("decodes"),
            other => panic!("{other:?}"),
        };
        let event = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec!["build".into(), "--define=foo=s3cr3tVal".into()],
            })),
            ..Default::default()
        };
        let Some(Payload::UnstructuredCommandLine(cl)) = rewritten(event.encode_to_vec()).payload
        else {
            panic!("no command line");
        };
        assert_eq!(cl.args, ["build", "--define=foo=<REDACTED>"]);
        let mut metadata = ProtoBuildMetadata::default();
        metadata
            .metadata
            .insert("s3cr3tVal".into(), "x s3cr3tVal".into());
        let event = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(metadata)),
            ..Default::default()
        };
        let Some(Payload::BuildMetadata(bm)) = rewritten(event.encode_to_vec()).payload else {
            panic!("no metadata");
        };
        assert_eq!(
            bm.metadata.get("<REDACTED>").map(String::as_str),
            Some("x <REDACTED>")
        );
        let plain = ProtoBuildEvent {
            payload: Some(Payload::Started(ProtoBuildStarted::default())),
            ..Default::default()
        };
        assert_eq!(
            scrub_encoded(&plain.encode_to_vec(), &scrubber),
            Scrubbed::Kept
        );
        assert_eq!(
            scrub_encoded(&plain.encode_to_vec(), &Scrubber::new(vec![])),
            Scrubbed::Kept
        );
    }

    /// A secret inside another (`s3cr3t` in `xs3cr3ty`) redacts the whole
    /// match, no part of the longer one left; text already redacted stays
    /// whole.
    #[test]
    fn nested_secrets_leave_no_part_behind() {
        let secrets = vec!["s3cr3t".to_string(), "xs3cr3ty".to_string()];
        assert_eq!(
            redact_bytes(b"a xs3cr3ty b", &secrets).as_deref(),
            Some(&b"a <REDACTED> b"[..])
        );
        assert!(redaction_ranges(b"<REDACTED>", &["DACT".to_string()]).is_empty());
        let scrubber = Scrubber::new(secrets);
        let event = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec!["--define=x=xs3cr3ty".into()],
            })),
            ..Default::default()
        };
        let Scrubbed::Rewritten(out) = scrub_encoded(&event.encode_to_vec(), &scrubber) else {
            panic!("not rewritten");
        };
        assert!(!String::from_utf8_lossy(&out).contains("3ty"));
        // A secret that is part of the marker is no secret left in it.
        let marker = Scrubber::new(vec!["DACT".to_string()]);
        let event = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec!["--x=<REDACTED>".into(), "--y=aDACTb".into()],
            })),
            ..Default::default()
        };
        let Scrubbed::Rewritten(out) = scrub_encoded(&event.encode_to_vec(), &marker) else {
            panic!("not rewritten");
        };
        let Some(Payload::UnstructuredCommandLine(cl)) = ProtoBuildEvent::decode(out.as_slice())
            .expect("decodes")
            .payload
        else {
            panic!("no command line");
        };
        assert_eq!(cl.args, ["--x=<REDACTED>", "--y=a<REDACTED>b"]);
    }

    /// A secret in a field the descriptors do not know is rid of with the
    /// unknown fields; bytes that do not decode are dropped, never written.
    #[test]
    fn scrub_encoded_fails_closed() {
        let scrubber = Scrubber::new(vec!["s3cr3tVal".to_string()]);
        let mut bytes = ProtoBuildEvent {
            payload: Some(Payload::Started(ProtoBuildStarted::default())),
            ..Default::default()
        }
        .encode_to_vec();
        // Field 999, length-delimited, holding the secret.
        prost::encoding::encode_key(999, prost::encoding::WireType::LengthDelimited, &mut bytes);
        prost::encoding::encode_varint(9, &mut bytes);
        bytes.extend_from_slice(b"s3cr3tVal");
        match scrub_encoded(&bytes, &scrubber) {
            Scrubbed::Rewritten(out) => {
                assert!(!String::from_utf8_lossy(&out).contains("s3cr3tVal"));
                ProtoBuildEvent::decode(out.as_slice()).expect("decodes");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            scrub_encoded(b"\xff\xff\xff s3cr3tVal", &scrubber),
            Scrubbed::Dropped
        );
    }

    /// The CLI restates rc entries as `--default_override=N:section=<option>`,
    /// so a secret set in an rc file reaches the command line inside one. The
    /// wrapped option is redacted by the same rules as a literal one.
    #[test]
    fn a_default_override_payload_is_redacted_like_a_literal_flag() {
        assert_eq!(
            redact_flag(
                "--default_override=0:build=--remote_header=Authorization: Bearer abc",
                &[]
            ),
            "--default_override=0:build=--remote_header=Authorization:<REDACTED>"
        );
        assert_eq!(
            redact_flag(
                "--default_override=0:common=--action_env=API_TOKEN=xyz",
                &[]
            ),
            "--default_override=0:common=--action_env=API_TOKEN=<REDACTED>"
        );
        assert_eq!(
            redact_flag("--default_override=0:build=--jobs=4", &[]),
            "--default_override=0:build=--jobs=4"
        );
    }

    /// BEP's structured command line splits the same token into a name and a
    /// value; the value carries the wrapped option.
    #[test]
    fn a_structured_default_override_value_is_redacted() {
        assert_eq!(
            redact_option_value(
                "default_override",
                "0:build=--remote_header=Authorization: Bearer abc",
                &[]
            ),
            "0:build=--remote_header=Authorization:<REDACTED>"
        );
        assert_eq!(
            redact_option_value("default_override", "0:build=--jobs=4", &[]),
            "0:build=--jobs=4"
        );
    }

    /// An ALLOW_ENV pattern set in an rc file arrives wrapped the same way and
    /// still widens the allowlist.
    #[test]
    fn allow_env_is_read_out_of_a_default_override() {
        assert_eq!(
            collect_allow_env(["--default_override=0:build=--build_metadata=ALLOW_ENV=DEPLOY_ENV"]),
            vec!["DEPLOY_ENV".to_string()]
        );
    }

    #[test]
    fn event_roundtrip_unstructured_command_line_redacts_and_reencodes() {
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--remote_header=Authorization: Bearer abc".to_string(),
                    "--config=ci".to_string(),
                    "--bes_backend=grpcs://alice:swordfish@bes.example.com:443".to_string(),
                ],
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        // Re-encode + decode the redacted event; assert the decoded form matches.
        let mut buf = Vec::new();
        ev.encode(&mut buf).unwrap();
        let decoded = ProtoBuildEvent::decode(&buf[..]).unwrap();
        let Some(Payload::UnstructuredCommandLine(ucl)) = decoded.payload else {
            panic!("unexpected payload");
        };
        assert_eq!(
            ucl.args,
            vec![
                "--remote_header=Authorization:<REDACTED>".to_string(),
                "--config=ci".to_string(),
                "--bes_backend=grpcs://<REDACTED>@bes.example.com:443".to_string(),
            ]
        );
    }

    #[test]
    fn event_build_metadata_strips_url_creds_only_on_known_git_keys() {
        let mut bm_map = std::collections::HashMap::new();
        bm_map.insert("COMMIT_SHA".to_string(), "abc123".to_string());
        bm_map.insert(
            "REPO_URL".to_string(),
            "https://ci:token@github.com/acme/repo".to_string(),
        );
        // Non-git-URL key with a value that looks URL-ish — should be left
        // alone so we don't mangle unrelated metadata.
        bm_map.insert(
            "WEIRD_KEY".to_string(),
            "not-really://a:b@url.example/path".to_string(),
        );
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: bm_map,
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        let Some(Payload::BuildMetadata(bm)) = &ev.payload else {
            panic!("unexpected payload");
        };
        // COMMIT_SHA preserved verbatim.
        assert_eq!(bm.metadata.get("COMMIT_SHA").unwrap(), "abc123");
        // REPO_URL has user:pass stripped (known git-URL key).
        assert_eq!(
            bm.metadata.get("REPO_URL").unwrap(),
            "https://<REDACTED>@github.com/acme/repo"
        );
        // Unknown key left alone.
        assert_eq!(
            bm.metadata.get("WEIRD_KEY").unwrap(),
            "not-really://a:b@url.example/path"
        );
    }

    #[test]
    fn event_build_metadata_redacts_explicit_command_line() {
        // A CI runner stashes the original command line as JSON in metadata.
        // Secrets nested inside need to be redacted just like they are in the
        // top-level command-line events.
        let json = r#"["--config=ci","--remote_header=Authorization: Bearer sekrit","--action_env=API_TOKEN=xyz","--action_env=GITHUB_SHA=abc"]"#;
        let mut bm_map = std::collections::HashMap::new();
        bm_map.insert(EXPLICIT_COMMAND_LINE_KEY.to_string(), json.to_string());
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: bm_map,
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        let Some(Payload::BuildMetadata(bm)) = &ev.payload else {
            panic!("unexpected payload");
        };
        let redacted: Vec<String> =
            serde_json::from_str(bm.metadata.get(EXPLICIT_COMMAND_LINE_KEY).unwrap()).unwrap();
        assert_eq!(
            redacted,
            vec![
                "--config=ci".to_string(),
                "--remote_header=Authorization:<REDACTED>".to_string(),
                "--action_env=API_TOKEN=<REDACTED>".to_string(),
                "--action_env=GITHUB_SHA=abc".to_string(), // allowlisted
            ]
        );
    }

    #[test]
    fn event_build_metadata_explicit_command_line_honors_user_allow_env() {
        // ALLOW_ENV embedded in the explicit command line itself should be
        // extracted and applied to that same list.
        let json = r#"["--build_metadata=ALLOW_ENV=DEPLOY_ENV","--action_env=DEPLOY_ENV=prod","--action_env=OTHER=secret"]"#;
        let mut bm_map = std::collections::HashMap::new();
        bm_map.insert(EXPLICIT_COMMAND_LINE_KEY.to_string(), json.to_string());
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: bm_map,
            })),
            ..Default::default()
        };
        redact_event(&mut ev);
        let Some(Payload::BuildMetadata(bm)) = &ev.payload else {
            panic!("unexpected payload");
        };
        let redacted: Vec<String> =
            serde_json::from_str(bm.metadata.get(EXPLICIT_COMMAND_LINE_KEY).unwrap()).unwrap();
        assert_eq!(redacted[1], "--action_env=DEPLOY_ENV=prod");
        assert_eq!(redacted[2], "--action_env=OTHER=<REDACTED>");
    }

    #[test]
    fn event_started_clears_options_description() {
        // options_description contains a quoted-value flag — we don't even try
        // to tokenize, we just clear. The structured command-line events carry
        // the same info in redacted form.
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::Started(ProtoBuildStarted {
                options_description: "--remote_header='Authorization: Bearer s3kret' --config=ci"
                    .to_string(),
                ..Default::default()
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        let Some(Payload::Started(bs)) = &ev.payload else {
            panic!("unexpected payload");
        };
        assert_eq!(bs.options_description, "");
    }

    #[test]
    fn event_started_empty_options_description_is_not_modified() {
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::Started(ProtoBuildStarted::default())),
            ..Default::default()
        };
        assert!(!redact_event(&mut ev));
    }

    #[test]
    fn event_without_sensitive_payload_is_not_modified() {
        let mut ev = ProtoBuildEvent::default();
        assert!(!redact_event(&mut ev));
    }

    #[test]
    fn strips_url_creds_with_user_and_password() {
        assert_eq!(
            strip_url_creds("grpcs://alice:swordfish@bes.example.com:443"),
            "grpcs://<REDACTED>@bes.example.com:443"
        );
    }

    #[test]
    fn strips_url_creds_user_only() {
        assert_eq!(
            strip_url_creds("https://token@github.com/acme/repo.git"),
            "https://<REDACTED>@github.com/acme/repo.git"
        );
    }

    #[test]
    fn leaves_url_without_creds_untouched() {
        let s = "grpcs://bes.example.com:443";
        assert!(matches!(strip_url_creds(s), Cow::Borrowed(_)));
        assert_eq!(strip_url_creds(s), s);
    }

    #[test]
    fn leaves_non_url_strings_untouched() {
        let s = "hello world";
        assert!(matches!(strip_url_creds(s), Cow::Borrowed(_)));
    }

    fn default_allow() -> Vec<&'static str> {
        DEFAULT_ALLOW_ENV.to_vec()
    }

    #[test]
    fn redacts_header_flag_keeping_name() {
        // `Name: Value` form — split on the colon, keep the header name.
        assert_eq!(
            redact_flag(
                "--remote_header=Authorization: Bearer abc",
                &default_allow()
            ),
            "--remote_header=Authorization:<REDACTED>"
        );
        // `Name=Value` form — split on the equals.
        assert_eq!(
            redact_flag("--bes_header=X-Aspect=tok123", &default_allow()),
            "--bes_header=X-Aspect=<REDACTED>"
        );
        // No separator — nothing to keep, redact whole value.
        assert_eq!(
            redact_flag("--remote_header=opaque", &default_allow()),
            "--remote_header=<REDACTED>"
        );
    }

    #[test]
    fn redacts_env_passthrough_unknown_key() {
        assert_eq!(
            redact_flag("--client_env=GITHUB_TOKEN=ghp_deadbeef", &default_allow()),
            "--client_env=GITHUB_TOKEN=<REDACTED>"
        );
    }

    #[test]
    fn allows_env_passthrough_known_safe() {
        // CI=true is safe literal
        let s = "--action_env=CI=true";
        assert_eq!(redact_flag(s, &default_allow()), s);
    }

    #[test]
    fn allows_env_passthrough_allowlisted_key() {
        let s = "--action_env=GITHUB_SHA=abc123def";
        assert_eq!(redact_flag(s, &default_allow()), s);
    }

    #[test]
    fn strips_url_creds_in_env_passthrough_repo_url() {
        assert_eq!(
            redact_flag(
                "--repo_env=GIT_URL=https://user:token@github.com/acme/repo",
                &default_allow()
            ),
            "--repo_env=GIT_URL=https://<REDACTED>@github.com/acme/repo"
        );
    }

    #[test]
    fn strips_url_creds_in_generic_flag() {
        assert_eq!(
            redact_flag(
                "--bes_backend=grpcs://alice:swordfish@bes.example.com:443",
                &default_allow()
            ),
            "--bes_backend=grpcs://<REDACTED>@bes.example.com:443"
        );
    }

    #[test]
    fn leaves_benign_flag_untouched() {
        let s = "--config=ci";
        assert!(matches!(redact_flag(s, &default_allow()), Cow::Borrowed(_)));
    }

    #[test]
    fn leaves_positional_target_untouched() {
        let s = "//foo:bar";
        assert!(matches!(redact_flag(s, &default_allow()), Cow::Borrowed(_)));
    }

    // --- User-configurable ALLOW_ENV ---------------------------------------

    #[test]
    fn glob_match_basics() {
        assert!(glob_match("GITHUB_*", "GITHUB_SHA"));
        assert!(glob_match("GITHUB_*", "github_actor")); // case-insensitive
        assert!(glob_match("*_TOKEN", "MY_TOKEN"));
        assert!(glob_match("A?C", "abc"));
        assert!(!glob_match("GITHUB_*", "CIRCLE_SHA"));
        assert!(glob_match("*", "anything"));
    }

    #[test]
    fn parse_allow_env_flag_extracts_patterns() {
        assert_eq!(
            parse_allow_env_flag("--build_metadata=ALLOW_ENV=MY_VAR,OTHER_*"),
            Some(vec!["MY_VAR".to_string(), "OTHER_*".to_string()])
        );
        assert_eq!(
            parse_allow_env_flag("--build_metadata=COMMIT_SHA=abc"),
            None
        );
        assert_eq!(parse_allow_env_flag("--config=ci"), None);
    }

    #[test]
    fn user_allow_env_keeps_custom_var_visible() {
        // Without user override, DEPLOY_ENV would be redacted.
        let baseline = redact_flag("--action_env=DEPLOY_ENV=staging", &default_allow());
        assert_eq!(baseline, "--action_env=DEPLOY_ENV=<REDACTED>");

        // Event is self-describing — we redact using the ALLOW_ENV from the
        // same event. Simulate what redact_event does with UnstructuredCommandLine.
        let mut args = vec![
            "--build_metadata=ALLOW_ENV=DEPLOY_ENV,MY_*".to_string(),
            "--action_env=DEPLOY_ENV=staging".to_string(),
            "--action_env=MY_REGION=us-west-2".to_string(),
            "--action_env=SECRET_TOKEN=sk_abc".to_string(),
        ];
        let user_patterns = collect_allow_env(args.iter().map(|s| s.as_str()));
        assert_eq!(user_patterns, vec!["DEPLOY_ENV", "MY_*"]);
        let allow_env = effective_allow_env(&user_patterns);
        let modified = redact_string_vec(&mut args, &allow_env);
        assert!(modified);
        assert_eq!(args[1], "--action_env=DEPLOY_ENV=staging"); // kept
        assert_eq!(args[2], "--action_env=MY_REGION=us-west-2"); // kept via glob
        assert_eq!(args[3], "--action_env=SECRET_TOKEN=<REDACTED>"); // redacted
    }

    #[test]
    fn multiple_allow_env_flags_accumulate() {
        let args = vec![
            "--build_metadata=ALLOW_ENV=A,B",
            "--build_metadata=ALLOW_ENV=C",
        ];
        let patterns = collect_allow_env(args.iter().copied());
        assert_eq!(patterns, vec!["A", "B", "C"]);
    }

    #[test]
    fn event_honors_user_allow_env() {
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--build_metadata=ALLOW_ENV=DEPLOY_ENV".to_string(),
                    "--action_env=DEPLOY_ENV=prod".to_string(),
                    "--action_env=MY_SECRET=xyz".to_string(),
                ],
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        let Some(Payload::UnstructuredCommandLine(ucl)) = &ev.payload else {
            panic!("unexpected payload");
        };
        assert_eq!(ucl.args[1], "--action_env=DEPLOY_ENV=prod"); // kept via user allowlist
        assert_eq!(ucl.args[2], "--action_env=MY_SECRET=<REDACTED>"); // redacted
    }

    #[test]
    fn redact_command_args_scrubs_and_honors_inline_allowlist() {
        let args = [
            "build",
            "--action_env=DB_PASSWORD=hunter2", // redacted (value hidden)
            "--action_env=USER=alice",          // kept (default allowlist)
            "--build_metadata=ALLOW_ENV=MY_*",  // extends allowlist from the args themselves
            "--action_env=MY_TOKEN=abc",        // kept (matches inline MY_*)
            "--remote_header=Authorization: Bearer t0ken", // value redacted, name kept
            "//foo:bar",
        ];
        let out = redact_command_args(args.iter().copied());
        assert_eq!(
            out,
            vec![
                "build".to_string(),
                format!("--action_env=DB_PASSWORD={REDACTED}"),
                "--action_env=USER=alice".to_string(),
                "--build_metadata=ALLOW_ENV=MY_*".to_string(),
                "--action_env=MY_TOKEN=abc".to_string(),
                format!("--remote_header=Authorization:{REDACTED}"),
                "//foo:bar".to_string(),
            ]
        );
    }

    /// A header or env flag given as two arguments, as typed at a shell, and
    /// a flag carried in another's value.
    #[test]
    fn redact_command_args_takes_a_flag_and_its_value_as_two_args() {
        let args = [
            "--remote_header",
            "Authorization: Bearer t0ken",
            "--action_env",
            "DB_PASSWORD=hunter2",
            "--action_env",
            "USER=alice",
            "--bazel-flag=--remote_header=x-api-key=abc",
            "--bazel-flag=--action_env=TOKEN=abc",
            "--keep_going",
            "//foo:bar",
        ];
        assert_eq!(
            redact_command_args(args.iter().copied()),
            vec![
                "--remote_header".to_string(),
                format!("Authorization:{REDACTED}"),
                "--action_env".to_string(),
                format!("DB_PASSWORD={REDACTED}"),
                "--action_env".to_string(),
                "USER=alice".to_string(),
                format!("--bazel-flag=--remote_header=x-api-key={REDACTED}"),
                format!("--bazel-flag=--action_env=TOKEN={REDACTED}"),
                "--keep_going".to_string(),
                "//foo:bar".to_string(),
            ]
        );
        assert_eq!(
            redact_command_args(["build", "--remote_header"]),
            vec!["build", "--remote_header"],
            "a flag at the end, its value missing"
        );
    }

    /// An allowlisted variable (`ALLOW_ENV=MY_*`) named like a secret is
    /// hidden all the same where the args are shown; another keeps its
    /// value.
    #[test]
    fn shown_args_hide_an_allowlisted_secret_named_variable() {
        let got = redact_shown_args([
            "--build_metadata=ALLOW_ENV=MY_*",
            "--action_env=MY_TOKEN=leak",
            "--action_env=MY_VAR=kept",
        ]);
        assert_eq!(got[1], format!("--action_env=MY_TOKEN={REDACTED}"));
        assert_eq!(got[2], "--action_env=MY_VAR=kept");
    }

    /// What a screen shows of the flags: the stream's rules, then a setting
    /// named like a secret hidden wherever a flag carries it, the next
    /// arg's value after a secret-named flag with none, and a `key=value`
    /// string read as such a setting.
    #[test]
    fn shown_args_hide_secret_named_settings() {
        let r = REDACTED;
        let args = [
            "--remote_header=Authorization=Bearer abc",
            "--action_env=TOKEN=zzz",
            "--action_env=USER=alice",
            "--remote_cache=grpcs://u:p@host",
            "--define=API_TOKEN=d1",
            "--test_arg=--password=t1",
            "--copt=-DKEY=c1",
            "--define=mode=fast",
            "--test_arg=--password",
            "--test_arg=hunter2",
            "--test_arg=--token x9",
            "--google_default_credentials",
            "//keep:me",
            "--test_arg=--token",
            "--copt=-Ikept",
            "--test_arg=after",
            "--client_secret=s3",
            "--default_override=0:build=--define=API_TOKEN=o1",
            "--run_env=DB_PASSWORD=e1",
            "STABLE_API_TOKEN=tok-123",
            "BUILD_USER=alice",
        ];
        let want = [
            format!("--remote_header=Authorization={r}"),
            format!("--action_env=TOKEN={r}"),
            "--action_env=USER=alice".into(),
            format!("--remote_cache=grpcs://{r}@host"),
            format!("--define=API_TOKEN={r}"),
            format!("--test_arg=--password={r}"),
            format!("--copt=-DKEY={r}"),
            "--define=mode=fast".into(),
            "--test_arg=--password".into(),
            format!("--test_arg={r}"),
            format!("--test_arg=--token {r}"),
            "--google_default_credentials".into(),
            "//keep:me".into(),
            "--test_arg=--token".into(),
            "--copt=-Ikept".into(),
            "--test_arg=after".into(),
            format!("--client_secret={r}"),
            format!("--default_override=0:build=--define=API_TOKEN={r}"),
            format!("--run_env=DB_PASSWORD={r}"),
            format!("STABLE_API_TOKEN={r}"),
            "BUILD_USER=alice".into(),
        ];
        assert_eq!(redact_shown_args(args), want);
    }

    /// The authority ends at the path, query or fragment: an `@` past it is
    /// no login.
    #[test]
    fn a_login_may_hold_raw_specials_and_every_url_is_checked() {
        let r = REDACTED;
        for (url, want) in [
            (
                "grpcs://alice:p@ssw0rd@bes.example.com",
                format!("grpcs://{r}@bes.example.com"),
            ),
            (
                "https://ci:pa/ss@github.com/x",
                format!("https://{r}@github.com/x"),
            ),
            ("https://u:p?ss@h", format!("https://{r}@h")),
            ("https://u:p#ss@h/x", format!("https://{r}@h/x")),
            ("https://h:8080/path@x", "https://h:8080/path@x".to_string()),
            ("https://h.example/a@b", "https://h.example/a@b".to_string()),
            (
                "http://[::1]:8080/~me@x",
                "http://[::1]:8080/~me@x".to_string(),
            ),
            ("https://host:abc/https://u:p@x", format!("https://{r}@x")),
            ("https://a:b://c@host", format!("https://{r}@host")),
            (
                "a=https://h.example b=https://u:pw@h2.example",
                format!("a=https://h.example b=https://{r}@h2.example"),
            ),
        ] {
            assert_eq!(strip_url_creds(url), want, "{url}");
        }
    }

    /// No text panics it, however its URLs nest: every string of up to five
    /// of the pieces a URL is parsed by, and the redaction changes only what
    /// it found a login in.
    #[test]
    fn no_text_panics_the_url_redaction() {
        let pieces = ["://", "@", ":", "/", "?", "#", "a", "1", "[", "]", " ", "é"];
        let mut texts = vec![String::new()];
        for _ in 0..5 {
            texts = texts
                .iter()
                .flat_map(|t| pieces.iter().map(move |p| format!("{t}{p}")))
                .collect();
            for t in &texts {
                let out = strip_url_creds(t);
                assert!(t.contains('@') || out == t.as_str(), "{t:?} -> {out:?}");
            }
        }
    }

    #[test]
    fn url_creds_are_only_in_the_authority() {
        assert_eq!(
            strip_url_creds("https://ci.example.com?user=me@corp.com"),
            "https://ci.example.com?user=me@corp.com"
        );
        assert_eq!(
            strip_url_creds("https://h.example#a@b"),
            "https://h.example#a@b"
        );
        assert_eq!(
            strip_url_creds("https://u:p@h.example?x=1"),
            format!("https://{REDACTED}@h.example?x=1")
        );
    }

    /// The closure seeds its allowlist from all flags it's told about, then
    /// redacts one flag at a time (the shape `--announce-bazel-rc` needs),
    /// as a shown command line is: a secret-named setting hidden too,
    /// allowlisted or not, an rc entry's alike.
    #[test]
    fn redactor_scrubs_per_flag_and_honors_inline_allowlist() {
        let redact = redactor(["--build_metadata=ALLOW_ENV=MY_*"]);
        assert_eq!(
            redact("--remote_header=Authorization: Bearer t"),
            "--remote_header=Authorization:<REDACTED>"
        );
        assert_eq!(
            redact("--action_env=DB_PASSWORD=hunter2"),
            "--action_env=DB_PASSWORD=<REDACTED>"
        );
        assert_eq!(redact("--action_env=MY_VAR=abc"), "--action_env=MY_VAR=abc");
        assert_eq!(
            redact("--action_env=MY_TOKEN=abc"),
            "--action_env=MY_TOKEN=<REDACTED>"
        );
        assert_eq!(
            redact("--define=API_TOKEN=abc"),
            "--define=API_TOKEN=<REDACTED>"
        );
        assert_eq!(
            redact("--default_override=0:build=--define=API_TOKEN=abc"),
            "--default_override=0:build=--define=API_TOKEN=<REDACTED>"
        );
        assert_eq!(redact("--define=MODE=opt"), "--define=MODE=opt");
    }

    /// Each secret an rc file may hold is hidden in its
    /// `--default_override=0:<section>=` form exactly as the flag typed is,
    /// the prefix kept; settings that are no secret are kept, typed or not.
    #[test]
    fn shown_args_hide_an_rc_entry_as_the_flag_typed() {
        let r = REDACTED;
        let cases: [(&str, String); 10] = [
            ("--define=API_TOKEN=d1", format!("--define=API_TOKEN={r}")),
            (
                "--build_metadata=SECRET=m1",
                format!("--build_metadata=SECRET={r}"),
            ),
            ("--copt=-DPASSWORD=c1", format!("--copt=-DPASSWORD={r}")),
            ("--credential_helper=h1", format!("--credential_helper={r}")),
            (
                "--google_credentials=/tmp/g1.json",
                format!("--google_credentials={r}"),
            ),
            (
                "--bes_results_url=https://r.example/inv?token=u1&x=1",
                format!("--bes_results_url=https://r.example/inv?token={r}&x=1"),
            ),
            ("--jobs=4", "--jobs=4".into()),
            ("--define=MODE=opt", "--define=MODE=opt".into()),
            ("--copt=-O2", "--copt=-O2".into()),
            (
                "--bes_results_url=https://r.example/inv?x=1",
                "--bes_results_url=https://r.example/inv?x=1".into(),
            ),
        ];
        for section in ["build", "common", "test:ci"] {
            let prefix = format!("--default_override=0:{section}=");
            for (typed, want) in &cases {
                assert_eq!(&redact_shown_args([*typed])[0], want, "{typed}");
                let wrapped = format!("{prefix}{typed}");
                assert_eq!(
                    redact_shown_args([wrapped.as_str()])[0],
                    format!("{prefix}{want}"),
                    "{wrapped}"
                );
            }
        }
    }

    /// A secret-named flag with no value of its own hides the next one's,
    /// two rc entries as two typed flags.
    #[test]
    fn shown_args_hide_a_value_given_in_the_next_rc_entry() {
        let got = redact_shown_args([
            "--default_override=0:build=--test_arg=--password",
            "--default_override=0:build=--test_arg=hunter2",
            "--default_override=0:build=--test_arg=after",
        ]);
        assert_eq!(
            got,
            [
                "--default_override=0:build=--test_arg=--password".to_string(),
                format!("--default_override=0:build=--test_arg={REDACTED}"),
                "--default_override=0:build=--test_arg=after".to_string(),
            ]
        );
    }

    /// The stream keeps a secret-named setting for its backend, an rc
    /// entry's as a typed one's, but not a URL's query token.
    #[test]
    fn the_stream_hides_a_url_token_and_keeps_a_secret_named_setting() {
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--default_override=0:build=--define=API_TOKEN=d1".into(),
                    "--define=API_TOKEN=d2".into(),
                    "--default_override=0:build=--bes_results_url=https://r.example/i?token=u1"
                        .into(),
                    "--bes_results_url=https://r.example/i?token=u2".into(),
                ],
            })),
            ..Default::default()
        };
        assert!(redact_event(&mut ev));
        let Some(Payload::UnstructuredCommandLine(ucl)) = ev.payload else {
            panic!("payload");
        };
        assert_eq!(
            ucl.args,
            [
                "--default_override=0:build=--define=API_TOKEN=d1".to_string(),
                "--define=API_TOKEN=d2".to_string(),
                format!(
                    "--default_override=0:build=--bes_results_url=https://r.example/i?token={REDACTED}"
                ),
                format!("--bes_results_url=https://r.example/i?token={REDACTED}"),
            ]
        );
    }

    /// What a shown command line hides, value by value, for a copy scrubbed
    /// by value: none of what it keeps, nor a value always safe to show.
    #[test]
    fn shown_secrets_are_the_values_a_shown_command_line_hides() {
        let got = shown_secrets([
            "--default_override=0:build=--define=API_TOKEN=rcTok1",
            "--build_metadata=SECRET=meta2",
            "--remote_header=Authorization: Bearer hdr3",
            "--bes_results_url=https://u:pw4@r.example/i?token=url5&x=1&key=url6",
            "--define=USE_AUTH=true",
            "--define=MODE=opt",
            "--jobs=4",
            "--define=API_TOKEN=rcTok1",
            "--test_arg=--password",
            "--test_arg=pair7",
        ]);
        assert_eq!(
            got,
            [
                "rcTok1",
                "meta2",
                " Bearer hdr3",
                "u:pw4",
                "url5",
                "url6",
                "pair7"
            ]
        );
    }

    /// A name reads as a secret's when one of its words ends with a secret
    /// word, not when one only starts with one.
    #[test]
    fn secret_names_are_read_by_word() {
        for name in [
            "API_TOKEN",
            "--password",
            "-DKEY",
            "-DPASSWORD",
            "--client_secret",
            "credential_helper",
            "google_credentials",
            "apiKey",
            "NPM_AUTHTOKEN",
            "AUTHORIZATION",
            "X-Amz-Security-Token",
            "SESSION_ID",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "COMMIT_AUTHOR",
            "COMMIT_AUTHOR_EMAIL",
            "bes_keywords",
            "keyword",
            "MODE",
            "BUILD_USER",
            "jobs",
            "",
        ] {
            assert!(!secret_name(name), "{name}");
        }
    }

    /// `replaced` reads back the spans a redaction replaced, and nothing
    /// from text that is no such copy.
    #[test]
    fn replaced_reads_back_what_each_marker_stands_for() {
        let r = REDACTED;
        assert_eq!(replaced("a=b", "a=b"), Vec::<&str>::new());
        assert_eq!(replaced("k=secret", &format!("k={r}")), ["secret"]);
        assert_eq!(
            replaced("x://s1@h?t=s2&y=1", &format!("x://{r}@h?t={r}&y=1")),
            ["s1", "s2"]
        );
        assert_eq!(replaced("abc", &format!("zz{r}")), Vec::<&str>::new());
        assert_eq!(replaced("ab", &format!("ab{r}b")), Vec::<&str>::new());
    }

    /// A query or fragment parameter named like a secret, or a signature's,
    /// is a URL credential wherever the URL is, a URL in another's value
    /// too; others, and a query without one, are kept.
    #[test]
    fn a_url_query_secret_is_redacted() {
        let r = REDACTED;
        for (url, want) in [
            (
                "https://r.example/i?token=t1&x=1".to_string(),
                format!("https://r.example/i?token={r}&x=1"),
            ),
            (
                "grpcs://cache.example?api_key=k1".into(),
                format!("grpcs://cache.example?api_key={r}"),
            ),
            (
                "https://b.s3.example/o?X-Amz-Credential=c1&X-Amz-Signature=s1&X-Amz-Expires=60"
                    .into(),
                format!(
                    "https://b.s3.example/o?X-Amz-Credential={r}&X-Amz-Signature={r}&X-Amz-Expires=60"
                ),
            ),
            (
                "https://a.blob.example/c?sv=2024&sig=s2".into(),
                format!("https://a.blob.example/c?sv=2024&sig={r}"),
            ),
            (
                "https://app.example/cb#access_token=a1&state=x".into(),
                format!("https://app.example/cb#access_token={r}&state=x"),
            ),
            (
                "https://u:p@h.example/i?password=p2;page=2".into(),
                format!("https://{r}@h.example/i?password={r};page=2"),
            ),
            (
                "https://h.example/?next=https://u:p@i.example&token=t3".into(),
                format!("https://h.example/?next=https://{r}@i.example&token={r}"),
            ),
            (
                "see https://h.example/?token=t4 then https://g.example/?id=7".into(),
                format!("see https://h.example/?token={r} then https://g.example/?id=7"),
            ),
            (
                "https://h.example/?token=&x=1".into(),
                "https://h.example/?token=&x=1".into(),
            ),
            (
                format!("https://h.example/?token={r}"),
                format!("https://h.example/?token={r}"),
            ),
            (
                "https://h.example/a=token?page=2&sort=asc#top".into(),
                "https://h.example/a=token?page=2&sort=asc#top".into(),
            ),
            ("token=t5 no url".into(), "token=t5 no url".into()),
        ] {
            assert_eq!(strip_url_creds(&url), want, "{url}");
        }
    }
}
