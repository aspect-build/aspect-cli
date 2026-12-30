//! Secret redaction for Build Event Protocol events and every shown command
//! line.
//!
//! Bazel's BEP stream faithfully echoes back every command-line flag the user
//! (or CI) passed, including values that frequently carry credentials:
//! `--remote_header=Authorization: Bearer <token>`,
//! `--bes_backend=grpcs://user:password@host:port`,
//! `--action_env=DEPLOY_TOKEN=<secret>`, etc. Without redaction, those secrets
//! flow downstream to every BES sink — the gRPC forwarder, file dumps uploaded
//! as artifacts, `bazel.build_events.iterator()` handles. We don't want that.
//!
//! This module rewrites events in place before fan-out ([`redact_event`]), so
//! every downstream consumer sees a scrubbed stream. Secrets never leave the
//! process.
//!
//! User-configurable allowlist: the user can pass
//! `--build_metadata=ALLOW_ENV=MY_VAR,OTHER_*` on the Bazel command to extend
//! (not replace) the default allowlist. We extract that flag from the same
//! event we're redacting — command-line events carry the flag in their own
//! args list, so there's no ordering dependency on BuildMetadata arrival.
//! Glob patterns (`*`, `?`) are supported.
//!
//! A single flag ([`redact_flag`]) is redacted in its `--name=value` form,
//! which is how BEP spells every flag: a header's value, an env var's not on
//! the allowlist, a URL's credentials (its login and any query parameter
//! named like a secret, [`redact_url_creds`]). A flag carried in another's
//! value (`--bazel-flag=--remote_header=…`) is redacted as itself, and so is
//! the flag an rc entry is restated as (`--default_override=N:section=<flag>`,
//! [`map_override_payload`]), the wrapper kept. A command line's arguments
//! are read together, so a header's or an env var's value given as the next
//! one is hidden too, and so is a fetched URL's login.
//!
//! Anything that shows or keeps a command line (the task history, the
//! `--announce-bazel-*` lines, the terminal UI, check runs, the exported
//! telemetry, through [`redact_shown_args`], [`redactor`] and
//! `bazel.redact_flags`) also hides what any setting named like a secret
//! holds (`--define=API_TOKEN=…`, [`secret_name`]), which the stream keeps
//! for its backend. The copy of the stream a screen shows (the task
//! history's) gets that rule too, by structure ([`redact_event_shown`]:
//! command lines, parsed options, action command lines, build metadata,
//! workspace status, make variables), and is scrubbed by value of the
//! secrets they hide that read as credentials, wherever else in it they are
//! ([`values_to_scrub`], [`token_shaped`], [`scrub_encoded`]).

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

/// Whether `name` (a flag's, no leading `--`) is a header flag's: one of
/// [`HEADER_OPTION_NAMES`], spelled with `_` or `-` (the CLI's own
/// `--bes-header`). Only those: a tool's `--header-filter` or
/// `--header_out` in an action's command line holds no header.
fn is_header_flag(name: &str) -> bool {
    HEADER_OPTION_NAMES.iter().any(|h| {
        h.len() == name.len()
            && h.bytes()
                .zip(name.bytes())
                .all(|(a, b)| a == b || (a == b'_' && b == b'-'))
    })
}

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

/// Setting and metadata names of who wrote a commit or what it says, which
/// CI runners pass as build metadata and every check run shows: never read
/// as a secret's ([`secret_name`]), though most hold `auth`, and their
/// values never read for one (a commit's subject may say `token`). Exact
/// names only; a flag's name (`--commit_author`) is none of them.
const NOT_SECRET_KEYS: &[&str] = &[
    "COMMIT_AUTHOR",
    "COMMIT_AUTHOR_NAME",
    "COMMIT_AUTHOR_EMAIL",
    "COMMIT_MESSAGE",
    "BUILDKITE_BUILD_AUTHOR",
    "BUILDKITE_BUILD_AUTHOR_EMAIL",
    "CI_COMMIT_AUTHOR",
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
/// common case is a cheap payload-kind check that returns false
/// immediately; a fetch the event names (its id, its children) has its
/// URL's credentials hidden whatever its kind ([`redact_fetch_ids`]). A
/// command line's arguments are read together, so a header's or an env
/// var's value given as the next one (`--remote_header x-api-key=…`) is
/// hidden as its flag's, in a structured option's `--name value` too.
pub fn redact_event(event: &mut BuildEvent) -> bool {
    let fetched = redact_fetch_ids(event);
    let Some(payload) = event.payload.as_mut() else {
        return fetched;
    };
    let modified = match payload {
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
                if let Cow::Owned(s) = redact_url_creds(&item.value) {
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
                    if let Cow::Owned(s) = redact_url_creds(value) {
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
    };
    modified || fetched
}

/// `event` as a copy of the stream that a screen shows (the task
/// history's) keeps it, when that differs from the stream ([`redact_event`]
/// having run, which hides a fetched URL's credentials too): a command line
/// (an option given as two arguments, `--test_arg x`, read as two), its
/// options as parsed, an action's command line, the build metadata, the
/// workspace status and a configuration's make variables (every
/// `--define`) redacted as any shown command line is
/// ([`redact_shown_args`]; an entry as its `key=value` setting). None for
/// any other event, and for one with nothing more to hide; an action's is
/// only copied when it changes.
///
/// `given` is the event as Bazel wrote it, before the stream's rules, where
/// those changed it: each of those texts is then also read as given, and
/// hides what either reading hides ([`hidden_union`]), as a stream
/// redaction can take a secret word out of a name (a URL's login in an env
/// var's key) that the name's value is hidden for.
pub fn redact_event_shown(event: &BuildEvent, given: Option<&BuildEvent>) -> Option<BuildEvent> {
    let shown = redact_event_shown_as_is(event);
    let Some(given) = given else {
        return shown;
    };
    let Some(given_shown) = redact_event_shown_as_is(given) else {
        return shown;
    };
    let given_texts = redactable_texts(given);
    let given_shown_texts = redactable_texts(&given_shown);
    let mut out = shown.unwrap_or_else(|| event.clone());
    let mut changed = false;
    for (id, text) in redactable_texts_mut(&mut out) {
        if let (Some(g), Some(gs)) = (given_texts.get(&id), given_shown_texts.get(&id))
            && gs != g
        {
            let union = hidden_union(g, &[text.as_str(), gs]);
            changed |= set_if_changed(text, union);
        }
    }
    (changed || out != *event).then_some(out)
}

/// Where a text [`redact_event_shown`] may change sits in an event's
/// payload: its field, and its index or key there.
type TextId = (&'static str, String);

/// The texts of `event`'s payload [`redact_event_shown`] may change, by
/// where they sit ([`TextId`]).
fn redactable_texts<'a>(event: &'a BuildEvent) -> std::collections::HashMap<TextId, &'a str> {
    let mut out = std::collections::HashMap::new();
    let mut add = |field: &'static str, at: String, text: &'a str| {
        out.insert((field, at), text);
    };
    match event.payload.as_ref() {
        Some(Payload::Action(a)) => a
            .command_line
            .iter()
            .enumerate()
            .for_each(|(i, t)| add("action", i.to_string(), t)),
        Some(Payload::UnstructuredCommandLine(u)) => u
            .args
            .iter()
            .enumerate()
            .for_each(|(i, t)| add("args", i.to_string(), t)),
        Some(Payload::StructuredCommandLine(cl)) => {
            for (s, section) in cl.sections.iter().enumerate() {
                match &section.section_type {
                    Some(SectionType::ChunkList(c)) => c
                        .chunk
                        .iter()
                        .enumerate()
                        .for_each(|(i, t)| add("chunk", format!("{s}/{i}"), t)),
                    Some(SectionType::OptionList(l)) => {
                        for (i, o) in l.option.iter().enumerate() {
                            add("combined", format!("{s}/{i}"), &o.combined_form);
                            add("value", format!("{s}/{i}"), &o.option_value);
                        }
                    }
                    None => {}
                }
            }
        }
        Some(Payload::OptionsParsed(o)) => {
            for (field, list) in [
                ("startup", &o.startup_options),
                ("explicit_startup", &o.explicit_startup_options),
                ("cmd_line", &o.cmd_line),
                ("explicit_cmd_line", &o.explicit_cmd_line),
            ] {
                list.iter()
                    .enumerate()
                    .for_each(|(i, t)| add(field, i.to_string(), t));
            }
        }
        Some(Payload::BuildMetadata(b)) => b
            .metadata
            .iter()
            .for_each(|(k, v)| add("metadata", k.clone(), v)),
        Some(Payload::WorkspaceStatus(w)) => w
            .item
            .iter()
            .enumerate()
            .for_each(|(i, item)| add("status", format!("{i}/{}", item.key), &item.value)),
        Some(Payload::Configuration(c)) => c
            .make_variable
            .iter()
            .for_each(|(k, v)| add("make", k.clone(), v)),
        _ => {}
    }
    out
}

/// [`redactable_texts`], to change them.
fn redactable_texts_mut(event: &mut BuildEvent) -> Vec<(TextId, &mut String)> {
    let mut out: Vec<(TextId, &mut String)> = vec![];
    match event.payload.as_mut() {
        Some(Payload::Action(a)) => a
            .command_line
            .iter_mut()
            .enumerate()
            .for_each(|(i, t)| out.push((("action", i.to_string()), t))),
        Some(Payload::UnstructuredCommandLine(u)) => u
            .args
            .iter_mut()
            .enumerate()
            .for_each(|(i, t)| out.push((("args", i.to_string()), t))),
        Some(Payload::StructuredCommandLine(cl)) => {
            for (s, section) in cl.sections.iter_mut().enumerate() {
                match &mut section.section_type {
                    Some(SectionType::ChunkList(c)) => c
                        .chunk
                        .iter_mut()
                        .enumerate()
                        .for_each(|(i, t)| out.push((("chunk", format!("{s}/{i}")), t))),
                    Some(SectionType::OptionList(l)) => {
                        for (i, o) in l.option.iter_mut().enumerate() {
                            out.push((("combined", format!("{s}/{i}")), &mut o.combined_form));
                            out.push((("value", format!("{s}/{i}")), &mut o.option_value));
                        }
                    }
                    None => {}
                }
            }
        }
        Some(Payload::OptionsParsed(o)) => {
            for (field, list) in [
                ("startup", &mut o.startup_options),
                ("explicit_startup", &mut o.explicit_startup_options),
                ("cmd_line", &mut o.cmd_line),
                ("explicit_cmd_line", &mut o.explicit_cmd_line),
            ] {
                list.iter_mut()
                    .enumerate()
                    .for_each(|(i, t)| out.push(((field, i.to_string()), t)));
            }
        }
        Some(Payload::BuildMetadata(b)) => b
            .metadata
            .iter_mut()
            .for_each(|(k, v)| out.push((("metadata", k.clone()), v))),
        Some(Payload::WorkspaceStatus(w)) => {
            for (i, item) in w.item.iter_mut().enumerate() {
                out.push((("status", format!("{i}/{}", item.key)), &mut item.value));
            }
        }
        Some(Payload::Configuration(c)) => c
            .make_variable
            .iter_mut()
            .for_each(|(k, v)| out.push((("make", k.clone()), v))),
        _ => {}
    }
    out
}

/// [`redact_event_shown`] reading `event`'s texts as they are.
fn redact_event_shown_as_is(event: &BuildEvent) -> Option<BuildEvent> {
    let shown = |v: &[String]| redact_shown_args(v.iter().map(String::as_str), &[]);
    match event.payload.as_ref()? {
        Payload::Action(action) => {
            let new = shown(&action.command_line);
            if new == action.command_line {
                return None;
            }
            let mut event = event.clone();
            if let Some(Payload::Action(action)) = event.payload.as_mut() {
                action.command_line = new;
            }
            return Some(event);
        }
        Payload::UnstructuredCommandLine(_)
        | Payload::StructuredCommandLine(_)
        | Payload::OptionsParsed(_)
        | Payload::BuildMetadata(_)
        | Payload::WorkspaceStatus(_)
        | Payload::Configuration(_) => {}
        _ => return None,
    }
    let mut event = event.clone();
    let changed = match event.payload.as_mut()? {
        Payload::UnstructuredCommandLine(ucl) => {
            let new = shown(&ucl.args);
            set_each_changed(&mut ucl.args, new)
        }
        Payload::StructuredCommandLine(cl) => {
            let mut changed = false;
            for section in &mut cl.sections {
                match section.section_type.as_mut() {
                    Some(SectionType::ChunkList(chunks)) => {
                        let new = shown(&chunks.chunk);
                        changed |= set_each_changed(&mut chunks.chunk, new);
                    }
                    Some(SectionType::OptionList(list)) => {
                        let new = redact_combined_forms(&list.option, |args| {
                            redact_shown_args(args.iter().copied(), &[])
                        });
                        for (opt, combined) in list.option.iter_mut().zip(new) {
                            if combined != opt.combined_form {
                                let value = option_value_of(&opt.option_name, &combined);
                                changed |= set_if_changed(&mut opt.option_value, value);
                                changed |= set_if_changed(&mut opt.combined_form, combined);
                            }
                        }
                    }
                    None => {}
                }
            }
            changed
        }
        Payload::OptionsParsed(op) => {
            let all: Vec<&str> = [
                &op.startup_options,
                &op.explicit_startup_options,
                &op.cmd_line,
                &op.explicit_cmd_line,
            ]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
            let user_patterns = collect_allow_env(all.iter().copied());
            let allow_env = effective_allow_env(&user_patterns);
            let mut changed = false;
            for list in [
                &mut op.startup_options,
                &mut op.explicit_startup_options,
                &mut op.cmd_line,
                &mut op.explicit_cmd_line,
            ] {
                let args: Vec<&str> = list.iter().map(String::as_str).collect();
                let new = redact_shown_with(&args, &allow_env);
                changed |= set_each_changed(list, new);
            }
            changed
        }
        Payload::BuildMetadata(bm) => {
            let mut changed = false;
            for (key, value) in bm.metadata.iter_mut() {
                changed |= redact_entry_in_place(key, value);
            }
            changed
        }
        Payload::WorkspaceStatus(ws) => {
            let mut changed = false;
            for item in &mut ws.item {
                changed |= redact_entry_in_place(&item.key, &mut item.value);
            }
            changed
        }
        Payload::Configuration(config) => {
            let mut changed = false;
            for (key, value) in config.make_variable.iter_mut() {
                changed |= redact_entry_in_place(key, value);
            }
            changed
        }
        _ => false,
    };
    changed.then_some(event)
}

/// Hide `value`, a workspace status, build metadata or make variable
/// entry's, as [`redact_entry`] shows it. True if it changed.
fn redact_entry_in_place(key: &str, value: &mut String) -> bool {
    let shown = redact_entry(key, value);
    set_if_changed(value, shown)
}

/// `value`, a workspace status, build metadata or make variable entry's,
/// as anything that shows it may: as [`redact_shown_args`] hides the
/// setting `key=value`, the command line some CI runners keep in
/// `EXPLICIT_COMMAND_LINE` among them ([`hide_setting_or_command_line`]).
pub fn redact_entry(key: &str, value: &str) -> String {
    let setting = format!("{key}={value}");
    let shown = redact_shown_args([setting.as_str()], &[]).remove(0);
    match shown.strip_prefix(&format!("{key}=")) {
        Some(shown) => shown.to_owned(),
        None => REDACTED.to_owned(),
    }
}

/// Set each of `old` to its counterpart in `new`; true if any differed.
fn set_each_changed(old: &mut [String], new: Vec<String>) -> bool {
    old.iter_mut()
        .zip(new)
        .fold(false, |changed, (o, n)| set_if_changed(o, n) || changed)
}

/// Set `old` to `new`; true if they differed.
fn set_if_changed(old: &mut String, new: String) -> bool {
    if *old == new {
        return false;
    }
    *old = new;
    true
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

/// `v`, a command line's arguments, by the stream's rules
/// ([`redact_command_args`]), a value given as the next argument included.
/// True if any changed.
fn redact_string_vec(v: &mut [String], allow_env: &[&str]) -> bool {
    let args: Vec<&str> = v.iter().map(String::as_str).collect();
    let new = redact_command_args(&args, allow_env);
    set_each_changed(v, new)
}

fn redact_command_line(cl: &mut CommandLine, allow_env: &[&str]) -> bool {
    let mut modified = false;
    for section in cl.sections.iter_mut() {
        let Some(section_type) = section.section_type.as_mut() else {
            continue;
        };
        match section_type {
            SectionType::ChunkList(cl) => {
                modified |= redact_string_vec(&mut cl.chunk, allow_env);
            }
            SectionType::OptionList(ol) => {
                let new =
                    redact_combined_forms(&ol.option, |args| redact_command_args(args, allow_env));
                for (opt, combined) in ol.option.iter_mut().zip(new) {
                    let value = redact_option_value(&opt.option_name, &opt.option_value, allow_env);
                    if let Cow::Owned(value) = value {
                        opt.option_value = value;
                        modified = true;
                    }
                    modified |= set_if_changed(&mut opt.combined_form, combined);
                }
            }
        }
    }
    modified
}

/// The combined forms of `options` redacted by `redact`, one per option.
/// An option given as two arguments (`--test_arg x`,
/// `--remote_header x-api-key=…`) is written as one string with a space;
/// it is redacted as the one argument `--name=value`, so its value is read
/// as its flag's and never as a flag of its own (`--test_arg
/// --remote_header`), and written back with its space; and as the one
/// string it is too, hiding what either reading hides ([`hidden_union`]),
/// as a flag after the space and an `=` reads as itself there
/// (`--test_arg FOO=--remote_header=…`).
fn redact_combined_forms(
    options: &[CmdOption],
    redact: impl Fn(&[&str]) -> Vec<String>,
) -> Vec<String> {
    let spaced: Vec<Option<&str>> = options
        .iter()
        .map(|opt| {
            opt.combined_form
                .strip_prefix("--")?
                .strip_prefix(opt.option_name.as_str())?
                .strip_prefix(' ')
        })
        .collect();
    let joined: Vec<String> = options
        .iter()
        .zip(&spaced)
        .map(|(opt, value)| match value {
            Some(value) => format!("--{}={value}", opt.option_name),
            None => opt.combined_form.clone(),
        })
        .collect();
    let args: Vec<&str> = joined.iter().map(String::as_str).collect();
    redact(&args)
        .into_iter()
        .zip(options.iter().zip(&spaced))
        .map(|(redacted, (opt, value))| match value {
            None => redacted,
            Some(_) => {
                let flag = format!("--{}", opt.option_name);
                let spaced = match redacted.strip_prefix(&format!("{flag}=")) {
                    Some(v) => format!("{flag} {v}"),
                    None => format!("{flag} {REDACTED}"),
                };
                let whole = redact(&[opt.combined_form.as_str()]).remove(0);
                hidden_union(&opt.combined_form, &[&spaced, &whole])
            }
        })
        .collect()
}

/// The value an option's redacted combined form `combined` gives it: what
/// follows `--<name>=` or `--<name> `, or the whole value hidden where
/// neither starts it.
fn option_value_of(name: &str, combined: &str) -> String {
    let flag = format!("--{name}");
    combined
        .strip_prefix(&flag)
        .and_then(|rest| rest.strip_prefix(['=', ' ']))
        .map_or_else(|| REDACTED.to_owned(), str::to_owned)
}

/// The URL of each fetch `event` names (its own id's, its children's) with
/// its credentials hidden ([`redact_url_creds`]), as a `--registry` or a
/// repository's URL may hold them. True if any changed.
fn redact_fetch_ids(event: &mut BuildEvent) -> bool {
    use axl_proto::build_event_stream::build_event_id::Id;
    let mut modified = false;
    for id in event.id.iter_mut().chain(event.children.iter_mut()) {
        if let Some(Id::Fetch(fetch)) = id.id.as_mut()
            && let Cow::Owned(url) = redact_url_creds(&fetch.url)
        {
            fetch.url = url;
            modified = true;
        }
    }
    modified
}

/// A whole command-line arg list by the stream's rules, each arg scrubbed by
/// [`redact_flag`] with `allow_env` (the env-passthrough allowlist): the
/// first pass of [`redact_shown_args`]. A header or env-passthrough flag
/// with no `=`, typed or an rc entry's (`--default_override=N:section=`),
/// takes the next argument as its value, which is redacted as that flag's
/// would be, and as itself too ([`redact_flag`]). After a typed flag the
/// whole argument is that value, so an rc entry given as it is hidden from
/// its first `=` on; after an rc entry's (`build --remote_header
/// x-api-key=…` in a `.bazelrc`), an rc entry's option is, its wrapper kept
/// ([`map_override_payload`]). Such a flag taken as another's value takes
/// the next argument too, so a value is never left to show for its flag
/// having been read as a value itself.
fn redact_command_args(args: &[&str], allow_env: &[&str]) -> Vec<String> {
    let mut takes_value: Option<(&str, bool)> = None;
    args.iter()
        .map(|&a| {
            let value_of = takes_value.take();
            if let Some(name) = innermost_option(a).strip_prefix("--")
                && stream_takes_value(name)
            {
                takes_value = Some((name, a.starts_with("--") && a[2..] == *name));
            }
            let flag = redact_flag(a, allow_env);
            match value_of {
                Some((name, true)) => redact_option_value(name, &flag, allow_env).into_owned(),
                Some((name, false)) => {
                    map_override_payload(&flag, |value| redact_option_value(name, value, allow_env))
                        .into_owned()
                }
                None => flag.into_owned(),
            }
        })
        .collect()
}

/// Whether the stream's rules read the next argument after `--<name>` (a
/// header or env-passthrough flag given with no `=`) as its value.
fn stream_takes_value(name: &str) -> bool {
    is_header_flag(name) || ENV_VAR_OPTION_NAMES.contains(&name)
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
/// secret: one of [`SECRET_WORDS`] is in it, whatever its case, and it is
/// none of [`NOT_SECRET_KEYS`].
fn secret_name(name: &str) -> bool {
    if NOT_SECRET_KEYS.contains(&name) {
        return false;
    }
    let mut buf = [0u8; 256];
    if !name.is_ascii() || name.len() > buf.len() {
        let lower = name.to_lowercase();
        return SECRET_WORDS.iter().any(|w| lower.contains(w));
    }
    let lower = &mut buf[..name.len()];
    lower.copy_from_slice(name.as_bytes());
    lower.make_ascii_lowercase();
    SECRET_WORDS
        .iter()
        .any(|w| memchr::memmem::find(lower, w.as_bytes()).is_some())
}

/// A command line as anything that shows or keeps it may: Bazel's command
/// line in the task history and in the `--announce-bazel-*` lines, the
/// terminal UI, check runs (through `bazel.redact_flags`) and the exported
/// telemetry. The stream's rules ([`redact_command_args`]), then what a
/// setting named like a secret (`SECRET_WORDS`) holds hidden, which the
/// stream keeps for its backend; the `ALLOW_ENV` allowlist read from the
/// args themselves, and widened by `allow_env`, glob patterns, as a
/// `--build_metadata=ALLOW_ENV=` among them would (for a caller that read
/// the build's `ALLOW_ENV` apart from its flags; most pass none). One
/// string out per string in.
pub fn redact_shown_args<'a>(
    args: impl IntoIterator<Item = &'a str>,
    allow_env: &[String],
) -> Vec<String> {
    let args: Vec<&str> = args.into_iter().collect();
    let mut user_patterns = collect_allow_env(args.iter().copied());
    user_patterns.extend(allow_env.iter().cloned());
    redact_shown_with(&args, &effective_allow_env(&user_patterns))
}

/// [`redact_shown_args`] with `allow_env` as the allowlist. Besides the
/// stream's rules it hides what a setting named like a secret holds,
/// whatever flag carries it ([`secret_setting_cut`]): `--client_secret=x`,
/// `--define=API_TOKEN=x`, `--test_arg=--password=x`, `--copt=-DKEY=x`,
/// `--test_arg=--token x`, and a positional `API_TOKEN=x` (a workspace
/// status or build metadata entry, given as `key=value`). A flag whose value
/// is a secret-named flag with none of its own (`--test_arg=--password`)
/// hides the next arg's value when that is the same flag again
/// (`--test_arg=hunter2`). A bare flag never takes the next arg: a boolean
/// one (`--google_default_credentials`) has none. An rc entry
/// (`--default_override=N:section=<option>`) is hidden as its option typed
/// would be ([`map_override_payload`]), and as the argument it is too.
///
/// The rule reads each argument both as given and as the stream's rules
/// leave it, and hides what either reading hides ([`hidden_union`]): a
/// stream redaction can take a secret word out of a name (a URL's login in
/// an env var's key) that the name's value is hidden for.
fn redact_shown_with(args: &[&str], allow_env: &[&str]) -> Vec<String> {
    let mut owner: Option<String> = None;
    redact_command_args(args, allow_env)
        .into_iter()
        .zip(args)
        .map(|(arg, &given)| {
            let owned_by = owner.take();
            if !arg.contains('=') && !given.contains('=') {
                return arg;
            }
            if arg == given {
                owner = owner_of_next(innermost_option(given));
                return shown_arg(given, owned_by.as_deref(), allow_env).into_owned();
            }
            owner = owner_of_next(innermost_option(given))
                .or_else(|| owner_of_next(innermost_option(&arg)));
            let on_stream = shown_arg(&arg, owned_by.as_deref(), allow_env);
            let on_given = shown_arg(given, owned_by.as_deref(), allow_env);
            if on_given == given {
                return on_stream.into_owned();
            }
            hidden_union(given, &[&on_stream, &on_given])
        })
        .collect()
}

/// `text`, one argument, with what the shown rule hides of it hidden, the
/// stream's rules aside: all its value when its flag is `owned_by` (the
/// flag the argument before made a secret's), else what a secret-named
/// setting in it holds ([`hide_setting_or_command_line`]), an rc entry read as its
/// option ([`map_override_payload`]).
fn shown_arg<'a>(text: &'a str, owned_by: Option<&str>, allow_env: &[&str]) -> Cow<'a, str> {
    if let Some((outer, _)) = text.split_once('=')
        && owned_by == Some(outer)
    {
        return Cow::Owned(format!("{outer}={REDACTED}"));
    }
    map_override_payload(text, |option| match option.split_once('=') {
        Some((name, _)) if owned_by == Some(name) => Cow::Owned(format!("{name}={REDACTED}")),
        Some(_) => hide_setting_or_command_line(option, allow_env),
        None => Cow::Borrowed(option),
    })
}

/// `given` with every span hidden that any of `copies` hides, each a copy
/// of `given` with spans replaced by [`REDACTED`] ([`hidden_ranges`]),
/// overlapping and touching spans hidden as one. Where a copy is no such
/// copy (an `EXPLICIT_COMMAND_LINE` written out again), all of `given`
/// from the first place any copy differs from it.
fn hidden_union(given: &str, copies: &[&str]) -> String {
    let mut ranges: Vec<std::ops::Range<usize>> = vec![];
    for copy in copies {
        let Some(hidden) = hidden_ranges(given, copy) else {
            let mut same = copies
                .iter()
                .map(|c| {
                    given
                        .bytes()
                        .zip(c.bytes())
                        .take_while(|(a, b)| a == b)
                        .count()
                })
                .min()
                .unwrap_or(0);
            while !given.is_char_boundary(same) {
                same -= 1;
            }
            return format!("{}{REDACTED}", &given[..same]);
        };
        ranges.extend(hidden);
    }
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut out = String::with_capacity(given.len());
    let mut copied = 0;
    let mut open: Option<std::ops::Range<usize>> = None;
    for r in ranges {
        match &mut open {
            Some(o) if r.start <= o.end => o.end = o.end.max(r.end),
            _ => {
                if let Some(o) = open.replace(r) {
                    out.push_str(&given[copied..o.start]);
                    out.push_str(REDACTED);
                    copied = o.end;
                }
            }
        }
    }
    if let Some(o) = open {
        out.push_str(&given[copied..o.start]);
        out.push_str(REDACTED);
        copied = o.end;
    }
    out.push_str(&given[copied..]);
    out
}

/// The flag whose next value `option` makes a secret, when its value is a
/// secret-named flag with none of its own (`--test_arg` for
/// `--test_arg=--password`), or when the stream's rules hid all its value
/// (`--copt=<REDACTED>`, a value read as the previous flag's), which may
/// have been such a flag. [`redact_shown_with`] asks it of an option both
/// as given and as the stream's rules leave it, so the stream hiding part
/// of it never leaves the next value shown, where the text as given is not
/// at hand (a live surface reading the stream) too.
fn owner_of_next(option: &str) -> Option<String> {
    let (name, value) = option.split_once('=')?;
    let flag = !value.contains(['=', ' ']) && value.starts_with('-') && secret_name(value);
    (flag || value == REDACTED).then(|| name.to_owned())
}

/// The command line a CI runner keeps in `EXPLICIT_COMMAND_LINE` that
/// `option` carries, as a build metadata flag
/// (`--build_metadata=EXPLICIT_COMMAND_LINE=…`) or as the entry itself
/// (`EXPLICIT_COMMAND_LINE=…`).
fn explicit_command_line(option: &str) -> Option<&str> {
    option
        .strip_prefix("--build_metadata=")
        .unwrap_or(option)
        .strip_prefix(EXPLICIT_COMMAND_LINE_KEY)?
        .strip_prefix('=')
}

/// The arguments of `command_line`, an `EXPLICIT_COMMAND_LINE`: a JSON
/// list, else one string split at whitespace.
fn explicit_command_line_args(command_line: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(command_line)
        .unwrap_or_else(|_| command_line.split_whitespace().map(str::to_owned).collect())
}

/// `command_line`, an `EXPLICIT_COMMAND_LINE`, its arguments
/// ([`explicit_command_line_args`]) redacted as any shown command line's
/// and written back as they came (a JSON list, or joined by a space); as
/// it is where that hides nothing.
fn explicit_command_line_shown(command_line: &str) -> String {
    let args = explicit_command_line_args(command_line);
    let shown = redact_shown_args(args.iter().map(String::as_str), &[]);
    if shown == args {
        return command_line.to_owned();
    }
    if serde_json::from_str::<Vec<String>>(command_line).is_ok() {
        return serde_json::to_string(&shown).unwrap_or_else(|_| REDACTED.to_owned());
    }
    shown.join(" ")
}

/// `option` (not a `--default_override`) as [`hide_secret_setting`] shows
/// it, but for the command line a CI runner keeps in
/// `EXPLICIT_COMMAND_LINE` ([`explicit_command_line`]): a JSON list is
/// shown with its arguments redacted ([`explicit_command_line_shown`]), a
/// string split at whitespace hidden from the first change on (an argument
/// with a space in it, `--remote_header=Authorization: Bearer x`, is split
/// there); either hidden from where [`secret_setting_cut`] cuts it too, if
/// that is sooner: never showing what either hides.
fn hide_setting_or_command_line<'a>(option: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    let Some(command_line) = explicit_command_line(option) else {
        return hide_secret_setting(option, allow_env);
    };
    let shown = explicit_command_line_shown(command_line);
    if shown == command_line {
        return hide_secret_setting(option, allow_env);
    }
    let head = option.len() - command_line.len();
    let mut same = head
        + command_line
            .bytes()
            .zip(shown.bytes())
            .take_while(|(a, b)| a == b)
            .count();
    while !option.is_char_boundary(same) {
        same -= 1;
    }
    let json = serde_json::from_str::<Vec<String>>(command_line).is_ok();
    Cow::Owned(match secret_setting_cut(option) {
        None if json => format!("{}{shown}", &option[..head]),
        None => format!("{}{REDACTED}", &option[..same]),
        Some((cut, _)) => format!("{}{REDACTED}", &option[..cut.min(same)]),
    })
}

/// `arg`, a `name=value` flag or setting, with what a secret-named setting
/// in it holds hidden, from where [`secret_setting_cut`] cuts it on. A flag
/// whose name ends in `_env` that it does not cut takes the
/// env-passthrough rule, `allow_env` included.
fn hide_secret_setting<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    if let Some((cut, _)) = secret_setting_cut(arg) {
        return Cow::Owned(format!("{}{REDACTED}", &arg[..cut]));
    }
    match arg.split_once('=') {
        Some((name, value)) if ends_in_env(name) => match redact_env_value(value, allow_env) {
            Cow::Owned(v) => Cow::Owned(format!("{name}={v}")),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        },
        _ => Cow::Borrowed(arg),
    }
}

/// How [`secret_setting_cut`] cut an argument: what it hides is a value
/// (`--define=API_TOKEN=…`), or free text after a secret-named first word
/// (`--test_arg=--token …`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Cut {
    /// Hides all after a secret-named first word: free text, never
    /// scrubbed by value ([`values_to_scrub`]).
    AfterFirstWord,
    /// Hides a setting's whole value.
    Value,
}

/// Where in `arg`, a `name=value` flag or setting, what a secret-named
/// setting holds starts, and how ([`Cut`]): everything from there on is
/// hidden. Its whole value when `name` reads as a secret's
/// ([`secret_name`]); for a flag whose name ends in `_env`, the value of a
/// variable whose name reads as one (`--action_env=API_TOKEN=x`), whatever
/// the allowlist lets through; else, when its value is a setting
/// (`API_TOKEN=x`, `--password=x`, `-DKEY=x`) whose name reads as one,
/// that setting's value, or else, when the value's first word does
/// (`--token x`), all after it; and, when its value is a flag
/// (`--bazel-flag=--define=API_TOKEN=x`, an rc entry's too), where that
/// flag is cut as itself, if sooner (as free text where either cut there
/// is). A [`REDACTED`] the stream's rules left in a variable's name or at
/// the end of a first word counts as a secret word, as the text it stands
/// for may have held one (a surface that reads only the stream's text,
/// such as the terminal UI, has nothing else to read). None for a header
/// flag (its value is the stream's to hide), a setting named as one of
/// [`NOT_SECRET_KEYS`] or carrying one (`--build_metadata=COMMIT_AUTHOR=…`),
/// and anything else that hides nothing. A URL is never read as a name.
fn secret_setting_cut(arg: &str) -> Option<(usize, Cut)> {
    let (name, value) = arg.split_once('=')?;
    let bare = name.strip_prefix("--").unwrap_or(name);
    if HEADER_OPTION_NAMES.contains(&bare) || NOT_SECRET_KEYS.contains(&name) {
        return None;
    }
    let at = name.len() + 1;
    if ends_in_env(name) {
        let (key, _) = value.split_once('=')?;
        return (secret_name(key) || key.contains(REDACTED))
            .then_some((at + key.len() + 1, Cut::Value));
    }
    if secret_name(name) {
        return Some((at, Cut::Value));
    }
    let setting = match value.split_once('=') {
        Some((inner, _)) if NOT_SECRET_KEYS.contains(&inner) => None,
        Some((inner, _)) if !inner.contains("://") && secret_name(inner) => {
            Some((at + inner.len() + 1, Cut::Value))
        }
        _ => value
            .split_once(' ')
            .filter(|(head, _)| {
                (!head.contains("://") && secret_name(head)) || head.ends_with(REDACTED)
            })
            .map(|(head, _)| (at + head.len() + 1, Cut::AfterFirstWord)),
    };
    let flag = innermost_option(value);
    let nested = flag
        .starts_with("--")
        .then(|| secret_setting_cut(flag))
        .flatten()
        .map(|(cut, how)| (at + value.len() - flag.len() + cut, how));
    setting.into_iter().chain(nested).min()
}

/// Whether `name`, a flag's with its `--`, ends in `_env`, whatever its
/// case: an env-passthrough flag's (`--action_env`, `--repo_env`) or one
/// like it.
fn ends_in_env(name: &str) -> bool {
    name.starts_with("--")
        && name.len() >= 4
        && name.as_bytes()[name.len() - 4..].eq_ignore_ascii_case(b"_env")
}

/// The shortest value [`values_to_scrub`] gives: a shorter one would match
/// too much of a scrubbed copy that is not it.
const MIN_SCRUBBED_LEN: usize = 8;

/// The secrets on Bazel's command line `args` that a copy scrubbed by value
/// ([`Scrubber`]) looks for wherever else they are, such as the task
/// history's copy of the build event stream and its exported telemetry,
/// where they may also be in an action's command line or Bazel's own
/// output:
///
/// - the password of a URL's login (`https://user:password@host`),
///   [`MIN_SCRUBBED_LEN`] long or more, whatever its shape;
/// - what [`redact_shown_args`] hides of an argument where that is one
///   token-shaped word ([`scrubbed_token`]): a secret header's value
///   (`--remote_header=x-api-key=…`, given as the next argument or inside
///   another flag too; never a plain header's, `x-platform=…`),
///   a URL's login or secret query value, a secret-named setting's value
///   (`--define=API_TOKEN=…`), an rc entry's
///   (`--default_override=N:section=<option>`) alike; or the word after an
///   auth scheme (`Bearer …`, [`AUTH_SCHEMES`]) where that is all it hides.
///
/// Never what follows a secret-named first word (`--test_arg=--token x y`,
/// `COMMIT_NOTE=feat(auth): add GridView`), which is free text, nor an env
/// var's value hidden only for being off the allowlist
/// (`--action_env=CC=clang`).
pub fn values_to_scrub<'a>(args: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let args: Vec<&str> = args.into_iter().collect();
    let mut out: Vec<String> = vec![];
    collect_values_to_scrub(&args, &mut out);
    out
}

/// [`values_to_scrub`] of `args`, added to `out` once each. What each
/// argument hides is read from its structure, as the shown rule reads it:
/// the stream's spans (a secret header's value, a URL's login or secret query
/// value), the value after a flag the argument before made a secret's, and
/// a secret-named setting's value where [`secret_setting_cut`] cut it as a
/// value ([`Cut::Value`]), never free text after a first word; and those of
/// an `EXPLICIT_COMMAND_LINE`'s arguments.
fn collect_values_to_scrub(args: &[&str], out: &mut Vec<String>) {
    let stream = redact_command_args(args, &["*"]);
    let mut owner: Option<String> = None;
    let mut header_next = false;
    for (&given, streamed) in args.iter().zip(&stream) {
        let owned_by = owner.take();
        let option = innermost_option(given);
        // A header's value only where the header reads as a secret's.
        let header = header_value(option).or(header_next.then_some(option));
        let plain_header = header.is_some_and(|h| !secret_header(h));
        header_next = option.starts_with("--")
            && !option.contains('=')
            && is_header_flag(option.trim_start_matches('-'));
        let mut hidden: Vec<&str> = if plain_header {
            vec![]
        } else {
            hidden_ranges(given, streamed)
                .unwrap_or_default()
                .into_iter()
                .map(|r| &given[r])
                .collect()
        };
        owner = owner_of_next(option).or_else(|| owner_of_next(innermost_option(streamed)));
        let outer = given.split_once('=');
        if let Some((name, value)) = option.split_once('=').filter(|_| !plain_header) {
            if let Some((outer, rest)) = outer
                && owned_by.as_deref() == Some(outer)
            {
                hidden.push(rest);
            } else if owned_by.as_deref() == Some(name) {
                hidden.push(value);
            } else if let Some((cut, Cut::Value)) = secret_setting_cut(option) {
                hidden.push(&option[cut..]);
            }
            if let Some(command_line) = explicit_command_line(option) {
                let inner = explicit_command_line_args(command_line);
                collect_values_to_scrub(&inner.iter().map(String::as_str).collect::<Vec<_>>(), out);
            }
        }
        let passwords = url_passwords(given)
            .into_iter()
            .filter(|p| p.len() >= MIN_SCRUBBED_LEN);
        for value in passwords.chain(hidden.into_iter().filter_map(scrubbed_token)) {
            if !out.iter().any(|v| v == value) {
                out.push(value.to_owned());
            }
        }
    }
}

/// The header `option` gives, a header flag's value (`--remote_header=…`),
/// also where another flag carries it (`--test_arg=--remote_header=…`,
/// `--bazel-flag=…`, an rc entry's).
fn header_value(mut option: &str) -> Option<&str> {
    loop {
        let (name, value) = option.split_once('=')?;
        if is_header_flag(name.trim_start_matches('-')) {
            return Some(value);
        }
        if !value.starts_with("--") {
            return None;
        }
        option = innermost_option(value);
    }
}

/// Whether `header` (`Name=Value` or `Name: Value`, a header flag's value)
/// holds a secret: its name reads as a secret's ([`secret_name`]:
/// `Authorization`, `x-api-key`, `Cookie`) or its value starts with an
/// auth scheme ([`AUTH_SCHEMES`]); `x-platform=linux-x86_64` holds none.
fn secret_header(header: &str) -> bool {
    let sep = [header.find('='), header.find(':')]
        .into_iter()
        .flatten()
        .min();
    let Some(i) = sep else {
        return true;
    };
    let value = header[i + 1..].trim_start();
    secret_name(header[..i].trim())
        || value
            .split_once(' ')
            .is_some_and(|(scheme, _)| AUTH_SCHEMES.iter().any(|s| s.eq_ignore_ascii_case(scheme)))
}

/// The token a hidden span is scrubbed by, if any: the span itself when it
/// is one token-shaped word ([`token_shaped`]), or the word after an auth
/// scheme (`Bearer …`, [`AUTH_SCHEMES`]) when that is all it holds; quotes,
/// brackets and commas trimmed (a JSON list's `"…"]`), and a shell's or a
/// sentence's trailing `;`, `.`, `(`, `{` or `\`.
fn scrubbed_token(span: &str) -> Option<&str> {
    fn trim(s: &str) -> &str {
        s.trim()
            .trim_matches(['\'', '"', '[', ']', ','])
            .trim_end_matches([';', '.', '(', '{', '\\', '"', '\''])
    }
    let span = trim(span);
    let token = match span.split_once(' ') {
        None => span,
        Some((scheme, rest)) if AUTH_SCHEMES.iter().any(|s| s.eq_ignore_ascii_case(scheme)) => {
            trim(rest)
        }
        Some(_) => return None,
    };
    token_shaped(token).then_some(token)
}

/// HTTP auth schemes, lowercase: the word before a credential in a
/// header's value (`Bearer …`).
const AUTH_SCHEMES: &[&str] = &["bearer", "basic", "token", "digest", "negotiate"];

/// The password of each URL's login in `s` (`scheme://user:password@host`).
fn url_passwords(s: &str) -> Vec<&str> {
    let mut out = vec![];
    let mut search = 0;
    while let Some(found) = s[search..].find("://") {
        let start = search + found + 3;
        let end = s[start..]
            .find(char::is_whitespace)
            .map_or(s.len(), |i| start + i);
        search = start;
        if let Some(at) = login_end(&s[start..end]) {
            if let Some((_, password)) = s[start..start + at].split_once(':') {
                out.push(password);
            }
            search = start + at;
        }
    }
    out
}

/// Whether `value`, a secret a shown command line hides, may be scrubbed
/// wherever else it is in a copy: [`MIN_SCRUBBED_LEN`] long or more, one
/// word, with no `/` (a path or a URL) unless it reads as base64
/// ([`base64_shaped`]: a key such as `wJalrXUtnFEMI/K7MDENG+bPxRfi`), and
/// no `:` (a label), not led by `@`
/// or `-` (a label, a flag), not all digits and `.`, `-`, `_`, `+` (a
/// number, a date, `1.2.3`), and not all lowercase letters, `_` and `-`
/// (`production`). Such a value is still hidden wherever a command line is
/// shown; it is only not looked for in other text. What passes is
/// scrubbed wherever the same text is, a mixed-case word, a file name or a
/// version with letters among it (`SentencePiece`, `server.pem`,
/// `v2.0.1-rc1`): an accepted cost, as a token may hold dots too (a JWT).
fn token_shaped(value: &str) -> bool {
    value.len() >= MIN_SCRUBBED_LEN
        && !value.contains(|c: char| c.is_whitespace() || c == ':')
        && (!value.contains('/') || base64_shaped(value))
        && !value.contains(REDACTED)
        && !value.starts_with(['@', '-'])
        && !value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_' | b'+'))
        && !value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'_' || b == b'-')
}

/// Whether `value`, a word with a `/`, reads as base64 rather than a path:
/// 16 long or more, no `.` (a file's extension), not led by `/` or `~` (an
/// absolute or home path), with upper and lower case letters and a digit,
/// `+` or `=` among them. A URL or label is never one, having a `:`
/// ([`token_shaped`]). A mixed-case relative path with a digit and no
/// extension (`Config/Release2/Keys`) reads as one too, and a key that
/// starts with `/` does not: the cost of telling keys from paths.
fn base64_shaped(value: &str) -> bool {
    value.len() >= 16
        && !value.contains('.')
        && !value.starts_with(['/', '~'])
        && value.bytes().any(|b| b.is_ascii_uppercase())
        && value.bytes().any(|b| b.is_ascii_lowercase())
        && value
            .bytes()
            .any(|b| b.is_ascii_digit() || b == b'+' || b == b'=')
}

/// Where in `original` each [`REDACTED`] in `redacted` stands for, in
/// order, where `redacted` is `original` with spans each replaced by one
/// (as every redaction here makes it): the text before the first marker
/// starts `original`, the text after the last ends it, and each between is
/// taken at its first place after the span before it. Nothing where
/// `redacted` holds no marker, None where it is no such copy of
/// `original`.
fn hidden_ranges(original: &str, redacted: &str) -> Option<Vec<std::ops::Range<usize>>> {
    let pieces: Vec<&str> = redacted.split(REDACTED).collect();
    let (first, last) = (pieces[0], pieces[pieces.len() - 1]);
    if pieces.len() < 2 {
        return (original == redacted).then(Vec::new);
    }
    if original.len() < first.len() + last.len()
        || !original.starts_with(first)
        || !original[first.len()..].ends_with(last)
    {
        return None;
    }
    let end = original.len() - last.len();
    let mut at = first.len();
    let mut out = vec![];
    for piece in &pieces[1..pieces.len() - 1] {
        let i = original[at..end].find(piece)?;
        out.push(at..at + i);
        at += i + piece.len();
    }
    out.push(at..end);
    Some(out)
}

/// `redact(option)`, its wrapper kept, for the option a
/// `--default_override=N:section=<option>` token carries, which is how the
/// CLI restates an rc-file entry, an option wrapped again unwrapped too
/// ([`innermost_option`]); `redact(arg)` for any other token. Every rule
/// that reads one flag goes through it, so an rc entry is redacted exactly
/// as the same flag typed on the command line.
fn map_override_payload<'a, F: FnOnce(&'a str) -> Cow<'a, str>>(
    arg: &'a str,
    redact: F,
) -> Cow<'a, str> {
    let Some(option) = crate::rc::override_payload(arg) else {
        return redact(arg);
    };
    let wrapper = &arg[..arg.len() - option.len()];
    match map_override_payload(option, redact) {
        Cow::Owned(redacted) => Cow::Owned(format!("{wrapper}{redacted}")),
        Cow::Borrowed(_) => Cow::Borrowed(arg),
    }
}

/// The option `arg` restates, unwrapped of every `--default_override`
/// around it; `arg` itself when it is no rc entry.
fn innermost_option(arg: &str) -> &str {
    let mut option = arg;
    while let Some(inner) = crate::rc::override_payload(option) {
        option = inner;
    }
    option
}

/// Build a redactor closure that redacts a list of flags as
/// [`redact_shown_args`] does, a value given as the next flag included.
///
/// The `ALLOW_ENV` allowlist is collected once from `flags` (which should be
/// the full set the closure will be applied across, so inline
/// `--build_metadata=ALLOW_ENV=…` is honored). Use when flags are redacted
/// a part at a time, e.g. the `--announce-bazel-rc` disclosure, which
/// renders each rc file's sections apart.
pub fn redactor<'a>(flags: impl IntoIterator<Item = &'a str>) -> impl Fn(&[&str]) -> Vec<String> {
    let user_patterns = collect_allow_env(flags);
    move |part: &[&str]| redact_shown_with(part, &effective_allow_env(&user_patterns))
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
///   ([`map_override_payload`]), since that is how the CLI restates rc-file
///   entries.
fn redact_flag<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    map_override_payload(arg, |option| redact_one_flag(option, allow_env))
}

/// [`redact_flag`] for a token that is not a `--default_override`.
fn redact_one_flag<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    // Positional / non-flag: only URL-creds scrub.
    if !arg.starts_with("--") {
        return redact_url_creds(arg);
    }
    let Some(eq) = arg.find('=') else {
        // `--flag` with no value — nothing to redact.
        return Cow::Borrowed(arg);
    };
    let name = &arg[2..eq];
    let value = &arg[eq + 1..];

    if is_header_flag(name) {
        return Cow::Owned(format!("--{}={}", name, redact_header_value(value)));
    }
    if ENV_VAR_OPTION_NAMES.contains(&name) {
        let new_value = redact_env_value(value, allow_env);
        return match new_value {
            Cow::Owned(v) => Cow::Owned(format!("--{}={}", name, v)),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        };
    }
    // A flag carried as another's value is redacted as itself; one it
    // leaves as it is may still hold a URL after a space (`--url https://…`).
    if value.starts_with("--")
        && let Cow::Owned(v) = redact_flag(value, allow_env)
    {
        return Cow::Owned(format!("--{}={}", name, v));
    }
    // Other flags: strip URL creds from the value.
    match redact_url_creds(value) {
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
    if is_header_flag(name) {
        return Cow::Owned(redact_header_value(value));
    }
    if ENV_VAR_OPTION_NAMES.contains(&name) {
        return redact_env_value(value, allow_env);
    }
    redact_url_creds(value)
}

/// For `KEY=VALUE` env-passthrough values: redact VALUE unless KEY is on the
/// allowlist, or the value is a known safe literal, or KEY is a known git-URL
/// var (in which case we just strip URL creds). KEY is always stripped of URL
/// creds, as a value given as the next argument may be a URL whose query
/// holds the `=` (`--action_env` `https://u:p@h/x?a=b`).
fn redact_env_value<'a>(value: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    let Some(eq) = value.find('=') else {
        // No KEY=VALUE shape — just strip URL creds from the whole thing.
        return redact_url_creds(value);
    };
    let key = &value[..eq];
    let val = &value[eq + 1..];
    let shown_key = redact_url_creds(key);
    let shown_val = if SAFE_ENV_VALUES.contains(&val) {
        Cow::Borrowed(val)
    } else if is_allowed_env(key, allow_env) || KNOWN_GIT_REPO_URL_KEYS.contains(&key) {
        redact_url_creds(val)
    } else {
        Cow::Owned(REDACTED.to_owned())
    };
    match (shown_key, shown_val) {
        (Cow::Borrowed(_), Cow::Borrowed(_)) => Cow::Borrowed(value),
        (k, v) => Cow::Owned(format!("{k}={v}")),
    }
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
/// or fragment parameter named like a secret
/// ([`secret_query_value_spans`]), `?token=t&x=1` becoming
/// `?token=<REDACTED>&x=1`. No-op when no URL in it has either.
pub fn redact_url_creds(s: &str) -> Cow<'_, str> {
    let mut hidden: Vec<std::ops::Range<usize>> = vec![];
    let mut search = 0;
    while let Some(found) = s[search..].find("://") {
        let start = search + found + 3;
        let end = s[start..]
            .find(char::is_whitespace)
            .map_or(s.len(), |i| start + i);
        search = start;
        if let Some(at) = login_end(&s[start..end]) {
            hidden.push(start..start + at);
            // A `://` within a login is none of its own.
            search = start + at;
        }
        hidden.extend(
            secret_query_value_spans(&s[start..end])
                .into_iter()
                .map(|r| start + r.start..start + r.end),
        );
    }
    if hidden.is_empty() {
        return Cow::Borrowed(s);
    }
    // A URL in a parameter's value is read again on its own: its spans
    // repeat those of the URL around it.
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

/// Where in `url`, a URL's text after its `://`, the values of its query
/// and fragment parameters named like a secret are, in order: those from
/// its first `?` or `#` on, split at each `?`, `&`, `;` or `#` (a URL in a
/// parameter's value has its parameters read too), whose names, percent
/// decoded (`%74oken`), read as a secret's ([`secret_name`]: `token`,
/// `access_token`, `api_key`, `sessionid`) or a signature's (`sig`,
/// `X-Amz-Signature`), none empty. A login holds no `?` or `#` with a `=`
/// after it ([`login_end`]), so none is read as a parameter.
fn secret_query_value_spans(url: &str) -> Vec<std::ops::Range<usize>> {
    const SEPARATORS: [char; 4] = ['?', '&', ';', '#'];
    let Some(from) = url.find(['?', '#']) else {
        return vec![];
    };
    let mut spans = vec![];
    let mut at = from + 1;
    while at <= url.len() {
        let next = url[at..].find(SEPARATORS).map_or(url.len(), |i| at + i);
        if let Some((name, value)) = url[at..next].split_once('=') {
            let name = percent_decoded(name);
            let lower = name.to_lowercase();
            if !value.is_empty()
                && (secret_name(&name) || lower == "sig" || lower.contains("signature"))
            {
                spans.push(next - value.len()..next);
            }
        }
        at = next + 1;
    }
    spans
}

/// `s` with each `%XX` escape decoded, as a URL's query reads it; a byte
/// sequence that is no UTF-8 is replaced, an escape that is no hex pair
/// kept.
fn percent_decoded(s: &str) -> Cow<'_, str> {
    if !s.contains('%') {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).and_then(|&b| hex(b)),
                bytes.get(i + 2).and_then(|&b| hex(b)),
            )
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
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
        .filter(|r| {
            // The first marker that ends past the match's start: they are
            // in order and apart.
            let m = marked.partition_point(|m| m.end <= r.start);
            marked.get(m).is_none_or(|m| r.end <= m.start)
        })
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
/// values a run must show nowhere (a typed variable's, a secret flag's, and
/// those a shown command line hides as secrets whatever holds them,
/// [`values_to_scrub`]) wherever in the event they are, for a copy of the
/// stream a screen shows (the task history's), after
/// [`redact_event_shown`]. Found by its bytes first, so an event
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
mod substring_reference;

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
            redact_url_creds("grpcs://alice:swordfish@bes.example.com:443"),
            "grpcs://<REDACTED>@bes.example.com:443"
        );
    }

    #[test]
    fn strips_url_creds_user_only() {
        assert_eq!(
            redact_url_creds("https://token@github.com/acme/repo.git"),
            "https://<REDACTED>@github.com/acme/repo.git"
        );
    }

    #[test]
    fn leaves_url_without_creds_untouched() {
        let s = "grpcs://bes.example.com:443";
        assert!(matches!(redact_url_creds(s), Cow::Borrowed(_)));
        assert_eq!(redact_url_creds(s), s);
    }

    #[test]
    fn leaves_non_url_strings_untouched() {
        let s = "hello world";
        assert!(matches!(redact_url_creds(s), Cow::Borrowed(_)));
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
        let out = stream_args(&args);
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
            stream_args(&args),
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
            stream_args(&["build", "--remote_header"]),
            vec!["build", "--remote_header"],
            "a flag at the end, its value missing"
        );
        assert_eq!(
            stream_args(&[
                "--default_override=0:build=--remote_header",
                "--default_override=0:build=Authorization: Bearer t0ken",
            ]),
            vec![
                "--default_override=0:build=--remote_header".to_string(),
                format!("--default_override=0:build=Authorization:{REDACTED}"),
            ],
            "rc entries as two arguments: the entry's option is the value"
        );
        assert_eq!(
            stream_args(&[
                "--remote_header",
                "--default_override=0:build=x-api-key=abc"
            ]),
            vec![
                "--remote_header".to_string(),
                format!("--default_override={REDACTED}")
            ],
            "after a typed flag the whole argument is the value"
        );
    }

    /// [`redact_command_args`] with the allowlist the args give.
    fn stream_args(args: &[&str]) -> Vec<String> {
        let user_patterns = collect_allow_env(args.iter().copied());
        redact_command_args(args, &effective_allow_env(&user_patterns))
    }

    /// An allowlisted variable (`ALLOW_ENV=MY_*`) named like a secret is
    /// hidden all the same where the args are shown; another keeps its
    /// value.
    #[test]
    fn shown_args_hide_an_allowlisted_secret_named_variable() {
        let got = redact_shown_args(
            [
                "--build_metadata=ALLOW_ENV=MY_*",
                "--action_env=MY_TOKEN=leak",
                "--action_env=MY_VAR=kept",
            ],
            &[],
        );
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
        assert_eq!(redact_shown_args(args, &[]), want);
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
            assert_eq!(redact_url_creds(url), want, "{url}");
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
                let out = redact_url_creds(t);
                assert!(t.contains('@') || out == t.as_str(), "{t:?} -> {out:?}");
            }
        }
    }

    #[test]
    fn url_creds_are_only_in_the_authority() {
        assert_eq!(
            redact_url_creds("https://ci.example.com?user=me@corp.com"),
            "https://ci.example.com?user=me@corp.com"
        );
        assert_eq!(
            redact_url_creds("https://h.example#a@b"),
            "https://h.example#a@b"
        );
        assert_eq!(
            redact_url_creds("https://u:p@h.example?x=1"),
            format!("https://{REDACTED}@h.example?x=1")
        );
    }

    /// The closure seeds its allowlist from all flags it's told about, then
    /// redacts a part of them at a time (the shape `--announce-bazel-rc`
    /// needs), as a shown command line is: a secret-named setting hidden
    /// too, allowlisted or not, an rc entry's alike, and a header's or an
    /// env var's value given as the next flag.
    #[test]
    fn redactor_redacts_a_part_at_a_time_with_the_whole_allowlist() {
        let redact = redactor(["--build_metadata=ALLOW_ENV=MY_*"]);
        let r = REDACTED;
        assert_eq!(
            redact(&[
                "--remote_header=Authorization: Bearer t",
                "--action_env=DB_PASSWORD=hunter2",
                "--action_env=MY_VAR=abc",
                "--action_env=MY_TOKEN=abc",
                "--define=API_TOKEN=abc",
                "--define=MODE=opt",
            ]),
            [
                format!("--remote_header=Authorization:{r}"),
                format!("--action_env=DB_PASSWORD={r}"),
                "--action_env=MY_VAR=abc".into(),
                format!("--action_env=MY_TOKEN={r}"),
                format!("--define=API_TOKEN={r}"),
                "--define=MODE=opt".into(),
            ]
        );
        assert_eq!(
            redact(&[
                "--remote_header",
                "Authorization: Bearer t",
                "--action_env",
                "SOMEVAR=x",
            ]),
            [
                "--remote_header".to_string(),
                format!("Authorization:{r}"),
                "--action_env".into(),
                format!("SOMEVAR={r}"),
            ],
            "values given as the next flag, as an rc file's line may"
        );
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
                assert_eq!(&redact_shown_args([*typed], &[])[0], want, "{typed}");
                let wrapped = format!("{prefix}{typed}");
                assert_eq!(
                    redact_shown_args([wrapped.as_str()], &[])[0],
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
        let got = redact_shown_args(
            [
                "--default_override=0:build=--test_arg=--password",
                "--default_override=0:build=--test_arg=hunter2",
                "--default_override=0:build=--test_arg=after",
            ],
            &[],
        );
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
    /// by value: a header's value, a URL's credentials, a secret-named
    /// setting's value, each 8 characters or more; not an env var's hidden
    /// only for being off the allowlist, nor anything it keeps.
    #[test]
    fn values_to_scrub_are_the_secrets_a_shown_command_line_hides() {
        let got = values_to_scrub([
            "--default_override=0:build=--define=API_TOKEN=rcToken1",
            "--build_metadata=SECRET=metaVal2",
            "--remote_header=Authorization: Bearer hdrVal33",
            "--bes_results_url=https://u:Pwd4Pwd4@r.example/i?token=urlVal05&x=1&key=urlVal06",
            "--define=USE_AUTH=true",
            "--define=SESSION_TIMEOUT=3600",
            "--action_env=CC_NAME=pkgalpha",
            "--repo_env=CC=clang",
            "--action_env=HOME=/home/runner",
            "--define=MODE=optimized",
            "--jobs=4",
            "--define=API_TOKEN=rcToken1",
            "--test_arg=--password",
            "--test_arg=pairVal7",
        ]);
        assert_eq!(
            got,
            [
                "rcToken1", "metaVal2", "hdrVal33", "Pwd4Pwd4", "urlVal05", "urlVal06", "pairVal7"
            ]
        );
    }

    /// The copy of the stream a screen shows is redacted by structure, as
    /// a shown command line is, in every command line, option list,
    /// metadata entry and status item; an event with nothing more to hide,
    /// or of another kind, is left as the stream has it.
    #[test]
    fn an_event_is_redacted_as_shown_by_structure() {
        use axl_proto::build_event_stream::{OptionsParsed, WorkspaceStatus, workspace_status};
        use axl_proto::command_line::{
            ChunkList, CommandLineSection, OptionList, command_line_section,
        };
        let r = REDACTED;
        let event = |payload| ProtoBuildEvent {
            payload: Some(payload),
            ..Default::default()
        };
        let shown = |payload| redact_event_shown(&event(payload), None).and_then(|e| e.payload);

        let Some(Payload::UnstructuredCommandLine(ucl)) =
            shown(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--default_override=0:build=--define=API_TOKEN=t1".into(),
                    "--action_env=CC_NAME=pkgalpha".into(),
                    "//pkgalpha:x".into(),
                ],
            }))
        else {
            panic!("an unstructured command line");
        };
        assert_eq!(
            ucl.args,
            [
                format!("--default_override=0:build=--define=API_TOKEN={r}"),
                format!("--action_env=CC_NAME={r}"),
                "//pkgalpha:x".into(),
            ]
        );

        let Some(Payload::StructuredCommandLine(cl)) =
            shown(Payload::StructuredCommandLine(CommandLine {
                sections: vec![
                    CommandLineSection {
                        section_type: Some(command_line_section::SectionType::ChunkList(
                            ChunkList {
                                chunk: vec!["bazel".into(), "--define=API_TOKEN=t2".into()],
                            },
                        )),
                        ..Default::default()
                    },
                    CommandLineSection {
                        section_type: Some(command_line_section::SectionType::OptionList(
                            OptionList {
                                option: vec![CmdOption {
                                    combined_form:
                                        "--default_override=0:build=--copt=-DPASSWORD=t3".into(),
                                    option_name: "default_override".into(),
                                    option_value: "0:build=--copt=-DPASSWORD=t3".into(),
                                    ..Default::default()
                                }],
                            },
                        )),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }))
        else {
            panic!("a structured command line");
        };
        let Some(SectionType::ChunkList(chunks)) = &cl.sections[0].section_type else {
            panic!("chunks");
        };
        assert_eq!(chunks.chunk[1], format!("--define=API_TOKEN={r}"));
        let Some(SectionType::OptionList(list)) = &cl.sections[1].section_type else {
            panic!("options");
        };
        assert_eq!(
            list.option[0].combined_form,
            format!("--default_override=0:build=--copt=-DPASSWORD={r}")
        );
        assert_eq!(
            list.option[0].option_value,
            format!("0:build=--copt=-DPASSWORD={r}")
        );

        let Some(Payload::OptionsParsed(op)) = shown(Payload::OptionsParsed(OptionsParsed {
            cmd_line: vec!["--test_arg=--password".into(), "--test_arg=t4".into()],
            explicit_cmd_line: vec!["--google_credentials=/k/t5.json".into()],
            ..Default::default()
        })) else {
            panic!("options parsed");
        };
        assert_eq!(op.cmd_line[1], format!("--test_arg={r}"));
        assert_eq!(op.explicit_cmd_line[0], format!("--google_credentials={r}"));

        let Some(Payload::BuildMetadata(bm)) = shown(Payload::BuildMetadata(ProtoBuildMetadata {
            metadata: [
                ("SECRET".to_string(), "t6".to_string()),
                ("BUILD_USER".to_string(), "Ada".to_string()),
            ]
            .into(),
        })) else {
            panic!("build metadata");
        };
        assert_eq!(bm.metadata["SECRET"], r);
        assert_eq!(bm.metadata["BUILD_USER"], "Ada");

        let Some(Payload::WorkspaceStatus(ws)) = shown(Payload::WorkspaceStatus(WorkspaceStatus {
            item: vec![workspace_status::Item {
                key: "STABLE_API_TOKEN".into(),
                value: "t7".into(),
            }],
        })) else {
            panic!("workspace status");
        };
        assert_eq!(ws.item[0].value, r);

        assert!(
            redact_event_shown(
                &event(Payload::UnstructuredCommandLine(ProtoUnstructured {
                    args: vec!["--jobs=4".into(), "//pkgalpha:x".into()],
                })),
                None
            )
            .is_none(),
            "nothing more to hide"
        );
        assert!(redact_event_shown(&ProtoBuildEvent::default(), None).is_none());
    }

    /// A secret given in a flag's value that is a flag itself is hidden,
    /// and a header's given as the next argument; a bare flag takes no
    /// next argument as its value.
    #[test]
    fn shown_args_hide_a_secret_in_a_flag_value() {
        let r = REDACTED;
        assert_eq!(
            redact_shown_args(
                [
                    "--bazel-flag=--define=API_TOKEN=b1",
                    "--bazel-flag=--define=MODE=opt",
                ],
                &[]
            ),
            [
                format!("--bazel-flag=--define=API_TOKEN={r}"),
                "--bazel-flag=--define=MODE=opt".into(),
            ]
        );
        assert_eq!(
            redact_shown_args(
                ["--bes-header", "x-token=abc", "--password", "hunter2"],
                &[]
            ),
            [
                "--bes-header",
                &format!("x-token={r}")[..],
                "--password",
                "hunter2"
            ]
        );
        assert_eq!(
            redact_shown_args(
                ["--google_default_credentials", "//pkg:x", "@repo//:y"],
                &[]
            ),
            ["--google_default_credentials", "//pkg:x", "@repo//:y"]
        );
        assert_eq!(
            redact_shown_args(["--keep_going", "word"], &[]),
            ["--keep_going", "word"]
        );
    }

    /// `hidden_ranges` reads back where each span a redaction replaced
    /// was, nothing from a copy that hides nothing, and None from text that
    /// is no such copy.
    #[test]
    fn hidden_ranges_are_where_each_marker_stands() {
        let r = REDACTED;
        assert_eq!(hidden_ranges("a=b", "a=b"), Some(vec![]));
        assert_eq!(
            hidden_ranges("k=secret", &format!("k={r}")),
            Some(vec![2..8])
        );
        assert_eq!(
            hidden_ranges("x://s1@h?t=s2&y=1", &format!("x://{r}@h?t={r}&y=1")),
            Some(vec![4..6, 11..13])
        );
        assert_eq!(hidden_ranges("abc", &format!("zz{r}")), None);
        assert_eq!(hidden_ranges("ab", &format!("ab{r}b")), None);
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
            (
                "https://h/?next=https://i/?token=t6".into(),
                format!("https://h/?next=https://i/?token={r}"),
            ),
            (
                "https://h/?%74oken=t7&%73essionid=s1&x%3D=1".into(),
                format!("https://h/?%74oken={r}&%73essionid={r}&x%3D=1"),
            ),
            (
                "https://h/?sessionid=s2&JSESSIONID=s3".into(),
                format!("https://h/?sessionid={r}&JSESSIONID={r}"),
            ),
            ("token=t5 no url".into(), "token=t5 no url".into()),
        ] {
            assert_eq!(redact_url_creds(&url), want, "{url}");
        }
    }

    /// Bazel 9.3.3's structured command line writes an option given as two
    /// arguments as one string with a space (`--test_arg pw1`), and an rc
    /// entry as `--default_override` with the entry in `option_value`. The
    /// copy a screen shows reads them as the arguments they were, a value
    /// shorter than any scrubbed included, takes each option's value from
    /// its redacted combined form, and honours the user's `ALLOW_ENV`.
    #[test]
    fn a_structured_option_is_shown_as_the_arguments_bazel_was_given() {
        use axl_proto::command_line::{CommandLineSection, OptionList, command_line_section};
        let r = REDACTED;
        let option = |combined: &str, name: &str, value: &str| CmdOption {
            combined_form: combined.into(),
            option_name: name.into(),
            option_value: value.into(),
            ..Default::default()
        };
        let event = ProtoBuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                sections: vec![CommandLineSection {
                    section_type: Some(command_line_section::SectionType::OptionList(OptionList {
                        option: vec![
                            option("--test_arg --password", "test_arg", "--password"),
                            option("--test_arg pw1", "test_arg", "pw1"),
                            option("--action_env TYVAR=v", "action_env", "TYVAR=v"),
                            option(
                                "--google_credentials /p.json",
                                "google_credentials",
                                "/p.json",
                            ),
                            option(
                                "--default_override=1:build=--define=API_TOKEN=rcPwLong11",
                                "default_override",
                                "1:build=--define=API_TOKEN=rcPwLong11",
                            ),
                            option(
                                "--build_metadata=ALLOW_ENV=KEEPME",
                                "build_metadata",
                                "ALLOW_ENV=KEEPME",
                            ),
                            option(
                                "--action_env=KEEPME=visible",
                                "action_env",
                                "KEEPME=visible",
                            ),
                            option("--nokeep_going", "keep_going", "false"),
                        ],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        };
        let Some(Payload::StructuredCommandLine(cl)) =
            redact_event_shown(&event, None).and_then(|e| e.payload)
        else {
            panic!("a structured command line");
        };
        let Some(SectionType::OptionList(list)) = &cl.sections[0].section_type else {
            panic!("options");
        };
        let got: Vec<(&str, &str)> = list
            .option
            .iter()
            .map(|o| (o.combined_form.as_str(), o.option_value.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("--test_arg --password", "--password"),
                (&format!("--test_arg {r}")[..], r),
                (
                    &format!("--action_env TYVAR={r}")[..],
                    &format!("TYVAR={r}")[..]
                ),
                (&format!("--google_credentials {r}")[..], r),
                (
                    &format!("--default_override=1:build=--define=API_TOKEN={r}")[..],
                    &format!("1:build=--define=API_TOKEN={r}")[..],
                ),
                ("--build_metadata=ALLOW_ENV=KEEPME", "ALLOW_ENV=KEEPME"),
                ("--action_env=KEEPME=visible", "KEEPME=visible"),
                ("--nokeep_going", "false"),
            ]
        );
    }

    /// A configuration's make variables carry every `--define`; the copy a
    /// screen shows hides a secret-named one's value and keeps the rest.
    #[test]
    fn a_configurations_make_variables_are_shown_redacted() {
        use axl_proto::build_event_stream::Configuration;
        let event = ProtoBuildEvent {
            payload: Some(Payload::Configuration(Configuration {
                make_variable: [
                    ("API_TOKEN".to_string(), "mv1".to_string()),
                    ("COMPILATION_MODE".to_string(), "fastbuild".to_string()),
                ]
                .into(),
                ..Default::default()
            })),
            ..Default::default()
        };
        let Some(Payload::Configuration(config)) =
            redact_event_shown(&event, None).and_then(|e| e.payload)
        else {
            panic!("a configuration");
        };
        assert_eq!(config.make_variable["API_TOKEN"], REDACTED);
        assert_eq!(config.make_variable["COMPILATION_MODE"], "fastbuild");
    }

    /// The command line a CI runner keeps in `EXPLICIT_COMMAND_LINE` is
    /// shown as any command line is.
    #[test]
    fn an_explicit_command_line_entry_is_shown_redacted() {
        let event = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: [(
                    EXPLICIT_COMMAND_LINE_KEY.to_string(),
                    r#"["--define=API_TOKEN=e1","--test_arg=--password","--test_arg=e2","--jobs=4"]"#
                        .to_string(),
                )]
                .into(),
            })),
            ..Default::default()
        };
        let Some(Payload::BuildMetadata(bm)) =
            redact_event_shown(&event, None).and_then(|e| e.payload)
        else {
            panic!("build metadata");
        };
        let tokens: Vec<String> =
            serde_json::from_str(&bm.metadata[EXPLICIT_COMMAND_LINE_KEY]).expect("JSON");
        assert_eq!(
            tokens,
            [
                format!("--define=API_TOKEN={REDACTED}"),
                "--test_arg=--password".into(),
                format!("--test_arg={REDACTED}"),
                "--jobs=4".into(),
            ]
        );
        assert_eq!(
            redact_shown_args(
                [
                    r#"--build_metadata=EXPLICIT_COMMAND_LINE=["--define=API_TOKEN=e3","--jobs=4"]"#,
                    r#"--default_override=0:build=--build_metadata=EXPLICIT_COMMAND_LINE=--remote_header=x=e4 --jobs=4"#,
                ],
                &[]
            ),
            [
                format!(
                    r#"--build_metadata=EXPLICIT_COMMAND_LINE=["--define=API_TOKEN={REDACTED}","--jobs=4"]"#
                ),
                format!(
                    "--default_override=0:build=--build_metadata=EXPLICIT_COMMAND_LINE=--remote_header=x={REDACTED}"
                ),
            ],
            "the entry given as a flag"
        );
    }

    /// The stream to a BES backend hides a header's or an env var's value
    /// given as the next argument, in an unstructured command line and in a
    /// structured option's `--name value`; and a fetched URL's credentials
    /// in the fetches an event names.
    #[test]
    fn the_stream_hides_a_value_given_as_the_next_argument_and_fetch_creds() {
        use axl_proto::build_event_stream::build_event_id::{FetchId, Id};
        use axl_proto::build_event_stream::{BuildEventId, Fetch};
        use axl_proto::command_line::{CommandLineSection, OptionList, command_line_section};
        let r = REDACTED;
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--remote_header".into(),
                    "x-api-key=SECRET".into(),
                    "--action_env".into(),
                    "TOKEN=s2".into(),
                ],
            })),
            ..Default::default()
        };
        assert!(redact_event(&mut ev));
        let Some(Payload::UnstructuredCommandLine(ucl)) = &ev.payload else {
            panic!("payload");
        };
        assert_eq!(
            ucl.args,
            [
                "--remote_header".to_string(),
                format!("x-api-key={r}"),
                "--action_env".into(),
                format!("TOKEN={r}"),
            ]
        );

        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                sections: vec![CommandLineSection {
                    section_type: Some(command_line_section::SectionType::OptionList(OptionList {
                        option: vec![CmdOption {
                            combined_form: "--remote_header x-api-key=SECRET".into(),
                            option_name: "remote_header".into(),
                            option_value: "x-api-key=SECRET".into(),
                            ..Default::default()
                        }],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        };
        assert!(redact_event(&mut ev));
        let Some(Payload::StructuredCommandLine(cl)) = &ev.payload else {
            panic!("payload");
        };
        let Some(SectionType::OptionList(list)) = &cl.sections[0].section_type else {
            panic!("options");
        };
        assert_eq!(
            list.option[0].combined_form,
            format!("--remote_header x-api-key={r}")
        );
        assert_eq!(list.option[0].option_value, format!("x-api-key={r}"));

        let fetch = |url: &str| BuildEventId {
            id: Some(Id::Fetch(FetchId {
                url: url.into(),
                ..Default::default()
            })),
        };
        let mut ev = ProtoBuildEvent {
            id: Some(fetch("https://u:p1@registry.example/m?token=t1")),
            children: vec![fetch("https://u:p2@registry.example/n")],
            payload: Some(Payload::Fetch(Fetch::default())),
            ..Default::default()
        };
        assert!(redact_event(&mut ev));
        let url = |id: &Option<BuildEventId>| match id.as_ref().and_then(|i| i.id.as_ref()) {
            Some(Id::Fetch(f)) => f.url.clone(),
            _ => panic!("a fetch id"),
        };
        assert_eq!(
            url(&ev.id),
            format!("https://{r}@registry.example/m?token={r}")
        );
        assert_eq!(
            url(&ev.children.first().cloned()),
            format!("https://{r}@registry.example/n")
        );
    }

    /// An action's command line is shown as any command line is, copied
    /// only when that changes it.
    #[test]
    fn an_actions_command_line_is_shown_redacted() {
        use axl_proto::build_event_stream::ActionExecuted;
        let action = |command_line: Vec<String>| ProtoBuildEvent {
            payload: Some(Payload::Action(ActionExecuted {
                command_line,
                ..Default::default()
            })),
            ..Default::default()
        };
        let Some(Payload::Action(shown)) =
            redact_event_shown(&action(vec!["cc".into(), "-DPASSWORD=a1".into()]), None)
                .and_then(|e| e.payload)
        else {
            panic!("an action");
        };
        assert_eq!(
            shown.command_line,
            ["cc".to_string(), format!("-DPASSWORD={REDACTED}")]
        );
        assert!(redact_event_shown(&action(vec!["cc".into(), "-O2".into()]), None).is_none());
    }

    /// An option Bazel writes as `--name value` is redacted as the one
    /// argument it is: its value never starts another flag's
    /// (`--test_arg --remote_header`, then `--test_arg x-api-key=…`), in the
    /// stream or the copy a screen shows.
    #[test]
    fn a_spaced_options_value_is_never_read_as_a_flag() {
        use axl_proto::command_line::{CommandLineSection, OptionList, command_line_section};
        let option = |combined: &str, value: &str| CmdOption {
            combined_form: combined.into(),
            option_name: "test_arg".into(),
            option_value: value.into(),
            ..Default::default()
        };
        let options = vec![
            option("--test_arg --remote_header", "--remote_header"),
            option("--test_arg x-api-key=SECRET", "x-api-key=SECRET"),
            option("--test_arg after", "after"),
        ];
        let event = ProtoBuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                sections: vec![CommandLineSection {
                    section_type: Some(command_line_section::SectionType::OptionList(OptionList {
                        option: options,
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        };
        let combined = |e: &ProtoBuildEvent| -> Vec<String> {
            let Some(Payload::StructuredCommandLine(cl)) = &e.payload else {
                panic!("payload");
            };
            let Some(SectionType::OptionList(list)) = &cl.sections[0].section_type else {
                panic!("options");
            };
            list.option
                .iter()
                .map(|o| o.combined_form.clone())
                .collect()
        };
        let mut stream = event.clone();
        redact_event(&mut stream);
        assert_eq!(
            combined(&stream),
            [
                "--test_arg --remote_header",
                "--test_arg x-api-key=SECRET",
                "--test_arg after"
            ]
        );
        let shown = redact_event_shown(&event, None).expect("a secret to hide");
        assert_eq!(
            combined(&shown),
            [
                "--test_arg --remote_header".to_string(),
                format!("--test_arg {REDACTED}"),
                "--test_arg after".into(),
            ]
        );
    }

    /// A secret with whitespace in it is hidden whole.
    #[test]
    fn a_secret_with_spaces_is_hidden_whole() {
        let r = REDACTED;
        assert_eq!(
            redact_shown_args(
                [
                    "--define=API_TOKEN=Bearer abcDEF123456",
                    "--define=Authorization=Bearer abcDEF123456",
                    "AUTH=Basic dXNlcjpwYXNzd29yZA==",
                    "--action_env=DB_PASSWORD=correct horse battery",
                    "--test_env=DB_PASSWORD=correct horse battery",
                ],
                &[]
            ),
            [
                format!("--define=API_TOKEN={r}"),
                format!("--define=Authorization={r}"),
                format!("AUTH={r}"),
                format!("--action_env=DB_PASSWORD={r}"),
                format!("--test_env=DB_PASSWORD={r}"),
            ]
        );
    }

    /// A hidden value is scrubbed by value only where it is one
    /// token-shaped word, or one after an auth scheme (`Bearer x`): never a
    /// plain lowercase word, a label or a value of several words.
    #[test]
    fn only_token_shaped_words_are_scrubbed() {
        assert_eq!(
            values_to_scrub([
                "--define=DB_PASSPHRASE=correcthorsebattery",
                "--define=SESSION_MODE=distributed",
                "--define=API_TOKEN=Bearer abcDEF123456",
                "--define=API_KEY=abcDEF123456 xyzXYZ987654",
                "--//:auth_impl=//:signing_key_target",
            ]),
            ["abcDEF123456"]
        );
    }

    use super::substring_reference as reference;
    use std::collections::BTreeSet;

    /// A seeded xorshift64* generator, so a fuzz case is the same every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545F4914F6CDD1D)
        }

        fn n(&mut self, k: usize) -> usize {
            (self.next() % k as u64) as usize
        }

        fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
            &v[self.n(v.len())]
        }

        fn chance(&mut self, pct: u64) -> bool {
            self.next() % 100 < pct
        }
    }

    const FUZZ_SECRETISH: &[&str] = &[
        "COMMIT_AUTHOR",
        "COMMIT_AUTHOR_NAME",
        "COMMIT_AUTHOR_EMAIL",
        "COMMIT_MESSAGE",
        "BUILDKITE_BUILD_AUTHOR",
        "BUILDKITE_BUILD_AUTHOR_EMAIL",
        "CI_COMMIT_AUTHOR",
        "COMMIT_AUTHOR_TOKEN",
        "MY_COMMIT_MESSAGE",
        "XCOMMIT_AUTHOR",
        "COMMIT_AUTHORS",
        "commit_author",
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
        "header",
        "author",
        "keyword",
        "apikey",
        "access_token",
        "oauth",
        "bearer",
        "pass",
        "pat",
        "sig",
        "signature",
        "x-amz-signature",
        "private_key",
        "client_secret",
        "Authorization",
        "X-Api-Key",
        "SESSIONID",
        "Token",
        "TOKEN",
        "tOkEn",
    ];

    const FUZZ_PLAIN: &[&str] = &[
        "mode",
        "foo",
        "bar",
        "user",
        "host",
        "name",
        "path",
        "value",
        "x",
        "env",
        "build",
        "config",
        "repo",
        "url",
        "cc",
        "jobs",
        "level",
        "TAG",
        "VCS",
        "ROLE",
        "GIT",
        "CI",
        "PATH",
        "HOME",
        "GITHUB_SHA",
        "USER",
        "BRANCH",
    ];

    const FUZZ_FLAGS: &[&str] = &[
        "define",
        "copt",
        "cxxopt",
        "javacopt",
        "host_copt",
        "test_arg",
        "run_under",
        "bazel-flag",
        "build_metadata",
        "action_env",
        "test_env",
        "repo_env",
        "client_env",
        "host_action_env",
        "remote_header",
        "remote_cache_header",
        "remote_exec_header",
        "remote_downloader_header",
        "bes_header",
        "bes-header",
        "bes_backend",
        "remote_cache",
        "bes_results_url",
        "registry",
        "credential_helper",
        "google_credentials",
        "host_jvm_args",
        "jvmopt",
        "linkopt",
        "flag_alias",
        "workspace_status_command",
        "default_override",
        "config",
        "header",
        "headers",
        "header-filter",
        "token",
        "password",
        "client_secret",
        "api_key",
        "bes_keywords",
        "tls_client_key",
        "auth",
        "x_env",
        "token_env",
        "@r//:token",
        "//:password",
        "experimental_remote_downloader",
    ];

    const FUZZ_SEPS: &[&str] = &[
        "=", " ", ":", ": ", "/", "@", ",", ";", "\"", "'", "?", "&", "#", "%", "\\", "--", "-",
        "://", "", "", "", "_", ".", "=", " ", "\t", "%3D", "\n",
    ];

    /// Argument lists for the differential tests: names, flags, values, URLs,
    /// rc entries (nested too), `EXPLICIT_COMMAND_LINE` as JSON and spaced,
    /// as a flag and as the entry itself,
    /// split pairs and `ALLOW_ENV`, every secret a unique marker (`Zq<n>x`,
    /// [`markers`]).
    struct Gen {
        rng: Rng,
        marker: usize,
    }

    impl Gen {
        fn new(seed: u64) -> Self {
            Gen {
                rng: Rng(seed),
                marker: 0,
            }
        }

        fn marker(&mut self) -> String {
            self.marker += 1;
            format!("Zq{}x", self.marker)
        }

        fn word(&mut self) -> String {
            let base = if self.rng.chance(50) {
                *self.rng.pick(FUZZ_SECRETISH)
            } else {
                *self.rng.pick(FUZZ_PLAIN)
            };
            let mut w = match self.rng.n(5) {
                0 => base.to_uppercase(),
                1 => base.to_lowercase(),
                _ => base.to_string(),
            };
            if self.rng.chance(30) {
                let other = if self.rng.chance(50) {
                    *self.rng.pick(FUZZ_SECRETISH)
                } else {
                    *self.rng.pick(FUZZ_PLAIN)
                };
                let sep = *self.rng.pick(&["_", "-", "", "."]);
                w = if self.rng.chance(50) {
                    format!("{w}{sep}{other}")
                } else {
                    format!("{other}{sep}{w}")
                };
            }
            w
        }

        fn url(&mut self) -> String {
            let scheme = *self.rng.pick(&["https", "grpcs", "http", "git+ssh", "s3"]);
            let mut u = format!("{scheme}://");
            match self.rng.n(4) {
                0 => u += &format!("{}:{}@", self.word(), self.marker()),
                1 => u += &format!("{}@", self.marker()),
                2 => u += &format!("u:{}/{}@", self.marker(), self.marker()),
                _ => {}
            }
            u += *self.rng.pick(&["h.example", "h:8080", "[::1]:9", "host"]);
            if self.rng.chance(60) {
                u += "/p";
            }
            if self.rng.chance(60) {
                for i in 0..1 + self.rng.n(3) {
                    u += if i == 0 {
                        "?"
                    } else {
                        *self.rng.pick(&["&", ";", "#"])
                    };
                    let (w, m) = (self.word(), self.marker());
                    u += &format!("{w}={m}");
                }
            }
            u
        }

        fn value(&mut self, depth: usize) -> String {
            let mut v = String::new();
            for _ in 0..1 + self.rng.n(4) {
                match self.rng.n(9) {
                    0 | 1 => v += &self.marker(),
                    2 => v += &self.word(),
                    3 => v += &self.url(),
                    4 if depth > 0 => v += &self.token(depth - 1),
                    5 => v += &format!("{}={}", self.word(), self.marker()),
                    6 => v += &format!("-D{}={}", self.word(), self.marker()),
                    7 => v += &format!("--{} {}", self.word(), self.marker()),
                    _ => v += &format!("@{}", self.marker()),
                }
                v += *self.rng.pick(FUZZ_SEPS);
            }
            v
        }

        fn flag(&mut self) -> String {
            if self.rng.chance(70) {
                self.rng.pick(FUZZ_FLAGS).to_string()
            } else {
                self.word()
            }
        }

        fn token(&mut self, depth: usize) -> String {
            match self.rng.n(14) {
                0..=2 => format!("--{}={}", self.flag(), self.value(depth)),
                3 => format!("--{}", self.flag()),
                4 => format!("{}={}", self.word(), self.value(depth)),
                5 if depth > 0 => {
                    let section = *self
                        .rng
                        .pick(&["build", "common", "test", "build:ci", "always"]);
                    let n = self.rng.n(3);
                    format!("--default_override={n}:{section}={}", self.token(depth - 1))
                }
                6 => format!("--default_override={}", self.value(depth)),
                7 if depth > 0 => format!("--{}={}", self.flag(), self.token(depth - 1)),
                8 => format!("--{}=-D{}={}", self.flag(), self.word(), self.value(depth)),
                9 => self.url(),
                10 => self.value(depth),
                11 if depth > 0 => {
                    let tokens: Vec<String> = (0..1 + self.rng.n(3))
                        .map(|_| self.token(depth - 1))
                        .collect();
                    let command_line = if self.rng.chance(50) {
                        serde_json::to_string(&tokens).expect("JSON")
                    } else {
                        tokens.join(" ")
                    };
                    let flag = if self.rng.chance(50) {
                        "--build_metadata="
                    } else {
                        ""
                    };
                    format!("{flag}{EXPLICIT_COMMAND_LINE_KEY}={command_line}")
                }
                12 => format!("--{}={}", self.flag(), self.marker()),
                _ => self.marker(),
            }
        }

        fn args(&mut self) -> Vec<String> {
            let mut out: Vec<String> = (0..1 + self.rng.n(5)).map(|_| self.token(2)).collect();
            if self.rng.chance(30) {
                let i = self.rng.n(out.len());
                let first = format!("--{}", self.flag());
                if self.rng.chance(40) {
                    out.insert(i, format!("--default_override=0:build={first}"));
                } else {
                    out.insert(i, first);
                }
            }
            if self.rng.chance(20) {
                let (w, f, m) = (self.word(), self.flag(), self.marker());
                out.push(format!("--{f}=--{w}"));
                out.push(format!("--{f}={m}"));
            }
            if self.rng.chance(10) {
                let pattern = *self.rng.pick(&["*", "FOO", "GITHUB_*", "", "TOKEN*"]);
                out.insert(0, format!("--build_metadata=ALLOW_ENV={pattern}"));
            }
            out
        }
    }

    /// The markers (`Zq<n>x`) in `s`.
    fn markers(s: &str) -> BTreeSet<&str> {
        let b = s.as_bytes();
        let mut out = BTreeSet::new();
        let mut i = 0;
        while i + 1 < b.len() {
            if b[i] == b'Z' && b[i + 1] == b'q' {
                let mut j = i + 2;
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 2 && j < b.len() && b[j] == b'x' {
                    out.insert(&s[i..=j]);
                    i = j;
                }
            }
            i += 1;
        }
        out
    }

    /// The markers the substring rule hid in each argument of `args` that
    /// [`redact_shown_args`] shows, with the argument.
    fn shown_leaks(args: &[&str]) -> Vec<String> {
        let old = reference::redact_shown_args(args.iter().copied());
        let new = redact_shown_args(args.iter().copied(), &[]);
        assert_eq!(old.len(), new.len());
        let mut leaks = vec![];
        for ((arg, old), new) in args.iter().zip(&old).zip(&new) {
            let (old, new) = (markers(old), markers(new));
            for leaked in new.difference(&old) {
                leaks.push(format!("{leaked} in {arg:?}: {new:?} (args {args:?})"));
            }
        }
        leaks
    }

    /// The shown rule hides at least what the substring rule did, as it
    /// was copied into [`reference`]: it is that rule, with an rc
    /// entry read as its option (wrapped again too), a flag in a flag's
    /// value read as itself, `--build_metadata=EXPLICIT_COMMAND_LINE=` read
    /// as its entry; with [`NOT_SECRET_KEYS`] shown, as the reference shows
    /// them too (the one change made to it; the generator names those keys
    /// and near misses, and nothing is skipped). A seeded differential fuzz
    /// over generated argument lists ([`Gen`]), each secret a unique
    /// marker: no argument shows a marker the reference hid. Then the
    /// shapes that once did: a nested flag cut later than its first word
    /// (`--test_arg=--token x https://…`), `EXPLICIT_COMMAND_LINE` spaced
    /// and as spaced JSON, a `--default_override` wrapped twice, and a pair
    /// whose second half is an rc entry.
    #[test]
    fn the_shown_rule_hides_at_least_the_substring_rule() {
        let mut generate = Gen::new(0x8badf00d_1830_0008);
        let (mut keyed, mut leaks) = (0, vec![]);
        for _ in 0..120_000 {
            let args = generate.args();
            keyed += args
                .iter()
                .any(|a| NOT_SECRET_KEYS.iter().any(|k| a.contains(k)))
                as usize;
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            leaks.extend(shown_leaks(&args));
        }
        assert!(keyed > 1_000, "{keyed} lists name a commit key");
        for args in [
            &["--test_arg=--token Zq1x https://h/x?y=1"][..],
            &[
                "--build_metadata=EXPLICIT_COMMAND_LINE=--remote_header=x-api-key=abc --access_token Zq2x",
            ],
            &[
                r#"--build_metadata=EXPLICIT_COMMAND_LINE=["--define=API_TOKEN=a", "--access_token", "Zq3x"]"#,
            ],
            &[
                "--default_override=0:build=--default_override=0:build=--remote_header=x-api-key=Zq4x",
            ],
            &["--default_override=0:build=--default_override=0:build=--define=API_TOKEN=Zq5x"],
            &[
                "--default_override=--password",
                "--default_override=0:build=--foo=Zq7x",
            ],
            &["--client_env", "--default_override=0:common=Zq8x"],
            &["--remote_header", "--default_override=0:common=x=Zq9x"],
        ] {
            assert!(
                !reference::redact_shown_args(args.iter().copied())
                    .concat()
                    .contains("Zq"),
                "the reference hides {args:?}"
            );
            leaks.extend(shown_leaks(args));
        }
        assert!(
            leaks.is_empty(),
            "{} leaks:\n{}",
            leaks.len(),
            leaks.join("\n")
        );
        assert_eq!(
            redact_shown_args(
                ["--bazel-flag=--default_override=0:build=--define=API_TOKEN=x"],
                &[]
            ),
            [format!(
                "--bazel-flag=--default_override=0:build=--define=API_TOKEN={REDACTED}"
            )],
            "beyond the reference: an rc entry in a flag's value"
        );
    }

    /// The texts of a fuzz event's payload a reader sees.
    fn payload_texts(event: &ProtoBuildEvent) -> Vec<String> {
        match event.payload.as_ref() {
            Some(Payload::UnstructuredCommandLine(u)) => u.args.clone(),
            Some(Payload::OptionsParsed(o)) => o.cmd_line.clone(),
            Some(Payload::BuildMetadata(b)) => {
                b.metadata.iter().map(|(k, v)| format!("{k}={v}")).collect()
            }
            Some(Payload::WorkspaceStatus(w)) => w
                .item
                .iter()
                .map(|i| format!("{}={}", i.key, i.value))
                .collect(),
            Some(Payload::StructuredCommandLine(cl)) => cl
                .sections
                .iter()
                .flat_map(|section| match &section.section_type {
                    Some(SectionType::ChunkList(c)) => c.chunk.clone(),
                    Some(SectionType::OptionList(l)) => l
                        .option
                        .iter()
                        .flat_map(|o| [o.combined_form.clone(), o.option_value.clone()])
                        .collect(),
                    None => vec![],
                })
                .collect(),
            _ => vec![],
        }
    }

    /// `args` as Bazel's structured command line writes them: each
    /// `--name=value` an option, every other one written `--name value`
    /// (as Bazel writes an option given as two arguments), and the rest
    /// chunks.
    fn structured(args: &[String]) -> Payload {
        use axl_proto::command_line::{
            ChunkList, CommandLineSection, OptionList, command_line_section,
        };
        let mut chunks = vec![];
        let mut options = vec![];
        for (j, a) in args.iter().enumerate() {
            match a.strip_prefix("--").and_then(|f| f.split_once('=')) {
                Some((name, value)) => options.push(CmdOption {
                    combined_form: if j % 2 == 0 {
                        format!("--{name} {value}")
                    } else {
                        a.clone()
                    },
                    option_name: name.to_owned(),
                    option_value: value.to_owned(),
                    ..Default::default()
                }),
                None => chunks.push(a.clone()),
            }
        }
        Payload::StructuredCommandLine(CommandLine {
            sections: vec![
                CommandLineSection {
                    section_type: Some(command_line_section::SectionType::ChunkList(ChunkList {
                        chunk: chunks,
                    })),
                    ..Default::default()
                },
                CommandLineSection {
                    section_type: Some(command_line_section::SectionType::OptionList(OptionList {
                        option: options,
                    })),
                    ..Default::default()
                },
            ],
            ..Default::default()
        })
    }

    /// The stream ([`redact_event`]) and the history's copy of it (then
    /// [`redact_event_shown`]) hide at least what the substring rule's
    /// stream did ([`reference::redact_event`]), in an unstructured and a
    /// structured command line (an option written `--name value` too),
    /// parsed options, build metadata (`EXPLICIT_COMMAND_LINE` among it) and
    /// workspace status built from fuzzed argument lists ([`Gen`]).
    #[test]
    fn the_stream_and_the_history_hide_at_least_the_substring_rules_stream() {
        use axl_proto::build_event_stream::{OptionsParsed, WorkspaceStatus, workspace_status};
        let mut generate = Gen::new(0x8badf00d_1830_0008 ^ 0x55);
        let mut leaks = vec![];
        for i in 0..75_000 {
            let args = generate.args();
            let event = ProtoBuildEvent {
                payload: Some(match i % 5 {
                    4 => structured(&args),
                    0 => Payload::UnstructuredCommandLine(ProtoUnstructured { args: args.clone() }),
                    1 => Payload::OptionsParsed(OptionsParsed {
                        cmd_line: args.clone(),
                        ..Default::default()
                    }),
                    2 => Payload::BuildMetadata(ProtoBuildMetadata {
                        metadata: args
                            .iter()
                            .enumerate()
                            .map(|(j, a)| match a.split_once('=') {
                                Some((k, v)) if !k.is_empty() => {
                                    (k.trim_start_matches('-').to_owned(), v.to_owned())
                                }
                                _ => (format!("K{j}"), a.clone()),
                            })
                            .chain([(
                                EXPLICIT_COMMAND_LINE_KEY.to_owned(),
                                serde_json::to_string(&args).expect("JSON"),
                            )])
                            .collect(),
                    }),
                    _ => Payload::WorkspaceStatus(WorkspaceStatus {
                        item: args
                            .iter()
                            .map(|a| {
                                let (key, value) = a.split_once('=').unwrap_or(("K", a));
                                workspace_status::Item {
                                    key: key.to_owned(),
                                    value: value.to_owned(),
                                }
                            })
                            .collect(),
                    }),
                }),
                ..Default::default()
            };
            let mut old = event.clone();
            reference::redact_event(&mut old);
            let mut stream = event.clone();
            redact_event(&mut stream);
            let history =
                redact_event_shown(&stream, Some(&event)).unwrap_or_else(|| stream.clone());
            let old = payload_texts(&old);
            let hidden_before: BTreeSet<&str> = old.iter().flat_map(|t| markers(t)).collect();
            for (copy, texts) in [
                ("stream", payload_texts(&stream)),
                ("history", payload_texts(&history)),
            ] {
                let shown: BTreeSet<&str> = texts.iter().flat_map(|t| markers(t)).collect();
                for leaked in shown.difference(&hidden_before) {
                    leaks.push(format!("{copy}: {leaked} of {args:?}: {texts:?}"));
                }
            }
        }
        assert!(
            leaks.is_empty(),
            "{} leaks:\n{}",
            leaks.len(),
            leaks.join("\n")
        );
    }

    /// Invariant B: scrubbing never rewrites a label, a path segment or a
    /// plain word. With each setting given (whatever place it is given in),
    /// what a copy is scrubbed of ([`values_to_scrub`]) finds nothing in
    /// labels, paths, URLs, numbers, flags and words that hold the same
    /// text: a path, a number, a relative label, a URL or a flag taken as
    /// the value is still hidden where it is shown, but never scrubbed.
    #[test]
    fn scrubbing_never_rewrites_a_label_a_path_or_a_word() {
        let settings = [
            ("AUTH", "internal"),
            ("API_KEY", "production"),
            ("TOKENIZER", "sentencepiece"),
            ("KEYSPACE", "analytics"),
            ("AUTH", "disabled"),
            ("API_TOKEN", "//internal:x"),
            ("SECRET", "pkg/..."),
            ("KEY_PATH", "/home/runner/keys/id_ed25519"),
            ("GOOGLE_CREDENTIALS", "/path/creds.json"),
            ("HEADER_DIR", "include/foo"),
            ("API_KEY_VERSION", "20240101"),
            ("AUTH_IMPL", "pkg:impl_v2xyz"),
            ("AUTH_IMPL", "//pkg:impl_v2xyz"),
            ("TOKEN", "./deploy-prod.sh"),
            ("SESSION_URL", "https://h.example/session"),
        ];
        let texts = [
            "//internal:x",
            "//production:app",
            "@sentencepiece//:x",
            "//analytics/...",
            "//disabled:y",
            "//pkg/...",
            "bazel-out/k8-fastbuild/bin/production/app",
            "/home/runner/work/internal/x.cc",
            "external/sentencepiece/BUILD.bazel",
            "src/analytics/main.go",
            "the build is disabled for internal use",
            "production",
            "sentencepiece",
            "/home/runner/keys/id_ed25519",
            "/path/creds.json",
            "-Iinclude/foo",
            "20240101",
            "//pkg:impl_v2xyz",
            "-Xlint:deprecation",
            "--verbose_failures",
            "./deploy-prod.sh --verbose",
            "https://h.example/session",
        ];
        let mut checked = 0;
        for (name, value) in settings {
            for args in [
                vec![format!("--define={name}={value}")],
                vec![format!(
                    "--default_override=0:build=--define={name}={value}"
                )],
                vec![format!("--copt=-D{name}={value}")],
                vec![format!("{name}={value}")],
                vec![format!("--action_env={name}={value}")],
                vec![format!("--run_under=env {name}={value} sh")],
                vec![format!("--{}", name.to_lowercase()), value.to_owned()],
                vec![
                    format!("--test_arg=--{}", name.to_lowercase()),
                    format!("--test_arg={value}"),
                ],
                vec![format!("--{}={value}", name.to_lowercase())],
                vec![format!(
                    "--run_under=sh -c '{name}={value} ./deploy-prod.sh --verbose'"
                )],
                vec!["--auth-debug".to_owned(), "-Xlint:deprecation".to_owned()],
                vec![format!(
                    "--test_arg=--{} -Xlint:deprecation",
                    name.to_lowercase()
                )],
            ] {
                let values = values_to_scrub(args.iter().map(String::as_str));
                for text in texts {
                    checked += 1;
                    assert!(
                        redaction_ranges(text.as_bytes(), &values).is_empty(),
                        "{args:?} scrubs {values:?} out of {text:?}"
                    );
                }
            }
        }
        assert!(checked > 2500, "{checked}");
    }

    /// What a copy is scrubbed of by value: a URL login's password
    /// whatever its shape, and the token-shaped words of what a shown
    /// command line hides (a header's, a secret-named setting's, an rc
    /// entry's alike, given as the next argument too), quotes trimmed;
    /// never a plain word, a path, a label or a short value.
    #[test]
    fn values_to_scrub_are_a_urls_password_and_token_shaped_secrets() {
        assert_eq!(
            values_to_scrub([
                "--remote_header=Authorization=Bearer AbcDef123456",
                "--bes_header",
                "x-api-key=Key0987654321",
                "--define=API_TOKEN=\"tok3n_Value9\"",
                "--default_override=0:build=--copt=-DPASSWORD=Hunter2Hunter2",
                "--bes_backend=grpcs://ci:plainpassword@bes.example",
                "--remote_cache=https://u:short@cache.example",
            ]),
            [
                "AbcDef123456",
                "Key0987654321",
                "tok3n_Value9",
                "Hunter2Hunter2",
                "plainpassword",
            ]
        );
        assert!(
            values_to_scrub([
                "--define=API_TOKEN=production",
                "--define=SECRET=//pkg:x",
                "--define=KEY_PATH=/home/runner/keys/id",
                "--define=AUTH=Ab1",
                "--action_env=CC=clang-18-Wrapper",
                "--remote_header=x-env=production",
            ])
            .is_empty()
        );
    }

    /// A header's value is a secret only where the header reads as one's,
    /// by its name or an auth scheme; given as the next argument too.
    #[test]
    fn only_a_secret_headers_value_is_scrubbed() {
        assert_eq!(
            values_to_scrub([
                "--remote_exec_header=x-platform=linux-x86_64",
                "--remote_header=x-instance=Prod-us-east1",
                "--bes_header",
                "x-build-group=Group12345",
                "--remote_header=x-trace=Bearer TraceTok3n99",
                "--default_override=0:build=--remote_header=x-cache-api-key=RcK3yValue99",
                "--remote_header",
                "Cookie: session=Ses5ionValue1",
                "--test_arg=--remote_header=x-platform=Linux1234Targ",
                "--bazel-flag=--remote_header=x-platform=Linux1234Nest",
                "--bes_header",
                "x-goog-request-params=key=Value12345Next",
                "--test_arg=--remote_header=x-api-key=NestedK3yValue",
                "--default_override=0:build=--remote_header",
                "--default_override=0:build=x-platform=Linux1234Split",
                "--default_override=0:build=--remote_header",
                "--default_override=0:build=x-api-key=SplitRcK3y99",
            ]),
            [
                "TraceTok3n99",
                "RcK3yValue99",
                "session=Ses5ionValue1",
                "Ses5ionValue1",
                "NestedK3yValue",
                "x-api-key=NestedK3yValue",
                "SplitRcK3y99"
            ]
        );
    }

    /// A secret with a `/` that reads as base64 is scrubbed; a path or a
    /// URL is not.
    #[test]
    fn a_base64_secret_with_a_slash_is_scrubbed() {
        assert_eq!(
            values_to_scrub([
                "--remote_header=Authorization=Basic dXNlcjpwYXNz/d29yZDEyMw==",
                "--define=AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "--define=API_KEY_FILE=certs/Prod/key2.pem",
                "--define=SECRET_DIR=/Users/Runner/Secrets2",
                "--define=SECRET_KEY=wJalrXUtnFEMI//K7MDENG+bPxRfiCYEXAMPLEKEY",
                "--define=AUTH_PATH=~/Keys/Deploy2Key",
                "--define=KEY_NAME=lowercase/path/only1",
            ]),
            [
                "dXNlcjpwYXNz/d29yZDEyMw==",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "wJalrXUtnFEMI//K7MDENG+bPxRfiCYEXAMPLEKEY",
            ]
        );
    }

    /// The commit's author and message, which CI runners pass as build
    /// metadata ([`NOT_SECRET_KEYS`]), are shown and never scrubbed, though
    /// their names hold `auth` and their values may hold secret words; a
    /// flag of the same name and a name merely holding one are not exempt.
    #[test]
    fn a_commits_author_and_message_are_shown() {
        let r = REDACTED;
        assert_eq!(
            redact_shown_args(
                [
                    "--build_metadata=COMMIT_AUTHOR=Ada Lovelace",
                    "--build_metadata=COMMIT_MESSAGE=feat(auth): rotate the token",
                    "--default_override=0:build=--build_metadata=BUILDKITE_BUILD_AUTHOR=Ada",
                    "CI_COMMIT_AUTHOR=Ada",
                    "--action_env=COMMIT_AUTHOR_EMAIL=ada@example.com",
                    "--commit_author=Ada",
                    "--build_metadata=COMMIT_AUTHOR_TOKEN=x",
                ],
                &[]
            ),
            [
                "--build_metadata=COMMIT_AUTHOR=Ada Lovelace".to_string(),
                "--build_metadata=COMMIT_MESSAGE=feat(auth): rotate the token".into(),
                "--default_override=0:build=--build_metadata=BUILDKITE_BUILD_AUTHOR=Ada".into(),
                "CI_COMMIT_AUTHOR=Ada".into(),
                format!("--action_env=COMMIT_AUTHOR_EMAIL={r}"),
                format!("--commit_author={r}"),
                format!("--build_metadata=COMMIT_AUTHOR_TOKEN={r}"),
            ],
            "an env var's value still follows the allowlist"
        );
        assert_eq!(
            redact_entry("COMMIT_AUTHOR", "Ada Lovelace"),
            "Ada Lovelace"
        );
        assert!(
            values_to_scrub(["--build_metadata=COMMIT_MESSAGE=feat(auth): add GridViewWidget"])
                .is_empty()
        );
    }

    /// Scrubbing by value never takes free text a shown command line hides
    /// after a secret-named first word, nor a value of several words: a
    /// label named in a commit's subject survives the copy scrubbed of the
    /// run's secrets.
    #[test]
    fn a_label_in_hidden_free_text_is_never_scrubbed() {
        let label = b"//:GridViewWidget";
        for args in [
            &["--build_metadata=AUTH_NOTE=feat add GridViewWidget"][..],
            &["--build_metadata=NOTE=feat(auth): add GridViewWidget"],
            &["--test_arg=--token GridViewWidget"],
            &["--define=API_TOKEN=GridView GridViewWidget"],
        ] {
            let shown = redact_shown_args(args.iter().copied(), &[]);
            assert!(
                !shown.concat().contains("GridViewWidget"),
                "{args:?}: {shown:?}"
            );
            let values = values_to_scrub(args.iter().copied());
            assert!(
                redaction_ranges(label, &values).is_empty(),
                "{args:?} scrubs {values:?}"
            );
        }
        assert_eq!(
            values_to_scrub(["--define=API_TOKEN=GridViewWidget"]),
            ["GridViewWidget"],
            "one token-shaped word is scrubbed"
        );
    }

    /// An env-passthrough flag's value given as the next argument may be a
    /// URL whose query holds the `=` that splits a `KEY=VALUE`: its login is
    /// hidden in the key too, whatever the allowlist.
    #[test]
    fn an_env_values_key_has_its_url_login_hidden() {
        for allow in [
            "--build_metadata=ALLOW_ENV=FOO",
            "--build_metadata=ALLOW_ENV=*",
        ] {
            let shown =
                redact_shown_args([allow, "--action_env", "https://u:pw1secret@h/x?a=b"], &[]);
            assert!(!shown.concat().contains("pw1secret"), "{shown:?}");
        }
        assert_eq!(
            redact_shown_args(["--action_env", "https://u:hunter2@h/x?a=true"], &[])[1],
            format!("https://{REDACTED}@h/x?a=true")
        );
    }

    /// An `EXPLICIT_COMMAND_LINE` entry, spaced or JSON, hides what the
    /// substring rule hid of it as the setting it is, besides what its
    /// arguments hide as a command line: a secret given as the next
    /// argument of a secret-named or header flag never shows.
    #[test]
    fn an_explicit_command_line_entry_hides_what_the_substring_rule_did() {
        for value in [
            "--remote_header Authorization: Bearer abcDEF123456",
            r#"["--client_secret", "s3cr3tValue1"]"#,
        ] {
            let entry = redact_entry(EXPLICIT_COMMAND_LINE_KEY, value);
            assert!(
                !entry.contains("abcDEF123456") && !entry.contains("s3cr3tValue1"),
                "{value:?}: {entry:?}"
            );
            let flag = format!("--build_metadata={EXPLICIT_COMMAND_LINE_KEY}={value}");
            let shown = redact_shown_args([flag.as_str()], &[]);
            assert!(!shown[0].contains("abcDEF123456") && !shown[0].contains("s3cr3tValue1"));
            let event = ProtoBuildEvent {
                payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                    metadata: [(EXPLICIT_COMMAND_LINE_KEY.to_string(), value.to_string())].into(),
                })),
                ..Default::default()
            };
            let Some(Payload::BuildMetadata(bm)) =
                redact_event_shown(&event, None).and_then(|e| e.payload)
            else {
                panic!("build metadata");
            };
            assert_eq!(bm.metadata[EXPLICIT_COMMAND_LINE_KEY], entry);
        }
        assert_eq!(
            redact_entry(EXPLICIT_COMMAND_LINE_KEY, r#"["--jobs=4", "//a:b"]"#),
            r#"["--jobs=4", "//a:b"]"#,
            "an entry that hides nothing is kept as written"
        );
    }

    /// The history's copy reads each text as Bazel wrote it too, where the
    /// stream's rules changed it: a stream redaction that takes a secret
    /// word out of a name (a URL's login in an env var's key, allowlisted)
    /// leaves the name's value hidden, in parsed options and in a
    /// structured option; and so does the stream's text alone, which reads
    /// the marker the stream left in the name as a secret word.
    #[test]
    fn the_history_copy_reads_what_bazel_wrote_too() {
        use axl_proto::build_event_stream::OptionsParsed;
        use axl_proto::command_line::{CommandLineSection, OptionList, command_line_section};
        let flag = "--repo_env=https://ci:token1@h.example/x?a=Zq1x";
        let given = ProtoBuildEvent {
            payload: Some(Payload::OptionsParsed(OptionsParsed {
                cmd_line: vec!["--build_metadata=ALLOW_ENV=*".into(), flag.into()],
                ..Default::default()
            })),
            ..Default::default()
        };
        let mut streamed = given.clone();
        assert!(redact_event(&mut streamed));
        let leaks = |e: Option<ProtoBuildEvent>| {
            payload_texts(&e.unwrap_or_else(|| streamed.clone())).concat()
        };
        assert!(
            !leaks(redact_event_shown(&streamed, None)).contains("Zq1x"),
            "the stream's text alone hides it too, its marker read as a secret word"
        );
        let shown = redact_event_shown(&streamed, Some(&given));
        assert!(shown.is_some() && !leaks(shown).contains("Zq1x"));

        let given = ProtoBuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                sections: vec![CommandLineSection {
                    section_type: Some(command_line_section::SectionType::OptionList(OptionList {
                        option: vec![
                            CmdOption {
                                combined_form: "--build_metadata=ALLOW_ENV=*".into(),
                                option_name: "build_metadata".into(),
                                option_value: "ALLOW_ENV=*".into(),
                                ..Default::default()
                            },
                            CmdOption {
                                combined_form: flag.into(),
                                option_name: "repo_env".into(),
                                option_value: flag["--repo_env=".len()..].into(),
                                ..Default::default()
                            },
                        ],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        };
        let mut streamed = given.clone();
        assert!(redact_event(&mut streamed));
        let Some(Payload::StructuredCommandLine(cl)) =
            redact_event_shown(&streamed, Some(&given)).and_then(|e| e.payload)
        else {
            panic!("a structured command line");
        };
        let Some(SectionType::OptionList(list)) = &cl.sections[0].section_type else {
            panic!("options");
        };
        let option = &list.option[1];
        assert!(
            !option.combined_form.contains("Zq1x") && !option.option_value.contains("Zq1x"),
            "{option:?}"
        );
    }

    /// A header given in a `.bazelrc` as its flag and its value apart
    /// (`build --remote_header x-api-key=…`) is hidden as the header's
    /// value, the rc entry's wrapper and the header's name kept, and that
    /// value is scrubbed by value.
    #[test]
    fn an_rc_header_given_apart_hides_and_scrubs_its_value() {
        let args = [
            "--default_override=0:build=--remote_header",
            "--default_override=0:build=x-api-key=RcHeaderKey123",
        ];
        assert_eq!(
            redact_shown_args(args, &[])[1],
            format!("--default_override=0:build=x-api-key={REDACTED}")
        );
        assert_eq!(values_to_scrub(args), ["RcHeaderKey123"]);
    }

    /// What is scrubbed by value is read from how the shown rule cut it
    /// ([`Cut`]): a setting's value is, free text after a secret-named
    /// first word never is, even one token-shaped word; a JSON list's
    /// token is scrubbed without its quotes and bracket.
    #[test]
    fn scrubbing_follows_how_the_rule_cut() {
        assert_eq!(
            secret_setting_cut("--define=API_TOKEN=x"),
            Some((19, Cut::Value))
        );
        assert_eq!(
            secret_setting_cut("--test_arg=--token x"),
            Some((19, Cut::AfterFirstWord))
        );
        assert!(values_to_scrub(["--test_arg=--token Tok3nValue99"]).is_empty());
        assert_eq!(
            values_to_scrub(["--test_arg=--token=Tok3nValue99"]),
            ["Tok3nValue99"]
        );
        assert_eq!(
            values_to_scrub([
                r#"--build_metadata=EXPLICIT_COMMAND_LINE=["--define=API_TOKEN=JsonTok3n99"]"#
            ]),
            ["JsonTok3n99"]
        );
        assert_eq!(scrubbed_token(r#""JsonTok3n99"]"#), Some("JsonTok3n99"));
    }

    /// An `EXPLICIT_COMMAND_LINE` written as one string is split at
    /// whitespace, which splits a header's value given with a space; it is
    /// hidden from its first change on, the flag and the entry alike.
    #[test]
    fn a_spaced_explicit_command_line_hides_from_its_first_change() {
        let value =
            "aspect build --define=X=1 --remote_header=Authorization: Bearer EclSpacedTok3n66 //:g";
        let flag = format!("--build_metadata=EXPLICIT_COMMAND_LINE={value}");
        let rc = format!("--default_override=0:build={flag}");
        for shown in [
            redact_shown_args([flag.as_str()], &[]).remove(0),
            redact_shown_args([rc.as_str()], &[]).remove(0),
            redact_entry(EXPLICIT_COMMAND_LINE_KEY, value),
        ] {
            assert!(!shown.contains("EclSpacedTok3n66"), "{shown}");
            assert!(shown.contains("--remote_header=Authorization:"), "{shown}");
        }
    }

    /// A value the stream hid whole (a flag read as the previous header
    /// flag's value) may have been a secret-named flag, so it hides the next
    /// value of its flag, read from the stream's text alone as a live
    /// surface reads it.
    #[test]
    fn a_wholly_hidden_value_hides_the_next_one_of_its_flag() {
        for args in [
            &[
                "--default_override=0:build=--remote_exec_header",
                "--copt=--cookie",
                "--copt=SECRETVALUE1",
            ][..],
            &[
                "--remote-header",
                "--repo=--Password",
                "--repo=SECRETVALUE1",
            ],
        ] {
            let streamed = redact_command_args(args, &effective_allow_env(&[]));
            let live = redact_shown_args(streamed.iter().map(String::as_str), &[]);
            assert!(
                !live.concat().contains("SECRETVALUE1"),
                "{args:?}: {live:?}"
            );
            let given = redact_shown_args(args.iter().copied(), &[]);
            assert!(
                !given.concat().contains("SECRETVALUE1"),
                "{args:?}: {given:?}"
            );
        }
    }

    /// A flag carried in another's value with a URL after a space keeps
    /// the URL's login hidden.
    #[test]
    fn a_url_after_a_nested_flag_has_its_login_hidden() {
        for (arg, secret) in [
            (
                "--test_arg=--url https://user:Passw0rd123@host/x",
                "Passw0rd123",
            ),
            ("--run_under=--foo grpcs://u:pw@h", "u:pw"),
        ] {
            let streamed = redact_command_args(&[arg], &effective_allow_env(&[]));
            assert!(!streamed[0].contains(secret), "{streamed:?}");
            assert!(
                streamed[0].contains(&format!("://{REDACTED}@")),
                "{streamed:?}"
            );
        }
    }

    /// Invariant B holds for lowercase words, labels with a `:`, paths
    /// with a `/` and numbers; a mixed-case word, a file name or a version
    /// with letters held in a secret-named setting is token-shaped and is
    /// scrubbed wherever it is, an accepted cost (a JWT has dots too).
    #[test]
    fn mixed_case_words_file_names_and_versions_are_scrubbed() {
        for (setting, value) in [
            ("TOKENIZER", "SentencePiece"),
            ("SIGNING_KEY", "release.keystore"),
            ("TLS_KEY", "server.pem"),
            ("HEADER_FILE", "config.h"),
            ("API_KEY_VERSION", "v2.0.1-rc1"),
        ] {
            let arg = format!("--define={setting}={value}");
            assert_eq!(values_to_scrub([arg.as_str()]), [value], "{arg}");
        }
    }

    /// A spaced structured option hides what the stream hid of it as one
    /// string too: a flag after the space and a setting's `=` reads as
    /// itself there.
    #[test]
    fn a_spaced_structured_option_hides_a_flag_in_its_value() {
        let option = CmdOption {
            combined_form: "--test_arg FOO=--remote_header=Authorization: Bearer xyzTok3n9".into(),
            option_name: "test_arg".into(),
            option_value: "FOO=--remote_header=Authorization: Bearer xyzTok3n9".into(),
            ..Default::default()
        };
        let streamed = redact_combined_forms(std::slice::from_ref(&option), |args| {
            redact_command_args(args, &effective_allow_env(&[]))
        });
        assert!(!streamed[0].contains("xyzTok3n9"), "{streamed:?}");
        assert!(streamed[0].starts_with("--test_arg FOO="), "{streamed:?}");
    }

    /// A surface that reads only the stream's text (the terminal UI's
    /// Details, check runs) reads a stream marker as a secret word, so it
    /// hides what the substring rule hid of the text as Bazel wrote it: a
    /// variable's value whose name held a URL's login, and the rest of an
    /// rc entry after a first word the stream redacted.
    #[test]
    fn the_streams_text_alone_hides_what_the_substring_rule_did() {
        for args in [
            &[
                "--build_metadata=ALLOW_ENV=*",
                "--action_env=file://X_COMMIT_AUTHOR:pw@[::1]:8/p#USER=Kv2#KEYSTORE=Kv3#",
            ][..],
            &[
                r#"--default_override=0:build=s3://cc:x@h:443/p#jobs=a&sig=Kv1X=Kv2"--client_secret Kv9=-Authorization@"#,
            ],
        ] {
            let hidden_before = reference::redact_shown_args(args.iter().copied()).concat();
            let streamed = redact_command_args(
                args,
                &effective_allow_env(&collect_allow_env(args.iter().copied())),
            );
            let live = redact_shown_args(streamed.iter().map(String::as_str), &[]).concat();
            let hidden: Vec<&str> = ["Kv1", "Kv2", "Kv3", "Kv9"]
                .into_iter()
                .filter(|m| args.concat().contains(m) && !hidden_before.contains(m))
                .collect();
            assert!(!hidden.is_empty(), "{args:?}: {hidden_before}");
            for marker in hidden {
                assert!(!live.contains(marker), "{marker} of {args:?}: {live}");
            }
        }
    }

    /// Accepted: a JSON `EXPLICIT_COMMAND_LINE` read from the stream's text
    /// alone shows an argument the substring rule hid, where that rule only
    /// hid it by accident. Bazel's text has a header flag's spaced value
    /// (`--bes-header=X=a b`) after the first argument, and the substring
    /// rule read everything up to that space as one secret-named first word
    /// and hid the rest of the list; the stream hides that header's value
    /// first, leaving no space, and the target after it is no secret.
    #[test]
    fn a_json_explicit_command_line_read_from_the_stream_shows_what_is_no_secret() {
        let value = r#"["--copt=x","--bes-header=X=a b","//:visible"]"#;
        let entry = format!("{EXPLICIT_COMMAND_LINE_KEY}={value}");
        assert!(
            !reference::redact_shown_args([entry.as_str()])
                .concat()
                .contains("//:visible")
        );
        let mut event = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: [(EXPLICIT_COMMAND_LINE_KEY.to_string(), value.to_string())].into(),
            })),
            ..Default::default()
        };
        assert!(redact_event(&mut event));
        let Some(Payload::BuildMetadata(bm)) = &event.payload else {
            panic!("build metadata");
        };
        let streamed = &bm.metadata[EXPLICIT_COMMAND_LINE_KEY];
        let live = redact_entry(EXPLICIT_COMMAND_LINE_KEY, streamed);
        assert!(!live.contains("a b"), "{live}");
        assert!(live.contains("//:visible"), "{live}");
    }
}
