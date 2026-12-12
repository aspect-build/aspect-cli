//! Bazel `--credential_helper` implementation.
//!
//! Bazel invokes the helper configured by `--credential_helper`
//! (<https://bazel.build/reference/command-line-reference#flag--credential_helper>)
//! as a short-lived subprocess with the command as its first argument, a request
//! JSON on stdin, and a response JSON on stdout. Bazel calls it as `<helper> get`,
//! so the command is `argv[1]`. The protocol's one command is `get`: read
//! `{"uri": "..."}` and return `{"headers": {"Authorization": ["Bearer <jwt>"]}}`.
//!
//! This helper emits the Aspect login JWT so Bazel attaches it to BES and
//! remote-cache gRPC requests. The request `uri`'s host selects which configured
//! deployment's credential to emit (so a self-hosted deployment's cache/BES gets
//! its own token); a host no configured deployment owns gets no header, so a
//! global `--credential_helper=aspect` never sends a token to a third party. It
//! deliberately bypasses workspace discovery and the rest of the CLI: a tool may
//! invoke it from anywhere and expects it to be fast, so `main` intercepts it
//! before the async runtime. `aspect` thus reserves `get` as a top-level command
//! name; a user task cannot shadow it.
//!
//! Bazel kills a helper that has not answered within `--credential_helper_timeout`
//! (10s by default) and reports only that it timed out, so every step that can
//! wait (reading the credential store, CI's API token, a renewal) ends by one
//! deadline measured from the start of the process, a second short of that
//! timeout, with an error that names the step and a non-zero exit
//! (`resolve_helper_token`). Bazel runs the helper with its client's
//! environment, so a user who raises `--credential_helper_timeout` sets
//! `ASPECT_CREDENTIAL_HELPER_TIMEOUT` to the same whole seconds where `bazel`
//! runs, and the helper waits that much longer.

use anyhow::Context;
use axl_runtime::engine::{login_hint, profile_for_uri, resolve_helper_token, resolve_profile};

/// The credential-helper command, as the spec passes it (`argv[1]`). Also the
/// reserved top-level command name the CLI guards in `cmd`.
pub const GET_COMMAND: &str = "get";

/// Whether argv designates the credential helper (`aspect get`).
pub fn is_invocation() -> bool {
    std::env::args().nth(1).as_deref() == Some(GET_COMMAND)
}

/// Run the `get` command, writing the response JSON to stdout: resolve the
/// Aspect login JWT and return it as a bearer `Authorization` header. An
/// unresolved token is an error (non-zero exit) so a tool never attaches a
/// credential a server will reject.
///
/// Runs before the CLI enters its main async runtime; `resolve_helper_token`
/// runs on a runtime of its own ([`on_blocking_worker`]).
pub fn run() -> anyhow::Result<()> {
    // Read the request `{"uri": "..."}`. A malformed/empty request yields an empty
    // URI, which owns no deployment and so gets no header (see below).
    let mut request = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut request)
        .context("reading credential-helper request from stdin")?;
    let uri = serde_json::from_str::<serde_json::Value>(&request)
        .ok()
        .and_then(|v| v.get("uri").and_then(|u| u.as_str()).map(str::to_owned))
        .unwrap_or_default();

    // The URI's host selects the configured deployment that owns the endpoint, so
    // a self-hosted deployment's cache/BES gets that deployment's own token.
    let resolved = profile_for_uri(&uri).context("resolving the deployment for the request URI")?;

    // Emit a credential only for a host a configured deployment owns; for any
    // other host return no headers so the helper self-scopes by the URI Bazel
    // passes (a global `--credential_helper=aspect` never sends a token to a
    // third-party host) and Bazel falls back to whatever it would otherwise use.
    let Some(deployment) = resolved.deployment else {
        write_response(&no_credential_response())?;
        return Ok(());
    };

    // The helper takes no flags, so $ASPECT_AUTH_PROFILE is the only way to point
    // it at an identity other than the default one.
    let profile = resolve_profile(None);
    let target = deployment.clone();
    let started = axl_runtime::startup::process_start();
    let token = on_blocking_worker(move || resolve_helper_token(&profile, &target, started))?
        .context("resolving the Aspect access token")?
        .with_context(|| {
            // Named the way the user knows it, and given the command that actually
            // re-authenticates it.
            let named = if resolved.builtin {
                "Aspect Cloud".to_string()
            } else {
                format!("the Aspect Workflows deployment '{deployment}'")
            };
            format!(
                "not logged in to {named}; run `{}`",
                login_hint(&deployment)
            )
        })?;

    write_response(&bearer_response(&token))
}

/// `resolve`'s result, run on a `spawn_blocking` worker of a current-thread
/// runtime of its own. `resolve_helper_token` is synchronous, but its refresh
/// and token-exchange paths call `Handle::current().block_on(..)` on async
/// HTTP, so the runtime's own `block_on` must drive the IO and timer drivers
/// meanwhile; a runtime that is only `enter()`ed never does, and those calls
/// hang.
///
/// The runtime is shut down without waiting for blocking work `resolve` left
/// running, such as a DNS lookup (reqwest resolves names on a `spawn_blocking`
/// thread) that a step's deadline cut short: dropping it would wait for that
/// work, past the helper's deadline and Bazel's timeout. The helper exits
/// right after, which ends it.
fn on_blocking_worker<T: Send + 'static>(
    resolve: impl FnOnce() -> T + Send + 'static,
) -> anyhow::Result<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the credential-helper runtime")?;
    let resolved = runtime.block_on(async move { tokio::task::spawn_blocking(resolve).await });
    runtime.shutdown_background();
    resolved.context("running the credential-helper token resolution")
}

/// Write the helper's JSON response to stdout.
///
/// Unlike console output, this is the protocol payload Bazel parses, so a
/// failed write is a failed request: propagate it rather than exiting 0 on a
/// response Bazel never received. (This is why `outln!` is wrong here — see
/// `axl_runtime::out`.)
fn write_response(response: &serde_json::Value) -> anyhow::Result<()> {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{response}").context("writing the credential-helper response to stdout")?;
    stdout
        .flush()
        .context("flushing the credential-helper response to stdout")
}

/// The empty response Bazel reads as "no credential from this helper", so it
/// falls back to whatever it would otherwise use.
fn no_credential_response() -> serde_json::Value {
    serde_json::json!({ "headers": {} })
}

/// The response attaching `token` as a bearer `Authorization` header.
fn bearer_response(token: &str) -> serde_json::Value {
    serde_json::json!({ "headers": { "Authorization": [format!("Bearer {token}")] } })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn no_credential_response_has_empty_headers() {
        // The security-critical shape for an unowned host: headers present but
        // empty, so no token ever reaches a third-party endpoint.
        assert_eq!(
            no_credential_response(),
            serde_json::json!({ "headers": {} })
        );
    }

    #[test]
    fn bearer_response_wraps_the_token() {
        assert_eq!(
            bearer_response("abc.def"),
            serde_json::json!({ "headers": { "Authorization": ["Bearer abc.def"] } })
        );
    }

    /// The resolver's inner `block_on` of a timer-driven future completes:
    /// the runtime's own `block_on` drives its drivers meanwhile.
    #[test]
    fn a_resolver_blocking_on_async_work_completes() {
        let resolved = on_blocking_worker(|| {
            tokio::runtime::Handle::current().block_on(async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                7
            })
        });
        assert_eq!(resolved.unwrap(), 7);
    }

    /// Blocking work a resolver leaves running when it returns, such as a DNS
    /// lookup its deadline cut short (reqwest resolves names on a
    /// `spawn_blocking` thread), does not hold the helper past its answer, so
    /// an error at the helper's deadline reaches Bazel before Bazel's timeout.
    #[test]
    fn blocking_work_left_running_does_not_hold_the_helper() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let left = Duration::from_secs(5);
        let started = Instant::now();

        let resolved = on_blocking_worker(move || {
            tokio::runtime::Handle::current().spawn_blocking(move || held.recv_timeout(left));
            7
        });

        assert_eq!(resolved.unwrap(), 7);
        assert!(started.elapsed() < left / 2, "took {:?}", started.elapsed());
        drop(release);
    }
}
