use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use allocative::Allocative;
use derive_more::Display;
use either::Either;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use starlark::StarlarkResultExt;
use starlark::environment::{GlobalsBuilder, Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::none::NoneOr;
use starlark::values::starlark_value_as_type::StarlarkValueAsType;
use starlark::values::{self, NoSerialize, ProvidesStaticType, ValueLike, starlark_value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::runtime::Handle;

use super::credential_store::{CredentialStore, KeychainNeedsDialog};
use crate::eval::TaskExit;

/// A deployment the CLI can authenticate against: the built-in Aspect
/// deployment or a configured self-hosted one. `configure` discovers these from a
/// deployment endpoint's `/.well-known/oauth-protected-resource` document and
/// records them in `config.json`; `login` mints a token against the selected one.
///
/// `issuer`/`client_id` are the OAuth config the CLI mints a bearer against
/// (interactive PKCE or API-token exchange); absent only when the endpoint
/// advertises no authorization server. `hosts` are the Bazel-facing endpoints
/// (remote cache, BES) whose traffic receives this deployment's login JWT.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Deployment {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "is_false")]
    default: bool,
    /// Whether this is the built-in Aspect Cloud entry rather than a configured
    /// Aspect Workflows deployment. Set only by [`aspect_cloud_deployment`]; `#[serde(skip)]`
    /// keeps a hand-edited `config.json` from claiming Aspect Cloud status and keeps the
    /// flag out of the written file.
    ///
    /// Account identity is this flag, never the name, so a deployment that happens
    /// to be *named* `aspect` is still an ordinary deployment.
    #[serde(skip)]
    builtin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    /// Aspect Cloud API base (`ctx.aspect.auth.api_url`), used by Aspect Cloud
    /// features (GitHub/GitLab token exchange, status comments, budget). Present
    /// only for the built-in Aspect Cloud entry; self-hosted deployments don't run
    /// these endpoints, so it is absent for configured deployments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_url: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    hosts: Vec<String>,
    /// OAuth scopes the login flow requests, exactly as the deployment advertised
    /// them. The deployment is authoritative: it knows its own IdP, so an advertised
    /// set is sent verbatim and never topped up here. Empty (nothing advertised)
    /// falls back to [`DEFAULT_LOGIN_SCOPES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scopes: Vec<String>,
    /// Extra authorization-request parameters the deployment advertised, appended
    /// to the authorize URL verbatim. This is where a provider whose refresh token
    /// is not gated on a scope asks for one — Google wants `access_type=offline`
    /// and `prompt=consent`, neither of which is expressible as a scope. Sorted, so
    /// the URL and the persisted config are stable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    authorize_params: BTreeMap<String, String>,
    /// The capability → host map the deployment advertised (`cache`, `bes`, and
    /// `exec` when it serves remote execution), so `aspect <build|test>
    /// --deployment <name>` wires each to the right Bazel flag. Absent for the
    /// built-in Aspect seed (it advertises none yet) and for a hand-edited
    /// `config.json` entry that omits them. A deployment whose cache and BES are
    /// private records only its `results_url`, unless an earlier configure
    /// recorded them ([`keep_build_endpoints`]).
    #[serde(default, skip_serializing_if = "Endpoints::is_empty")]
    pub(crate) endpoints: Endpoints,
    /// The `redirect_uri` this deployment's login sends the IdP to, exactly as it
    /// advertised it. Absent for a deployment whose document predates the field —
    /// see [`login_redirect_uri`], which derives one in that case. The built-in
    /// Aspect Cloud seed states [`DEFAULT_LOGIN_REDIRECT_URI`] rather than leaving
    /// this empty, so a first login has somewhere to relay through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    login_redirect_uri: Option<String>,
    /// The token endpoint this deployment's login exchanges its authorization
    /// code at, and its credential refreshes at, exactly as it advertised it —
    /// used in place of the one the issuer's OIDC discovery names. A deployment
    /// whose IdP demands a client secret on every token request (Google) serves a
    /// proxy here that attaches it server-side, so the CLI's PKCE request needs
    /// no secret of its own. The authorize endpoint is still discovered from the
    /// issuer. Absent (the usual case) means the discovered one; see
    /// [`vetted_token_endpoint`] for when a recorded one is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_endpoint: Option<String>,
    /// The repository `config.json` this entry's `token_endpoint` was read from,
    /// when it was not the user's own. A checked-in file is not the user's say-so
    /// about where their authorization codes go, so [`vetted_token_endpoint`]
    /// refuses such an endpoint rather than dialing it. Set on load, never written.
    #[serde(skip)]
    token_endpoint_from_repo: Option<String>,
}

/// The OAuth scopes the login flow requests when the deployment advertises none,
/// and the set [`aspect_cloud_deployment`] states for the built-in Aspect Cloud entry.
/// A deployment that advertises its own set is authoritative and this does not
/// apply to it. `offline_access` requests a refresh token so the credential renews
/// without re-login; a provider that gates one differently (Google) advertises the
/// parameters for it in `authorize_params` instead.
const DEFAULT_LOGIN_SCOPES: &[&str] = &["openid", "profile", "email", "offline_access"];

/// The Bazel-facing endpoints a deployment serves, keyed by capability. `cache`
/// is the remote cache (`--remote_cache`), `bes` the build event stream, `exec`
/// the remote executor (`--remote_executor`), present only when the deployment
/// serves remote execution. Any field may be empty (the capability isn't served
/// or predates endpoint advertisement).
///
/// `results_url` is the odd one out: the build-result viewer
/// (`--bes_results_url`), advertised as a top-level `aspect_bes_results_url`
/// because it is a full URL, not a bare host. An `aspect_endpoints` entry by
/// that name is a web-UI-only deployment naming its origin; see
/// [`deployment_from_discovery`]. It is carried here so one struct describes everything BES-adjacent a
/// deployment offers, but it is never host-normalized and never joins the
/// auth-gate `hosts` — it addresses a web UI, not a gRPC endpoint the login JWT
/// is sent to. Empty when the deployment has no web UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct Endpoints {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    cache: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    bes: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    exec: String,
    /// The deployment's own API host. Only Aspect Cloud advertises one today; a
    /// self-hosted deployment that grows API routes advertises its own here and
    /// [`resolve_deployment_api_url`] picks it up with no CLI change.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    api: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) results_url: String,
}

impl Endpoints {
    fn is_empty(&self) -> bool {
        self.cache.is_empty()
            && self.bes.is_empty()
            && self.exec.is_empty()
            && self.api.is_empty()
            && self.results_url.is_empty()
    }

    /// Whether this advertises somewhere Bazel can actually talk to.
    ///
    /// Deliberately narrower than [`Self::is_empty`], which counts `results_url`
    /// and `api` as well. See [`configure_refusal`] for why only Aspect Cloud
    /// requires it.
    fn serves_build_endpoints(&self) -> bool {
        !self.cache.is_empty() || !self.bes.is_empty() || !self.exec.is_empty()
    }
}

/// The status `configure` refuses a discovered `aspect_endpoints` map with, or
/// `None` when it may be recorded.
///
/// Any advertised endpoint makes a deployment: one whose cache and BES sit on a
/// private network advertises only its web UI, and is still worth configuring
/// and logging in to. An empty map is `"not_a_deployment"`.
///
/// Aspect Cloud (`aspect_cloud`) alone must serve a build endpoint, since its
/// recorded endpoints replace the seed's and a viewer-only document would leave
/// `--remote` with nothing to wire. That refusal is `"no_build_endpoints"`.
fn configure_refusal(endpoints: &Endpoints, aspect_cloud: bool) -> Option<&'static str> {
    if endpoints.is_empty() {
        Some("not_a_deployment")
    } else if aspect_cloud && !endpoints.serves_build_endpoints() {
        Some("no_build_endpoints")
    } else {
        None
    }
}

fn is_false(b: &bool) -> bool {
    !b
}

/// Resolved issuer + client_id for the PKCE / api-token / refresh flows,
/// produced from the selected [`Deployment`]. A deployment that advertised no
/// authorization server has neither, so resolving it for a login flow is an error.
#[derive(Debug, Clone)]
struct AuthEnv {
    domain: String,
    client_id: String,
    /// OAuth scopes to request at login: the deployment's advertised set verbatim,
    /// or [`DEFAULT_LOGIN_SCOPES`] when it advertised none.
    scopes: Vec<String>,
    /// Extra authorize-request parameters the deployment advertised, appended to
    /// the authorize URL as-is.
    authorize_params: BTreeMap<String, String>,
    /// The deployment's token endpoint as [`vetted_token_endpoint`] judged it:
    /// `Ok(Some)` is where the browser login exchanges its code, instead of the
    /// discovered endpoint, and what it records on the credential for refresh;
    /// `Err` is why a recorded one is refused. Kept as data rather than logged or
    /// raised here, because the API-token flow resolves this too and never reaches
    /// a token endpoint; [`build_login_session`] is where an `Err` ends the login.
    token_endpoint: Result<Option<String>, String>,
}

impl AuthEnv {
    /// The vetted endpoint the browser login exchanges its code at, if any. A
    /// session only exists once [`build_login_session`] has refused an `Err`.
    fn login_token_endpoint(&self) -> Option<&str> {
        self.token_endpoint.as_ref().ok()?.as_deref()
    }
}

/// Aspect Cloud, seeded so a fresh install can `aspect auth login` with no
/// `configure` step. The seed states the identity — issuer, PKCE client, API —
/// and discovery fills in the endpoints it cannot know; a `config.json` entry
/// under this name is folded in rather than replacing it, so Aspect Cloud can be
/// extended but never redirected. See [`overlay_config_sources`].
/// What Aspect Cloud calls itself — the name `auth status` shows, `--deployment`
/// takes, and every Aspect Cloud edge advertises as RFC 9728 `resource_name`.
///
/// Deliberately not "default" anything: [`DEFAULT_PROFILE`] is the credential slot,
/// and `Deployment::default` is which deployment `--remote` targets, which
/// `auth use` can point at a configured one instead. Aspect Cloud is neither by
/// definition.
///
/// The entry is still identified by its `builtin` flag rather than by this string
/// (see [`Deployment::builtin`]); the name is what the user types.
const ASPECT_CLOUD_DEPLOYMENT_NAME: &str = "aspect-cloud";

/// A second name that addresses Aspect Cloud. Accepted wherever a deployment is
/// named — `--deployment`, `--name` — and a `config.json` entry under it folds into
/// the seed exactly as one under [`ASPECT_CLOUD_DEPLOYMENT_NAME`] does. Never written:
/// anything the CLI records uses the canonical name, so a config carrying this one
/// heals on the next discovery write.
///
/// The obvious short thing to type, and a name a hand-written or older
/// `config.json` may carry. Reserved, so no configured deployment can claim it.
const ASPECT_CLOUD_DEPLOYMENT_ALIAS: &str = "aspect";
const DEFAULT_ISSUER: &str = "https://auth.aspect.build";
/// The account's PKCE client — the "Aspect Build" application client.
///
/// The fallback rather than the source of truth: once discovery has run, the
/// client advertised by [`DEFAULT_DISCOVERY_HOST`] is adopted instead (see
/// [`overlay_config_sources`]), so the deployed value can rotate without a CLI
/// release. This stands in until then — a first login on a fresh machine, or an
/// endpoint that could not be reached — which is why a login never depends on the
/// discovery fetch having succeeded. It still reaches the issuer, as every OAuth
/// login must.
const DEFAULT_CLIENT_ID: &str = "efcf21f7-ebdc-4ffa-9f93-12129dbfdc44";
const DEFAULT_API_URL: &str = "https://api.aspect.build";

/// Where Aspect Cloud relays a CLI login back to the loopback listener.
///
/// The same role [`DEFAULT_CLIENT_ID`] plays: discovery supplies the current value
/// and overrides this, but the seed states one so a login never depends on having
/// discovered anything. Without it a first login on a fresh install would have
/// nowhere to relay through and fail outright.
const DEFAULT_LOGIN_REDIRECT_URI: &str = "https://app.aspect.build/auth/cli/callback";

/// Aspect Cloud's Bazel-facing endpoints, as the seed states them.
///
/// The same role [`DEFAULT_LOGIN_REDIRECT_URI`] plays: discovery records what the
/// deployment actually advertises and [`merge_into_seed`] takes that over these,
/// so an edge can be renamed without a CLI release. Stating them is what makes
/// Aspect Cloud a usable deployment before anything has been discovered, so
/// `aspect setup bazelrc` has somewhere to point on a machine that has never
/// logged in and the rc it writes works as soon as there is a credential.
///
/// No `exec`: Aspect Cloud serves no remote executor today, and a seeded one
/// would put an `--config=aspect-cloud-exec` in every rc pointing nowhere. The
/// day it ships, discovery advertises it before this constant would.
const DEFAULT_CACHE_HOST: &str = "cache.aspect.build";
const DEFAULT_BES_HOST: &str = "bes.aspect.build";
const DEFAULT_RESULTS_URL: &str = "https://app.aspect.build/i/";

/// The host a bare `aspect auth login` probes to discover the Aspect Cloud
/// endpoints, so a fresh install has a working `--remote` without anyone running
/// `aspect auth configure` by hand — see [`configure_default`].
///
/// The API rather than a cache/BES edge: every Aspect Cloud resource advertises
/// the same capability map, so any would serve, but this one is Aspect Cloud's own
/// ([`DEFAULT_API_URL`]) and so is the least likely to be renamed out from under
/// the CLI — which the edges have been.
///
/// What it finds is recorded under Aspect Cloud's own name, not a second one, so
/// `auth status` shows a single entry and `--remote` needs no `--deployment`.
const DEFAULT_DISCOVERY_HOST: &str = "api.aspect.build";

/// The hosts Aspect Cloud serves itself. `configure` records their endpoints on
/// the built-in Aspect Cloud entry rather than deriving a deployment name from the host, so
/// `aspect auth configure cache.aspect.build` lands in the same place as a bare
/// login instead of creating a `cache` deployment beside Aspect Cloud.
///
/// An allowlist rather than "anything on [`DEFAULT_ISSUER`]": the issuer is the
/// right *safety* check (see [`configure_deployment`]) but too broad an identity
/// one — a future Aspect Cloud deployment sharing that issuer would silently
/// absorb into Aspect Cloud. An explicit `--name` still wins, so a second entry
/// for these hosts stays possible when someone wants one.
///
/// `exec` and `remote` are listed ahead of resolving anywhere: `exec` arrives with
/// remote execution, and `remote` may return as a single multiplexed endpoint.
/// Naming them costs nothing — configuring a host that does not resolve fails as
/// unreachable either way — while a host *missing* from this list becomes a stray
/// deployment beside Aspect Cloud the day it ships. Do not prune them for looking
/// dead.
const ASPECT_CLOUD_HOSTS: &[&str] = &[
    "api.aspect.build",
    "app.aspect.build",
    "bes.aspect.build",
    "cache.aspect.build",
    "exec.aspect.build",
    "remote.aspect.build",
];

/// The regional aliases of those same endpoints — `bes.us.aspect.build`,
/// `api.eu.aspect.build`, and so on. They answer with the global names in their
/// discovery document, but a user may well configure the host they were handed,
/// so every service under a region resolves to Aspect Cloud.
///
/// Matched as a suffix so this covers each service in a region without naming the
/// cross product, but the regions themselves are enumerated: an unknown
/// `<service>.<anything>.aspect.build` is far more likely to be another
/// Aspect Cloud deployment than a new region, and absorbing one of those into
/// Aspect Cloud is the failure this allowlist exists to prevent. A genuinely new
/// region is a one-line change here.
const ASPECT_CLOUD_HOST_SUFFIXES: &[&str] = &[".us.aspect.build", ".eu.aspect.build"];

/// Whether `host` is served by Aspect Cloud itself — see [`ASPECT_CLOUD_HOSTS`].
/// `host` is already normalized by [`endpoint_host_str`]; the trailing dot of an
/// absolute FQDN is stripped so `app.aspect.build.` still matches.
fn is_aspect_cloud_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    ASPECT_CLOUD_HOSTS.contains(&host.as_str())
        || ASPECT_CLOUD_HOST_SUFFIXES.iter().any(|s| host.ends_with(s))
}

/// The dot-anchored suffix for Aspect's own domain, which Aspect Cloud endpoints
/// sit under (`remote.<deployment>.aspect.build`).
/// [`deployment_name_from_host`] strips it so an Aspect Cloud endpoint yields a
/// bare deployment name, while a self-hosted one keeps its full domain.
const ASPECT_DOMAIN_SUFFIX: &str = ".aspect.build";

/// Names a configured deployment may not take. The first two are Aspect Cloud's
/// own ([`ASPECT_CLOUD_DEPLOYMENT_NAME`] and [`ASPECT_CLOUD_DEPLOYMENT_ALIAS`]), so
/// an entry under either would shadow it. [`DEFAULT_PROFILE`] is the profile a
/// login lands in when none is named, and the word `auth use` uses for the default
/// deployment, so a deployment called `default` would read ambiguously against
/// both.
const RESERVED_NAMES: &[&str] = &[
    ASPECT_CLOUD_DEPLOYMENT_NAME,
    ASPECT_CLOUD_DEPLOYMENT_ALIAS,
    DEFAULT_PROFILE,
];

/// Whether `name` addresses the built-in Aspect Cloud entry — its own name, or its
/// [`ASPECT_CLOUD_DEPLOYMENT_ALIAS`].
fn names_aspect_cloud(name: &str) -> bool {
    name == ASPECT_CLOUD_DEPLOYMENT_NAME || name == ASPECT_CLOUD_DEPLOYMENT_ALIAS
}

/// Whether `name`, as a user typed it, addresses `deployment`. Its own name, plus
/// the alias for Aspect Cloud — which no configured deployment can take, so this
/// cannot resolve two.
fn names_deployment(deployment: &Deployment, name: &str) -> bool {
    deployment.name == name || (deployment.builtin && names_aspect_cloud(name))
}

fn is_reserved_name(name: &str) -> bool {
    RESERVED_NAMES.contains(&name)
}

/// The error for a configured deployment claiming a [`RESERVED_NAMES`] entry,
/// whether the name came from an explicit `--deployment` or was derived from an
/// Aspect Cloud endpoint (see [`deployment_name_from_host`]). Either way the
/// remedy is an explicit name, so the message asks for one.
fn reserved_name_error(name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "deployment name {name:?} is reserved for the built-in Aspect Cloud entry\n\n\
         Pass --deployment <name> to `aspect auth configure` with a different name."
    )
}

/// The built-in Aspect Cloud entry, re-created on every config load and enriched
/// from `config.json` by [`merge_into_seed`]. Never read from disk: `builtin` is
/// `#[serde(skip)]`, so this is the only thing that can produce one.
///
/// Complete enough to use as it stands — it states Aspect Cloud's login client,
/// its API, and its Bazel-facing endpoints — so everything that reads a
/// deployment works before a first `aspect auth login`. Only the credential is
/// genuinely missing then, and that is the error the user gets.
///
/// Its `hosts` come from the endpoints it states ([`endpoint_hosts`]), as they
/// do for a discovered deployment, so [`deployment_for_host`] recognizes Aspect
/// Cloud's own cache and BES as Aspect Cloud's. Everything that attaches a
/// credential gates on that ownership — the `aspect get` credential helper, the
/// endpoint auth in `lib/aspect_endpoint_auth.axl` — and a host owned by nobody
/// is talked to unauthenticated.
fn aspect_cloud_deployment() -> Deployment {
    let endpoints = Endpoints {
        cache: DEFAULT_CACHE_HOST.to_string(),
        bes: DEFAULT_BES_HOST.to_string(),
        api: DEFAULT_DISCOVERY_HOST.to_string(),
        results_url: DEFAULT_RESULTS_URL.to_string(),
        ..Endpoints::default()
    };
    Deployment {
        name: ASPECT_CLOUD_DEPLOYMENT_NAME.to_string(),
        default: true,
        builtin: true,
        issuer: Some(DEFAULT_ISSUER.to_string()),
        client_id: Some(DEFAULT_CLIENT_ID.to_string()),
        api_url: Some(DEFAULT_API_URL.to_string()),
        hosts: endpoint_hosts(&endpoints),
        login_redirect_uri: Some(DEFAULT_LOGIN_REDIRECT_URI.to_string()),
        // The same set a deployment gets when it advertises nothing: this seed is
        // not discovered from anywhere, so it states what that fallback would give
        // it rather than keeping a second list to drift from. `offline_access`
        // included — the cloud login is an ordinary Authorization-Code flow whose
        // credential expires like any other, and the refresh path below is issuer
        // -agnostic, so the only thing that ever stopped it refreshing was not
        // asking for the token.
        scopes: DEFAULT_LOGIN_SCOPES.iter().map(|s| s.to_string()).collect(),
        authorize_params: BTreeMap::new(),
        endpoints,
        token_endpoint: None,
        token_endpoint_from_repo: None,
    }
}

/// The bare hosts of the Bazel-facing endpoints a deployment serves — cache,
/// BES, executor — deduped and in a stable order: what `hosts` must carry for
/// [`deployment_for_host`] to recognize them as that deployment's.
///
/// Those three and no more, because ownership decides which endpoints receive
/// the login. `api` is the CLI's own, reached with the credential directly
/// rather than through Bazel, and `results_url` is a viewer URL passed to
/// `--bes_results_url` and never dialed.
fn endpoint_hosts(endpoints: &Endpoints) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for value in [&endpoints.cache, &endpoints.bes, &endpoints.exec] {
        push_host(&mut hosts, value);
    }
    hosts
}

/// Append `value`'s bare host to `hosts`, unless it is empty or already there.
fn push_host(hosts: &mut Vec<String>, value: &str) {
    let host = endpoint_host_str(value);
    if !host.is_empty() && !hosts.contains(&host) {
        hosts.push(host);
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DeploymentsConfig {
    #[serde(default)]
    deployments: Vec<Deployment>,
}

fn config_path() -> anyhow::Result<PathBuf> {
    crate::config_json::user_path()
}

/// The `deployments` of the `config.json` at `path`: none for a missing or
/// empty file. Read through [`crate::config_json::snapshot`], so a file it
/// refuses (a byte order mark, a comment, not an object) is refused here
/// with the same reason.
fn load_config_file(path: &PathBuf) -> anyhow::Result<Vec<Deployment>> {
    let Some(object) = crate::config_json::snapshot(path).map_err(|e| anyhow::anyhow!(e))? else {
        return Ok(Vec::new());
    };
    let cfg: DeploymentsConfig = serde_json::from_value(serde_json::Value::Object(object))
        .map_err(|e| anyhow::anyhow!("failed to parse {}: {}", path.display(), e))?;
    Ok(cfg.deployments)
}

/// One config file in the overlay chain, in precedence order (repo before user).
/// `user` marks `~/.aspect/config.json` — the only file `aspect auth remove`
/// edits, which decides the recovery advice for a shadowed entry.
struct ConfigSource {
    path: PathBuf,
    entries: Vec<Deployment>,
    user: bool,
}

/// The config files overlaying the built-in seed, read in precedence order: the
/// repo's `.aspect/config.json` (when the working directory is in a project), then the
/// user's `~/.aspect/config.json`. A missing file reads as no entries.
fn config_sources() -> anyhow::Result<Vec<ConfigSource>> {
    let mut sources = Vec::new();
    if let Some(path) = repo_config_path() {
        let entries = load_config_file(&path)?;
        sources.push(ConfigSource {
            path,
            entries,
            user: false,
        });
    }
    let path = config_path()?;
    let entries = load_config_file(&path)?;
    sources.push(ConfigSource {
        path,
        entries,
        user: true,
    });
    Ok(sources)
}

/// The effective deployment list: the built-in seed, overlaid by each
/// [`config_sources`] file in turn.
///
/// Overlay is by `name` (a later entry replaces an earlier one), so a user can
/// override a repo-declared deployment. The seed is the exception — an entry
/// claiming a [`RESERVED_NAMES`] name is skipped rather than allowed to replace
/// it, since shadowing Aspect Cloud is silent and confusing (`auth status` would
/// render the impostor in Aspect Cloud's section).
///
/// Skipping rather than erroring keeps a config that already holds such an entry
/// usable: erroring would fail *every* auth command, including the `auth remove`
/// needed to clean it up. `auth status` reports the skipped entries instead, via
/// [`shadowed_deployments`].
pub(crate) fn load_deployments() -> anyhow::Result<Vec<Deployment>> {
    Ok(overlay_config_sources(config_sources()?).0)
}

/// The `config.json` entries ignored for taking a reserved name, so `auth status`
/// can report them rather than let the deployment vanish silently.
fn shadowed_deployments() -> anyhow::Result<Vec<ShadowedDeployment>> {
    Ok(overlay_config_sources(config_sources()?).1)
}

/// Fold `sources` onto the built-in seed in order, returning the merged
/// deployment list and the entries skipped for taking a reserved name. Exactly
/// one entry stays `default` — [`select_deployment`] re-derives the default
/// rather than trusting the flag on every entry.
///
/// Kept free of filesystem access (that is [`config_sources`]) so the overlay and
/// shadowing rules are directly testable.
fn overlay_config_sources(
    sources: Vec<ConfigSource>,
) -> (Vec<Deployment>, Vec<ShadowedDeployment>) {
    let mut merged: Vec<Deployment> = vec![aspect_cloud_deployment()];
    let mut shadowed: Vec<ShadowedDeployment> = Vec::new();
    for source in sources {
        for mut entry in source.entries {
            if !source.user && entry.token_endpoint.is_some() {
                entry.token_endpoint_from_repo = Some(source.path.display().to_string());
            }
            if names_aspect_cloud(&entry.name) {
                if let Some(seed) = merged.iter_mut().find(|d| d.builtin) {
                    merge_into_seed(seed, entry);
                }
                continue;
            }
            if is_reserved_name(&entry.name) {
                tracing::warn!(
                    "ignoring deployment {:?} from {}: the name is reserved for the \
                     built-in Aspect Cloud entry",
                    entry.name,
                    source.path.display()
                );
                // Report once, against the first file declaring it, so the advice
                // names a file that really shadows.
                if !shadowed.iter().any(|s| s.name == entry.name) {
                    shadowed.push(ShadowedDeployment {
                        name: entry.name,
                        path: source.path.display().to_string(),
                        user_config: source.user,
                    });
                }
                continue;
            }
            if let Some(existing) = merged.iter_mut().find(|d| d.name == entry.name) {
                *existing = entry;
            } else {
                merged.push(entry);
            }
        }
    }
    reconcile_seed_default(&mut merged);
    (merged, shadowed)
}

/// Fold a `config.json` entry under Aspect Cloud's own name into the seed.
///
/// An enrichment, not a shadow: Aspect Cloud's endpoints are discovered rather
/// than compiled in, so `configure_default` records them under that name and this
/// puts them back on the entry they belong to.
///
/// The endpoints are taken wholesale whenever the entry advertises any, so a
/// discovery record replaces the seeded set rather than merging into it: an edge
/// the deployment has dropped has to be able to disappear. An entry advertising
/// none leaves the seed's standing, so a hand-written `aspect-cloud` entry that
/// only pins, say, a client cannot blank out Aspect Cloud's hosts.
///
/// The PKCE client and login redirect are
/// taken only from an entry naming Aspect Cloud's own issuer, which is the whole
/// safety argument: each is only ever exercised against the issuer it was
/// discovered from, so one taken from a document on [`DEFAULT_ISSUER`] cannot send
/// a login anywhere new. What that buys is rotation without a CLI release.
///
/// The issuer and `api_url` are never taken, so a hand-edited config can extend
/// Aspect Cloud but cannot redirect its login. Neither are scopes or
/// `authorize_params`: the seed states its own, and widening the adopted set is a
/// separate decision from rotating the client. Nor is a `token_endpoint`: Aspect
/// Cloud's issuer takes a PKCE exchange as-is, and adopting one would let a
/// config entry send its authorization codes and refresh tokens somewhere else.
fn merge_into_seed(seed: &mut Deployment, entry: Deployment) {
    if entry
        .issuer
        .as_deref()
        .is_some_and(|issuer| issuers_match(issuer, DEFAULT_ISSUER))
    {
        if let Some(client_id) = non_empty(entry.client_id) {
            seed.client_id = Some(client_id);
        }
        if let Some(uri) = non_empty(entry.login_redirect_uri) {
            seed.login_redirect_uri = Some(uri);
        }
    }
    // Only what the entry states replaces what the seed states. An entry with no
    // hosts (or no endpoints) is saying nothing about them, and taking that as
    // "Aspect Cloud owns no hosts" would un-own its own cache and BES.
    if !entry.hosts.is_empty() {
        seed.hosts = entry.hosts;
    }
    if !entry.endpoints.is_empty() {
        seed.endpoints = entry.endpoints;
    }
}

/// `value` unless it is empty, so an advertised-but-blank field reads as absent.
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

/// The seed is re-created `default = true` on every load, but a configured
/// deployment marked default must win. So clear the seed's default whenever any
/// configured deployment claims it — leaving the seed as default only when
/// nothing configured does (which is also the "logged out of the default" state).
fn reconcile_seed_default(deployments: &mut [Deployment]) {
    let configured_default = deployments.iter().any(|d| d.default && !d.builtin);
    if configured_default {
        if let Some(seed) = deployments.iter_mut().find(|d| d.builtin) {
            seed.default = false;
        }
    }
}

/// The repo-level `.aspect/config.json`, checked in so a team shares a
/// deployment. It sits under the Aspect project root — the one the process
/// already resolved for axl and config loading — and is absent when the caller
/// is outside a project.
///
/// The `aspect get` credential helper is the one caller with no resolved root to
/// reuse: Bazel spawns it as a bare subprocess and it skips workspace discovery
/// to stay fast. It walks for one itself, which is the same few `stat`s startup
/// would have done.
fn repo_config_path() -> Option<PathBuf> {
    crate::config_json::repo_path()
}

/// Select a deployment by name, or the default when `name` is `None`.
///
/// An explicit name must name a deployment: its own, or — for Aspect Cloud —
/// [`ASPECT_CLOUD_DEPLOYMENT_ALIAS`]. Every path that takes a `--deployment` comes
/// through here, so the alias works for `--remote` and `deployment_endpoints` as
/// well as the `auth` commands.
///
/// With no name, the entry marked `default` wins, falling back to Aspect Cloud —
/// which is therefore the default until `aspect auth use` or `configure --default`
/// moves it. Configuring a deployment never does.
pub(crate) fn select_deployment(
    deployments: &[Deployment],
    name: Option<&str>,
) -> anyhow::Result<Deployment> {
    if let Some(name) = name.filter(|n| !n.is_empty()) {
        return deployments
            .iter()
            .find(|d| names_deployment(d, name))
            .cloned()
            .ok_or_else(|| {
                TaskExit::error(format!(
                    "unknown deployment: {:?}{}\n\nConfigure it with `aspect auth configure <host>`.",
                    name,
                    crate::suggest::did_you_mean(name, deployments.iter().map(|d| d.name.as_str()))
                ))
                .into()
            });
    }
    deployments
        .iter()
        .find(|d| d.default)
        .or_else(|| deployments.iter().find(|d| d.builtin))
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no deployments configured"))
}

/// Selection for the `auth login`/`logout` commands, which target the Aspect
/// *account* by default rather than the default *deployment*: an explicit
/// `name` picks that deployment (erroring if unknown); an empty `name` resolves
/// the built-in Aspect Cloud entry (the seed). The default-deployment concept (set by
/// `auth use`) governs builds (`--remote`), not the Aspect Cloud login — so a
/// bare `auth login` always means Aspect Cloud, never a configured default.
fn select_aspect_cloud_or_deployment(
    deployments: &[Deployment],
    name: Option<&str>,
) -> anyhow::Result<Deployment> {
    match name.filter(|n| !n.is_empty()) {
        Some(_) => select_deployment(deployments, name),
        // A loaded list always contains the seed, so this cannot fall through.
        None => deployments
            .iter()
            .find(|d| d.builtin)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no deployments configured")),
    }
}

/// The configured deployment that owns `host` — an exact or dot-anchored suffix
/// match against any deployment's `hosts`. `None` when no configured deployment
/// claims it. Endpoint auth uses this to attach the token of the deployment
/// serving a given cache/BES endpoint.
fn deployment_for_host<'a>(deployments: &'a [Deployment], host: &str) -> Option<&'a Deployment> {
    // Normalize a trailing dot so an absolute FQDN (`host.example.com.`) still
    // matches its configured host.
    let host = host.trim_end_matches('.').to_lowercase();
    deployments.iter().find(|d| {
        d.hosts.iter().any(|h| {
            let h = h
                .trim()
                .trim_start_matches('.')
                .trim_end_matches('.')
                .to_lowercase();
            !h.is_empty() && (host == h || host.ends_with(&format!(".{h}")))
        })
    })
}

/// The name of the deployment owning `host` — see [`deployment_for_host`].
fn deployment_name_for_host(deployments: &[Deployment], host: &str) -> Option<String> {
    deployment_for_host(deployments, host).map(|d| d.name.clone())
}

/// Resolve the issuer + client_id for a login / api-token / refresh flow against
/// the selected deployment. Errors when the deployment advertised no login config
/// (no issuer/client_id in its discovery document).
fn resolve_auth_env(name: Option<&str>) -> anyhow::Result<AuthEnv> {
    let deployments = load_deployments()?;
    let deployment = select_deployment(&deployments, name)?;
    auth_env_from(&deployment)
}

/// Aspect Cloud's API base, whatever deployment is selected or default.
///
/// The GitHub and GitLab App routes (`/github/token`, `/gitlab/token`,
/// `/status-comments/contribute`, `/status-checks/register`, `/github/budget`) are
/// served only here, so every caller of those must resolve this and pair it with
/// Aspect Cloud's own credential — see [`Auth::aspect_cloud_deployment`].
///
/// Its advertised `api` endpoint when discovery has recorded one, then its
/// `api_url`, then the compiled-in default, so the host can move without a CLI
/// release.
fn resolve_aspect_cloud_api_url() -> anyhow::Result<String> {
    Ok(load_deployments()?
        .iter()
        .find(|d| d.builtin)
        .and_then(deployment_api_base)
        .unwrap_or_else(|| DEFAULT_API_URL.to_string()))
}

/// The API base of the deployment named `name` — its own advertised `api`.
///
/// For a route a deployment serves itself. Errors when it advertises none, which
/// is every deployment but Aspect Cloud today: a caller that reaches here for a
/// deployment without an API is asking for something that does not exist, and
/// silently falling back to Aspect Cloud's would send a deployment-scoped request
/// to the wrong place.
fn resolve_deployment_api_url(name: Option<&str>) -> anyhow::Result<String> {
    let deployments = load_deployments()?;
    let selected = select_deployment(&deployments, name)?;
    deployment_api_base(&selected)
        .ok_or_else(|| anyhow::anyhow!("deployment {:?} advertises no API endpoint", selected.name))
}

/// A deployment's own API base: the `api` endpoint it advertises, else the
/// `api_url` recorded for it. `None` when it has neither, which is every
/// deployment but Aspect Cloud today.
///
/// The two callers differ only in what they do with that `None` — Aspect Cloud
/// falls back to the compiled-in default, a named deployment errors — which is the
/// whole distinction between them.
fn deployment_api_base(deployment: &Deployment) -> Option<String> {
    if !deployment.endpoints.api.is_empty() {
        return Some(format!("https://{}", deployment.endpoints.api));
    }
    deployment.api_url.clone()
}

fn auth_env_from(deployment: &Deployment) -> anyhow::Result<AuthEnv> {
    match (&deployment.issuer, &deployment.client_id) {
        (Some(domain), Some(client_id)) => Ok(AuthEnv {
            domain: domain.trim_end_matches('/').to_string(),
            client_id: client_id.clone(),
            scopes: login_scopes(&deployment.scopes),
            authorize_params: deployment.authorize_params.clone(),
            token_endpoint: vetted_token_endpoint(deployment),
        }),
        _ => Err(anyhow::anyhow!(
            "deployment {:?} advertised no login config, so the CLI cannot log in \
             against it; add its issuer and client_id to ~/.aspect/config.json",
            deployment.name
        )),
    }
}

/// The scopes the login flow requests: whatever the deployment advertised, sent
/// verbatim, else [`DEFAULT_LOGIN_SCOPES`] when it advertised nothing.
///
/// The advertised set is authoritative and nothing is added to it. Topping it up
/// with `offline_access` would break any issuer that rejects that scope rather than
/// ignoring it — Google answers `invalid_scope` — and the deployment, not this
/// client, is what knows its own IdP. A provider whose refresh token is gated on a
/// request parameter rather than a scope advertises that in `authorize_params`.
fn login_scopes(advertised: &[String]) -> Vec<String> {
    if advertised.is_empty() {
        DEFAULT_LOGIN_SCOPES.iter().map(|s| s.to_string()).collect()
    } else {
        advertised.to_vec()
    }
}

/// The client for auth requests. It has no timeout of its own: every request
/// sets the one its caller can afford. That is [`DISCOVERY_TIMEOUT`] for a lookup
/// that has a fallback, [`REFRESH_TIMEOUT`] or [`API_TOKEN_EXCHANGE_TIMEOUT`]
/// inside Bazel's credential helper, and [`CODE_EXCHANGE_TIMEOUT`] for a user
/// waiting on the last step of a login.
///
/// Building a client loads the system's root certificates, which no request
/// timeout covers: about 0.1s on an idle machine, and over a second on a loaded
/// one. So a flow that sends several requests builds one client and sends them
/// all with it, which also lets those to one host share a connection.
///
/// Tests bypass proxies and load no root certificates, which their loopback
/// servers do not need: a proxy set on the host never stands between a test and
/// its server, and the suite's parallel tests, which would each take seconds
/// loading the host's certificates at once, stay inside their deadlines.
fn auth_client() -> reqwest::Client {
    let builder = reqwest::Client::builder();
    let builder = if cfg!(test) {
        builder.no_proxy().tls_built_in_root_certs(false)
    } else {
        builder
    };
    builder.build().unwrap_or_default()
}

/// How long a lookup that has a fallback may take before the CLI gives up and
/// uses what it already has: the discovery fetches, and the organization list.
/// Each has a working fallback, so a slow answer is worth less than a prompt one:
/// without a bound, a black-holed host does not fail fast; it stalls on the OS
/// connect timeout, which is minutes on macOS. A refresh gives discovery at
/// most what its grant leaves spare ([`REFRESH_DEADLINE`]), and less when it
/// does not wait on the answer ([`DiscoveryFor`]). Once the credential
/// remembers what discovery found, a refresh asks discovery only when a grant
/// lands in another tenant or the remembered token endpoint is gone
/// ([`refresh_route`]).
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

/// The most a discovery whose answer the grant does not wait on may take
/// ([`DiscoveryFor::Remembering`]): a stalled one then leaves a tenant switch
/// most of the time the grant leaves spare.
const SPARE_DISCOVERY_TIMEOUT: Duration = test_scaled(Duration::from_secs(1));

/// How long one request of a token refresh (the grant, or a tenant switch) may
/// take. A refresh runs under the credential's renewal lock ([`renew_stored`]),
/// so an unbounded request at a provider that stopped answering would hold
/// every other caller renewing that credential for the OS connect timeout,
/// minutes on macOS.
///
/// A grant is sent only with this much of the renewal's [`REFRESH_DEADLINE`]
/// left ([`time_for_grant`]), and nothing ends it sooner: the issuer may rotate
/// the refresh token as it answers, and a grant given up on after that loses
/// the session.
const REFRESH_TIMEOUT: Duration = test_scaled(Duration::from_secs(4));

/// How long renewing a stored credential may take ([`renew_stored`]), from the
/// moment a caller asks: waiting for the credential's renewal lock, which
/// another caller's refresh may hold, then its own refresh
/// ([`refresh_access_token`]) if it still needs one, from building its client
/// to any tenant restore. A renewal runs in Bazel's credential helper, which
/// Bazel kills after `--credential_helper_timeout`, 10s by default, reporting
/// only that the helper timed out. Within this deadline a stalled provider
/// fails the renewal with its own error instead, for each of the helpers Bazel
/// runs in parallel. Of the 3s it leaves, a write of a refresh token the grant
/// rotated may wait [`STORE_WRITE_GRACE`] for the store's lock, and the rest,
/// at least 2s, covers the helper's start, its config reads before the renewal
/// begins, and that write itself, on a loaded machine.
///
/// Every grant needs [`REFRESH_TIMEOUT`] of it, so what comes before a grant
/// shares the rest, at least [`TIME_BEFORE_GRANT`]: the wait for the lock, the
/// store read, building the client, and discovery or a tenant switch. A slow
/// issuer's discovery may need more than is left, so a credential remembers the
/// token endpoint discovery found, at its login or its first refresh that got a
/// document, and its refreshes send no discovery request until they need its
/// answer ([`CredentialsEntry::issuer_token_endpoint`]).
const REFRESH_DEADLINE: Duration = test_scaled(Duration::from_secs(7));

/// The least of [`REFRESH_DEADLINE`] a grant's [`REFRESH_TIMEOUT`] leaves for
/// what comes before the grant. Building the client alone can take over a
/// second on a loaded machine ([`auth_client`]), and the store's read (a
/// Keychain access on macOS) and the wait for a renewal under way come before
/// it, so a refresh with less would run out of time against a healthy issuer.
const TIME_BEFORE_GRANT: Duration = test_scaled(Duration::from_secs(3));

const _: () = assert!(
    REFRESH_DEADLINE.as_millis() >= REFRESH_TIMEOUT.as_millis() + TIME_BEFORE_GRANT.as_millis(),
    "a refresh grant must leave TIME_BEFORE_GRANT of REFRESH_DEADLINE"
);

/// `production`, the bound a renewal's step has outside tests, or half of it in
/// tests, which keeps every ratio between the bounds while a test against a
/// stalled provider waits out its requests sooner.
const fn test_scaled(production: Duration) -> Duration {
    if cfg!(test) {
        Duration::from_millis(production.as_millis() as u64 / 2)
    } else {
        production
    }
}

/// How long past [`REFRESH_DEADLINE`] a renewal waits for the store's lock to
/// write a refresh token its grant rotated ([`renew_stored`]). The grant has
/// spent the stored one, so a write given up on loses the session, and the
/// store holds every credential in one value, so it cannot be written without
/// the lock either: an unlocked write would put back whatever another writer
/// changed meanwhile. Bazel kills the helper at 10s, with the deadline at 7s
/// and 3s left for its start and its reads; waiting a second more still leaves
/// the write itself time to finish before Bazel's limit, which a killed helper
/// would not. A store lock held that long belongs to a writer that is stuck (a
/// Keychain dialog no one answers) or to a CLI that holds it over a whole
/// refresh, which the grace does not outwait anyway. An organization switch
/// waits as long to store the login it minted ([`select_tenant_filed`]).
const STORE_WRITE_GRACE: Duration = test_scaled(Duration::from_secs(1));

/// How long the API-token exchange may take ([`exchange_api_token`]). CI's API
/// token is exchanged in Bazel's credential helper, so with its client built
/// first the exchange ends inside Bazel's default `--credential_helper_timeout`
/// of 10s, leaving the helper's start and the client's build the rest. It is
/// the helper's only request, with no renewal lock to wait for and no grant to
/// save time for, so it gets longer than a refresh request
/// ([`REFRESH_TIMEOUT`]), for a token proxy in a busy deployment.
const API_TOKEN_EXCHANGE_TIMEOUT: Duration = test_scaled(Duration::from_secs(6));

/// How long the login's code exchange may take ([`exchange_code`]). The user is
/// at the terminal, having just approved the login in the browser, so a slow
/// issuer is worth waiting for longer than a credential helper can; a stalled
/// one ends the login with an error they can retry, rather than a hang. Tests
/// use 1s.
const CODE_EXCHANGE_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(30)
};

/// Path of the discovery document a deployment serves (RFC 9728, OAuth 2.0
/// Protected Resource Metadata). Both the remote-cache and BES edges serve it.
const PROTECTED_RESOURCE_PATH: &str = "/.well-known/oauth-protected-resource";

/// One entry of the discovery document's `aspect_authorization_servers` list —
/// an OAuth issuer bundled with the PKCE `client_id` and `scopes` to use against
/// it. Pairing the client and scopes with each issuer lets a deployment advertise
/// more than one authorization server, which the flat top-level
/// `client_id`/`scopes_supported` cannot express.
#[derive(Debug, Deserialize)]
struct AspectAuthServer {
    #[serde(default)]
    issuer: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    scopes: Vec<String>,
    /// Authorize-request parameters this issuer needs that no scope can express;
    /// see [`Deployment::authorize_params`].
    #[serde(default)]
    authorize_params: BTreeMap<String, String>,
    /// Where to exchange codes and refresh tokens instead of the issuer's own
    /// token endpoint; see [`Deployment::token_endpoint`].
    #[serde(default)]
    token_endpoint: String,
}

/// A usable OAuth config the CLI can log in with: an issuer paired with its PKCE
/// client and scopes. Owned (not borrowed from the [`ProtectedResource`]) so it
/// can cross the discover → prompt → persist boundary, where a deployment that
/// advertises more than one is resolved to the user's choice.
#[derive(Debug, Clone, PartialEq)]
struct AuthServer {
    issuer: String,
    client_id: String,
    scopes: Vec<String>,
    authorize_params: BTreeMap<String, String>,
    token_endpoint: Option<String>,
}

/// Whether two issuers name the same authorization server, tolerant of how a
/// user types the `--issuer` flag: scheme and trailing slash are ignored and the
/// comparison is case-insensitive (`HTTPS://Auth.Dev.Aspect.Build`,
/// `auth.dev.aspect.build`, and `https://auth.dev.aspect.build/` all match).
fn issuers_match(a: &str, b: &str) -> bool {
    fn normalize(s: &str) -> String {
        // Lowercase first so the scheme strip is case-insensitive too.
        let s = s.trim().to_ascii_lowercase();
        s.trim_end_matches('/')
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_string()
    }
    normalize(a) == normalize(b)
}

/// A deployment endpoint's discovery document, served at
/// [`PROTECTED_RESOURCE_PATH`].
///
/// `aspect_authorization_servers` is the current, preferred shape: a list of
/// {issuer, client_id, scopes} — the OAuth config the CLI mints a bearer against
/// (interactive PKCE or API token). The flat top-level `authorization_servers`
/// (issuer URLs) + `client_id` + `scopes_supported` are the legacy shape, used
/// as a fallback by [`ProtectedResource::auth_servers`] when no usable
/// `aspect_authorization_servers` entry is present (older deployments). `scopes`
/// are overridable per deployment for a bring-your-own IdP that doesn't accept
/// the standard OIDC set, and empty falls back to [`DEFAULT_LOGIN_SCOPES`].
///
/// `aspect_endpoints` is the capability → host map the deployment serves (remote
/// cache + BES share one client, so one login covers every host); the CLI records
/// it so `--deployment` can wire each host to the right Bazel flag.
#[derive(Debug, Deserialize)]
struct ProtectedResource {
    #[serde(default)]
    resource: String,
    #[serde(default)]
    aspect_authorization_servers: Vec<AspectAuthServer>,
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    scopes_supported: Vec<String>,
    #[serde(default)]
    aspect_endpoints: Endpoints,
    /// Where this deployment's build results are viewable (`--bes_results_url`).
    /// Top-level rather than an `aspect_endpoints` entry because it is a URL, not
    /// a bare host; omitted by a deployment with no web UI.
    #[serde(default)]
    aspect_bes_results_url: String,
    /// The `redirect_uri` this deployment's CLI login must send the IdP to — the
    /// page that relays the authorization code back to the CLI's loopback
    /// listener. A full URI rather than a host: which path serves the relay is the
    /// deployment's business, not something the CLI should be encoding.
    ///
    /// Empty from a document written before the field existed, which
    /// [`login_redirect_uri`] derives a URI for instead.
    #[serde(default)]
    aspect_login_redirect_uri: String,
    /// What this deployment calls itself (RFC 9728). Used as its name in
    /// `config.json`, `auth status` and `--deployment`, in preference to one
    /// derived from the host — see [`configure_deployment`].
    #[serde(default)]
    resource_name: String,
}

impl ProtectedResource {
    /// The authorization servers the CLI can log in against, in advertised order.
    /// A login target needs both an issuer and a `client_id` (PKCE), so this keeps
    /// only `aspect_authorization_servers` entries carrying both when the document
    /// uses the current shape; if none qualify it falls back to the legacy flat
    /// fields (`authorization_servers` + top-level `client_id`/`scopes_supported`).
    /// Empty when neither shape advertises a usable server, so the caller records
    /// a deployment that can't log in.
    fn auth_servers(&self) -> Vec<AuthServer> {
        let nested: Vec<AuthServer> = self
            .aspect_authorization_servers
            .iter()
            .filter(|s| !s.issuer.is_empty() && !s.client_id.is_empty())
            .map(|s| AuthServer {
                issuer: s.issuer.clone(),
                client_id: s.client_id.clone(),
                scopes: s.scopes.clone(),
                authorize_params: s.authorize_params.clone(),
                token_endpoint: non_empty(Some(s.token_endpoint.clone())),
            })
            .collect();
        if !nested.is_empty() {
            return nested;
        }
        // Both halves are required for PKCE, so the flat shape is filtered on the
        // client too — a document that lists an issuer but no `client_id` (the
        // build-result viewer's) would otherwise yield a server whose empty client
        // reads as "can log in" right up until the authorize call.
        if self.client_id.is_empty() {
            return Vec::new();
        }
        self.authorization_servers
            .iter()
            .filter(|s| !s.is_empty())
            .map(|issuer| AuthServer {
                issuer: issuer.clone(),
                client_id: self.client_id.clone(),
                scopes: self.scopes_supported.clone(),
                // The flat RFC 9728 shape has no slot for these; only the
                // aspect_authorization_servers extension carries them.
                authorize_params: BTreeMap::new(),
                token_endpoint: None,
            })
            .collect()
    }
}

/// The outcome of picking which advertised authorization server to configure,
/// given the `candidates` a deployment advertised and an optional `requested`
/// issuer (`--issuer`). See [`resolve_auth_server`].
enum AuthServerChoice {
    /// No authorization server advertised: record a deployment that can't log in.
    None,
    /// One server resolved — either the sole candidate or the `requested` match.
    Selected(AuthServer),
    /// More than one advertised and no `requested` issuer to disambiguate: the
    /// caller must prompt (interactive) or fail (non-interactive).
    Ambiguous,
    /// A `requested` issuer was given but no candidate matches it.
    NotAdvertised,
}

/// Pick the authorization server to configure from the `candidates` a deployment
/// advertised (in advertised order), honoring an optional `requested` issuer:
///   - `requested` set → the matching candidate ([`issuers_match`], host-tolerant),
///     or [`AuthServerChoice::NotAdvertised`] when none matches — even with a
///     single candidate, so a typo'd `--issuer` is caught rather than ignored.
///   - `requested` unset → the sole candidate, [`AuthServerChoice::None`] when
///     there are none, or [`AuthServerChoice::Ambiguous`] when more than one.
fn resolve_auth_server(candidates: &[AuthServer], requested: Option<&str>) -> AuthServerChoice {
    if let Some(requested) = requested {
        return match candidates
            .iter()
            .find(|c| issuers_match(&c.issuer, requested))
        {
            Some(c) => AuthServerChoice::Selected(c.clone()),
            None => AuthServerChoice::NotAdvertised,
        };
    }
    match candidates {
        [] => AuthServerChoice::None,
        [only] => AuthServerChoice::Selected(only.clone()),
        _ => AuthServerChoice::Ambiguous,
    }
}

/// The Starlark-facing view of an advertised [`AuthServer`], for the `configure`
/// task's issuer prompt.
fn auth_server_info(server: AuthServer) -> AuthServerInfo {
    AuthServerInfo {
        issuer: server.issuer,
        client_id: server.client_id,
        scopes: server.scopes,
    }
}

/// The result of probing a host for its protected-resource metadata, so
/// `configure` can tell the two user-facing failure modes apart:
///   - `Reachable` — a parsed discovery doc; [`configure_refusal`] decides
///     whether its endpoints make a deployment.
///   - `Unreachable` — a transport error (DNS/connect/TLS/timeout); the host may
///     well be a real deployment we just can't reach right now.
///   - `NotADeployment` — reached the host, but it answered non-2xx or with a
///     document that does not parse.
enum Discovery {
    Reachable(Box<ProtectedResource>),
    Unreachable(String),
    NotADeployment,
}

/// Probe `host` for its protected-resource metadata. The discovery path stays an
/// implementation detail — the `Unreachable` reason is a plain transport message,
/// not the well-known URL.
async fn probe_protected_resource(host: &str) -> Discovery {
    let url = format!(
        "https://{}{}",
        host.trim_end_matches('/'),
        PROTECTED_RESOURCE_PATH
    );
    let resp = match auth_client()
        .get(&url)
        .timeout(DISCOVERY_TIMEOUT)
        .send()
        .await
    {
        Ok(resp) => resp,
        // A transport-level failure (DNS, connect, TLS, timeout): can't tell
        // whether it's a deployment, so report unreachable with a terse reason.
        Err(e) => return Discovery::Unreachable(transport_error_reason(&e)),
    };
    if !resp.status().is_success() {
        return Discovery::NotADeployment;
    }
    match resp.json::<ProtectedResource>().await {
        Ok(info) => Discovery::Reachable(Box::new(info)),
        Err(_) => Discovery::NotADeployment,
    }
}

/// A short human-readable reason for a reqwest transport error, without the
/// well-known URL (an implementation detail).
fn transport_error_reason(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "connection timed out".to_string()
    } else if e.is_connect() {
        "could not connect".to_string()
    } else {
        // DNS failures and other transport errors land here.
        "network error".to_string()
    }
}

/// Derive a deployment name from an endpoint host: drop the leading service label
/// (the per-endpoint prefix like `remote`/`bes`), then drop a trailing
/// [`ASPECT_DOMAIN_SUFFIX`] if present. Everything else is kept verbatim.
///
///   `bes.gcp.awd-gha-test-dev.aspect.build` → `gcp.awd-gha-test-dev`
///   `remote.foo.bar.com`                   → `foo.bar.com`
///   `remote.aspect.build`                  → `aspect.build`
///
/// Only Aspect's own domain is stripped, because only there does the remainder
/// name the deployment; a self-hosted host keeps its full domain, which reads
/// unambiguously and can never collide with [`RESERVED_NAMES`]
/// (`remote.aspect.foo.com` → `aspect.foo.com`, not Aspect Cloud's `aspect`).
///
/// An Aspect Cloud host still can collide — `remote.aspect.aspect.build` →
/// `aspect` — so this does not itself guarantee a usable name;
/// [`upsert_deployment`] rejects a reserved one.
///
/// An IP literal or single-label host has no service label to drop and is used
/// verbatim.
fn deployment_name_from_host(host: &str) -> String {
    let host = host.trim_matches('.');
    if host.parse::<std::net::IpAddr>().is_ok() {
        return host.to_string();
    }
    let Some((_service, rest)) = host.split_once('.') else {
        return host.to_string();
    };
    let name = match rest.strip_suffix(ASPECT_DOMAIN_SUFFIX) {
        // Under Aspect's domain: whatever precedes the suffix names the deployment.
        Some(name) if !name.is_empty() => name,
        // Not Aspect's domain, or the endpoint sits directly under it
        // (`remote.aspect.build`) — keep the remainder whole.
        _ => rest,
    };
    name.trim_matches('.').to_string()
}

/// The name to record a discovered deployment under, and whether that name claims
/// Aspect Cloud.
///
/// In precedence: the name the user typed, then Aspect Cloud when the host is one
/// Aspect Cloud serves, then the name the deployment advertises
/// ([`advertised_name`]), then one derived from the host.
///
/// Aspect Cloud is claimed only by naming it or by configuring one of its hosts. A
/// name that merely *derives* to it (`remote.aspect-cloud.aspect.build` →
/// `aspect-cloud`) is refused by [`upsert_deployment`], so nobody extends Aspect
/// Cloud by accident.
fn resolve_deployment_name(
    explicit: Option<String>,
    host: &str,
    info: &ProtectedResource,
) -> (String, bool) {
    let explicit = explicit.filter(|name| !name.is_empty());
    let account = match explicit.as_deref() {
        Some(name) => names_aspect_cloud(name),
        None => is_aspect_cloud_host(host),
    };
    let name = explicit
        .filter(|name| !names_aspect_cloud(name))
        .or_else(|| account.then(|| ASPECT_CLOUD_DEPLOYMENT_NAME.to_string()))
        .or_else(|| advertised_name(info))
        .unwrap_or_else(|| deployment_name_from_host(host));
    (name, account)
}

/// The name a deployment gives itself, when it gives one the CLI can use.
///
/// A deployment naming itself beats a name derived from DNS, which is why
/// `resource_name` is read at all: `app.aws.awd-cci-test-dev.aspect.build` derives
/// the unlovely `aws.awd-cci-test-dev`, and only the deployment knows better.
///
/// Refused when it is not `^[a-z][a-z0-9-]*$`, or would take a [`RESERVED_NAMES`]
/// name. The charset is what a deployment is allowed to advertise — RFC 9728 calls
/// this a display name, but it is used here as an identifier, so it has to survive
/// being retyped after `--deployment`. The reserved names are the CLI's own: the
/// account, and the credential slot every deployment files under.
///
/// Either way the derived name is used rather than failing the command, since the
/// user did not ask for this name and cannot correct it. `--name` is the override.
fn advertised_name(info: &ProtectedResource) -> Option<String> {
    let name = info.resource_name.trim();
    if name.is_empty() {
        return None;
    }
    let refusal = if !is_advertisable_name(name) {
        "not lowercase letters, digits and hyphens starting with a letter"
    } else if is_reserved_name(name) {
        "reserved by the CLI"
    } else {
        return Some(name.to_string());
    };
    tracing::warn!("ignoring the name this deployment advertises, {name:?}: {refusal}");
    None
}

/// Whether `name` is one a deployment may advertise: `^[a-z][a-z0-9-]*$`.
///
/// Narrow on purpose, and matched by the charts and Terraform modules that set it,
/// so a bad name fails at render rather than at login. A name derived from a host
/// is not held to this — it is dotted by construction, and nobody chose it.
fn is_advertisable_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Build a [`Deployment`] record from a discovered [`ProtectedResource`] and the
/// `selected` authorization server the deployment logs in against (chosen by the
/// caller from [`ProtectedResource::auth_servers`]; `None` when the endpoint
/// advertises no issuer, recording a deployment that can't log in).
///
/// `issuer` + `client_id` + `scopes` come from `selected`. `hosts` are the
/// endpoints this deployment's token covers: the configured host, the advertised
/// `resource` host, and every `aspect_endpoints` host, deduped. The typed
/// `endpoints` map is recorded (hosts normalized) so `--deployment` can wire each
/// to its Bazel flag. `configured_host` is the host the user ran `configure`
/// against (the `resource` may be a canonical alias).
///
/// `results_url` is the top-level `aspect_bes_results_url`. A web-UI-only
/// document names its origin in `aspect_endpoints.results_url` instead, which is
/// recorded in its place when there is no BES: that origin is not a viewer
/// prefix, so it is not paired with an advertised BES as `--bes_results_url`.
///
/// The origin is a last resort. A silo web UI advertises its `/i/` viewer as
/// `aspect_bes_results_url` too, and omits it only without public DNS or on a
/// release that predates the field. Only then can [`keep_build_endpoints`] pair
/// the bare origin with a BES recorded earlier without a viewer, and the result
/// links it yields (`--bes_results_url`, the rc sections, the CLI's own links)
/// point at the origin rather than a viewer. Accepted rather than guarded, as
/// that case barely occurs; a user's own `--bes_results_url` still wins.
fn deployment_from_discovery(
    name: String,
    configured_host: &str,
    info: &ProtectedResource,
    selected: Option<&AuthServer>,
) -> Deployment {
    let mut hosts: Vec<String> = Vec::new();
    push_host(&mut hosts, configured_host);
    push_host(&mut hosts, &info.resource);
    let endpoints = Endpoints {
        cache: endpoint_host_str(&info.aspect_endpoints.cache),
        bes: endpoint_host_str(&info.aspect_endpoints.bes),
        exec: endpoint_host_str(&info.aspect_endpoints.exec),
        api: endpoint_host_str(&info.aspect_endpoints.api),
        // Kept verbatim: a URL, not a gRPC endpoint, so neither host-normalized
        // nor part of the auth gate.
        results_url: if info.aspect_bes_results_url.is_empty()
            && info.aspect_endpoints.bes.is_empty()
        {
            info.aspect_endpoints.results_url.clone()
        } else {
            info.aspect_bes_results_url.clone()
        },
    };
    for host in endpoint_hosts(&endpoints) {
        push_host(&mut hosts, &host);
    }
    Deployment {
        name,
        default: false,
        builtin: false,
        issuer: selected.map(|s| s.issuer.clone()),
        client_id: selected.map(|s| s.client_id.clone()),
        api_url: None,
        hosts,
        login_redirect_uri: non_empty(Some(info.aspect_login_redirect_uri.clone())),
        scopes: selected.map(|s| s.scopes.clone()).unwrap_or_default(),
        authorize_params: selected
            .map(|s| s.authorize_params.clone())
            .unwrap_or_default(),
        endpoints,
        token_endpoint: selected.and_then(|s| s.token_endpoint.clone()),
        token_endpoint_from_repo: None,
    }
}

/// Insert or replace `deployment` in `existing` (by name), keeping at most one
/// entry marked `default`. Returns whether the written record is the effective
/// default.
///
/// Configuring a deployment never moves the default. Aspect Cloud serves a cache
/// and a BES of its own, so it is a working default from the first login, and a
/// newly configured deployment silently taking over would change what every
/// `--remote` build talks to. `--default` here and `aspect auth use` are the ways
/// to move it, and both are the user saying so.
///
/// The one exception is re-configuring the deployment that already holds it, which
/// keeps it rather than demoting it as a side effect of a refresh.
///
/// An entry naming Aspect Cloud neither holds the default nor withholds it: it is
/// folded into the built-in seed on load, so its `default` flag is never read, and
/// Aspect Cloud is what `--remote` targets whenever no configured deployment
/// claims it. `--default` on such an entry therefore takes the default by clearing
/// whichever deployment holds it, rather than by setting a flag.
///
/// Replacing an entry keeps its build endpoints when the new record has none
/// ([`keep_build_endpoints`]).
///
/// Errors on a [`RESERVED_NAMES`] name. Every `configure` path funnels through
/// here — derived names and an explicit `--deployment` alike — so this is the one
/// place the check has to live.
fn upsert_deployment(
    existing: &mut Vec<Deployment>,
    mut deployment: Deployment,
    explicit_aspect_cloud: bool,
) -> anyhow::Result<bool> {
    // `default` is a credential-store key, never a deployment name: an entry under
    // it would share Aspect Cloud's credential slot, so it is refused outright.
    //
    // The account's own name is writable, but only when the caller asked for it by
    // name: such an entry enriches the seed (see `overlay_config_sources`), which
    // is what `configure --name aspect-cloud` is for. A name that merely *derives*
    // to it — `remote.aspect-cloud.aspect.build` — is an accident, and is still
    // refused so the user picks a real one rather than silently extending their
    // account.
    let permitted = explicit_aspect_cloud && deployment.name == ASPECT_CLOUD_DEPLOYMENT_NAME;
    if !permitted && is_reserved_name(&deployment.name) {
        return Err(reserved_name_error(&deployment.name));
    }
    // Such an entry folds into the seed on load under either of its names, so keep
    // one. Aspect Cloud takes the default by *nothing else* holding it, so
    // `--default` here means clearing whoever does — its own flag is never read.
    if names_aspect_cloud(&deployment.name) {
        let take_default = deployment.default;
        existing.retain(|d| !names_aspect_cloud(&d.name));
        if take_default {
            for d in existing.iter_mut() {
                d.default = false;
            }
        }
        deployment.default = false;
        let claimed = existing.iter().any(|d| d.default);
        existing.push(deployment);
        return Ok(!claimed);
    }

    // Re-configuring the current default keeps it: losing it to a refresh would be
    // a side effect nobody asked for.
    if existing
        .iter()
        .any(|d| d.name == deployment.name && d.default)
    {
        deployment.default = true;
    }
    if deployment.default {
        for d in existing.iter_mut() {
            d.default = false;
        }
    }
    let is_default = deployment.default;
    if let Some(slot) = existing.iter_mut().find(|d| d.name == deployment.name) {
        keep_build_endpoints(&mut deployment, slot);
        *slot = deployment;
    } else {
        existing.push(deployment);
    }
    Ok(is_default)
}

/// Carry `recorded`'s cache, BES and executor onto `refreshed` when `refreshed`
/// advertises none of them, with every host `recorded`'s credential covered.
///
/// A web UI whose cache and BES are private advertises neither, so a re-configure
/// through it says nothing about them. Dropping them would break
/// `--remote --deployment` and the credential helper for a deployment
/// configured earlier through its remote-cache host.
///
/// Only for the same deployment, which is the same login (issuer and
/// `client_id`, both present): a name reused for another deployment must not
/// inherit its endpoints, or the auth gate would hand the new login's token to
/// the old one's cache.
///
/// Matched by name alone. A web UI advertising a `resource_name` the entry was
/// not recorded under (one recorded before the deployment advertised it, or
/// under `--name`) is recorded as a second deployment; `configure --name
/// <recorded name>` refreshes the recorded one instead. A cross-name match (the
/// same login, plus a recorded viewer URL or host on the web UI's host) is not
/// attempted: a login alone can be shared across deployments.
///
/// A kept BES keeps the `results_url` recorded with it, since the refreshed one
/// may be a bare web UI origin that is no viewer prefix for that BES. When none
/// was recorded the refreshed one stays: it is the only web UI `aspect mcp` can
/// reach, though Bazel is then handed that origin as `--bes_results_url`.
fn keep_build_endpoints(refreshed: &mut Deployment, recorded: &Deployment) {
    if refreshed.endpoints.serves_build_endpoints()
        || !recorded.endpoints.serves_build_endpoints()
        || refreshed.issuer.is_none()
        || refreshed.client_id.is_none()
        || (&refreshed.issuer, &refreshed.client_id) != (&recorded.issuer, &recorded.client_id)
    {
        return;
    }
    refreshed.endpoints.cache = recorded.endpoints.cache.clone();
    refreshed.endpoints.bes = recorded.endpoints.bes.clone();
    refreshed.endpoints.exec = recorded.endpoints.exec.clone();
    if !recorded.endpoints.bes.is_empty() && !recorded.endpoints.results_url.is_empty() {
        refreshed.endpoints.results_url = recorded.endpoints.results_url.clone();
    }
    for host in &recorded.hosts {
        push_host(&mut refreshed.hosts, host);
    }
}

/// Change the `deployments` of the user's `~/.aspect/config.json` with
/// `change`, through [`modify_deployments`]. The built-in seed is not
/// persisted - only user-configured deployments live in the file (the seed is
/// re-added by [`load_deployments`] on read).
fn modify_user_deployments<T>(
    change: impl FnOnce(&mut Vec<Deployment>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    modify_deployments(&config_path()?, change)
}

/// Read, `change` and write back the `deployments` of the `config.json` at
/// `path`, all inside one [`crate::user_config::update`] (locked, atomic, the
/// directory created), so two writers cannot lose each other's deployment;
/// its other top-level keys are kept. Fails, writing nothing, when the file
/// is not a JSON object, its `deployments` do not parse, or `change` fails.
fn modify_deployments<T>(
    path: &std::path::Path,
    change: impl FnOnce(&mut Vec<Deployment>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut out = None;
    crate::user_config::update(path, |object| {
        let mut deployments: Vec<Deployment> = match object.get("deployments") {
            None => Vec::new(),
            Some(value) => serde_json::from_value(value.clone()).map_err(|e| {
                anyhow::anyhow!("failed to parse {} \"deployments\": {e}", path.display())
            })?,
        };
        out = Some(change(&mut deployments)?);
        let deployments = serde_json::to_value(&deployments)
            .map_err(|e| anyhow::anyhow!("failed to serialize deployments: {}", e))?;
        object.insert("deployments".into(), deployments);
        Ok(true)
    })?;
    out.ok_or_else(|| anyhow::anyhow!("{} was not changed", path.display()))
}

/// Write (or replace by name) a deployment in the user's `~/.aspect/config.json`
/// via [`upsert_deployment`]. Returns whether the written record is the default.
fn save_user_deployment(
    deployment: Deployment,
    explicit_aspect_cloud: bool,
) -> anyhow::Result<bool> {
    modify_user_deployments(|existing| {
        upsert_deployment(existing, deployment, explicit_aspect_cloud)
    })
}

/// Discover `host`'s deployment and record it in the user's `config.json`,
/// returning the [`DeploymentInfo`] the `configure` task renders. Shared by
/// [`Auth::configure`] (a host the user typed) and [`Auth::configure_default`]
/// (the compiled-in Aspect Cloud endpoint).
///
/// The returned `status` distinguishes every outcome the caller reports:
/// `"unreachable"` (transport failure, `reason` carries a terse cause),
/// `"not_a_deployment"` (reached, but answered non-2xx, with no parseable
/// document, or with an empty `aspect_endpoints`),
/// `"no_build_endpoints"` (claims Aspect Cloud without a cache, BES or executor;
/// see [`configure_refusal`]),
/// `"needs_issuer"` / `"issuer_not_advertised"` (the advertised servers come back
/// in `auth_servers` so the caller can prompt from — or list — them), or `"ok"`.
/// Only `"ok"` writes anything.
///
/// `name` overrides the host-derived deployment name, `issuer` selects among
/// advertised authorization servers, and `make_default` forces the default crown;
/// see [`Auth::configure`] for what each means to a user.
fn configure_deployment(
    host: &str,
    name: Option<String>,
    make_default: bool,
    issuer: Option<String>,
) -> anyhow::Result<DeploymentInfo> {
    let host = endpoint_host_str(host);
    // Each failure mode is a status, so the task prints the right guidance
    // rather than a Starlark traceback.
    let mk = |status: &str, reason: String| DeploymentInfo {
        status: status.to_string(),
        reason,
        name: String::new(),
        can_login: false,
        is_default: false,
        hosts: Vec::new(),
        auth_servers: Vec::new(),
    };
    let info = match block_on(probe_protected_resource(&host)) {
        Discovery::Reachable(info) => info,
        Discovery::Unreachable(reason) => return Ok(mk("unreachable", reason)),
        Discovery::NotADeployment => return Ok(mk("not_a_deployment", String::new())),
    };
    let (name, explicit_aspect_cloud) = resolve_deployment_name(name, &host, &info);
    if let Some(status) = configure_refusal(&info.aspect_endpoints, explicit_aspect_cloud) {
        return Ok(mk(status, String::new()));
    }
    // Endpoints recorded under Aspect Cloud's own name are folded into the seed and
    // reached with Aspect Cloud's own credential, so only a deployment on the
    // account's issuer may claim them: `hosts` is the auth gate, and a host on some
    // other issuer would be handed Aspect Cloud's bearer. Pinning here — rather than
    // refusing the name outright — is what lets `configure --name aspect` do
    // exactly what a bare login's discovery does. A host that does not advertise
    // this issuer comes back `issuer_not_advertised` and records nothing.
    let requested = if explicit_aspect_cloud {
        Some(DEFAULT_ISSUER.to_string())
    } else {
        issuer.filter(|s| !s.is_empty())
    };
    let candidates = info.auth_servers();
    // Hand the advertised choices back so the task can prompt from them or list
    // the valid values when `--issuer` names one that isn't advertised.
    // `reason` carries the issuer actually looked for, which is not always the one
    // the user typed: Aspect Cloud's is pinned (above), so an empty `--issuer` would
    // otherwise be reported back as `''`.
    let with_candidates = |status: &str| DeploymentInfo {
        status: status.to_string(),
        reason: requested.clone().unwrap_or_default(),
        name: name.clone(),
        can_login: false,
        is_default: false,
        hosts: Vec::new(),
        auth_servers: candidates.iter().cloned().map(auth_server_info).collect(),
    };
    let selected = match resolve_auth_server(&candidates, requested.as_deref()) {
        AuthServerChoice::Ambiguous => return Ok(with_candidates("needs_issuer")),
        AuthServerChoice::NotAdvertised => return Ok(with_candidates("issuer_not_advertised")),
        AuthServerChoice::Selected(s) => Some(s),
        AuthServerChoice::None => None,
    };
    let mut deployment = deployment_from_discovery(name.clone(), &host, &info, selected.as_ref());
    // `--default` takes the default; without it, upsert keeps whichever
    // deployment holds it.
    deployment.default = make_default;
    let can_login = deployment.issuer.is_some() && deployment.client_id.is_some();
    let hosts = deployment.hosts.clone();
    let is_default = save_user_deployment(deployment, explicit_aspect_cloud)?;
    Ok(DeploymentInfo {
        status: "ok".to_string(),
        reason: String::new(),
        name,
        can_login,
        is_default,
        hosts,
        auth_servers: Vec::new(),
    })
}

/// Drop the entry named `name` from a configured-deployment list (the file's
/// contents, which never include the seed).
///
/// A [`RESERVED_NAMES`] name means the built-in Aspect Cloud entry — and is refused — *unless*
/// the file really holds an entry under it, which is how a shadowed `config.json`
/// is cleaned up.
fn apply_remove(deployments: &mut Vec<Deployment>, name: &str) -> anyhow::Result<()> {
    if is_reserved_name(name) && !deployments.iter().any(|d| d.name == name) {
        return Err(
            TaskExit::error(format!("the built-in {name:?} account cannot be removed")).into(),
        );
    }
    let before = deployments.len();
    deployments.retain(|d| d.name != name);
    if deployments.len() == before {
        return Err(TaskExit::error(format!(
            "unknown deployment: {name:?}{}\n\nRun `aspect auth status` to see configured deployments.",
            crate::suggest::did_you_mean(name, deployments.iter().map(|d| d.name.as_str()))
        ))
        .into());
    }
    Ok(())
}

/// Make the deployment named `name` the sole default (clearing the flag on all
/// others), or — when `name` is `None` — clear the default entirely (leaving no
/// configured deployment default; selection with no explicit name then falls
/// back to the built-in Aspect seed). Errors if `name` is given but matches no
/// configured deployment. The built-in seed is not written to the file, so
/// setting it default is expressed as "no configured default".
fn set_default_deployment(name: Option<&str>) -> anyhow::Result<()> {
    modify_user_deployments(|existing| apply_set_default(existing, name))
}

/// Mutate a configured-deployment list (the file's contents, excluding the seed)
/// so `name` is the sole default, or — for `None` or [`ASPECT_CLOUD_DEPLOYMENT_NAME`] —
/// so no configured deployment is default. Errors if `name` is any other name
/// absent from the list. See [`set_default_deployment`].
///
/// This operates on the file, which never contains the seed, so it matches by name
/// rather than the `builtin` flag: [`ASPECT_CLOUD_DEPLOYMENT_NAME`] here means "the
/// account", expressed as the absence of a configured default.
///
/// That one name is the sentinel, *not* all of [`RESERVED_NAMES`]. `default` is
/// reserved from being configured but is not Aspect Cloud, so `auth use default`
/// must fail the unknown-deployment check rather than clear every default and
/// quietly send `--remote` back to Aspect Cloud.
fn apply_set_default(deployments: &mut [Deployment], name: Option<&str>) -> anyhow::Result<()> {
    // Selecting the built-in Aspect Cloud entry (or None) means "no configured default".
    let target = name.filter(|n| !names_aspect_cloud(n));
    if let Some(target) = target {
        if !deployments.iter().any(|d| d.name == target) {
            return Err(TaskExit::error(format!(
                "unknown deployment: {:?}{}\n\nConfigure it with `aspect auth configure <host>`.",
                target,
                crate::suggest::did_you_mean(target, deployments.iter().map(|d| d.name.as_str()))
            ))
            .into());
        }
    }
    for d in deployments.iter_mut() {
        d.default = Some(d.name.as_str()) == target;
    }
    Ok(())
}

/// Forget a configured deployment: drop its `~/.aspect/config.json` entry and its
/// stored credential. Errors on an unknown name. The built-in Aspect Cloud entry isn't in the
/// file, so it can't be removed — but a *file entry* under a reserved name can be,
/// which is the only way to clear one (the loader skips such entries). An entry
/// under Aspect Cloud's name or alias goes alone: the credential filed under
/// Aspect Cloud's name is the built-in account's login, which outlives the entry
/// (`aspect auth logout` clears it), and the alias never has a credential of
/// its own, since a login or logout under it files under that name. When the
/// removed deployment was the default, the file simply has no default afterward
/// (selection falls back to Aspect Cloud).
fn remove_deployment(name: &str) -> anyhow::Result<()> {
    remove_deployment_at(&config_path()?, name, forget_deployment_credentials)
}

/// [`remove_deployment`] against the `config.json` at `path`, with `forget`
/// clearing the credentials.
///
/// The name is checked against an unlocked read of the file, so an unknown one
/// forgets nothing; then the credentials go, and only then the entry, under the
/// file's lock. A store this run cannot open (a macOS Keychain that needs a
/// dialog, [`KeychainNeedsDialog`]) so fails the removal with nothing changed,
/// rather than leaving a credential behind for a deployment no longer
/// configured, and a Keychain dialog never holds the lock that every other
/// `auth` write waits on.
///
/// Under the lock the entry must still be the one first read. One another
/// `auth configure` rewrote in between, whose login may have been filed since
/// the credentials went, is kept, and the removal fails asking to be run
/// again; one another `auth remove` dropped in between fails it as an unknown
/// deployment, both credentials and entry being gone.
fn remove_deployment_at(
    path: &std::path::Path,
    name: &str,
    forget: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let read = load_config_file(&path.to_path_buf())?;
    apply_remove(&mut read.clone(), name)?;
    let entry = read.into_iter().find(|d| d.name == name);
    if !names_aspect_cloud(name) {
        forget(name)?;
    }
    modify_deployments(path, |existing| {
        let now = existing.iter().find(|d| d.name == name);
        if now.is_some() && now != entry.as_ref() {
            return Err(TaskExit::error(format!(
                "deployment {name:?} changed while it was being removed; run `aspect auth \
                 remove {name}` again"
            ))
            .into());
        }
        apply_remove(existing, name)
    })
}

/// Clear `deployment`'s stored credential in every profile: once it is no
/// longer configured, no identity has anything left to say to it.
fn forget_deployment_credentials(deployment: &str) -> anyhow::Result<()> {
    let store = CredentialStore::resolve()?;
    let _lock = lock_store(&store);
    let mut all: AllCredentials = store.load_all()?;
    let mut changed = false;
    for entries in all.values_mut() {
        changed |= entries.remove(deployment).is_some();
    }
    if changed {
        all.retain(|_, entries| !entries.is_empty());
        store.save_all(&all)?;
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct CredentialsEntry {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    email: String,
    name: String,
    tenant_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_client_id: Option<String>,
    // True when this session's bearer is the OIDC id_token (the self-hosted
    // endpoint flow), so a subsequent refresh keeps minting an id_token rather
    // than downgrading to the access_token. Absent/false for the Aspect Cloud
    // flow (access_token bearer). Defaulted so entries written before this field
    // existed load as cloud sessions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    prefer_id_token: bool,
    /// What kind of issuer minted this credential, read off the discovery
    /// response at login and again on each refresh that runs discovery
    /// ([`refresh_route`]); [`IssuerKind::or`] keeps a detection once made. An
    /// issuer with the tenant API can list the user's organizations and switch
    /// between them at login. Defaulted so entries written before this field
    /// existed load as plain OIDC sessions.
    #[serde(default, skip_serializing_if = "IssuerKind::is_oidc")]
    issuer_kind: IssuerKind,
    /// The token endpoint the login exchanged its code at when the deployment
    /// advertised one ([`Deployment::token_endpoint`]), so every refresh goes
    /// there too rather than to the issuer's discovered endpoint. Recorded here,
    /// beside the issuer and client it pairs with, so the refresh token goes back
    /// to the endpoint that minted it; a refresh also requires it to be the one
    /// the deployment the credential is filed under advertises now
    /// ([`CredentialsEntry::recorded_token_endpoint`]). Absent for every other
    /// credential, including those written before this field existed, which
    /// refresh at the issuer's own endpoint, remembered
    /// ([`CredentialsEntry::issuer_token_endpoint`]) or discovered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_token_endpoint: Option<String>,
    /// The token endpoint the issuer's OIDC discovery document (at
    /// `auth_domain`) named when the login, or a later refresh, read it
    /// ([`resolve_oidc_endpoints`]), so a refresh posts its grant there without
    /// asking again. A refresh runs in Bazel's credential helper and gives
    /// discovery only what its grant leaves spare ([`REFRESH_DEADLINE`]), too
    /// little for a slow issuer, whose conventional fallback endpoint may not
    /// exist. Recorded only from a document the issuer served, never from that
    /// fallback, so it also says `issuer_kind` was read off a discovery response,
    /// and a refresh of a credential that records it sends no discovery request
    /// ([`refresh_route`]) unless the endpoint turns out gone, or a grant lands
    /// in another tenant at an issuer not yet known to have the tenant API
    /// ([`refresh_access_token`]).
    ///
    /// Kept apart from [`CredentialsEntry::auth_token_endpoint`]: that one names
    /// a deployment's own endpoint in front of the issuer, is checked against the
    /// deployment on every refresh, and takes precedence over this one. This one
    /// is the issuer's own, trusted as far as `auth_domain` is, since it is what
    /// discovery there answered; a login records it afresh with the rest of the
    /// entry. Absent for a credential whose discovery got no document, which
    /// discovers on each refresh and records the endpoint once one answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issuer_token_endpoint: Option<String>,
}

/// What an issuer offers beyond OAuth, as far as the CLI can tell.
///
/// Aspect Cloud's identity provider mints tenant-bound user tokens (the
/// `tenantId` claim), and a user who belongs to several tenants has one *default*
/// tenant kept server-side: the one a login or a refresh grant mints for, on
/// whichever client mints next, and one any client can change. Sessions already
/// holding a token keep it until they refresh. The provider also serves a tenant
/// API under the issuer: the user's tenants, and a way to set that default. The
/// login task uses both to offer and apply an organization choice.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Allocative)]
pub(crate) enum IssuerKind {
    #[default]
    #[serde(rename = "oidc")]
    Oidc,
    #[serde(rename = "tenant-api")]
    TenantApi,
}

impl IssuerKind {
    fn is_oidc(&self) -> bool {
        *self == IssuerKind::Oidc
    }

    /// The kind after another look at the issuer: the tenant API once seen is
    /// kept. Detection rides on a discovery request that can time out or be
    /// refused for a moment, and a miss must not demote a credential to plain
    /// OIDC, which would drop its organization list.
    fn or(self, other: IssuerKind) -> IssuerKind {
        if self == IssuerKind::TenantApi || other == IssuerKind::TenantApi {
            IssuerKind::TenantApi
        } else {
            IssuerKind::Oidc
        }
    }

    /// The provider stamps every response, the discovery document included, with
    /// its trace header. That is true of custom domains too (Aspect Cloud's
    /// issuer is one), so the header is what identifies the tenant API rather
    /// than any URL shape.
    fn from_response_headers(headers: &reqwest::header::HeaderMap) -> Self {
        if headers.contains_key(TENANT_API_TRACE_HEADER) {
            IssuerKind::TenantApi
        } else {
            IssuerKind::Oidc
        }
    }
}

/// The header the tenant API's provider stamps on every response; see
/// [`IssuerKind::from_response_headers`].
const TENANT_API_TRACE_HEADER: &str = "frontegg-trace-id";

/// The tenant API paths the CLI calls, all served under the issuer.
///
/// Two exchange paths: v1 accepts tenant API tokens only, v2 accepts those and
/// the personal tokens the Aspect Web UI issues. Bare pairs stay on v1 so
/// existing tokens behave as they always have; v2 takes over for every shape
/// once the migration window for bare pairs closes.
const TENANT_API_TOKEN_EXCHANGE_PATH: &str = "/identity/resources/auth/v1/api-token";
const PERSONAL_API_TOKEN_EXCHANGE_PATH: &str = "/identity/resources/auth/v2/api-token";
const TENANT_API_SWITCH_PATH: &str = "/identity/resources/users/v1/tenant";
const TENANT_API_TENANTS_PATH: &str = "/identity/resources/users/v3/me/tenants";

/// `path` on the tenant API behind `auth_domain`.
fn tenant_api_url(auth_domain: &str, path: &str) -> String {
    format!("{}{path}", auth_domain.trim_end_matches('/'))
}

impl CredentialsEntry {
    /// Build an entry for `bearer` (the JWT sent to endpoints), decoding its
    /// email/name/tenant claims for display and recording the issuer + client_id
    /// so the credential can be refreshed. `refresh_token` may be empty (api-token
    /// and raw-token logins are not refreshable). `prefer_id_token` records that the
    /// bearer is an id_token (the self-hosted endpoint flow) so refresh preserves
    /// that kind. `issuer_kind` records what the issuer offers beyond OAuth
    /// ([`IssuerKind`]).
    fn from_bearer(
        bearer: String,
        refresh_token: String,
        auth_domain: Option<String>,
        auth_client_id: Option<String>,
        prefer_id_token: bool,
        issuer_kind: IssuerKind,
    ) -> anyhow::Result<Self> {
        let claims = decode_jwt_claims(&bearer)?;
        Ok(CredentialsEntry {
            access_token: bearer,
            refresh_token,
            email: claims.email.unwrap_or_default(),
            name: claims.name.unwrap_or_else(|| "Unknown".to_string()),
            tenant_id: claims.tenant_id,
            auth_domain,
            auth_client_id,
            prefer_id_token,
            issuer_kind,
            auth_token_endpoint: None,
            issuer_token_endpoint: None,
        })
    }

    /// This credential re-minted from `token_resp`: the same issuer, client,
    /// bearer kind, provider and token endpoints, with the rotated refresh token
    /// when one came back ([`merged_refresh_token`]).
    fn renewed(&self, token_resp: TokenResponse) -> anyhow::Result<CredentialsEntry> {
        let refresh_token = merged_refresh_token(&self.refresh_token, &token_resp.refresh_token);
        let mut renewed = CredentialsEntry::from_bearer(
            token_resp.bearer(self.prefer_id_token)?,
            refresh_token,
            self.auth_domain.clone(),
            self.auth_client_id.clone(),
            self.prefer_id_token,
            self.issuer_kind,
        )?;
        renewed.auth_token_endpoint = self.auth_token_endpoint.clone();
        renewed.issuer_token_endpoint = self.issuer_token_endpoint.clone();
        Ok(renewed)
    }

    /// Every tenant the bearer says its user belongs to (the `tenantIds` claim),
    /// empty when the issuer mints no such claim.
    fn tenant_ids(&self) -> Vec<String> {
        decode_jwt_claims(&self.access_token)
            .map(|c| c.tenant_ids)
            .unwrap_or_default()
    }

    /// The issuer and OAuth client this credential re-mints against, which only
    /// a browser login records (see [`can_refresh`]).
    fn refresh_target(&self) -> anyhow::Result<(&str, &str)> {
        let auth_domain = self
            .auth_domain
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no auth_domain stored; cannot refresh"))?;
        let client_id = self
            .auth_client_id
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("no auth_client_id stored; cannot refresh"))?;
        Ok((auth_domain, client_id))
    }

    /// The token endpoint this credential's login recorded, which its refresh
    /// grants go to in place of the issuer's discovered one; `Ok(None)` when it
    /// recorded none. Checked again here, not only at login, because the file is
    /// only as trustworthy as whatever last wrote it: a recorded endpoint that is
    /// not https, or one on Aspect Cloud's issuer, is refused, and so is one that
    /// is not exactly the endpoint `owner`, the deployment the credential is filed
    /// under ([`token_endpoint_owner`]), advertises now ([`vetted_token_endpoint`]).
    /// The last binds the refresh token to the deployment the way
    /// [`credential_fits_deployment`] binds it at login, so a credentials file
    /// written by anything else cannot send it to some other https host.
    ///
    /// Refused rather than replaced by the discovered endpoint. The deployment
    /// advertised one because its issuer refuses this client's token requests
    /// without a secret, so the discovered endpoint would fail anyway, and failing
    /// here says why rather than with the issuer's `client_secret is missing`.
    fn recorded_token_endpoint(&self, owner: Option<&Deployment>) -> Result<Option<&str>, String> {
        let Some(endpoint) = self.auth_token_endpoint.as_deref() else {
            return Ok(None);
        };
        let refuse = |why: &str| {
            Err(format!(
                "its recorded token endpoint {endpoint:?} is unusable: {why}"
            ))
        };
        if let Err(why) = token_endpoint_host(endpoint) {
            return refuse(&why);
        }
        if self
            .auth_domain
            .as_deref()
            .is_some_and(|issuer| issuers_match(issuer, DEFAULT_ISSUER))
        {
            return refuse("Aspect Cloud's issuer takes token requests directly");
        }
        let reconfigure = "re-run `aspect auth configure <host>` against the deployment to \
                           record the token endpoint it advertises";
        let Some(owner) = owner else {
            return refuse(&format!(
                "no configured deployment holds this credential; {reconfigure}"
            ));
        };
        match vetted_token_endpoint(owner) {
            Ok(Some(vetted)) if vetted == endpoint => Ok(Some(endpoint)),
            Ok(Some(vetted)) => refuse(&format!(
                "deployment {:?} advertises {vetted:?}; {reconfigure}",
                owner.name
            )),
            Ok(None) => refuse(&format!(
                "deployment {:?} advertises no token endpoint; {reconfigure}",
                owner.name
            )),
            Err(why) => refuse(&token_endpoint_refusal(&why)),
        }
    }
}

/// One profile's credentials, keyed by deployment name.
type ProfileCredentials = HashMap<String, CredentialsEntry>;

/// Every profile's credentials: `{ profile: { deployment: entry } }`.
///
/// The two keys answer different questions. The profile is *who you are* — a
/// person, a CI role, a second account on the same deployment — selected by
/// `--profile` or [`PROFILE_ENV`]. The deployment is *what you are talking to*.
/// One profile therefore holds a credential per deployment at once, so
/// `--profile bob` covers Aspect Cloud and every self-hosted deployment bob uses,
/// and switching to `--profile susan` switches all of them together.
type AllCredentials = HashMap<String, ProfileCredentials>;

fn load_all_credentials() -> anyhow::Result<AllCredentials> {
    CredentialStore::resolve()?.load_all()
}

/// Replace every stored credential with `map`, under the store's lock.
fn save_all_credentials(map: &AllCredentials) -> anyhow::Result<()> {
    let store = CredentialStore::resolve()?;
    let _lock = lock_store(&store);
    store.save_all(map)
}

/// The store's writers' lock, held until dropped: a process-wide mutex, then an
/// exclusive `flock` beside the store ([`CredentialStore::lock_anchor`]) for
/// every other process. Every read-modify-write of the store holds it, because
/// each one rewrites the whole map: two unlocked writers lose one another's
/// change, and a refresh that loses its rotated refresh token loses the session.
///
/// The mutex serializes this process's threads (an MCP server's parallel tool
/// calls) where no `flock` can be taken (Windows; some NFS and FUSE homes),
/// which, as for `~/.aspect/config.json`, go on without one rather than fail.
/// Not re-entrant: a holder calls the `_in` functions, which take none.
struct StoreLock {
    _file: Option<crate::user_config::FileLock>,
    _thread: std::sync::MutexGuard<'static, ()>,
}

/// The mutex of [`StoreLock`].
static STORE_THREADS: Mutex<()> = Mutex::new(());

/// Take `store`'s [`StoreLock`], waiting as long as another writer holds it.
fn lock_store(store: &CredentialStore) -> StoreLock {
    let thread = STORE_THREADS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    StoreLock {
        _file: lock_beside(store.lock_anchor(), crate::user_config::lock),
        _thread: thread,
    }
}

/// [`lock_store`] giving up at `deadline`: `None` when another writer held the
/// lock until then. For a renewal ([`renew_stored`]), which must end inside
/// Bazel's limit whoever holds the lock: an older CLI holds it over its whole
/// refresh, and a writer stuck on a Keychain dialog holds it indefinitely.
fn lock_store_by(store: &CredentialStore, deadline: Instant) -> Option<StoreLock> {
    poll_by(deadline, || {
        let thread = match STORE_THREADS.try_lock() {
            Ok(thread) => thread,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        match lock_beside(store.lock_anchor(), crate::user_config::try_lock) {
            Some(None) => None,
            file => Some(StoreLock {
                _file: file.flatten(),
                _thread: thread,
            }),
        }
    })
}

/// `attempt`, tried again every few milliseconds until it yields, giving up at
/// `deadline`; tried at least once, however late. For the locks a renewal
/// takes, since neither a mutex nor `flock` waits with a timeout.
fn poll_by<T>(deadline: Instant, mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    const POLL: Duration = Duration::from_millis(20);
    loop {
        if let Some(taken) = attempt() {
            return Some(taken);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

/// `lock` applied to `anchor`, creating its directory first. `None` (traced)
/// when no lock can be taken there, and the caller goes on without one.
fn lock_beside<T>(
    anchor: anyhow::Result<PathBuf>,
    lock: impl FnOnce(&std::path::Path) -> Result<T, String>,
) -> Option<T> {
    anchor
        .map_err(|e| e.to_string())
        .and_then(|anchor| {
            if let Some(dir) = anchor.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            lock(&anchor)
        })
        .inspect_err(|e| crate::trace!("credential store used without a lock: {e}"))
        .ok()
}

/// A stored credential's renewal lock ([`lock_renewal_by`]), held until dropped:
/// its key in a process-wide set, then an exclusive `flock` of a file of its own
/// beside the store's ([`renewal_lock_anchor`]) for every other process. It
/// serializes the renewals of one credential, which hold it over their requests
/// to its provider, and no others: a renewal stalled at one deployment's
/// provider holds up none of another's. Writes to the store still take
/// [`StoreLock`].
///
/// The set serializes this process's threads where no `flock` can be taken, as
/// the mutex in [`StoreLock`] does.
struct RenewalLock {
    key: RenewalKey,
    file: Option<crate::user_config::FileLock>,
}

/// A credential's place: the store's lock anchor, its profile and deployment.
type RenewalKey = (PathBuf, String, String);

/// The credentials this process is renewing ([`RenewalLock`]).
static RENEWING: Mutex<std::collections::BTreeSet<RenewalKey>> =
    Mutex::new(std::collections::BTreeSet::new());

fn renewing() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<RenewalKey>> {
    RENEWING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Drop for RenewalLock {
    fn drop(&mut self) {
        drop(self.file.take());
        renewing().remove(&self.key);
    }
}

/// Take `(profile, deployment)`'s [`RenewalLock`] in `store`, giving up at
/// `deadline`: `None` when another renewal of it held the lock until then
/// ([`poll_by`]).
///
/// Its file, `.<store>.renewal-<hash>.lock` beside the store's lock anchor
/// ([`renewal_lock_anchor`]), is empty and is never deleted, so one stays for
/// every `(profile, deployment)` whose credential was ever locked. Deleting it
/// is not safe: a process holding the lock keeps it on the unlinked file, and
/// the next caller creates and locks a new file under the same name, so two
/// renewals of one credential run at once.
fn lock_renewal_by(
    store: &CredentialStore,
    profile: &str,
    deployment: &str,
    deadline: Instant,
) -> Option<RenewalLock> {
    let key = (
        store.lock_anchor().unwrap_or_default(),
        profile.to_string(),
        deployment.to_string(),
    );
    poll_by(deadline, || {
        if !renewing().insert(key.clone()) {
            return None;
        }
        let anchor = store
            .lock_anchor()
            .map(|anchor| renewal_lock_anchor(&anchor, profile, deployment));
        match lock_beside(anchor, crate::user_config::try_lock) {
            Some(None) => {
                renewing().remove(&key);
                None
            }
            file => Some(RenewalLock {
                key: key.clone(),
                file: file.flatten(),
            }),
        }
    })
}

/// The file whose lock serializes renewals of `(profile, deployment)`'s
/// credential in the store locked at `anchor`: one beside `anchor`, named for
/// the pair by a digest, which keeps whatever characters the names hold out of
/// the path.
fn renewal_lock_anchor(anchor: &std::path::Path, profile: &str, deployment: &str) -> PathBuf {
    let digest = Sha256::digest(format!("{profile}\0{deployment}").as_bytes());
    let id: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let name = anchor.file_name().unwrap_or_default().to_string_lossy();
    anchor.with_file_name(format!("{name}.renewal-{id}"))
}

/// The credentials filed under `profile`, empty when it holds none.
fn load_profile_credentials(profile: &str) -> anyhow::Result<ProfileCredentials> {
    Ok(load_all_credentials()?.remove(profile).unwrap_or_default())
}

/// Read one deployment's credential from `profile`.
fn load_credential(profile: &str, deployment: &str) -> anyhow::Result<Option<CredentialsEntry>> {
    Ok(load_all_credentials()?
        .get(profile)
        .and_then(|p| p.get(deployment))
        .cloned())
}

/// Whether the latest best-effort read went on logged out because the macOS
/// Keychain needs a dialog no one can answer ([`best_effort`]). A later one
/// that reads the store clears it (a long-lived process whose keychain was
/// unlocked meanwhile).
static KEYCHAIN_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `read` for a caller that can go on without credentials (`required` false):
/// a Keychain that needs a dialog no one can answer ([`KeychainNeedsDialog`])
/// reads as `empty`, warned once per process, and noted for
/// `keychain_refused()`. Where `required`, that refusal ends the task without a
/// traceback ([`keychain_refusal`]). Any other error stays an error.
fn best_effort<T>(
    read: anyhow::Result<T>,
    required: bool,
    empty: impl FnOnce() -> T,
) -> anyhow::Result<T> {
    use std::sync::atomic::Ordering;
    static WARNED: std::sync::Once = std::sync::Once::new();
    match read {
        Err(e) if !required && e.downcast_ref::<KeychainNeedsDialog>().is_some() => {
            KEYCHAIN_REFUSED.store(true, Ordering::SeqCst);
            WARNED.call_once(|| {
                crate::diag::warn(&format!("logged out of Aspect for this run: {e}"))
            });
            Ok(empty())
        }
        Ok(value) if !required => {
            KEYCHAIN_REFUSED.store(false, Ordering::SeqCst);
            Ok(value)
        }
        read => read.map_err(|e| keychain_refusal(None, e)),
    }
}

/// `err` as an exit without a traceback where it is [`KeychainNeedsDialog`],
/// whose message says how to let the CLI in, after `what` the caller declined
/// to do (`"not logging in"`) when given; any other error unchanged.
fn keychain_refusal(what: Option<&str>, err: anyhow::Error) -> anyhow::Error {
    match err.downcast_ref::<KeychainNeedsDialog>() {
        Some(refused) => TaskExit::error(match what {
            Some(what) => format!("{what}: {refused}"),
            None => refused.to_string(),
        })
        .into(),
        None => err,
    }
}

/// Put `entry` at `(profile, deployment)`, leaving every other profile and every
/// other deployment in this one untouched. Split from [`store_credential`] so the
/// nesting is testable without a credential store behind it.
fn insert_credential(
    all: &mut AllCredentials,
    profile: &str,
    deployment: &str,
    entry: CredentialsEntry,
) {
    all.entry(profile.to_string())
        .or_default()
        .insert(deployment.to_string(), entry);
}

/// Drop `(profile, deployment)`, and the profile itself once it holds nothing — an
/// empty profile is indistinguishable from an absent one, and leaving the husk
/// would have a profile with no logins show up wherever profiles are listed.
/// Returns whether anything was removed.
fn remove_credential(all: &mut AllCredentials, profile: &str, deployment: &str) -> bool {
    let Some(entries) = all.get_mut(profile) else {
        return false;
    };
    if entries.remove(deployment).is_none() {
        return false;
    }
    if entries.is_empty() {
        all.remove(profile);
    }
    true
}

/// File `entry` for `deployment` under `profile`.
fn store_credential(
    profile: &str,
    deployment: &str,
    entry: CredentialsEntry,
) -> anyhow::Result<()> {
    let store = CredentialStore::resolve()?;
    let _lock = lock_store(&store);
    store_credential_in(&store, profile, deployment, entry)
}

/// [`store_credential`] into `store`, whose lock the caller holds.
fn store_credential_in(
    store: &CredentialStore,
    profile: &str,
    deployment: &str,
    entry: CredentialsEntry,
) -> anyhow::Result<()> {
    let mut all = store.load_all()?;
    insert_credential(&mut all, profile, deployment, entry);
    store.save_all(&all)
}

/// `profile`'s credential for `deployment` in `store`.
fn credential_in(
    store: &CredentialStore,
    profile: &str,
    deployment: &str,
) -> anyhow::Result<Option<CredentialsEntry>> {
    let mut all: AllCredentials = store.load_all()?;
    Ok(all
        .get_mut(profile)
        .and_then(|entries| entries.remove(deployment)))
}

/// Clear `profile`'s credential for `deployment`. Returns whether there was one.
fn forget_credential(profile: &str, deployment: &str) -> anyhow::Result<bool> {
    let store = CredentialStore::resolve()?;
    let _lock = lock_store(&store);
    let mut all = store.load_all()?;
    if !remove_credential(&mut all, profile, deployment) {
        return Ok(false);
    }
    store.save_all(&all)?;
    Ok(true)
}

#[derive(Debug, Deserialize)]
struct JwtClaims {
    email: Option<String>,
    name: Option<String>,
    // A self-hosted deployment's issuer may not mint a `tenantId` claim, so treat
    // it as optional (display-only) rather than failing to decode.
    #[serde(rename = "tenantId", default)]
    tenant_id: String,
    // Every tenant the user belongs to, minted alongside `tenantId`.
    #[serde(rename = "tenantIds", default)]
    tenant_ids: Vec<String>,
    exp: Option<u64>,
}

fn decode_jwt_claims(token: &str) -> anyhow::Result<JwtClaims> {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(anyhow::anyhow!(
            "invalid JWT: expected 3 parts, got {}",
            parts.len()
        ));
    }
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|e| anyhow::anyhow!("failed to decode JWT payload: {}", e))?;
    serde_json::from_slice(&payload_bytes)
        .map_err(|e| anyhow::anyhow!("failed to parse JWT claims: {}", e))
}

fn format_token_status(exp: Option<u64>) -> String {
    let Some(exp) = exp else {
        return "no expiry".to_string();
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if now >= exp {
        "expired".to_string()
    } else {
        let remaining = exp - now;
        let hours = remaining / 3600;
        let minutes = (remaining % 3600) / 60;
        if hours > 0 {
            format!("expires in {}h {}m", hours, minutes)
        } else {
            format!("expires in {}m", minutes)
        }
    }
}

fn is_expired_jwt(entry: &CredentialsEntry) -> bool {
    jwt_is_expired(&entry.access_token)
}

/// Whether `token`'s `exp` claim is within 60 seconds of now. A malformed
/// token counts as expired; a well-formed token with no `exp` never does.
pub(crate) fn jwt_is_expired(token: &str) -> bool {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return true;
    }
    let Ok(payload_bytes) = URL_SAFE_NO_PAD.decode(parts[1]) else {
        return true;
    };
    #[derive(Deserialize)]
    struct ExpOnly {
        exp: Option<u64>,
    }
    let Ok(claims) = serde_json::from_slice::<ExpOnly>(&payload_bytes) else {
        return true;
    };
    let Some(exp) = claims.exp else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    now + 60 >= exp
}

fn can_refresh(entry: &CredentialsEntry) -> bool {
    !entry.refresh_token.is_empty() && entry.auth_domain.is_some() && entry.auth_client_id.is_some()
}

fn generate_code_verifier() -> String {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use rand::RngCore;

    let mut buf = [0u8; 96];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn generate_code_challenge(verifier: &str) -> String {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                String::from(b as char)
            }
            _ => format!("%{:02X}", b),
        })
        .collect()
}

fn urldecode(s: &str) -> String {
    // Accumulate raw bytes so a percent-encoded multi-byte UTF-8 sequence
    // reassembles correctly (rather than mapping each byte to a Latin-1 char).
    let mut bytes: Vec<u8> = Vec::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            let hex: String = chars.by_ref().take(2).collect();
            if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                bytes.push(byte);
            }
        } else if c == '+' {
            bytes.push(b' ');
        } else {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn extract_query_param(path: &str, key: &str) -> Option<String> {
    let query = path.split('?').nth(1)?;
    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        if kv.next() == Some(key) {
            return kv.next().map(urldecode);
        }
    }
    None
}

/// The `code` and `state` of an OAuth callback URL or path; an authorize error
/// the browser was redirected with is an [`AuthorizeRefusal`].
fn parse_callback_response(path: &str) -> anyhow::Result<(String, Option<String>)> {
    if let Some(error) = extract_query_param(path, "error") {
        let description = extract_query_param(path, "error_description").unwrap_or_default();
        return Err(AuthorizeRefusal { error, description }.into());
    }
    let code = extract_query_param(path, "code")
        .ok_or_else(|| anyhow::anyhow!("OAuth callback has no `code` parameter"))?;
    Ok((code, extract_query_param(path, "state")))
}

/// An RFC 6749 §4.1.2.1 authorize error: the issuer redirected the browser
/// back with `error` (and maybe `error_description`) instead of a code.
#[derive(Debug, thiserror::Error)]
#[error("the issuer refused the authorization: {}", format!("{error} {description}").trim_end())]
struct AuthorizeRefusal {
    error: String,
    description: String,
}

pub(crate) fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    Handle::current().block_on(fut)
}

/// Process-level cache for API-token-exchange results. A single `aspect`
/// task can call `ctx.aspect.auth.credentials()` multiple times (once per
/// `github.authenticate` call); without caching each call hits the auth
/// provider's `/api-token` endpoint. The cache stores the most recently successful
/// exchange keyed on the source token AND the resolved auth-environment
/// domain; entries are invalidated automatically once the JWT's `exp` claim
/// falls inside the 60-second skew buffer (`is_expired_jwt`), so we don't
/// hand out tokens that are about to be rejected.
struct ApiTokenCacheEntry {
    /// Source token (the raw API token value) the cached entry was minted from.
    /// If the env var changes mid-run we mint a fresh one.
    source_token: String,
    /// Issuer the cached entry was exchanged against
    /// (`https://auth.aspect.build`, a self-hosted deployment's issuer, …). Reusing a
    /// token minted by one deployment's issuer against another would hand back
    /// credentials from the wrong issuer, so the issuer is part of the cache key.
    auth_domain: String,
    entry: CredentialsEntry,
}

static API_TOKEN_CACHE: OnceLock<Mutex<Option<ApiTokenCacheEntry>>> = OnceLock::new();

fn api_token_cache() -> &'static Mutex<Option<ApiTokenCacheEntry>> {
    API_TOKEN_CACHE.get_or_init(|| Mutex::new(None))
}

/// The API-token variable for `deployment`: `ASPECT_API_TOKEN` for Aspect Cloud,
/// `ASPECT_API_TOKEN_<NAME>` for anything else, with the name uppercased and every
/// character outside `[A-Z0-9]` replaced by `_`.
///
/// Aspect Cloud takes the unsuffixed name because a token for it is the one every
/// installation needs — the GitHub and GitLab App features are served only there,
/// so a self-hosted customer sets this one *and* the suffixed one for their own
/// deployment. It is pinned to Aspect Cloud rather than tracking the default
/// deployment so that `aspect auth use` cannot silently change which issuer a CI
/// credential is minted by.
///
/// The same name is used for the Buildkite secret store, so one scheme documents
/// both.
///
/// Two deployment names can normalize to one variable (`gcp.acme` and `gcp-acme`);
/// [`api_token_env_collisions`] reports that rather than letting one silently
/// answer for the other.
pub(crate) fn api_token_env_var(deployment: &str) -> String {
    if deployment == ASPECT_CLOUD_DEPLOYMENT_NAME {
        return API_TOKEN_ENV.to_string();
    }
    let suffix: String = deployment
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{API_TOKEN_ENV}_{suffix}")
}

const API_TOKEN_ENV: &str = "ASPECT_API_TOKEN";

/// Configured deployments whose [`api_token_env_var`] collide, as
/// `(variable, names)`. Empty in every ordinary configuration.
fn api_token_env_collisions(deployments: &[Deployment]) -> Vec<(String, Vec<String>)> {
    let mut by_var: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for d in deployments {
        by_var
            .entry(api_token_env_var(&d.name))
            .or_default()
            .push(d.name.clone());
    }
    by_var
        .into_iter()
        .filter(|(_, names)| names.len() > 1)
        .collect()
}

/// Exchange `deployment`'s API token from an explicit source — its env var (see
/// [`api_token_env_var`]) or the Buildkite secret store — for a fresh credentials
/// entry. Returns Ok(None) only when no such source is present; a malformed token
/// or a failed exchange is surfaced as an error so CI misconfigurations fail
/// loudly instead of falling through to whatever happens to be cached on disk
/// (e.g. from a previous job on a persistent runner).
///
/// Exchanged against `deployment`'s own issuer, because that is who issued it. A
/// token is minted by one IdP for one deployment, so one exchanged against
/// another's issuer would be rejected by the endpoints it was meant for.
///
/// Subsequent calls within the same process reuse the cached exchange result until
/// the JWT approaches expiry.
fn credentials_from_api_token_env(deployment: &str) -> anyhow::Result<Option<CredentialsEntry>> {
    let var = api_token_env_var(deployment);
    let token = std::env::var(&var)
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| buildkite_aspect_api_token(&var));
    let Some(token) = token else {
        return Ok(None);
    };

    // Resolved each call so a config change within a single process (test
    // harnesses, multi-step tooling) re-exchanges against the new issuer instead
    // of returning a stale token.
    let env = resolve_auth_env(Some(deployment))?;

    // Fast path: a cached exchange for the same source token AND issuer whose
    // JWT hasn't entered the 60-second pre-expiry buffer.
    if let Ok(guard) = api_token_cache().lock() {
        if let Some(cached) = guard.as_ref() {
            if cached.source_token == token
                && cached.auth_domain == env.domain
                && !is_expired_jwt(&cached.entry)
            {
                return Ok(Some(cached.entry.clone()));
            }
        }
    }

    let (client_id, secret, shape) =
        api_token_pair(&token).map_err(|e| anyhow::anyhow!("{var}: {e}"))?;
    let entry = block_on(exchange_api_token(client_id, secret, shape, &env))?;

    // Store for subsequent calls. Clearing on lock-poison is fine — the
    // next caller will just miss and re-exchange.
    if let Ok(mut guard) = api_token_cache().lock() {
        *guard = Some(ApiTokenCacheEntry {
            source_token: token,
            auth_domain: env.domain.clone(),
            entry: entry.clone(),
        });
    }
    Ok(Some(entry))
}

/// Read the API token named `var` from Buildkite's secret store when running on a
/// Buildkite agent. Returns None if not on a Buildkite agent, the CLI is
/// missing, or the secret is not defined — callers should fall through to
/// the "not authenticated" path rather than surface the error.
fn buildkite_aspect_api_token(var: &str) -> Option<String> {
    // BUILDKITE_AGENT_ACCESS_TOKEN is injected into every job on a Buildkite
    // agent; checking it avoids shelling out when we're not on Buildkite.
    if std::env::var_os("BUILDKITE_AGENT_ACCESS_TOKEN").is_none() {
        return None;
    }
    let output = std::process::Command::new("buildkite-agent")
        .args(["secret", "get", var])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if token.is_empty() { None } else { Some(token) }
}

/// The length of the hex fingerprint that closes a Web UI personal token.
const PERSONAL_TOKEN_FINGERPRINT_LENGTH: usize = 12;

/// The two shapes of API token a user may hold, each exchanged at its own path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApiTokenShape {
    /// `<clientId>:<secret>`, as the IdP's API-tokens portal issues it.
    Bare,
    /// `<userId>:<clientId>:<secret>:<fingerprint>`, as the Aspect Web UI issues
    /// it. The envelope is for the cache and BES edges, which bind a token to
    /// its user; the IdP exchange takes only the inner pair.
    Personal,
}

impl ApiTokenShape {
    fn exchange_path(self) -> &'static str {
        match self {
            ApiTokenShape::Bare => TENANT_API_TOKEN_EXCHANGE_PATH,
            ApiTokenShape::Personal => PERSONAL_API_TOKEN_EXCHANGE_PATH,
        }
    }
}

/// The `clientId:secret` pair an API token carries, and the shape it came in.
///
/// The personal shape is recognised by its envelope (two UUIDs and a fingerprint
/// of fixed length) rather than by counting colons, so a bare pair whose secret
/// contains colons still splits on its first colon, as it always has.
fn api_token_pair(token: &str) -> anyhow::Result<(&str, &str, ApiTokenShape)> {
    if let Some((client_id, secret)) = personal_token_pair(token) {
        return Ok((client_id, secret, ApiTokenShape::Personal));
    }
    token
        .split_once(':')
        .map(|(client_id, secret)| (client_id, secret, ApiTokenShape::Bare))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "invalid API token format: expected client_id:secret, or a token issued by \
                 the Aspect Web UI"
            )
        })
}

/// `token` unwrapped when it has the Web UI personal-token envelope, else None.
fn personal_token_pair(token: &str) -> Option<(&str, &str)> {
    let (user_id, rest) = token.split_once(':')?;
    let (pair, fingerprint) = rest.rsplit_once(':')?;
    let (client_id, secret) = pair.split_once(':')?;
    let is_uuid = |s: &str| uuid::Uuid::parse_str(s).is_ok();
    let is_fingerprint = fingerprint.len() == PERSONAL_TOKEN_FINGERPRINT_LENGTH
        && fingerprint
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (is_uuid(user_id) && is_uuid(client_id) && !secret.is_empty() && is_fingerprint)
        .then_some((client_id, secret))
}

/// Exchange an API token's `client_id`/`secret` pair for a bearer at `env`'s
/// tenant API, within [`API_TOKEN_EXCHANGE_TIMEOUT`].
async fn exchange_api_token(
    client_id: &str,
    secret: &str,
    shape: ApiTokenShape,
    env: &AuthEnv,
) -> anyhow::Result<CredentialsEntry> {
    #[derive(Deserialize)]
    struct ApiTokenResponse {
        #[serde(rename = "accessToken", alias = "access_token")]
        access_token: String,
    }
    let data: ApiTokenResponse = send_json(
        auth_client()
            .post(tenant_api_url(&env.domain, shape.exchange_path()))
            .timeout(API_TOKEN_EXCHANGE_TIMEOUT)
            .json(&serde_json::json!({ "clientId": client_id, "secret": secret })),
        "API token exchange",
    )
    .await?;
    // Not refreshable (the api-token is re-exchanged each run), so no
    // auth_domain/client_id are stored and the issuer kind is moot. Access-token
    // bearer (Aspect cloud).
    CredentialsEntry::from_bearer(
        data.access_token,
        String::new(),
        None,
        None,
        false,
        IssuerKind::Oidc,
    )
}

/// Accept one OAuth callback request on `listener` and return its `code` and
/// `state` query params (the caller validates `state` when it set one). Answers
/// the browser with a page saying whether the login went through, so a refused
/// login does not leave it on a dropped connection.
async fn accept_callback(listener: TcpListener) -> anyhow::Result<(String, Option<String>)> {
    let (mut stream, _addr) = listener
        .accept()
        .await
        .map_err(|e| anyhow::anyhow!("failed to accept OAuth callback: {}", e))?;
    let mut buf = vec![0u8; 4096];
    let n = stream
        .read(&mut buf)
        .await
        .map_err(|e| anyhow::anyhow!("failed to read OAuth callback: {}", e))?;
    let request = String::from_utf8_lossy(&buf[..n]);
    let callback = request
        .lines()
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty HTTP request from browser callback"))
        .and_then(|line| {
            line.split_whitespace()
                .nth(1)
                .ok_or_else(|| anyhow::anyhow!("malformed HTTP request line"))
        })
        .and_then(parse_callback_response);
    let (status, page) = match &callback {
        Ok(_) => (
            "200 OK",
            callback_page(
                "Authenticated",
                "Login successful",
                "You can close this tab and return to your terminal.",
                true,
            ),
        ),
        Err(_) => (
            "400 Bad Request",
            callback_page(
                "Login failed",
                "Login failed",
                "Return to your terminal to see why.",
                false,
            ),
        ),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        page.len(),
        page
    );
    let written = stream
        .write_all(response.as_bytes())
        .await
        .map_err(|e| anyhow::anyhow!("failed to write OAuth response: {}", e));
    // The callback's own failure is the one worth reporting.
    let callback = callback?;
    written?;
    Ok(callback)
}

/// The page the login callback answers the browser with. `auto_close` closes
/// the tab after ten seconds, for a login that needs nothing more from it.
fn callback_page(title: &str, heading: &str, message: &str, auto_close: bool) -> String {
    let script = if auto_close {
        "  <script>setTimeout(window.close, 10000)</script>\n"
    } else {
        ""
    };
    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>{title} — Aspect Build</title>
  <style>
    * {{ margin: 0; padding: 0; box-sizing: border-box; }}
    body {{
      font-family: 'Inter', -apple-system, BlinkMacSystemFont, sans-serif;
      background: #f5f6f8;
      color: #1f2e35;
      min-height: 100vh;
      display: flex;
      align-items: center;
      justify-content: center;
    }}
    .card {{
      text-align: center;
      padding: 48px 56px;
      border: 1px solid #e2e6ea;
      border-radius: 12px;
      background: #fff;
      max-width: 340px;
      width: 100%;
    }}
    .logo {{ margin-bottom: 28px; }}
    h2 {{
      font-size: 17px;
      font-weight: 600;
      color: #1f2e35;
      margin-bottom: 8px;
    }}
    p {{
      font-size: 13px;
      color: #6b7e87;
    }}
  </style>
</head>
<body>
  <div class="card">
    <div class="logo">
      <svg xmlns="http://www.w3.org/2000/svg" width="44" height="40" viewBox="0 0 44 40" fill="none">
        <path fill-rule="evenodd" d="M37.854 39.784H24.115l6.825-11.923-6.825-11.923h13.739l6.874 11.923-6.874 11.923zm-30.978 0h13.719l6.825-11.932H13.77L6.896 15.919.07 27.852l6.806 11.932zm1.882-26.865l6.884 11.923 6.825-11.942h13.739L29.371.977H15.622L8.758 12.919z" fill="#176acc"/>
      </svg>
    </div>
    <h2>{heading}</h2>
    <p>{message}</p>
  </div>
{script}</body>
</html>"##
    )
}

/// An OAuth token response. The bearer the CLI attaches to endpoints is the
/// `id_token` when present (self-hosted edges validate the OIDC id_token), else
/// the `access_token` (the Aspect Cloud flow).
#[derive(Deserialize)]
struct TokenResponse {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    id_token: String,
    #[serde(default)]
    refresh_token: String,
}

impl TokenResponse {
    /// The bearer to attach to endpoints. When `prefer_id_token` (the self-hosted
    /// endpoint flow — those edges validate the OIDC id_token), require the
    /// id_token and error if the grant omitted it, rather than silently returning
    /// the access_token: a refresh grant that drops the id_token (permitted by RFC
    /// 6749 §5.1) would otherwise downgrade a working session to a bearer the edge
    /// rejects with 401. When not preferring the id_token (the Aspect Cloud flow,
    /// which validates the access_token), return the access_token, falling back to
    /// the id_token only if the access_token is absent.
    fn bearer(self, prefer_id_token: bool) -> anyhow::Result<String> {
        if prefer_id_token {
            return if !self.id_token.is_empty() {
                Ok(self.id_token)
            } else {
                Err(anyhow::anyhow!(
                    "token response contained no id_token (self-hosted endpoints \
                     validate the id_token); re-run `aspect auth login`"
                ))
            };
        }
        if !self.access_token.is_empty() {
            Ok(self.access_token)
        } else if !self.id_token.is_empty() {
            Ok(self.id_token)
        } else {
            Err(anyhow::anyhow!(
                "token response contained neither an id_token nor an access_token"
            ))
        }
    }
}

/// Send `request` and deserialize its JSON body. Every failure names `what`: a
/// timeout ([`RequestTimedOut`], the body's included), another transport error,
/// a non-2xx status (with the body the server sent, which is where an IdP
/// explains a refusal), or an unparseable body.
async fn send_json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
    what: &str,
) -> anyhow::Result<T> {
    send_ok(request, what)
        .await?
        .json::<T>()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                request_timed_out(what)
            } else {
                anyhow::anyhow!("failed to parse {what} response: {e}")
            }
        })
}

/// Send `request`, requiring a 2xx answer; a refusal is an [`HttpRefusal`],
/// and a request that never reached its host is [`NotConnected`].
async fn send_ok(
    request: reqwest::RequestBuilder,
    what: &str,
) -> anyhow::Result<reqwest::Response> {
    let resp = request.send().await.map_err(|e| {
        if e.is_timeout() {
            request_timed_out(what)
        } else if never_connected(&e) {
            NotConnected {
                what: what.to_owned(),
                error: e,
            }
            .into()
        } else {
            anyhow::anyhow!("{what} request failed: {e}")
        }
    })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(HttpRefusal {
            what: what.to_owned(),
            status,
            body,
        }
        .into());
    }
    Ok(resp)
}

/// Whether `e` is a request that never reached its host: the host's name did
/// not resolve, or nothing took the connection, as on a machine that is
/// offline. Not a TLS handshake that failed, which reqwest reports as a
/// connect error too: a certificate the client does not trust is met again on
/// the next try.
fn never_connected(e: &reqwest::Error) -> bool {
    e.is_connect() && !is_tls_failure(e)
}

/// Whether `e` failed in the TLS handshake. rustls's error reaches `e`'s chain
/// wrapped in `io::Error`s, whose `source` skips what they wrap, so the walk
/// goes into each `io::Error` rather than past it.
fn is_tls_failure(e: &reqwest::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(error) = cause {
        if error.is::<rustls::Error>() {
            return true;
        }
        cause = match error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
        {
            Some(wrapped) => Some(wrapped),
            None => error.source(),
        };
    }
    false
}

/// No whole answer to the request named `what` within its timeout.
#[derive(Debug, thiserror::Error)]
#[error("{what} request timed out")]
struct RequestTimedOut {
    what: String,
}

fn request_timed_out(what: &str) -> anyhow::Error {
    RequestTimedOut {
        what: what.to_owned(),
    }
    .into()
}

/// No connection to the host of the request named `what`, so nothing of it was
/// sent ([`never_connected`]).
#[derive(Debug, thiserror::Error)]
#[error("{what} request failed: {error}")]
struct NotConnected {
    what: String,
    error: reqwest::Error,
}

/// A non-2xx answer to the request named `what`, with the body the server
/// sent, which is where an IdP explains a refusal.
#[derive(Debug, thiserror::Error)]
#[error("{what} failed (HTTP {status}): {body}")]
struct HttpRefusal {
    what: String,
    status: reqwest::StatusCode,
    body: String,
}

impl HttpRefusal {
    /// The error the body names, and nothing else of it: an RFC 6749 §5.2
    /// `error` with its `error_description`, or the `errors` list some issuers
    /// send instead (`{"errors": ["Refresh token is not valid"]}`).
    fn named_error(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct Body {
            error: Option<String>,
            error_description: Option<String>,
            #[serde(default)]
            errors: Vec<serde_json::Value>,
        }
        let body = serde_json::from_str::<Body>(&self.body).ok()?;
        let named = match (body.error, body.error_description) {
            (Some(code), Some(description)) => format!("{code}: {description}"),
            (Some(code), None) => code,
            (None, _) => body
                .errors
                .iter()
                .filter_map(|e| e.as_str())
                .collect::<Vec<_>>()
                .join("; "),
        };
        (!named.is_empty()).then_some(named)
    }

    /// The OAuth error code of an RFC 6749 §5.2 error body, `{"error": "..."}`.
    fn oauth_error(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct Body {
            error: String,
        }
        serde_json::from_str::<Body>(&self.body)
            .ok()
            .map(|b| b.error)
    }
}

/// Exchange an authorization `code` for tokens at `token_url` (PKCE — sends
/// `code_verifier`, no client secret). The caller picks the bearer from the
/// response (`id_token` for self-hosted edges, `access_token` for Aspect cloud).
/// Sent with `client` within [`CODE_EXCHANGE_TIMEOUT`].
async fn exchange_code(
    client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    redirect_uri: &str,
    code: &str,
    code_verifier: &str,
) -> anyhow::Result<TokenResponse> {
    send_json(
        client
            .post(token_url)
            .timeout(CODE_EXCHANGE_TIMEOUT)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("client_id", client_id),
                ("code_verifier", code_verifier),
            ]),
        "token exchange",
    )
    .await
}

/// The authorize + token endpoints for an issuer, and what kind of provider
/// answered for it.
struct OidcEndpoints {
    authorize: String,
    token: String,
    issuer_kind: IssuerKind,
    /// Whether the endpoints came from the issuer's discovery document rather
    /// than the conventional fallback ([`oidc_endpoints_fallback`]): only then
    /// is `token` worth remembering
    /// ([`CredentialsEntry::issuer_token_endpoint`]).
    discovered: bool,
    /// Why discovery got no answer, when it timed out, could not connect
    /// ([`never_connected`]), was cut off before its answer ended, or was
    /// answered with a server error or too many requests (429): the fallback
    /// then stands in for a document the issuer may well serve, which a refresh
    /// does not send its grant to ([`refresh_access_token`]). `None` when the
    /// issuer answered otherwise, whatever it answered.
    unanswered: Option<String>,
}

/// Resolve an issuer's authorize + token endpoints, preferring OIDC discovery
/// (`{issuer}/.well-known/openid-configuration`) so a self-hosted provider
/// works without assuming a URL layout, falling back to the conventional
/// `{issuer}/oauth/{authorize,token}` when no usable discovery document is
/// served or the request fails, which [`OidcEndpoints::discovered`] tells
/// apart, and [`OidcEndpoints::unanswered`] tells a request that timed out,
/// could not connect, was cut off, or met a failing or busy issuer from an
/// answer without a document. The discovery response's headers also identify
/// the provider ([`IssuerKind::from_response_headers`]) whatever its status or
/// body says; a request that gets no response at all leaves it
/// [`IssuerKind::Oidc`]. Sent with `client` within `timeout`:
/// [`DISCOVERY_TIMEOUT`], or less for a refresh that needs the rest of its time
/// for its grant ([`refresh_route`]).
async fn resolve_oidc_endpoints(
    client: &reqwest::Client,
    issuer: &str,
    timeout: Duration,
) -> OidcEndpoints {
    let issuer = issuer.trim_end_matches('/');
    #[derive(Deserialize)]
    struct Discovery {
        authorization_endpoint: String,
        token_endpoint: String,
    }
    // A request that got no answer: it timed out, never connected, or was cut
    // off before it was answered. Not one that failed for good: a TLS
    // handshake that failed, a URL that cannot be requested, or a redirect
    // loop.
    let unanswered = |e: &reqwest::Error| {
        let for_good = e.is_builder() || e.is_redirect() || is_tls_failure(e);
        (!for_good).then(|| transport_error_reason(e))
    };
    let resp = match client
        .get(format!("{issuer}/.well-known/openid-configuration"))
        .timeout(timeout)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            return OidcEndpoints {
                unanswered: unanswered(&e),
                ..oidc_endpoints_fallback(issuer)
            };
        }
    };
    let issuer_kind = IssuerKind::from_response_headers(resp.headers());
    let status = resp.status();
    let mut cut_off = (status.is_server_error()
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS)
        .then(|| format!("HTTP {status}"));
    if status.is_success() {
        // The body is read whole before it is parsed: reqwest reports a body
        // cut off and one that is no document alike.
        match resp
            .bytes()
            .await
            .map(|body| serde_json::from_slice::<Discovery>(&body))
        {
            // The discovery doc is server-controlled and drives where the
            // authorization code + PKCE verifier are sent, so require https on
            // both endpoints: never POST the code over http or to a downgraded
            // endpoint. A non-https endpoint falls back to the conventional
            // https-derived one rather than trusting it.
            Ok(Ok(d))
                if is_https_or_test_loopback(&d.authorization_endpoint)
                    && is_https_or_test_loopback(&d.token_endpoint) =>
            {
                return OidcEndpoints {
                    authorize: d.authorization_endpoint,
                    token: d.token_endpoint,
                    issuer_kind,
                    discovered: true,
                    unanswered: None,
                };
            }
            Ok(_) => {}
            Err(e) => cut_off = Some(transport_error_reason(&e)),
        }
    }
    OidcEndpoints {
        issuer_kind,
        unanswered: cut_off,
        ..oidc_endpoints_fallback(issuer)
    }
}

/// Whether `url` is an absolute `https://` URL (case-insensitive scheme).
fn is_https(url: &str) -> bool {
    let scheme_end = url.find("://").unwrap_or(0);
    url[..scheme_end].eq_ignore_ascii_case("https")
}

/// Whether `url` is the plaintext loopback a test build serves its issuer on,
/// which a test build takes where an `https` URL is otherwise required.
fn is_test_loopback(url: &url::Url) -> bool {
    cfg!(test)
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
}

/// Whether `url` may be an OIDC endpoint the authorization code or a refresh
/// token is sent to: [`is_https`], or a test's loopback ([`is_test_loopback`]).
fn is_https_or_test_loopback(url: &str) -> bool {
    is_https(url) || url::Url::parse(url).is_ok_and(|u| is_test_loopback(&u))
}

/// The conventional `{issuer}/oauth/{authorize,token}` endpoints, used when the
/// issuer serves no OIDC discovery document (`issuer` is already trimmed of a
/// trailing slash by [`resolve_oidc_endpoints`]).
fn oidc_endpoints_fallback(issuer: &str) -> OidcEndpoints {
    OidcEndpoints {
        authorize: format!("{issuer}/oauth/authorize"),
        token: format!("{issuer}/oauth/token"),
        issuer_kind: IssuerKind::Oidc,
        discovered: false,
        unanswered: None,
    }
}

/// The OAuth `state` for a login: `"<nonce>.<port>"`. The nonce is the CSRF guard
/// (validated verbatim on callback); the port suffix tells the deployment's relay
/// page which loopback port to forward to. The nonce is base64url so it never
/// contains the dot separator.
fn login_state(nonce: &str, port: u16) -> String {
    format!("{nonce}.{port}")
}

/// Build an OAuth Authorization-Code + PKCE authorize URL. Every value is
/// url-encoded; `scope` is space-joined; `state` is appended when present — every
/// login flow supplies one; it stays optional so the encoding can be tested
/// without it. `authorize_endpoint` may already carry a query (OIDC discovery can
/// return one), so the parameter separator is chosen accordingly.
///
/// `authorize_params` carries the deployment-advertised parameters that have no scope
/// equivalent (see [`Deployment::authorize_params`]), appended before `state` so
/// `state` stays last — the tests and the callback's own parsing both read it as the
/// tail of the URL.
fn build_authorize_url(
    authorize_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    scopes: &[String],
    code_challenge: &str,
    state: Option<&str>,
    authorize_params: &BTreeMap<String, String>,
) -> String {
    let mut url = format!(
        "{}{}client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256",
        authorize_endpoint,
        if authorize_endpoint.contains('?') {
            '&'
        } else {
            '?'
        },
        urlencode(client_id),
        urlencode(redirect_uri),
        urlencode(&scopes.join(" ")),
        urlencode(code_challenge),
    );
    for (key, value) in authorize_params {
        url.push_str(&format!("&{}={}", urlencode(key), urlencode(value)));
    }
    if let Some(state) = state {
        url.push_str(&format!("&state={}", urlencode(state)));
    }
    url
}

fn is_remote_session(get: impl Fn(&str) -> Option<String>) -> bool {
    if !crate::ssh::in_ssh_session(|key| get(key).map(Into::into)) {
        return false;
    }
    let forwarded_display = get("DISPLAY").is_some_and(|display| {
        let Some((host, display)) = display.rsplit_once(':') else {
            return false;
        };
        let Some(number) = display
            .split('.')
            .next()
            .and_then(|number| number.parse::<u16>().ok())
        else {
            return false;
        };
        matches!(host, "localhost" | "127.0.0.1" | "[::1]") && number >= 10
    });
    !forwarded_display
}

fn browser_launchers() -> &'static [&'static [&'static str]] {
    if cfg!(target_os = "macos") {
        &[&["open"]]
    } else if cfg!(target_os = "windows") {
        // Avoid `cmd /c start`; it reparses `&` in OAuth URLs.
        &[&["rundll32.exe", "url.dll,FileProtocolHandler"]]
    } else {
        &[
            // WSL may provide `xdg-open` without a visible desktop.
            &["wslview"],
            &["xdg-open"],
            &["gio", "open"],
            &["gnome-open"],
            &["kde-open"],
            &["x-www-browser"],
            // Debian may install `open` as an `xdg-open` alias.
            &["open"],
        ]
    }
}

const LAUNCHER_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

fn launcher_started(mut child: std::process::Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() >= deadline => {
                let _ = std::thread::Builder::new()
                    .name("browser-launcher-reaper".to_string())
                    .spawn(move || {
                        let _ = child.wait();
                    });
                return true;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => return false,
        }
    }
}

fn spawn_launcher(argv: &[&str], url: &str) -> bool {
    let Some((program, rest)) = argv.split_first() else {
        return false;
    };
    let mut command = std::process::Command::new(program);
    command
        .args(rest)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(child) = command.spawn() else {
        return false;
    };
    launcher_started(child, LAUNCHER_PROBE_TIMEOUT)
}

fn launch_first(candidates: &[&[&str]], url: &str) -> bool {
    candidates.iter().any(|argv| spawn_launcher(argv, url))
}

fn open_url_in_browser(url: &str) -> bool {
    if is_remote_session(|key| std::env::var(key).ok()) {
        return false;
    }
    launch_first(browser_launchers(), url)
}

/// The host whose `/oauth2/callback` relays a deployment's login back to this
/// CLI's loopback listener — see [`build_login_session`].
///
/// Only the machine edges serve that relay page: it ships with the jwt-validator
/// that fronts the remote cache and the BES. On a deployment's web UI host the
/// same path is oauth2-proxy's own redemption endpoint, and on its API host there
/// is nothing there at all — so a deployment configured from one of those has to
/// bounce through an edge that does have it. Prefer the advertised cache, then the
/// BES.
///
/// Falls back to the host the user configured for a deployment that advertised no
/// endpoints map: an older discovery document, or a hand-written `config.json`
/// entry. Those predate the relay's move and are the case this preserves.
///
/// Deliberately separate from `hosts`, which answers a different question — which
/// endpoints the login JWT is attached to — and stays as discovered.
/// The `redirect_uri` a configured deployment's login sends the IdP to.
///
/// The deployment's own advertised value when it has one: which host and path
/// serve the relay is its business, and encoding a guess here is what forces a CLI
/// release every time a deployment moves the page.
///
/// Derived from a machine edge otherwise, for a document written before the field
/// existed — see [`callback_host`]. That fallback is the only reason the cache/BES
/// preference still exists, and it is why the path below is the old one.
///
/// An advertised URI must be `https`. It is where the authorization code is
/// delivered, and the document is server-controlled, so a plaintext one is refused
/// and the derived URI used instead — the same rule [`resolve_oidc_endpoints`]
/// applies to a discovered token endpoint, and for the same reason.
fn login_redirect_uri(selected: &Deployment) -> Option<String> {
    if let Some(uri) = non_empty(selected.login_redirect_uri.clone()) {
        if is_https(&uri) {
            return Some(uri);
        }
        tracing::warn!(
            "ignoring the login redirect advertised by deployment {:?}: {:?} is not https",
            selected.name,
            uri
        );
    }
    // `/oauth2/callback`, not the current `/auth/cli/callback`: this branch is only
    // reached for a deployment running a version of Aspect Workflows that advertises
    // no redirect URI, and those serve the relay at the old path. A version that
    // advertises one has already been taken above, at whatever path it names.
    callback_host(selected).map(|host| format!("https://{host}/oauth2/callback"))
}

/// The token endpoint `d`'s browser login exchanges its code at, and its
/// credential later refreshes at, when it recorded one
/// ([`Deployment::token_endpoint`]). `Ok(None)` means the issuer's discovered
/// endpoint; `Err` says why a recorded one is refused.
///
/// That endpoint receives the authorization code, the PKCE verifier and every
/// refresh token, while the user signs in on the issuer's own page and has no way
/// to see where those go next. So one is used only when all of these hold, and a
/// refused one fails the login rather than falling back to the discovered endpoint,
/// which a deployment that advertises a proxy is saying does not work:
///
/// - it came from the user's own `config.json`, which `configure` writes from the
///   deployment's discovery document, not from a repository's checked-in one
///   ([`Deployment::token_endpoint_from_repo`]);
/// - the deployment is not Aspect Cloud, and does not log in against Aspect
///   Cloud's issuer, which takes PKCE token requests directly;
/// - it is an absolute `https` URL with no whitespace around it and no userinfo
///   ([`token_endpoint_host`]);
/// - its host is one of the deployment's own `hosts`, the ones its discovery
///   document came from. That binds the endpoint to the deployment, so an entry
///   pairing a real issuer and client with someone else's endpoint is refused.
fn vetted_token_endpoint(d: &Deployment) -> Result<Option<String>, String> {
    let Some(endpoint) = d.token_endpoint.as_deref().filter(|e| !e.is_empty()) else {
        return Ok(None);
    };
    let refuse = |why: String| {
        Err(format!(
            "deployment {:?} names {endpoint:?} as its token endpoint, which the CLI will not \
             use: {why}",
            d.name
        ))
    };
    if let Some(path) = &d.token_endpoint_from_repo {
        return refuse(format!(
            "it comes from {path}, and only your own ~/.aspect/config.json, written by \
             `aspect auth configure`, may set one"
        ));
    }
    if d.builtin
        || d.issuer
            .as_deref()
            .is_some_and(|issuer| issuers_match(issuer, DEFAULT_ISSUER))
    {
        return refuse("Aspect Cloud's issuer takes token requests directly".to_string());
    }
    let host = match token_endpoint_host(endpoint) {
        Ok(host) => host,
        Err(why) => return refuse(why),
    };
    let owned = d
        .hosts
        .iter()
        .any(|h| h.trim().trim_end_matches('.').eq_ignore_ascii_case(&host));
    if !owned {
        return refuse(format!(
            "{host} is not one of the deployment's own hosts ({})",
            d.hosts.join(", ")
        ));
    }
    Ok(Some(endpoint.to_string()))
}

/// The host of `endpoint`, lowercased, when it is an absolute `https` URL with no
/// surrounding whitespace and no userinfo; otherwise why it is not one. The host
/// is the parsed one, so `https://a.example@b.example/t` reads as `b.example`.
///
/// Tests serve their issuer over plaintext loopback, so a test build also takes
/// `http` to `127.0.0.1` or `localhost`.
fn token_endpoint_host(endpoint: &str) -> Result<String, String> {
    if endpoint != endpoint.trim() {
        return Err("it has whitespace around it".to_string());
    }
    let url = url::Url::parse(endpoint).map_err(|e| format!("it is not an absolute URL ({e})"))?;
    let host = url
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "it names no host".to_string())?;
    if url.scheme() != "https" && !is_test_loopback(&url) {
        return Err("it is not https".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("it carries credentials".to_string());
    }
    Ok(host)
}

/// The login error for a token endpoint [`vetted_token_endpoint`] refused, with
/// the step that fixes it. One from a repository's config is fixed by recording
/// the deployment in the user's own; anything else is how the deployment
/// advertises it, which re-running `configure` would only record again.
fn token_endpoint_refusal(why: &str) -> String {
    let fix = if why.contains("only your own ~/.aspect/config.json") {
        "Run `aspect auth configure <host>` against the deployment to record it in \
         your own config."
    } else {
        "The deployment has to advertise a usable one; ask its administrator."
    };
    format!("{why}\n\n{fix}")
}

/// The configured deployment named `name`, the one `entry` is filed under, for
/// [`CredentialsEntry::recorded_token_endpoint`] to bind its token endpoint to.
/// The config is read only when `entry` records a token endpoint, so a credential
/// without one refreshes as it always has, config or no config.
fn token_endpoint_owner(
    entry: &CredentialsEntry,
    name: &str,
) -> anyhow::Result<Option<Deployment>> {
    if entry.auth_token_endpoint.is_none() {
        return Ok(None);
    }
    Ok(load_deployments()?
        .into_iter()
        .find(|d| names_deployment(d, name)))
}

/// Whether `entry` may be filed for `d`: a credential that refreshes at a token
/// endpoint must have been minted by `d`'s own vetted one, so a credential from
/// another deployment's login cannot carry its endpoint in under `d`'s name.
fn credential_fits_deployment(d: &Deployment, entry: &CredentialsEntry) -> Result<(), String> {
    let Some(recorded) = entry.auth_token_endpoint.as_deref() else {
        return Ok(());
    };
    match vetted_token_endpoint(d) {
        Ok(Some(vetted)) if vetted == recorded => Ok(()),
        Err(why) => Err(why),
        _ => Err(format!(
            "this credential refreshes at {recorded:?}, which deployment {:?} does not \
             advertise; log in to it again",
            d.name
        )),
    }
}

fn callback_host(selected: &Deployment) -> Option<String> {
    [&selected.endpoints.cache, &selected.endpoints.bes]
        .into_iter()
        .chain(selected.hosts.first())
        .map(|host| endpoint_host_str(host))
        .find(|host| !host.is_empty())
}

/// Build a deployment's browser login session — Aspect Cloud and a self-hosted
/// deployment alike. The browser is sent to `redirect_uri`, a relay page that
/// forwards it on to this CLI's loopback listener; an OS-assigned port is bound up
/// front and carried to the relay in `state = "<nonce>.<port>"` so it knows where
/// to forward. The authorize endpoint is resolved via OIDC discovery.
///
/// `redirect_uri` comes from [`login_redirect_uri`] — the deployment's own
/// advertised value, or one derived from a machine edge. It must be registered as
/// an allowed redirect with the deployment's IdP.
///
/// `prefer_id_token` selects which of the grant's tokens becomes the bearer, which
/// is a property of what the credential is sent to rather than of this flow — see
/// [`AuthSessionInner::prefer_id_token`]. `aspect_cloud` says whose client the
/// login uses, for what a refusal tells the user ([`LoginTarget`]).
fn build_login_session(
    env: AuthEnv,
    redirect_uri: String,
    prefer_id_token: bool,
    aspect_cloud: bool,
) -> anyhow::Result<AuthSession> {
    if let Err(why) = &env.token_endpoint {
        return Err(TaskExit::error(token_endpoint_refusal(why)).into());
    }
    let listener = block_on(TcpListener::bind("127.0.0.1:0"))
        .map_err(|e| anyhow::anyhow!("failed to bind the login callback port: {}", e))?;
    let port = listener
        .local_addr()
        .map_err(|e| anyhow::anyhow!("failed to read the login callback port: {}", e))?
        .port();

    let code_verifier = generate_code_verifier();
    let code_challenge = generate_code_challenge(&code_verifier);
    let state = login_state(&generate_code_verifier(), port);
    let endpoints = block_on(resolve_oidc_endpoints(
        &auth_client(),
        &env.domain,
        DISCOVERY_TIMEOUT,
    ));
    let authorize_url = build_authorize_url(
        &endpoints.authorize,
        &env.client_id,
        &redirect_uri,
        &env.scopes,
        &code_challenge,
        Some(&state),
        &env.authorize_params,
    );
    Ok(AuthSession {
        url: authorize_url,
        inner: Mutex::new(Some(AuthSessionInner {
            listener: Some(listener),
            code_verifier,
            redirect_uri,
            env,
            expected_state: state,
            prefer_id_token,
            aspect_cloud,
            issuer_kind: endpoints.issuer_kind,
        })),
    })
}

/// Why a refresh did not yield a usable credential.
#[derive(Debug, PartialEq, Eq)]
enum RefreshFailure {
    /// The issuer minted a token for a different tenant than the credential was
    /// issued for, because the user's default organization changed elsewhere (a
    /// web session's organization switcher, say), and the default could not be
    /// set back: the issuer refused to, or minted for another organization
    /// again at the last attempt ([`restore_default_tenant`]). Refused rather
    /// than adopted, so a CLI session never silently crosses into another
    /// organization.
    TenantChanged { was: String, now: String },
    /// The refresh itself failed: a revoked or expired refresh token, a network
    /// error, a response with no usable bearer. Carries why, as the issuer or
    /// the network put it, which the message shows beside the login that fixes
    /// it.
    Failed(String),
    /// The renewal ran out of time, for the reason it carries: its
    /// [`REFRESH_DEADLINE`] ran out waiting for another caller's renewal of the
    /// credential or for the store's lock, or left too little for a grant's
    /// [`REFRESH_TIMEOUT`] ([`time_for_grant`]) or a tenant switch before one,
    /// or a grant timed out or could not connect, or discovery got no answer
    /// where a grant needs it ([`refresh_access_token`]), or every attempt to
    /// set a moved default back failed in a way another try may not meet
    /// ([`restore_default_tenant`]). Also a credential that other logins
    /// replaced twice while it was renewed ([`renew_stored`]), which the next
    /// try renews at once. The store holds the latest refresh token the renewal
    /// got, so the message asks for another try before a login; a grant that
    /// timed out may still have spent it, which that try reports.
    OutOfTime(String),
    /// The credential records a token endpoint it may not use
    /// ([`CredentialsEntry::recorded_token_endpoint`]), so nothing was sent.
    TokenEndpoint(String),
}

impl RefreshFailure {
    /// The message for a failed refresh of `deployment`'s credential: what
    /// happened, and the login that fixes it.
    fn message(&self, deployment: &str) -> String {
        match self {
            RefreshFailure::TenantChanged { was, now } => {
                tenant_changed_message(deployment, was, now)
            }
            RefreshFailure::Failed(why) => format!(
                "session expired, and renewing it failed: {why}\n\nRun `{}` to re-authenticate.",
                login_hint(deployment)
            ),
            RefreshFailure::OutOfTime(why) => format!(
                "session expired, and renewing it ran out of time: {why}\n\nTry again; if \
                 renewing it is then refused, run `{}` to re-authenticate.",
                login_hint(deployment)
            ),
            RefreshFailure::TokenEndpoint(why) => format!(
                "the stored session cannot be refreshed: {why}\n\nRun `{}` to re-authenticate.",
                login_hint(deployment)
            ),
        }
    }
}

/// Mint a fresh credential for `entry` with the standard refresh grant, keeping
/// it in the tenant `entry` was issued for.
///
/// The grant mints for the account's default tenant, which another client may
/// have moved since login. When the result is for another tenant and the issuer
/// has the tenant API, the default is set back and the grant re-run
/// ([`restore_default_tenant`]); otherwise, or when that fails, the credential is
/// refused ([`RefreshFailure::TenantChanged`]). The grant goes to the token
/// endpoint [`refresh_route`] picks, which runs discovery only when the
/// credential does not record both a token endpoint and its issuer's kind. What
/// discovery learns, the tenant API a login missed and the issuer's token
/// endpoint ([`CredentialsEntry::issuer_token_endpoint`]), is recorded on the
/// returned credential for the caller to persist, so the next refresh need not
/// ask.
///
/// A refresh that skipped discovery asks it after all when its answer matters
/// ([`RefreshRoute`]): when the grant lands in another tenant and the issuer's
/// kind is not yet known to be the tenant API, which only discovery can tell,
/// and when the endpoint the credential remembers from discovery refuses the
/// grant as not there (404 or 405) or cannot be reached, in case the issuer
/// moved it; the grant is then sent once more, to the endpoint discovery names.
///
/// `owner` is the deployment `entry` is filed under ([`token_endpoint_owner`]),
/// whose token endpoint a recorded one must be. A credential that cannot be
/// refreshed at all fails for that before any time check, however little time
/// is left.
///
/// `save_rotated` is handed the refresh token of every grant once a tenant
/// restore is needed: the first grant's, when it lands in another tenant, and
/// each restore grant's. The issuer may have rotated it, which spends the one
/// stored, so the caller saves it at once ([`renew_stored`]); a restore that
/// ends early then leaves a live token for the next try.
///
/// It ends by `deadline` (a [`renew_stored`] caller's, [`REFRESH_DEADLINE`]
/// after it asked). Each grant is sent only with its whole [`REFRESH_TIMEOUT`]
/// before `deadline` ([`time_for_grant`]) and never cut short, so a grant the
/// issuer answers in time always counts; the requests before a grant
/// (discovery, a tenant switch) get only what is left over. A refresh that
/// cannot send a grant, or whose first grant times out, runs out of time
/// ([`RefreshFailure::OutOfTime`]), which asks for another try. So does one
/// whose discovery gets no answer ([`OidcEndpoints::unanswered`]) while no
/// token endpoint is known: the conventional one it would fall back to
/// ([`resolve_oidc_endpoints`]) may not be the issuer's, and a grant refused
/// there would ask for a login the session does not need. Where the issuer is
/// known to have the tenant API ([`known_issuer_kind`]), which serves the
/// conventional one, the grant goes there. A refresh also runs out of time
/// when its remembered token endpoint is gone and discovery has no time or no
/// answer to say where it went, and when its grant lands in another tenant and
/// discovery has no time or no answer to say whether the issuer has the tenant
/// API. A tenant restore whose grant or tenant switch fails goes on to its
/// next attempt while one may help ([`restore_default_tenant`]).
///
/// Its requests share one client, built here once: building one loads the
/// system's root certificates, which no request's timeout covers
/// ([`auth_client`]).
async fn refresh_access_token(
    entry: &CredentialsEntry,
    owner: Option<&Deployment>,
    deadline: Instant,
    save_rotated: &dyn Fn(&str),
) -> Result<CredentialsEntry, RefreshFailure> {
    let (auth_domain, client_id) = entry.refresh_target().map_err(refresh_failure)?;
    let recorded = entry
        .recorded_token_endpoint(owner)
        .map_err(RefreshFailure::TokenEndpoint)?;
    time_for_grant(deadline).map_err(out_of_time)?;
    let client = auth_client();
    let spare = time_for_grant(deadline).map_err(out_of_time)?;
    let mut route = refresh_route(&client, entry, auth_domain, recorded, spare, false).await;
    if let Some(why) = route.unanswered.take() {
        return Err(out_of_time(format!(
            "token refresh not sent: OIDC discovery got no usable answer ({why}), so the \
             issuer's token endpoint is not known"
        )));
    }
    let mut refreshed = match refresh_with_grant(&client, entry, &route.token_url, client_id).await
    {
        Ok(refreshed) => refreshed,
        Err(e) if route.remembered && endpoint_gone(&e) => {
            match route.find_moved(&client, auth_domain, deadline).await {
                Ok(true) => refresh_with_grant(&client, entry, &route.token_url, client_id)
                    .await
                    .map_err(refresh_failure)?,
                Ok(false) => return Err(refresh_failure(e)),
                Err(why) => {
                    return Err(out_of_time(format!(
                        "{}: {why}",
                        refresh_failure_reason(&e)
                    )));
                }
            }
        }
        Err(e) => return Err(refresh_failure(e)),
    };
    if let Some(now) = tenant_moved(entry, &refreshed) {
        save_rotated(&refreshed.refresh_token);
        if route.issuer_kind != IssuerKind::TenantApi && !route.discovery_answered {
            route
                .look_for_tenant_api(&client, auth_domain, deadline)
                .await?;
        }
        if route.issuer_kind != IssuerKind::TenantApi {
            return Err(RefreshFailure::TenantChanged {
                was: entry.tenant_id.clone(),
                now,
            });
        }
        refreshed = restore_default_tenant(
            &client,
            entry,
            refreshed,
            auth_domain,
            &route.token_url,
            client_id,
            deadline,
            save_rotated,
        )
        .await?;
    }
    route.record(&mut refreshed);
    Ok(refreshed)
}

/// Whether a grant that failed for `cause` never reached a token endpoint: the
/// host refused the connection, or answered that the path is not one (404) or
/// takes no POST there (405). Nothing was spent, so the grant may go elsewhere.
/// A grant that timed out is not: it may have been answered, and the refresh
/// token rotated, after it was given up on.
fn endpoint_gone(cause: &anyhow::Error) -> bool {
    use reqwest::StatusCode;
    cause.is::<NotConnected>()
        || cause.downcast_ref::<HttpRefusal>().is_some_and(|refusal| {
            matches!(
                refusal.status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            )
        })
}

/// Where a refresh sends its grants, and what it learned about the issuer on
/// the way ([`refresh_route`]).
struct RefreshRoute {
    token_url: String,
    issuer_kind: IssuerKind,
    /// The token endpoint discovery found in the issuer's document, when the
    /// refresh ran discovery and got one.
    discovered_token_endpoint: Option<String>,
    /// Whether discovery answered the refresh, which is what reads the issuer's
    /// kind: a discovery that got no answer ([`OidcEndpoints::unanswered`])
    /// read nothing.
    discovery_answered: bool,
    /// Whether `token_url` is the endpoint the credential remembers from an
    /// earlier discovery ([`CredentialsEntry::issuer_token_endpoint`]), which
    /// the issuer may have moved since.
    remembered: bool,
    /// Why discovery got no answer, when `token_url` is the conventional
    /// endpoint standing in for the document it did not get
    /// ([`OidcEndpoints::unanswered`]) at an issuer not known to have the
    /// tenant API, which serves it there ([`known_issuer_kind`]).
    unanswered: Option<String>,
}

impl RefreshRoute {
    /// Record what the route learned on `refreshed`, the credential the refresh
    /// minted, for the caller to persist: the issuer's kind, and the token
    /// endpoint discovery found, so the next refresh skips discovery.
    fn record(self, refreshed: &mut CredentialsEntry) {
        refreshed.issuer_kind = self.issuer_kind;
        if self.discovered_token_endpoint.is_some() {
            refreshed.issuer_token_endpoint = self.discovered_token_endpoint;
        }
    }

    /// Discovery at `auth_domain` for `purpose`, within its share of what a
    /// grant after it leaves spare of `deadline`, for a route that skipped it:
    /// the issuer's kind is upgraded with what the response says
    /// ([`IssuerKind::or`]). An error, saying why, when there is no time for it
    /// and a grant after it ([`time_for_grant`]).
    async fn ask_discovery(
        &mut self,
        client: &reqwest::Client,
        auth_domain: &str,
        deadline: Instant,
        purpose: DiscoveryFor,
    ) -> Result<OidcEndpoints, String> {
        let spare = time_for_grant(deadline)?;
        let endpoints = resolve_oidc_endpoints(client, auth_domain, purpose.timeout(spare)).await;
        self.discovery_answered |= endpoints.unanswered.is_none();
        self.issuer_kind = self.issuer_kind.or(endpoints.issuer_kind);
        Ok(endpoints)
    }

    /// Whether the issuer has the tenant API after all, for a route whose grant
    /// landed in another tenant and that has read no discovery answer: it took
    /// the credential's kind on trust because it remembers its endpoint, or its
    /// discovery got no answer. The kind is read off a discovery response,
    /// which a login's may have lacked the provider's header on (a cached
    /// copy, say). Out of time when there is no time to ask, or when discovery
    /// gets no answer: another try may find the tenant API.
    async fn look_for_tenant_api(
        &mut self,
        client: &reqwest::Client,
        auth_domain: &str,
        deadline: Instant,
    ) -> Result<(), RefreshFailure> {
        let endpoints = self
            .ask_discovery(
                client,
                auth_domain,
                deadline,
                DiscoveryFor::KindBeforeSwitch,
            )
            .await
            .map_err(out_of_time)?;
        match endpoints.unanswered {
            Some(why) if self.issuer_kind != IssuerKind::TenantApi => Err(out_of_time(format!(
                "the grant minted for another organization, and OIDC discovery got no usable \
                 answer ({why}), so whether its default can be set back is not known"
            ))),
            _ => Ok(()),
        }
    }

    /// Move a route whose remembered endpoint is gone ([`endpoint_gone`]) to the
    /// one discovery names now, and remember that one instead: whether it did,
    /// which it does only when discovery names another endpoint. Not when
    /// discovery serves no document or names the same endpoint, which leaves
    /// the grant's failure standing. An error, saying why, when discovery or
    /// a grant after it has no time before `deadline`, or discovery gets no
    /// answer: another try may find where the endpoint went. The caller puts
    /// the grant's own failure before it.
    async fn find_moved(
        &mut self,
        client: &reqwest::Client,
        auth_domain: &str,
        deadline: Instant,
    ) -> Result<bool, String> {
        let gone = format!("the remembered token endpoint {} is gone", self.token_url);
        let endpoints = self
            .ask_discovery(client, auth_domain, deadline, DiscoveryFor::Endpoint)
            .await
            .map_err(|_| {
                format!("{gone}, and too little time was left to look for where it went")
            })?;
        if let Some(why) = endpoints.unanswered {
            return Err(format!(
                "{gone}, and OIDC discovery got no usable answer ({why}), so where it went is \
                 not known"
            ));
        }
        if !endpoints.discovered || endpoints.token == self.token_url {
            return Ok(false);
        }
        crate::trace!(
            "the remembered token endpoint {} is gone; discovery names {}",
            self.token_url,
            endpoints.token
        );
        time_for_grant(deadline).map_err(|_| {
            format!(
                "{gone}, discovery names another endpoint, and too little time was left for a \
                 grant there"
            )
        })?;
        self.token_url = endpoints.token.clone();
        self.discovered_token_endpoint = Some(endpoints.token);
        self.remembered = false;
        Ok(true)
    }
}

/// The token endpoint a refresh of `entry` sends its grants to, and its
/// issuer's kind. The endpoint is the one `recorded` names
/// ([`CredentialsEntry::recorded_token_endpoint`]), else the one the
/// credential remembers from discovery
/// ([`CredentialsEntry::issuer_token_endpoint`]), else what discovery at
/// `auth_domain` finds now ([`resolve_oidc_endpoints`]), which may be the
/// conventional fallback. Discovery gets `spare`, what the grant leaves, when
/// the grant needs its answer, and a share of it when the grant has an
/// endpoint without it ([`DiscoveryFor`]): a recorded one, the conventional
/// one at an issuer with the tenant API, or, when `fallback_ok`, the
/// conventional one whatever the issuer ([`select_tenant`]).
///
/// Discovery is skipped when both are known already: the endpoint, and the
/// kind, which is known once it is the tenant API ([`IssuerKind::or`] keeps
/// that) or taken as known when the credential remembers a discovered endpoint,
/// read off the same response as its kind. A refresh asks discovery later when
/// that trust is tested ([`refresh_access_token`]). Otherwise it runs, so a
/// credential whose login missed the tenant API is upgraded to it, and one
/// whose discovery got no document remembers the endpoint once a document
/// answers.
async fn refresh_route(
    client: &reqwest::Client,
    entry: &CredentialsEntry,
    auth_domain: &str,
    recorded: Option<&str>,
    spare: Duration,
    fallback_ok: bool,
) -> RefreshRoute {
    let remembered = entry
        .issuer_token_endpoint
        .as_deref()
        .filter(|endpoint| is_https_or_test_loopback(endpoint));
    let kind = known_issuer_kind(entry.issuer_kind, auth_domain);
    let kind_known = kind == IssuerKind::TenantApi || remembered.is_some();
    if let Some(token_url) = recorded.or(remembered).filter(|_| kind_known) {
        return RefreshRoute {
            token_url: token_url.to_owned(),
            issuer_kind: kind,
            discovered_token_endpoint: None,
            discovery_answered: false,
            remembered: recorded.is_none(),
            unanswered: None,
        };
    }
    // An issuer with the tenant API serves its token endpoint at the
    // conventional path, so the fallback is no guess there.
    let needs_answer = |kind| recorded.is_none() && kind != IssuerKind::TenantApi && !fallback_ok;
    let purpose = if needs_answer(kind) {
        DiscoveryFor::Endpoint
    } else {
        DiscoveryFor::Remembering
    };
    let endpoints = resolve_oidc_endpoints(client, auth_domain, purpose.timeout(spare)).await;
    let issuer_kind = kind.or(endpoints.issuer_kind);
    RefreshRoute {
        discovered_token_endpoint: endpoints.discovered.then(|| endpoints.token.clone()),
        token_url: recorded.map_or(endpoints.token, str::to_owned),
        issuer_kind,
        discovery_answered: endpoints.unanswered.is_none(),
        remembered: false,
        unanswered: endpoints.unanswered.filter(|_| needs_answer(issuer_kind)),
    }
}

/// What a refresh asks discovery for, which sets the share it may take of
/// what a grant after it leaves spare ([`DiscoveryFor::timeout`]).
#[derive(Clone, Copy)]
enum DiscoveryFor {
    /// The grant's token endpoint, which nothing else names: all of it, up to
    /// [`DISCOVERY_TIMEOUT`].
    Endpoint,
    /// The issuer's kind, which decides whether a tenant switch follows: half
    /// of it, up to [`DISCOVERY_TIMEOUT`], so the switch keeps the rest.
    KindBeforeSwitch,
    /// What the grant does not wait on: an endpoint to remember when it has
    /// one without discovery, or the issuer's kind ahead of any need. Half of
    /// it, up to [`SPARE_DISCOVERY_TIMEOUT`], so a tenant switch after the
    /// grant (a restore), or a login's before it, keeps the rest.
    Remembering,
}

impl DiscoveryFor {
    /// How long discovery for this may take when a grant after it leaves
    /// `spare`.
    fn timeout(self, spare: Duration) -> Duration {
        match self {
            DiscoveryFor::Endpoint => spare.min(DISCOVERY_TIMEOUT),
            DiscoveryFor::KindBeforeSwitch => (spare / 2).min(DISCOVERY_TIMEOUT),
            DiscoveryFor::Remembering => (spare / 2).min(SPARE_DISCOVERY_TIMEOUT),
        }
    }
}

/// The kind of the issuer at `auth_domain` as known without asking discovery:
/// the tenant API for Aspect Cloud's issuer, which has it whatever the
/// credential records (one from a login before the kind was recorded, or whose
/// discovery got no answer, reads as plain OIDC), and `recorded` otherwise.
fn known_issuer_kind(recorded: IssuerKind, auth_domain: &str) -> IssuerKind {
    if issuers_match(auth_domain, DEFAULT_ISSUER) {
        IssuerKind::TenantApi
    } else {
        recorded
    }
}

/// A refresh that ran out of time for `why` ([`RefreshFailure::OutOfTime`]).
fn out_of_time(why: String) -> RefreshFailure {
    crate::trace!("renewing the stored credential ran out of time: {why}");
    RefreshFailure::OutOfTime(why)
}

/// A refresh that failed for `cause`: out of time when a request timed out
/// ([`RequestTimedOut`]) or could not connect ([`NotConnected`]), where another
/// try may get through, and otherwise failed.
fn refresh_failure(cause: anyhow::Error) -> RefreshFailure {
    if cause.is::<RequestTimedOut>() || cause.is::<NotConnected>() {
        return out_of_time(cause.to_string());
    }
    crate::trace!("refreshing the stored credential failed: {cause:#}");
    RefreshFailure::Failed(refresh_failure_reason(&cause))
}

/// Why a refresh failed, for its message, which reaches CI logs: for a refusal,
/// its status and the error the issuer named, never the rest of its body,
/// which some issuers fill with a page or account details; otherwise `cause`.
/// One line, cut short.
fn refresh_failure_reason(cause: &anyhow::Error) -> String {
    const LIMIT: usize = 200;
    let reason = match cause.downcast_ref::<HttpRefusal>() {
        Some(refusal) => match refusal.named_error() {
            Some(named) => format!("{} (HTTP {}): {named}", refusal.what, refusal.status),
            None => format!("{} (HTTP {})", refusal.what, refusal.status),
        },
        None => format!("{cause:#}"),
    };
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    match reason.char_indices().nth(LIMIT) {
        Some((cut, _)) => format!("{}…", &reason[..cut]),
        None => reason,
    }
}

/// Refresh `entry`, filed under `deployment`, against the token endpoint that
/// deployment vouches for ([`token_endpoint_owner`]), by `deadline`, handing
/// `save_rotated` each refresh token it must not lose
/// ([`refresh_access_token`]). Worked out from the entry being refreshed,
/// which under [`renew_stored`]'s lock may be a newer one than the caller first
/// read.
fn refresh_filed(
    entry: &CredentialsEntry,
    deployment: &str,
    deadline: Instant,
    save_rotated: &dyn Fn(&str),
) -> Result<CredentialsEntry, RefreshFailure> {
    let owner = token_endpoint_owner(entry, deployment)
        .map_err(|e| RefreshFailure::Failed(refresh_failure_reason(&e)))?;
    block_on(refresh_access_token(
        entry,
        owner.as_ref(),
        deadline,
        save_rotated,
    ))
}

/// Renew `(profile, deployment)`'s expired credential in `store` once, however
/// many callers find it expired together, with `refresh` ([`refresh_access_token`]).
///
/// Refresh tokens are commonly single-use: each grant rotates the token, and the
/// issuer refuses the one it replaced. Callers that each found the credential
/// expired and each spent the same refresh token would all but one fail, and
/// report a session that is in fact fine as expired. That is the first build
/// after expiry, whose credential helpers Bazel runs in parallel, and an MCP
/// server's parallel tool calls. So this holds the credential's renewal lock
/// ([`lock_renewal_by`]) and reads the credential again under it: when another
/// caller renewed it meanwhile, that credential is the answer and nothing is
/// sent. The store's lock ([`lock_store_by`]) is held only to read and write the
/// store, never over a request, so renewals of other credentials go on.
///
/// A refresh token `refresh` hands to its `save_rotated` (a tenant restore's,
/// see [`refresh_access_token`]) is saved at once, over the stored credential's
/// refresh token alone: its access token and tenant stay as they were, so
/// nothing minted for another organization is stored. Then a restore that runs
/// out of time, or a helper Bazel kills during one, leaves a refresh token the
/// next try can use.
///
/// What the refresh got is written back only over the credential it refreshed,
/// that is while the store holds the refresh token this renewal last sent or
/// saved: one replaced meanwhile (a login) is newer, and is kept, and used when
/// current; one that has expired too is refreshed in its turn, rather than
/// answered with a credential minted from the one it replaced. A refused grant
/// is checked against the store once more before it counts: a writer that
/// takes no lock (an older CLI) may have spent the token, and stored its
/// successor, first. A successor still current is used; one that has expired
/// too is refreshed. When the store's lock is not free by the deadline, the
/// failure stands. At most two refreshes run.
///
/// Another CLI version sharing the store may not take the renewal lock:
/// releases before v2026.50.66 take no lock over a refresh, and later ones
/// without the renewal lock hold only the store's. Either can send the same
/// refresh token as a renewal here, and whichever the issuer answers second is
/// refused. When that is this renewal, the check above finds what the other
/// CLI stored; when it is the other CLI, that one may report the session
/// expired, and its next run reads the credential this renewal stored.
///
/// All of it, the waits for the renewal lock and for the store's lock to read
/// the credential included, ends at [`REFRESH_DEADLINE`] from the call, which
/// `refresh` is given to end by. So when a refresh against a stalled provider
/// fails at its deadline, the callers queued behind it have spent theirs too,
/// and fail rather than each run a refresh of its own. A write of a refresh
/// token a grant rotated waits for the store's lock [`STORE_WRITE_GRACE`]
/// longer, since giving it up loses the session; past that it is given up on
/// and traced, and the renewal still answers with what its grant minted.
///
/// `None` when the credential is gone (logged out meanwhile).
fn renew_stored(
    store: &CredentialStore,
    profile: &str,
    deployment: &str,
    refresh: impl Fn(
        &CredentialsEntry,
        Instant,
        &dyn Fn(&str),
    ) -> Result<CredentialsEntry, RefreshFailure>,
) -> anyhow::Result<Option<Result<CredentialsEntry, RefreshFailure>>> {
    let started = Instant::now();
    let deadline = started + REFRESH_DEADLINE;
    let write_deadline = deadline + STORE_WRITE_GRACE;
    let Some(_renewing) = lock_renewal_by(store, profile, deployment, deadline) else {
        return Ok(Some(Err(out_of_time(format!(
            "another caller was still renewing it after {:?}",
            whole_millis(started.elapsed())
        )))));
    };
    let store_locked = || {
        format!(
            "the credential store was still locked after {:?}",
            whole_millis(started.elapsed())
        )
    };
    let stored = || -> anyhow::Result<Result<Option<CredentialsEntry>, RefreshFailure>> {
        let Some(_lock) = lock_store_by(store, deadline) else {
            return Ok(Err(out_of_time(store_locked())));
        };
        Ok(Ok(credential_in(store, profile, deployment)?))
    };
    let current = match stored()? {
        Ok(Some(current)) => current,
        Ok(None) => return Ok(None),
        Err(failure) => return Ok(Some(Err(failure))),
    };
    match classify_token(&current) {
        TokenAction::Use => return Ok(Some(Ok(current))),
        TokenAction::Expired => return Ok(Some(Err(no_refresh_token()))),
        TokenAction::Refresh => {}
    }
    let mut attempt = current;
    for retried in [false, true] {
        let latest = std::cell::RefCell::new(attempt.refresh_token.clone());
        let save_rotated = |rotated: &str| {
            if *latest.borrow() == rotated {
                return;
            }
            let Some(_lock) = lock_store_by(store, write_deadline) else {
                crate::trace!("could not save a rotated refresh token: {}", store_locked());
                return;
            };
            match credential_in(store, profile, deployment) {
                Ok(Some(mut now)) if now.refresh_token == *latest.borrow() => {
                    now.refresh_token = rotated.to_string();
                    match store_credential_in(store, profile, deployment, now) {
                        Ok(()) => *latest.borrow_mut() = rotated.to_string(),
                        Err(e) => crate::trace!("could not save a rotated refresh token: {e:#}"),
                    }
                }
                Ok(_) => crate::trace!("the credential was replaced while it was renewed"),
                Err(e) => crate::trace!("could not save a rotated refresh token: {e:#}"),
            }
        };
        let failure = match refresh(&attempt, deadline, &save_rotated) {
            Ok(fresh) => {
                let Some(_lock) = lock_store_by(store, write_deadline) else {
                    crate::trace!("could not store the renewed credential: {}", store_locked());
                    return Ok(Some(Ok(fresh)));
                };
                let Some(now) = credential_in(store, profile, deployment)? else {
                    return Ok(None);
                };
                if now.refresh_token == *latest.borrow() {
                    store_credential_in(store, profile, deployment, fresh.clone())?;
                    return Ok(Some(Ok(fresh)));
                }
                crate::trace!("the credential was replaced while it was renewed");
                match classify_token(&now) {
                    TokenAction::Use => return Ok(Some(Ok(now))),
                    TokenAction::Refresh if !retried => {
                        attempt = now;
                        continue;
                    }
                    TokenAction::Refresh => {
                        return Ok(Some(Err(out_of_time(
                            "it was replaced again while it was renewed".to_string(),
                        ))));
                    }
                    TokenAction::Expired => return Ok(Some(Err(no_refresh_token()))),
                }
            }
            Err(failure @ (RefreshFailure::Failed(_) | RefreshFailure::OutOfTime(_)))
                if !retried =>
            {
                failure
            }
            Err(failure) => return Ok(Some(Err(failure))),
        };
        let now = match stored()? {
            Ok(Some(now)) => now,
            Ok(None) => return Ok(None),
            Err(_) => return Ok(Some(Err(failure))),
        };
        if now.refresh_token == *latest.borrow() {
            return Ok(Some(Err(failure)));
        }
        crate::trace!("the refresh token was spent outside this lock; using its successor");
        match classify_token(&now) {
            TokenAction::Use => return Ok(Some(Ok(now))),
            TokenAction::Refresh => attempt = now,
            TokenAction::Expired => return Ok(Some(Err(failure))),
        }
    }
    unreachable!("the second attempt always returns")
}

/// The failure for a login that holds no refresh token, whose expiry only a new
/// login cures.
fn no_refresh_token() -> RefreshFailure {
    RefreshFailure::Failed("this login holds no refresh token".to_string())
}

/// `d` cut to whole milliseconds, for a message.
fn whole_millis(d: Duration) -> Duration {
    Duration::from_millis(d.as_millis().try_into().unwrap_or(u64::MAX))
}

/// How many times a refresh that landed in another tenant sets the default back
/// and tries again before giving up. The default can move again under us (a
/// browser switching organizations at the same moment), so one try is not
/// conclusive; a few are.
const RESTORE_DEFAULT_ATTEMPTS: usize = 3;

/// Bring a refresh that landed in another tenant back to `wanted`'s: the token
/// just minted is valid, if for the wrong tenant, so it can set the account's
/// default back ([`set_default_tenant`]), after which the grant mints for
/// `wanted`'s tenant again. `current` is the credential the grant minted; each
/// attempt continues from the latest one, since the grant rotates the refresh
/// token, and hands its refresh token to `save_rotated`. Gives up after
/// [`RESTORE_DEFAULT_ATTEMPTS`]: as the organization change when the last
/// attempt minted for another organization again, so the caller asks for a
/// re-login rather than run against another organization, and otherwise out
/// of time, with why the last attempt failed, since another try may get
/// through. An attempt whose request fails, by its own timeout too, is traced
/// and followed by the next, except one the issuer
/// refuses in a way the same request would meet again ([`is_client_refusal`]),
/// which ends the restore at once: a refused tenant switch as the organization
/// change ([`RefreshFailure::TenantChanged`]), and a refused grant as the
/// failed refresh it is ([`RefreshFailure::Failed`]).
///
/// An attempt starts only while a grant sent now would have its whole timeout
/// before `deadline` ([`time_for_grant`]), and its tenant switch gets only the
/// time to spare, so the grant after it does too ([`set_default_tenant_by`]).
/// The switch rotates nothing, so cutting it short loses nothing. A restore
/// whose next attempt has no time, or whose switch runs past the time it had,
/// runs out of time, which asks for another try, and says how the attempt
/// before it ended: whatever ended it (a timeout, a lost connection, a server
/// error, or a grant that minted for another tenant again, the default having
/// moved again, which the attempts exist for) may not happen again.
#[allow(clippy::too_many_arguments)]
async fn restore_default_tenant(
    client: &reqwest::Client,
    wanted: &CredentialsEntry,
    mut current: CredentialsEntry,
    auth_domain: &str,
    token_url: &str,
    client_id: &str,
    deadline: Instant,
    save_rotated: &dyn Fn(&str),
) -> Result<CredentialsEntry, RefreshFailure> {
    let was = wanted.tenant_id.as_str();
    let tenant_changed = |now: &CredentialsEntry| RefreshFailure::TenantChanged {
        was: was.to_string(),
        now: now.tenant_id.clone(),
    };
    // How the last attempt ended, and whether it minted for another
    // organization, which makes the organization change stand.
    let mut ended: Option<String> = None;
    let mut minted_elsewhere = false;
    let no_time = |why: String, ended: &Option<String>| {
        out_of_time(match ended {
            Some(before) => format!("{why}, after {before}"),
            None => why,
        })
    };
    for attempt in 1..=RESTORE_DEFAULT_ATTEMPTS {
        if let Err(why) = time_for_grant(deadline) {
            return Err(no_time(why, &ended));
        }
        let restore = match set_default_tenant_by(
            client,
            auth_domain,
            &current.access_token,
            was,
            deadline,
        )
        .await
        .map_err(|why| no_time(why, &ended))?
        {
            Ok(()) => refresh_with_grant(client, &current, token_url, client_id).await,
            Err(e) if is_client_refusal(&e) => {
                crate::trace!(
                    "attempt {attempt}: setting the default organization back was refused: {e:#}"
                );
                return Err(tenant_changed(&current));
            }
            Err(e) => Err(e),
        };
        match restore {
            Ok(restored) if restored.tenant_id == was => {
                save_rotated(&restored.refresh_token);
                return Ok(restored);
            }
            Ok(minted) => {
                save_rotated(&minted.refresh_token);
                crate::trace!(
                    "attempt {attempt}: set the default organization back to {was} but the grant minted for {}",
                    minted.tenant_id
                );
                ended = Some(format!(
                    "setting the default organization back to {was}, after which the grant \
                     minted for {}",
                    minted.tenant_id
                ));
                minted_elsewhere = true;
                current = minted;
            }
            Err(e) if is_client_refusal(&e) => return Err(refresh_failure(e)),
            Err(e) => {
                crate::trace!(
                    "attempt {attempt}: could not set the default organization back: {e:#}"
                );
                ended = Some(format!(
                    "setting the default organization back to {was} failed: {}",
                    refresh_failure_reason(&e)
                ));
                minted_elsewhere = false;
            }
        }
    }
    Err(match ended {
        Some(why) if !minted_elsewhere => out_of_time(why),
        _ => tenant_changed(&current),
    })
}

/// Whether `cause` is a refusal the same request would meet again: a client
/// error (4xx), other than a request timeout (408) or too many requests (429),
/// which a later request may not meet.
fn is_client_refusal(cause: &anyhow::Error) -> bool {
    use reqwest::StatusCode;
    cause.downcast_ref::<HttpRefusal>().is_some_and(|refusal| {
        refusal.status.is_client_error()
            && !matches!(
                refusal.status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
            )
    })
}

/// The tenant `fresh` was minted for when it differs from `prior`'s. `None` when
/// they agree, or when either side has no tenant: an issuer that mints no
/// `tenantId` has nothing to compare.
fn tenant_moved(prior: &CredentialsEntry, fresh: &CredentialsEntry) -> Option<String> {
    let moved = !prior.tenant_id.is_empty()
        && !fresh.tenant_id.is_empty()
        && prior.tenant_id != fresh.tenant_id;
    moved.then(|| fresh.tenant_id.clone())
}

/// The standard OAuth refresh grant against `token_url`, the one
/// [`refresh_route`] picked. Sent with `client` within [`REFRESH_TIMEOUT`].
async fn refresh_with_grant(
    client: &reqwest::Client,
    entry: &CredentialsEntry,
    token_url: &str,
    client_id: &str,
) -> anyhow::Result<CredentialsEntry> {
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", entry.refresh_token.as_str()),
        ("client_id", client_id),
    ];
    let token_resp: TokenResponse = send_json(
        client.post(token_url).timeout(REFRESH_TIMEOUT).form(&form),
        "token refresh",
    )
    .await?;
    entry.renewed(token_resp)
}

/// Whether a refresh grant sent now has its whole [`REFRESH_TIMEOUT`] before
/// `deadline`: `Ok` with the time to spare, which the requests a grant waits on
/// may take ([`refresh_access_token`]), and an error, for it not to be sent,
/// when it does not.
fn time_for_grant(deadline: Instant) -> Result<Duration, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    left.checked_sub(REFRESH_TIMEOUT).ok_or_else(|| {
        format!(
            "token refresh not sent: {:?} was left, and it may take {REFRESH_TIMEOUT:?}",
            whole_millis(left)
        )
    })
}

/// Set the user's default tenant at the issuer, the one its login and refresh
/// grants mint for from now on. What the provider's tenant-switch SDK call does,
/// and what a web session's organization switcher does; every client of this
/// user picks it up on its next login or refresh. Sent with `client` within
/// [`REFRESH_TIMEOUT`].
async fn set_default_tenant(
    client: &reqwest::Client,
    auth_domain: &str,
    bearer: &str,
    tenant_id: &str,
) -> anyhow::Result<()> {
    send_ok(
        client
            .put(tenant_api_url(auth_domain, TENANT_API_SWITCH_PATH))
            .timeout(REFRESH_TIMEOUT)
            .bearer_auth(bearer)
            .json(&serde_json::json!({ "tenantId": tenant_id })),
        "setting the default organization",
    )
    .await?;
    Ok(())
}

/// [`set_default_tenant`] given only the time a refresh grant after it can
/// spare before `deadline` ([`time_for_grant`]), so the grant still has its
/// whole timeout. An error, saying why, when there is no such time or the
/// switch takes longer; otherwise what the switch got.
async fn set_default_tenant_by(
    client: &reqwest::Client,
    auth_domain: &str,
    bearer: &str,
    tenant_id: &str,
    deadline: Instant,
) -> Result<anyhow::Result<()>, String> {
    let spare = time_for_grant(deadline)?;
    tokio::time::timeout(
        spare,
        set_default_tenant(client, auth_domain, bearer, tenant_id),
    )
    .await
    .map_err(|_| {
        format!(
            "setting the default organization to {tenant_id} took longer than the {:?} it had",
            whole_millis(spare)
        )
    })
}

/// Re-mint `entry` for `tenant_id`, one of its user's organizations, by making
/// it the user's default tenant at the issuer ([`set_default_tenant_by`]) and
/// re-running the refresh grant at the token endpoint a refresh would use
/// ([`refresh_route`]). Errors unless the result is for `tenant_id`. `owner` is
/// as for [`refresh_access_token`].
///
/// It ends by `deadline` as a refresh does: the grant is sent only with its
/// whole [`REFRESH_TIMEOUT`] before it, and discovery and the tenant switch
/// share what is left. Unlike a refresh's, a discovery that gets no answer
/// falls back to the conventional token endpoint ([`resolve_oidc_endpoints`]):
/// a user at a login waits on this, who can log in again. So the grant waits
/// on no discovery answer, which gets only a share of what is left
/// ([`DiscoveryFor::Remembering`]), and the switch the rest.
async fn select_tenant(
    entry: &CredentialsEntry,
    tenant_id: &str,
    owner: Option<&Deployment>,
    deadline: Instant,
) -> anyhow::Result<CredentialsEntry> {
    let (auth_domain, client_id) = entry.refresh_target()?;
    if entry.refresh_token.is_empty() {
        return Err(anyhow::anyhow!("no refresh token stored; cannot re-mint"));
    }
    let recorded = entry
        .recorded_token_endpoint(owner)
        .map_err(|why| anyhow::anyhow!("the stored session cannot be refreshed: {why}"))?;
    let client = auth_client();
    let spare = time_for_grant(deadline).map_err(anyhow::Error::msg)?;
    let route = refresh_route(&client, entry, auth_domain, recorded, spare, true).await;
    set_default_tenant_by(
        &client,
        auth_domain,
        &entry.access_token,
        tenant_id,
        deadline,
    )
    .await
    .map_err(anyhow::Error::msg)??;
    let mut refreshed = refresh_with_grant(&client, entry, &route.token_url, client_id).await?;
    if refreshed.tenant_id != tenant_id {
        return Err(anyhow::anyhow!(
            "the issuer minted a token for organization {} instead",
            refreshed.tenant_id
        ));
    }
    route.record(&mut refreshed);
    Ok(refreshed)
}

/// The profile `with_organization`'s `store` files its login under: none for
/// `False`, `None` or no `store`, the default profile for `True`
/// ([`resolve_profile`], as `persist` picks it when given none), and the
/// profile it names otherwise. An error for an empty name, which names no
/// profile.
fn store_profile(store: Option<Either<bool, &str>>) -> anyhow::Result<Option<String>> {
    match store {
        None | Some(Either::Left(false)) => Ok(None),
        Some(Either::Left(true)) => Ok(Some(resolve_profile(None))),
        Some(Either::Right("")) => Err(anyhow::anyhow!(
            "with_organization: store names no profile; pass True to store under the default \
             profile, or a profile's name"
        )),
        Some(Either::Right(profile)) => Ok(Some(profile.to_owned())),
    }
}

/// How long an organization switch that files its login waits for a renewal
/// of the credential filed there to let go of its renewal lock
/// ([`switch_organization`]): as long as a renewal may hold it, which is its
/// [`REFRESH_DEADLINE`] and [`STORE_WRITE_GRACE`], and a second more for its
/// store write. The user is at the terminal, waiting on the login.
const SWITCH_LOCK_WAIT: Duration = REFRESH_DEADLINE
    .saturating_add(STORE_WRITE_GRACE)
    .saturating_add(Duration::from_secs(1));

/// [`select_tenant`] for `with_organization`: filed as `store_as`'s `(store,
/// profile, deployment)` credential when given, under its renewal lock
/// ([`select_tenant_filed`], waiting [`SWITCH_LOCK_WAIT`] for a renewal under
/// way), and otherwise by itself, storing nothing. Without a store write it
/// takes no renewal lock: what the lock protects is the stored login's handoff
/// from this switch to the next renewal, which reads the stored login whether
/// this waits for it or not.
fn switch_organization(
    entry: &CredentialsEntry,
    tenant_id: &str,
    owner: Option<&Deployment>,
    store_as: Option<(&CredentialStore, &str, &str)>,
) -> anyhow::Result<CredentialsEntry> {
    match store_as {
        Some((store, profile, deployment)) => select_tenant_filed(
            store,
            profile,
            deployment,
            entry,
            tenant_id,
            owner,
            SWITCH_LOCK_WAIT,
        ),
        None => block_on(select_tenant(
            entry,
            tenant_id,
            owner,
            Instant::now() + REFRESH_DEADLINE,
        )),
    }
}

/// [`select_tenant`] under the renewal lock ([`lock_renewal_by`]) of the
/// credential `entry` will be filed as: `profile`'s for `deployment` in `store`.
/// While the tenant switch and its grant run, no renewal of that stored
/// credential ([`renew_stored`]) sends a grant or a tenant switch of its own:
/// it would spend the same refresh token when `entry` is the stored
/// credential, and could move the account's default organization between this
/// switch and its grant. Waits up to `lock_wait` for a renewal under way, and
/// sends nothing when one still holds the lock then.
///
/// The credential it mints is stored before the lock is let go
/// ([`file_selected`]), so a renewal that takes the lock next finds it current
/// and sends nothing; the login that asked may store it again. It is stored
/// only over the login it re-mints or one that login replaces, never over
/// another user's or issuer's. The lock is held at most
/// [`REFRESH_DEADLINE`] plus [`STORE_WRITE_GRACE`] after it is taken, and then
/// for the store's write: the deadline bounds [`select_tenant`], and the wait
/// for the store's lock after it gets the grace too, since the user is waiting
/// on this login and a write given up on leaves it unstored. A renewal waits
/// for the renewal lock [`REFRESH_DEADLINE`] from when it asked, so one that
/// was already waiting may give up first, as a renewal still under way
/// ([`RefreshFailure::OutOfTime`]); its next try finds the login stored here.
/// A store whose lock is held past the grace is left for the login to write.
fn select_tenant_filed(
    store: &CredentialStore,
    profile: &str,
    deployment: &str,
    entry: &CredentialsEntry,
    tenant_id: &str,
    owner: Option<&Deployment>,
    lock_wait: Duration,
) -> anyhow::Result<CredentialsEntry> {
    let Some(_renewing) = lock_renewal_by(store, profile, deployment, Instant::now() + lock_wait)
    else {
        return Err(anyhow::anyhow!(
            "the stored session was still being renewed after {lock_wait:?}; try again"
        ));
    };
    let deadline = Instant::now() + REFRESH_DEADLINE;
    let selected = block_on(select_tenant(entry, tenant_id, owner, deadline))?;
    file_selected(
        store,
        profile,
        deployment,
        entry,
        &selected,
        deadline + STORE_WRITE_GRACE,
    );
    Ok(selected)
}

/// Store `selected`, the login an organization switch re-minted from `entry`,
/// as `profile`'s credential for `deployment` in `store`, waiting for the
/// store's lock until `by`. A compare and swap under that lock: it writes only
/// when nothing is stored there, or what is stored is `entry` itself or a login
/// `entry` replaces ([`replaces_stored`]). A credential a task re-mints with
/// `with_organization` under another deployment's name is not written over
/// that deployment's login. What it does not write, and why, is traced.
fn file_selected(
    store: &CredentialStore,
    profile: &str,
    deployment: &str,
    entry: &CredentialsEntry,
    selected: &CredentialsEntry,
    by: Instant,
) {
    let not_stored = |why: &dyn std::fmt::Display| {
        crate::trace!(
            "did not store the login for organization {}: {why}",
            selected.tenant_id
        )
    };
    let Some(_lock) = lock_store_by(store, by) else {
        return not_stored(&"the credential store was still locked");
    };
    let written = credential_in(store, profile, deployment).and_then(|stored| {
        if !replaces_stored(entry, stored.as_ref()) {
            return Ok(false);
        }
        store_credential_in(store, profile, deployment, selected.clone())?;
        Ok(true)
    });
    match written {
        Ok(true) => {}
        Ok(false) => not_stored(&format_args!(
            "{profile}'s credential for {deployment} is another login"
        )),
        Err(e) => not_stored(&format_args!("{e:#}")),
    }
}

/// Whether a login re-minted from `entry` may be stored over `stored`: nothing
/// is stored, `stored` is `entry` (the same refresh token), or `stored` is an
/// earlier login of `entry`'s user with the same issuer and client, which a new
/// login re-minted for an organization replaces before `persist` files it.
fn replaces_stored(entry: &CredentialsEntry, stored: Option<&CredentialsEntry>) -> bool {
    let Some(stored) = stored else {
        return true;
    };
    let same_issuer = match (&stored.auth_domain, &entry.auth_domain) {
        (Some(a), Some(b)) => issuers_match(a, b),
        _ => false,
    };
    stored.refresh_token == entry.refresh_token
        || (same_issuer
            && stored.auth_client_id == entry.auth_client_id
            && !entry.email.is_empty()
            && stored.email == entry.email)
}

/// The refresh token to persist after a refresh: the newly-issued `fresh` one, or
/// the `prior` when the response omitted it. RFC 6749 §6 makes the refresh token
/// optional in a refresh response; a provider that doesn't rotate it leaves the
/// original valid, so dropping it would make the next expiry fail `can_refresh`
/// and force a needless re-login.
fn merged_refresh_token(prior: &str, fresh: &str) -> String {
    if fresh.is_empty() {
        prior.to_string()
    } else {
        fresh.to_string()
    }
}

/// The `aspect auth login` invocation that re-authenticates `deployment`. Aspect
/// Cloud is what a bare `login` targets; anything else needs naming.
pub fn login_hint(deployment: &str) -> String {
    if deployment == ASPECT_CLOUD_DEPLOYMENT_NAME {
        "aspect auth login".to_string()
    } else {
        format!("aspect auth login --deployment {deployment}")
    }
}

/// Shown when a stored session is expired and cannot be silently refreshed.
fn session_expired_message(profile: &str) -> String {
    format!(
        "session expired\n\nRun `{}` to re-authenticate.",
        login_hint(profile)
    )
}

/// Shown when a refresh came back for a different organization than the one the
/// stored session was logged in to and the default could not be set back
/// ([`RefreshFailure::TenantChanged`]). Points at the re-login, and at API tokens
/// as the login that cannot drift: one is bound to its organization when it is
/// created.
fn tenant_changed_message(deployment: &str, was: &str, now: &str) -> String {
    let login = login_hint(deployment);
    format!(
        "could not refresh the login for organization {was}: your account's default \
         organization is now {now}, and setting it back to {was} failed.\n\nRun `{login}` \
         to log in again. An API token is bound to one organization and never needs \
         this: `{login} --with-api-token`, or set {}.",
        api_token_env_var(deployment)
    )
}

/// What to do with a stored credentials entry, decided purely from the entry
/// (no IO). Lets the expiry policy be unit-tested without disk or network.
enum TokenAction {
    /// The token is current; use it as-is.
    Use,
    /// The token is expired but refreshable; mint a new one.
    Refresh,
    /// The token is expired and cannot be refreshed; the caller must error.
    Expired,
}

fn classify_token(entry: &CredentialsEntry) -> TokenAction {
    if !is_expired_jwt(entry) {
        TokenAction::Use
    } else if can_refresh(entry) {
        TokenAction::Refresh
    } else {
        TokenAction::Expired
    }
}

/// Environment variable naming the profile to use when `--profile` is not given.
/// The single selector shared by the `auth` tasks and the Bazel credential helper
/// (which has no way to pass a flag), so one `export ASPECT_AUTH_PROFILE=...`
/// drives both.
pub const PROFILE_ENV: &str = "ASPECT_AUTH_PROFILE";

/// The profile holding a login when none is named.
///
/// Also reserved as a deployment name: it is the word `auth use` and `auth status`
/// use for *which* deployment `--remote` targets, so a deployment actually called
/// `default` would be ambiguous against both this and `aspect auth use default`.
const DEFAULT_PROFILE: &str = "default";

/// Resolve the profile — the identity a credential is filed under. An explicit
/// (non-empty) value wins, then [`PROFILE_ENV`], then [`DEFAULT_PROFILE`]. An empty
/// `explicit` is treated as absent (the `auth` tasks pass `""` when `--profile` is
/// omitted), so it still falls through to the env var.
///
/// This is one of the credential store's two axes and answers *who*; the other is
/// the deployment, which answers *what you are talking to* — see
/// [`login_profile_for`] and [`AllCredentials`].
pub fn resolve_profile(explicit: Option<&str>) -> String {
    let non_empty = |s: String| (!s.is_empty()).then_some(s);
    explicit
        .map(str::to_owned)
        .and_then(non_empty)
        .or_else(|| std::env::var(PROFILE_ENV).ok().and_then(non_empty))
        .unwrap_or_else(|| DEFAULT_PROFILE.to_owned())
}

/// Which configured deployment owns the endpoint `uri`, for the credential helper.
/// `deployment` is `None` when no configured deployment claims the host: the helper
/// emits a credential only when one does, so it self-scopes by the URI Bazel passes
/// — a global `--credential_helper=aspect` never sends a token to an unclaimed
/// (e.g. third-party) host.
pub struct UriProfile {
    pub host: String,
    /// The owning deployment's name, which is also the credential-store key its
    /// login is filed under — see [`login_profile_for`].
    pub deployment: Option<String>,
    /// Whether the owner is the built-in Aspect Cloud entry, so a caller can name
    /// it the way the user knows it rather than by its config name.
    pub builtin: bool,
}

/// Resolve the [`UriProfile`] for a credential-helper request, so a Bazel request
/// for a configured deployment's cache/BES gets *that* deployment's token.
pub fn profile_for_uri(uri: &str) -> anyhow::Result<UriProfile> {
    let host = endpoint_host_str(uri);
    if host.is_empty() {
        return Ok(UriProfile {
            host,
            deployment: None,
            builtin: false,
        });
    }
    let deployments = load_deployments()?;
    let owner = deployment_for_host(&deployments, &host);
    Ok(UriProfile {
        host,
        deployment: owner.map(login_profile_for),
        builtin: owner.is_some_and(|d| d.builtin),
    })
}

/// Resolve the current access token (JWT) for `deployment` as `profile` — the
/// identity, already resolved via [`resolve_profile`].
///
/// `deployment`'s API token (see [`api_token_env_var`]) takes precedence over a
/// stored credential, and is exchanged against that deployment's own issuer. It is
/// an identity in its own right, so it applies whichever profile is selected.
///
/// Auto-refreshes an expired-but-refreshable token, persisting the refresh against
/// this profile's entry for this deployment alone. Returns `None` when the profile
/// holds no credential for the deployment, and errors when the stored token is
/// expired and cannot be refreshed, or when the refresh came back for a different
/// organization ([`RefreshFailure`]): it never returns a known-expired token, so a
/// consumer (e.g. the credential helper) does not emit one a server will 401, and
/// never one minted for an organization the user did not log in to.
/// Requires a Tokio runtime (the refresh path blocks on async HTTP).
pub fn resolve_access_token(profile: &str, deployment: &str) -> anyhow::Result<Option<String>> {
    if let Some(entry) = credentials_from_api_token_env(deployment)? {
        return Ok(Some(entry.access_token));
    }
    let Some(entry) = load_credential(profile, deployment)? else {
        return Ok(None);
    };
    match classify_token(&entry) {
        TokenAction::Use => Ok(Some(entry.access_token)),
        TokenAction::Expired => Err(anyhow::anyhow!(session_expired_message(deployment))),
        TokenAction::Refresh => {
            let renewed = renew_stored(
                &CredentialStore::resolve()?,
                profile,
                deployment,
                |e, deadline, save| refresh_filed(e, deployment, deadline, save),
            )?;
            match renewed {
                None => Ok(None),
                Some(Ok(fresh)) => Ok(Some(fresh.access_token)),
                Some(Err(failure)) => Err(anyhow::anyhow!(failure.message(deployment))),
            }
        }
    }
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative, Clone)]
#[display("<AuthCredentials>")]
pub struct AuthCredentials {
    pub email: String,
    pub name: String,
    pub tenant_id: String,
    pub access_token: String,
    pub token_status: String,
    // Internal fields preserved for persist()
    pub(crate) refresh_token: String,
    pub(crate) auth_domain: Option<String>,
    pub(crate) auth_client_id: Option<String>,
    pub(crate) prefer_id_token: bool,
    pub(crate) issuer_kind: IssuerKind,
    pub(crate) auth_token_endpoint: Option<String>,
    pub(crate) issuer_token_endpoint: Option<String>,
}

starlark_simple_value!(AuthCredentials);

#[starlark_value(type = "aspect.AuthCredentials")]
impl<'v> values::StarlarkValue<'v> for AuthCredentials {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("auth_credentials_methods", auth_credentials_methods);
        Some(RES.methods())
    }
}

/// Body of a `#[starlark(attribute)]` string getter: downcast `this` to `$ty` and
/// clone its `$field`. The `#[starlark(attribute)] fn …` wrapper stays visible to
/// the `#[starlark_module]` macro; only the copy-pasted body is deduped.
macro_rules! attr_str {
    ($this:expr, $ty:ty, $field:ident) => {
        Ok($this
            .downcast_ref_err::<$ty>()
            .into_anyhow_result()?
            .$field
            .clone())
    };
}

/// Body of a `#[starlark(attribute)]` bool getter (copies rather than clones).
macro_rules! attr_bool {
    ($this:expr, $ty:ty, $field:ident) => {
        Ok($this.downcast_ref_err::<$ty>().into_anyhow_result()?.$field)
    };
}

#[starlark_module]
fn auth_credentials_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn email<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, AuthCredentials, email)
    }

    #[starlark(attribute)]
    fn name<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, AuthCredentials, name)
    }

    #[starlark(attribute)]
    fn tenant_id<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, AuthCredentials, tenant_id)
    }

    #[starlark(attribute)]
    fn access_token<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, AuthCredentials, access_token)
    }

    /// The organizations this login's user belongs to ([`list_organizations`]),
    /// for the login task to offer a choice when there is more than one. Empty
    /// for an issuer without the tenant API.
    fn organizations<'v>(
        this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let creds = this
            .downcast_ref_err::<AuthCredentials>()
            .into_anyhow_result()?;
        let orgs = block_on(list_organizations(&creds.to_entry()));
        Ok(heap.alloc(orgs))
    }

    /// This login re-minted for organization `org`, named by display name
    /// (case-insensitive) or tenant id ([`find_organization`]). Returns the same
    /// credential when `org` is already the one it is minted for; otherwise `org`
    /// becomes the user's default organization at the issuer to get it
    /// ([`select_tenant`]), which the caller can tell from the changed
    /// `tenant_id`. Ends the task with a message when `org` names none of the
    /// user's organizations or the issuer will not mint for it.
    ///
    /// `deployment` names the deployment this login is for, as `login` and
    /// `persist` take it (omitted means Aspect Cloud); a token endpoint the
    /// credential records must be that deployment's.
    ///
    /// `store`, for a login that will `persist` what this returns, also files
    /// it as the deployment's credential: `True` under the default profile (as
    /// `persist` picks it when given none), or a profile's name to file it
    /// under that one ([`store_profile`]). It is filed over that login or an
    /// earlier login of the same user only ([`file_selected`]). The switch then
    /// runs under that credential's renewal lock, waiting for a renewal under
    /// way as long as one may hold it ([`SWITCH_LOCK_WAIT`]), and files before
    /// it lets go, so a credential helper that renews next finds it
    /// ([`switch_organization`]). `False` or `None`, the default, stores
    /// nothing and takes no lock.
    fn with_organization<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] org: &str,
        #[starlark(require = named, default = NoneOr::None)] deployment: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] store: NoneOr<Either<bool, &str>>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let creds = this
            .downcast_ref_err::<AuthCredentials>()
            .into_anyhow_result()?;
        let profile = store_profile(store.into_option())?;
        let entry = creds.to_entry();
        let orgs = block_on(list_organizations(&entry));
        let chosen = find_organization(&orgs, org)
            .ok_or_else(|| TaskExit::error(unknown_organization_message(org, &orgs)))?;
        if chosen.id == entry.tenant_id {
            return Ok(heap.alloc(creds.clone()));
        }
        let deployment = deployment.into_option();
        let filed = if profile.is_some() || entry.auth_token_endpoint.is_some() {
            Some(select_aspect_cloud_or_deployment(
                &load_deployments()?,
                deployment.as_deref(),
            )?)
        } else {
            None
        };
        let owner = filed
            .as_ref()
            .filter(|_| entry.auth_token_endpoint.is_some());
        let store_as = match (&filed, profile) {
            (Some(filed), Some(profile)) => {
                Some((CredentialStore::resolve()?, profile, filed.name.clone()))
            }
            _ => None,
        };
        let selected = switch_organization(
            &entry,
            &chosen.id,
            owner,
            store_as
                .as_ref()
                .map(|(store, profile, deployment)| (store, profile.as_str(), deployment.as_str())),
        )
        .map_err(|e| {
            TaskExit::error(format!(
                "could not log in to organization {} ({}): {e}",
                chosen.name, chosen.id
            ))
        })?;
        Ok(heap.alloc(AuthCredentials::from_entry(&selected)))
    }

    #[starlark(attribute)]
    fn token_status<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, AuthCredentials, token_status)
    }
}

impl AuthCredentials {
    fn from_entry(entry: &CredentialsEntry) -> Self {
        let claims = decode_jwt_claims(&entry.access_token).ok();
        let exp = claims.as_ref().and_then(|c| c.exp);
        AuthCredentials {
            email: entry.email.clone(),
            name: entry.name.clone(),
            tenant_id: entry.tenant_id.clone(),
            access_token: entry.access_token.clone(),
            token_status: format_token_status(exp),
            refresh_token: entry.refresh_token.clone(),
            auth_domain: entry.auth_domain.clone(),
            auth_client_id: entry.auth_client_id.clone(),
            prefer_id_token: entry.prefer_id_token,
            issuer_kind: entry.issuer_kind,
            auth_token_endpoint: entry.auth_token_endpoint.clone(),
            issuer_token_endpoint: entry.issuer_token_endpoint.clone(),
        }
    }

    fn to_entry(&self) -> CredentialsEntry {
        CredentialsEntry {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            email: self.email.clone(),
            name: self.name.clone(),
            tenant_id: self.tenant_id.clone(),
            auth_domain: self.auth_domain.clone(),
            auth_client_id: self.auth_client_id.clone(),
            prefer_id_token: self.prefer_id_token,
            issuer_kind: self.issuer_kind,
            auth_token_endpoint: self.auth_token_endpoint.clone(),
            issuer_token_endpoint: self.issuer_token_endpoint.clone(),
        }
    }
}

/// One organization (a tenant at the issuer) the logged-in user belongs to, as
/// `AuthCredentials.organizations()` lists them for the login task's choice.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative, Clone)]
#[display("<aspect.Organization>")]
pub struct Organization {
    pub id: String,
    pub name: String,
}

impl Organization {
    /// `id` stands in for an empty `name`, so every organization has something
    /// to show.
    fn named(id: String, name: String) -> Self {
        let name = if name.is_empty() { id.clone() } else { name };
        Organization { id, name }
    }
}

starlark_simple_value!(Organization);

#[starlark_value(type = "aspect.Organization")]
impl<'v> values::StarlarkValue<'v> for Organization {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("organization_methods", organization_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn organization_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn id<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, Organization, id)
    }

    #[starlark(attribute)]
    fn name<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, Organization, name)
    }
}

/// The organizations `entry`'s user belongs to, for a credential from an issuer
/// with the tenant API; empty for any other issuer, whose tokens carry no
/// organization membership the CLI understands.
///
/// Names come from the tenant API's tenants endpoint. When that call fails or answers
/// with nothing, the list falls back to the bearer's `tenantIds` claim with each
/// id standing in for its name, so the choice stays possible.
async fn list_organizations(entry: &CredentialsEntry) -> Vec<Organization> {
    if entry.issuer_kind != IssuerKind::TenantApi {
        return Vec::new();
    }
    let orgs = match entry.auth_domain.as_deref() {
        Some(domain) => fetch_tenants(domain, &entry.access_token)
            .await
            .unwrap_or_else(|e| {
                crate::trace!("falling back to the token's tenantIds claim: {e:#}");
                Vec::new()
            }),
        None => Vec::new(),
    };
    if orgs.is_empty() {
        return entry
            .tenant_ids()
            .into_iter()
            .map(|id| Organization::named(id.clone(), id))
            .collect();
    }
    orgs
}

/// Every tenant the bearer's user belongs to, from the tenant API's tenants
/// endpoint, within [`DISCOVERY_TIMEOUT`].
async fn fetch_tenants(auth_domain: &str, bearer: &str) -> anyhow::Result<Vec<Organization>> {
    #[derive(Deserialize)]
    struct Tenant {
        #[serde(rename = "tenantId")]
        tenant_id: String,
        #[serde(default)]
        name: String,
    }
    #[derive(Deserialize)]
    struct Tenants {
        #[serde(default)]
        tenants: Vec<Tenant>,
    }
    let tenants: Tenants = send_json(
        auth_client()
            .get(tenant_api_url(auth_domain, TENANT_API_TENANTS_PATH))
            .timeout(DISCOVERY_TIMEOUT)
            .bearer_auth(bearer),
        "listing organizations",
    )
    .await?;
    Ok(tenants
        .tenants
        .into_iter()
        .map(|t| Organization::named(t.tenant_id, t.name))
        .collect())
}

/// The organization `wanted` names: by id exactly, else by display name ignoring
/// case. `None` when nothing matches, or when two organizations share the name.
fn find_organization<'a>(orgs: &'a [Organization], wanted: &str) -> Option<&'a Organization> {
    let wanted = wanted.trim();
    if let Some(by_id) = orgs.iter().find(|o| o.id == wanted) {
        return Some(by_id);
    }
    let mut by_name = orgs.iter().filter(|o| o.name.eq_ignore_ascii_case(wanted));
    let first = by_name.next();
    if by_name.next().is_some() {
        return None;
    }
    first
}

/// The refusal for an `--org` that names none, or more than one, of `orgs`.
fn unknown_organization_message(wanted: &str, orgs: &[Organization]) -> String {
    if orgs.is_empty() {
        return format!(
            "'{wanted}' cannot be selected: this login's issuer reports no organizations to choose from."
        );
    }
    let choices = orgs
        .iter()
        .map(|o| format!("{} ({})", o.name, o.id))
        .collect::<Vec<_>>()
        .join(", ");
    format!("'{wanted}' does not name exactly one of your organizations. Choose one of: {choices}")
}

/// Which browser login a pending [`AuthSession`] runs when `wait()`ed.
struct AuthSessionInner {
    listener: Option<TcpListener>,
    code_verifier: String,
    redirect_uri: String,
    env: AuthEnv,
    /// The `state` nonce this login generated, echoed back by the relay page and
    /// validated verbatim on the callback — the CSRF guard. Every login relays, so
    /// there is always one; see [`login_state`] for the port suffix the relay
    /// reads.
    expected_state: String,
    /// Whether this login's bearer is the OIDC `id_token` rather than the
    /// `access_token`. A property of what the credential will be *sent to*, not of
    /// how the browser came back: a deployment's cache/BES edges validate the
    /// id_token, while Aspect Cloud addresses an API that validates the
    /// access_token — and both may reach the IdP through the same relay.
    prefer_id_token: bool,
    /// Whether this is an Aspect Cloud login, whose OAuth client is Aspect's
    /// rather than the deployment's.
    aspect_cloud: bool,
    /// What the issuer offers beyond OAuth, as the discovery response identified
    /// it when the authorize URL was built; recorded on the credential.
    issuer_kind: IssuerKind,
}

impl AuthSessionInner {
    /// With `require_state = false`, an omitted state is allowed but a supplied one
    /// is still validated.
    ///
    /// Returns the credential for this session's bearer — the `id_token` for a
    /// self-hosted deployment, the `access_token` for Aspect Cloud, per
    /// `prefer_id_token`. One grant, one credential.
    async fn complete(
        self,
        code: String,
        state: Option<String>,
        require_state: bool,
    ) -> anyhow::Result<CredentialsEntry> {
        if !callback_state_matches(&self.expected_state, state.as_deref(), require_state) {
            return Err(anyhow::anyhow!("callback state did not match"));
        }
        let client = auth_client();
        let endpoints = resolve_oidc_endpoints(&client, &self.env.domain, DISCOVERY_TIMEOUT).await;
        let token_resp = exchange_code(
            &client,
            self.env.login_token_endpoint().unwrap_or(&endpoints.token),
            &self.env.client_id,
            &self.redirect_uri,
            &code,
            &self.code_verifier,
        )
        .await?;
        let refresh_token = token_resp.refresh_token.clone();
        // Recorded so refresh keeps minting the same kind rather than downgrading
        // to whatever the grant happens to return.
        let prefer_id_token = self.prefer_id_token;
        let mut entry = CredentialsEntry::from_bearer(
            token_resp.bearer(prefer_id_token)?,
            refresh_token,
            Some(self.env.domain.clone()),
            Some(self.env.client_id.clone()),
            prefer_id_token,
            // Two looks at the issuer, when the authorize URL was built and now,
            // so one discovery request failing does not record a plain OIDC
            // credential for an issuer with the tenant API.
            self.issuer_kind.or(endpoints.issuer_kind),
        )?;
        // The refresh token goes back to where it came from.
        entry.auth_token_endpoint = self.env.login_token_endpoint().map(str::to_string);
        entry.issuer_token_endpoint = endpoints.discovered.then_some(endpoints.token);
        Ok(entry)
    }
}

fn callback_state_matches(expected: &str, actual: Option<&str>, require_state: bool) -> bool {
    actual.map_or(!require_state, |actual| actual == expected)
}

fn parse_pasted_callback(pasted: &str) -> anyhow::Result<(String, Option<String>)> {
    let pasted = pasted.trim();
    if pasted.is_empty() {
        return Err(anyhow::anyhow!("no authorization code entered"));
    }
    if pasted.starts_with("http://") || pasted.starts_with("https://") {
        parse_callback_response(pasted)
    } else {
        Ok((pasted.to_string(), None))
    }
}

/// Complete `session` from `pasted` callback input, or else from the callback
/// its listener receives.
///
/// A login that fails at the issuer or the callback ends the task through
/// [`login_failure`], without a traceback. A session that cannot be completed
/// at all (already consumed, or pasted-less with no listener) is a bug in the
/// caller and stays an ordinary error.
fn finish_auth_session(
    session: &AuthSession,
    pasted: Option<&str>,
) -> anyhow::Result<AuthCredentials> {
    let mut guard = session
        .inner
        .lock()
        .map_err(|_| anyhow::anyhow!("auth session already consumed or poisoned"))?;
    let mut inner = guard
        .take()
        .ok_or_else(|| anyhow::anyhow!("auth session already consumed"))?;
    drop(guard);
    let target = LoginTarget {
        client_id: inner.env.client_id.clone(),
        aspect_cloud: inner.aspect_cloud,
    };
    let entry = if let Some(pasted) = pasted {
        parse_pasted_callback(pasted)
            .and_then(|(code, state)| block_on(inner.complete(code, state, false)))
    } else {
        let listener = inner
            .listener
            .take()
            .ok_or_else(|| anyhow::anyhow!("no listener in auth session"))?;
        block_on(async move {
            let (code, state) = accept_callback(listener).await?;
            inner.complete(code, state, true).await
        })
    }
    .map_err(|err| {
        let hint = oauth_error_code(&err).and_then(|code| oauth_error_hint(&code, &target));
        login_failure(&err, hint)
    })?;
    Ok(AuthCredentials::from_entry(&entry))
}

/// `err`, a failed login, as the [`TaskExit`] that reports it: one
/// `login failed: …` line, then `hint` when there is something to do about it.
fn login_failure(err: &anyhow::Error, hint: Option<String>) -> anyhow::Error {
    let mut message = format!("login failed: {err:#}");
    if let Some(hint) = hint {
        message.push_str("\n\n");
        message.push_str(&hint);
    }
    TaskExit::error(message).into()
}

/// The OAuth error code an issuer refused a login with: from the token
/// endpoint's error body, or the authorize redirect's `error` param.
fn oauth_error_code(err: &anyhow::Error) -> Option<String> {
    err.downcast_ref::<HttpRefusal>()
        .and_then(HttpRefusal::oauth_error)
        .or_else(|| {
            err.downcast_ref::<AuthorizeRefusal>()
                .map(|r| r.error.clone())
        })
}

/// Whose OAuth client a browser login uses, which decides who can fix a
/// refused client.
struct LoginTarget {
    client_id: String,
    aspect_cloud: bool,
}

/// What a user can do about the OAuth `code` an issuer refused a browser
/// login with, for the codes that have a remedy.
fn oauth_error_hint(code: &str, target: &LoginTarget) -> Option<String> {
    let client_id = &target.client_id;
    Some(match code {
        "invalid_client" if target.aspect_cloud => format!(
            "Aspect Cloud rejected the CLI's client ID {client_id:?}. This is a problem on \
             Aspect's side; please report it to Aspect support."
        ),
        "invalid_client" => format!(
            "The issuer does not accept client ID {client_id:?}. It must be registered as a \
             public client that allows PKCE without a client secret."
        ),
        "invalid_grant" => {
            "The authorization code expired or was already used. Run the login again.".to_owned()
        }
        "access_denied" => "The login was declined in the browser.".to_owned(),
        _ => return None,
    })
}

/// What a user can do about an API token the exchange refused.
fn api_token_hint(err: &anyhow::Error) -> Option<String> {
    let refusal = err.downcast_ref::<HttpRefusal>()?;
    matches!(refusal.status.as_u16(), 401 | 403).then(|| {
        "The API token was rejected. Check that it has not been revoked or expired, and that \
         it was issued for this deployment."
            .to_owned()
    })
}

#[derive(Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<AuthSession>")]
pub struct AuthSession {
    pub url: String,
    #[allocative(skip)]
    inner: Mutex<Option<AuthSessionInner>>,
}

impl std::fmt::Debug for AuthSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthSession")
            .field("url", &self.url)
            .finish()
    }
}

starlark_simple_value!(AuthSession);

#[starlark_value(type = "aspect.AuthSession")]
impl<'v> values::StarlarkValue<'v> for AuthSession {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("auth_session_methods", auth_session_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn auth_session_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn url<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, AuthSession, url)
    }

    fn open_browser<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let session = this
            .downcast_ref_err::<AuthSession>()
            .into_anyhow_result()?;
        Ok(open_url_in_browser(&session.url))
    }

    /// Complete from pasted input when supplied; otherwise wait on the listener.
    ///
    /// A login the issuer refuses, or whose callback is unusable, ends the task
    /// with `login failed: …` and no traceback.
    fn finish<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] pasted: Option<&str>,
    ) -> anyhow::Result<AuthCredentials> {
        let session = this
            .downcast_ref_err::<AuthSession>()
            .into_anyhow_result()?;
        finish_auth_session(session, pasted)
    }
}

/// One authorization server advertised by a deployment's discovery document,
/// exposed to the `configure` task so it can present the choice when more than one
/// is offered. `scopes` are informational for the task; the recorded deployment
/// carries them once an issuer is chosen.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative, Clone)]
#[display("<aspect.AuthServerInfo>")]
pub struct AuthServerInfo {
    pub issuer: String,
    pub client_id: String,
    pub scopes: Vec<String>,
}

starlark_simple_value!(AuthServerInfo);

#[starlark_value(type = "aspect.AuthServerInfo")]
impl<'v> values::StarlarkValue<'v> for AuthServerInfo {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("auth_server_info_methods", auth_server_info_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn auth_server_info_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn issuer<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, AuthServerInfo, issuer)
    }

    #[starlark(attribute)]
    fn client_id<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, AuthServerInfo, client_id)
    }

    #[starlark(attribute)]
    fn scopes<'v>(
        this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let scopes = this
            .downcast_ref_err::<AuthServerInfo>()
            .into_anyhow_result()?
            .scopes
            .clone();
        Ok(heap.alloc(scopes))
    }
}

/// The outcome of `ctx.aspect.auth.configure(host, issuer = ...)`, exposed to the
/// `configure` task so it can report what happened and decide whether to run login.
///
/// `status` distinguishes the outcomes; the two `auth_servers`-bearing statuses
/// record nothing (the task resolves the choice and re-invokes):
///   - `"ok"` — recorded; the other fields are populated.
///   - `"unreachable"` — a transport error; `reason` carries a terse description
///     and the host may still be a real deployment.
///   - `"not_a_deployment"` — reached the host, but it isn't an Aspect Workflows
///     endpoint.
///   - `"no_build_endpoints"` — the host would be recorded as Aspect Cloud but
///     advertises no cache, BES or executor.
///   - `"needs_issuer"` — the deployment advertised more than one authorization
///     server and no `issuer` was given; `auth_servers` lists the choices to
///     prompt from.
///   - `"issuer_not_advertised"` — the given `issuer` matches none of the
///     advertised servers; `auth_servers` lists the valid choices.
///
/// `can_login` is true when the recorded deployment has an issuer + client_id.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative, Clone)]
#[display("<aspect.DeploymentInfo>")]
pub struct DeploymentInfo {
    pub status: String,
    pub reason: String,
    pub name: String,
    pub can_login: bool,
    pub is_default: bool,
    pub hosts: Vec<String>,
    /// The advertised authorization servers, populated for `"needs_issuer"` and
    /// `"issuer_not_advertised"` so the task can prompt from — or list — the valid
    /// choices.
    pub auth_servers: Vec<AuthServerInfo>,
}

starlark_simple_value!(DeploymentInfo);

#[starlark_value(type = "aspect.DeploymentInfo")]
impl<'v> values::StarlarkValue<'v> for DeploymentInfo {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("deployment_info_methods", deployment_info_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn deployment_info_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn status<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentInfo, status)
    }

    #[starlark(attribute)]
    fn reason<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentInfo, reason)
    }

    #[starlark(attribute)]
    fn name<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentInfo, name)
    }

    #[starlark(attribute)]
    fn can_login<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        attr_bool!(this, DeploymentInfo, can_login)
    }

    #[starlark(attribute)]
    fn is_default<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        attr_bool!(this, DeploymentInfo, is_default)
    }

    #[starlark(attribute)]
    fn hosts<'v>(
        this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let hosts = this
            .downcast_ref_err::<DeploymentInfo>()
            .into_anyhow_result()?
            .hosts
            .clone();
        Ok(heap.alloc(hosts))
    }

    #[starlark(attribute)]
    fn auth_servers<'v>(
        this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let servers = this
            .downcast_ref_err::<DeploymentInfo>()
            .into_anyhow_result()?
            .auth_servers
            .clone();
        Ok(heap.alloc(servers))
    }
}

/// One row of `ctx.aspect.auth.list()`: a configured deployment (or the built-in
/// Aspect seed) with everything the `auth status` task renders — whether it is the
/// current default, the stored credential's status/identity, the OAuth issuer,
/// and the advertised endpoints. Fields tied to a credential (`email`, `name`,
/// `status`) are empty when the deployment is logged out.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative, Clone)]
#[display("<aspect.DeploymentSummary>")]
pub struct DeploymentSummary {
    pub name: String,
    pub default: bool,
    pub logged_in: bool,
    pub builtin: bool,
    /// Identity on the stored credential (empty when logged out).
    pub email: String,
    pub display_name: String,
    /// Human-readable token expiry (e.g. "expires in 2h 14m"), empty when logged out.
    pub status: String,
    /// The deployment's OAuth issuer host (empty for a deployment with no issuer).
    pub issuer: String,
    /// Advertised endpoints (bare hosts), empty when not advertised.
    pub cache: String,
    pub bes: String,
    pub exec: String,
    /// Advertised build-result viewer (a full URL, not a host), empty when the
    /// deployment serves no web UI.
    pub results_url: String,
    /// The environment variable holding this deployment's API token — reported so
    /// nobody has to work out the name from the deployment's own (see
    /// [`api_token_env_var`]).
    pub api_token_env: String,
    /// Why the token endpoint the deployment recorded will not be used, so the
    /// login will refuse to run ([`vetted_token_endpoint`]); empty when it
    /// recorded none or a usable one. `configure` reports it when it records one.
    pub token_endpoint_problem: String,
}

starlark_simple_value!(DeploymentSummary);

#[starlark_value(type = "aspect.DeploymentSummary")]
impl<'v> values::StarlarkValue<'v> for DeploymentSummary {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("deployment_summary_methods", deployment_summary_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn deployment_summary_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn name<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, name)
    }

    #[starlark(attribute)]
    fn default<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        attr_bool!(this, DeploymentSummary, default)
    }

    #[starlark(attribute)]
    fn logged_in<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        attr_bool!(this, DeploymentSummary, logged_in)
    }

    #[starlark(attribute)]
    fn builtin<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        attr_bool!(this, DeploymentSummary, builtin)
    }

    #[starlark(attribute)]
    fn email<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, email)
    }

    #[starlark(attribute)]
    fn display_name<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, display_name)
    }

    #[starlark(attribute)]
    fn status<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, status)
    }

    #[starlark(attribute)]
    fn issuer<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, issuer)
    }

    #[starlark(attribute)]
    fn api_token_env<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, api_token_env)
    }

    #[starlark(attribute)]
    fn cache<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, cache)
    }

    #[starlark(attribute)]
    fn bes<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, bes)
    }

    #[starlark(attribute)]
    fn exec<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, exec)
    }

    #[starlark(attribute)]
    fn results_url<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, results_url)
    }

    #[starlark(attribute)]
    fn token_endpoint_problem<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentSummary, token_endpoint_problem)
    }
}

/// Everything [`summarize_deployment`] needs, read once: the configured
/// deployments, the selected profile's credentials, and whether any configured
/// deployment claims the default (which decides whether Aspect Cloud shows as it).
///
/// The credentials are the selected profile's alone — a login held by another
/// identity is not one this shell can use, so reporting it as logged in would be a
/// lie. Where not `required`, a Keychain no one can let the CLI into reads as no
/// credentials ([`best_effort`]).
fn summary_inputs(required: bool) -> anyhow::Result<(Vec<Deployment>, ProfileCredentials, bool)> {
    let deployments = load_deployments()?;
    let creds = best_effort(
        load_profile_credentials(&resolve_profile(None)),
        required,
        ProfileCredentials::default,
    )?;
    let any_default = any_configured_default(&deployments);
    Ok((deployments, creds, any_default))
}

/// Build the summaries for `ctx.aspect.auth.list()`: the built-in Aspect Cloud entry
/// (`builtin`) plus every configured deployment, each tagged with whether it is
/// the default and whether a credential is stored under its profile. The account
/// is always included (the `auth status` task renders it in its own section, logged
/// in or not); when no configured deployment is the default, Aspect Cloud is the
/// effective default (matching [`select_deployment`]).
fn list_deployment_summaries(required: bool) -> anyhow::Result<Vec<DeploymentSummary>> {
    let (deployments, creds, any_default) = summary_inputs(required)?;
    // Reported here rather than at load: `auth status` is where a user is looking
    // at their deployments, so it is where a clash between two of them is
    // actionable.
    for (var, names) in api_token_env_collisions(&deployments) {
        tracing::warn!(
            "deployments {} share the API-token variable {var}; rename one so each \
             has its own",
            names.join(", ")
        );
    }
    Ok(deployments
        .iter()
        .map(|d| summarize_deployment(d, &creds, any_default))
        .collect())
}

/// Build the [`DeploymentSummary`] for one deployment: default-marking (the seed
/// is default only when nothing configured claims it), logged-in status, the
/// credential-derived identity/expiry, the issuer host, and the endpoints.
fn summarize_deployment(
    d: &Deployment,
    creds: &HashMap<String, CredentialsEntry>,
    any_configured_default: bool,
) -> DeploymentSummary {
    let builtin = d.builtin;
    let entry = creds.get(&login_profile_for(d));
    let default = effective_default(d, any_configured_default);
    // Identity + expiry come from the stored credential (when present).
    let (email, display_name, status) = match entry {
        Some(e) => {
            let exp = decode_jwt_claims(&e.access_token).ok().and_then(|c| c.exp);
            (e.email.clone(), e.name.clone(), format_token_status(exp))
        }
        None => (String::new(), String::new(), String::new()),
    };
    DeploymentSummary {
        name: d.name.clone(),
        default,
        logged_in: entry.is_some(),
        builtin,
        email,
        display_name,
        status,
        api_token_env: api_token_env_var(&d.name),
        issuer: d
            .issuer
            .as_deref()
            .map(endpoint_host_str)
            .unwrap_or_default(),
        cache: d.endpoints.cache.clone(),
        bes: d.endpoints.bes.clone(),
        exec: d.endpoints.exec.clone(),
        results_url: d.endpoints.results_url.clone(),
        token_endpoint_problem: vetted_token_endpoint(d).err().unwrap_or_default(),
    }
}

/// The [`DeploymentSummary`] for the deployment named `name`, or `None` when no
/// such deployment is configured. Used by `configure` to render the recorded
/// deployment with the same detail as `list`.
fn one_deployment_summary(name: &str, required: bool) -> anyhow::Result<Option<DeploymentSummary>> {
    let (deployments, creds, any_default) = summary_inputs(required)?;
    Ok(deployments
        .iter()
        .find(|d| d.name == name)
        .map(|d| summarize_deployment(d, &creds, any_default)))
}

/// A deployment as Bazel sees it, for `ctx.aspect.auth.deployment_endpoints(name)`
/// and `ctx.aspect.auth.deployments()`: `cache` (→ --remote_cache), `bes` (→ the
/// CLI BES sink / --bes_backend), and `exec` (→ --remote_executor). Each is a bare
/// host, or "" when the deployment doesn't advertise/serve that capability.
/// `name` is the resolved deployment name. Consumed by bazel-spawning tasks'
/// `--remote` to auto-wire the flags, and by `aspect ci bazelrc` to write them.
///
/// `results_url` is a full URL rather than a host — the build-result viewer
/// (→ --bes_results_url), "" when the deployment advertises no web UI.
///
/// Built from the deployment config alone, never from the credential store, so
/// it is available where no keyring or login exists (a CI runner writing an rc).
/// `default` follows [`DeploymentSummary`]: the built-in entry is default only
/// when no configured deployment claims it. `api_token_env` names the variable
/// whose token authenticates the deployment unattended.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative, Clone)]
#[display("<aspect.DeploymentEndpoints>")]
pub struct DeploymentEndpoints {
    pub name: String,
    pub builtin: bool,
    pub default: bool,
    pub cache: String,
    pub bes: String,
    pub exec: String,
    pub results_url: String,
    pub api_token_env: String,
}

impl DeploymentEndpoints {
    fn of(d: &Deployment, any_configured_default: bool) -> Self {
        Self {
            name: d.name.clone(),
            builtin: d.builtin,
            default: effective_default(d, any_configured_default),
            cache: d.endpoints.cache.clone(),
            bes: d.endpoints.bes.clone(),
            exec: d.endpoints.exec.clone(),
            results_url: d.endpoints.results_url.clone(),
            api_token_env: api_token_env_var(&d.name),
        }
    }
}

/// Whether any configured (non-built-in) deployment is marked default, which
/// demotes the built-in Aspect Cloud entry from default.
fn any_configured_default(deployments: &[Deployment]) -> bool {
    deployments.iter().any(|d| d.default && !d.builtin)
}

/// Whether `d` is the deployment `--remote` targets by default: a configured
/// deployment by its own flag, the built-in entry only when no configured one
/// claims it.
fn effective_default(d: &Deployment, any_configured_default: bool) -> bool {
    if d.builtin {
        !any_configured_default
    } else {
        d.default
    }
}

starlark_simple_value!(DeploymentEndpoints);

#[starlark_value(type = "aspect.DeploymentEndpoints")]
impl<'v> values::StarlarkValue<'v> for DeploymentEndpoints {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("deployment_endpoints_methods", deployment_endpoints_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn deployment_endpoints_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn name<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentEndpoints, name)
    }

    #[starlark(attribute)]
    fn builtin<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        attr_bool!(this, DeploymentEndpoints, builtin)
    }

    #[starlark(attribute)]
    fn default<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        attr_bool!(this, DeploymentEndpoints, default)
    }

    #[starlark(attribute)]
    fn api_token_env<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentEndpoints, api_token_env)
    }

    #[starlark(attribute)]
    fn cache<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentEndpoints, cache)
    }

    #[starlark(attribute)]
    fn bes<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentEndpoints, bes)
    }

    #[starlark(attribute)]
    fn exec<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentEndpoints, exec)
    }

    #[starlark(attribute)]
    fn results_url<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, DeploymentEndpoints, results_url)
    }
}

/// One ignored `config.json` deployment, for the `auth status` warning: the
/// reserved `name` it claimed, the `path` that declares it, and whether that path
/// is the user's config (so the task knows whether `auth remove` can fix it).
#[derive(Debug, Display, Clone, PartialEq, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<aspect.ShadowedDeployment>")]
pub struct ShadowedDeployment {
    pub name: String,
    pub path: String,
    pub user_config: bool,
}

starlark_simple_value!(ShadowedDeployment);

#[starlark_value(type = "aspect.ShadowedDeployment")]
impl<'v> values::StarlarkValue<'v> for ShadowedDeployment {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("shadowed_deployment_methods", shadowed_deployment_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn shadowed_deployment_methods(registry: &mut MethodsBuilder) {
    #[starlark(attribute)]
    fn name<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, ShadowedDeployment, name)
    }

    #[starlark(attribute)]
    fn path<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        attr_str!(this, ShadowedDeployment, path)
    }

    #[starlark(attribute)]
    fn user_config<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        attr_bool!(this, ShadowedDeployment, user_config)
    }
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<aspect.Auth>")]
pub struct Auth {}

starlark_simple_value!(Auth);

#[starlark_value(type = "aspect.Auth")]
impl<'v> values::StarlarkValue<'v> for Auth {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("auth_methods", auth_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn auth_methods(registry: &mut MethodsBuilder) {
    /// Aspect Cloud's API base. Pair it with a credential for
    /// [`Self::aspect_cloud_deployment`]: the routes served here accept only
    /// Aspect Cloud's own tokens.
    #[starlark(attribute)]
    fn aspect_cloud_api_url<'v>(
        #[allow(unused)] this: values::Value<'v>,
    ) -> anyhow::Result<String> {
        resolve_aspect_cloud_api_url()
    }

    /// Aspect Cloud's deployment name, for addressing its credential explicitly
    /// rather than taking whichever deployment happens to be default.
    #[starlark(attribute)]
    fn aspect_cloud_deployment<'v>(
        #[allow(unused)] this: values::Value<'v>,
    ) -> anyhow::Result<String> {
        Ok(ASPECT_CLOUD_DEPLOYMENT_NAME.to_string())
    }

    /// The API base of `deployment` (or the default one), for a route a deployment
    /// serves itself. Errors when it advertises no API.
    fn deployment_api_url<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] deployment: NoneOr<String>,
    ) -> anyhow::Result<String> {
        resolve_deployment_api_url(deployment.into_option().as_deref())
    }

    /// Start a login to `deployment` (or Aspect Cloud).
    ///
    /// With `token`, the credential for that token; with `api_token`, the one it
    /// exchanges for; otherwise an `AuthSession` for the browser login. A token
    /// that is malformed or refused, or a deployment that cannot be logged in
    /// to, ends the task with its reason and no traceback.
    ///
    /// `check_store`, for a caller that will `persist` the login, reads the
    /// credential store first, so a macOS Keychain this run cannot open ends
    /// the task the same way before any login is spent on a credential that
    /// could not be filed. A caller that only uses the credential leaves it off.
    fn login<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] token: Option<&str>,
        #[starlark(require = named)] api_token: Option<&str>,
        #[starlark(require = named)] deployment: Option<&str>,
        #[starlark(require = named, default = false)] check_store: bool,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let deployments = load_deployments()?;
        let selected = select_aspect_cloud_or_deployment(&deployments, deployment)?;
        let env = auth_env_from(&selected).map_err(|e| TaskExit::error(e.to_string()))?;
        if check_store {
            load_all_credentials().map_err(|e| keychain_refusal(Some("not logging in"), e))?;
        }

        if let Some(token) = token {
            let claims = decode_jwt_claims(token).map_err(|e| login_failure(&e, None))?;
            let entry = CredentialsEntry {
                access_token: token.to_string(),
                refresh_token: String::new(),
                email: claims.email.unwrap_or_else(|| "api-token".to_string()),
                name: claims.name.unwrap_or_else(|| "Unknown".to_string()),
                tenant_id: claims.tenant_id,
                auth_domain: None,
                auth_client_id: None,
                prefer_id_token: false,
                issuer_kind: IssuerKind::Oidc,
                auth_token_endpoint: None,
                issuer_token_endpoint: None,
            };
            return Ok(heap.alloc(AuthCredentials::from_entry(&entry)));
        }

        if let Some(api_token) = api_token {
            let entry = api_token_pair(api_token)
                .and_then(|(client_id, secret, shape)| {
                    block_on(exchange_api_token(client_id, secret, shape, &env))
                })
                .map_err(|e| login_failure(&e, api_token_hint(&e)))?;
            return Ok(heap.alloc(AuthCredentials::from_entry(&entry)));
        }

        // The bearer is a separate question from the flow: a deployment's cache/BES
        // edges validate the id_token, while Aspect Cloud addresses an API that
        // validates the access_token and has the id_token filed alongside it.
        let redirect_uri = login_redirect_uri(&selected).ok_or_else(|| {
            TaskExit::error(format!(
                "deployment {:?} advertises no login redirect URI and serves no endpoint to \
                 derive one from; re-run `aspect auth configure <host>` to refresh it",
                selected.name
            ))
        })?;
        let session = build_login_session(env, redirect_uri, !selected.builtin, selected.builtin)?;
        Ok(heap.alloc(session))
    }

    /// File `creds` for `deployment` under `profile`.
    ///
    /// `deployment` names what the credential talks to — omitted means the
    /// effective default deployment — and is normalized, so the Aspect Cloud alias
    /// files where Aspect Cloud's canonical name does. `profile` names who holds
    /// it, defaulting to [`resolve_profile`]; every other deployment in that
    /// profile, and every other profile, is left alone.
    fn persist<'v>(
        #[allow(unused)] this: values::Value<'v>,
        creds: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] deployment: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] profile: NoneOr<String>,
    ) -> anyhow::Result<values::Value<'v>> {
        let creds = creds
            .downcast_ref_err::<AuthCredentials>()
            .into_anyhow_result()?;
        let profile = resolve_profile(profile.into_option().as_deref());
        let deployments = load_deployments()?;
        let selected =
            select_aspect_cloud_or_deployment(&deployments, deployment.into_option().as_deref())?;
        let entry = creds.to_entry();
        credential_fits_deployment(&selected, &entry).map_err(TaskExit::error)?;
        store_credential(&profile, &selected.name, entry)?;
        Ok(values::Value::new_none())
    }

    /// Log out. `all` clears every credential of every profile. Otherwise it clears
    /// one deployment's credential in one profile: the deployment named
    /// `deployment` — or, when none is given, the effective default deployment —
    /// as `profile`, defaulting to [`resolve_profile`].
    ///
    /// Only that one credential: logging out of one deployment leaves the same
    /// profile's other logins alone, and logging out as one profile never touches
    /// another identity's.
    ///
    /// Logging out of the current default configured deployment also clears the
    /// default (there is no fall-through to another configured deployment): a
    /// later command with no `--deployment` then resolves Aspect Cloud, or errors
    /// if it needs a login. Returns the name that was logged out (empty for `all`).
    /// A macOS Keychain this run cannot open ends the task with nothing cleared
    /// ([`keychain_refusal`]).
    fn logout<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] deployment: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] profile: NoneOr<String>,
        #[starlark(require = named, default = false)] all: bool,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        if all {
            // Empties the file / deletes the keyring entry outright.
            save_all_credentials(&AllCredentials::new())
                .map_err(|e| keychain_refusal(Some("not logging out"), e))?;
            return Ok(heap.alloc(""));
        }
        let deployments = load_deployments()?;
        let selected =
            select_aspect_cloud_or_deployment(&deployments, deployment.into_option().as_deref())?;
        let profile = resolve_profile(profile.into_option().as_deref());
        forget_credential(&profile, &selected.name)
            .map_err(|e| keychain_refusal(Some("not logging out"), e))?;
        // If the logged-out deployment was the current default, clear the default
        // rather than letting selection fall through to another deployment.
        if selected.default && !selected.builtin {
            set_default_deployment(None)?;
        }
        Ok(heap.alloc(selected.name))
    }

    /// List every effective deployment (built-in seed + configured) as
    /// [`DeploymentSummary`] rows for the `auth status` task. With
    /// `required = False`, for a caller that only asks whether it could
    /// authenticate, a macOS Keychain no one can let the CLI into reads as
    /// logged out, with a warning ([`best_effort`]); otherwise it ends the task
    /// with a message saying how to let the CLI in, without a traceback.
    fn list<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = true)] required: bool,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let summaries = list_deployment_summaries(required)?;
        Ok(heap.alloc(summaries))
    }

    /// Whether the latest best-effort read (`credentials(required = False)`,
    /// `list(required = False)`) went on logged out because the macOS
    /// Keychain needs a dialog no one can answer. Its warning has already said
    /// how to let the CLI in, so a caller need not send the user to log in.
    fn keychain_refused<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<bool> {
        Ok(KEYCHAIN_REFUSED.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// The `config.json` deployments ignored for claiming a name reserved by the
    /// built-in Aspect Cloud entry, as [`ShadowedDeployment`] rows, so `auth status`
    /// can name them (and the file to fix) rather than let them vanish silently.
    fn shadowed<'v>(
        #[allow(unused)] this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        Ok(heap.alloc(shadowed_deployments()?))
    }

    /// The [`DeploymentSummary`] for one named deployment (same detail as a `list`
    /// row), or `None` when it isn't configured. Lets `configure` show the
    /// recorded deployment exactly as `list` renders it. `required` reads the
    /// credential store as `list` does.
    fn deployment_summary<'v>(
        #[allow(unused)] this: values::Value<'v>,
        deployment: &str,
        #[starlark(require = named, default = true)] required: bool,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        Ok(match one_deployment_summary(deployment, required)? {
            Some(summary) => heap.alloc(summary),
            None => values::Value::new_none(),
        })
    }

    /// Make `deployment` the default (used when a command runs with no explicit
    /// `--deployment`). Selecting the built-in Aspect Cloud entry is expressed as
    /// clearing every configured default. Errors if `deployment` names no
    /// configured deployment.
    fn set_default<'v>(
        #[allow(unused)] this: values::Value<'v>,
        deployment: &str,
        #[allow(unused)] heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        set_default_deployment(Some(deployment))?;
        Ok(values::Value::new_none())
    }

    /// Forget a configured deployment: drop its `~/.aspect/config.json` entry and
    /// its stored credential ([`remove_deployment`], which keeps Aspect Cloud's
    /// login when the entry is under its name). Errors on the built-in Aspect
    /// Cloud entry or an unknown name, and changes nothing where the credential
    /// store cannot be opened ([`remove_deployment_at`]).
    fn remove<'v>(
        #[allow(unused)] this: values::Value<'v>,
        deployment: &str,
        #[allow(unused)] heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        remove_deployment(deployment).map_err(|e| {
            keychain_refusal(Some(&format!("not removing deployment {deployment:?}")), e)
        })?;
        Ok(values::Value::new_none())
    }

    /// `profile`'s credential for `deployment`, or `None` when it holds none.
    /// A `required = False` caller also gets `None`, with a warning, where the
    /// macOS Keychain needs a dialog no one can answer ([`best_effort`]); for a
    /// `required` one that ends the task, without a traceback, saying how to
    /// let the CLI in ([`KeychainNeedsDialog`]).
    ///
    /// `deployment` is taken as given rather than normalized: callers pass a name
    /// `deployment_for_host` resolved, which is already canonical. An expired
    /// credential is refreshed first; one whose refresh came back for another
    /// organization ends the task ([`RefreshFailure::TenantChanged`]), whatever
    /// `required` says.
    fn credentials<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] deployment: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] profile: NoneOr<String>,
        #[starlark(require = named, default = true)] required: bool,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let profile = resolve_profile(profile.into_option().as_deref());
        let deployment = match deployment.into_option() {
            Some(name) if !name.is_empty() => name,
            _ => select_deployment(&load_deployments()?, None)?.name,
        };
        // An API token is an identity in its own right, so it takes precedence
        // over anything stored and applies whichever profile is selected.
        if let Some(entry) = credentials_from_api_token_env(&deployment)? {
            return Ok(heap.alloc(AuthCredentials::from_entry(&entry)));
        }
        let Some(entry) = best_effort(load_credential(&profile, &deployment), required, || None)?
        else {
            return Ok(values::Value::new_none());
        };
        // Never hand back a known-expired token (an endpoint would 401 on it).
        // Mirror `resolve_access_token`: refresh when possible, else fail —
        // `required = False` callers (best-effort endpoint auth) get `None` and
        // proceed unauthenticated instead of a hard error. A refresh stuck in
        // another organization is a refusal, not an inability, and ends the task
        // for every caller: proceeding unauthenticated would only hide it behind
        // later 401s.
        let entry = match classify_token(&entry) {
            TokenAction::Use => entry,
            TokenAction::Refresh => {
                let renewed = best_effort(
                    renew_stored(
                        &CredentialStore::resolve()?,
                        &profile,
                        &deployment,
                        |e, deadline, save| refresh_filed(e, &deployment, deadline, save),
                    ),
                    required,
                    || None,
                )?;
                match renewed {
                    Some(Ok(fresh)) => fresh,
                    None => return Ok(values::Value::new_none()),
                    Some(Err(
                        failure @ (RefreshFailure::TenantChanged { .. }
                        | RefreshFailure::TokenEndpoint(_)),
                    )) => {
                        return Err(TaskExit::error(failure.message(&deployment)).into());
                    }
                    Some(Err(_)) if !required => return Ok(values::Value::new_none()),
                    Some(Err(failure)) => {
                        return Err(anyhow::anyhow!(failure.message(&deployment)));
                    }
                }
            }
            TokenAction::Expired if !required => return Ok(values::Value::new_none()),
            TokenAction::Expired => {
                return Err(anyhow::anyhow!(session_expired_message(&deployment)));
            }
        };
        Ok(heap.alloc(AuthCredentials::from_entry(&entry)))
    }

    /// Discover a deployment's auth config from its
    /// `/.well-known/oauth-protected-resource` document and record it in
    /// `~/.aspect/config.json` (replacing any entry of the same derived/`name`
    /// deployment). Returns a [`DeploymentInfo`] the caller uses to report the
    /// result and decide whether to run the interactive login.
    ///
    /// `name` overrides the host-derived deployment name. `make_default` makes
    /// this deployment the default (taking it from any other); otherwise the
    /// default stays where it is ([`upsert_deployment`]). `issuer` selects among advertised authorization
    /// servers ([`resolve_auth_server`]): when set it must match an advertised one
    /// (else `"issuer_not_advertised"`, records nothing), and it is required only
    /// when the deployment advertises more than one — an unset `issuer` there
    /// records nothing and returns `"needs_issuer"` for the task to resolve.
    fn configure<'v>(
        #[allow(unused)] this: values::Value<'v>,
        host: &str,
        #[starlark(require = named, default = NoneOr::None)] name: NoneOr<String>,
        #[starlark(require = named, default = false)] make_default: bool,
        #[starlark(require = named, default = NoneOr::None)] issuer: NoneOr<String>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        Ok(heap.alloc(configure_deployment(
            host,
            name.into_option(),
            make_default,
            issuer.into_option(),
        )?))
    }

    /// Discover and record the Aspect Cloud endpoints the built-in entry fronts
    /// ([`DEFAULT_DISCOVERY_HOST`] under [`ASPECT_CLOUD_DEPLOYMENT_NAME`]), so a bare
    /// `aspect auth login` leaves `--remote` working without a separate
    /// `auth configure`. Returns the same [`DeploymentInfo`] shape as
    /// [`Self::configure`]; the caller treats any non-`"ok"` status as "skip and
    /// carry on", never as a login failure.
    ///
    /// Never fails, unlike [`Self::configure`]. This step is not what the user
    /// asked for — they asked to log in — so an unwritable `config.json` must cost
    /// them the endpoints, not the login. A failure comes back as
    /// `"not_recorded"` carrying the reason, which the caller reports below the
    /// login summary.
    ///
    /// The issuer is pinned to [`DEFAULT_ISSUER`] rather than taken from the
    /// document: discovery here is not user-initiated (the host is compiled in,
    /// not typed), so the endpoint may name the PKCE client to use but may not
    /// redirect Aspect Cloud's login to a different authorization server. A
    /// document advertising only some other issuer resolves to
    /// `"issuer_not_advertised"` and records nothing.
    fn configure_default<'v>(
        #[allow(unused)] this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let info = configure_deployment(
            DEFAULT_DISCOVERY_HOST,
            Some(ASPECT_CLOUD_DEPLOYMENT_NAME.to_string()),
            false,
            Some(DEFAULT_ISSUER.to_string()),
        )
        .unwrap_or_else(|e| DeploymentInfo {
            status: "not_recorded".to_string(),
            reason: e.to_string(),
            name: ASPECT_CLOUD_DEPLOYMENT_NAME.to_string(),
            can_login: false,
            is_default: false,
            hosts: Vec::new(),
            auth_servers: Vec::new(),
        });
        Ok(heap.alloc(info))
    }

    /// The Bazel-facing endpoints (`cache`/`bes`/`exec` hosts) advertised by the
    /// deployment named `deployment` (or the default when omitted), plus its
    /// `results_url` viewer, so `aspect <build|test> --remote` can auto-wire
    /// --remote_cache, the BES backend, --remote_executor, and --bes_results_url.
    /// Errors if the deployment names no configured deployment. A capability the
    /// deployment does not advertise comes back as an empty string; one that
    /// advertises none at all (only its web UI, or an older discovery) is refused
    /// by `--remote` rather than wiring nothing.
    fn deployment_endpoints<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] deployment: NoneOr<String>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let deployments = load_deployments()?;
        let any_default = any_configured_default(&deployments);
        let selected = select_deployment(&deployments, deployment.into_option().as_deref())?;
        Ok(heap.alloc(DeploymentEndpoints::of(&selected, any_default)))
    }

    /// Every effective deployment (built-in seed + configured) as
    /// [`DeploymentEndpoints`] rows, in config order. Reads only the deployment
    /// config — never the credential store — so it works where `list` cannot
    /// (no keyring, no login); use `list` when login status matters.
    fn deployments<'v>(
        #[allow(unused)] this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let deployments = load_deployments()?;
        let any_default = any_configured_default(&deployments);
        let rows: Vec<DeploymentEndpoints> = deployments
            .iter()
            .map(|d| DeploymentEndpoints::of(d, any_default))
            .collect();
        Ok(heap.alloc(rows))
    }

    /// The name of the configured deployment that owns `host` (its advertised
    /// cache/bes/exec host), or `None` when none claims it. Endpoint auth uses
    /// this to attach a deployment's own login credential to its endpoints (the
    /// deployment name is also the credential-store key it logged in under).
    fn deployment_for_host<'v>(
        #[allow(unused)] this: values::Value<'v>,
        host: &str,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let deployments = load_deployments()?;
        Ok(match deployment_name_for_host(&deployments, host) {
            Some(name) => heap.alloc(name),
            None => values::Value::new_none(),
        })
    }

    /// The key a login against `deployment` is filed under within a profile: its
    /// canonical name, so an alias resolves to the name
    /// [`Self::deployment_for_host`] later hands back for its endpoints.
    fn login_profile<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] deployment: NoneOr<String>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let deployments = load_deployments()?;
        let selected =
            select_aspect_cloud_or_deployment(&deployments, deployment.into_option().as_deref())?;
        Ok(heap.alloc(login_profile_for(&selected)))
    }
}

/// The key a login against `selected` is filed under *within* a profile, and the
/// one its endpoints are read back from: the deployment's own name, Aspect Cloud
/// included. So `deployment_for_host` hands back a key that needs no translation.
///
/// Which profile holds it is the other axis, chosen by `--profile` or
/// [`PROFILE_ENV`] — see [`resolve_profile`]. Keeping them separate is what lets
/// one profile hold a credential for every deployment at once.
fn login_profile_for(selected: &Deployment) -> String {
    selected.name.clone()
}

/// Extract a bare host from a possibly-URL argument (`https://h/p` → `h`), so
/// `configure` accepts either a host or a full endpoint URL. This is the Rust
/// twin of the Starlark `endpoint_host` in `aspect_endpoint_auth.axl`; the two
/// implement the same parse (strip scheme/userinfo/port/path, lowercase) and
/// must stay in sync — neither handles IPv6 literals (Aspect hosts are DNS names).
fn endpoint_host_str(arg: &str) -> String {
    let mut rest = arg;
    if let Some(idx) = rest.find("://") {
        rest = &rest[idx + 3..];
    }
    rest = rest.split('/').next().unwrap_or(rest);
    if let Some(idx) = rest.rfind('@') {
        rest = &rest[idx + 1..];
    }
    if let Some(idx) = rest.rfind(':') {
        rest = &rest[..idx];
    }
    rest.to_lowercase()
}

// Registers the auth value types usable as Starlark type annotations. Only types a
// caller annotates need registering; the record types returned by `list` /
// `shadowed` / `deployment_endpoints` are never annotated, so they stay out.
#[starlark_module]
fn register_auth_types(globals: &mut GlobalsBuilder) {
    const Auth: StarlarkValueAsType<Auth> = StarlarkValueAsType::new();
    const AuthSession: StarlarkValueAsType<AuthSession> = StarlarkValueAsType::new();
    const AuthCredentials: StarlarkValueAsType<AuthCredentials> = StarlarkValueAsType::new();
    const DeploymentInfo: StarlarkValueAsType<DeploymentInfo> = StarlarkValueAsType::new();
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    globals.namespace("auth", register_auth_types);
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    use super::*;

    /// A JWT whose payload is `{"exp": <exp>}` (header and signature are
    /// placeholders; only the payload is decoded). `exp` of `None` omits the
    /// claim entirely.
    fn jwt_with_exp(exp: Option<u64>) -> String {
        let payload = match exp {
            Some(exp) => format!("{{\"exp\":{exp}}}"),
            None => "{}".to_string(),
        };
        format!("header.{}.sig", URL_SAFE_NO_PAD.encode(payload))
    }

    fn entry(access_token: String) -> CredentialsEntry {
        CredentialsEntry {
            access_token,
            refresh_token: String::new(),
            email: "user@example.com".to_string(),
            name: "User".to_string(),
            tenant_id: "tenant".to_string(),
            auth_domain: None,
            auth_client_id: None,
            prefer_id_token: false,
            issuer_kind: IssuerKind::Oidc,
            auth_token_endpoint: None,
            issuer_token_endpoint: None,
        }
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    #[test]
    fn is_expired_jwt_classifies_by_exp() {
        // A token well in the future is current.
        assert!(!is_expired_jwt(&entry(jwt_with_exp(Some(now() + 3600)))));
        // One in the past is expired, as is one inside the 60s pre-expiry buffer.
        assert!(is_expired_jwt(&entry(jwt_with_exp(Some(now() - 1)))));
        assert!(is_expired_jwt(&entry(jwt_with_exp(Some(now() + 30)))));
        // No `exp` claim means non-expiring.
        assert!(!is_expired_jwt(&entry(jwt_with_exp(None))));
    }

    #[test]
    fn is_expired_jwt_treats_malformed_tokens_as_expired() {
        assert!(is_expired_jwt(&entry("not-a-jwt".to_string())));
        assert!(is_expired_jwt(&entry("only.two".to_string())));
        assert!(is_expired_jwt(&entry("a.!!!.c".to_string())));
    }

    #[test]
    fn can_refresh_requires_token_domain_and_client_id() {
        let mut e = entry(jwt_with_exp(Some(now() - 1)));
        assert!(!can_refresh(&e));
        e.refresh_token = "refresh".to_string();
        assert!(!can_refresh(&e));
        e.auth_domain = Some("https://auth.example".to_string());
        assert!(!can_refresh(&e));
        e.auth_client_id = Some("client".to_string());
        assert!(can_refresh(&e));
    }

    /// Serializes every test that reads or writes `$ASPECT_AUTH_PROFILE`. The
    /// process env is global and cargo runs tests on parallel threads, so without
    /// this a reader intermittently observes the writer's value mid-flight — two
    /// calls inside one assertion can even straddle the change. Poison is ignored:
    /// one failing test should not cascade into the others.
    static PROFILE_ENV_GUARD: Mutex<()> = Mutex::new(());

    fn profile_env_guard() -> std::sync::MutexGuard<'static, ()> {
        PROFILE_ENV_GUARD.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn resolve_profile_prefers_explicit_then_env_then_default() {
        // An explicit, non-empty profile always wins, regardless of the env.
        assert_eq!(resolve_profile(Some("ci")), "ci");

        let _guard = profile_env_guard();
        let saved = std::env::var(PROFILE_ENV).ok();

        // SAFETY: single-threaded test body; restored before returning.
        unsafe { std::env::set_var(PROFILE_ENV, "from-env") };
        // An absent or empty explicit profile falls through to the env var.
        assert_eq!(resolve_profile(None), "from-env");
        assert_eq!(resolve_profile(Some("")), "from-env");
        // An explicit profile still overrides the env.
        assert_eq!(resolve_profile(Some("explicit")), "explicit");

        // With the env unset, everything falls through to the default profile.
        unsafe { std::env::remove_var(PROFILE_ENV) };
        assert_eq!(resolve_profile(None), DEFAULT_PROFILE);
        assert_eq!(resolve_profile(Some("")), DEFAULT_PROFILE);

        match saved {
            Some(v) => unsafe { std::env::set_var(PROFILE_ENV, v) },
            None => unsafe { std::env::remove_var(PROFILE_ENV) },
        }
    }

    #[test]
    fn classify_token_covers_each_branch() {
        // Current token: use as-is.
        assert!(matches!(
            classify_token(&entry(jwt_with_exp(Some(now() + 3600)))),
            TokenAction::Use
        ));
        // Expired and not refreshable: error (never returned as-is).
        assert!(matches!(
            classify_token(&entry(jwt_with_exp(Some(now() - 1)))),
            TokenAction::Expired
        ));
        // Expired but refreshable: refresh.
        let mut refreshable = entry(jwt_with_exp(Some(now() - 1)));
        refreshable.refresh_token = "refresh".to_string();
        refreshable.auth_domain = Some("https://auth.example".to_string());
        refreshable.auth_client_id = Some("client".to_string());
        assert!(matches!(classify_token(&refreshable), TokenAction::Refresh));
    }

    fn dep(name: &str, default: bool) -> Deployment {
        Deployment {
            name: name.to_string(),
            default,
            builtin: false,
            issuer: Some(format!("https://{}.auth.aspect.build", name)),
            client_id: Some(format!("client-{}", name)),
            api_url: None,
            hosts: vec![format!("remote.{}.aspect.build", name)],
            scopes: Vec::new(),
            authorize_params: BTreeMap::new(),
            endpoints: Endpoints::default(),
            login_redirect_uri: None,
            token_endpoint: None,
            token_endpoint_from_repo: None,
        }
    }

    fn src(path: &str, entries: Vec<Deployment>, user: bool) -> ConfigSource {
        ConfigSource {
            path: PathBuf::from(path),
            entries,
            user,
        }
    }

    #[test]
    fn writing_deployments_keeps_the_user_configs_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
        };
        std::fs::write(
            &path,
            r#"{"settings": {"tips": {"silence": ["a"]}}, "deployments": [{"name": "old"}]}"#,
        )
        .unwrap();
        modify_deployments(&path, |d| {
            *d = vec![dep("new", true)];
            Ok(())
        })
        .unwrap();
        let written = read();
        assert_eq!(written["settings"]["tips"]["silence"][0], "a");
        assert_eq!(written["deployments"].as_array().unwrap().len(), 1);
        assert_eq!(written["deployments"][0]["name"], "new");

        std::fs::remove_file(&path).unwrap();
        modify_deployments(&path, |d| {
            d.push(dep("new", true));
            Ok(())
        })
        .unwrap();
        assert_eq!(read().as_object().unwrap().len(), 1);
    }

    #[test]
    fn an_empty_config_has_no_deployments_and_a_bom_is_refused_saying_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for empty in ["", " \n"] {
            std::fs::write(&path, empty).unwrap();
            assert!(load_config_file(&path).unwrap().is_empty(), "{empty:?}");
        }
        std::fs::write(&path, "\u{feff}{}").unwrap();
        let err = load_config_file(&path).unwrap_err().to_string();
        assert!(err.contains("byte order mark"), "{err}");
        std::fs::write(&path, "{\n  // mine\n}").unwrap();
        let err = load_config_file(&path).unwrap_err().to_string();
        assert!(err.contains("holds a comment"), "{err}");
    }

    /// Writers in parallel threads each add their own deployment; none is
    /// lost, since each reads the list under the lock it writes under.
    #[test]
    fn concurrent_deployment_writers_lose_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::thread::scope(|s| {
            for i in 0..16 {
                let path = &path;
                s.spawn(move || {
                    modify_deployments(path, |d| {
                        d.push(dep(&format!("d{i}"), false));
                        Ok(())
                    })
                    .unwrap()
                });
            }
        });
        let mut names: Vec<String> = load_config_file(&path)
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();
        names.sort();
        let mut wanted: Vec<String> = (0..16).map(|i| format!("d{i}")).collect();
        wanted.sort();
        assert_eq!(names, wanted);
    }

    #[test]
    fn writing_deployments_refuses_a_user_config_it_cannot_keep() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for existing in ["{", "[]", r#""text""#] {
            std::fs::write(&path, existing).unwrap();
            let err = modify_deployments(&path, |d| {
                d.push(dep("new", true));
                Ok(())
            })
            .unwrap_err();
            assert!(
                err.to_string().contains("nothing written"),
                "{existing}: {err}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
        }
    }

    #[test]
    fn select_deployment_by_explicit_name() {
        let deployments = vec![aspect_cloud_deployment(), dep("acme", false)];
        assert_eq!(
            select_deployment(&deployments, Some("acme")).unwrap().name,
            "acme"
        );
        assert!(select_deployment(&deployments, Some("nope")).is_err());
        let err = select_deployment(&deployments, Some("acem")).unwrap_err();
        assert!(
            err.to_string()
                .starts_with(r#"unknown deployment: "acem"; did you mean "acme"?"#),
            "{err}"
        );
        let err = select_deployment(&deployments, Some("nope")).unwrap_err();
        assert!(!err.to_string().contains("did you mean"), "{err}");
    }

    /// The alias reaches Aspect Cloud everywhere a deployment is named, not just in
    /// the `auth` commands: `select_deployment` is the one gate `--remote`,
    /// `deployment_endpoints` and `credentials` all come through, so an alias that
    /// worked only in `auth use` would fail a build with "unknown deployment".
    #[test]
    fn select_deployment_accepts_the_aspect_cloud_alias() {
        let deployments = vec![aspect_cloud_deployment(), dep("acme", false)];
        for name in [ASPECT_CLOUD_DEPLOYMENT_NAME, ASPECT_CLOUD_DEPLOYMENT_ALIAS] {
            let selected = select_deployment(&deployments, Some(name)).unwrap();
            assert!(selected.builtin, "{name} should select Aspect Cloud");
            // Resolved to the canonical entry, so a caller never sees the alias as
            // a credential key or in output.
            assert_eq!(selected.name, ASPECT_CLOUD_DEPLOYMENT_NAME);
        }

        // The alias is Aspect Cloud's alone: it does not make some other
        // deployment reachable under two names.
        assert_eq!(
            select_deployment(&deployments, Some("acme")).unwrap().name,
            "acme"
        );
        assert!(select_deployment(&deployments, Some("nope")).is_err());

        // And the `auth` commands' selection funnels through the same gate.
        let via_auth =
            select_aspect_cloud_or_deployment(&deployments, Some(ASPECT_CLOUD_DEPLOYMENT_ALIAS))
                .unwrap();
        assert_eq!(via_auth.name, ASPECT_CLOUD_DEPLOYMENT_NAME);
    }

    #[test]
    fn select_deployment_with_no_name_uses_the_default_flag() {
        // Only the seed → the seed.
        let seed_only = vec![aspect_cloud_deployment()];
        assert_eq!(
            select_deployment(&seed_only, None).unwrap().name,
            ASPECT_CLOUD_DEPLOYMENT_NAME
        );

        // The entry marked default wins.
        let mut one = vec![aspect_cloud_deployment(), dep("acme", true)];
        one[0].default = false;
        assert_eq!(select_deployment(&one, None).unwrap().name, "acme");

        // An explicit default on the seed is respected even with a configured
        // deployment present — configuring does not implicitly hijack selection.
        let explicit_seed = vec![aspect_cloud_deployment(), dep("acme", false)];
        assert_eq!(
            select_deployment(&explicit_seed, None).unwrap().name,
            ASPECT_CLOUD_DEPLOYMENT_NAME
        );
    }

    #[test]
    fn select_aspect_cloud_or_deployment_defaults_to_the_account_not_the_default_deployment() {
        // Even with a configured deployment marked default (the build default),
        // a bare auth login/logout targets Aspect Cloud (the seed) — the
        // default-deployment concept governs builds, not Aspect Cloud.
        let mut ds = vec![aspect_cloud_deployment(), dep("acme", true)];
        ds[0].default = false;
        assert_eq!(
            select_aspect_cloud_or_deployment(&ds, None).unwrap().name,
            ASPECT_CLOUD_DEPLOYMENT_NAME
        );
        // An explicit name still picks that deployment.
        assert_eq!(
            select_aspect_cloud_or_deployment(&ds, Some("acme"))
                .unwrap()
                .name,
            "acme"
        );
        // Unknown name errors.
        assert!(select_aspect_cloud_or_deployment(&ds, Some("nope")).is_err());
    }

    #[test]
    fn login_hint_names_the_deployment_except_for_aspect_cloud() {
        // Aspect Cloud → bare login, which is what targets it.
        assert_eq!(
            login_hint(ASPECT_CLOUD_DEPLOYMENT_NAME),
            "aspect auth login"
        );
        // A configured deployment's profile is its name → explicit --deployment.
        assert_eq!(
            login_hint("gcp.acme"),
            "aspect auth login --deployment gcp.acme"
        );
        assert!(session_expired_message("gcp.acme").contains("--deployment gcp.acme"));
        assert!(!session_expired_message(ASPECT_CLOUD_DEPLOYMENT_NAME).contains("--deployment"));
    }

    const USER_ID: &str = "3676f5a2-1844-42c4-80ad-80f1a84b5881";
    const CLIENT_ID: &str = "ce46d289-e023-479e-9227-49fb2b7b195f";
    const SECRET: &str = "5b77414e-2fcb-4a7b-bc26-ae2909306af7";

    /// Both shapes a user may hold yield the same pair for the exchange, each
    /// tagged with its shape so the bare one keeps its v1 path.
    #[test]
    fn api_token_pair_accepts_bare_and_web_ui_shapes() {
        use ApiTokenShape::{Bare, Personal};

        let bare = format!("{CLIENT_ID}:{SECRET}");
        assert_eq!(api_token_pair(&bare).unwrap(), (CLIENT_ID, SECRET, Bare));

        let wrapped = format!("{USER_ID}:{CLIENT_ID}:{SECRET}:86b6dc6d7813");
        assert_eq!(
            api_token_pair(&wrapped).unwrap(),
            (CLIENT_ID, SECRET, Personal)
        );

        // The secret may itself hold colons in either shape.
        let bare = format!("{CLIENT_ID}:part:of:secret");
        assert_eq!(
            api_token_pair(&bare).unwrap(),
            (CLIENT_ID, "part:of:secret", Bare)
        );
        let wrapped = format!("{USER_ID}:{CLIENT_ID}:part:of:secret:86b6dc6d7813");
        assert_eq!(
            api_token_pair(&wrapped).unwrap(),
            (CLIENT_ID, "part:of:secret", Personal)
        );

        assert!(Bare.exchange_path().contains("/v1/"));
        assert!(Personal.exchange_path().contains("/v2/"));
    }

    /// Only the full envelope unwraps. Anything short of it is read as a bare
    /// pair on its first colon, exactly as before the personal shape existed,
    /// so no existing token changes meaning or exchange path.
    #[test]
    fn api_token_pair_unwraps_only_a_complete_envelope() {
        for token in [
            // Not a user id in front.
            format!("not-a-uuid:{CLIENT_ID}:{SECRET}:86b6dc6d7813"),
            // Not a client id in the middle.
            format!("{USER_ID}:not-a-uuid:{SECRET}:86b6dc6d7813"),
            // Fingerprint of the wrong length.
            format!("{USER_ID}:{CLIENT_ID}:{SECRET}:86b6dc6d781"),
            // Fingerprint that is not lowercase hex.
            format!("{USER_ID}:{CLIENT_ID}:{SECRET}:86B6DC6D7813"),
            // Halves the IdP will reject, but which always split here.
            ":secret".to_string(),
            "client:".to_string(),
        ] {
            let (client_id, secret) = token.split_once(':').unwrap();
            assert_eq!(
                api_token_pair(&token).unwrap(),
                (client_id, secret, ApiTokenShape::Bare),
                "{token:?} should split on its first colon"
            );
        }
    }

    #[test]
    fn api_token_pair_rejects_tokens_without_a_colon() {
        for token in ["", "no-colon"] {
            let err = api_token_pair(token).unwrap_err().to_string();
            assert!(
                err.contains("client_id:secret") && err.contains("Aspect Web UI"),
                "{token:?}: {err}"
            );
        }
    }

    /// The variable scheme customers are documented against: the unsuffixed name
    /// is Aspect Cloud's, everything else is suffixed with its own name. Aspect
    /// Cloud takes the unsuffixed one because every installation needs a token for
    /// it — the GitHub and GitLab App routes are served only there — so a
    /// self-hosted customer sets this one *and* the suffixed one for their own
    /// deployment.
    #[test]
    fn api_token_env_var_names_aspect_cloud_unsuffixed() {
        assert_eq!(
            api_token_env_var(ASPECT_CLOUD_DEPLOYMENT_NAME),
            "ASPECT_API_TOKEN"
        );
        assert_eq!(api_token_env_var("acme"), "ASPECT_API_TOKEN_ACME");
        // Every character a deployment name may hold that an env var may not.
        assert_eq!(
            api_token_env_var("aws-cci-test-dev"),
            "ASPECT_API_TOKEN_AWS_CCI_TEST_DEV"
        );
        assert_eq!(api_token_env_var("gcp.acme"), "ASPECT_API_TOKEN_GCP_ACME");
        // The alias is a name in its own right here: it is not Aspect Cloud's
        // canonical name, so it gets suffixed like anything else. Nothing records
        // the alias, so no deployment is ever looked up under it.
        assert_eq!(
            api_token_env_var(ASPECT_CLOUD_DEPLOYMENT_ALIAS),
            "ASPECT_API_TOKEN_ASPECT"
        );
    }

    /// Two names can normalize to one variable, in which case one token would
    /// silently answer for both deployments. Reported rather than resolved: only
    /// the user can say which deployment should be renamed.
    #[test]
    fn colliding_api_token_env_vars_are_reported() {
        let deployments = vec![
            aspect_cloud_deployment(),
            dep("gcp.acme", false),
            dep("gcp-acme", false),
            dep("other", false),
        ];
        let collisions = api_token_env_collisions(&deployments);
        assert_eq!(collisions.len(), 1, "{collisions:?}");
        assert_eq!(collisions[0].0, "ASPECT_API_TOKEN_GCP_ACME");
        assert_eq!(collisions[0].1, vec!["gcp.acme", "gcp-acme"]);

        // The ordinary configuration reports nothing.
        assert!(
            api_token_env_collisions(&[aspect_cloud_deployment(), dep("acme", false)]).is_empty()
        );
    }

    fn cred(email: &str) -> CredentialsEntry {
        CredentialsEntry::from_bearer(
            jwt_with_payload(&format!(r#"{{"email":"{email}","name":"U"}}"#)),
            "refresh".to_string(),
            Some(DEFAULT_ISSUER.to_string()),
            Some(DEFAULT_CLIENT_ID.to_string()),
            false,
            IssuerKind::Oidc,
        )
        .unwrap()
    }

    /// A profile holds one credential per deployment, and profiles do not see each
    /// other. This is the whole point of the two axes: `--profile bob` covers every
    /// deployment bob uses, and switching to susan switches all of them at once.
    #[test]
    fn a_profile_holds_one_credential_per_deployment() {
        let mut all = AllCredentials::new();
        insert_credential(
            &mut all,
            "bob",
            ASPECT_CLOUD_DEPLOYMENT_NAME,
            cred("bob@x.io"),
        );
        insert_credential(&mut all, "bob", "acme", cred("bob@acme.io"));
        insert_credential(
            &mut all,
            "susan",
            ASPECT_CLOUD_DEPLOYMENT_NAME,
            cred("susan@x.io"),
        );

        assert_eq!(all["bob"].len(), 2);
        assert_eq!(all["bob"][ASPECT_CLOUD_DEPLOYMENT_NAME].email, "bob@x.io");
        assert_eq!(all["bob"]["acme"].email, "bob@acme.io");
        // Same deployment, different identity: separate credentials.
        assert_eq!(
            all["susan"][ASPECT_CLOUD_DEPLOYMENT_NAME].email,
            "susan@x.io"
        );
        assert!(!all["susan"].contains_key("acme"));

        // Re-filing one deployment leaves its siblings alone.
        insert_credential(&mut all, "bob", "acme", cred("bob2@acme.io"));
        assert_eq!(all["bob"]["acme"].email, "bob2@acme.io");
        assert_eq!(all["bob"][ASPECT_CLOUD_DEPLOYMENT_NAME].email, "bob@x.io");
    }

    /// Logging out is one deployment in one profile. The profile goes only once it
    /// is empty, since a profile holding nothing is not a profile.
    #[test]
    fn removing_a_credential_leaves_siblings_and_prunes_an_empty_profile() {
        let mut all = AllCredentials::new();
        insert_credential(
            &mut all,
            "bob",
            ASPECT_CLOUD_DEPLOYMENT_NAME,
            cred("bob@x.io"),
        );
        insert_credential(&mut all, "bob", "acme", cred("bob@acme.io"));
        insert_credential(
            &mut all,
            "susan",
            ASPECT_CLOUD_DEPLOYMENT_NAME,
            cred("susan@x.io"),
        );

        assert!(remove_credential(&mut all, "bob", "acme"));
        assert_eq!(all["bob"].len(), 1, "the sibling survives");
        assert!(all.contains_key("susan"), "another identity is untouched");

        assert!(remove_credential(
            &mut all,
            "bob",
            ASPECT_CLOUD_DEPLOYMENT_NAME
        ));
        assert!(!all.contains_key("bob"), "the emptied profile is pruned");

        // Removing what is not there reports so rather than writing.
        assert!(!remove_credential(&mut all, "bob", "acme"));
        assert!(!remove_credential(&mut all, "susan", "acme"));
        assert!(all.contains_key("susan"));
    }

    /// A deployment's API comes from what it advertises, so the host can move
    /// without a CLI release. The recorded `api_url` stands in for a document that
    /// predates the `api` endpoint.
    #[test]
    fn a_deployments_api_base_prefers_what_it_advertises() {
        let mut cloud = aspect_cloud_deployment();
        // The seed carries `api_url`; with nothing advertised that is what is used.
        assert_eq!(
            deployment_api_base(&cloud).as_deref(),
            Some(DEFAULT_API_URL)
        );

        // An advertised endpoint wins, and is given a scheme — `aspect_endpoints`
        // carries bare hosts.
        cloud.endpoints.api = "api.eu.aspect.build".to_string();
        assert_eq!(
            deployment_api_base(&cloud).as_deref(),
            Some("https://api.eu.aspect.build")
        );

        // A deployment advertising neither has no API, which the named lookup
        // reports rather than silently addressing Aspect Cloud's.
        assert_eq!(deployment_api_base(&dep("acme", false)), None);
    }

    #[test]
    fn oidc_endpoints_fallback_uses_conventional_paths() {
        let e = oidc_endpoints_fallback("https://acme.auth.aspect.build");
        assert_eq!(
            e.authorize,
            "https://acme.auth.aspect.build/oauth/authorize"
        );
        assert_eq!(e.token, "https://acme.auth.aspect.build/oauth/token");
    }

    /// Every deployment files under its own name, Aspect Cloud included and with or
    /// without hosts. Nothing keys on `builtin`, so no deployment can end up
    /// sharing another's credential.
    #[test]
    fn every_deployment_files_under_its_own_name() {
        let _guard = profile_env_guard();
        assert_eq!(
            login_profile_for(&aspect_cloud_deployment()),
            ASPECT_CLOUD_DEPLOYMENT_NAME
        );
        let mut with_hosts = aspect_cloud_deployment();
        with_hosts.hosts = vec!["remote.app.aspect.build".to_string()];
        assert_eq!(login_profile_for(&with_hosts), ASPECT_CLOUD_DEPLOYMENT_NAME);

        let mut hostless = dep("acme", false);
        hostless.hosts = Vec::new();
        assert_eq!(login_profile_for(&hostless), "acme");
        assert_eq!(login_profile_for(&dep("acme", true)), "acme");

        // Why `default` is reserved as a deployment name: it names the profile a
        // login lands in when none is given, so a deployment called `default` would
        // read ambiguously wherever either appears.
        assert!(is_reserved_name(DEFAULT_PROFILE));
    }

    #[test]
    fn deployment_name_from_host_strips_service_label_and_aspect_domain() {
        for (host, want) in [
            // Aspect Cloud: the service label and `.aspect.build` both go, so
            // the deployment segment is left bare.
            ("remote.acme.aspect.build", "acme"),
            ("bes.acme.aspect.build", "acme"),
            (
                "bes.gcp.awd-gha-test-dev.aspect.build",
                "gcp.awd-gha-test-dev",
            ),
            // Directly under Aspect's domain — nothing would remain, so the
            // domain itself names it.
            ("remote.aspect.build", "aspect.build"),
            // Self-hosted: only the service label goes; the domain is kept, which
            // is what keeps these names distinct from the built-in Aspect Cloud entry.
            ("remote.foo.bar.com", "foo.bar.com"),
            ("cache.app.corp.io", "app.corp.io"),
            ("cache.team.acme.co.uk", "team.acme.co.uk"),
            ("remote.aspect.foo.com", "aspect.foo.com"),
            ("remote.default.corp.io", "default.corp.io"),
            // Nothing to strip.
            ("192.168.1.1", "192.168.1.1"),
            ("localhost", "localhost"),
            // A trailing dot (absolute FQDN) does not change the result.
            ("remote.acme.aspect.build.", "acme"),
            // The suffix is dot-anchored: a domain merely *ending* in the same
            // letters is not Aspect's, so it is kept whole.
            ("remote.acme.notaspect.build", "acme.notaspect.build"),
            ("remote.notaspect.build", "notaspect.build"),
            // Repeated dots are malformed but must not leak into the name.
            ("remote.acme..aspect.build", "acme"),
            ("remote..aspect.build", "aspect.build"),
        ] {
            assert_eq!(deployment_name_from_host(host), want, "host {host:?}");
        }
    }

    #[test]
    fn deployment_name_from_host_collides_only_under_aspects_own_domain() {
        // A self-hosted host can never derive a reserved name, because its domain
        // is kept.
        for host in [
            "remote.aspect.foo.com",
            "remote.default.corp.io",
            "remote.foo.bar.com",
        ] {
            assert!(
                !is_reserved_name(&deployment_name_from_host(host)),
                "host {host:?} must not derive a reserved name"
            );
        }

        // Under Aspect's own domain the stripped remainder still can be reserved,
        // so derivation alone is not a guarantee — `upsert_deployment` rejects it.
        for (host, want) in [
            (
                "remote.aspect-cloud.aspect.build",
                ASPECT_CLOUD_DEPLOYMENT_NAME,
            ),
            // The alias is reserved too, so a host cannot derive its way onto it.
            ("remote.aspect.aspect.build", ASPECT_CLOUD_DEPLOYMENT_ALIAS),
            ("remote.default.aspect.build", DEFAULT_PROFILE),
        ] {
            let name = deployment_name_from_host(host);
            assert_eq!(name, want);
            assert!(is_reserved_name(&name));
            assert!(upsert_deployment(&mut vec![], dep(&name, false), false).is_err());
        }
    }

    /// An Aspect Cloud entry is folded into the seed on load, under either of its
    /// names, so `upsert` must answer the default question the way the loader will
    /// — otherwise a bare login reports Aspect Cloud as not-the-default and tells
    /// the user to `auth use` something that already is.
    #[test]
    fn an_aspect_cloud_entry_does_not_hold_or_withhold_the_default() {
        let cloud = || dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);

        // Nothing configured claims the default, so Aspect Cloud is what
        // `--remote` targets, whatever flag a previous entry left behind.
        let mut stale = vec![dep(ASPECT_CLOUD_DEPLOYMENT_ALIAS, true)];
        assert!(
            upsert_deployment(&mut stale, cloud(), true).unwrap(),
            "a stale Aspect Cloud entry must not withhold the default"
        );

        // And it collapses: one entry for Aspect Cloud, under its own name.
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].name, ASPECT_CLOUD_DEPLOYMENT_NAME);

        // A configured deployment does hold it, and Aspect Cloud does not take it.
        let mut claimed = vec![dep("acme", true)];
        assert!(
            !upsert_deployment(&mut claimed, cloud(), true).unwrap(),
            "a configured default outranks Aspect Cloud"
        );
        assert!(
            claimed.iter().find(|d| d.name == "acme").unwrap().default,
            "and keeps it"
        );
        assert!(
            !claimed
                .iter()
                .find(|d| d.name == ASPECT_CLOUD_DEPLOYMENT_NAME)
                .unwrap()
                .default,
            "Aspect Cloud's entry never carries the flag — the loader ignores it"
        );
    }

    /// `aspect auth configure <Aspect Cloud host> --default` has to work, and the
    /// only way Aspect Cloud can hold the default is for nothing else to. Setting
    /// a flag on its entry would do nothing — the loader never reads it — so the
    /// request has to clear whichever deployment holds it instead.
    #[test]
    fn an_explicit_default_on_aspect_cloud_clears_the_holder() {
        let mut existing = vec![dep("acme", true), dep("emca", false)];
        let mut cloud = dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);
        cloud.default = true; // `--default`

        assert!(
            upsert_deployment(&mut existing, cloud, true).unwrap(),
            "Aspect Cloud takes the default"
        );
        assert!(
            existing.iter().all(|d| !d.default),
            "nothing configured holds it, which is what makes Aspect Cloud the default"
        );

        // Without `--default` the holder keeps it, so a plain re-configure of an
        // Aspect Cloud host cannot quietly take the default away from a deployment.
        let mut held = vec![dep("acme", true)];
        assert!(
            !upsert_deployment(&mut held, dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false), true).unwrap()
        );
        assert!(held.iter().find(|d| d.name == "acme").unwrap().default);
    }

    /// `--default` reaches past Aspect Cloud's entry. That entry never holds the
    /// flag, so it must not look like a holder either — otherwise the deployment
    /// asking for the default would be refused it.
    #[test]
    fn an_explicit_default_reaches_past_aspect_clouds_entry() {
        let mut existing = vec![dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false)];
        assert!(upsert_deployment(&mut existing, dep("acme", true), false).unwrap());
        assert!(existing.iter().find(|d| d.name == "acme").unwrap().default);
    }

    #[test]
    fn upsert_deployment_rejects_reserved_names() {
        // The write choke point refuses a reserved name whatever its origin: an
        // explicit `--deployment=aspect-cloud`, or a name derived from an
        // `aspect-cloud.aspect.build`-style host.
        // Pin the membership as well as the behavior: iterating the constant keeps
        // this in sync as names are added, but would pass vacuously if it emptied.
        // Both of Aspect Cloud's names are its own — a configured deployment may
        // take neither — as is the credential slot every deployment files under.
        assert!(RESERVED_NAMES.contains(&ASPECT_CLOUD_DEPLOYMENT_NAME));
        assert!(RESERVED_NAMES.contains(&ASPECT_CLOUD_DEPLOYMENT_ALIAS));
        assert!(RESERVED_NAMES.contains(&DEFAULT_PROFILE));
        assert_eq!(RESERVED_NAMES, ["aspect-cloud", "aspect", "default"]);

        for name in RESERVED_NAMES {
            let mut existing = vec![dep("acme", true)];
            let err = upsert_deployment(&mut existing, dep(name, false), false).unwrap_err();
            assert!(
                err.to_string().contains("reserved"),
                "unexpected error for {name:?}: {err}"
            );
            // The rejected write leaves the list untouched.
            assert_eq!(existing.len(), 1);
            assert_eq!(existing[0].name, "acme");
        }
    }

    #[test]
    fn seed_identity_is_the_builtin_flag_not_the_name() {
        // A deployment merely *named* `aspect` is an ordinary deployment: only
        // the seed carries `builtin`.
        assert!(aspect_cloud_deployment().builtin);
        assert!(!dep("aspect", false).builtin);

        // ...so it is never mistaken for Aspect Cloud in a summary.
        let creds = HashMap::new();
        let impostor = summarize_deployment(&dep("aspect", false), &creds, false);
        assert!(!impostor.builtin);
        let seed = summarize_deployment(&aspect_cloud_deployment(), &creds, false);
        assert!(seed.builtin);
    }

    /// A `config.json` entry under a reserved name must not replace the built-in
    /// account on load — that is what made Aspect Cloud vanish from `auth status`
    /// with the deployment rendered in its place. `default` is the remaining such
    /// name; an entry under Aspect Cloud's own name merges instead, covered by
    /// `an_account_named_entry_merges_into_the_seed`.
    #[test]
    fn config_json_entry_cannot_shadow_the_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"deployments":[
                {"name":"silo-gcp","issuer":"https://silo-gcp.auth.aspect.build",
                 "client_id":"test-client","hosts":["remote.silo-gcp.aspect.build"]},
                {"name":"default","issuer":"https://silo-gcp.auth.aspect.build",
                 "client_id":"test-client","hosts":["remote.aspect.foo.com"],
                 "endpoints":{"cache":"remote.aspect.foo.com"}}
            ]}"#,
        )
        .unwrap();

        let entries = load_config_file(&path).unwrap();
        let (merged, shadowed) =
            overlay_config_sources(vec![src(&path.display().to_string(), entries, true)]);

        // The ignored entry is reported so `auth status` can explain the absence.
        assert_eq!(shadowed.len(), 1);
        assert_eq!(shadowed[0].name, "default");

        // Exactly one account, carrying the seed's own issuer and its own hosts —
        // the impostor's `remote.aspect.foo.com` reaches neither.
        let accounts: Vec<_> = merged.iter().filter(|d| d.builtin).collect();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].issuer.as_deref(), Some(DEFAULT_ISSUER));
        assert_eq!(accounts[0].hosts, aspect_cloud_deployment().hosts);
        // The impostor is dropped rather than silently taking Aspect Cloud's slot.
        assert!(!merged.iter().any(|d| d.name == "default"));
        // A legitimate deployment sharing that issuer is unaffected.
        assert!(merged.iter().any(|d| d.name == "silo-gcp"));
    }

    #[test]
    fn shadowed_entries_are_attributed_to_their_config_file() {
        const REPO: &str = "/repo/.aspect/config.json";
        const USER: &str = "/home/u/.aspect/config.json";

        // A repo-config entry is checked in: `auth remove` only edits the user
        // file, so the advice must point at the repo path instead.
        let (_, found) = overlay_config_sources(vec![
            src(REPO, vec![dep(DEFAULT_PROFILE, false)], false),
            src(USER, vec![dep("acme", false)], true),
        ]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, DEFAULT_PROFILE);
        assert!(!found[0].user_config);
        assert_eq!(found[0].path, REPO);

        // A user-config entry is removable.
        let (_, found) =
            overlay_config_sources(vec![src(USER, vec![dep(DEFAULT_PROFILE, false)], true)]);
        assert_eq!(found.len(), 1);
        assert!(found[0].user_config);

        // Declared in both files → reported once, against the first (repo).
        let (_, found) = overlay_config_sources(vec![
            src(REPO, vec![dep(DEFAULT_PROFILE, false)], false),
            src(USER, vec![dep(DEFAULT_PROFILE, false)], true),
        ]);
        assert_eq!(found.len(), 1);
        assert!(!found[0].user_config);

        // The account's own name is never reported from either file: it merges
        // into the seed rather than shadowing it.
        let (_, found) = overlay_config_sources(vec![
            src(REPO, vec![dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false)], false),
            src(USER, vec![dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false)], true),
        ]);
        assert!(found.is_empty());
    }

    #[test]
    fn overlay_replaces_by_name_in_source_order() {
        // A user entry overrides a repo entry of the same name; distinct names
        // accumulate. This is the overlay behavior the shadowing rule sits on top of.
        let (merged, shadowed) = overlay_config_sources(vec![
            src(
                "/repo/c.json",
                vec![dep("acme", false), dep("shared", false)],
                false,
            ),
            src("/user/c.json", vec![dep("shared", true)], true),
        ]);
        assert!(shadowed.is_empty());
        let names: Vec<_> = merged.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, [ASPECT_CLOUD_DEPLOYMENT_NAME, "acme", "shared"]);
        // The user entry won, so its `default` claim is the one that took effect.
        let shared = merged.iter().find(|d| d.name == "shared").unwrap();
        assert!(shared.default);
        // ...and it displaced the seed's default (reconcile_seed_default ran).
        assert!(!merged.iter().find(|d| d.builtin).unwrap().default);
    }

    #[test]
    fn remove_clears_a_shadowed_entry_but_protects_the_account() {
        // A reserved name with a real file entry: `remove` deletes it, the only
        // way to clear a config the loader skips.
        let mut ds = vec![dep("acme", true), dep("aspect", false)];
        apply_remove(&mut ds, "aspect").unwrap();
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].name, "acme");

        // The same name with no file entry means the built-in Aspect Cloud entry — refused.
        let mut ds = vec![dep("acme", true)];
        let err = apply_remove(&mut ds, "aspect").unwrap_err();
        assert!(err.to_string().contains("cannot be removed"), "{err}");
        assert_eq!(ds.len(), 1);
    }

    #[test]
    fn builtin_flag_is_not_deserialized_from_config() {
        // `#[serde(skip)]` keeps a hand-edited config.json from claiming account
        // status, and keeps the flag out of the written file.
        let parsed: Deployment = serde_json::from_str(r#"{"name":"acme","builtin":true}"#).unwrap();
        assert!(!parsed.builtin);
        let json = serde_json::to_string(&aspect_cloud_deployment()).unwrap();
        assert!(
            !json.contains("builtin"),
            "flag leaked into config.json: {json}"
        );
    }

    #[test]
    fn issuers_match_ignores_scheme_slash_and_case() {
        assert!(issuers_match(
            "https://auth.dev.aspect.build",
            "auth.dev.aspect.build"
        ));
        assert!(issuers_match(
            "https://auth.dev.aspect.build",
            "https://auth.dev.aspect.build/"
        ));
        assert!(issuers_match(
            "https://Auth.Dev.Aspect.Build",
            "http://auth.dev.aspect.build"
        ));
        // The scheme strip is case-insensitive too.
        assert!(issuers_match(
            "HTTPS://auth.dev.aspect.build",
            "auth.dev.aspect.build"
        ));
        assert!(!issuers_match(
            "https://auth.dev.aspect.build",
            "https://auth.prod.aspect.build"
        ));
    }

    /// The wire contract with the deployment's `/.well-known/oauth-protected-resource`
    /// document (see aspect-build/silo#11571): `aspect_bes_results_url` is top-level,
    /// beside `aspect_endpoints`, because it is a full URL rather than a bare host.
    /// Parsing it by the wrong name would silently drop the Web UI link, so assert the
    /// JSON shape rather than only the struct.
    fn nested(issuer: &str, client_id: &str) -> AspectAuthServer {
        AspectAuthServer {
            issuer: issuer.to_string(),
            client_id: client_id.to_string(),
            scopes: vec!["openid".to_string()],
            authorize_params: BTreeMap::new(),
            token_endpoint: String::new(),
        }
    }

    /// A discovery document serving `cache` at `remote.acme.aspect.build` with the
    /// given authorization servers (nested current shape or legacy flat fields).
    fn protected_resource(
        aspect_authorization_servers: Vec<AspectAuthServer>,
        authorization_servers: Vec<&str>,
        client_id: &str,
        scopes_supported: Vec<&str>,
    ) -> ProtectedResource {
        ProtectedResource {
            resource: "https://remote.acme.aspect.build".to_string(),
            aspect_authorization_servers,
            authorization_servers: authorization_servers
                .iter()
                .map(|s| s.to_string())
                .collect(),
            client_id: client_id.to_string(),
            scopes_supported: scopes_supported.iter().map(|s| s.to_string()).collect(),
            aspect_endpoints: Endpoints {
                cache: "remote.acme.aspect.build".to_string(),
                ..Default::default()
            },
            aspect_bes_results_url: String::new(),
            aspect_login_redirect_uri: String::new(),
            resource_name: String::new(),
        }
    }

    fn configure_from(info: &ProtectedResource, issuer: Option<&str>) -> Deployment {
        let candidates = info.auth_servers();
        let selected = match resolve_auth_server(&candidates, issuer) {
            AuthServerChoice::Selected(s) => Some(s),
            AuthServerChoice::None => None,
            other => panic!(
                "expected a selectable auth server, got {}",
                match other {
                    AuthServerChoice::Ambiguous => "ambiguous",
                    AuthServerChoice::NotAdvertised => "not-advertised",
                    _ => unreachable!(),
                }
            ),
        };
        deployment_from_discovery(
            "acme".to_string(),
            "remote.acme.aspect.build",
            info,
            selected.as_ref(),
        )
    }

    #[test]
    fn parses_advertised_bes_results_url_from_discovery_json() {
        let doc = r#"{
            "resource": "https://remote.acme.aspect.build",
            "authorization_servers": ["https://acme.auth.aspect.build"],
            "client_id": "abc",
            "aspect_endpoints": {
                "cache": "remote.acme.aspect.build",
                "bes": "bes.acme.aspect.build"
            },
            "aspect_bes_results_url": "https://app.acme.aspect.build/i/"
        }"#;
        let info: ProtectedResource = serde_json::from_str(doc).unwrap();
        assert_eq!(
            info.aspect_bes_results_url,
            "https://app.acme.aspect.build/i/"
        );
        // It rides on the deployment record through the endpoints struct, unnormalized.
        let d =
            deployment_from_discovery("acme".to_string(), "remote.acme.aspect.build", &info, None);
        assert_eq!(d.endpoints.results_url, "https://app.acme.aspect.build/i/");

        // A deployment with no web UI omits the key: absent parses as empty, and
        // `bes_results_url_flag` then injects nothing.
        let no_ui = r#"{
            "resource": "https://remote.acme.aspect.build",
            "aspect_endpoints": {"cache": "remote.acme.aspect.build"}
        }"#;
        let info: ProtectedResource = serde_json::from_str(no_ui).unwrap();
        assert!(info.aspect_bes_results_url.is_empty());
    }

    #[test]
    fn deployment_from_discovery_records_issuer_client_and_all_hosts() {
        // A deployment advertising an authorization server + client_id + endpoints
        // via the legacy flat shape: recorded and loggable. hosts = configured host
        // ∪ resource ∪ every endpoint host, deduped; the typed endpoints map is
        // preserved (and its hosts are normalized to bare hosts).
        let advertised = ProtectedResource {
            resource: "https://remote.acme.aspect.build".to_string(),
            aspect_authorization_servers: vec![],
            authorization_servers: vec!["https://acme.auth.aspect.build".to_string()],
            client_id: "abc".to_string(),
            scopes_supported: vec!["openid".to_string(), "groups".to_string()],
            aspect_endpoints: Endpoints {
                cache: "https://remote.acme.aspect.build".to_string(),
                bes: "bes.acme.aspect.build".to_string(),
                exec: "https://remote.acme.aspect.build".to_string(),
                api: String::new(),
                results_url: String::new(),
            },
            aspect_bes_results_url: "https://app.acme.aspect.build/i/".to_string(),
            aspect_login_redirect_uri: String::new(),
            resource_name: String::new(),
        };
        let d = configure_from(&advertised, None);
        assert_eq!(d.issuer.as_deref(), Some("https://acme.auth.aspect.build"));
        assert_eq!(d.client_id.as_deref(), Some("abc"));
        // A BYO-IdP scope override is recorded verbatim...
        assert_eq!(d.scopes, vec!["openid".to_string(), "groups".to_string()]);
        // ...and drives the login flow unchanged. Nothing is appended on top: an
        // issuer that rejects a scope rather than ignoring it must be able to keep it
        // out by not advertising it.
        assert_eq!(
            auth_env_from(&d).unwrap().scopes,
            vec!["openid".to_string(), "groups".to_string()]
        );
        // The flat shape has no slot for authorize params, so a deployment advertising
        // only that shape carries none and the authorize URL gains nothing.
        assert!(d.authorize_params.is_empty());
        assert!(auth_env_from(&d).unwrap().authorize_params.is_empty());
        assert_eq!(
            d.hosts,
            vec![
                "remote.acme.aspect.build".to_string(),
                "bes.acme.aspect.build".to_string()
            ]
        );
        assert_eq!(d.endpoints.cache, "remote.acme.aspect.build");
        assert_eq!(d.endpoints.bes, "bes.acme.aspect.build");
        assert_eq!(d.endpoints.exec, "remote.acme.aspect.build");
        // The viewer URL comes off the top-level `aspect_bes_results_url` and is kept
        // verbatim — it is passed to --bes_results_url, not dialed, so it keeps its
        // scheme and path where the endpoint hosts above are normalized to bare hosts.
        assert_eq!(d.endpoints.results_url, "https://app.acme.aspect.build/i/");
        // ...and it is NOT an auth-gate host: the login JWT goes to gRPC endpoints,
        // not the web UI (the `hosts` assertion above already covers the full set).
        assert!(!d.hosts.iter().any(|h| h.contains("app.acme")));
        assert!(auth_env_from(&d).is_ok());

        // An endpoint that advertises no authorization server: hosts recorded, but
        // not loggable. No exec advertised → exec stays empty.
        let bare = ProtectedResource {
            resource: "https://remote.acme.aspect.build".to_string(),
            aspect_authorization_servers: vec![],
            authorization_servers: vec![],
            client_id: String::new(),
            scopes_supported: vec![],
            aspect_endpoints: Endpoints {
                cache: "remote.acme.aspect.build".to_string(),
                bes: "bes.acme.aspect.build".to_string(),
                exec: String::new(),
                api: String::new(),
                results_url: String::new(),
            },
            // A deployment with no web UI omits it entirely.
            aspect_bes_results_url: String::new(),
            aspect_login_redirect_uri: String::new(),
            resource_name: String::new(),
        };
        let d = configure_from(&bare, None);
        assert!(d.issuer.is_none() && d.client_id.is_none());
        assert_eq!(
            d.hosts,
            vec![
                "remote.acme.aspect.build".to_string(),
                "bes.acme.aspect.build".to_string()
            ]
        );
        assert!(d.endpoints.exec.is_empty());
        assert!(auth_env_from(&d).is_err());
    }

    #[test]
    fn auth_servers_prefers_nested_over_legacy_flat_fields() {
        // The current nested shape wins over the flat legacy fields (which a
        // transitional server may still populate alongside).
        let info = protected_resource(
            vec![AspectAuthServer {
                issuer: "https://auth.dev.aspect.build".to_string(),
                client_id: "nested-client".to_string(),
                scopes: vec!["openid".to_string(), "email".to_string()],
                authorize_params: BTreeMap::new(),
                token_endpoint: String::new(),
            }],
            vec!["https://legacy.auth.aspect.build"],
            "legacy-client",
            vec!["openid"],
        );
        let servers = info.auth_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].issuer, "https://auth.dev.aspect.build");
        assert_eq!(servers[0].client_id, "nested-client");
        assert_eq!(
            servers[0].scopes,
            vec!["openid".to_string(), "email".to_string()]
        );
    }

    #[test]
    fn auth_servers_skips_nested_entries_missing_issuer_or_client_id() {
        // A login target needs both issuer and client_id; entries missing either
        // are dropped so a later fully-usable entry surfaces instead.
        let info = protected_resource(
            vec![
                nested("", "no-issuer"),
                nested("https://auth.partial.aspect.build", ""),
                nested("https://auth.dev.aspect.build", "good-client"),
            ],
            vec![],
            "",
            vec![],
        );
        let servers = info.auth_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].issuer, "https://auth.dev.aspect.build");
        assert_eq!(servers[0].client_id, "good-client");
    }

    #[test]
    fn auth_servers_falls_back_to_legacy_when_no_usable_nested_entry() {
        // A nested list whose only entry lacks a client_id is not usable; fall back
        // to the flat fields rather than recording an issuer-only deployment.
        let info = protected_resource(
            vec![nested("https://auth.partial.aspect.build", "")],
            vec!["https://legacy.auth.aspect.build"],
            "legacy-client",
            vec!["openid"],
        );
        let servers = info.auth_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].issuer, "https://legacy.auth.aspect.build");
        assert_eq!(servers[0].client_id, "legacy-client");
        assert_eq!(servers[0].scopes, vec!["openid".to_string()]);
    }

    #[test]
    fn resolve_auth_server_selects_sole_candidate_without_a_request() {
        let info = protected_resource(
            vec![nested("https://auth.dev.aspect.build", "the-client")],
            vec![],
            "",
            vec![],
        );
        let d = configure_from(&info, None);
        assert_eq!(d.issuer.as_deref(), Some("https://auth.dev.aspect.build"));
        assert_eq!(d.client_id.as_deref(), Some("the-client"));
    }

    #[test]
    fn resolve_auth_server_is_ambiguous_when_multiple_and_no_request() {
        let info = protected_resource(
            vec![
                nested("https://auth.dev.aspect.build", "first"),
                nested("https://auth.corp.example.com", "second"),
            ],
            vec![],
            "",
            vec![],
        );
        assert!(matches!(
            resolve_auth_server(&info.auth_servers(), None),
            AuthServerChoice::Ambiguous
        ));
    }

    #[test]
    fn resolve_auth_server_picks_requested_issuer_among_many() {
        // The requested issuer selects its paired client_id, host-tolerantly (no
        // scheme), even when it isn't the first advertised.
        let info = protected_resource(
            vec![
                nested("https://auth.dev.aspect.build", "first"),
                nested("https://auth.corp.example.com", "second"),
            ],
            vec![],
            "",
            vec![],
        );
        let d = configure_from(&info, Some("auth.corp.example.com"));
        assert_eq!(d.issuer.as_deref(), Some("https://auth.corp.example.com"));
        assert_eq!(d.client_id.as_deref(), Some("second"));
    }

    #[test]
    fn resolve_auth_server_rejects_unadvertised_issuer_even_when_sole() {
        // A requested issuer that isn't advertised is rejected rather than ignored,
        // even when the deployment offers exactly one server.
        let info = protected_resource(
            vec![nested("https://auth.dev.aspect.build", "the-client")],
            vec![],
            "",
            vec![],
        );
        assert!(matches!(
            resolve_auth_server(&info.auth_servers(), Some("https://auth.prod.aspect.build")),
            AuthServerChoice::NotAdvertised
        ));
    }

    #[test]
    fn auth_env_trims_trailing_slash() {
        let d = Deployment {
            name: "acme".to_string(),
            default: false,
            builtin: false,
            issuer: Some("https://acme.auth.aspect.build/".to_string()),
            client_id: Some("abc".to_string()),
            api_url: None,
            login_redirect_uri: None,
            hosts: vec![],
            scopes: vec![],
            endpoints: Endpoints::default(),
            authorize_params: BTreeMap::new(),
            token_endpoint: None,
            token_endpoint_from_repo: None,
        };
        // No advertised scopes → the standard OIDC login set.
        assert_eq!(auth_env_from(&d).unwrap().scopes, DEFAULT_LOGIN_SCOPES);
        assert_eq!(
            auth_env_from(&d).unwrap().domain,
            "https://acme.auth.aspect.build"
        );
    }

    /// A JWT whose payload is the given JSON object literal (header/sig are
    /// placeholders; only the payload is decoded).
    fn jwt_with_payload(payload: &str) -> String {
        format!("header.{}.sig", URL_SAFE_NO_PAD.encode(payload))
    }

    fn token_response(access_token: &str, id_token: &str) -> TokenResponse {
        TokenResponse {
            access_token: access_token.into(),
            id_token: id_token.into(),
            refresh_token: String::new(),
        }
    }

    /// Aspect Cloud's own hosts resolve to Aspect Cloud; everything else derives a
    /// deployment name from the host as before. An explicit `--name` still wins,
    /// so a separate entry for these hosts stays possible.
    #[test]
    fn aspect_cloud_hosts_resolve_to_the_account() {
        for host in [
            "api.aspect.build",
            "app.aspect.build",
            "bes.aspect.build",
            "cache.aspect.build",
            // Not resolving yet: `exec` ships with remote execution, `remote` may
            // return as a multiplexed endpoint. Listed so neither becomes a stray
            // deployment on the day it does.
            "exec.aspect.build",
            "remote.aspect.build",
            // Every service under every region, including ones not yet serving.
            "api.us.aspect.build",
            "app.us.aspect.build",
            "bes.us.aspect.build",
            "cache.us.aspect.build",
            "exec.us.aspect.build",
            "remote.us.aspect.build",
            "api.eu.aspect.build",
            "app.eu.aspect.build",
            "bes.eu.aspect.build",
            "cache.eu.aspect.build",
            "exec.eu.aspect.build",
            "remote.eu.aspect.build",
            // Case and an absolute FQDN's trailing dot are tolerated.
            "Cache.EU.Aspect.Build.",
        ] {
            assert!(
                is_aspect_cloud_host(host),
                "{host} should belong to Aspect Cloud"
            );
        }

        for host in [
            // Another Aspect Cloud deployment is its own thing.
            "remote.silo-aws.aspect.build",
            "bes.gcp.awd-gha-test-dev.aspect.build",
            // Self-hosted, and lookalikes that must not match a suffix.
            "remote.acme.example.com",
            "cache.us.aspect.build.evil.com",
            "notcache.aspect.build",
            // An unenumerated region is not assumed to be one: far likelier to be
            // another Aspect Cloud deployment than a new Aspect Cloud region.
            "cache.ap.aspect.build",
        ] {
            assert!(
                !is_aspect_cloud_host(host),
                "{host} should be its own deployment"
            );
        }
    }

    /// The account relays like any deployment once it knows where to, but keeps
    /// the access_token as its bearer — it addresses an API that validates that
    /// one, while a deployment's cache/BES edges validate the id_token. Which
    /// token is kept is independent of how the browser came back.
    #[test]
    fn the_account_relays_but_keeps_the_access_token() {
        let mut seed = aspect_cloud_deployment();
        // Seeded, so even a first login relays — no probe, nothing discovered.
        assert_eq!(
            login_redirect_uri(&seed).as_deref(),
            Some(DEFAULT_LOGIN_REDIRECT_URI)
        );
        // Discovery overrides it, exactly as it overrides the seeded client.
        seed.login_redirect_uri = Some("https://app.aspect.build/moved".to_string());
        assert_eq!(
            login_redirect_uri(&seed).as_deref(),
            Some("https://app.aspect.build/moved")
        );
        // `builtin` alone decides the bearer, independently of the relay.
        assert!(seed.builtin);
    }

    /// The relay page is named by the deployment, so Aspect Cloud takes it from a
    /// document on its own issuer and refuses one from anywhere else — the gate
    /// that already guards the adopted client.
    #[test]
    fn the_account_adopts_a_relay_only_from_its_own_issuer() {
        let seed_redirect = |issuer: &str| {
            let mut e = dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);
            e.issuer = Some(issuer.to_string());
            e.login_redirect_uri = Some("https://app.aspect.build/auth/cli/callback".to_string());
            let (merged, _) = overlay_config_sources(vec![ConfigSource {
                path: PathBuf::from("/tmp/config.json"),
                entries: vec![e],
                user: true,
            }]);
            merged
                .into_iter()
                .find(|d| d.builtin)
                .and_then(|d| d.login_redirect_uri)
        };
        assert_eq!(
            seed_redirect(DEFAULT_ISSUER).as_deref(),
            Some("https://app.aspect.build/auth/cli/callback")
        );
        // A foreign issuer may not name the relay: the seeded one stands.
        assert_eq!(
            seed_redirect("https://auth.evil.example.com").as_deref(),
            Some(DEFAULT_LOGIN_REDIRECT_URI)
        );
    }

    /// A deployment naming itself beats a name derived from DNS, but never beats a
    /// name the user typed, never claims Aspect Cloud, and never takes a name the
    /// CLI reserves for itself.
    #[test]
    fn a_deployment_may_name_itself() {
        let doc = |resource_name: &str| ProtectedResource {
            resource: "https://remote.aws.awd-cci-test-dev.aspect.build".to_string(),
            aspect_authorization_servers: Vec::new(),
            authorization_servers: Vec::new(),
            client_id: String::new(),
            scopes_supported: Vec::new(),
            aspect_endpoints: Endpoints {
                cache: "remote.aws.awd-cci-test-dev.aspect.build".to_string(),
                bes: String::new(),
                exec: String::new(),
                api: String::new(),
                results_url: String::new(),
            },
            aspect_bes_results_url: String::new(),
            aspect_login_redirect_uri: String::new(),
            resource_name: resource_name.to_string(),
        };

        assert_eq!(
            advertised_name(&doc("cci-test")).as_deref(),
            Some("cci-test")
        );
        // Surrounding whitespace is not a name.
        assert_eq!(
            advertised_name(&doc("  cci-test  ")).as_deref(),
            Some("cci-test")
        );
        assert_eq!(advertised_name(&doc("   ")), None);
        assert_eq!(advertised_name(&doc("")), None);
        // The CLI's own names are not a deployment's to take: `aspect-cloud` is
        // Aspect Cloud and `aspect` its alias, `default` the credential slot every
        // deployment files under. Aspect Cloud
        // advertises its own name, but its hosts never reach here — they resolve to
        // Aspect Cloud first; see `parses_the_aspect_cloud_document_as_served`.
        assert_eq!(advertised_name(&doc(ASPECT_CLOUD_DEPLOYMENT_NAME)), None);
        assert_eq!(advertised_name(&doc(ASPECT_CLOUD_DEPLOYMENT_ALIAS)), None);
        assert_eq!(advertised_name(&doc(DEFAULT_PROFILE)), None);

        // `^[a-z][a-z0-9-]*$` — what the charts and Terraform modules enforce, so a
        // name reaching the CLI outside it means something upstream went wrong.
        for ok in ["acme2", "a", "cci-test", "acme-cloud"] {
            assert_eq!(advertised_name(&doc(ok)).as_deref(), Some(ok), "{ok}");
        }
        for bad in [
            "Acme",      // uppercase
            "2acme",     // leading digit
            "-acme",     // leading hyphen
            "acme.dev",  // dotted, as a derived name would be
            "acme prod", // a display name, not an identifier
            "acme_prod",
            "acmé",
            "--deployment",
        ] {
            assert_eq!(advertised_name(&doc(bad)), None, "{bad}");
        }
    }

    /// The whole precedence, in order.
    #[test]
    fn a_typed_name_beats_an_advertised_one_beats_the_host() {
        let named = |resource_name: &str| ProtectedResource {
            resource: String::new(),
            aspect_authorization_servers: Vec::new(),
            authorization_servers: Vec::new(),
            client_id: String::new(),
            scopes_supported: Vec::new(),
            aspect_endpoints: Endpoints::default(),
            aspect_bes_results_url: String::new(),
            aspect_login_redirect_uri: String::new(),
            resource_name: resource_name.to_string(),
        };
        let host = "remote.aws.awd-cci-test-dev.aspect.build";

        // Typed wins over everything.
        assert_eq!(
            resolve_deployment_name(Some("mine".to_string()), host, &named("theirs")),
            ("mine".to_string(), false)
        );
        // Advertised beats the host.
        assert_eq!(
            resolve_deployment_name(None, host, &named("cci-test")),
            ("cci-test".to_string(), false)
        );
        // Nothing advertised → derived from the host, as before.
        assert_eq!(
            resolve_deployment_name(None, host, &named("")),
            ("aws.awd-cci-test-dev".to_string(), false)
        );
        // An Aspect Cloud host is Aspect Cloud, whatever it calls itself.
        assert_eq!(
            resolve_deployment_name(None, "cache.aspect.build", &named("Aspect Cloud")),
            (ASPECT_CLOUD_DEPLOYMENT_NAME.to_string(), true)
        );
        // Typing Aspect Cloud's name claims it.
        assert_eq!(
            resolve_deployment_name(
                Some(ASPECT_CLOUD_DEPLOYMENT_NAME.to_string()),
                host,
                &named("x")
            ),
            (ASPECT_CLOUD_DEPLOYMENT_NAME.to_string(), true)
        );
        // A document may not claim Aspect Cloud by naming it.
        assert_eq!(
            resolve_deployment_name(None, host, &named(ASPECT_CLOUD_DEPLOYMENT_NAME)),
            ("aws.awd-cci-test-dev".to_string(), false)
        );
    }

    /// The Aspect Cloud document as served, verbatim. Pins the CLI against the
    /// shape silo publishes: no flat `client_id` or `scopes_supported`, a `resource`
    /// matching the origin, and every field the CLI depends on behind `aspect_`.
    #[test]
    fn parses_the_aspect_cloud_document_as_served() {
        let doc = r#"{
            "aspect_authorization_servers": [
                {
                    "client_id": "efcf21f7-ebdc-4ffa-9f93-12129dbfdc44",
                    "issuer": "https://auth.aspect.build",
                    "scopes": ["openid", "profile", "email", "offline_access"]
                }
            ],
            "aspect_bes_results_url": "https://app.aspect.build/i/",
            "aspect_endpoints": {
                "api": "api.aspect.build",
                "bes": "bes.aspect.build",
                "cache": "cache.aspect.build"
            },
            "aspect_login_redirect_uri": "https://app.aspect.build/auth/cli/callback",
            "authorization_servers": ["https://auth.aspect.build"],
            "bearer_methods_supported": ["header"],
            "resource": "https://bes.aspect.build",
            "resource_name": "aspect-cloud"
        }"#;
        let parsed: ProtectedResource = serde_json::from_str(doc).unwrap();

        // The nested form carries the login config; the flat fields are gone, and
        // the fallback that reads them is never reached while it is present.
        assert_eq!(parsed.client_id, "");
        assert!(parsed.scopes_supported.is_empty());
        let servers = parsed.auth_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].client_id, DEFAULT_CLIENT_ID);
        assert_eq!(servers[0].issuer, DEFAULT_ISSUER);

        assert_eq!(
            parsed.aspect_login_redirect_uri,
            "https://app.aspect.build/auth/cli/callback"
        );
        assert!(parsed.aspect_endpoints.serves_build_endpoints());

        // Aspect Cloud calls itself what the CLI now calls it, so the served
        // document and `ASPECT_CLOUD_DEPLOYMENT_NAME` agree.
        assert_eq!(parsed.resource_name, ASPECT_CLOUD_DEPLOYMENT_NAME);
        // Its hosts resolve to Aspect Cloud without consulting the advertised name —
        // identity is the `builtin` flag, not the string — and the name is reserved,
        // so a host that is *not* Aspect Cloud's cannot claim it either.
        assert_eq!(advertised_name(&parsed), None);
        assert_eq!(
            resolve_deployment_name(None, "bes.aspect.build", &parsed),
            (ASPECT_CLOUD_DEPLOYMENT_NAME.to_string(), true)
        );
    }

    /// Aspect Cloud is usable before a first login: the seed alone advertises the
    /// endpoints Bazel needs, so `aspect setup bazelrc` on a fresh machine has a
    /// deployment to point at and `--remote` has somewhere to go. Only the
    /// credential is missing until someone logs in.
    #[test]
    fn the_seed_advertises_aspect_clouds_endpoints_with_nothing_configured() {
        let (merged, shadowed) = overlay_config_sources(vec![]);

        assert_eq!(merged.len(), 1);
        let seed = &merged[0];
        assert!(seed.builtin && seed.default);
        assert_eq!(seed.endpoints.cache, DEFAULT_CACHE_HOST);
        assert_eq!(seed.endpoints.bes, DEFAULT_BES_HOST);
        assert_eq!(seed.endpoints.results_url, DEFAULT_RESULTS_URL);
        // No remote executor to point an `-exec` config at, and the API host it
        // advertises is the one the compiled-in default already names.
        assert!(seed.endpoints.exec.is_empty());
        assert_eq!(
            deployment_api_base(seed).as_deref(),
            Some(DEFAULT_API_URL),
            "the advertised API host and the compiled-in API url must agree"
        );
        assert!(shadowed.is_empty());
    }

    /// Discovery replaces the seeded endpoints wholesale, so an edge Aspect Cloud
    /// has dropped disappears — but an entry that advertises none is not a
    /// discovery record, and must not blank out hosts the CLI knows.
    #[test]
    fn an_endpointless_entry_leaves_the_seeded_endpoints_alone() {
        let mut discovered = dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);
        discovered.endpoints.cache = "cache.eu.aspect.build".to_string();
        let (merged, _) = overlay_config_sources(vec![src("/config.json", vec![discovered], true)]);
        assert_eq!(merged[0].endpoints.cache, "cache.eu.aspect.build");
        assert!(
            merged[0].endpoints.bes.is_empty(),
            "a discovery record replaces the set rather than merging into it"
        );

        let mut endpointless = dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);
        endpointless.endpoints = Endpoints::default();
        let (merged, _) =
            overlay_config_sources(vec![src("/config.json", vec![endpointless], true)]);
        assert_eq!(merged[0].endpoints.cache, DEFAULT_CACHE_HOST);
        assert_eq!(merged[0].endpoints.bes, DEFAULT_BES_HOST);
    }

    /// A `config.json` entry under the alias must fold into the seed rather than
    /// appear beside it as a second deployment claiming Aspect Cloud's hosts.
    #[test]
    fn a_config_entry_under_the_alias_folds_into_the_seed() {
        let mut aliased = dep(ASPECT_CLOUD_DEPLOYMENT_ALIAS, false);
        aliased.hosts = vec!["cache.aspect.build".to_string()];
        aliased.endpoints.cache = "cache.aspect.build".to_string();

        let (merged, shadowed) = overlay_config_sources(vec![src(
            "/home/u/.aspect/config.json",
            vec![aliased],
            true,
        )]);

        // Absorbed, not listed: one entry, and it is the seed under its own name.
        assert_eq!(merged.len(), 1);
        assert!(merged[0].builtin);
        assert_eq!(merged[0].name, ASPECT_CLOUD_DEPLOYMENT_NAME);
        assert_eq!(merged[0].endpoints.cache, "cache.aspect.build");
        // Absorbing is not shadowing, so nothing is reported against the file.
        assert!(shadowed.is_empty());

        // The alias addresses Aspect Cloud too, so an explicit one resolves to the
        // canonical entry rather than recording a stray deployment.
        assert!(names_aspect_cloud(ASPECT_CLOUD_DEPLOYMENT_ALIAS));
    }

    /// A deployment's own advertised redirect wins over anything the CLI would
    /// derive: which host and path serve the relay is the deployment's business,
    /// and guessing is what forces a release every time one moves.
    #[test]
    fn an_advertised_login_redirect_is_used_verbatim() {
        let mut d = dep("acme", false);
        d.hosts = vec!["app.example".to_string()];
        d.endpoints = Endpoints {
            cache: "cache.example".to_string(),
            bes: "bes.example".to_string(),
            exec: String::new(),
            api: String::new(),
            results_url: String::new(),
        };

        // Advertised: used as given, path and all, in preference to the edge the
        // fallback would have picked.
        d.login_redirect_uri = Some("https://app.example/cli/callback".to_string());
        assert_eq!(
            login_redirect_uri(&d).as_deref(),
            Some("https://app.example/cli/callback")
        );

        // Absent: derived exactly as before the field existed.
        d.login_redirect_uri = None;
        assert_eq!(
            login_redirect_uri(&d).as_deref(),
            Some("https://cache.example/oauth2/callback")
        );
        // An empty string is an absent field, not an override.
        d.login_redirect_uri = Some(String::new());
        assert_eq!(
            login_redirect_uri(&d).as_deref(),
            Some("https://cache.example/oauth2/callback")
        );

        // The authorization code lands at this URI and the document is
        // server-controlled, so a plaintext one is refused and the derived URI
        // stands — the rule `resolve_oidc_endpoints` applies to a token endpoint.
        d.login_redirect_uri = Some("http://app.example/cli/callback".to_string());
        assert_eq!(
            login_redirect_uri(&d).as_deref(),
            Some("https://cache.example/oauth2/callback")
        );
    }

    /// The advertised URI survives the round trip through `config.json`, so a
    /// login long after `configure` still bounces where the deployment asked.
    #[test]
    fn an_advertised_login_redirect_round_trips_through_the_config_file() {
        let doc = ProtectedResource {
            resource: "https://cache.acme.example".to_string(),
            aspect_authorization_servers: Vec::new(),
            authorization_servers: vec!["https://acme.auth.example".to_string()],
            client_id: "abc".to_string(),
            scopes_supported: Vec::new(),
            aspect_endpoints: Endpoints {
                cache: "cache.acme.example".to_string(),
                bes: "bes.acme.example".to_string(),
                exec: String::new(),
                api: String::new(),
                results_url: String::new(),
            },
            aspect_bes_results_url: String::new(),
            aspect_login_redirect_uri: "https://app.acme.example/cli/callback".to_string(),
            resource_name: String::new(),
        };
        let server = doc.auth_servers().into_iter().next();
        let recorded = deployment_from_discovery(
            "acme".to_string(),
            "app.acme.example",
            &doc,
            server.as_ref(),
        );
        assert_eq!(
            recorded.login_redirect_uri.as_deref(),
            Some("https://app.acme.example/cli/callback")
        );

        let json = serde_json::to_string(&recorded).unwrap();
        let reloaded: Deployment = serde_json::from_str(&json).unwrap();
        assert_eq!(
            login_redirect_uri(&reloaded).as_deref(),
            Some("https://app.acme.example/cli/callback")
        );

        // A document without the field writes no key at all, and still derives.
        let older = ProtectedResource {
            aspect_login_redirect_uri: String::new(),
            ..doc
        };
        let recorded = deployment_from_discovery(
            "acme".to_string(),
            "app.acme.example",
            &older,
            server.as_ref(),
        );
        assert!(recorded.login_redirect_uri.is_none());
        let json = serde_json::to_string(&recorded).unwrap();
        assert!(!json.contains("login_redirect_uri"));
        let reloaded: Deployment = serde_json::from_str(&json).unwrap();
        assert_eq!(
            login_redirect_uri(&reloaded).as_deref(),
            Some("https://cache.acme.example/oauth2/callback")
        );
    }

    /// A login bounces through the deployment's machine edge, not necessarily the
    /// host it was configured from: only the cache/BES edges serve the
    /// `/oauth2/callback` relay page. Prefer the cache, then the BES.
    #[test]
    fn the_login_callback_goes_to_a_machine_edge() {
        let with_endpoints = |cache: &str, bes: &str, configured: &str| {
            let mut d = dep("acme", false);
            d.hosts = vec![configured.to_string()];
            d.endpoints = Endpoints {
                cache: cache.to_string(),
                bes: bes.to_string(),
                exec: String::new(),
                api: String::new(),
                results_url: String::new(),
            };
            d
        };

        // Configured from the web UI host → the callback still goes to the cache.
        assert_eq!(
            callback_host(&with_endpoints(
                "cache.example",
                "bes.example",
                "app.example"
            ))
            .as_deref(),
            Some("cache.example")
        );
        // No cache advertised → the BES serves the relay too.
        assert_eq!(
            callback_host(&with_endpoints("", "bes.example", "app.example")).as_deref(),
            Some("bes.example")
        );
        // No endpoints map at all — an older discovery document or a hand-written
        // entry — keeps the previous behaviour of using the configured host.
        let mut bare = dep("acme", false);
        bare.hosts = vec!["remote.example".to_string()];
        bare.endpoints = Endpoints::default();
        assert_eq!(callback_host(&bare).as_deref(), Some("remote.example"));

        // Nothing to bounce through at all: the caller falls back to the cloud flow.
        let mut empty = dep("acme", false);
        empty.hosts = Vec::new();
        empty.endpoints = Endpoints::default();
        assert_eq!(callback_host(&empty), None);

        // A hand-written entry may carry a URL rather than a bare host.
        let urlish = with_endpoints("https://cache.example/path", "", "app.example");
        assert_eq!(callback_host(&urlish).as_deref(), Some("cache.example"));
    }

    /// A deployment whose cache and BES sit on a private network advertises only
    /// its web UI. That is still a deployment, and one it can log in to when it
    /// names a client, but it serves no build endpoint and so is not Aspect Cloud.
    #[test]
    fn a_web_ui_only_deployment_is_a_deployment_but_not_aspect_cloud() {
        let viewer = ProtectedResource {
            resource: "https://app.acme.example.com/api/v1".to_string(),
            aspect_authorization_servers: Vec::new(),
            authorization_servers: vec!["https://acme.okta.com".to_string()],
            client_id: String::new(),
            scopes_supported: Vec::new(),
            aspect_endpoints: Endpoints {
                results_url: "https://app.acme.example.com".to_string(),
                ..Endpoints::default()
            },
            aspect_bes_results_url: String::new(),
            aspect_login_redirect_uri: String::new(),
            resource_name: String::new(),
        };
        assert_eq!(configure_refusal(&viewer.aspect_endpoints, false), None);
        assert_eq!(
            configure_refusal(&viewer.aspect_endpoints, true),
            Some("no_build_endpoints")
        );
        // An issuer with no client is no login target; with one, it is.
        assert!(viewer.auth_servers().is_empty());
        let loggable = ProtectedResource {
            client_id: "client".to_string(),
            ..viewer
        };
        assert_eq!(loggable.auth_servers().len(), 1);

        // The web UI it advertises is what gets recorded, so `auth status` and
        // `aspect mcp` can find it.
        let deployment = deployment_from_discovery(
            "acme".to_string(),
            "app.acme.example.com",
            &loggable,
            loggable.auth_servers().first(),
        );
        assert_eq!(
            deployment.endpoints.results_url,
            "https://app.acme.example.com"
        );
        assert_eq!(deployment.hosts, vec!["app.acme.example.com"]);

        // The top-level viewer URL wins when both are advertised.
        let with_viewer = ProtectedResource {
            aspect_bes_results_url: "https://app.acme.example.com/i/".to_string(),
            ..loggable
        };
        let deployment = deployment_from_discovery(
            "acme".to_string(),
            "app.acme.example.com",
            &with_viewer,
            None,
        );
        assert_eq!(
            deployment.endpoints.results_url,
            "https://app.acme.example.com/i/"
        );

        // Beside a BES the origin is no stand-in, since it would be paired with
        // that BES as `--bes_results_url`.
        let with_bes = ProtectedResource {
            aspect_bes_results_url: String::new(),
            aspect_endpoints: Endpoints {
                bes: "bes.acme.example.com".to_string(),
                results_url: "https://app.acme.example.com".to_string(),
                ..Endpoints::default()
            },
            ..with_viewer
        };
        let deployment =
            deployment_from_discovery("acme".to_string(), "app.acme.example.com", &with_bes, None);
        assert_eq!(deployment.endpoints.results_url, "");
    }

    /// Which `aspect_endpoints` maps `configure` records, as a deployment and as
    /// Aspect Cloud.
    #[test]
    fn configure_refusal_by_endpoint_set() {
        let only = |set: fn(&mut Endpoints)| {
            let mut e = Endpoints::default();
            set(&mut e);
            e
        };
        let cases: [(&str, Endpoints, Option<&str>, Option<&str>); 6] = [
            (
                "empty",
                Endpoints::default(),
                Some("not_a_deployment"),
                Some("not_a_deployment"),
            ),
            (
                "results_url",
                only(|e| e.results_url = "https://app.x".into()),
                None,
                Some("no_build_endpoints"),
            ),
            (
                "api",
                only(|e| e.api = "api.x".into()),
                None,
                Some("no_build_endpoints"),
            ),
            ("cache", only(|e| e.cache = "cache.x".into()), None, None),
            ("bes", only(|e| e.bes = "bes.x".into()), None, None),
            ("exec", only(|e| e.exec = "exec.x".into()), None, None),
        ];
        for (label, endpoints, as_deployment, as_aspect_cloud) in cases {
            assert_eq!(
                configure_refusal(&endpoints, false),
                as_deployment,
                "{label} as a deployment"
            );
            assert_eq!(
                configure_refusal(&endpoints, true),
                as_aspect_cloud,
                "{label} as Aspect Cloud"
            );
        }
    }

    /// Aspect Cloud is resolved from the host as well as from `--name`, so a bare
    /// `configure` of an Aspect Cloud host that serves only a viewer is refused,
    /// and naming a customer's web UI as a deployment of its own is not.
    #[test]
    fn a_web_ui_only_host_is_refused_wherever_it_resolves_to_aspect_cloud() {
        let viewer = ProtectedResource {
            resource: String::new(),
            aspect_authorization_servers: Vec::new(),
            authorization_servers: Vec::new(),
            client_id: String::new(),
            scopes_supported: Vec::new(),
            aspect_endpoints: Endpoints {
                results_url: "https://app.example".to_string(),
                ..Endpoints::default()
            },
            aspect_bes_results_url: String::new(),
            aspect_login_redirect_uri: String::new(),
            resource_name: String::new(),
        };
        let refusal = |name: Option<&str>, host: &str| {
            let (_, aspect_cloud) =
                resolve_deployment_name(name.map(str::to_string), host, &viewer);
            configure_refusal(&viewer.aspect_endpoints, aspect_cloud)
        };
        assert_eq!(
            refusal(None, "app.aspect.build"),
            Some("no_build_endpoints")
        );
        assert_eq!(
            refusal(Some(ASPECT_CLOUD_DEPLOYMENT_ALIAS), "app.acme.example.com"),
            Some("no_build_endpoints")
        );
        assert_eq!(refusal(None, "app.acme.example.com"), None);
        assert_eq!(refusal(Some("acme"), "app.aspect.build"), None);
    }

    /// Re-configuring through a web UI that advertises no build endpoint keeps the
    /// cache, BES, hosts and viewer URL recorded through the remote-cache host, while
    /// a refresh that does advertise build endpoints replaces them.
    #[test]
    fn a_web_ui_refresh_keeps_the_recorded_build_endpoints() {
        let mut existing = vec![through_cache("acme")];
        assert!(upsert_deployment(&mut existing, through_web_ui("acme"), false).unwrap());

        let kept = &existing[0];
        assert_eq!(kept.endpoints.cache, "cache.acme.example.com");
        assert_eq!(kept.endpoints.bes, "bes.acme.example.com");
        // The bare origin is no viewer prefix for the kept BES.
        assert_eq!(
            kept.endpoints.results_url,
            "https://app.acme.example.com/i/"
        );
        assert_eq!(
            kept.hosts,
            vec![
                "app.acme.example.com",
                "remote.acme.example.com",
                "cache.acme.example.com",
                "bes.acme.example.com"
            ]
        );

        let mut moved = dep("acme", false);
        moved.endpoints = Endpoints {
            cache: "cache2.acme.example.com".to_string(),
            ..Endpoints::default()
        };
        upsert_deployment(&mut existing, moved, false).unwrap();
        assert_eq!(existing[0].endpoints.cache, "cache2.acme.example.com");
        assert_eq!(existing[0].endpoints.bes, "");
    }

    /// A deployment recorded through its remote-cache host with no viewer keeps
    /// the web UI origin a refresh through that UI finds, since it is the only one
    /// `aspect mcp` can reach, along with the recorded cache and BES.
    #[test]
    fn a_web_ui_refresh_keeps_its_origin_when_no_viewer_was_recorded() {
        let mut recorded = through_cache("acme");
        recorded.endpoints.results_url = String::new();
        let mut existing = vec![recorded];
        upsert_deployment(&mut existing, through_web_ui("acme"), false).unwrap();

        let kept = &existing[0];
        assert_eq!(kept.endpoints.results_url, "https://app.acme.example.com");
        assert_eq!(kept.endpoints.cache, "cache.acme.example.com");
        assert_eq!(kept.endpoints.bes, "bes.acme.example.com");
    }

    /// A name reused for another login inherits nothing, so its token is never
    /// handed to the old deployment's cache. Neither does a refresh with no login
    /// at all, since nothing then ties it to the recorded deployment.
    #[test]
    fn a_web_ui_refresh_on_another_login_keeps_nothing() {
        let cases: [(&str, fn(&mut Deployment)); 3] = [
            ("another issuer", |d| {
                d.issuer = Some("https://other.example.com".to_string())
            }),
            ("another client", |d| {
                d.client_id = Some("other-client".to_string())
            }),
            ("no login", |d| {
                d.issuer = None;
                d.client_id = None;
            }),
        ];
        for (label, change) in cases {
            let mut existing = vec![through_cache("acme")];
            let mut elsewhere = through_web_ui("acme");
            change(&mut elsewhere);
            upsert_deployment(&mut existing, elsewhere, false).unwrap();

            let replaced = &existing[0];
            assert!(!replaced.endpoints.serves_build_endpoints(), "{label}");
            assert_eq!(
                replaced.endpoints.results_url, "https://app.acme.example.com",
                "{label}"
            );
            assert_eq!(replaced.hosts, vec!["app.acme.example.com"], "{label}");
        }
    }

    /// `name` as configured through its remote-cache host: cache and BES, and the
    /// viewer URL paired with that BES.
    fn through_cache(name: &str) -> Deployment {
        let mut d = dep(name, true);
        d.endpoints = Endpoints {
            cache: "cache.acme.example.com".to_string(),
            bes: "bes.acme.example.com".to_string(),
            results_url: "https://app.acme.example.com/i/".to_string(),
            ..Endpoints::default()
        };
        d.hosts = vec![
            "remote.acme.example.com".to_string(),
            "cache.acme.example.com".to_string(),
            "bes.acme.example.com".to_string(),
        ];
        d
    }

    /// `name` as discovered through a web UI that advertises only its origin.
    fn through_web_ui(name: &str) -> Deployment {
        let mut d = dep(name, false);
        d.endpoints = Endpoints {
            results_url: "https://app.acme.example.com".to_string(),
            ..Endpoints::default()
        };
        d.hosts = vec!["app.acme.example.com".to_string()];
        d
    }

    /// The account's own name is writable when the caller asks for it by name —
    /// that entry enriches the seed rather than shadowing it, which is what
    /// `configure --name aspect` is for. A name that merely derives to it is still
    /// refused, and `default` is refused either way: it is a credential-store key,
    /// so an entry under it would share Aspect Cloud's slot.
    ///
    /// What keeps Aspect Cloud safe is not this check but the issuer pin in
    /// `configure_deployment` — see
    /// `the_account_only_absorbs_endpoints_on_its_own_issuer`.
    #[test]
    fn the_account_name_is_writable_only_when_asked_for_by_name() {
        let account = || dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);
        assert!(upsert_deployment(&mut Vec::new(), account(), true).is_ok());
        assert!(upsert_deployment(&mut Vec::new(), account(), false).is_err());
        // The credential slot is refused however it is asked for.
        assert!(upsert_deployment(&mut Vec::new(), dep(DEFAULT_PROFILE, false), true).is_err());
    }

    /// The entry `configure_default` writes enriches the seed rather than
    /// shadowing it: Aspect Cloud keeps its identity and gains the endpoints, so
    /// `auth status` shows one Aspect entry and `--remote` resolves it.
    #[test]
    fn an_account_named_entry_merges_into_the_seed() {
        let mut entry = dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);
        entry.hosts = vec!["remote.app.aspect.build".to_string()];
        entry.endpoints = Endpoints {
            cache: "remote.app.aspect.build".to_string(),
            bes: "bes.app.aspect.build".to_string(),
            exec: String::new(),
            api: String::new(),
            results_url: String::new(),
        };
        // A hand-edited file could also carry identity fields; they must not win.
        entry.issuer = Some("https://auth.evil.example.com".to_string());
        entry.client_id = Some("hijacked".to_string());

        let (merged, shadowed) = overlay_config_sources(vec![ConfigSource {
            path: PathBuf::from("/tmp/config.json"),
            entries: vec![entry],
            user: true,
        }]);

        // One Aspect entry, not two, and it is still the seed.
        assert_eq!(
            merged
                .iter()
                .filter(|d| d.name == ASPECT_CLOUD_DEPLOYMENT_NAME)
                .count(),
            1
        );
        assert!(shadowed.is_empty());
        let seed = merged.iter().find(|d| d.builtin).unwrap();
        assert_eq!(seed.endpoints.cache, "remote.app.aspect.build");
        assert_eq!(seed.endpoints.bes, "bes.app.aspect.build");
        // The issuer stays the seed's — the file may extend Aspect Cloud, never
        // redirect its login — and a client offered alongside a foreign issuer is
        // refused with it.
        assert_eq!(seed.issuer.as_deref(), Some(DEFAULT_ISSUER));
        assert_eq!(seed.client_id.as_deref(), Some(DEFAULT_CLIENT_ID));
        assert_eq!(seed.api_url.as_deref(), Some(DEFAULT_API_URL));
    }

    /// A client discovered from Aspect Cloud's own issuer *is* adopted, which is
    /// what lets the deployed client rotate without a CLI release. The compiled-in
    /// one is the fallback for before discovery has run.
    #[test]
    fn the_account_adopts_a_client_discovered_on_its_own_issuer() {
        let entry_with = |issuer: &str, client_id: &str| {
            let mut e = dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);
            e.issuer = Some(issuer.to_string());
            e.client_id = Some(client_id.to_string());
            e
        };
        let seed_client = |entry: Deployment| {
            let (merged, _) = overlay_config_sources(vec![ConfigSource {
                path: PathBuf::from("/tmp/config.json"),
                entries: vec![entry],
                user: true,
            }]);
            merged
                .into_iter()
                .find(|d| d.builtin)
                .and_then(|d| d.client_id)
                .unwrap()
        };

        // Same issuer → the advertised client wins.
        assert_eq!(
            seed_client(entry_with(DEFAULT_ISSUER, "rotated-client")),
            "rotated-client"
        );
        // Trailing slash and case still name the same issuer.
        assert_eq!(
            seed_client(entry_with("HTTPS://Auth.Aspect.Build/", "rotated-client")),
            "rotated-client"
        );
        // Another issuer → refused; the compiled-in client stands.
        assert_eq!(
            seed_client(entry_with(
                "https://auth.evil.example.com",
                "rotated-client"
            )),
            DEFAULT_CLIENT_ID
        );
        // An empty client is not an override.
        assert_eq!(
            seed_client(entry_with(DEFAULT_ISSUER, "")),
            DEFAULT_CLIENT_ID
        );
    }

    /// Anything recorded under Aspect Cloud's name — a bare login's discovery or
    /// an explicit `configure --name aspect` — takes the endpoint's PKCE client
    /// but not its issuer. `hosts` is the auth gate, so a host on a different
    /// issuer would be handed Aspect Cloud's own bearer; pinning keeps Aspect Cloud
    /// absorbing endpoints only from deployments that share its issuer.
    #[test]
    fn the_account_only_absorbs_endpoints_on_its_own_issuer() {
        let doc = |issuer: &str, client_id: &str| ProtectedResource {
            resource: format!("https://{DEFAULT_DISCOVERY_HOST}"),
            aspect_authorization_servers: vec![AspectAuthServer {
                issuer: issuer.to_string(),
                client_id: client_id.to_string(),
                scopes: vec!["openid".to_string()],
                authorize_params: BTreeMap::new(),
                token_endpoint: String::new(),
            }],
            authorization_servers: Vec::new(),
            client_id: String::new(),
            scopes_supported: Vec::new(),
            aspect_endpoints: Endpoints {
                cache: DEFAULT_DISCOVERY_HOST.to_string(),
                bes: "bes.app.aspect.build".to_string(),
                exec: String::new(),
                api: String::new(),
                results_url: String::new(),
            },
            aspect_bes_results_url: String::new(),
            aspect_login_redirect_uri: String::new(),
            resource_name: String::new(),
        };

        // The advertised client_id is adopted, which is what lets the client ID be
        // rotated server-side without a CLI release.
        let advertised = doc(DEFAULT_ISSUER, "new-client-id");
        match resolve_auth_server(&advertised.auth_servers(), Some(DEFAULT_ISSUER)) {
            AuthServerChoice::Selected(s) => assert_eq!(s.client_id, "new-client-id"),
            _ => panic!("Aspect Cloud's own issuer should resolve"),
        }

        // A host on some other issuer records nothing, so it can never be handed
        // Aspect Cloud's credential.
        let hijacked = doc("https://auth.evil.example.com", "new-client-id");
        assert!(matches!(
            resolve_auth_server(&hijacked.auth_servers(), Some(DEFAULT_ISSUER)),
            AuthServerChoice::NotAdvertised
        ));
    }

    /// The invariant every endpoint-credential lookup rests on: a host resolves to
    /// its deployment's name, and that name is the credential-store key. Getting it
    /// wrong sends a build to an endpoint with no credential at all.
    #[test]
    fn an_endpoint_resolves_to_the_key_its_deployment_filed_under() {
        let _guard = profile_env_guard();
        // The seed as it comes, with no config file behind it: it states its own
        // cache, so it owns it.
        let deployments = vec![aspect_cloud_deployment(), dep("acme", false)];

        let cloud = deployment_for_host(&deployments, "cache.aspect.build").expect("owned");
        assert_eq!(cloud.name, ASPECT_CLOUD_DEPLOYMENT_NAME);
        // With no $ASPECT_AUTH_PROFILE override in play (see the guard above).
        assert_eq!(login_profile_for(cloud), cloud.name);

        let acme = deployment_for_host(&deployments, "remote.acme.aspect.build").expect("owned");
        assert_eq!(login_profile_for(acme), acme.name);

        assert!(deployment_for_host(&deployments, "cache.example.com").is_none());
    }

    /// Aspect Cloud owns the endpoints it states, with nothing configured — the
    /// whole of what a CI runner has after an `--with-api-token` login. Unowned,
    /// they are a third party's: the credential helper hands them nothing and the
    /// build talks to them with no Authorization header.
    #[test]
    fn aspect_cloud_owns_the_endpoints_it_states() {
        let seed = [aspect_cloud_deployment()];
        for host in [DEFAULT_CACHE_HOST, DEFAULT_BES_HOST] {
            let owner = deployment_for_host(&seed, host)
                .unwrap_or_else(|| panic!("{host} is Aspect Cloud's own endpoint"));
            assert_eq!(owner.name, ASPECT_CLOUD_DEPLOYMENT_NAME);
        }
        // Exactly those hosts. A single-tenant deployment sits on the same domain,
        // and a suffix match would hand Aspect Cloud's credential to its cache.
        assert!(deployment_for_host(&seed, "remote.acme.aspect.build").is_none());
    }

    /// Ownership covers what Bazel dials and nothing else: the API host is
    /// reached with the credential directly, and the viewer URL is not dialed at
    /// all, so neither belongs to the gate that decides what receives a token.
    #[test]
    fn endpoint_hosts_are_the_bazel_facing_ones() {
        let hosts = endpoint_hosts(&Endpoints {
            cache: "shared.example".to_string(),
            bes: "shared.example".to_string(),
            exec: "exec.example".to_string(),
            api: "api.example".to_string(),
            results_url: "https://app.example/i/".to_string(),
        });

        // Deduped, in the order stated.
        assert_eq!(hosts, vec!["shared.example", "exec.example"]);
        assert!(endpoint_hosts(&Endpoints::default()).is_empty());
    }

    /// A config entry that says nothing about hosts leaves the seed's own in
    /// place, so an entry naming Aspect Cloud to set one field — a rotated
    /// `client_id`, say — cannot un-own its cache and BES as a side effect.
    #[test]
    fn a_config_entry_that_names_no_hosts_keeps_the_seeds_own() {
        let mut entry = dep(ASPECT_CLOUD_DEPLOYMENT_NAME, false);
        entry.issuer = Some(DEFAULT_ISSUER.to_string());
        entry.client_id = Some("rotated-client-id".to_string());
        entry.hosts = Vec::new();

        let mut seed = aspect_cloud_deployment();
        merge_into_seed(&mut seed, entry);

        assert_eq!(seed.client_id.as_deref(), Some("rotated-client-id"));
        assert_eq!(seed.hosts, aspect_cloud_deployment().hosts);
    }

    /// `$ASPECT_API_TOKEN` is exchanged against Aspect Cloud's issuer, so it stands
    /// in for Aspect Cloud's credential and no other. Getting this wrong breaks CI
    /// logins silently, since CI sets the env var and never notices a credential
    /// was not used.
    #[test]
    fn the_api_token_env_stands_in_for_aspect_cloud_only() {
        let _guard = profile_env_guard();
        // The key a bare login files under is the key the env token stands in for.
        assert_eq!(
            login_profile_for(&aspect_cloud_deployment()),
            ASPECT_CLOUD_DEPLOYMENT_NAME
        );
        // And a self-hosted deployment's key is not it, so Aspect Cloud token can
        // never be handed to a deployment on another issuer.
        assert_ne!(
            login_profile_for(&dep("acme", false)),
            ASPECT_CLOUD_DEPLOYMENT_NAME
        );
    }

    /// The store's two axes stay independent: `$ASPECT_AUTH_PROFILE` chooses the
    /// profile and never the key within it. Crossing them would have one identity's
    /// credential answer for another deployment.
    ///
    /// An env var rather than a flag because the Bazel credential helper takes no
    /// flags, so it is the only thing that can steer the CLI and the helper alike.
    #[test]
    fn the_profile_env_chooses_the_profile_not_the_deployment_key() {
        let _guard = profile_env_guard();
        let saved = std::env::var(PROFILE_ENV).ok();

        // SAFETY: single-threaded test body, guarded above, restored before return.
        unsafe { std::env::set_var(PROFILE_ENV, "bob") };
        assert_eq!(resolve_profile(None), "bob");
        // The key a deployment files under is unmoved by it.
        assert_eq!(
            login_profile_for(&aspect_cloud_deployment()),
            ASPECT_CLOUD_DEPLOYMENT_NAME
        );
        assert_eq!(login_profile_for(&dep("acme", false)), "acme");
        // An explicit `--profile` still wins over the env.
        assert_eq!(resolve_profile(Some("susan")), "susan");

        match saved {
            Some(v) => unsafe { std::env::set_var(PROFILE_ENV, v) },
            None => unsafe { std::env::remove_var(PROFILE_ENV) },
        }
    }

    #[test]
    fn cloud_bearer_prefers_access_token_then_id_token() {
        // The Aspect Cloud flow (prefer_id_token = false) validates the
        // access_token, falling back to the id_token only if absent.
        assert_eq!(token_response("acc", "idt").bearer(false).unwrap(), "acc");
        assert_eq!(token_response("", "idt").bearer(false).unwrap(), "idt");
        assert!(token_response("", "").bearer(false).is_err());
    }

    #[test]
    fn endpoint_bearer_requires_id_token_and_never_downgrades() {
        // The self-hosted endpoint flow (prefer_id_token = true) validates the
        // id_token, so bearer() must return it even when an access_token is also
        // present...
        assert_eq!(token_response("acc", "idt").bearer(true).unwrap(), "idt");
        // ...and must error rather than downgrade to the access_token when a
        // (refresh) grant drops the id_token — the edge would 401 on it.
        assert!(token_response("acc", "").bearer(true).is_err());
    }

    #[test]
    fn from_bearer_decodes_claims_and_defaults() {
        let jwt = jwt_with_payload(r#"{"email":"u@x.io","name":"U","tenantId":"t1"}"#);
        let e = CredentialsEntry::from_bearer(
            jwt.clone(),
            "refresh".into(),
            Some("https://acme.auth.aspect.build".into()),
            Some("abc".into()),
            true,
            IssuerKind::TenantApi,
        )
        .unwrap();
        assert_eq!(e.access_token, jwt);
        assert_eq!(e.email, "u@x.io");
        assert_eq!(e.tenant_id, "t1");
        assert_eq!(e.issuer_kind, IssuerKind::TenantApi);
        assert!(e.prefer_id_token);
        assert_eq!(
            e.auth_domain.as_deref(),
            Some("https://acme.auth.aspect.build")
        );

        // A self-hosted id_token without email/tenantId decodes with empty
        // defaults (display-only) rather than failing.
        let bare = jwt_with_payload(r#"{"sub":"user-1"}"#);
        let e =
            CredentialsEntry::from_bearer(bare, String::new(), None, None, false, IssuerKind::Oidc)
                .unwrap();
        assert_eq!(e.email, "");
        assert_eq!(e.tenant_id, "");
        assert_eq!(e.name, "Unknown");
    }

    #[test]
    fn prefer_id_token_defaults_false_for_legacy_entries() {
        // Entries serialized before `prefer_id_token` existed omit the field; they
        // must load as cloud (access_token) sessions, not error.
        let json = r#"{"access_token":"a","email":"u@x.io","name":"U","tenant_id":"t"}"#;
        let e: CredentialsEntry = serde_json::from_str(json).unwrap();
        assert!(!e.prefer_id_token);
        // And it is omitted from the serialized form when false (no churn).
        let out = serde_json::to_string(&e).unwrap();
        assert!(!out.contains("prefer_id_token"));
    }

    #[test]
    fn build_authorize_url_encodes_params_and_handles_query_and_state() {
        let scopes = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // No prior query → `?` separator; no state; scopes space-joined+encoded.
        let plain = build_authorize_url(
            "https://auth.aspect.build/oauth/authorize",
            "client-1",
            "https://app.aspect.build/auth/cli/callback",
            &scopes(&["openid", "profile", "email"]),
            "chal",
            None,
            &BTreeMap::new(),
        );
        assert!(plain.starts_with("https://auth.aspect.build/oauth/authorize?client_id=client-1&"));
        assert!(
            plain.contains("redirect_uri=https%3A%2F%2Fapp.aspect.build%2Fauth%2Fcli%2Fcallback")
        );
        assert!(plain.contains("scope=openid%20profile%20email"));
        assert!(plain.contains("code_challenge_method=S256"));
        assert!(!plain.contains("state="));

        // Discovery endpoint that already has a query → `&` separator; state appended.
        let with_state = build_authorize_url(
            "https://acme.auth.aspect.build/authorize?foo=bar",
            "c/2", // reserved char must be encoded
            "https://remote.acme.aspect.build/oauth2/callback",
            &scopes(&["openid", "offline_access"]),
            "chal",
            Some("nonce.5000"),
            &BTreeMap::new(),
        );
        assert!(with_state.contains("/authorize?foo=bar&client_id=c%2F2"));
        assert!(with_state.contains("scope=openid%20offline_access"));
        assert!(with_state.ends_with("&state=nonce.5000"));
    }

    #[test]
    fn login_state_encodes_port_after_dot() {
        let s = login_state("abc123", 54321);
        assert_eq!(s, "abc123.54321");
        // The port is recoverable as the segment after the last dot.
        assert_eq!(s.rsplit('.').next(), Some("54321"));
        // A base64url nonce never contains the dot separator.
        assert!(!generate_code_verifier().contains('.'));
    }

    #[test]
    fn endpoint_host_str_extracts_bare_host() {
        assert_eq!(
            endpoint_host_str("https://remote.acme.aspect.build/x"),
            "remote.acme.aspect.build"
        );
        assert_eq!(
            endpoint_host_str("remote.acme.aspect.build:443"),
            "remote.acme.aspect.build"
        );
        assert_eq!(endpoint_host_str("user@Host.ACME.io"), "host.acme.io");
    }

    #[test]
    fn deployment_name_for_host_matches_owning_deployment() {
        let deployments = vec![aspect_cloud_deployment(), dep("acme", false)];
        // dep("acme") owns remote.acme.aspect.build.
        assert_eq!(
            deployment_name_for_host(&deployments, "remote.acme.aspect.build").as_deref(),
            Some("acme")
        );
        // Case-insensitive and dot-anchored: a sub-host of the owned host matches,
        // a lookalike does not.
        assert_eq!(
            deployment_name_for_host(&deployments, "x.Remote.ACME.aspect.build").as_deref(),
            Some("acme")
        );
        assert_eq!(
            deployment_name_for_host(&deployments, "notremote.acme.aspect.build"),
            None
        );
        // An absolute FQDN (trailing dot) still matches its owning deployment.
        assert_eq!(
            deployment_name_for_host(&deployments, "remote.acme.aspect.build.").as_deref(),
            Some("acme")
        );
        // Aspect Cloud's own BES is Aspect Cloud's, stated by the seed rather than
        // configured anywhere.
        assert_eq!(
            deployment_name_for_host(&deployments, "bes.aspect.build").as_deref(),
            Some(ASPECT_CLOUD_DEPLOYMENT_NAME)
        );
        // A host nothing claims → None (no token attached).
        assert_eq!(
            deployment_name_for_host(&deployments, "bes.example.com"),
            None
        );
    }

    #[test]
    fn upsert_preserves_default_when_replacing_current_default() {
        // Two deployments, `acme` is the default. Re-configuring `acme` with an
        // incoming record that does not claim default must keep it the default.
        let mut existing = vec![dep("acme", true), dep("emca", false)];
        let mut incoming = dep("acme", false);
        incoming.issuer = Some("https://acme.auth.aspect.build/v2".to_string());
        assert!(upsert_deployment(&mut existing, incoming, false).unwrap());
        let acme = existing.iter().find(|d| d.name == "acme").unwrap();
        assert!(acme.default, "re-configured current default stays default");
        assert_eq!(existing.iter().filter(|d| d.default).count(), 1);
    }

    /// Configuring never moves the default; only `--default` does. Aspect Cloud is
    /// a working default from the first login, so a deployment taking over on
    /// `configure` would change what every `--remote` build talks to without the
    /// user asking.
    #[test]
    fn configuring_a_deployment_does_not_take_the_default() {
        let mut existing: Vec<Deployment> = vec![];
        assert!(
            !upsert_deployment(&mut existing, dep("acme", false), false).unwrap(),
            "the first configured deployment leaves the default with Aspect Cloud"
        );
        assert!(existing.iter().all(|d| !d.default));

        // The second behaves exactly as the first: nothing about the default
        // depends on the order deployments were configured in.
        assert!(!upsert_deployment(&mut existing, dep("emca", false), false).unwrap());
        assert!(existing.iter().all(|d| !d.default));

        // `--default` is the user saying so, and takes it from whoever holds it.
        assert!(upsert_deployment(&mut existing, dep("emca", true), false).unwrap());
        assert_eq!(existing.iter().filter(|d| d.default).count(), 1);
        assert!(existing.iter().find(|d| d.name == "emca").unwrap().default);

        // A later plain configure leaves that alone.
        assert!(!upsert_deployment(&mut existing, dep("third", false), false).unwrap());
        assert!(existing.iter().find(|d| d.name == "emca").unwrap().default);
    }

    #[test]
    fn reconcile_seed_default_yields_to_configured_default() {
        // Seed loads default=true; a configured default clears it.
        let mut merged = vec![aspect_cloud_deployment(), dep("acme", true)];
        reconcile_seed_default(&mut merged);
        assert!(!merged[0].default, "seed yields to configured default");
        assert!(merged[1].default);

        // No configured default → the seed stays default (the fallback state).
        let mut none_configured = vec![aspect_cloud_deployment(), dep("acme", false)];
        reconcile_seed_default(&mut none_configured);
        assert!(none_configured[0].default, "seed is the default fallback");
    }

    #[test]
    fn apply_set_default_switches_and_clears() {
        let mut ds = vec![dep("acme", true), dep("emca", false)];

        // Switch the default to another configured deployment.
        apply_set_default(&mut ds, Some("emca")).unwrap();
        assert!(!ds[0].default && ds[1].default);

        // Selecting the built-in seed clears every configured default (no
        // configured deployment is default → seed is the fallback).
        apply_set_default(&mut ds, Some(ASPECT_CLOUD_DEPLOYMENT_NAME)).unwrap();
        assert!(ds.iter().all(|d| !d.default));

        // None also clears (the logged-out-of-default state).
        ds[0].default = true;
        apply_set_default(&mut ds, None).unwrap();
        assert!(ds.iter().all(|d| !d.default));

        // An unknown name errors and leaves the list untouched.
        ds[0].default = true;
        assert!(apply_set_default(&mut ds, Some("nope")).is_err());
        assert!(ds[0].default, "failed set_default does not mutate");

        // `default` is reserved from being *configured*, but it is not the
        // account — so `auth use default` must error like any unknown name
        // rather than silently clear every default (which would send `--remote`
        // back to Aspect Cloud while reporting success).
        ds[0].default = true;
        let err = apply_set_default(&mut ds, Some(DEFAULT_PROFILE)).unwrap_err();
        assert!(err.to_string().contains("unknown deployment"), "{err}");
        assert!(ds[0].default, "`use default` must not clear the default");
    }

    #[test]
    fn summarize_deployment_reflects_credential_and_default() {
        // Reads $ASPECT_AUTH_PROFILE through `login_profile_for`.
        let _guard = profile_env_guard();
        let jwt = jwt_with_payload(r#"{"email":"u@x.io","name":"U"}"#);
        let mut creds = HashMap::new();
        creds.insert(
            "acme".to_string(),
            CredentialsEntry::from_bearer(jwt, String::new(), None, None, false, IssuerKind::Oidc)
                .unwrap(),
        );

        // A logged-in configured deployment: identity from the credential,
        // endpoints from the record, default flag honored.
        let mut acme = dep("acme", true);
        acme.endpoints = Endpoints {
            cache: "remote.acme".to_string(),
            bes: "bes.acme".to_string(),
            exec: String::new(),
            api: String::new(),
            results_url: "https://app.acme/i/".to_string(),
        };
        let s = summarize_deployment(&acme, &creds, true);
        assert!(s.logged_in && s.default && !s.builtin);
        assert_eq!(s.email, "u@x.io");
        assert_eq!(s.cache, "remote.acme");
        assert!(s.exec.is_empty());
        // Carried through so `auth status` can show the build-result viewer; kept
        // verbatim as a URL rather than normalized to a host like the endpoints.
        assert_eq!(s.results_url, "https://app.acme/i/");

        // A logged-out deployment: credential-derived fields are empty.
        let s = summarize_deployment(&dep("other", false), &creds, true);
        assert!(!s.logged_in && s.email.is_empty() && s.status.is_empty());

        // The built-in seed is default only when nothing configured claims it.
        assert!(summarize_deployment(&aspect_cloud_deployment(), &creds, false).default);
        assert!(!summarize_deployment(&aspect_cloud_deployment(), &creds, true).default);
    }

    #[test]
    fn deployment_endpoints_come_from_config_alone() {
        // No credential store is consulted: the row carries the endpoints, the
        // default marking, and the API-token variable, nothing login-derived.
        let mut acme = dep("acme", true);
        acme.endpoints = Endpoints {
            cache: "remote.acme".to_string(),
            bes: "bes.acme".to_string(),
            exec: "exec.acme".to_string(),
            api: String::new(),
            results_url: "https://app.acme/i/".to_string(),
        };
        let e = DeploymentEndpoints::of(&acme, true);
        assert!(e.default && !e.builtin);
        assert_eq!(
            (e.cache.as_str(), e.bes.as_str(), e.exec.as_str()),
            ("remote.acme", "bes.acme", "exec.acme")
        );
        assert_eq!(e.results_url, "https://app.acme/i/");
        assert_eq!(e.api_token_env, api_token_env_var("acme"));

        // The built-in seed is default only when nothing configured claims it,
        // the same rule `summarize_deployment` applies.
        let seed = DeploymentEndpoints::of(&aspect_cloud_deployment(), false);
        assert!(seed.builtin && seed.default);
        assert_eq!(seed.api_token_env, API_TOKEN_ENV);
        assert!(!DeploymentEndpoints::of(&aspect_cloud_deployment(), true).default);

        let deployments = vec![
            aspect_cloud_deployment(),
            dep("acme", true),
            dep("other", false),
        ];
        assert!(any_configured_default(&deployments));
        assert!(!any_configured_default(&deployments[..1]));
    }

    #[test]
    fn is_https_guards_oidc_endpoints() {
        assert!(is_https("https://host/authorize"));
        assert!(is_https("HTTPS://host")); // scheme match is case-insensitive
        assert!(!is_https("http://host")); // rejects the downgrade
        assert!(!is_https("grpcs://host"));
        assert!(!is_https("host/no-scheme")); // no `://` → empty scheme
        assert!(!is_https("httpsx://host")); // must be exactly `https`
    }

    #[test]
    fn login_scopes_sends_the_advertised_set_verbatim() {
        // Nothing advertised → the standard set, the only case the client chooses.
        assert_eq!(login_scopes(&[]), DEFAULT_LOGIN_SCOPES);

        // Advertised sets go out untouched, including one that omits offline_access —
        // the deployment knows its IdP and this must not second-guess it. Appending
        // that scope is what Google answers invalid_scope for.
        assert_eq!(
            login_scopes(&["openid".to_string(), "profile".to_string()]),
            vec!["openid", "profile"]
        );
        // Order and duplicates are the server's business too.
        assert_eq!(
            login_scopes(&["offline_access".to_string(), "openid".to_string()]),
            vec!["offline_access", "openid"]
        );
    }

    #[test]
    fn advertised_authorize_params_reach_the_authorize_url() {
        // The Google shape, as a deployment advertises it: no offline_access scope,
        // and the two parameters that ask for a refresh token instead.
        let advertised = protected_resource(
            vec![AspectAuthServer {
                issuer: "https://accounts.google.com".to_string(),
                client_id: "c.apps.googleusercontent.com".to_string(),
                scopes: vec!["openid".to_string(), "email".to_string()],
                authorize_params: BTreeMap::from([
                    ("access_type".to_string(), "offline".to_string()),
                    ("prompt".to_string(), "consent".to_string()),
                ]),
                token_endpoint: String::new(),
            }],
            vec![],
            "",
            vec![],
        );
        let servers = advertised.auth_servers();
        assert_eq!(servers.len(), 1);

        let dep = deployment_from_discovery(
            "google".to_string(),
            "remote.acme.aspect.build",
            &advertised,
            Some(&servers[0]),
        );
        // Persisted on the deployment, so a later `login` uses them without re-discovering.
        assert_eq!(dep.scopes, vec!["openid", "email"]);
        assert_eq!(
            dep.authorize_params,
            BTreeMap::from([
                ("access_type".to_string(), "offline".to_string()),
                ("prompt".to_string(), "consent".to_string()),
            ])
        );

        let env = auth_env_from(&dep).unwrap();
        let url = build_authorize_url(
            "https://accounts.google.com/o/oauth2/v2/auth",
            &env.client_id,
            "https://remote.acme.aspect.build/oauth2/callback",
            &env.scopes,
            "chal",
            Some("nonce.5000"),
            &env.authorize_params,
        );
        assert!(url.contains("&access_type=offline"));
        assert!(url.contains("&prompt=consent"));
        // Nothing is added on top of the advertised set.
        assert!(!url.contains("offline_access"));
        // state stays last.
        assert!(url.ends_with("&state=nonce.5000"));
    }

    #[test]
    fn no_advertised_authorize_params_leaves_the_url_unchanged() {
        let url = build_authorize_url(
            "https://auth.acme.aspect.build/oauth/authorize",
            "c",
            "https://remote.acme.aspect.build/oauth2/callback",
            &["openid".to_string(), "offline_access".to_string()],
            "chal",
            None,
            &BTreeMap::new(),
        );
        assert!(url.contains("scope=openid%20offline_access"));
        assert!(!url.contains("access_type"));
        assert!(!url.contains("prompt"));
    }

    #[test]
    fn builtin_seed_login_asks_for_a_refresh_token() {
        // The cloud login is an ordinary Authorization-Code flow whose credential
        // expires like any other, so it asks for offline_access; without the scope an
        // expired cloud credential forces an interactive re-login, since the
        // issuer-agnostic refresh path has nothing to refresh from.
        let scopes = auth_env_from(&aspect_cloud_deployment()).unwrap().scopes;
        assert!(scopes.iter().any(|s| s == "offline_access"));
        // One list, shared with the no-advertisement fallback.
        assert_eq!(scopes, DEFAULT_LOGIN_SCOPES);
        // And nothing extra on the wire: the cloud IdP gates refresh on the scope.
        assert!(aspect_cloud_deployment().authorize_params.is_empty());
    }

    #[test]
    fn a_cloud_credential_with_a_refresh_token_is_refreshable() {
        // The seed asking for offline_access only helps if the rest of the pipeline
        // treats a cloud entry as refreshable. It is kind-agnostic: the browser flow
        // records the refresh_token, domain and client_id for Cloud and Endpoint
        // alike, and that is all can_refresh/classify_token look at.
        let expired = jwt_with_exp(Some(now() - 1));
        let cloud = CredentialsEntry::from_bearer(
            expired,
            "a-refresh-token".to_string(),
            Some(DEFAULT_ISSUER.to_string()),
            Some(DEFAULT_CLIENT_ID.to_string()),
            // Cloud sends the access_token, not the id_token.
            false,
            IssuerKind::TenantApi,
        )
        .unwrap();
        assert!(can_refresh(&cloud));
        assert!(matches!(classify_token(&cloud), TokenAction::Refresh));
    }

    #[test]
    fn merged_refresh_token_keeps_prior_when_response_omits_it() {
        // Provider rotated the token → use the fresh one.
        assert_eq!(merged_refresh_token("old", "new"), "new");
        // Provider omitted it (the common non-rotating case) → keep the prior one,
        // so the next expiry can still refresh instead of forcing a re-login.
        assert_eq!(merged_refresh_token("old", ""), "old");
        // No prior and none returned → empty (nothing to refresh with).
        assert_eq!(merged_refresh_token("", ""), "");
    }

    fn entry_with_tenant(tenant: &str, kind: IssuerKind) -> CredentialsEntry {
        CredentialsEntry::from_bearer(
            jwt_with_payload(&format!(r#"{{"tenantId":"{tenant}"}}"#)),
            "refresh".to_string(),
            Some(DEFAULT_ISSUER.to_string()),
            Some(DEFAULT_CLIENT_ID.to_string()),
            false,
            kind,
        )
        .unwrap()
    }

    #[test]
    fn issuer_kind_defaults_to_oidc_and_is_omitted_when_so() {
        // Entries written before the field existed load as plain OIDC sessions,
        // and a plain OIDC session writes no field (no churn in the store).
        let json = r#"{"access_token":"a","email":"u@x.io","name":"U","tenant_id":"t"}"#;
        let e: CredentialsEntry = serde_json::from_str(json).unwrap();
        assert_eq!(e.issuer_kind, IssuerKind::Oidc);
        assert!(!serde_json::to_string(&e).unwrap().contains("issuer_kind"));

        let mut tenant_api = e.clone();
        tenant_api.issuer_kind = IssuerKind::TenantApi;
        let out = serde_json::to_string(&tenant_api).unwrap();
        assert!(out.contains(r#""issuer_kind":"tenant-api""#), "{out}");
        let back: CredentialsEntry = serde_json::from_str(&out).unwrap();
        assert_eq!(back.issuer_kind, IssuerKind::TenantApi);
    }

    #[test]
    fn the_trace_header_identifies_the_tenant_api() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(
            IssuerKind::from_response_headers(&headers),
            IssuerKind::Oidc
        );
        headers.insert(TENANT_API_TRACE_HEADER, "513960cf".parse().unwrap());
        assert_eq!(
            IssuerKind::from_response_headers(&headers),
            IssuerKind::TenantApi
        );
    }

    #[test]
    fn a_tenant_move_is_detected_only_when_both_sides_name_one() {
        let prior = entry_with_tenant("t1", IssuerKind::TenantApi);
        assert_eq!(
            tenant_moved(&prior, &entry_with_tenant("t2", IssuerKind::TenantApi)),
            Some("t2".to_string())
        );
        // The same tenant is no move, and neither is a credential with no tenant
        // on either side: an issuer that mints no tenantId has nothing to compare.
        assert_eq!(
            tenant_moved(&prior, &entry_with_tenant("t1", IssuerKind::TenantApi)),
            None
        );
        assert_eq!(
            tenant_moved(
                &entry_with_tenant("", IssuerKind::Oidc),
                &entry_with_tenant("t2", IssuerKind::Oidc)
            ),
            None
        );
        assert_eq!(
            tenant_moved(&prior, &entry_with_tenant("", IssuerKind::TenantApi)),
            None
        );
    }

    #[test]
    fn a_tenant_change_names_both_tenants_and_the_login() {
        let changed = RefreshFailure::TenantChanged {
            was: "t1".into(),
            now: "t2".into(),
        };
        let msg = changed.message(ASPECT_CLOUD_DEPLOYMENT_NAME);
        assert!(
            msg.contains("refresh the login for organization t1"),
            "{msg}"
        );
        assert!(
            msg.contains("is now t2, and setting it back to t1 failed"),
            "{msg}"
        );
        assert!(msg.contains("`aspect auth login`"), "{msg}");
        assert!(
            msg.contains("`aspect auth login --with-api-token`"),
            "{msg}"
        );
        assert!(msg.contains("set ASPECT_API_TOKEN."), "{msg}");
        let msg = changed.message("acme");
        assert!(
            msg.contains("`aspect auth login --deployment acme --with-api-token`"),
            "{msg}"
        );
        assert!(msg.contains("set ASPECT_API_TOKEN_ACME."), "{msg}");
        // Any other failure says why beside the login that fixes it.
        let msg = RefreshFailure::Failed("token refresh failed (HTTP 401)".into()).message("acme");
        assert!(
            msg.starts_with(
                "session expired, and renewing it failed: token refresh failed (HTTP 401)"
            ),
            "{msg}"
        );
        assert!(
            msg.contains("`aspect auth login --deployment acme`"),
            "{msg}"
        );
        // Running out of time leaves the stored session as it was, so it asks
        // for another try before a login.
        let msg = RefreshFailure::OutOfTime("it did not finish within 7s".into()).message("acme");
        assert!(
            msg.starts_with("session expired, and renewing it ran out of time: it did not"),
            "{msg}"
        );
        assert!(
            msg.contains("Try again; if renewing it is then refused, run `aspect auth login --deployment acme`"),
            "{msg}"
        );
    }

    #[test]
    fn tenant_api_urls_join_the_issuer_and_path_once() {
        assert_eq!(
            tenant_api_url("https://auth.example.com/", TENANT_API_TENANTS_PATH),
            "https://auth.example.com/identity/resources/users/v3/me/tenants"
        );
        assert_eq!(
            tenant_api_url("https://auth.example.com", TENANT_API_SWITCH_PATH),
            "https://auth.example.com/identity/resources/users/v1/tenant"
        );
    }

    #[test]
    fn an_organization_without_a_name_shows_its_id() {
        assert_eq!(
            Organization::named("id-1".into(), "Acme".into()).name,
            "Acme"
        );
        assert_eq!(
            Organization::named("id-1".into(), String::new()).name,
            "id-1"
        );
    }

    #[test]
    fn an_org_request_with_nothing_to_choose_from_says_so() {
        let msg = unknown_organization_message("acme", &[]);
        assert!(msg.contains("reports no organizations"), "{msg}");
        assert!(!msg.contains("Choose one of"), "{msg}");
    }

    #[test]
    fn tenant_ids_come_from_the_claim() {
        let e = CredentialsEntry::from_bearer(
            jwt_with_payload(r#"{"tenantId":"t1","tenantIds":["t1","t2"]}"#),
            String::new(),
            None,
            None,
            false,
            IssuerKind::TenantApi,
        )
        .unwrap();
        assert_eq!(e.tenant_ids(), vec!["t1".to_string(), "t2".to_string()]);
        assert!(
            entry_with_tenant("t1", IssuerKind::Oidc)
                .tenant_ids()
                .is_empty()
        );
    }

    fn org(id: &str, name: &str) -> Organization {
        Organization {
            id: id.into(),
            name: name.into(),
        }
    }

    #[test]
    fn find_organization_matches_id_then_name_ignoring_case() {
        let orgs = vec![
            org("id-1", "Acme"),
            org("id-2", "Beta"),
            org("id-3", "beta"),
        ];
        assert_eq!(find_organization(&orgs, "id-2").unwrap().name, "Beta");
        assert_eq!(find_organization(&orgs, " acme ").unwrap().id, "id-1");
        // Two organizations share a name: ambiguous, so nothing matches.
        assert!(find_organization(&orgs, "BETA").is_none());
        assert!(find_organization(&orgs, "nope").is_none());

        let msg = unknown_organization_message("nope", &orgs);
        assert!(msg.contains("'nope'"), "{msg}");
        assert!(msg.contains("Acme (id-1)"), "{msg}");
    }

    #[test]
    fn organizations_are_listed_for_tenant_api_credentials_only() {
        let runtime = current_thread_runtime();
        let jwt = jwt_with_payload(r#"{"tenantId":"t1","tenantIds":["t1","t2"]}"#);
        // With no issuer recorded there is nowhere to fetch names from, so the
        // claim's ids stand in for them.
        let tenant_api = CredentialsEntry::from_bearer(
            jwt.clone(),
            "r".into(),
            None,
            None,
            false,
            IssuerKind::TenantApi,
        )
        .unwrap();
        let orgs = runtime.block_on(list_organizations(&tenant_api));
        let listed: Vec<_> = orgs
            .iter()
            .map(|o| (o.id.as_str(), o.name.as_str()))
            .collect();
        assert_eq!(listed, vec![("t1", "t1"), ("t2", "t2")]);

        let oidc =
            CredentialsEntry::from_bearer(jwt, "r".into(), None, None, false, IssuerKind::Oidc)
                .unwrap();
        assert!(runtime.block_on(list_organizations(&oidc)).is_empty());
    }

    /// One request a [`MockIssuer`] answered: its request line parts, the raw
    /// header block lower-cased (hyper writes header names that way), and body.
    struct Received {
        method: String,
        path: String,
        headers: String,
        body: String,
    }

    /// A loopback HTTP/1.1 issuer for the refresh paths: answers exactly
    /// `connections` requests, one per connection (every response closes it, so
    /// reqwest reconnects for the next), from `respond`, which maps a request to
    /// a `(status, JSON body)`. `finish()` joins the server and hands back what it
    /// received, in order, so a test can assert on the route each step took. A
    /// response to a client that has given up is dropped. `start_tenant_api`
    /// stamps every response with the tenant API's trace header, the way that
    /// provider's edge does.
    struct MockIssuer {
        address: std::net::SocketAddr,
        received: std::sync::Arc<Mutex<Vec<Received>>>,
        server: Option<std::thread::JoinHandle<()>>,
    }

    impl MockIssuer {
        fn start(
            connections: usize,
            respond: impl Fn(&Received) -> (u16, String) + Send + 'static,
        ) -> Self {
            Self::start_with(connections, respond, false)
        }

        fn start_tenant_api(
            connections: usize,
            respond: impl Fn(&Received) -> (u16, String) + Send + 'static,
        ) -> Self {
            Self::start_with(connections, respond, true)
        }

        fn start_with(
            connections: usize,
            respond: impl Fn(&Received) -> (u16, String) + Send + 'static,
            trace_header: bool,
        ) -> Self {
            use std::io::Write;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let received = std::sync::Arc::new(Mutex::new(Vec::new()));
            let log = received.clone();
            let server = std::thread::spawn(move || {
                for _ in 0..connections {
                    let (mut stream, _) = listener.accept().unwrap();
                    let request = Self::read_request(&mut stream);
                    let (status, body) = respond(&request);
                    log.lock().unwrap().push(request);
                    let reason = match status {
                        200 => "OK",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        _ => "Other",
                    };
                    let trace = if trace_header {
                        format!("{TENANT_API_TRACE_HEADER}: mock\r\n")
                    } else {
                        String::new()
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\n{trace}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            MockIssuer {
                address,
                received,
                server: Some(server),
            }
        }

        fn read_request(stream: &mut std::net::TcpStream) -> Received {
            use std::io::Read;

            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let header_end = loop {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "connection closed before the headers ended");
                buf.extend_from_slice(&chunk[..read]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while buf.len() < header_end + content_length {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "connection closed before the body ended");
                buf.extend_from_slice(&chunk[..read]);
            }
            let body =
                String::from_utf8_lossy(&buf[header_end..header_end + content_length]).to_string();
            let mut request_line = headers
                .lines()
                .next()
                .unwrap_or_default()
                .split_whitespace();
            Received {
                method: request_line.next().unwrap_or_default().to_uppercase(),
                path: request_line.next().unwrap_or_default().to_string(),
                headers,
                body,
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.address)
        }

        fn finish(mut self) -> Vec<Received> {
            self.server.take().unwrap().join().unwrap();
            std::mem::take(&mut *self.received.lock().unwrap())
        }
    }

    /// A token response minting for `tenant`, rotating the refresh token.
    fn token_body_for(tenant: &str) -> String {
        format!(
            r#"{{"access_token":"{}","refresh_token":"rotated"}}"#,
            jwt_with_payload(&format!(r#"{{"tenantId":"{tenant}"}}"#))
        )
    }

    /// An expired credential from `issuer` pinned to `tenant`.
    fn stored_entry(issuer: &str, tenant: &str, kind: IssuerKind) -> CredentialsEntry {
        CredentialsEntry::from_bearer(
            jwt_with_payload(&format!(r#"{{"tenantId":"{tenant}","exp":1}}"#)),
            "refresh-token".into(),
            Some(issuer.into()),
            Some("client-id-1".into()),
            false,
            kind,
        )
        .unwrap()
    }

    fn current_thread_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// The routes the refresh grant takes against an issuer serving no discovery
    /// document: the conventional token endpoint after a 404'd discovery probe.
    fn respond_to_grant(request: &Received, tenant: &str) -> (u16, String) {
        match request.path.as_str() {
            "/.well-known/openid-configuration" => (404, String::new()),
            "/oauth/token" => (200, token_body_for(tenant)),
            other => panic!("unexpected request to {other}"),
        }
    }

    #[test]
    fn a_refresh_for_the_same_tenant_rotates_the_credential() {
        let issuer = MockIssuer::start(2, |request| respond_to_grant(request, "t1"));
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(refreshed.tenant_id, "t1");
        assert_eq!(refreshed.refresh_token, "rotated");
        assert_eq!(refreshed.issuer_kind, IssuerKind::TenantApi);

        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", "/oauth/token"]
        );
    }

    #[test]
    fn a_login_that_missed_the_tenant_api_is_upgraded_on_refresh() {
        // Stored as plain OIDC (the discovery request failed at login), but the
        // issuer answers with its trace header now, even on a 404: the returned
        // credential records the tenant API, so the caller persists the upgrade.
        let issuer = MockIssuer::start_tenant_api(2, |request| respond_to_grant(request, "t1"));
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(refreshed.issuer_kind, IssuerKind::TenantApi);
        assert_eq!(refreshed.tenant_id, "t1");
        assert_eq!(issuer.finish().len(), 2);
    }

    #[test]
    fn issuer_kind_detection_only_ever_upgrades() {
        use IssuerKind::{Oidc, TenantApi};
        assert_eq!(Oidc.or(Oidc), Oidc);
        assert_eq!(Oidc.or(TenantApi), TenantApi);
        assert_eq!(TenantApi.or(Oidc), TenantApi);
        assert_eq!(TenantApi.or(TenantApi), TenantApi);
    }

    #[test]
    fn a_refresh_that_landed_in_another_tenant_sets_the_default_back() {
        // The grant mints for t2 until the default is set back to t1; the switch
        // is made with the t2 token just minted, and the second grant lands home.
        let switched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let issuer = MockIssuer::start(4, {
            let switched = switched.clone();
            move |request| match request.path.as_str() {
                "/.well-known/openid-configuration" => (404, String::new()),
                TENANT_API_SWITCH_PATH => {
                    assert!(
                        request.body.contains(r#""tenantId":"t1""#),
                        "{}",
                        request.body
                    );
                    switched.store(true, std::sync::atomic::Ordering::SeqCst);
                    (200, "{}".into())
                }
                "/oauth/token" => {
                    let tenant = if switched.load(std::sync::atomic::Ordering::SeqCst) {
                        "t1"
                    } else {
                        "t2"
                    };
                    (200, token_body_for(tenant))
                }
                other => panic!("unexpected request to {other}"),
            }
        });
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(refreshed.tenant_id, "t1");
        assert_eq!(refreshed.refresh_token, "rotated");

        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec![
                "/.well-known/openid-configuration",
                "/oauth/token",
                TENANT_API_SWITCH_PATH,
                "/oauth/token"
            ]
        );
    }

    /// A default the issuer keeps failing to set back (a server error) is tried
    /// a few times, and then runs out of time, which asks for another try: the
    /// failure may pass, and the organization change is not established.
    #[test]
    fn a_default_that_cannot_be_set_back_runs_out_of_time_after_a_few_tries() {
        let issuer = MockIssuer::start(2 + RESTORE_DEFAULT_ATTEMPTS, |request| {
            match request.path.as_str() {
                TENANT_API_SWITCH_PATH => (500, r#"{"errors":["nope"]}"#.into()),
                _ => respond_to_grant(request, "t2"),
            }
        });
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let failure = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap_err();
        let RefreshFailure::OutOfTime(why) = &failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert!(
            why.starts_with("setting the default organization back to t1 failed: "),
            "{why}"
        );
        let switches = issuer
            .finish()
            .iter()
            .filter(|r| r.path == TENANT_API_SWITCH_PATH)
            .count();
        assert_eq!(switches, RESTORE_DEFAULT_ATTEMPTS);
    }

    #[test]
    fn a_default_another_client_keeps_moving_is_never_adopted() {
        // Two CLI sessions in different organizations refreshing at once: our
        // switch succeeds every time, but the grant keeps minting for the other
        // session's tenant because it moved the default back in between. Nothing
        // but a token for our own tenant is ever accepted.
        let issuer = MockIssuer::start(2 + 2 * RESTORE_DEFAULT_ATTEMPTS, |request| {
            match request.path.as_str() {
                TENANT_API_SWITCH_PATH => (200, "{}".into()),
                _ => respond_to_grant(request, "t2"),
            }
        });
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let failure = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap_err();
        assert_eq!(
            failure,
            RefreshFailure::TenantChanged {
                was: "t1".into(),
                now: "t2".into()
            }
        );
        let grants = issuer
            .finish()
            .iter()
            .filter(|r| r.path == "/oauth/token")
            .count();
        assert_eq!(grants, 1 + RESTORE_DEFAULT_ATTEMPTS);
    }

    #[test]
    fn a_grant_for_another_tenant_is_refused_without_the_tenant_api() {
        // Nothing to set back with, so the mismatch is refused outright.
        let issuer = MockIssuer::start(2, |request| respond_to_grant(request, "t2"));
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);

        let failure = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap_err();
        assert_eq!(
            failure,
            RefreshFailure::TenantChanged {
                was: "t1".into(),
                now: "t2".into()
            }
        );
        issuer.finish();
    }

    #[test]
    fn a_plain_oidc_credential_never_touches_the_tenant_api() {
        let issuer = MockIssuer::start(2, |request| respond_to_grant(request, "t1"));
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(refreshed.issuer_kind, IssuerKind::Oidc);

        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", "/oauth/token"]
        );
    }

    /// An issuer whose refresh tokens are single-use, as Frontegg's are: a grant
    /// for the current token mints `r<n>` and a bearer good for years; any other
    /// token is refused with 401. Serves until dropped, one request per
    /// connection, and counts the grants it received, refused or not.
    struct RotatingIssuer {
        address: std::net::SocketAddr,
        grants: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        server: Option<std::thread::JoinHandle<()>>,
    }

    impl RotatingIssuer {
        fn start(first_token: &str) -> Self {
            use std::io::Write;
            use std::sync::atomic::Ordering;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let grants = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server = std::thread::spawn({
                let (grants, stop) = (grants.clone(), stop.clone());
                let mut valid = first_token.to_string();
                let mut minted = 0;
                move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let mut stream = stream.unwrap();
                        let request = MockIssuer::read_request(&mut stream);
                        let (status, body) = match request.path.as_str() {
                            "/oauth/token" => {
                                grants.fetch_add(1, Ordering::SeqCst);
                                let sent = request
                                    .body
                                    .split('&')
                                    .find_map(|kv| kv.strip_prefix("refresh_token="))
                                    .unwrap_or_default()
                                    .to_string();
                                if sent == valid {
                                    minted += 1;
                                    let n = minted;
                                    valid = format!("r{n}");
                                    let bearer = jwt_with_payload(&format!(
                                        r#"{{"tenantId":"t1","exp":4102444800,"n":{n}}}"#
                                    ));
                                    (
                                        200,
                                        format!(
                                            r#"{{"access_token":"{bearer}","refresh_token":"{valid}"}}"#
                                        ),
                                    )
                                } else {
                                    (401, r#"{"errors":["Refresh token is not valid"]}"#.into())
                                }
                            }
                            _ => (404, String::new()),
                        };
                        let reason = if status == 200 { "OK" } else { "Other" };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                    }
                }
            });
            RotatingIssuer {
                address,
                grants,
                stop,
                server: Some(server),
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.address)
        }

        fn grants(&self) -> usize {
            self.grants.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl Drop for RotatingIssuer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(self.address);
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
        }
    }

    /// An issuer with the tenant API and single-use refresh tokens, starting
    /// from `refresh-token`: a grant for the current token mints `r<n>` and a
    /// bearer good for years for the account's default tenant; any other token
    /// is refused with 401. A tenant switch sets the default. It serves each
    /// connection on a thread of its own until dropped, so a request it stalls
    /// ([`TenantIssuerState`]) holds up no other.
    struct TenantIssuer {
        address: std::net::SocketAddr,
        state: std::sync::Arc<Mutex<TenantIssuerState>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        server: Option<std::thread::JoinHandle<()>>,
    }

    /// What a [`TenantIssuer`] has done, with when each grant it honored reached
    /// it and how many tenant switches reached it; how long it takes to answer
    /// discovery (404), a tenant switch and a grant; how many of the next
    /// tenant switches it accepts and never answers, which then change
    /// nothing; the statuses it answers discovery, a switch and a grant with
    /// instead of 404, setting the default or minting, when they are set; and
    /// what it writes of a discovery answer before it closes the connection,
    /// when that is set.
    struct TenantIssuerState {
        default_tenant: String,
        valid: String,
        grants: usize,
        granted_at: Vec<Instant>,
        refused: usize,
        switches: usize,
        discovery_delay: Duration,
        grant_delay: Duration,
        switch_delay: Duration,
        stall_switches: usize,
        switch_status: Option<u16>,
        grant_status: Option<u16>,
        discovery_status: Option<u16>,
        discovery_cut: Option<&'static [u8]>,
    }

    impl TenantIssuer {
        fn start(default_tenant: &str) -> Self {
            use std::sync::atomic::Ordering;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let state = std::sync::Arc::new(Mutex::new(TenantIssuerState {
                default_tenant: default_tenant.to_string(),
                valid: "refresh-token".to_string(),
                grants: 0,
                granted_at: Vec::new(),
                refused: 0,
                switches: 0,
                discovery_delay: Duration::ZERO,
                grant_delay: Duration::ZERO,
                switch_delay: Duration::ZERO,
                stall_switches: 0,
                switch_status: None,
                grant_status: None,
                discovery_status: None,
                discovery_cut: None,
            }));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server = std::thread::spawn({
                let (state, stop) = (state.clone(), stop.clone());
                move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let (state, stop) = (state.clone(), stop.clone());
                        std::thread::spawn(move || {
                            Self::serve(&mut stream.unwrap(), &state, &stop)
                        });
                    }
                }
            });
            TenantIssuer {
                address,
                state,
                stop,
                server: Some(server),
            }
        }

        fn serve(
            stream: &mut std::net::TcpStream,
            state: &Mutex<TenantIssuerState>,
            stop: &std::sync::atomic::AtomicBool,
        ) {
            use std::io::Write;

            let request = MockIssuer::read_request(stream);
            let (discovery_delay, grant_delay, switch_delay) = {
                let state = state.lock().unwrap();
                (state.discovery_delay, state.grant_delay, state.switch_delay)
            };
            let stalled = |until: Instant| {
                while Instant::now() < until && !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
            };
            match request.path.as_str() {
                "/.well-known/openid-configuration" => stalled(Instant::now() + discovery_delay),
                "/oauth/token" => stalled(Instant::now() + grant_delay),
                TENANT_API_SWITCH_PATH => stalled(Instant::now() + switch_delay),
                _ => {}
            }
            if request.path == "/.well-known/openid-configuration" {
                let cut = state.lock().unwrap().discovery_cut;
                if let Some(written) = cut {
                    let _ = stream.write_all(written);
                    return;
                }
            }
            let answer = {
                let mut state = state.lock().unwrap();
                if request.path == TENANT_API_SWITCH_PATH {
                    state.switches += 1;
                }
                match request.path.as_str() {
                    TENANT_API_SWITCH_PATH if state.stall_switches > 0 => {
                        state.stall_switches -= 1;
                        None
                    }
                    TENANT_API_SWITCH_PATH if state.switch_status.is_some() => {
                        Some((state.switch_status.unwrap(), "{}".to_string()))
                    }
                    TENANT_API_SWITCH_PATH => {
                        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
                        state.default_tenant = body["tenantId"].as_str().unwrap().to_string();
                        Some((200, "{}".to_string()))
                    }
                    "/.well-known/openid-configuration" if state.discovery_status.is_some() => {
                        Some((state.discovery_status.unwrap(), "{}".to_string()))
                    }
                    "/oauth/token" if state.grant_status.is_some() => {
                        Some((state.grant_status.unwrap(), "{}".to_string()))
                    }
                    "/oauth/token" => {
                        let sent = request
                            .body
                            .split('&')
                            .find_map(|kv| kv.strip_prefix("refresh_token="))
                            .unwrap_or_default();
                        if sent == state.valid {
                            state.grants += 1;
                            state.granted_at.push(Instant::now());
                            state.valid = format!("r{}", state.grants);
                            let bearer = jwt_with_payload(&format!(
                                r#"{{"tenantId":"{}","exp":4102444800,"n":{}}}"#,
                                state.default_tenant, state.grants
                            ));
                            let body = format!(
                                r#"{{"access_token":"{bearer}","refresh_token":"{}"}}"#,
                                state.valid
                            );
                            Some((200, body))
                        } else {
                            state.refused += 1;
                            Some((401, r#"{"errors":["Refresh token is not valid"]}"#.into()))
                        }
                    }
                    _ => Some((404, String::new())),
                }
            };
            let Some((status, body)) = answer else {
                stalled(Instant::now() + Duration::from_secs(3600));
                return;
            };
            let reason = if status == 200 { "OK" } else { "Other" };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }

        fn url(&self) -> String {
            format!("http://{}", self.address)
        }

        fn state(&self) -> std::sync::MutexGuard<'_, TenantIssuerState> {
            self.state.lock().unwrap()
        }
    }

    impl Drop for TenantIssuer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(self.address);
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
        }
    }

    /// A renewal's deadline for a refresh starting now.
    fn deadline() -> Instant {
        Instant::now() + REFRESH_DEADLINE
    }

    /// A `save_rotated` for a refresh whose rotated tokens nothing keeps.
    fn discard_rotated(_: &str) {}

    /// A file store in a temp dir holding `entries` as the `default` profile.
    fn file_store(
        dir: &tempfile::TempDir,
        entries: &[(&str, CredentialsEntry)],
    ) -> CredentialStore {
        let store = CredentialStore::File(dir.path().join("credentials.json"));
        let mut all = AllCredentials::new();
        for (deployment, entry) in entries {
            insert_credential(&mut all, "default", deployment, entry.clone());
        }
        store.save_all(&all).unwrap();
        store
    }

    /// What `callers` threads renewing `deployment` together get back.
    fn renew_together(
        store: &CredentialStore,
        callers: usize,
        deployment: &str,
    ) -> Vec<Result<CredentialsEntry, RefreshFailure>> {
        let barrier = std::sync::Barrier::new(callers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..callers)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        renew_stored(store, "default", deployment, |e, deadline, save| {
                            current_thread_runtime()
                                .block_on(refresh_access_token(e, None, deadline, save))
                        })
                        .unwrap()
                        .expect("the credential is still stored")
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        })
    }

    #[test]
    fn callers_that_find_the_token_expired_together_renew_it_once() {
        // The first build after expiry: Bazel runs the credential helper for many
        // requests at once, each finding the same expired token. With single-use
        // refresh tokens, every caller but the first used to be refused and
        // report the session expired.
        let issuer = RotatingIssuer::start("refresh-token");
        let dir = tempfile::tempdir().unwrap();
        let stored = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        let store = file_store(&dir, &[("acme", stored)]);

        let results = renew_together(&store, 8, "acme");

        let tokens: std::collections::BTreeSet<_> = results
            .into_iter()
            .map(|r| r.expect("every caller gets a credential").access_token)
            .collect();
        assert_eq!(tokens.len(), 1, "every caller gets the one renewed token");
        assert_eq!(issuer.grants(), 1, "one grant is sent, so none is refused");
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.refresh_token, "r1");
        assert!(!is_expired_jwt(&kept));
    }

    #[test]
    fn renewals_of_two_deployments_keep_both_rotated_tokens() {
        // Each renewal rewrites the whole store. Unlocked, one deployment's write
        // could put back the other's spent refresh token, losing that session.
        let (a, b) = (
            RotatingIssuer::start("refresh-token"),
            RotatingIssuer::start("refresh-token"),
        );
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(
            &dir,
            &[
                ("a", stored_entry(&a.url(), "t1", IssuerKind::Oidc)),
                ("b", stored_entry(&b.url(), "t1", IssuerKind::Oidc)),
            ],
        );

        std::thread::scope(|scope| {
            for deployment in ["a", "b"] {
                let store = &store;
                scope.spawn(move || {
                    for r in renew_together(store, 4, deployment) {
                        r.unwrap();
                    }
                });
            }
        });

        assert_eq!((a.grants(), b.grants()), (1, 1));
        for deployment in ["a", "b"] {
            let kept = credential_in(&store, "default", deployment)
                .unwrap()
                .unwrap();
            assert_eq!(kept.refresh_token, "r1", "{deployment}");
        }
    }

    #[test]
    fn a_refused_grant_uses_a_successor_stored_outside_the_lock() {
        // An older CLI, which takes no lock, spent the refresh token and stored
        // what it got: the refusal is the race, not a dead session.
        let dir = tempfile::tempdir().unwrap();
        let stale = stored_entry("https://issuer.example", "t1", IssuerKind::Oidc);
        let store = file_store(&dir, &[("acme", stale.clone())]);
        let mut successor = stale.clone();
        successor.access_token = jwt_with_payload(r#"{"tenantId":"t1","exp":4102444800}"#);
        successor.refresh_token = "r1".into();

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let renewed = renew_stored(&store, "default", "acme", |_, _, _| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            store_credential_in(&store, "default", "acme", successor.clone()).unwrap();
            Err(RefreshFailure::Failed("refused".into()))
        })
        .unwrap()
        .unwrap()
        .unwrap();

        assert_eq!(renewed.access_token, successor.access_token);
        assert_eq!(calls.into_inner(), 1, "a current successor needs no grant");
    }

    #[test]
    fn a_refused_grant_with_nothing_newer_stored_fails_with_the_reason() {
        let dir = tempfile::tempdir().unwrap();
        let stale = stored_entry("https://issuer.example", "t1", IssuerKind::Oidc);
        let store = file_store(&dir, &[("acme", stale)]);

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let renewed = renew_stored(&store, "default", "acme", |_, _, _| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(RefreshFailure::Failed("refused".into()))
        })
        .unwrap()
        .unwrap();

        assert_eq!(
            renewed.unwrap_err(),
            RefreshFailure::Failed("refused".into())
        );
        assert_eq!(calls.into_inner(), 1, "the same token is not sent twice");
    }

    /// The store's lock is not held over a refresh, so a login or logout can land
    /// while one runs. What it wrote is newer than the refresh, and is kept.
    #[test]
    fn a_credential_replaced_or_removed_during_its_refresh_is_kept_so() {
        let dir = tempfile::tempdir().unwrap();
        let stale = stored_entry("https://issuer.example", "t1", IssuerKind::Oidc);
        let store = file_store(&dir, &[("acme", stale.clone())]);
        let mut fresh = stale.clone();
        fresh.access_token = jwt_with_payload(r#"{"tenantId":"t1","exp":4102444800}"#);
        fresh.refresh_token = "r1".into();
        let mut login = fresh.clone();
        login.access_token = jwt_with_payload(r#"{"tenantId":"t2","exp":4102444800}"#);
        login.refresh_token = "login".into();

        let renewed = renew_stored(&store, "default", "acme", |_, _, _| {
            store_credential_in(&store, "default", "acme", login.clone()).unwrap();
            Ok(fresh.clone())
        })
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(renewed.refresh_token, "login");
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.refresh_token, "login");

        store_credential_in(&store, "default", "acme", stale).unwrap();
        let renewed = renew_stored(&store, "default", "acme", |_, _, _| {
            let mut all: AllCredentials = store.load_all().unwrap();
            remove_credential(&mut all, "default", "acme");
            store.save_all(&all).unwrap();
            Ok(fresh.clone())
        })
        .unwrap();
        assert!(renewed.is_none());
        assert!(credential_in(&store, "default", "acme").unwrap().is_none());
    }

    /// A login stored during a refresh that has expired too is refreshed in its
    /// turn: what the first refresh minted came from the credential the login
    /// replaced, maybe another account or organization, and is not used.
    #[test]
    fn a_credential_replaced_by_an_expired_login_during_its_refresh_is_refreshed_instead() {
        let dir = tempfile::tempdir().unwrap();
        let stale = stored_entry("https://issuer.example", "t1", IssuerKind::Oidc);
        let store = file_store(&dir, &[("acme", stale.clone())]);
        let mut minted = stale.clone();
        minted.access_token = jwt_with_payload(r#"{"tenantId":"t1","exp":4102444800}"#);
        minted.refresh_token = "r1".into();
        let mut login = stale.clone();
        login.tenant_id = "t2".into();
        login.refresh_token = "login".into();
        let mut renewed_login = login.clone();
        renewed_login.access_token = jwt_with_payload(r#"{"tenantId":"t2","exp":4102444800}"#);
        renewed_login.refresh_token = "login-r1".into();

        for in_time in [true, false] {
            store_credential_in(&store, "default", "acme", stale.clone()).unwrap();
            let refreshed = std::cell::RefCell::new(Vec::new());
            let renewed = renew_stored(&store, "default", "acme", |e, _, _| {
                refreshed.borrow_mut().push(e.refresh_token.clone());
                if e.refresh_token == stale.refresh_token {
                    store_credential_in(&store, "default", "acme", login.clone()).unwrap();
                    Ok(minted.clone())
                } else if in_time {
                    Ok(renewed_login.clone())
                } else {
                    Err(RefreshFailure::OutOfTime("cut".into()))
                }
            })
            .unwrap()
            .unwrap();

            assert_eq!(refreshed.into_inner(), vec!["refresh-token", "login"]);
            let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
            if in_time {
                assert_eq!(renewed.unwrap().refresh_token, "login-r1");
                assert_eq!(kept.refresh_token, "login-r1");
            } else {
                assert_eq!(
                    renewed.unwrap_err(),
                    RefreshFailure::OutOfTime("cut".into())
                );
                assert_eq!(kept.refresh_token, "login");
            }
        }
    }

    /// An organization switch runs under the renewal lock of the credential its
    /// login will be filed as, so it sends nothing while a renewal of that
    /// credential holds the lock, and goes ahead once it is free.
    #[test]
    fn an_organization_switch_waits_for_a_renewal_of_the_credential() {
        let issuer = MockIssuer::start(3, |request| match request.path.as_str() {
            TENANT_API_SWITCH_PATH => (200, "{}".into()),
            _ => respond_to_grant(request, "t2"),
        });
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(&dir, &[]);
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
        let runtime = tokio_runtime();
        let _runtime = runtime.enter();
        let switch = |lock_wait| {
            select_tenant_filed(&store, "default", "acme", &entry, "t2", None, lock_wait)
        };

        let renewing = lock_renewal_by(&store, "default", "acme", Instant::now()).unwrap();
        let error = switch(Duration::from_millis(100)).unwrap_err().to_string();
        assert!(error.contains("still being renewed"), "{error}");
        drop(renewing);

        let selected = switch(Duration::ZERO).unwrap();
        assert_eq!(selected.tenant_id, "t2");
        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec![
                "/.well-known/openid-configuration",
                TENANT_API_SWITCH_PATH,
                "/oauth/token"
            ]
        );
    }

    #[test]
    fn a_credential_renewed_or_removed_meanwhile_sends_no_grant() {
        let dir = tempfile::tempdir().unwrap();
        let mut current = stored_entry("https://issuer.example", "t1", IssuerKind::Oidc);
        current.access_token = jwt_with_payload(r#"{"tenantId":"t1","exp":4102444800}"#);
        let store = file_store(&dir, &[("acme", current.clone())]);
        let never = |_: &CredentialsEntry,
                     _,
                     _: &dyn Fn(&str)|
         -> Result<CredentialsEntry, RefreshFailure> {
            panic!("no grant should be sent")
        };

        let renewed = renew_stored(&store, "default", "acme", never)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(renewed.access_token, current.access_token);

        // Logged out meanwhile: nothing to renew, and nothing written back.
        assert!(
            renew_stored(&store, "default", "gone", never)
                .unwrap()
                .is_none()
        );
        assert!(credential_in(&store, "default", "gone").unwrap().is_none());
    }

    #[test]
    fn a_refresh_failure_reason_is_one_bounded_line() {
        let cause = anyhow::anyhow!("token refresh failed (HTTP 401):\n  {}", "x".repeat(1000));
        let reason = refresh_failure_reason(&cause);
        assert!(!reason.contains('\n'));
        assert!(reason.starts_with("token refresh failed (HTTP 401): xxx"));
        assert!(reason.chars().count() <= 201, "{}", reason.len());
    }

    #[test]
    fn a_refusal_is_reported_by_status_and_named_error_alone() {
        let refusal = |status: u16, body: &str| -> anyhow::Error {
            HttpRefusal {
                what: "token refresh".into(),
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                body: body.into(),
            }
            .into()
        };
        assert_eq!(
            refresh_failure_reason(&refusal(
                400,
                r#"{"error":"invalid_grant","error_description":"The refresh token is invalid or expired.","user":"someone@example.com"}"#
            )),
            "token refresh (HTTP 400 Bad Request): invalid_grant: The refresh token is invalid or expired."
        );
        assert_eq!(
            refresh_failure_reason(&refusal(
                401,
                r#"{"errors":["Refresh token is not valid"]}"#
            )),
            "token refresh (HTTP 401 Unauthorized): Refresh token is not valid"
        );
        // A page, or JSON naming no error: the status alone, none of the body.
        let page = refresh_failure_reason(&refusal(
            502,
            "<html>gateway for someone@example.com</html>",
        ));
        assert_eq!(page, "token refresh (HTTP 502 Bad Gateway)");
        assert_eq!(
            refresh_failure_reason(&refusal(403, r#"{"tenant":"t1"}"#)),
            "token refresh (HTTP 403 Forbidden)"
        );
    }

    /// A loopback server that accepts connections and never answers, holding each
    /// open until it is dropped at the end of the test. With `answer_discovery` it
    /// answers OIDC discovery 404 first, so a refresh goes on to its grant.
    struct StalledServer {
        address: std::net::SocketAddr,
        _running: std::sync::mpsc::Sender<()>,
    }

    impl StalledServer {
        fn start(answer_discovery: bool) -> Self {
            use std::io::Write;

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let (running, test_ended) = std::sync::mpsc::channel::<()>();
            std::thread::spawn(move || {
                let mut held = Vec::new();
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            if answer_discovery
                                && MockIssuer::read_request(&mut stream).path
                                    == "/.well-known/openid-configuration"
                            {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                continue;
                            }
                            held.push(stream);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            if let Err(std::sync::mpsc::RecvTimeoutError::Disconnected) =
                                test_ended.recv_timeout(Duration::from_millis(10))
                            {
                                return;
                            }
                        }
                        Err(e) => panic!("accepting a connection failed: {e}"),
                    }
                }
            });
            StalledServer {
                address,
                _running: running,
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.address)
        }
    }

    /// What a call against a [`StalledServer`] may take beyond its own bound: the
    /// work no timeout covers, such as building its client, on a machine loaded
    /// by the whole suite.
    const STALL_SLACK: Duration = Duration::from_secs(5);

    /// Run `call`, which talks to a [`StalledServer`], and return its output and
    /// how long it took. It must end within `bound` plus [`STALL_SLACK`]: the
    /// server never answers, so a call missing its timeout fails the test here
    /// rather than hanging it.
    fn run_stalled<T>(
        bound: Duration,
        call: impl std::future::Future<Output = T>,
    ) -> (T, Duration) {
        let limit = bound + STALL_SLACK;
        let started = Instant::now();
        let output = current_thread_runtime()
            .block_on(async { tokio::time::timeout(limit, call).await })
            .unwrap_or_else(|_| panic!("the call did not end within {limit:?}"));
        (output, started.elapsed())
    }

    /// A grant sent and then given up on may have rotated the refresh token, so
    /// one without its whole [`REFRESH_TIMEOUT`] before the deadline is not sent
    /// at all.
    #[test]
    fn a_grant_with_too_little_time_left_is_not_sent() {
        let issuer = RotatingIssuer::start("refresh-token");
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);

        let failure = current_thread_runtime().block_on(refresh_access_token(
            &entry,
            None,
            Instant::now() + REFRESH_TIMEOUT / 2,
            &discard_rotated,
        ));

        let Err(RefreshFailure::OutOfTime(why)) = failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert!(why.starts_with("token refresh not sent: "), "{why}");
        assert!(
            why.ends_with(&format!("and it may take {REFRESH_TIMEOUT:?}")),
            "{why}"
        );
        assert_eq!(issuer.grants(), 0);
    }

    /// A discovery that does not answer is given up on in time for the grant to
    /// have its whole [`REFRESH_TIMEOUT`] before the deadline, at the deadline
    /// less that timeout at the latest. Here it only reads the issuer's kind,
    /// for a credential that records its token endpoint, so it gets a share of
    /// that ([`DiscoveryFor::Remembering`]), and the grant goes there and
    /// succeeds.
    /// The deadline leaves discovery a fraction of [`DISCOVERY_TIMEOUT`], so a
    /// discovery held for that whole timeout would send the grant after the
    /// deadline.
    #[test]
    fn a_stalled_discovery_leaves_the_grant_its_whole_timeout() {
        let issuer = TenantIssuer::start("t1");
        issuer.state().discovery_delay = Duration::from_secs(3600);
        let recorded = format!("{}/oauth/token", issuer.url());
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.auth_token_endpoint = Some(recorded.clone());
        let deadline = Instant::now() + REFRESH_TIMEOUT + DISCOVERY_TIMEOUT / 4;

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                Some(&proxy_owner(&recorded)),
                deadline,
                &discard_rotated,
            ))
            .unwrap();

        assert_eq!(refreshed.refresh_token, "r1");
        let granted_at = issuer.state().granted_at.clone();
        assert_eq!(granted_at.len(), 1);
        let left = deadline.saturating_duration_since(granted_at[0]);
        assert!(
            left >= REFRESH_TIMEOUT / 4,
            "the grant reached the issuer with {left:?} left"
        );
    }

    /// A tenant switch during a restore gets only the time a grant after it can
    /// spare, so one slower than that is given up on, with nothing sent after
    /// it, rather than left its own timeout to hold the grant past the deadline.
    #[test]
    fn a_tenant_switch_slower_than_the_time_to_spare_runs_the_restore_out_of_time() {
        let issuer = TenantIssuer::start("t2");
        issuer.state().stall_switches = 1;
        let wanted = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
        let mut minted = wanted.clone();
        minted.tenant_id = "t2".into();
        // Less to spare than the switch's own timeout, which would end it later.
        let deadline = Instant::now() + REFRESH_TIMEOUT + REFRESH_TIMEOUT / 2;

        let failure = current_thread_runtime().block_on(restore_default_tenant(
            &auth_client(),
            &wanted,
            minted,
            &issuer.url(),
            &format!("{}/oauth/token", issuer.url()),
            "client-id",
            deadline,
            &discard_rotated,
        ));

        let Err(RefreshFailure::OutOfTime(why)) = failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert!(
            why.starts_with("setting the default organization to t1 took longer than"),
            "{why}"
        );
        let state = issuer.state();
        assert_eq!((state.grants, state.refused), (0, 0));
    }

    /// A credential that cannot be refreshed says so, and how to fix it, even
    /// with no time left to send anything.
    #[test]
    fn a_credential_that_cannot_be_refreshed_says_so_however_little_time_is_left() {
        let mut entry = stored_entry("https://auth.acme.example", "t1", IssuerKind::Oidc);
        entry.auth_token_endpoint = Some("http://app.acme.example/auth/cli/token".to_string());
        let failure = current_thread_runtime().block_on(refresh_access_token(
            &entry,
            None,
            Instant::now(),
            &discard_rotated,
        ));
        assert!(
            matches!(failure, Err(RefreshFailure::TokenEndpoint(_))),
            "{failure:?}"
        );

        entry.auth_domain = None;
        let failure = current_thread_runtime().block_on(refresh_access_token(
            &entry,
            None,
            Instant::now(),
            &discard_rotated,
        ));
        let Err(RefreshFailure::Failed(why)) = failure else {
            panic!("expected a plain failure, got {failure:?}");
        };
        assert!(why.contains("no auth_domain stored"), "{why}");
    }

    /// A grant that lands in another tenant rotates the refresh token, so it is
    /// saved before the restore starts, and after each of the restore's grants.
    /// A restore that runs out of time, here at a tenant switch that never
    /// answers, asks for another try, and that try restores the tenant with the
    /// saved token. What is saved is the refresh token alone: the
    /// stored credential keeps its access token and tenant until the restore
    /// succeeds.
    #[test]
    fn a_tenant_restore_out_of_time_keeps_the_rotated_token_for_the_next_try() {
        let issuer = TenantIssuer::start("t2");
        // The switch gets only what the restore's grant leaves spare, less than
        // its own timeout, so that bound, not the switch's timeout, ends it.
        issuer.state().stall_switches = 1;
        let dir = tempfile::tempdir().unwrap();
        let stale = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
        let store = file_store(&dir, &[("acme", stale.clone())]);
        let renew = || {
            renew_stored(&store, "default", "acme", |e, deadline, save| {
                current_thread_runtime().block_on(refresh_access_token(e, None, deadline, save))
            })
            .unwrap()
            .expect("the credential is still stored")
        };

        let failure = renew().unwrap_err();
        assert!(
            matches!(failure, RefreshFailure::OutOfTime(_)),
            "{failure:?}"
        );
        assert!(failure.message("acme").contains("Try again"));
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.refresh_token, "r1");
        assert_eq!(kept.access_token, stale.access_token);
        assert_eq!(kept.tenant_id, "t1");

        issuer.state().stall_switches = 0;
        let renewed = renew().unwrap();
        assert_eq!(renewed.tenant_id, "t1");
        assert_eq!(renewed.refresh_token, "r3");
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.access_token, renewed.access_token);
        let state = issuer.state();
        assert_eq!((state.grants, state.refused), (3, 0));
    }

    /// A rotated refresh token is saved only over the stored credential it came
    /// from: a login stored meanwhile is newer, and is kept and used.
    #[test]
    fn a_rotated_refresh_token_is_saved_only_over_the_credential_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let stale = stored_entry("https://issuer.example", "t1", IssuerKind::TenantApi);
        let store = file_store(&dir, &[("acme", stale.clone())]);
        let out_of_time = || Err(RefreshFailure::OutOfTime("cut".into()));

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let renewed = renew_stored(&store, "default", "acme", |_, _, save| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            save("r1");
            save("r2");
            out_of_time()
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            renewed.unwrap_err(),
            RefreshFailure::OutOfTime("cut".into())
        );
        assert_eq!(calls.into_inner(), 1, "a saved token is no successor");
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.refresh_token, "r2");
        assert_eq!(kept.access_token, stale.access_token);

        let mut login = stale.clone();
        login.access_token = jwt_with_payload(r#"{"tenantId":"t2","exp":4102444800}"#);
        login.refresh_token = "login".into();
        store_credential_in(&store, "default", "acme", stale).unwrap();
        let renewed = renew_stored(&store, "default", "acme", |_, _, save| {
            save("r1");
            store_credential_in(&store, "default", "acme", login.clone()).unwrap();
            save("r2");
            out_of_time()
        })
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(renewed.refresh_token, "login");
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.refresh_token, "login");
    }

    /// Renewals of different credentials hold different locks: one stalled at its
    /// provider leaves another deployment's renewal to go ahead at once.
    #[test]
    fn a_stalled_renewal_holds_up_no_other_credentials() {
        let stalled = StalledServer::start(false);
        let fine = RotatingIssuer::start("refresh-token");
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(
            &dir,
            &[
                (
                    "stalled",
                    stored_entry(&stalled.url(), "t1", IssuerKind::Oidc),
                ),
                ("fine", stored_entry(&fine.url(), "t1", IssuerKind::Oidc)),
            ],
        );
        let renew = |deployment| {
            renew_stored(&store, "default", deployment, |e, deadline, save| {
                current_thread_runtime().block_on(refresh_access_token(e, None, deadline, save))
            })
            .unwrap()
            .expect("the credential is still stored")
        };

        std::thread::scope(|scope| {
            let held = scope.spawn(|| renew("stalled"));
            while !renewing()
                .iter()
                .any(|(_, _, deployment)| deployment == "stalled")
            {
                assert!(!held.is_finished(), "the stalled renewal ended early");
                std::thread::sleep(Duration::from_millis(5));
            }
            let started = Instant::now();
            let renewed = renew("fine").expect("the other renewal goes ahead");
            assert_eq!(renewed.refresh_token, "r1");
            assert!(
                started.elapsed() < DISCOVERY_TIMEOUT,
                "waited {:?}",
                started.elapsed()
            );
            assert!(!held.is_finished(), "the stalled renewal ended first");
            assert!(held.join().unwrap().is_err());
        });
        let kept = credential_in(&store, "default", "fine").unwrap().unwrap();
        assert_eq!(kept.refresh_token, "r1");
    }

    /// The renewal lock goes with its holder however it ends, a panic included,
    /// so the next caller renews at once rather than wait out its deadline.
    #[test]
    fn a_renewal_that_panics_releases_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let stale = stored_entry("https://issuer.example", "t1", IssuerKind::Oidc);
        let store = file_store(&dir, &[("acme", stale)]);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            renew_stored(&store, "default", "acme", |_, _, _| {
                panic!("refresh panicked")
            })
        }));
        assert!(panicked.is_err());

        let started = Instant::now();
        let renewed = renew_stored(&store, "default", "acme", |_, _, _| {
            Err(RefreshFailure::Failed("refused".into()))
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            renewed.unwrap_err(),
            RefreshFailure::Failed("refused".into())
        );
        assert!(
            started.elapsed() < REFRESH_DEADLINE / 2,
            "waited {:?}",
            started.elapsed()
        );
    }

    /// Bazel runs its credential helpers in parallel, so against a stalled
    /// provider every one of them must fail by its deadline. Those queued behind
    /// the first refresh spend their deadline waiting for it rather than each
    /// running another: four in turn would take four deadlines.
    #[test]
    fn callers_queued_behind_a_stalled_refresh_fail_by_their_own_deadline() {
        let provider = StalledServer::start(false);
        let dir = tempfile::tempdir().unwrap();
        let stored = stored_entry(&provider.url(), "t1", IssuerKind::Oidc);
        let path = dir.path().join("credentials.json");
        let store = file_store(&dir, &[("acme", stored.clone())]);
        let callers = 4;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(callers));
        let (done, outcomes) = std::sync::mpsc::channel();
        for _ in 0..callers {
            let (barrier, done, path) = (barrier.clone(), done.clone(), path.clone());
            std::thread::spawn(move || {
                barrier.wait();
                let started = Instant::now();
                let renewed = renew_stored(
                    &CredentialStore::File(path),
                    "default",
                    "acme",
                    |e, deadline, save| {
                        current_thread_runtime()
                            .block_on(refresh_access_token(e, None, deadline, save))
                    },
                );
                let _ = done.send((renewed.unwrap(), started.elapsed()));
            });
        }

        let limit = REFRESH_DEADLINE + STALL_SLACK;
        for _ in 0..callers {
            let (renewed, elapsed) = outcomes
                .recv_timeout(limit)
                .unwrap_or_else(|_| panic!("a caller did not end within {limit:?}"));
            assert!(
                matches!(renewed, Some(Err(RefreshFailure::OutOfTime(_)))),
                "{renewed:?}"
            );
            assert!(elapsed < limit, "took {elapsed:?}");
        }
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.refresh_token, stored.refresh_token);
    }

    /// A grant that never answers, after a prompt discovery, fails at
    /// [`REFRESH_TIMEOUT`] rather than taking the rest of the deadline. It runs
    /// out of time, like a grant the deadline cuts, so it asks for another try
    /// rather than a login.
    #[test]
    fn a_grant_that_stops_answering_runs_out_of_time_at_the_request_timeout() {
        let provider = StalledServer::start(true);
        let entry = stored_entry(&provider.url(), "t1", IssuerKind::Oidc);

        let (failure, elapsed) = run_stalled(
            REFRESH_DEADLINE,
            refresh_access_token(&entry, None, deadline(), &discard_rotated),
        );

        let Err(RefreshFailure::OutOfTime(why)) = failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert_eq!(why, "token refresh request timed out");
        assert!(elapsed >= REFRESH_TIMEOUT, "took {elapsed:?}");
    }

    /// A grant whose answer stops after its headers times out on its body, and
    /// runs out of time like one that never answers, rather than failing to parse.
    #[test]
    fn a_grant_whose_body_stops_coming_runs_out_of_time_at_the_request_timeout() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (_running, test_ended) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let (mut discovery, _) = listener.accept().unwrap();
            MockIssuer::read_request(&mut discovery);
            discovery
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let (mut grant, _) = listener.accept().unwrap();
            MockIssuer::read_request(&mut grant);
            grant
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 64\r\n\r\n{")
                .unwrap();
            let _ = test_ended.recv();
        });
        let entry = stored_entry(&format!("http://{address}"), "t1", IssuerKind::Oidc);

        let (failure, elapsed) = run_stalled(
            REFRESH_DEADLINE,
            refresh_access_token(&entry, None, deadline(), &discard_rotated),
        );

        let Err(RefreshFailure::OutOfTime(why)) = failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert_eq!(why, "token refresh request timed out");
        assert!(elapsed >= REFRESH_TIMEOUT, "took {elapsed:?}");
    }

    #[test]
    fn a_tenant_switch_that_stops_answering_fails_at_the_request_timeout() {
        let provider = StalledServer::start(false);

        let (result, elapsed) = run_stalled(
            REFRESH_TIMEOUT,
            set_default_tenant(&auth_client(), &provider.url(), "bearer", "t2"),
        );

        let error = result.unwrap_err().to_string();
        assert_eq!(error, "setting the default organization request timed out");
        assert!(elapsed >= REFRESH_TIMEOUT, "took {elapsed:?}");
    }

    /// The exchange of CI's API token runs in Bazel's credential helper, so an
    /// issuer that stops answering must fail it inside Bazel's limit.
    #[test]
    fn an_api_token_exchange_that_stops_answering_fails_at_its_timeout() {
        let issuer = StalledServer::start(false);
        let env = AuthEnv {
            domain: issuer.url(),
            client_id: "client".to_string(),
            scopes: Vec::new(),
            authorize_params: BTreeMap::new(),
            token_endpoint: Ok(None),
        };

        let (result, elapsed) = run_stalled(
            API_TOKEN_EXCHANGE_TIMEOUT,
            exchange_api_token("client-id", "secret", ApiTokenShape::Bare, &env),
        );

        let error = result.unwrap_err().to_string();
        assert_eq!(error, "API token exchange request timed out");
        assert!(elapsed >= API_TOKEN_EXCHANGE_TIMEOUT, "took {elapsed:?}");
    }

    #[test]
    fn a_code_exchange_that_stops_answering_fails_the_login_at_its_timeout() {
        let issuer = StalledServer::start(false);

        let (result, elapsed) = run_stalled(
            CODE_EXCHANGE_TIMEOUT,
            exchange_code(
                &auth_client(),
                &format!("{}/oauth/token", issuer.url()),
                "client-id",
                "http://localhost/callback",
                "code",
                "verifier",
            ),
        );

        let error = result.err().unwrap().to_string();
        assert_eq!(error, "token exchange request timed out");
        assert!(elapsed >= CODE_EXCHANGE_TIMEOUT, "took {elapsed:?}");
    }

    /// Discovery that never answers falls back to the conventional endpoints at
    /// [`DISCOVERY_TIMEOUT`].
    #[test]
    fn a_discovery_that_stops_answering_falls_back_at_its_timeout() {
        let issuer = StalledServer::start(false);

        let (endpoints, elapsed) = run_stalled(
            DISCOVERY_TIMEOUT,
            resolve_oidc_endpoints(&auth_client(), &issuer.url(), DISCOVERY_TIMEOUT),
        );

        assert_eq!(endpoints.token, format!("{}/oauth/token", issuer.url()));
        assert_eq!(
            endpoints.unanswered.as_deref(),
            Some("connection timed out")
        );
        assert!(elapsed >= DISCOVERY_TIMEOUT, "took {elapsed:?}");
    }

    #[test]
    fn an_organization_list_that_stops_answering_fails_at_its_timeout() {
        let issuer = StalledServer::start(false);

        let (result, elapsed) =
            run_stalled(DISCOVERY_TIMEOUT, fetch_tenants(&issuer.url(), "bearer"));

        let error = result.unwrap_err().to_string();
        assert_eq!(error, "listing organizations request timed out");
        assert!(elapsed >= DISCOVERY_TIMEOUT, "took {elapsed:?}");
    }

    /// The protected-resource probe goes over https, so against a server that never
    /// answers it stalls in the TLS handshake, which its timeout covers too.
    #[test]
    fn a_protected_resource_probe_that_stops_answering_is_unreachable_at_its_timeout() {
        let host = StalledServer::start(false);

        let (discovery, elapsed) = run_stalled(
            DISCOVERY_TIMEOUT,
            probe_protected_resource(&host.address.to_string()),
        );

        let Discovery::Unreachable(why) = discovery else {
            panic!("expected the host to be unreachable");
        };
        assert_eq!(why, "connection timed out");
        assert!(elapsed >= DISCOVERY_TIMEOUT, "took {elapsed:?}");
    }

    #[test]
    fn a_failed_grant_is_reported_as_a_plain_failure() {
        let issuer = MockIssuer::start(2, |request| match request.path.as_str() {
            "/oauth/token" => (401, r#"{"errors":["invalid_grant"]}"#.into()),
            _ => respond_to_grant(request, "t1"),
        });
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);

        let failure = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap_err();
        let RefreshFailure::Failed(why) = failure else {
            panic!("expected a plain failure, got {failure:?}");
        };
        assert!(
            why.contains("HTTP 401") && why.contains("invalid_grant"),
            "{why}"
        );
        issuer.finish();
    }

    #[test]
    fn a_refusal_names_the_call_with_its_status_and_body() {
        let issuer = MockIssuer::start(1, |_| (401, r#"{"errors":["invalid_grant"]}"#.into()));
        let error = current_thread_runtime()
            .block_on(send_json::<serde_json::Value>(
                auth_client()
                    .post(format!("{}/oauth/token", issuer.url()))
                    .form(&[("grant_type", "refresh_token")]),
                "token refresh",
            ))
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("token refresh failed (HTTP 401 Unauthorized): "),
            "{error}"
        );
        assert!(
            error.ends_with(r#"{"errors":["invalid_grant"]}"#),
            "{error}"
        );
        issuer.finish();
    }

    #[test]
    fn selecting_an_organization_needs_a_refresh_token() {
        let mut entry = stored_entry("http://127.0.0.1:1", "t1", IssuerKind::TenantApi);
        entry.refresh_token.clear();
        let error = current_thread_runtime()
            .block_on(select_tenant(&entry, "t2", None, deadline()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no refresh token stored"), "{error}");
    }

    #[test]
    fn selecting_an_organization_sets_the_default_tenant_then_refreshes() {
        let issuer = MockIssuer::start(3, |request| match request.path.as_str() {
            TENANT_API_SWITCH_PATH => {
                assert_eq!(request.method, "PUT");
                assert!(
                    request.body.contains(r#""tenantId":"t2""#),
                    "{}",
                    request.body
                );
                (200, "{}".into())
            }
            _ => respond_to_grant(request, "t2"),
        });
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let selected = current_thread_runtime()
            .block_on(select_tenant(&entry, "t2", None, deadline()))
            .unwrap();
        assert_eq!(selected.tenant_id, "t2");

        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec![
                "/.well-known/openid-configuration",
                TENANT_API_SWITCH_PATH,
                "/oauth/token"
            ]
        );
    }

    #[test]
    fn organizations_are_named_from_the_tenants_endpoint() {
        let issuer = MockIssuer::start(1, |request| {
            assert_eq!(request.path, TENANT_API_TENANTS_PATH);
            assert!(
                request.headers.contains("authorization: bearer "),
                "{}",
                request.headers
            );
            (
                200,
                r#"{"tenants":[{"tenantId":"t1","name":"Acme"},{"tenantId":"t2","name":""}],"activeTenant":{"tenantId":"t1"}}"#.into(),
            )
        });
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let orgs = current_thread_runtime().block_on(list_organizations(&entry));
        let listed: Vec<_> = orgs
            .iter()
            .map(|o| (o.id.as_str(), o.name.as_str()))
            .collect();
        assert_eq!(listed, vec![("t1", "Acme"), ("t2", "t2")]);
        issuer.finish();
    }

    #[test]
    fn urldecode_reassembles_percent_and_plus() {
        assert_eq!(urldecode("a%20b"), "a b");
        assert_eq!(urldecode("a+b"), "a b");
        // Percent-encoded bytes reassemble into one multi-byte UTF-8 char.
        assert_eq!(urldecode("%E2%82%AC"), "€");
        assert_eq!(urldecode("plain"), "plain");
        // Invalid hex after `%` is skipped rather than emitted.
        assert_eq!(urldecode("%zz"), "");
    }

    #[test]
    fn extract_query_param_reads_callback_values() {
        let path = "/oauth2/callback?code=abc&state=nonce.1234";
        assert_eq!(extract_query_param(path, "code"), Some("abc".to_string()));
        assert_eq!(
            extract_query_param(path, "state"),
            Some("nonce.1234".to_string())
        );
        // Missing key and no query string both yield None.
        assert_eq!(extract_query_param(path, "error"), None);
        assert_eq!(extract_query_param("/oauth2/callback", "code"), None);
        // The value is url-decoded, and an empty value is Some(""), not None.
        assert_eq!(
            extract_query_param("/cb?code=a%20b", "code"),
            Some("a b".to_string())
        );
        assert_eq!(
            extract_query_param("/cb?code=", "code"),
            Some("".to_string())
        );
        // First occurrence wins.
        assert_eq!(
            extract_query_param("/cb?code=first&code=second", "code"),
            Some("first".to_string())
        );
    }

    #[test]
    fn parse_pasted_callback_reads_a_url_or_an_opaque_code() {
        for (input, code, state) in [
            (
                "  http://localhost:54321/callback?code=abc123&state=nonce.54321  ",
                "abc123",
                Some("nonce.54321"),
            ),
            ("abc123", "abc123", None),
            ("YWJjMTIz==", "YWJjMTIz==", None),
            ("opaque-code=value", "opaque-code=value", None),
            ("error=opaque", "error=opaque", None),
        ] {
            assert_eq!(
                parse_pasted_callback(input).unwrap(),
                (code.to_string(), state.map(str::to_string))
            );
        }
        assert_eq!(
            parse_pasted_callback("https://x/cb?code=a%2Fb").unwrap().0,
            "a/b"
        );

        // An authorize error the browser was redirected with is reported as one,
        // rather than as a missing `code`.
        let err = parse_pasted_callback(
            "http://localhost:54321/callback?error=access_denied&error_description=nope",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("access_denied") && err.contains("nope"),
            "{err}"
        );

        assert!(
            parse_pasted_callback("http://localhost:54321/callback")
                .unwrap_err()
                .to_string()
                .contains("no `code` parameter")
        );
        assert!(
            parse_pasted_callback("   ")
                .unwrap_err()
                .to_string()
                .contains("no authorization code")
        );
    }

    #[test]
    fn callback_state_policy_requires_listener_state_and_checks_pasted_state() {
        assert!(callback_state_matches("expected", Some("expected"), true));
        assert!(!callback_state_matches("expected", Some("wrong"), true));
        assert!(!callback_state_matches("expected", None, true));
        assert!(callback_state_matches("expected", None, false));
        assert!(!callback_state_matches("expected", Some("wrong"), false));
    }

    /// Serve one PKCE token exchange on a local port, the way a self-hosted
    /// issuer with no discovery document does: 404 the OIDC discovery request,
    /// then answer the `POST /oauth/token` of `code=auth-code` with `status`
    /// and the JSON `body`. Returns the issuer URL and the server's thread.
    fn serve_token_exchange(
        status: &'static str,
        body: String,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};

        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let issuer = format!("http://{}", server.local_addr().unwrap());
        let responder = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut discovery = [0; 1024];
            let read = stream.read(&mut discovery).unwrap();
            let discovery = String::from_utf8_lossy(&discovery[..read]).to_string();
            assert!(
                discovery.starts_with("GET /.well-known/openid-configuration HTTP/1.1"),
                "{discovery}"
            );
            write!(
                stream,
                "HTTP/1.1 404 Not Found\r\n{TENANT_API_TRACE_HEADER}: mock\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            drop(stream);

            let (mut stream, _) = server.accept().unwrap();
            let mut request = Vec::new();
            loop {
                let mut chunk = [0; 1024];
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
                if read == 0 || String::from_utf8_lossy(&request).contains("code_verifier=verifier")
                {
                    break;
                }
            }
            let request = String::from_utf8(request).unwrap();
            assert!(request.starts_with("POST /oauth/token HTTP/1.1"));
            assert!(request.contains("code=auth-code"));
            assert!(request.contains("redirect_uri=http%3A%2F%2Flocalhost%2Fcallback"));
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });
        (issuer, responder)
    }

    /// A session for `issuer` that is completed by pasting a code. A pasted
    /// code carries no state, which `require_state = false` allows; the nonce
    /// still has to be here for the flow to build.
    fn pasted_code_session(issuer: String) -> AuthSession {
        AuthSession {
            url: "https://auth.example/authorize".to_string(),
            inner: Mutex::new(Some(AuthSessionInner {
                listener: None,
                code_verifier: "verifier".to_string(),
                redirect_uri: "http://localhost/callback".to_string(),
                env: AuthEnv {
                    domain: issuer,
                    client_id: "client".to_string(),
                    scopes: Vec::new(),
                    authorize_params: BTreeMap::new(),
                    token_endpoint: Ok(None),
                },
                expected_state: "nonce.54321".to_string(),
                prefer_id_token: false,
                aspect_cloud: false,
                issuer_kind: IssuerKind::Oidc,
            })),
        }
    }

    fn tokio_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn finish_auth_session_exchanges_a_pasted_code_once() {
        let token = jwt_with_exp(None);
        let (issuer, responder) = serve_token_exchange(
            "200 OK",
            format!(r#"{{"access_token":"{token}","refresh_token":"refresh"}}"#),
        );
        let session = pasted_code_session(issuer);
        let runtime = tokio_runtime();
        let _runtime = runtime.enter();

        let credentials = finish_auth_session(&session, Some("auth-code")).unwrap();
        assert_eq!(credentials.access_token, token);
        // The session was built when discovery had said nothing (plain OIDC); the
        // 404 discovery answer still carried the tenant API's trace header, so the
        // completed login records the tenant API rather than the earlier miss.
        assert_eq!(credentials.issuer_kind, IssuerKind::TenantApi);
        responder.join().unwrap();
        let err = finish_auth_session(&session, Some("auth-code")).unwrap_err();
        assert!(err.to_string().contains("already consumed"), "{err}");
        assert!(
            err.downcast_ref::<TaskExit>().is_none(),
            "a consumed session is a bug, reported with its traceback"
        );
    }

    #[test]
    fn finish_auth_session_ends_the_task_when_the_issuer_refuses_the_client() {
        let (issuer, responder) = serve_token_exchange(
            "401 Unauthorized",
            r#"{"error":"invalid_client","error_description":"Client authentication failed"}"#
                .to_string(),
        );
        let session = pasted_code_session(issuer);
        let runtime = tokio_runtime();
        let _runtime = runtime.enter();

        let err = finish_auth_session(&session, Some("auth-code")).unwrap_err();
        responder.join().unwrap();
        let exit = err.downcast_ref::<TaskExit>().expect("a TaskExit");
        assert_eq!(exit.code, 1);
        let message = exit.message.as_deref().unwrap();
        assert!(
            message.starts_with(
                "login failed: token exchange failed (HTTP 401 Unauthorized): {\"error\":\"invalid_client\""
            ),
            "{message}"
        );
        assert!(
            message.ends_with("\n\nThe issuer does not accept client ID \"client\". It must be registered as a public client that allows PKCE without a client secret."),
            "{message}"
        );
    }

    #[test]
    fn finish_auth_session_ends_the_task_on_a_pasted_authorize_error() {
        let session = pasted_code_session("http://unused.invalid".to_string());
        let err = finish_auth_session(
            &session,
            Some("http://localhost/callback?error=access_denied&error_description=User%20declined"),
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<TaskExit>()
                .and_then(|e| e.message.as_deref()),
            Some(
                "login failed: the issuer refused the authorization: access_denied User declined\n\nThe login was declined in the browser."
            )
        );
    }

    #[test]
    fn finish_auth_session_ends_the_task_on_a_refused_browser_callback() {
        use std::io::{Read, Write};

        let runtime = tokio_runtime();
        let _runtime = runtime.enter();
        let listener = block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let address = listener.local_addr().unwrap();
        let session = pasted_code_session("http://unused.invalid".to_string());
        session.inner.lock().unwrap().as_mut().unwrap().listener = Some(listener);
        let browser = std::thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect(address).unwrap();
            write!(
                stream,
                "GET /callback?error=access_denied HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap();
            let mut page = String::new();
            stream.read_to_string(&mut page).unwrap();
            page
        });

        let err = finish_auth_session(&session, None).unwrap_err();
        assert_eq!(
            err.downcast_ref::<TaskExit>()
                .and_then(|e| e.message.as_deref()),
            Some(
                "login failed: the issuer refused the authorization: access_denied\n\nThe login was declined in the browser."
            )
        );
        let page = browser.join().unwrap();
        assert!(page.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{page}");
        assert!(page.contains("<h2>Login failed</h2>"), "{page}");
        assert!(!page.contains("window.close"), "{page}");
    }

    #[test]
    fn callback_page_fills_in_its_text_and_closes_only_when_asked() {
        let page = callback_page("Authenticated", "Login successful", "Close this tab.", true);
        assert!(page.contains("<title>Authenticated — Aspect Build</title>"));
        assert!(page.contains("<h2>Login successful</h2>"));
        assert!(page.contains("<p>Close this tab.</p>"));
        assert!(page.contains("setTimeout(window.close, 10000)"));
        assert!(
            page.contains("* { margin: 0;"),
            "CSS braces survive formatting"
        );
        assert!(!callback_page("t", "h", "m", false).contains("window.close"));
    }

    #[test]
    fn oauth_error_hint_covers_the_codes_with_a_remedy() {
        let deployment = LoginTarget {
            client_id: "client".to_string(),
            aspect_cloud: false,
        };
        let aspect_cloud = LoginTarget {
            client_id: "client".to_string(),
            aspect_cloud: true,
        };
        assert!(
            oauth_error_hint("invalid_client", &deployment)
                .unwrap()
                .contains("registered as a public client")
        );
        let cloud = oauth_error_hint("invalid_client", &aspect_cloud).unwrap();
        assert!(cloud.contains("problem on Aspect's side"), "{cloud}");
        assert!(!cloud.contains("PKCE"), "{cloud}");
        assert_eq!(
            oauth_error_hint("invalid_grant", &deployment).as_deref(),
            Some("The authorization code expired or was already used. Run the login again.")
        );
        assert!(oauth_error_hint("access_denied", &aspect_cloud).is_some());
        assert_eq!(oauth_error_hint("server_error", &deployment), None);
    }

    #[test]
    fn login_failure_reports_one_line_then_any_hint() {
        let message = |err: anyhow::Error, hint: Option<&str>| {
            login_failure(&err, hint.map(str::to_owned))
                .downcast_ref::<TaskExit>()
                .and_then(|e| e.message.clone())
                .unwrap()
        };
        assert_eq!(
            message(anyhow::anyhow!("callback state did not match"), None),
            "login failed: callback state did not match"
        );
        assert_eq!(
            message(anyhow::anyhow!("nope"), Some("Try again.")),
            "login failed: nope\n\nTry again."
        );
        assert_eq!(
            message(
                AuthorizeRefusal {
                    error: "temporarily_unavailable".to_string(),
                    description: String::new(),
                }
                .into(),
                None
            ),
            "login failed: the issuer refused the authorization: temporarily_unavailable"
        );
    }

    #[test]
    fn oauth_error_code_reads_either_kind_of_refusal() {
        let refusal = |body: &str| -> anyhow::Error {
            HttpRefusal {
                what: "token exchange".to_string(),
                status: reqwest::StatusCode::BAD_REQUEST,
                body: body.to_string(),
            }
            .into()
        };
        assert_eq!(
            oauth_error_code(&refusal(r#"{"error":"invalid_grant"}"#)).as_deref(),
            Some("invalid_grant")
        );
        assert_eq!(oauth_error_code(&refusal("<html>Bad Gateway</html>")), None);
        let authorize: anyhow::Error = AuthorizeRefusal {
            error: "access_denied".to_string(),
            description: String::new(),
        }
        .into();
        assert_eq!(
            oauth_error_code(&authorize).as_deref(),
            Some("access_denied")
        );
        assert_eq!(oauth_error_code(&anyhow::anyhow!("other")), None);
    }

    #[test]
    fn api_token_hint_only_for_a_refused_token() {
        let refusal = |status: u16| -> anyhow::Error {
            HttpRefusal {
                what: "API token exchange".to_string(),
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                body: String::new(),
            }
            .into()
        };
        assert!(
            api_token_hint(&refusal(401))
                .unwrap()
                .starts_with("The API token was rejected.")
        );
        assert!(api_token_hint(&refusal(403)).is_some());
        assert_eq!(api_token_hint(&refusal(500)), None);
        assert_eq!(
            api_token_hint(&anyhow::anyhow!("invalid API token format")),
            None
        );
    }

    #[test]
    fn http_refusal_reads_the_oauth_error_code_from_its_body() {
        let refusal = |body: &str| HttpRefusal {
            what: "token exchange".to_string(),
            status: reqwest::StatusCode::UNAUTHORIZED,
            body: body.to_string(),
        };
        assert_eq!(
            refusal(r#"{"error": "invalid_client", "error_description": "x"}"#).oauth_error(),
            Some("invalid_client".to_string())
        );
        assert_eq!(refusal(r#"{"message":"nope"}"#).oauth_error(), None);
        assert_eq!(refusal("not json").oauth_error(), None);
        assert_eq!(
            refusal("").to_string(),
            "token exchange failed (HTTP 401 Unauthorized): "
        );
    }

    #[test]
    fn a_best_effort_read_goes_on_logged_out_of_a_keychain_no_one_can_open() {
        let refused = || -> anyhow::Result<Option<u8>> {
            Err(KeychainNeedsDialog { why: "a CI job" }.into())
        };
        assert_eq!(best_effort(refused(), false, || None).unwrap(), None);
        assert!(KEYCHAIN_REFUSED.load(std::sync::atomic::Ordering::SeqCst));
        // A required read ends the task with the refusal alone, no traceback.
        let required = best_effort(refused(), true, || None).unwrap_err();
        let exit = required.downcast_ref::<TaskExit>().expect("a TaskExit");
        assert_eq!(exit.code, 1);
        assert_eq!(
            exit.message.as_deref(),
            Some(KeychainNeedsDialog { why: "a CI job" }.to_string().as_str())
        );
        let other = best_effort::<Option<u8>>(Err(anyhow::anyhow!("disk on fire")), true, || None);
        assert_eq!(other.unwrap_err().to_string(), "disk on fire");
        let other = best_effort::<Option<u8>>(Err(anyhow::anyhow!("disk on fire")), false, || None);
        assert_eq!(other.unwrap_err().to_string(), "disk on fire");
        assert_eq!(best_effort(Ok(Some(3u8)), false, || None).unwrap(), Some(3));
        // A best-effort read that reaches the store clears the flag.
        assert!(!KEYCHAIN_REFUSED.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_refused_keychain_ends_the_task_saying_what_it_refused() {
        let refused = keychain_refusal(
            Some("not logging in"),
            KeychainNeedsDialog {
                why: "an SSH session",
            }
            .into(),
        );
        let message = refused
            .downcast_ref::<TaskExit>()
            .and_then(|e| e.message.clone())
            .unwrap();
        assert!(
            message.starts_with("not logging in: the macOS Keychain needs a dialog"),
            "{message}"
        );
        assert!(message.contains("in an SSH session"), "{message}");
        let other = keychain_refusal(Some("not logging in"), anyhow::anyhow!("disk on fire"));
        assert!(other.downcast_ref::<TaskExit>().is_none());
        assert_eq!(other.to_string(), "disk on fire");
    }

    /// A credential store that cannot be opened leaves the deployment
    /// configured, so the removal can be retried where it can, rather than
    /// orphaning the credential.
    #[test]
    fn removing_a_deployment_clears_its_credential_before_its_config_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let names = || -> Vec<String> {
            load_config_file(&path)
                .unwrap()
                .into_iter()
                .map(|d| d.name)
                .collect()
        };
        modify_deployments(&path, |d| {
            *d = vec![dep("acme", true), dep("other", false)];
            Ok(())
        })
        .unwrap();

        let err = remove_deployment_at(&path, "acme", |_| {
            Err(KeychainNeedsDialog { why: "a CI job" }.into())
        })
        .unwrap_err();
        assert!(
            err.downcast_ref::<KeychainNeedsDialog>().is_some(),
            "{err:#}"
        );
        assert_eq!(names(), ["acme", "other"]);

        let mut forgot = Vec::new();
        let unknown = remove_deployment_at(&path, "nope", |name| {
            forgot.push(name.to_string());
            Ok(())
        });
        assert!(unknown.is_err());
        assert!(forgot.is_empty(), "an unknown name forgets nothing");

        remove_deployment_at(&path, "acme", |name| {
            forgot.push(name.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(forgot, ["acme"]);
        assert_eq!(names(), ["other"]);
    }

    /// An entry rewritten while its credentials were being forgotten (another
    /// `auth configure`) is kept, and the removal asks to be run again; one
    /// removed meanwhile reads as unknown.
    #[test]
    fn removing_a_deployment_keeps_an_entry_rewritten_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let write = |deployments: Vec<Deployment>| {
            modify_deployments(&path, |d| {
                *d = deployments;
                Ok(())
            })
            .unwrap()
        };
        write(vec![dep("acme", false)]);
        let err = remove_deployment_at(&path, "acme", |_| {
            let mut moved = dep("acme", false);
            moved.endpoints.cache = "remote.elsewhere".to_string();
            write(vec![moved]);
            Ok(())
        })
        .unwrap_err();
        let message = err
            .downcast_ref::<TaskExit>()
            .and_then(|e| e.message.clone())
            .unwrap();
        assert!(
            message.contains("run `aspect auth remove acme` again"),
            "{message}"
        );
        let left = load_config_file(&path).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].endpoints.cache, "remote.elsewhere");

        let err = remove_deployment_at(&path, "acme", |_| {
            write(Vec::new());
            Ok(())
        })
        .unwrap_err();
        let message = err
            .downcast_ref::<TaskExit>()
            .and_then(|e| e.message.clone())
            .unwrap();
        assert!(message.contains("unknown deployment"), "{message}");
    }

    /// An entry under Aspect Cloud's name shares its credential key with the
    /// built-in account, whose login must survive the entry's removal; the
    /// alias has no key of its own, so it forgets nothing either.
    #[test]
    fn removing_an_aspect_cloud_entry_keeps_the_aspect_cloud_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for name in [ASPECT_CLOUD_DEPLOYMENT_NAME, ASPECT_CLOUD_DEPLOYMENT_ALIAS] {
            modify_deployments(&path, |d| {
                *d = vec![dep(name, false), dep("other", false)];
                Ok(())
            })
            .unwrap();
            let mut forgot = Vec::new();
            remove_deployment_at(&path, name, |n| {
                forgot.push(n.to_string());
                Ok(())
            })
            .unwrap();
            assert!(forgot.is_empty(), "{name}: forgot {forgot:?}");
            let left: Vec<String> = load_config_file(&path)
                .unwrap()
                .into_iter()
                .map(|d| d.name)
                .collect();
            assert_eq!(left, ["other"], "{name}");
        }
    }

    #[test]
    fn is_remote_session_spots_ssh_without_a_forwarded_display() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            }
        };

        assert!(is_remote_session(env(&[(
            "SSH_CONNECTION",
            "10.0.0.1 22 10.0.0.2 22"
        )])));
        assert!(is_remote_session(env(&[("SSH_TTY", "/dev/pts/0")])));

        assert!(!is_remote_session(env(&[
            ("SSH_CONNECTION", "10.0.0.1 22 10.0.0.2 22"),
            ("DISPLAY", "localhost:10.0"),
        ])));
        assert!(!is_remote_session(env(&[
            ("SSH_CONNECTION", "10.0.0.1 22 10.0.0.2 22"),
            ("DISPLAY", "127.0.0.1:11"),
        ])));

        // A display on the remote host is not SSH-forwarded, even with a hostname.
        assert!(is_remote_session(env(&[
            ("SSH_CONNECTION", "127.0.0.1 22 127.0.0.1 22"),
            ("DISPLAY", ":0"),
        ])));
        assert!(is_remote_session(env(&[
            ("SSH_CONNECTION", "127.0.0.1 22 127.0.0.1 22"),
            ("DISPLAY", "unix:0"),
        ])));
        assert!(is_remote_session(env(&[
            ("SSH_CONNECTION", "127.0.0.1 22 127.0.0.1 22"),
            ("DISPLAY", "localhost:0"),
        ])));
        assert!(is_remote_session(env(&[
            ("SSH_CONNECTION", "127.0.0.1 22 127.0.0.1 22"),
            ("DISPLAY", "workstation:10.0"),
        ])));
        assert!(is_remote_session(env(&[
            ("SSH_TTY", "/dev/pts/0"),
            ("WAYLAND_DISPLAY", "wayland-0"),
        ])));

        assert!(!is_remote_session(env(&[])));
        assert!(!is_remote_session(env(&[("SSH_CONNECTION", "")])));
        assert!(!is_remote_session(env(&[("DISPLAY", ":0")])));
    }

    #[test]
    fn browser_launchers_has_a_platform_default() {
        assert!(!browser_launchers().is_empty());
    }

    #[test]
    fn launcher_probe_does_not_wait_for_a_long_running_child() {
        if std::env::var("ASPECT_LAUNCHER_TEST_CHILD").as_deref() == Ok("sleep") {
            std::thread::sleep(Duration::from_millis(500));
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("launcher_probe_does_not_wait_for_a_long_running_child")
            .env("ASPECT_LAUNCHER_TEST_CHILD", "sleep")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let started = Instant::now();
        assert!(launcher_started(child, Duration::from_millis(50)));
        assert!(started.elapsed() < Duration::from_millis(300));
    }

    #[cfg(unix)]
    #[test]
    fn launcher_failures_fall_through() {
        assert!(launch_first(
            &[&["false"], &["true"]],
            "https://example.com"
        ));
        assert!(!launch_first(
            &[&["false"], &["aspect-no-such-browser-launcher"]],
            "https://example.com"
        ));
    }

    /// The Google shape with a gateway token proxy: the deployment's discovery
    /// document as the CLI parses it, JSON and all.
    fn google_doc_with_token_endpoint(token_endpoint: &str) -> ProtectedResource {
        serde_json::from_value(serde_json::json!({
            "resource": "https://app.acme.example",
            "aspect_authorization_servers": [{
                "issuer": "https://accounts.google.com",
                "client_id": "c.apps.googleusercontent.com",
                "scopes": ["openid", "email"],
                "authorize_params": {"access_type": "offline", "prompt": "consent"},
                "token_endpoint": token_endpoint,
            }],
            "aspect_endpoints": {"cache": "cache.acme.example"},
        }))
        .unwrap()
    }

    #[test]
    fn an_advertised_token_endpoint_is_parsed_and_persisted() {
        let doc = google_doc_with_token_endpoint("https://app.acme.example/auth/cli/token");
        let servers = doc.auth_servers();
        assert_eq!(
            servers[0].token_endpoint.as_deref(),
            Some("https://app.acme.example/auth/cli/token")
        );

        let recorded = deployment_from_discovery(
            "acme".to_string(),
            "app.acme.example",
            &doc,
            Some(&servers[0]),
        );
        let json = serde_json::to_string(&recorded).unwrap();
        let reloaded: Deployment = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded, recorded);
        // Its host is the one the document came from, so it is bound to the
        // deployment and used.
        assert_eq!(
            vetted_token_endpoint(&reloaded),
            Ok(Some("https://app.acme.example/auth/cli/token".to_string()))
        );
        assert_eq!(
            auth_env_from(&reloaded).unwrap().login_token_endpoint(),
            Some("https://app.acme.example/auth/cli/token")
        );

        // An entry that omits it, or advertises a blank one, records nothing and
        // writes no key, so the login uses the issuer's discovered endpoint.
        let omitted: ProtectedResource = serde_json::from_value(serde_json::json!({
            "aspect_authorization_servers": [{
                "issuer": "https://accounts.google.com",
                "client_id": "c.apps.googleusercontent.com",
            }],
        }))
        .unwrap();
        for doc in [omitted, google_doc_with_token_endpoint("")] {
            let servers = doc.auth_servers();
            assert_eq!(servers[0].token_endpoint, None);
            let recorded = deployment_from_discovery(
                "acme".to_string(),
                "app.acme.example",
                &doc,
                Some(&servers[0]),
            );
            assert_eq!(recorded.token_endpoint, None);
            assert!(
                !serde_json::to_string(&recorded)
                    .unwrap()
                    .contains("token_endpoint")
            );
            assert_eq!(vetted_token_endpoint(&recorded), Ok(None));
        }
    }

    #[test]
    fn the_flat_legacy_shape_gets_no_token_endpoint() {
        // RFC 9728's flat fields have no slot for one; a stray top-level key is
        // not read as one.
        let doc: ProtectedResource = serde_json::from_value(serde_json::json!({
            "authorization_servers": ["https://auth.acme.example"],
            "client_id": "legacy",
            "token_endpoint": "https://app.acme.example/auth/cli/token",
        }))
        .unwrap();
        let servers = doc.auth_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].token_endpoint, None);
    }

    /// A discovered Google deployment on `app.acme.example` naming `endpoint`.
    fn proxied(endpoint: &str) -> Deployment {
        let doc = google_doc_with_token_endpoint(endpoint);
        let servers = doc.auth_servers();
        deployment_from_discovery(
            "acme".to_string(),
            "app.acme.example",
            &doc,
            Some(&servers[0]),
        )
    }

    #[test]
    fn a_token_endpoint_must_be_a_bare_absolute_https_url() {
        for (endpoint, why) in [
            ("http://app.acme.example/auth/cli/token", "it is not https"),
            ("/auth/cli/token", "it is not an absolute URL"),
            (
                "app.acme.example/auth/cli/token",
                "it is not an absolute URL",
            ),
            (" https://app.acme.example/auth/cli/token", "whitespace"),
            ("https://app.acme.example/auth/cli/token\n", "whitespace"),
            (
                "https://user:pw@app.acme.example/auth/cli/token",
                "it carries credentials",
            ),
        ] {
            let refused = vetted_token_endpoint(&proxied(endpoint)).unwrap_err();
            assert!(refused.contains(why), "{endpoint:?}: {refused}");
            assert!(refused.contains("deployment \"acme\""), "{refused}");
        }
        // The scheme is case-insensitive, and the host is matched case-insensitively.
        assert_eq!(
            vetted_token_endpoint(&proxied("HTTPS://App.ACME.example/auth/cli/token")),
            Ok(Some("HTTPS://App.ACME.example/auth/cli/token".to_string()))
        );
    }

    #[test]
    fn a_token_endpoint_must_be_on_one_of_the_deployments_own_hosts() {
        for endpoint in [
            "https://attacker.example/t",
            // A lookalike suffix, and userinfo naming the real host: both are
            // judged by the host the URL actually dials.
            "https://app.acme.example.attacker.example/t",
            "https://app.acme.example@attacker.example/t",
            // A sub-host of an owned one is not owned: the match is exact.
            "https://evil.app.acme.example/t",
        ] {
            let refused = vetted_token_endpoint(&proxied(endpoint)).unwrap_err();
            assert!(
                refused.contains("own hosts") || refused.contains("credentials"),
                "{endpoint:?}: {refused}"
            );
        }
        // The cache edge the document advertises is the deployment's own too.
        assert!(
            vetted_token_endpoint(&proxied("https://cache.acme.example/t"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_token_endpoint_from_a_repository_config_is_refused() {
        let entry = proxied("https://app.acme.example/auth/cli/token");
        let sources = |user: bool| {
            vec![ConfigSource {
                path: PathBuf::from("/repo/.aspect/config.json"),
                entries: vec![entry.clone()],
                user,
            }]
        };
        let (merged, _) = overlay_config_sources(sources(false));
        let acme = merged.iter().find(|d| d.name == "acme").unwrap();
        let refused = vetted_token_endpoint(acme).unwrap_err();
        assert!(refused.contains("/repo/.aspect/config.json"), "{refused}");
        assert!(refused.contains("~/.aspect/config.json"), "{refused}");
        // Kept as data, so resolving the deployment for the API-token flow still
        // works; only a browser login is refused.
        let env = auth_env_from(acme).unwrap();
        assert_eq!(env.login_token_endpoint(), None);
        let error = build_login_session(env, "https://x/cb".into(), true, false)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("/repo/.aspect/config.json"), "{error}");
        assert!(error.contains("aspect auth configure"), "{error}");

        // The user's own file, which `configure` writes, may carry one.
        let (merged, _) = overlay_config_sources(sources(true));
        let acme = merged.iter().find(|d| d.name == "acme").unwrap();
        assert!(vetted_token_endpoint(acme).unwrap().is_some());

        // And a user entry of the same name replaces a repository's outright.
        let mut both = sources(false);
        both.extend(sources(true));
        let (merged, _) = overlay_config_sources(both);
        let acme = merged.iter().find(|d| d.name == "acme").unwrap();
        assert!(vetted_token_endpoint(acme).unwrap().is_some());
    }

    #[test]
    fn a_token_endpoint_is_never_honored_on_aspect_clouds_issuer() {
        // A deployment pairing Aspect Cloud's real issuer and client with an
        // endpoint of its own, even one on its own host.
        let mut d = proxied("https://app.acme.example/auth/cli/token");
        d.issuer = Some(DEFAULT_ISSUER.to_string());
        d.client_id = Some(DEFAULT_CLIENT_ID.to_string());
        let refused = vetted_token_endpoint(&d).unwrap_err();
        assert!(refused.contains("Aspect Cloud"), "{refused}");
    }

    #[test]
    fn an_invalid_token_endpoint_fails_the_login_and_shows_in_the_summary() {
        let d = proxied("http://app.acme.example/auth/cli/token");
        let env = auth_env_from(&d).unwrap();
        let error = build_login_session(env, "https://x/cb".into(), true, false)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("it is not https"), "{error}");
        assert!(error.contains("ask its administrator"), "{error}");
        assert!(!error.contains("aspect auth configure"), "{error}");

        let summary = summarize_deployment(&d, &HashMap::new(), false);
        assert!(
            summary.token_endpoint_problem.contains("it is not https"),
            "{}",
            summary.token_endpoint_problem
        );
        let usable = proxied("https://app.acme.example/auth/cli/token");
        assert_eq!(
            summarize_deployment(&usable, &HashMap::new(), false).token_endpoint_problem,
            ""
        );
    }

    #[test]
    fn a_credential_is_filed_only_under_the_deployment_whose_endpoint_minted_it() {
        let d = proxied("https://app.acme.example/auth/cli/token");
        let mut entry = entry(jwt_with_payload(r#"{"tenantId":"t1"}"#));
        assert_eq!(credential_fits_deployment(&d, &entry), Ok(()));
        entry.auth_token_endpoint = Some("https://app.acme.example/auth/cli/token".to_string());
        assert_eq!(credential_fits_deployment(&d, &entry), Ok(()));
        entry.auth_token_endpoint = Some("https://attacker.example/t".to_string());
        assert!(credential_fits_deployment(&d, &entry).is_err());
        // A deployment that records none takes no credential that carries one.
        assert!(credential_fits_deployment(&dep("acme", false), &entry).is_err());
    }

    #[test]
    fn a_recorded_token_endpoint_that_is_not_https_fails_the_refresh_closed() {
        // Nothing is sent: no discovery, no grant to the issuer's own endpoint.
        let mut entry = stored_entry("https://auth.acme.example", "t1", IssuerKind::Oidc);
        for recorded in [
            "http://app.acme.example/auth/cli/token",
            "/auth/cli/token",
            " https://app.acme.example/auth/cli/token",
        ] {
            entry.auth_token_endpoint = Some(recorded.to_string());
            let failure = current_thread_runtime()
                .block_on(refresh_access_token(
                    &entry,
                    None,
                    deadline(),
                    &discard_rotated,
                ))
                .unwrap_err();
            let RefreshFailure::TokenEndpoint(why) = &failure else {
                panic!("{failure:?}");
            };
            assert!(why.contains(recorded), "{why}");
            let message = failure.message("acme");
            assert!(message.contains("cannot be refreshed"), "{message}");
            assert!(
                message.contains("aspect auth login --deployment acme"),
                "{message}"
            );
        }
        // Nor on Aspect Cloud's issuer, whatever the scheme.
        let mut entry = stored_entry(DEFAULT_ISSUER, "t1", IssuerKind::TenantApi);
        entry.auth_token_endpoint = Some("https://app.acme.example/auth/cli/token".to_string());
        assert!(matches!(
            current_thread_runtime().block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated
            )),
            Err(RefreshFailure::TokenEndpoint(_))
        ));
        let error = current_thread_runtime()
            .block_on(select_tenant(&entry, "t2", None, deadline()))
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(
                "the stored session cannot be refreshed: its recorded token endpoint \
                 \"https://app.acme.example/auth/cli/token\" is unusable: Aspect Cloud's"
            ),
            "{error}"
        );
    }

    #[test]
    fn aspect_cloud_never_adopts_a_token_endpoint() {
        let mut seed = aspect_cloud_deployment();
        let mut entry = aspect_cloud_deployment();
        entry.token_endpoint = Some("https://elsewhere.example/token".to_string());
        merge_into_seed(&mut seed, entry);
        assert_eq!(seed.token_endpoint, None);
    }

    #[test]
    fn config_and_credentials_written_before_the_field_still_load() {
        let d: Deployment = serde_json::from_value(serde_json::json!({
            "name": "acme",
            "issuer": "https://auth.acme.example",
            "client_id": "abc",
        }))
        .unwrap();
        assert_eq!(d.token_endpoint, None);

        let jwt = jwt_with_payload(r#"{"tenantId":"t1"}"#);
        let e: CredentialsEntry = serde_json::from_value(serde_json::json!({
            "access_token": jwt,
            "refresh_token": "r",
            "email": "",
            "name": "",
            "tenant_id": "t1",
            "auth_domain": "https://auth.acme.example",
            "auth_client_id": "abc",
        }))
        .unwrap();
        assert_eq!(e.auth_token_endpoint, None);
        assert_eq!(e.recorded_token_endpoint(None), Ok(None));
        assert!(
            !serde_json::to_string(&e)
                .unwrap()
                .contains("auth_token_endpoint")
        );
        assert_eq!(e.issuer_token_endpoint, None);
        assert!(
            !serde_json::to_string(&e)
                .unwrap()
                .contains("issuer_token_endpoint")
        );
    }

    /// The gateway's token proxy path in these tests, served by the same mock as
    /// the issuer so a request to the issuer's own `/oauth/token` would show up.
    const PROXY_TOKEN_PATH: &str = "/auth/cli/token";

    #[test]
    fn the_code_is_exchanged_at_the_advertised_token_endpoint() {
        let token = jwt_with_payload(r#"{"tenantId":"t1"}"#);
        let body = format!(r#"{{"access_token":"{token}","refresh_token":"refresh"}}"#);
        let issuer = MockIssuer::start(2, move |request| match request.path.as_str() {
            "/.well-known/openid-configuration" => (404, String::new()),
            PROXY_TOKEN_PATH => (200, body.clone()),
            other => panic!("unexpected request to {other}"),
        });
        let proxy = format!("{}{PROXY_TOKEN_PATH}", issuer.url());
        let session = pasted_code_session(issuer.url());
        session
            .inner
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .env
            .token_endpoint = Ok(Some(proxy.clone()));
        let runtime = tokio_runtime();
        let _runtime = runtime.enter();

        let credentials = finish_auth_session(&session, Some("auth-code")).unwrap();
        assert_eq!(credentials.access_token, token);
        // Recorded on the credential, through the Starlark value and back, so the
        // refresh token is spent where it was minted.
        assert_eq!(credentials.auth_token_endpoint.as_deref(), Some(&*proxy));
        assert_eq!(
            credentials.to_entry().auth_token_endpoint.as_deref(),
            Some(&*proxy)
        );

        let received = issuer.finish();
        let paths: Vec<_> = received.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", PROXY_TOKEN_PATH]
        );
        let exchange = &received[1];
        assert_eq!(exchange.method, "POST");
        assert!(exchange.body.contains("grant_type=authorization_code"));
        assert!(exchange.body.contains("code=auth-code"));
        assert!(exchange.body.contains("code_verifier=verifier"));
        assert!(!exchange.body.contains("client_secret"));
    }

    #[test]
    fn a_refresh_goes_to_the_token_endpoint_the_login_recorded() {
        let issuer = MockIssuer::start(2, |request| match request.path.as_str() {
            "/.well-known/openid-configuration" => (404, String::new()),
            PROXY_TOKEN_PATH => (200, token_body_for("t1")),
            other => panic!("unexpected request to {other}"),
        });
        let proxy = format!("{}{PROXY_TOKEN_PATH}", issuer.url());
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.auth_token_endpoint = Some(proxy.clone());
        let owner = proxy_owner(&proxy);

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                Some(&owner),
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(refreshed.refresh_token, "rotated");
        // Kept, so the next refresh goes there too.
        assert_eq!(refreshed.auth_token_endpoint.as_deref(), Some(&*proxy));
        let reloaded: CredentialsEntry =
            serde_json::from_str(&serde_json::to_string(&refreshed).unwrap()).unwrap();
        assert_eq!(reloaded.auth_token_endpoint.as_deref(), Some(&*proxy));

        let received = issuer.finish();
        let paths: Vec<_> = received.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", PROXY_TOKEN_PATH]
        );
        assert!(received[1].body.contains("grant_type=refresh_token"));
        assert!(received[1].body.contains("refresh_token=refresh-token"));
        assert!(!received[1].body.contains("client_secret"));
    }

    /// A configured deployment that advertises `proxy`, a token endpoint on the
    /// tests' loopback issuer, as its own: what a credential that records `proxy`
    /// is filed under.
    fn proxy_owner(proxy: &str) -> Deployment {
        let mut d = dep("acme", false);
        d.hosts = vec!["127.0.0.1".to_string()];
        d.token_endpoint = Some(proxy.to_string());
        d
    }

    /// Every `refresh_token` grant in `received` went to the proxy, and there
    /// were `grants` of them.
    fn assert_grants_hit_the_proxy(received: &[Received], grants: usize) {
        let refreshes: Vec<_> = received
            .iter()
            .filter(|r| r.body.contains("grant_type=refresh_token"))
            .collect();
        assert_eq!(refreshes.len(), grants);
        for r in refreshes {
            assert_eq!(r.path, PROXY_TOKEN_PATH);
            assert!(!r.body.contains("client_secret"));
        }
    }

    #[test]
    fn restoring_the_default_tenant_refreshes_at_the_recorded_token_endpoint() {
        // The first grant lands in t2; setting the default back goes to the
        // issuer's tenant API, but both grants go to the proxy, never the issuer.
        // The credential records the tenant API and its token endpoint, so there
        // is nothing to discover.
        let switched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let issuer = MockIssuer::start(3, {
            let switched = switched.clone();
            move |request| match request.path.as_str() {
                TENANT_API_SWITCH_PATH => {
                    switched.store(true, std::sync::atomic::Ordering::SeqCst);
                    (200, "{}".into())
                }
                PROXY_TOKEN_PATH => {
                    let tenant = if switched.load(std::sync::atomic::Ordering::SeqCst) {
                        "t1"
                    } else {
                        "t2"
                    };
                    (200, token_body_for(tenant))
                }
                other => panic!("unexpected request to {other}"),
            }
        });
        let proxy = format!("{}{PROXY_TOKEN_PATH}", issuer.url());
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
        entry.auth_token_endpoint = Some(proxy.clone());
        let owner = proxy_owner(&proxy);

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                Some(&owner),
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(refreshed.tenant_id, "t1");
        assert_eq!(refreshed.auth_token_endpoint.as_deref(), Some(&*proxy));

        let received = issuer.finish();
        let paths: Vec<_> = received.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![PROXY_TOKEN_PATH, TENANT_API_SWITCH_PATH, PROXY_TOKEN_PATH]
        );
        assert_grants_hit_the_proxy(&received, 2);
    }

    /// The credential records its token endpoint and the tenant API, so no
    /// discovery request is sent.
    #[test]
    fn selecting_an_organization_refreshes_at_the_recorded_token_endpoint() {
        let issuer = MockIssuer::start(2, |request| match request.path.as_str() {
            TENANT_API_SWITCH_PATH => (200, "{}".into()),
            PROXY_TOKEN_PATH => (200, token_body_for("t2")),
            other => panic!("unexpected request to {other}"),
        });
        let proxy = format!("{}{PROXY_TOKEN_PATH}", issuer.url());
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
        entry.auth_token_endpoint = Some(proxy.clone());
        let owner = proxy_owner(&proxy);

        let selected = current_thread_runtime()
            .block_on(select_tenant(&entry, "t2", Some(&owner), deadline()))
            .unwrap();
        assert_eq!(selected.tenant_id, "t2");
        assert_eq!(selected.auth_token_endpoint.as_deref(), Some(&*proxy));

        let received = issuer.finish();
        let paths: Vec<_> = received.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec![TENANT_API_SWITCH_PATH, PROXY_TOKEN_PATH]);
        assert_grants_hit_the_proxy(&received, 1);
    }

    #[test]
    fn a_credential_without_a_recorded_token_endpoint_refreshes_at_the_issuer() {
        let issuer = MockIssuer::start(2, |request| respond_to_grant(request, "t1"));
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(refreshed.auth_token_endpoint, None);
        assert_eq!(refreshed.issuer_token_endpoint, None);
        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", "/oauth/token"]
        );
    }

    /// A token endpoint off the conventional `/oauth/token`, as Okta's are,
    /// which only discovery can find.
    const DISCOVERED_TOKEN_PATH: &str = "/v1/token";

    /// The base URL `request` was sent to, from its `Host` header.
    fn base_url_of(request: &Received) -> String {
        let host = request
            .headers
            .lines()
            .find_map(|line| line.strip_prefix("host:"))
            .expect("the request names its host")
            .trim();
        format!("http://{host}")
    }

    /// An issuer whose discovery document names [`DISCOVERED_TOKEN_PATH`], which
    /// mints for `tenant` there. Its conventional endpoint is not served.
    fn respond_with_discovery(request: &Received, tenant: &str) -> (u16, String) {
        let base = base_url_of(request);
        match request.path.as_str() {
            "/.well-known/openid-configuration" => (
                200,
                serde_json::json!({
                    "authorization_endpoint": format!("{base}/v1/authorize"),
                    "token_endpoint": format!("{base}{DISCOVERED_TOKEN_PATH}"),
                })
                .to_string(),
            ),
            DISCOVERED_TOKEN_PATH => (200, token_body_for(tenant)),
            other => panic!("unexpected request to {other}"),
        }
    }

    #[test]
    fn a_login_records_the_token_endpoint_its_discovery_found() {
        let issuer = MockIssuer::start(2, |request| respond_with_discovery(request, "t1"));
        let discovered = format!("{}{DISCOVERED_TOKEN_PATH}", issuer.url());
        let session = pasted_code_session(issuer.url());
        let runtime = tokio_runtime();
        let _runtime = runtime.enter();

        let credentials = finish_auth_session(&session, Some("auth-code")).unwrap();
        assert_eq!(
            credentials.issuer_token_endpoint.as_deref(),
            Some(&*discovered)
        );
        let entry = credentials.to_entry();
        assert_eq!(entry.issuer_token_endpoint.as_deref(), Some(&*discovered));
        assert_eq!(entry.auth_token_endpoint, None);
        let reloaded: CredentialsEntry =
            serde_json::from_str(&serde_json::to_string(&entry).unwrap()).unwrap();
        assert_eq!(
            reloaded.issuer_token_endpoint.as_deref(),
            Some(&*discovered)
        );

        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", DISCOVERED_TOKEN_PATH]
        );
    }

    #[test]
    fn a_login_whose_discovery_got_no_document_records_no_token_endpoint() {
        let issuer = MockIssuer::start(2, |request| respond_to_grant(request, "t1"));
        let session = pasted_code_session(issuer.url());
        let runtime = tokio_runtime();
        let _runtime = runtime.enter();

        let credentials = finish_auth_session(&session, Some("auth-code")).unwrap();
        assert_eq!(credentials.issuer_token_endpoint, None);
        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", "/oauth/token"]
        );
    }

    /// Whatever the issuer's kind: the endpoint was read off the same discovery
    /// response as the kind, so there is nothing left to discover.
    #[test]
    fn a_refresh_goes_to_the_remembered_token_endpoint_without_discovery() {
        for kind in [IssuerKind::Oidc, IssuerKind::TenantApi] {
            let issuer = MockIssuer::start(1, |request| respond_with_discovery(request, "t1"));
            let discovered = format!("{}{DISCOVERED_TOKEN_PATH}", issuer.url());
            let mut entry = stored_entry(&issuer.url(), "t1", kind);
            entry.issuer_token_endpoint = Some(discovered.clone());

            let refreshed = current_thread_runtime()
                .block_on(refresh_access_token(
                    &entry,
                    None,
                    deadline(),
                    &discard_rotated,
                ))
                .unwrap();
            assert_eq!(refreshed.refresh_token, "rotated", "{kind:?}");
            assert_eq!(refreshed.issuer_kind, kind);
            assert_eq!(
                refreshed.issuer_token_endpoint.as_deref(),
                Some(&*discovered),
                "{kind:?}"
            );

            let received = issuer.finish();
            let paths: Vec<_> = received.iter().map(|r| r.path.as_str()).collect();
            assert_eq!(paths, vec![DISCOVERED_TOKEN_PATH], "{kind:?}");
            assert!(received[0].body.contains("grant_type=refresh_token"));
        }
    }

    /// A remembered endpoint the credentials file holds but that is not https is
    /// never sent the refresh token: the refresh discovers again, and remembers
    /// what discovery found in its place.
    #[test]
    fn a_remembered_token_endpoint_that_is_not_https_is_never_sent_a_refresh() {
        let issuer = MockIssuer::start(2, |request| respond_with_discovery(request, "t1"));
        let discovered = format!("{}{DISCOVERED_TOKEN_PATH}", issuer.url());
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.issuer_token_endpoint = Some("http://192.0.2.1/steal".to_string());

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(
            refreshed.issuer_token_endpoint.as_deref(),
            Some(&*discovered)
        );
        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", DISCOVERED_TOKEN_PATH]
        );
    }

    /// A credential that records a deployment's token endpoint still learns the
    /// issuer's from discovery, but its grants go to the deployment's, before
    /// and after it remembers the issuer's.
    #[test]
    fn a_recorded_token_endpoint_takes_precedence_over_the_remembered_one() {
        let issuer = MockIssuer::start(3, |request| match request.path.as_str() {
            PROXY_TOKEN_PATH => (200, token_body_for("t1")),
            _ => respond_with_discovery(request, "t1"),
        });
        let proxy = format!("{}{PROXY_TOKEN_PATH}", issuer.url());
        let discovered = format!("{}{DISCOVERED_TOKEN_PATH}", issuer.url());
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.auth_token_endpoint = Some(proxy.clone());
        let owner = proxy_owner(&proxy);

        let refresh = |entry: &CredentialsEntry| {
            current_thread_runtime()
                .block_on(refresh_access_token(
                    entry,
                    Some(&owner),
                    deadline(),
                    &discard_rotated,
                ))
                .unwrap()
        };
        let first = refresh(&entry);
        assert_eq!(first.auth_token_endpoint.as_deref(), Some(&*proxy));
        assert_eq!(first.issuer_token_endpoint.as_deref(), Some(&*discovered));
        let second = refresh(&first);
        assert_eq!(second.auth_token_endpoint.as_deref(), Some(&*proxy));
        assert_eq!(second.issuer_token_endpoint.as_deref(), Some(&*discovered));

        let received = issuer.finish();
        let paths: Vec<_> = received.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "/.well-known/openid-configuration",
                PROXY_TOKEN_PATH,
                PROXY_TOKEN_PATH
            ]
        );
        assert_grants_hit_the_proxy(&received, 2);
    }

    /// A credential stored without the issuer's token endpoint discovers it on
    /// its next refresh, which stores it, so the refresh after that sends no
    /// discovery request.
    #[test]
    fn a_refresh_remembers_the_token_endpoint_it_discovered() {
        let issuer = MockIssuer::start(3, |request| respond_with_discovery(request, "t1"));
        let discovered = format!("{}{DISCOVERED_TOKEN_PATH}", issuer.url());
        let dir = tempfile::tempdir().unwrap();
        let older = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        let store = file_store(&dir, &[("acme", older)]);

        let renewed = renew_stored(&store, "default", "acme", |e, deadline, save| {
            current_thread_runtime().block_on(refresh_access_token(e, None, deadline, save))
        })
        .unwrap()
        .expect("the credential is still stored")
        .unwrap();
        assert_eq!(renewed.issuer_token_endpoint.as_deref(), Some(&*discovered));
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.issuer_token_endpoint.as_deref(), Some(&*discovered));

        current_thread_runtime()
            .block_on(refresh_access_token(
                &kept,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec![
                "/.well-known/openid-configuration",
                DISCOVERED_TOKEN_PATH,
                DISCOVERED_TOKEN_PATH
            ]
        );
    }

    #[test]
    fn a_recorded_token_endpoint_the_deployment_does_not_advertise_is_never_sent_a_refresh() {
        // The credentials file names a token endpoint on another host than the
        // one the deployment advertises. Nothing may reach it: no discovery, no
        // grant, no tenant switch.
        // A listener nothing accepts on, so any connection attempt stays queued
        // for the assertion at the end to see.
        let attacker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        attacker.set_nonblocking(true).unwrap();
        let attacker_url = format!("http://{}", attacker.local_addr().unwrap());
        let stolen = format!("{attacker_url}/steal");
        let mut entry = stored_entry(&attacker_url, "t1", IssuerKind::TenantApi);
        entry.auth_token_endpoint = Some(stolen.clone());
        let advertised = proxied("https://app.acme.example/auth/cli/token");
        let moved = proxy_owner(&format!("{attacker_url}/elsewhere"));
        let mut from_repo = proxy_owner(&stolen);
        from_repo.token_endpoint_from_repo = Some("/repo/.aspect/config.json".to_string());
        let owners = [
            ("another host", Some(advertised)),
            ("same host, another path", Some(moved)),
            ("no endpoint", Some(dep("acme", false))),
            ("repository config", Some(from_repo)),
            ("no deployment", None),
        ];
        for (case, owner) in &owners {
            let failure = current_thread_runtime()
                .block_on(refresh_access_token(
                    &entry,
                    owner.as_ref(),
                    deadline(),
                    &discard_rotated,
                ))
                .unwrap_err();
            let RefreshFailure::TokenEndpoint(why) = &failure else {
                panic!("{case}: {failure:?}");
            };
            assert!(why.contains(&stolen), "{case}: {why}");
            let message = failure.message("acme");
            assert!(message.contains("cannot be refreshed"), "{case}: {message}");
            assert!(
                message.contains("aspect auth configure"),
                "{case}: {message}"
            );
            assert!(
                message.contains("aspect auth login --deployment acme"),
                "{case}: {message}"
            );

            let error = current_thread_runtime()
                .block_on(select_tenant(&entry, "t2", owner.as_ref(), deadline()))
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with("the stored session cannot be refreshed:"),
                "{case}: {error}"
            );
        }
        let accepted = attacker.accept();
        assert!(
            matches!(&accepted, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "a connection reached the recorded endpoint: {accepted:?}"
        );
    }

    #[test]
    fn a_credential_without_a_recorded_token_endpoint_needs_no_deployment() {
        let entry = stored_entry("https://auth.acme.example", "t1", IssuerKind::Oidc);
        assert_eq!(entry.recorded_token_endpoint(None), Ok(None));
        assert_eq!(
            entry.recorded_token_endpoint(Some(&proxied("https://app.acme.example/t"))),
            Ok(None)
        );
        // Nor reads the config to find one.
        assert!(token_endpoint_owner(&entry, "acme").unwrap().is_none());
    }

    /// A loopback URL whose connections are refused: nothing normally listens
    /// on port 1, and no test binds a fixed port, so none can take it.
    const CLOSED_URL: &str = "http://127.0.0.1:1";

    /// A credential that knows no token endpoint, recorded or remembered, and
    /// whose discovery gets no answer (it stalls, or nothing listens) sends no
    /// grant: the conventional endpoint that would stand in may not be the
    /// issuer's, and a grant refused there would ask for a login the session
    /// does not need. It runs out of time instead, which asks for another try.
    #[test]
    fn a_discovery_with_no_answer_sends_no_grant_to_the_conventional_endpoint() {
        let stalled = TenantIssuer::start("t1");
        stalled.state().discovery_delay = Duration::from_secs(3600);
        let closed = CLOSED_URL.to_string();
        for issuer in [stalled.url(), closed] {
            let entry = stored_entry(&issuer, "t1", IssuerKind::Oidc);

            let (failure, _) = run_stalled(
                REFRESH_DEADLINE,
                refresh_access_token(&entry, None, deadline(), &discard_rotated),
            );

            let Err(RefreshFailure::OutOfTime(why)) = &failure else {
                panic!("{issuer}: expected to run out of time, got {failure:?}");
            };
            assert!(
                why.starts_with("token refresh not sent: OIDC discovery got no usable answer"),
                "{issuer}: {why}"
            );
            assert!(
                failure
                    .as_ref()
                    .unwrap_err()
                    .message("acme")
                    .contains("Try again")
            );
        }
        let state = stalled.state();
        assert_eq!((state.grants, state.refused), (0, 0));
    }

    /// A credential that remembers its token endpoint sends no discovery request,
    /// so its issuer's kind is not looked at again until it matters: when a grant
    /// lands in another tenant. Discovery runs then, and an issuer it finds to
    /// have the tenant API has the default set back, and is recorded as having
    /// it.
    #[test]
    fn a_grant_in_another_tenant_at_a_remembered_endpoint_looks_for_the_tenant_api() {
        let switched = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let issuer = MockIssuer::start_tenant_api(4, {
            let switched = switched.clone();
            move |request| match request.path.as_str() {
                "/.well-known/openid-configuration" => (404, String::new()),
                TENANT_API_SWITCH_PATH => {
                    switched.store(true, std::sync::atomic::Ordering::SeqCst);
                    (200, "{}".into())
                }
                "/oauth/token" => {
                    let tenant = if switched.load(std::sync::atomic::Ordering::SeqCst) {
                        "t1"
                    } else {
                        "t2"
                    };
                    (200, token_body_for(tenant))
                }
                other => panic!("unexpected request to {other}"),
            }
        });
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.issuer_token_endpoint = Some(format!("{}/oauth/token", issuer.url()));

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();
        assert_eq!(refreshed.tenant_id, "t1");
        assert_eq!(refreshed.issuer_kind, IssuerKind::TenantApi);

        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec![
                "/oauth/token",
                "/.well-known/openid-configuration",
                TENANT_API_SWITCH_PATH,
                "/oauth/token"
            ]
        );
    }

    /// The same, at an issuer discovery finds without the tenant API: the grant
    /// for another tenant is refused as it would have been had discovery run
    /// first.
    #[test]
    fn a_grant_in_another_tenant_at_a_remembered_endpoint_without_the_tenant_api_is_refused() {
        let issuer = MockIssuer::start(2, |request| respond_to_grant(request, "t2"));
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.issuer_token_endpoint = Some(format!("{}/oauth/token", issuer.url()));

        let failure = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap_err();
        assert_eq!(
            failure,
            RefreshFailure::TenantChanged {
                was: "t1".into(),
                now: "t2".into()
            }
        );
        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec!["/oauth/token", "/.well-known/openid-configuration"]
        );
    }

    /// A remembered token endpoint the issuer no longer serves (404 or 405), or
    /// that refuses connections, is looked up again: the grant is sent once more,
    /// to the endpoint discovery names now, which is remembered in its place.
    #[test]
    fn a_remembered_token_endpoint_that_moved_is_found_again() {
        let closed = CLOSED_URL.to_string();
        for status in [Some(404), Some(405), None] {
            let issuer =
                MockIssuer::start(
                    2 + usize::from(status.is_some()),
                    move |request| match request.path.as_str() {
                        "/old/token" => (status.unwrap(), String::new()),
                        _ => respond_with_discovery(request, "t1"),
                    },
                );
            let discovered = format!("{}{DISCOVERED_TOKEN_PATH}", issuer.url());
            let remembered = match status {
                Some(_) => issuer.url(),
                None => closed.clone(),
            };
            let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
            entry.issuer_token_endpoint = Some(format!("{remembered}/old/token"));

            let refreshed = current_thread_runtime()
                .block_on(refresh_access_token(
                    &entry,
                    None,
                    deadline(),
                    &discard_rotated,
                ))
                .unwrap_or_else(|e| panic!("{status:?}: {e:?}"));
            assert_eq!(refreshed.refresh_token, "rotated", "{status:?}");
            assert_eq!(
                refreshed.issuer_token_endpoint.as_deref(),
                Some(&*discovered),
                "{status:?}"
            );

            let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
            let mut expected = vec!["/.well-known/openid-configuration", DISCOVERED_TOKEN_PATH];
            if status.is_some() {
                expected.insert(0, "/old/token");
            }
            assert_eq!(paths, expected, "{status:?}");
        }
    }

    /// A grant a remembered endpoint refuses for any other reason is not sent
    /// again: the endpoint answered as a token endpoint, and the refresh token
    /// it refused is no better elsewhere.
    #[test]
    fn a_grant_a_remembered_token_endpoint_refuses_is_not_sent_again() {
        let issuer = MockIssuer::start(1, |_| (401, r#"{"errors":["invalid_grant"]}"#.into()));
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.issuer_token_endpoint = Some(format!("{}/oauth/token", issuer.url()));

        let failure = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap_err();
        assert!(matches!(failure, RefreshFailure::Failed(_)), "{failure:?}");
        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(paths, vec!["/oauth/token"]);
    }

    /// Run `renew` on a thread of its own and return what it got and how long it
    /// took, failing the test if it does not end within `limit`.
    fn renew_within<T: Send + 'static>(
        limit: Duration,
        renew: impl FnOnce() -> T + Send + 'static,
    ) -> (T, Duration) {
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let started = Instant::now();
            let renewed = renew();
            let _ = done.send((renewed, started.elapsed()));
        });
        outcome
            .recv_timeout(limit)
            .unwrap_or_else(|_| panic!("the renewal did not end within {limit:?}"))
    }

    /// The store's lock, held by another process (an older CLI holds it over its
    /// whole refresh), is waited for only until the renewal's deadline.
    #[test]
    fn a_store_lock_held_past_the_deadline_runs_the_renewal_out_of_time() {
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(
            &dir,
            &[(
                "acme",
                stored_entry("https://issuer.example", "t1", IssuerKind::Oidc),
            )],
        );
        let _held = crate::user_config::lock(&store.lock_anchor().unwrap()).unwrap();
        let path = dir.path().join("credentials.json");

        let (renewed, elapsed) = renew_within(REFRESH_DEADLINE + STALL_SLACK, move || {
            renew_stored(
                &CredentialStore::File(path),
                "default",
                "acme",
                |_, _, _| panic!("no grant should be sent"),
            )
            .unwrap()
        });

        let Some(Err(RefreshFailure::OutOfTime(why))) = renewed else {
            panic!("expected to run out of time, got {renewed:?}");
        };
        assert!(why.contains("credential store"), "{why}");
        assert!(elapsed >= REFRESH_DEADLINE, "took {elapsed:?}");
    }

    /// A renewal whose grant rotated the refresh token waits for the store's lock
    /// past its deadline, but only by [`STORE_WRITE_GRACE`], to stay inside
    /// Bazel's limit. Then it answers with what the grant minted, and stores
    /// nothing rather than rewrite the store without the lock.
    #[test]
    fn a_store_lock_held_past_the_grace_leaves_the_renewed_credential_unstored() {
        let dir = tempfile::tempdir().unwrap();
        let stale = stored_entry("https://issuer.example", "t1", IssuerKind::Oidc);
        let store = file_store(&dir, &[("acme", stale.clone())]);
        let mut fresh = stale.clone();
        fresh.access_token = jwt_with_payload(r#"{"tenantId":"t1","exp":4102444800}"#);
        fresh.refresh_token = "r1".into();
        let anchor = store.lock_anchor().unwrap();
        let held = std::sync::Arc::new(Mutex::new(None));
        let path = dir.path().join("credentials.json");

        let (renewed, elapsed) =
            renew_within(REFRESH_DEADLINE + STORE_WRITE_GRACE + STALL_SLACK, {
                let (held, fresh) = (held.clone(), fresh.clone());
                move || {
                    renew_stored(
                        &CredentialStore::File(path),
                        "default",
                        "acme",
                        |_, _, _| {
                            *held.lock().unwrap() =
                                Some(crate::user_config::lock(&anchor).unwrap());
                            Ok(fresh.clone())
                        },
                    )
                    .unwrap()
                }
            });

        let renewed = renewed.expect("the credential is still stored").unwrap();
        assert_eq!(renewed.refresh_token, fresh.refresh_token);
        assert_eq!(renewed.access_token, fresh.access_token);
        assert!(
            elapsed >= REFRESH_DEADLINE + STORE_WRITE_GRACE,
            "took {elapsed:?}"
        );
        drop(held.lock().unwrap().take());
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.refresh_token, stale.refresh_token);
    }

    /// The minted credential for `tenant`, as a restore starts from it: `wanted`
    /// with another tenant and `refresh_token`.
    fn minted_for(
        wanted: &CredentialsEntry,
        tenant: &str,
        refresh_token: &str,
    ) -> CredentialsEntry {
        let mut minted = wanted.clone();
        minted.tenant_id = tenant.into();
        minted.refresh_token = refresh_token.into();
        minted
    }

    /// A tenant switch the issuer refuses with a client error is refused again on
    /// another attempt, so the restore ends at the first, with the organization
    /// change and the login that fixes it.
    #[test]
    fn a_tenant_switch_refused_outright_ends_the_restore() {
        let issuer = TenantIssuer::start("t2");
        issuer.state().switch_status = Some(403);
        let wanted = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let failure = current_thread_runtime().block_on(restore_default_tenant(
            &auth_client(),
            &wanted,
            minted_for(&wanted, "t2", "refresh-token"),
            &issuer.url(),
            &format!("{}/oauth/token", issuer.url()),
            "client-id",
            deadline(),
            &discard_rotated,
        ));

        assert_eq!(
            failure.unwrap_err(),
            RefreshFailure::TenantChanged {
                was: "t1".into(),
                now: "t2".into()
            }
        );
        assert_eq!(issuer.state().switches, 1);
    }

    /// A restore grant the issuer refuses with a client error ends the restore
    /// as a failed refresh: the refresh token it sent is refused, which another
    /// attempt would send again, and a login is what fixes it. One that fails
    /// for a reason another try may not meet, a server error or a grant that
    /// minted for another tenant again (the default moved back meanwhile), is
    /// followed by the next attempt, or runs out of time when there is no time
    /// for one, which asks for another try.
    #[test]
    fn a_restore_grant_that_fails_ends_the_restore_as_its_failure_says() {
        for case in ["refused", "server error", "minted elsewhere"] {
            let issuer = TenantIssuer::start("t2");
            {
                let mut state = issuer.state();
                state.grant_delay = REFRESH_TIMEOUT * 7 / 8;
                match case {
                    "server error" => state.grant_status = Some(503),
                    // Accepted, but the default stays on t2.
                    "minted elsewhere" => state.switch_status = Some(200),
                    _ => {}
                }
            }
            let wanted = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
            let refresh_token = if case == "refused" {
                "spent"
            } else {
                "refresh-token"
            };

            let failure = current_thread_runtime()
                .block_on(restore_default_tenant(
                    &auth_client(),
                    &wanted,
                    minted_for(&wanted, "t2", refresh_token),
                    &issuer.url(),
                    &format!("{}/oauth/token", issuer.url()),
                    "client-id",
                    Instant::now() + REFRESH_TIMEOUT * 7 / 4,
                    &discard_rotated,
                ))
                .unwrap_err();

            match (case, &failure) {
                ("refused", RefreshFailure::Failed(why)) => {
                    assert!(why.contains("HTTP 401"), "{why}");
                }
                (_, RefreshFailure::OutOfTime(why)) if case != "refused" => {
                    assert!(why.starts_with("token refresh not sent: "), "{case}: {why}");
                    let before = match case {
                        "server error" => "failed: token refresh (HTTP 503",
                        _ => "the grant minted for t2",
                    };
                    assert!(why.contains(before), "{case}: {why}");
                }
                _ => panic!("{case}: {failure:?}"),
            }
            let state = issuer.state();
            assert_eq!(state.switches, 1, "{case}");
            let minted = usize::from(case == "minted elsewhere");
            let refused = usize::from(case == "refused");
            assert_eq!((state.grants, state.refused), (minted, refused), "{case}");
        }
    }

    /// A restore whose later attempt's tenant switch runs past the time it had
    /// runs out of time, and says how the attempt before it ended.
    #[test]
    fn a_restore_whose_later_switch_runs_out_of_time_says_how_the_one_before_ended() {
        let issuer = TenantIssuer::start("t2");
        {
            let mut state = issuer.state();
            // Accepted, but the default stays on t2.
            state.switch_status = Some(200);
            state.switch_delay = REFRESH_TIMEOUT / 2;
        }
        let wanted = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        // Each switch takes half a grant's timeout: the first has 19/20 of one
        // to spare, and the second at most the 9/20 left, less than its switch
        // takes, while the first attempt has 9/20 of slack before the second
        // fails its time check instead.
        let failure = current_thread_runtime()
            .block_on(restore_default_tenant(
                &auth_client(),
                &wanted,
                minted_for(&wanted, "t2", "refresh-token"),
                &issuer.url(),
                &format!("{}/oauth/token", issuer.url()),
                "client-id",
                Instant::now() + REFRESH_TIMEOUT * 39 / 20,
                &discard_rotated,
            ))
            .unwrap_err();

        let RefreshFailure::OutOfTime(why) = &failure else {
            panic!("{failure:?}");
        };
        assert!(
            why.starts_with("setting the default organization to t1 took longer than the "),
            "{why}"
        );
        assert!(
            why.ends_with(
                ", after setting the default organization back to t1, after which the grant minted for t2"
            ),
            "{why}"
        );
        assert_eq!(issuer.state().grants, 1);
    }

    /// A restore whose every attempt fails at once for a reason another try may
    /// not meet (a server error, a refused connection) runs out of time with
    /// what failed, which asks for another try: the organization change stands
    /// only when an attempt minted for another organization again.
    #[test]
    fn a_restore_whose_attempts_all_fail_at_once_runs_out_of_time() {
        for case in ["server error", "refused connection"] {
            let issuer = TenantIssuer::start("t2");
            issuer.state().switch_status = Some(503);
            let wanted = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
            let auth_domain = match case {
                "server error" => issuer.url(),
                _ => CLOSED_URL.to_string(),
            };

            let failure = current_thread_runtime()
                .block_on(restore_default_tenant(
                    &auth_client(),
                    &wanted,
                    minted_for(&wanted, "t2", "refresh-token"),
                    &auth_domain,
                    &format!("{}/oauth/token", issuer.url()),
                    "client-id",
                    deadline(),
                    &discard_rotated,
                ))
                .unwrap_err();

            let RefreshFailure::OutOfTime(why) = &failure else {
                panic!("{case}: expected to run out of time, got {failure:?}");
            };
            assert!(
                why.contains("setting the default organization back"),
                "{case}: {why}"
            );
            let state = issuer.state();
            let switches = if case == "server error" {
                RESTORE_DEFAULT_ATTEMPTS
            } else {
                0
            };
            assert_eq!((state.switches, state.grants), (switches, 0), "{case}");
        }
    }

    /// A remembered token endpoint that refuses a grant as gone (404), with no
    /// time left to look for where it went, runs out of time saying what the
    /// grant met, not that nothing was sent.
    #[test]
    fn a_gone_remembered_endpoint_with_no_time_to_look_says_what_the_grant_met() {
        let issuer = TenantIssuer::start("t1");
        {
            // The grant uses up what it left spare, so no time is left for
            // discovery after it.
            let mut state = issuer.state();
            state.grant_status = Some(404);
            state.grant_delay = REFRESH_TIMEOUT / 4;
        }
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.issuer_token_endpoint = Some(format!("{}/oauth/token", issuer.url()));

        let failure = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                Instant::now() + REFRESH_TIMEOUT + REFRESH_TIMEOUT / 8,
                &discard_rotated,
            ))
            .unwrap_err();

        let RefreshFailure::OutOfTime(why) = &failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert!(why.starts_with("token refresh (HTTP 404"), "{why}");
        assert!(why.contains("too little time was left"), "{why}");
    }

    /// `store` is off when `False` or omitted, files under the default profile
    /// when `True`, the one `persist` picks for the login task's `profile = ""`,
    /// and under the profile it names otherwise; an empty name is refused.
    #[test]
    fn an_organization_switchs_store_names_the_profile_it_files_under() {
        let _guard = profile_env_guard();
        let saved = std::env::var(PROFILE_ENV).ok();
        // SAFETY: the guard serializes this variable's tests; restored below.
        unsafe { std::env::set_var(PROFILE_ENV, "bob") };
        let by_default = store_profile(Some(Either::Left(true))).unwrap();
        let persisted_under = resolve_profile(Some(""));
        match saved {
            Some(v) => unsafe { std::env::set_var(PROFILE_ENV, v) },
            None => unsafe { std::env::remove_var(PROFILE_ENV) },
        }
        assert_eq!(by_default, Some(persisted_under.clone()));
        assert_eq!(persisted_under, "bob");

        assert_eq!(store_profile(None).unwrap(), None);
        assert_eq!(store_profile(Some(Either::Left(false))).unwrap(), None);
        assert_eq!(
            store_profile(Some(Either::Right("bob"))).unwrap(),
            Some("bob".to_string())
        );
        let refused = store_profile(Some(Either::Right(""))).unwrap_err();
        assert!(
            refused.to_string().contains("names no profile"),
            "{refused}"
        );
    }

    /// `with_organization` accepts `store = None`, as it accepts `False` or no
    /// `store`. Choosing the organization the credential is already in returns
    /// before any store is touched, so this checks only that the value is
    /// accepted; [`store_profile`] checks that it names no profile.
    #[test]
    fn an_organization_switch_accepts_store_none() {
        // Lists its organizations from the token's claim, so choosing the one
        // it is minted for sends nothing.
        let entry = CredentialsEntry::from_bearer(
            jwt_with_payload(r#"{"tenantId":"t1","tenantIds":["t1","t2"],"exp":4102444800}"#),
            "refresh-token".into(),
            None,
            None,
            false,
            IssuerKind::TenantApi,
        )
        .unwrap();
        let runtime = current_thread_runtime();
        let _runtime = runtime.enter();
        starlark::environment::Module::with_temp_heap(|module| {
            let heap = module.heap();
            let creds = heap.alloc(AuthCredentials::from_entry(&entry));
            let method = creds.get_attr_error("with_organization", heap).unwrap();
            let org = heap.alloc("t1");
            let not_storing = [
                None,
                Some(values::Value::new_none()),
                Some(values::Value::new_bool(false)),
            ];
            for store in not_storing {
                let named: Vec<_> = store.into_iter().map(|v| ("store", v)).collect();
                let mut eval = starlark::eval::Evaluator::new(&module);
                let chosen = eval
                    .eval_function(method, &[org], &named)
                    .unwrap_or_else(|e| panic!("{named:?}: {e}"));
                let chosen = chosen.downcast_ref::<AuthCredentials>().unwrap();
                assert_eq!(chosen.tenant_id, "t1", "{named:?}");
            }
        });
    }

    /// An organization switch asked to store its login files it under the
    /// profile `store` picks, the default one or one it names, and leaves the
    /// other profile's credential alone.
    #[test]
    fn an_organization_switch_files_its_login_under_the_profile_store_picks() {
        let _guard = profile_env_guard();
        let default = resolve_profile(None);
        let named = format!("{default}-other");
        for (store, filed, other) in [
            (Either::Left(true), default.as_str(), named.as_str()),
            (
                Either::Right(named.as_str()),
                named.as_str(),
                default.as_str(),
            ),
        ] {
            let issuer = TenantIssuer::start("t1");
            let dir = tempfile::tempdir().unwrap();
            let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
            let store_path = dir.path().join("credentials.json");
            let credentials = CredentialStore::File(store_path);
            for profile in [filed, other] {
                store_credential_in(&credentials, profile, "acme", entry.clone()).unwrap();
            }
            let profile = store_profile(Some(store)).unwrap().unwrap();
            let runtime = tokio_runtime();
            let _runtime = runtime.enter();

            let selected =
                switch_organization(&entry, "t2", None, Some((&credentials, &profile, "acme")))
                    .unwrap();

            let kept = |profile| {
                credential_in(&credentials, profile, "acme")
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(kept(filed).access_token, selected.access_token, "{filed}");
            assert_eq!(kept(other).access_token, entry.access_token, "{other}");
        }
    }

    /// A grant that cannot connect to its token endpoint sent nothing, so it
    /// runs out of time, which asks for another try, rather than ask for a
    /// login the session may not need.
    #[test]
    fn a_grant_that_cannot_connect_runs_out_of_time() {
        let closed = CLOSED_URL.to_string();
        let recorded = format!("{closed}{PROXY_TOKEN_PATH}");
        let mut entry = stored_entry(&closed, "t1", IssuerKind::TenantApi);
        entry.auth_token_endpoint = Some(recorded.clone());

        let failure = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                Some(&proxy_owner(&recorded)),
                deadline(),
                &discard_rotated,
            ))
            .unwrap_err();

        let RefreshFailure::OutOfTime(why) = &failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert!(why.starts_with("token refresh request failed: "), "{why}");
    }

    /// An issuer with the tenant API serves its token endpoint at the
    /// conventional path, so a refresh whose discovery gets no answer sends its
    /// grant there, as it does for Aspect Cloud's issuer, whatever kind its
    /// credential records.
    #[test]
    fn a_discovery_with_no_answer_falls_back_where_the_conventional_endpoint_is_known() {
        let issuer = TenantIssuer::start("t1");
        issuer.state().discovery_delay = Duration::from_secs(3600);
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let (refreshed, _) = run_stalled(
            REFRESH_DEADLINE,
            refresh_access_token(&entry, None, deadline(), &discard_rotated),
        );

        assert_eq!(refreshed.unwrap().refresh_token, "r1");
        assert_eq!(issuer.state().grants, 1);
    }

    /// A refresh at an issuer with the tenant API that knows no token endpoint
    /// and whose discovery stalls gives discovery only a share of its time: the
    /// conventional endpoint stands in, so discovery would only find one to
    /// remember. A grant that lands in another tenant then still has time to
    /// set the default back and mint again.
    #[test]
    fn a_stalled_discovery_at_the_tenant_api_leaves_a_restore_its_time() {
        let issuer = TenantIssuer::start("t2");
        issuer.state().discovery_delay = Duration::from_secs(3600);
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);

        let (refreshed, _) = run_stalled(
            REFRESH_DEADLINE,
            refresh_access_token(&entry, None, deadline(), &discard_rotated),
        );

        assert_eq!(refreshed.unwrap().tenant_id, "t1");
        let state = issuer.state();
        assert_eq!((state.switches, state.grants), (1, 2));
    }

    /// A discovery the issuer cuts off, before it answers or in the middle of
    /// its document, got no usable answer: a credential that knows no token
    /// endpoint sends no grant to the conventional one.
    #[test]
    fn a_discovery_cut_off_sends_no_grant() {
        let cuts: [(&str, &'static [u8]); 2] = [
            ("before it answers", b""),
            (
                "in its document",
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"token_endpoint\"",
            ),
        ];
        for (when, written) in cuts {
            let issuer = TenantIssuer::start("t1");
            issuer.state().discovery_cut = Some(written);
            let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);

            let failure = current_thread_runtime().block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ));

            let Err(RefreshFailure::OutOfTime(why)) = &failure else {
                panic!("{when}: expected to run out of time, got {failure:?}");
            };
            assert!(
                why.starts_with("token refresh not sent: OIDC discovery got no usable answer"),
                "{when}: {why}"
            );
            assert_eq!(issuer.state().grants, 0, "{when}");
        }
    }

    /// A discovery answered with a server error that carries the tenant API's
    /// trace header shows the issuer has the tenant API, which serves the
    /// conventional token endpoint, so the grant goes there.
    #[test]
    fn a_discovery_server_error_from_the_tenant_api_falls_back() {
        let issuer = MockIssuer::start_tenant_api(2, |request| match request.path.as_str() {
            "/.well-known/openid-configuration" => (503, String::new()),
            "/oauth/token" => (200, token_body_for("t1")),
            other => panic!("unexpected request to {other}"),
        });
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);

        let refreshed = current_thread_runtime()
            .block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ))
            .unwrap();

        assert_eq!(refreshed.issuer_kind, IssuerKind::TenantApi);
        let paths: Vec<_> = issuer.finish().into_iter().map(|r| r.path).collect();
        assert_eq!(
            paths,
            vec!["/.well-known/openid-configuration", "/oauth/token"]
        );
    }

    /// A re-minted login is filed when the store's lock comes free before `by`,
    /// however late, which for an organization switch is [`STORE_WRITE_GRACE`]
    /// past its deadline ([`select_tenant_filed`]).
    #[test]
    fn a_switched_login_waits_for_the_stores_lock_until_it_must_give_up() {
        let dir = tempfile::tempdir().unwrap();
        let entry = stored_entry("https://issuer.example", "t1", IssuerKind::TenantApi);
        let store = file_store(&dir, &[("acme", entry.clone())]);
        let mut selected = entry.clone();
        selected.tenant_id = "t2".into();
        selected.refresh_token = "r1".into();
        let anchor = store.lock_anchor().unwrap();
        let (held_tx, held) = std::sync::mpsc::channel();
        let (go, go_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _lock = crate::user_config::lock(&anchor).unwrap();
            held_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            std::thread::sleep(STORE_WRITE_GRACE);
        });
        held.recv().unwrap();

        let by = Instant::now() + STORE_WRITE_GRACE * 4;
        go.send(()).unwrap();
        file_selected(&store, "default", "acme", &entry, &selected, by);

        holder.join().unwrap();
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(
            (kept.tenant_id.as_str(), kept.refresh_token.as_str()),
            ("t2", "r1")
        );
    }

    /// An organization switch files its login over the one it re-minted or an
    /// earlier login of the same user with the same issuer and client (a new
    /// login replacing it), and over nothing else: not another user's login,
    /// nor the same user's at another issuer.
    #[test]
    fn an_organization_switch_files_its_login_only_over_a_login_it_replaces() {
        let issuer = TenantIssuer::start("t1");
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
        entry.email = "a@x.io".into();
        let earlier = |email: &str, issuer: &str| {
            let mut stored = stored_entry(issuer, "t1", IssuerKind::TenantApi);
            stored.email = email.into();
            stored.refresh_token = "earlier".into();
            stored
        };
        let runtime = tokio_runtime();
        let _runtime = runtime.enter();
        for (case, stored, replaced) in [
            ("the same login", entry.clone(), true),
            ("an earlier login", earlier("a@x.io", &issuer.url()), true),
            ("another user's", earlier("b@x.io", &issuer.url()), false),
            (
                "another issuer's",
                earlier("a@x.io", "https://auth.acme.example"),
                false,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = file_store(&dir, &[("acme", stored.clone())]);
            issuer.state().valid = entry.refresh_token.clone();

            let selected = select_tenant_filed(
                &store,
                "default",
                "acme",
                &entry,
                "t2",
                None,
                Duration::ZERO,
            )
            .unwrap();

            let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
            let expected = if replaced { &selected } else { &stored };
            assert_eq!(kept.access_token, expected.access_token, "{case}");
            assert_eq!(kept.refresh_token, expected.refresh_token, "{case}");
        }
    }

    /// A grant that lands in another tenant, sent to the endpoint the credential
    /// records after discovery got no answer, is not taken for an organization
    /// change at an issuer whose kind is not known: discovery is asked again
    /// for it, and with no time or no answer for that the refresh runs out of
    /// time.
    #[test]
    fn a_grant_in_another_tenant_after_discovery_got_no_answer_is_no_organization_change() {
        let issuer = TenantIssuer::start("t2");
        issuer.state().discovery_delay = Duration::from_secs(3600);
        let recorded = format!("{}/oauth/token", issuer.url());
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.auth_token_endpoint = Some(recorded.clone());

        let (failure, _) = run_stalled(
            REFRESH_DEADLINE,
            refresh_access_token(
                &entry,
                Some(&proxy_owner(&recorded)),
                deadline(),
                &discard_rotated,
            ),
        );

        let Err(RefreshFailure::OutOfTime(_)) = &failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert_eq!(issuer.state().grants, 1);
    }

    /// A remembered token endpoint that is gone (404) and whose discovery gets
    /// no answer runs out of time: where the endpoint moved is not known yet,
    /// and another try may find it.
    #[test]
    fn a_gone_remembered_endpoint_whose_discovery_gets_no_answer_runs_out_of_time() {
        let issuer = TenantIssuer::start("t1");
        issuer.state().discovery_delay = Duration::from_secs(3600);
        let mut entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);
        entry.issuer_token_endpoint = Some(format!("{}/old/token", issuer.url()));

        let (failure, _) = run_stalled(
            REFRESH_DEADLINE,
            refresh_access_token(&entry, None, deadline(), &discard_rotated),
        );

        let Err(RefreshFailure::OutOfTime(why)) = &failure else {
            panic!("expected to run out of time, got {failure:?}");
        };
        assert!(why.contains("OIDC discovery got no usable answer"), "{why}");
        assert_eq!(issuer.state().grants, 0);
    }

    /// Discovery that answers with a server error or too many requests got no
    /// document the issuer may well serve, so a credential that knows no token
    /// endpoint sends no grant to the conventional one.
    #[test]
    fn a_discovery_answered_with_a_server_error_or_too_many_requests_sends_no_grant() {
        for status in [503, 429] {
            let issuer = TenantIssuer::start("t1");
            issuer.state().discovery_status = Some(status);
            let entry = stored_entry(&issuer.url(), "t1", IssuerKind::Oidc);

            let failure = current_thread_runtime().block_on(refresh_access_token(
                &entry,
                None,
                deadline(),
                &discard_rotated,
            ));

            let Err(RefreshFailure::OutOfTime(why)) = &failure else {
                panic!("{status}: expected to run out of time, got {failure:?}");
            };
            assert!(why.contains(&format!("HTTP {status}")), "{why}");
            assert_eq!(issuer.state().grants, 0, "{status}");
        }
    }

    /// A loopback `https` URL whose server answers the TLS handshake with plain
    /// HTTP, so a connection to it fails in the handshake. It serves one
    /// connection.
    fn not_tls_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};

            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]);
            let _ = stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        format!("https://{address}")
    }

    /// A grant that fails in the TLS handshake fails the refresh: a certificate
    /// the client does not trust is not met only once. One whose connection is
    /// refused runs out of time, which asks for another try.
    #[test]
    fn a_grant_that_fails_in_the_tls_handshake_fails_the_refresh() {
        let runtime = current_thread_runtime();
        let client = auth_client();
        let grant = |url: String| {
            let request = client.post(format!("{url}/oauth/token"));
            refresh_failure(
                runtime
                    .block_on(send_ok(request, "token refresh"))
                    .unwrap_err(),
            )
        };

        let tls = grant(not_tls_url());
        assert!(matches!(tls, RefreshFailure::Failed(_)), "{tls:?}");
        let refused = grant(CLOSED_URL.to_string());
        assert!(
            matches!(refused, RefreshFailure::OutOfTime(_)),
            "{refused:?}"
        );
    }

    /// A refused grant is checked against the store for a successor another
    /// writer stored only until the deadline: when the store's lock is still
    /// held then, the refusal stands rather than read as running out of time.
    #[test]
    fn a_refused_grant_stands_when_the_store_stays_locked() {
        let dir = tempfile::tempdir().unwrap();
        let store = file_store(
            &dir,
            &[(
                "acme",
                stored_entry("https://issuer.example", "t1", IssuerKind::Oidc),
            )],
        );
        let anchor = store.lock_anchor().unwrap();
        let held = std::sync::Arc::new(Mutex::new(None));
        let path = dir.path().join("credentials.json");

        let (renewed, _) = renew_within(REFRESH_DEADLINE + STALL_SLACK, {
            let held = held.clone();
            move || {
                renew_stored(
                    &CredentialStore::File(path),
                    "default",
                    "acme",
                    |_, _, _| {
                        *held.lock().unwrap() = Some(crate::user_config::lock(&anchor).unwrap());
                        Err(RefreshFailure::Failed("refused".into()))
                    },
                )
                .unwrap()
            }
        });

        drop(held.lock().unwrap().take());
        let Some(Err(RefreshFailure::Failed(why))) = renewed else {
            panic!("expected the refusal, got {renewed:?}");
        };
        assert_eq!(why, "refused");
    }

    /// Aspect Cloud's issuer has the tenant API whatever kind its credential
    /// records; another issuer's kind is what its credential records.
    #[test]
    fn aspect_clouds_issuer_is_known_to_have_the_tenant_api() {
        for (recorded, auth_domain, known) in [
            (IssuerKind::Oidc, DEFAULT_ISSUER, IssuerKind::TenantApi),
            (
                IssuerKind::Oidc,
                "auth.aspect.build/",
                IssuerKind::TenantApi,
            ),
            (
                IssuerKind::TenantApi,
                "https://auth.acme.example",
                IssuerKind::TenantApi,
            ),
            (
                IssuerKind::Oidc,
                "https://auth.acme.example",
                IssuerKind::Oidc,
            ),
        ] {
            assert_eq!(
                known_issuer_kind(recorded, auth_domain),
                known,
                "{recorded:?} at {auth_domain}"
            );
        }
    }

    /// A client error is a refusal the same request would meet again, except a
    /// request timeout (408) and too many requests (429).
    #[test]
    fn a_client_refusal_excludes_request_timeout_and_too_many_requests() {
        for (status, refused) in [
            (400, true),
            (401, true),
            (403, true),
            (408, false),
            (429, false),
            (503, false),
        ] {
            let cause = anyhow::Error::new(HttpRefusal {
                what: "token refresh".into(),
                status: reqwest::StatusCode::from_u16(status).unwrap(),
                body: String::new(),
            });
            assert_eq!(is_client_refusal(&cause), refused, "{status}");
        }
    }

    /// An organization switch stores the login it minted before it lets go of
    /// the credential's renewal lock, so a renewal that takes the lock next finds
    /// that login, current, and sends nothing.
    #[test]
    fn an_organization_switch_stores_its_login_under_the_renewal_lock() {
        let issuer = TenantIssuer::start("t1");
        let dir = tempfile::tempdir().unwrap();
        let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
        let store = file_store(&dir, &[("acme", entry.clone())]);
        let runtime = tokio_runtime();
        let _runtime = runtime.enter();

        let selected = select_tenant_filed(
            &store,
            "default",
            "acme",
            &entry,
            "t2",
            None,
            Duration::ZERO,
        )
        .unwrap();

        assert_eq!(selected.tenant_id, "t2");
        let kept = credential_in(&store, "default", "acme").unwrap().unwrap();
        assert_eq!(kept.access_token, selected.access_token);
        assert_eq!(kept.refresh_token, "r1");
        let renewed = renew_stored(&store, "default", "acme", |_, _, _| {
            panic!("no grant should be sent")
        })
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(renewed.access_token, selected.access_token);
    }

    /// An organization switch lets go of the credential's renewal lock within
    /// [`REFRESH_DEADLINE`] of taking it, whether its discovery or its tenant
    /// switch stalls, so a credential helper that asks for the lock after it
    /// can still answer. A stalled discovery still leaves the switch and its
    /// grant their time, since the conventional token endpoint stands in for
    /// it, so the login goes through.
    #[test]
    fn an_organization_switch_holds_the_renewal_lock_no_longer_than_its_deadline() {
        for stalled in ["discovery", "tenant switch"] {
            let issuer = TenantIssuer::start("t1");
            {
                let mut state = issuer.state();
                match stalled {
                    "discovery" => state.discovery_delay = Duration::from_secs(3600),
                    _ => state.stall_switches = 1,
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let store = file_store(&dir, &[]);
            let entry = stored_entry(&issuer.url(), "t1", IssuerKind::TenantApi);
            let runtime = tokio_runtime();
            let _runtime = runtime.enter();

            let started = Instant::now();
            let selected = select_tenant_filed(
                &store,
                "default",
                "acme",
                &entry,
                "t2",
                None,
                Duration::ZERO,
            );
            let elapsed = started.elapsed();

            assert!(
                elapsed < REFRESH_DEADLINE,
                "{stalled}: took {elapsed:?}: {selected:?}"
            );
            let state = issuer.state();
            if stalled == "discovery" {
                assert_eq!(selected.unwrap().tenant_id, "t2");
                assert_eq!((state.switches, state.grants), (1, 1));
            } else {
                assert!(selected.is_err());
                assert_eq!((state.switches, state.stall_switches), (1, 0));
                assert_eq!(state.grants, 0);
            }
        }
    }
}
