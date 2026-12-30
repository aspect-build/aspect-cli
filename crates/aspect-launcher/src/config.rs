use std::collections::HashMap;
use std::env::current_dir;
use std::ffi::OsString;
use std::fmt::Debug;
use std::fs;
use std::path::{Path, PathBuf};

use aspect_home::Homes;
use miette::{Result, WrapErr, miette};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use starlark_syntax::syntax::ast::{ArgumentP, AstExpr, AstLiteral, CallArgsP, Expr, Stmt};
use starlark_syntax::syntax::{AstModule, Dialect};

const AXL_MODULE_FILE: &str = "MODULE.aspect";
const AXL_VERSION_AXL_REL: &str = ".aspect/version.axl";

/// Boundary files identifying an Aspect project root. Probed before the Bazel
/// markers so a nested Aspect workspace inside a Bazel monorepo (e.g.
/// `/mono/proj/.aspect/version.axl` under `/mono/MODULE.bazel`) resolves to
/// the Aspect workspace, not the outer Bazel one.
const ASPECT_BOUNDARY_FILES: &[&str] = &[AXL_MODULE_FILE, AXL_VERSION_AXL_REL];

/// Bazel repository boundary marker files (see
/// https://bazel.build/external/overview#repository), probed only when no
/// Aspect boundary file is found. As Bazel's client reads them, one counts only
/// if it is not a directory, so a `tools/workspace/` folder on a
/// case-insensitive disk is no `WORKSPACE`.
const BAZEL_BOUNDARY_FILES: &[&str] = &[
    "MODULE.bazel",
    "MODULE.bazel.lock",
    "REPO.bazel",
    "WORKSPACE",
    "WORKSPACE.bazel",
];

/// Walk ancestors of `start` and return the deepest one containing any of
/// `markers`, skipping any ancestor that is one of `homes`
/// ([`aspect_home::find_ancestor_past`], which asks of a marked ancestor
/// only, so a repository found before any home pays no account lookup). A
/// Bazel boundary file counts only if it is not a directory; see
/// [`BAZEL_BOUNDARY_FILES`].
///
/// `homes` guards against a home's `.aspect/version.axl` (`$HOME`'s, or the
/// account's home under a `$HOME` set elsewhere) being mistaken for a
/// project boundary: it shares the [`AXL_VERSION_AXL_REL`] path with a
/// project marker but must only supply config, never define the root. The
/// CLI's `axl_runtime::project_root` excepts the same homes, through the
/// same crate.
fn find_ancestor_with_any(start: &Path, markers: &[&str], homes: &Homes) -> Option<PathBuf> {
    aspect_home::find_ancestor_past(
        start,
        |dir| markers.iter().any(|m| marks(&dir.join(m), m)),
        |dir| homes.is(dir),
    )
}

/// The project root for `start`: the deepest ancestor with an Aspect
/// boundary file that is none of `homes`, else the deepest with a Bazel
/// one, else `start` itself.
fn find_root(start: &Path, homes: &Homes) -> PathBuf {
    find_ancestor_with_any(start, ASPECT_BOUNDARY_FILES, homes)
        .or_else(|| find_ancestor_with_any(start, BAZEL_BOUNDARY_FILES, &Homes::none()))
        .unwrap_or_else(|| start.to_path_buf())
}

/// Whether `path`, the marker `name` under a directory, marks it.
fn marks(path: &Path, name: &str) -> bool {
    if BAZEL_BOUNDARY_FILES.contains(&name) {
        path.metadata().is_ok_and(|m| !m.is_dir())
    } else {
        path.exists()
    }
}

#[derive(Debug, Clone)]
pub struct AspectLauncherConfig {
    pub aspect_cli: AspectCliConfig,
    /// The `version.axl` this config was read from, or `None` for the
    /// built-in default.
    pub origin: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct AspectCliConfig {
    sources: Vec<ToolSource>,
    /// The pinned version string, or `None` if the version should be resolved
    /// by querying the releases API for the latest available release.
    version: Option<String>,
    /// Whether to fetch the `-debug-` build variant instead of the primary
    /// binary.
    debug: bool,
}

#[derive(Debug, Clone)]
pub enum ToolSource {
    GitHub {
        org: String,
        repo: String,
        tag: String,
        artifact: String,
    },

    Http {
        url: String,
        headers: HttpHeaders,
    },

    Local {
        path: String,
    },
}

pub trait ToolSpec: Debug {
    fn name(&self) -> String;
    /// The pinned version string, or `None` when the version should be resolved
    /// at download time (e.g. by querying the GitHub releases API).
    fn version(&self) -> Option<&str>;
    fn sources(&self) -> &Vec<ToolSource>;
    /// Whether the config asked for the `-debug-` build variant.
    fn debug(&self) -> bool;
}

impl ToolSpec for AspectCliConfig {
    fn name(&self) -> String {
        "aspect-cli".to_owned()
    }

    fn sources(&self) -> &Vec<ToolSource> {
        &self.sources
    }

    fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    fn debug(&self) -> bool {
        self.debug
    }
}

/// The `headers` of an `http()` source: header names and value templates, in
/// the order written. A value may reference an environment variable as
/// `{env.NAME}`, expanded by [`HttpHeaders::resolve`] when the source is
/// tried; any other braces are kept as written. `Debug` shows the names only,
/// since a value may hold a credential.
#[derive(Clone, Default, PartialEq)]
pub struct HttpHeaders(Vec<(String, String)>);

impl Debug for HttpHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(name, _)| (name, "<redacted>")))
            .finish()
    }
}

impl HttpHeaders {
    #[cfg(test)]
    pub(crate) fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        Self(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    /// The request headers, with each `{env.NAME}` in a value replaced by the
    /// variable's value from `env`. A variable `env` has no value for, an
    /// empty one, or one that is not UTF-8, is an error naming the variable
    /// and the header. Errors never include a value, and every value is
    /// marked sensitive.
    pub fn resolve(&self, env: impl Fn(&str) -> Option<OsString>) -> Result<HeaderMap> {
        let mut map = HeaderMap::new();
        for (name, template) in &self.0 {
            let value = expand_env(template, |var| match env(var) {
                Some(v) if !v.is_empty() => v.into_string().map_err(|_| {
                    miette!("header '{name}' uses {{env.{var}}}, which is not valid UTF-8")
                }),
                _ => Err(miette!(
                    "header '{name}' uses {{env.{var}}}, which is unset or empty"
                )),
            })?;
            let mut value = HeaderValue::from_str(&value).map_err(|_| {
                miette!("header '{name}' has a value that is not a valid header value")
            })?;
            value.set_sensitive(true);
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| miette!("invalid header name '{name}'"))?;
            map.insert(name, value);
        }
        Ok(map)
    }
}

/// `template` with each `{env.NAME}` replaced by `lookup(NAME)`, where `NAME`
/// is a letter or `_` followed by letters, digits or `_`. Anything else in
/// braces is kept as written.
fn expand_env(template: &str, lookup: impl Fn(&str) -> Result<String>) -> Result<String> {
    const OPEN: &str = "{env.";
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        let name = after.split_once('}').map(|(name, _)| name).filter(|name| {
            name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        match name {
            Some(name) => {
                out.push_str(&lookup(name)?);
                rest = &after[name.len() + 1..];
            }
            None => {
                out.push_str(OPEN);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// The repository the default sources download from. The CDN mirrors these
/// releases and no others.
pub const ASPECT_CLI_ORG: &str = "aspect-build";
pub const ASPECT_CLI_REPO: &str = "aspect-cli";

/// URL template for the Aspect-run CDN mirror of [`ASPECT_CLI_ORG`]/
/// [`ASPECT_CLI_REPO`] releases.
///
/// The launcher expands `{artifact}` to the same asset name the default
/// `github()` source would request, so the mirror tracks `debug = True`
/// automatically.
pub const CDN_MIRROR_URL: &str = "https://cdn.aspect.build/github.com/aspect-build/aspect-cli/releases/download/v{version}/{artifact}";

/// The GitHub release, then the Aspect CDN mirror of the same assets, so a
/// GitHub outage or rate limit costs a retry rather than the whole download.
fn default_cli_sources() -> Vec<ToolSource> {
    vec![
        ToolSource::GitHub {
            org: ASPECT_CLI_ORG.into(),
            repo: ASPECT_CLI_REPO.into(),
            tag: String::new(),
            artifact: String::new(),
        },
        ToolSource::Http {
            url: CDN_MIRROR_URL.into(),
            headers: HttpHeaders::default(),
        },
    ]
}

fn default_aspect_cli_config() -> AspectCliConfig {
    AspectCliConfig {
        sources: default_cli_sources(),
        version: None,
        debug: false,
    }
}

pub fn default_config() -> AspectLauncherConfig {
    AspectLauncherConfig {
        aspect_cli: default_aspect_cli_config(),
        origin: None,
    }
}

/// Extract a string literal value from an expression.
fn extract_string_literal(expr: &AstExpr) -> Result<&str> {
    match &expr.node {
        Expr::Literal(AstLiteral::String(s)) => Ok(&s.node),
        _ => Err(miette!("expected string literal")),
    }
}

/// Extract a boolean from an expression. Starlark parses `True`/`False` as
/// identifiers rather than literals, so both are matched as such.
fn extract_bool_literal(expr: &AstExpr) -> Result<bool> {
    match &expr.node {
        Expr::Identifier(id) if id.ident == "True" => Ok(true),
        Expr::Identifier(id) if id.ident == "False" => Ok(false),
        _ => Err(miette!("expected True or False")),
    }
}

/// The error for an argument `call()` does not take, worded the same for
/// every call in version.axl. `takes` lists what it does take.
fn unknown_argument(call: &str, name: &str, takes: &str) -> miette::Report {
    miette!("unknown argument '{name}' in {call}() call: it takes {takes}")
}

/// The named arguments of a `call()` that takes only the named arguments in
/// `allowed`. A positional argument, or a named one not in `allowed`, is an
/// error rather than ignored.
fn extract_named_args<'a>(
    call: &str,
    allowed: &[&str],
    args: &'a CallArgsP<starlark_syntax::syntax::ast::AstNoPayload>,
) -> Result<HashMap<&'a str, &'a AstExpr>> {
    let mut map = HashMap::new();
    for arg in &args.args {
        match &arg.node {
            ArgumentP::Named(name, expr) if allowed.contains(&name.node.as_str()) => {
                map.insert(name.node.as_str(), expr);
            }
            ArgumentP::Named(name, _) => {
                return Err(unknown_argument(call, &name.node, &allowed.join(", ")));
            }
            ArgumentP::Positional(_) => {
                return Err(miette!(
                    "{call}() takes its arguments by name, such as {} = \"...\"",
                    allowed[0]
                ));
            }
            _ => return Err(miette!("unexpected *args or **kwargs in {call}() call")),
        }
    }
    Ok(map)
}

/// The string literal given as argument `name` of `call()`, if given.
fn string_arg<'a>(
    call: &str,
    named: &HashMap<&str, &'a AstExpr>,
    name: &str,
) -> Result<Option<&'a str>> {
    named
        .get(name)
        .map(|expr| {
            extract_string_literal(expr)
                .map_err(|_| miette!("'{name}' in {call}() must be a string"))
        })
        .transpose()
}

/// The `headers` argument of `http()`: a dict literal of string keys to
/// string values, each key a valid header name and no two the same (header
/// names are case-insensitive).
fn headers_arg(named: &HashMap<&str, &AstExpr>) -> Result<HttpHeaders> {
    let Some(expr) = named.get("headers") else {
        return Ok(HttpHeaders::default());
    };
    let not_strings = || miette!("'headers' in http() must be a dict of strings to strings");
    let Expr::Dict(entries) = &expr.node else {
        return Err(not_strings());
    };
    let mut seen = Vec::new();
    let mut headers = Vec::new();
    for (key, value) in entries {
        let key = extract_string_literal(key).map_err(|_| not_strings())?;
        let value = extract_string_literal(value).map_err(|_| not_strings())?;
        let header = HeaderName::from_bytes(key.as_bytes())
            .map_err(|_| miette!("'headers' in http() has an invalid header name '{key}'"))?;
        if seen.contains(&header) {
            return Err(miette!("'headers' in http() names header '{key}' twice"));
        }
        let placeholders = expand_env(value, |_| Ok("x".to_string()))?;
        if HeaderValue::from_str(&placeholders).is_err() {
            return Err(miette!(
                "'headers' in http() has an invalid value for header '{key}'"
            ));
        }
        seen.push(header);
        headers.push((key.to_owned(), value.to_owned()));
    }
    Ok(HttpHeaders(headers))
}

/// Parse a `local(path)` call into ToolSource::Local.
fn parse_local_source(
    args: &CallArgsP<starlark_syntax::syntax::ast::AstNoPayload>,
) -> Result<ToolSource> {
    for arg in &args.args {
        if let ArgumentP::Positional(expr) = &arg.node {
            let path = extract_string_literal(expr)?;
            return Ok(ToolSource::Local {
                path: path.to_owned(),
            });
        }
    }
    Err(miette!("local() requires a path argument"))
}

/// Parse a `github(org, repo, tag?, artifact?)` call into ToolSource::GitHub.
fn parse_github_source(
    args: &CallArgsP<starlark_syntax::syntax::ast::AstNoPayload>,
) -> Result<ToolSource> {
    let named = extract_named_args("github", &["org", "repo", "tag", "artifact"], args)?;
    let arg = |name| string_arg("github", &named, name);
    let org = arg("org")?.ok_or_else(|| miette!("github() requires 'org' argument"))?;
    let repo = arg("repo")?.ok_or_else(|| miette!("github() requires 'repo' argument"))?;
    Ok(ToolSource::GitHub {
        org: org.to_owned(),
        repo: repo.to_owned(),
        tag: arg("tag")?.unwrap_or_default().to_owned(),
        artifact: arg("artifact")?.unwrap_or_default().to_owned(),
    })
}

/// Parse an `http(url, headers?)` call into ToolSource::Http.
fn parse_http_source(
    args: &CallArgsP<starlark_syntax::syntax::ast::AstNoPayload>,
) -> Result<ToolSource> {
    let named = extract_named_args("http", &["url", "headers"], args)?;
    let url = string_arg("http", &named, "url")?
        .ok_or_else(|| miette!("http() requires 'url' argument"))?;
    Ok(ToolSource::Http {
        url: url.to_owned(),
        headers: headers_arg(&named)?,
    })
}

/// Parse a source expression (a function call like local(), github(), http()).
fn parse_source(expr: &AstExpr) -> Result<ToolSource> {
    match &expr.node {
        Expr::Call(callee, args) => {
            let name = match &callee.node {
                Expr::Identifier(id) => &id.ident,
                _ => return Err(miette!("expected source function name")),
            };
            match name.as_str() {
                "local" => parse_local_source(args),
                "github" => parse_github_source(args),
                "http" => parse_http_source(args),
                other => Err(miette!(
                    "unknown source type '{}': expected local(), github(), or http()",
                    other
                )),
            }
        }
        _ => Err(miette!(
            "expected a function call (local(), github(), or http()) in sources list"
        )),
    }
}

/// Parse the content of a version.axl file into an AspectLauncherConfig.
fn parse_version_axl(content: &str) -> Result<AspectLauncherConfig> {
    let ast =
        AstModule::parse("version.axl", content.to_owned(), &Dialect::Standard).map_err(|e| {
            let e = e.to_string();
            miette!("{}", e.trim_start_matches("error: "))
        })?;

    let root = ast.statement();

    // Find the version() call - could be directly an Expression or inside Statements
    let version_call = match &root.node {
        Stmt::Expression(expr) => Some(expr),
        Stmt::Statements(stmts) => {
            let mut found = None;
            for stmt in stmts {
                if let Stmt::Expression(expr) = &stmt.node {
                    if let Expr::Call(callee, _) = &expr.node {
                        if let Expr::Identifier(id) = &callee.node {
                            if id.ident == "version" {
                                found = Some(expr);
                                break;
                            }
                        }
                    }
                }
            }
            found
        }
        _ => None,
    };

    let version_expr =
        version_call.ok_or_else(|| miette!("expected a version() call in version.axl"))?;

    let (callee, args) = match &version_expr.node {
        Expr::Call(callee, args) => (callee, args),
        _ => return Err(miette!("expected a version() call in version.axl")),
    };

    // Verify callee is "version"
    match &callee.node {
        Expr::Identifier(id) if id.ident == "version" => {}
        _ => return Err(miette!("expected a version() call in version.axl")),
    }

    let mut version: Option<String> = None;
    let mut sources: Option<Vec<ToolSource>> = None;
    let mut debug = false;

    for arg in &args.args {
        match &arg.node {
            ArgumentP::Positional(expr) => {
                if version.is_none() {
                    version = Some(extract_string_literal(expr)?.to_owned());
                } else {
                    return Err(miette!(
                        "version() accepts only one positional argument (the version string)"
                    ));
                }
            }
            ArgumentP::Named(name, expr) => match name.node.as_str() {
                "sources" => {
                    if let Expr::List(items) = &expr.node {
                        let mut src_list = Vec::new();
                        for item in items {
                            src_list.push(parse_source(item)?);
                        }
                        sources = Some(src_list);
                    } else {
                        return Err(miette!("'sources' must be a list"));
                    }
                }
                "debug" => {
                    debug = extract_bool_literal(expr)
                        .map_err(|_| miette!("'debug' must be True or False"))?;
                }
                other => {
                    return Err(unknown_argument(
                        "version",
                        other,
                        "a version string, sources, debug",
                    ));
                }
            },
            _ => {
                return Err(miette!("unexpected *args or **kwargs in version() call"));
            }
        }
    }

    Ok(AspectLauncherConfig {
        aspect_cli: AspectCliConfig {
            version,
            sources: sources.unwrap_or_else(default_cli_sources),
            debug,
        },
        origin: None,
    })
}

pub fn load_config(path: &PathBuf) -> Result<AspectLauncherConfig> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(default_config()),
        Err(e) => return Err(miette!("failed to read config file {:?}: {}", path, e)),
    };

    Ok(AspectLauncherConfig {
        origin: Some(path.clone()),
        ..parse_version_axl(&content).wrap_err_with(|| format!("invalid {}", path.display()))?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parse_error_has_no_inner_error_prefix() {
        let err = parse_version_axl("version(").unwrap_err().to_string();
        assert!(err.starts_with("Parse error:"), "{err}");
    }

    #[test]
    fn test_parse_version_with_pinned_version_and_github_source() {
        let content = r#"
version(
    "2026.38.30",
    sources = [
        github(
            org = "aspect-build",
            repo = "aspect-cli",
        ),
    ],
)
"#;
        let config = parse_version_axl(content).unwrap();
        assert_eq!(config.aspect_cli.version(), Some("2026.38.30"));
        assert_eq!(config.aspect_cli.sources().len(), 1);
        match &config.aspect_cli.sources()[0] {
            ToolSource::GitHub {
                org,
                repo,
                tag,
                artifact,
            } => {
                assert_eq!(org, "aspect-build");
                assert_eq!(repo, "aspect-cli");
                assert_eq!(tag, "");
                assert_eq!(artifact, "");
            }
            other => panic!("expected GitHub source, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_version_with_custom_tag_and_artifact() {
        let content = r#"
version(
    "1.2.3",
    sources = [
        github(
            org = "my-org",
            repo = "my-repo",
            tag = "release-{version}",
            artifact = "my-tool-{target}",
        ),
    ],
)
"#;
        let config = parse_version_axl(content).unwrap();
        assert_eq!(config.aspect_cli.version(), Some("1.2.3"));
        match &config.aspect_cli.sources()[0] {
            ToolSource::GitHub { tag, artifact, .. } => {
                assert_eq!(tag, "release-{version}");
                assert_eq!(artifact, "my-tool-{target}");
            }
            other => panic!("expected GitHub source, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_version_with_no_version_uses_default() {
        let content = r#"version()"#;
        let config = parse_version_axl(content).unwrap();
        assert_eq!(config.aspect_cli.version(), None);
    }

    #[test]
    fn test_parse_version_with_custom_sources_but_no_version() {
        let content = r#"
version(
    sources = [
        local("bazel-bin/cli/aspect"),
        github(org = "my-fork", repo = "aspect-cli"),
    ],
)
"#;
        let config = parse_version_axl(content).unwrap();
        assert_eq!(config.aspect_cli.version(), None);
        assert_eq!(config.aspect_cli.sources().len(), 2);
        assert!(matches!(
            &config.aspect_cli.sources()[0],
            ToolSource::Local { path } if path == "bazel-bin/cli/aspect"
        ));
        match &config.aspect_cli.sources()[1] {
            ToolSource::GitHub { org, repo, .. } => {
                assert_eq!(org, "my-fork");
                assert_eq!(repo, "aspect-cli");
            }
            other => panic!("expected GitHub source, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_version_with_http_source() {
        let content = r#"
version(
    "1.0.0",
    sources = [
        http(
            url = "https://example.com/tool-{version}-{target}",
        ),
    ],
)
"#;
        let config = parse_version_axl(content).unwrap();
        match &config.aspect_cli.sources()[0] {
            ToolSource::Http { url, headers } => {
                assert_eq!(url, "https://example.com/tool-{version}-{target}");
                assert_eq!(*headers, HttpHeaders::default());
            }
            other => panic!("expected Http source, got {:?}", other),
        }
    }

    /// The headers of the first source, which must be `http()`.
    fn http_headers(content: &str) -> HttpHeaders {
        match &parse_version_axl(content).unwrap().aspect_cli.sources()[0] {
            ToolSource::Http { headers, .. } => headers.clone(),
            other => panic!("expected Http source, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_version_with_http_source_headers() {
        let parsed = http_headers(
            r#"
version(
    "1.0.0",
    sources = [
        http(
            url = "https://example.com/tool",
            headers = {
                "Authorization": "Bearer {env.ASPECT_TOKEN}",
                "X-Team": "build",
            },
        ),
    ],
)
"#,
        );
        assert_eq!(
            parsed,
            HttpHeaders::from_pairs(&[
                ("Authorization", "Bearer {env.ASPECT_TOKEN}"),
                ("X-Team", "build"),
            ])
        );
    }

    #[test]
    fn test_parse_version_rejects_bad_http_headers() {
        let source = |h: &str| {
            parse_error(&format!(
                r#"version("1.0.0", sources = [http(url = "https://x", headers = {h})])"#
            ))
        };
        let not_strings = "'headers' in http() must be a dict of strings to strings";
        assert_eq!(source(r#""Bearer t""#), not_strings);
        assert_eq!(source(r#"{"A": 1}"#), not_strings);
        assert_eq!(source(r#"{1: "a"}"#), not_strings);
        assert_eq!(
            source(r#"{"A B": "a"}"#),
            "'headers' in http() has an invalid header name 'A B'"
        );
        assert_eq!(
            source(r#"{"X-Team": "a", "x-team": "b"}"#),
            "'headers' in http() names header 'x-team' twice"
        );
    }

    /// A bad `headers` names the file through [`load_config`].
    #[test]
    fn test_load_config_names_the_file_for_bad_http_headers() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("version.axl");
        fs::write(
            &path,
            r#"version("1.0.0", sources = [http(url = "https://x", headers = "t")])"#,
        )
        .unwrap();
        let err = load_config(&path).unwrap_err();
        let chain: Vec<String> = err.chain().map(ToString::to_string).collect();
        assert_eq!(
            chain,
            [
                format!("invalid {}", path.display()),
                "'headers' in http() must be a dict of strings to strings".to_string(),
            ]
        );
    }

    #[test]
    fn test_github_source_rejects_headers() {
        assert_eq!(
            parse_error(
                r#"version("1.0.0", sources = [github(org = "o", repo = "r", headers = {"A": "b"})])"#
            ),
            "unknown argument 'headers' in github() call: it takes org, repo, tag, artifact"
        );
    }

    #[test]
    fn test_http_headers_resolve_env_references() {
        let env = |name: &str| (name == "ASPECT_TOKEN").then(|| OsString::from("s3cret"));
        let map = HttpHeaders::from_pairs(&[
            ("Authorization", "Bearer {env.ASPECT_TOKEN}"),
            ("X-Literal", "{version} {env.} {env.1X} {envX}"),
        ])
        .resolve(env)
        .unwrap();
        assert_eq!(map["authorization"], "Bearer s3cret");
        assert!(map["authorization"].is_sensitive());
        assert_eq!(map["x-literal"], "{version} {env.} {env.1X} {envX}");
    }

    #[test]
    fn test_http_headers_unset_or_empty_env_is_an_error() {
        let h = HttpHeaders::from_pairs(&[("Authorization", "Bearer {env.ASPECT_TOKEN}")]);
        let want = "header 'Authorization' uses {env.ASPECT_TOKEN}, which is unset or empty";
        assert_eq!(h.resolve(|_| None).unwrap_err().to_string(), want);
        assert_eq!(
            h.resolve(|_| Some(OsString::new()))
                .unwrap_err()
                .to_string(),
            want
        );
    }

    #[test]
    fn test_http_headers_non_utf8_env_is_an_error() {
        use std::os::unix::ffi::OsStringExt;
        let err = HttpHeaders::from_pairs(&[("Authorization", "{env.ASPECT_TOKEN}")])
            .resolve(|_| Some(OsString::from_vec(vec![0xff])))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "header 'Authorization' uses {env.ASPECT_TOKEN}, which is not valid UTF-8"
        );
    }

    /// A variable's value is inserted as is, never expanded again.
    #[test]
    fn test_http_headers_env_expansion_is_not_recursive() {
        let env = |name: &str| match name {
            "OUTER" => Some(OsString::from("{env.INNER}")),
            _ => Some(OsString::from("inner")),
        };
        let map = HttpHeaders::from_pairs(&[("X-Token", "{env.OUTER}")])
            .resolve(env)
            .unwrap();
        assert_eq!(map["x-token"], "{env.INNER}");
    }

    /// An invalid literal value fails the load, naming the file and the
    /// header but not the value.
    #[test]
    fn test_load_config_rejects_invalid_header_values() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("version.axl");
        fs::write(
            &path,
            r#"version("1.0.0", sources = [http(url = "https://x", headers = {"X-Token": "s3cret\n{env.A}"})])"#,
        )
        .unwrap();
        let err = load_config(&path).unwrap_err();
        let chain: Vec<String> = err.chain().map(ToString::to_string).collect();
        assert_eq!(
            chain,
            [
                format!("invalid {}", path.display()),
                "'headers' in http() has an invalid value for header 'X-Token'".to_string(),
            ]
        );
        // A template whose only braces are `{env.NAME}` is valid.
        http_headers(
            r#"version("1.0.0", sources = [http(url = "https://x", headers = {"X-Token": "Bearer {env.A}"})])"#,
        );
    }

    #[test]
    fn test_http_headers_invalid_value_error_hides_the_value() {
        let err = HttpHeaders::from_pairs(&[("Authorization", "{env.ASPECT_TOKEN}")])
            .resolve(|_| Some(OsString::from("s3cret\nmore")))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("'Authorization'") && !err.contains("s3cret"),
            "{err}"
        );
    }

    #[test]
    fn test_http_source_debug_hides_header_values() {
        let source = ToolSource::Http {
            url: "https://x".to_string(),
            headers: HttpHeaders::from_pairs(&[("Authorization", "Bearer s3cret")]),
        };
        let debug = format!("{source:?}");
        assert!(
            debug.contains("Authorization") && !debug.contains("s3cret"),
            "{debug}"
        );
    }

    /// Parse `content` and return its error message.
    fn parse_error(content: &str) -> String {
        parse_version_axl(content).unwrap_err().to_string()
    }

    #[test]
    fn test_parse_version_rejects_unknown_source_arguments() {
        assert_eq!(
            parse_error(r#"version("1.0.0", sources = [http(url = "https://x", sha256 = "abc")])"#),
            "unknown argument 'sha256' in http() call: it takes url, headers"
        );
        assert_eq!(
            parse_error(
                r#"version("1.0.0", sources = [github(org = "o", repo = "r", tags = "v1")])"#
            ),
            "unknown argument 'tags' in github() call: it takes org, repo, tag, artifact"
        );
        assert_eq!(
            parse_error(r#"version("1.0.0", flavor = "x")"#),
            "unknown argument 'flavor' in version() call: it takes a version string, sources, debug"
        );
    }

    #[test]
    fn test_parse_version_rejects_positional_source_arguments() {
        assert_eq!(
            parse_error(r#"version("1.0.0", sources = [http("https://x")])"#),
            r#"http() takes its arguments by name, such as url = "...""#
        );
        assert_eq!(
            parse_error(r#"version("1.0.0", sources = [github("o", "r")])"#),
            r#"github() takes its arguments by name, such as org = "...""#
        );
    }

    #[test]
    fn test_parse_version_rejects_non_string_source_arguments() {
        assert_eq!(
            parse_error(r#"version("1.0.0", sources = [http(url = 1)])"#),
            "'url' in http() must be a string"
        );
    }

    #[test]
    fn test_parse_version_with_local_source() {
        let content = r#"
version(
    "1.0.0",
    sources = [
        local("bazel-bin/cli/aspect"),
    ],
)
"#;
        let config = parse_version_axl(content).unwrap();
        match &config.aspect_cli.sources()[0] {
            ToolSource::Local { path } => {
                assert_eq!(path, "bazel-bin/cli/aspect");
            }
            other => panic!("expected Local source, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_version_with_multiple_sources() {
        let content = r#"
version(
    "1.0.0",
    sources = [
        local("bazel-bin/cli/aspect"),
        github(org = "aspect-build", repo = "aspect-cli"),
    ],
)
"#;
        let config = parse_version_axl(content).unwrap();
        assert_eq!(config.aspect_cli.sources().len(), 2);
        assert!(matches!(
            &config.aspect_cli.sources()[0],
            ToolSource::Local { .. }
        ));
        assert!(matches!(
            &config.aspect_cli.sources()[1],
            ToolSource::GitHub { .. }
        ));
    }

    #[test]
    fn test_parse_version_no_sources_uses_default() {
        let content = r#"version("1.0.0")"#;
        let config = parse_version_axl(content).unwrap();
        assert_eq!(config.aspect_cli.sources().len(), 2);
        match &config.aspect_cli.sources()[0] {
            ToolSource::GitHub { org, repo, .. } => {
                assert_eq!(org, "aspect-build");
                assert_eq!(repo, "aspect-cli");
            }
            other => panic!("expected default GitHub source, got {:?}", other),
        }
        match &config.aspect_cli.sources()[1] {
            ToolSource::Http { url, headers } => {
                assert_eq!(url, CDN_MIRROR_URL);
                assert_eq!(*headers, HttpHeaders::default());
            }
            other => panic!("expected default CDN mirror source, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_version_debug_defaults_to_false() {
        let config = parse_version_axl(r#"version("1.0.0")"#).unwrap();
        assert!(!config.aspect_cli.debug());
    }

    #[test]
    fn test_parse_version_debug_true() {
        let config = parse_version_axl(r#"version("1.0.0", debug = True)"#).unwrap();
        assert!(config.aspect_cli.debug());
    }

    #[test]
    fn test_parse_version_debug_false_is_explicit() {
        let config = parse_version_axl(r#"version("1.0.0", debug = False)"#).unwrap();
        assert!(!config.aspect_cli.debug());
    }

    #[test]
    fn test_parse_version_debug_alongside_sources() {
        let content = r#"
version(
    "1.0.0",
    debug = True,
    sources = [github(org = "aspect-build", repo = "aspect-cli")],
)
"#;
        let config = parse_version_axl(content).unwrap();
        assert!(config.aspect_cli.debug());
        assert_eq!(config.aspect_cli.sources().len(), 1);
    }

    #[test]
    fn test_parse_version_debug_non_bool_errors() {
        let result = parse_version_axl(r#"version("1.0.0", debug = "yes")"#);
        assert!(result.is_err(), "debug must reject a non-boolean");
    }

    #[test]
    fn test_parse_version_missing_version_call_errors() {
        let content = r#"print("hello")"#;
        let result = parse_version_axl(content);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_version_invalid_syntax_errors() {
        let content = r#"version(123)"#;
        let result = parse_version_axl(content);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_version_unknown_argument_errors() {
        let content = r#"version("1.0.0", flavor = "spicy")"#;
        let result = parse_version_axl(content);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_version_duplicate_positional_errors() {
        let content = r#"version("1.0.0", "2.0.0")"#;
        let result = parse_version_axl(content);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_github_missing_org_errors() {
        let content = r#"version("1.0.0", sources = [github(repo = "aspect-cli")])"#;
        let result = parse_version_axl(content);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_github_missing_repo_errors() {
        let content = r#"version("1.0.0", sources = [github(org = "aspect-build")])"#;
        let result = parse_version_axl(content);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_unknown_source_type_errors() {
        let content = r#"version("1.0.0", sources = [ftp("foo")])"#;
        let result = parse_version_axl(content);
        assert!(result.is_err());
    }

    #[test]
    fn test_default_config() {
        let config = super::default_config();
        assert_eq!(config.aspect_cli.version(), None);
        assert!(!config.aspect_cli.debug());
        assert_eq!(config.aspect_cli.sources().len(), 2);
        assert!(matches!(
            &config.aspect_cli.sources()[0],
            ToolSource::GitHub {
                org,
                repo,
                ..
            } if org == "aspect-build" && repo == "aspect-cli"
        ));
        // The CDN mirror is the fallback, so a GitHub outage degrades to a
        // second attempt rather than a hard failure.
        assert!(matches!(
            &config.aspect_cli.sources()[1],
            ToolSource::Http { url, .. } if url == CDN_MIRROR_URL
        ));
    }

    /// [`find_root`] with `home`, if any, as `$HOME`.
    fn resolve_root(start: &Path, home: Option<&Path>) -> PathBuf {
        find_root(start, &Homes::of(home, &[]))
    }

    /// Aspect markers anywhere in the ancestor chain take precedence over a
    /// Bazel marker higher up — that's the sub-workspace case.
    #[test]
    fn root_prefers_aspect_marker_over_outer_bazel_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("MODULE.bazel"), "").unwrap();
        let nested = root.join("proj");
        std::fs::create_dir_all(nested.join(".aspect")).unwrap();
        std::fs::write(nested.join(".aspect/version.axl"), "").unwrap();
        let cwd = nested.join("src");
        std::fs::create_dir_all(&cwd).unwrap();

        assert_eq!(resolve_root(&cwd, None), nested);
    }

    /// MODULE.aspect is a valid Aspect marker too.
    #[test]
    fn root_resolves_to_module_aspect() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("MODULE.aspect"), "").unwrap();
        let cwd = root.join("sub/dir");
        std::fs::create_dir_all(&cwd).unwrap();

        assert_eq!(resolve_root(&cwd, None), root);
    }

    /// Pure Bazel monorepo with no Aspect markers: fall back to Bazel markers.
    #[test]
    fn root_falls_back_to_bazel_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("MODULE.bazel"), "").unwrap();
        let cwd = root.join("sub/dir");
        std::fs::create_dir_all(&cwd).unwrap();

        assert_eq!(resolve_root(&cwd, None), root);
    }

    /// The home directory's `~/.aspect/version.axl` must not act as a project
    /// root: a Bazel repo under `$HOME` still resolves to the repo, not `$HOME`.
    #[test]
    fn root_ignores_home_version_axl_for_a_repo_under_home() {
        let home = tempfile::tempdir().unwrap();
        write_version_axl(home.path(), "9.9.9");
        let repo = home.path().join("work/repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("MODULE.bazel"), "").unwrap();
        let cwd = repo.join("sub/dir");
        std::fs::create_dir_all(&cwd).unwrap();

        assert_eq!(resolve_root(&cwd, Some(home.path())), repo);
    }

    /// `$HOME` given through a symbolic link is still home, though the walk
    /// spells it physically: a plain folder under it has no root of its own.
    #[cfg(unix)]
    #[test]
    fn root_ignores_home_version_axl_through_a_link() {
        let home = tempfile::tempdir().unwrap();
        write_version_axl(home.path(), "9.9.9");
        let physical = std::fs::canonicalize(home.path()).unwrap();
        let cwd = physical.join("plain");
        std::fs::create_dir_all(&cwd).unwrap();
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("home");
        std::os::unix::fs::symlink(home.path(), &link).unwrap();

        assert_eq!(resolve_root(&cwd, Some(&link)), cwd);
    }

    /// A directory named like a Bazel boundary file marks no root, as Bazel's
    /// client reads it.
    #[test]
    fn a_directory_named_like_a_bazel_marker_is_no_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("MODULE.bazel"), "").unwrap();
        let tools = root.join("tools");
        std::fs::create_dir_all(tools.join("WORKSPACE")).unwrap();
        let cwd = tools.join("sub");
        std::fs::create_dir_all(&cwd).unwrap();

        assert_eq!(resolve_root(&cwd, None), root);
    }

    /// No markers anywhere → fall back to the starting directory itself.
    #[test]
    fn root_falls_back_to_start_when_no_markers() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("sub/dir");
        std::fs::create_dir_all(&cwd).unwrap();

        assert_eq!(resolve_root(&cwd, None), cwd);
    }

    fn write_version_axl(dir: &Path, version: &str) {
        let path = dir.join(AXL_VERSION_AXL_REL);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("version(\"{version}\")\n")).unwrap();
    }

    /// The root's `.aspect/version.axl` wins over the home fallback.
    #[test]
    fn config_prefers_root_over_home() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_version_axl(root.path(), "1.0.0");
        write_version_axl(home.path(), "9.9.9");

        let config = resolve_config(root.path(), Some(home.path())).unwrap();
        assert_eq!(config.aspect_cli.version(), Some("1.0.0"));
    }

    /// Missing root config falls back to `~/.aspect/version.axl`.
    #[test]
    fn config_falls_back_to_home() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_version_axl(home.path(), "9.9.9");

        let config = resolve_config(root.path(), Some(home.path())).unwrap();
        assert_eq!(config.aspect_cli.version(), Some("9.9.9"));
    }

    /// No root config and no home config → default config.
    #[test]
    fn config_defaults_when_nothing_found() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();

        let config = resolve_config(root.path(), Some(home.path())).unwrap();
        assert_eq!(
            config.aspect_cli.version(),
            default_config().aspect_cli.version()
        );
    }

    /// Under a `$HOME` set elsewhere, the account's home is no root either,
    /// and its `.aspect/version.axl` is not the pin: a folder under it is its
    /// own root, and `$HOME`'s version.axl, else the default, is the pin.
    #[test]
    fn the_account_homes_version_axl_is_no_pin() {
        let account = tempfile::tempdir().unwrap();
        let account = std::fs::canonicalize(account.path()).unwrap();
        write_version_axl(&account, "9.9.9");
        let cwd = account.join("plain/sub");
        std::fs::create_dir_all(&cwd).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let homes = Homes::of(Some(scratch.path()), &[&account]);
        let (root, config) = autoconf_in(&cwd, &homes, Some(scratch.path())).unwrap();
        assert_eq!(root, cwd);
        assert_eq!(
            config.aspect_cli.version(),
            default_config().aspect_cli.version()
        );
        write_version_axl(scratch.path(), "1.2.3");
        let (_, config) = autoconf_in(&cwd, &homes, Some(scratch.path())).unwrap();
        assert_eq!(config.aspect_cli.version(), Some("1.2.3"));
        let (root, config) = autoconf_in(
            &cwd,
            &Homes::of(Some(scratch.path()), &[]),
            Some(scratch.path()),
        )
        .unwrap();
        assert_eq!(
            (root, config.aspect_cli.version()),
            (account, Some("9.9.9")),
            "a marker anywhere else counts"
        );
    }

    /// `autoconf` as the launcher runs it, in a child of this test binary
    /// started under a scratch `$HOME` pinning 1.2.3, from a folder under the
    /// folder `ASPECT_TEST_ACCOUNT_HOME` adds to the account homes, which pins
    /// 9.9.9: the folder is its own root and `$HOME`'s is the pin. The child
    /// gets its directory and variables when spawned, so this process's stay
    /// as they are.
    #[test]
    fn autoconf_passes_over_the_test_account_home() {
        const CHILD: &str = "ASPECT_LAUNCHER_AUTOCONF_CHILD";
        const NAME: &str = "config::tests::autoconf_passes_over_the_test_account_home";
        if std::env::var_os(CHILD).is_some() {
            let (root, config) = autoconf().unwrap();
            let version = config.aspect_cli.version().unwrap_or("none");
            // On a line of its own, past libtest's "test <name> ... ".
            println!("\nautoconf root={} version={version}", root.display());
            return;
        }
        let account = tempfile::tempdir().unwrap();
        let account = std::fs::canonicalize(account.path()).unwrap();
        write_version_axl(&account, "9.9.9");
        let cwd = account.join("plain/sub");
        std::fs::create_dir_all(&cwd).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        write_version_axl(scratch.path(), "1.2.3");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
            .current_dir(&cwd)
            .env(CHILD, "1")
            .env("HOME", scratch.path())
            .env(aspect_home::TEST_ACCOUNT_HOME_VAR, &account)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let line = format!("autoconf root={} version=1.2.3", cwd.display());
        assert!(
            stdout.lines().any(|l| l == line),
            "want {line:?} in:\n{stdout}"
        );
    }

    /// A missing home directory is tolerated and yields the default config.
    #[test]
    fn config_defaults_when_home_unknown() {
        let root = tempfile::tempdir().unwrap();

        let config = resolve_config(root.path(), None).unwrap();
        assert_eq!(
            config.aspect_cli.version(),
            default_config().aspect_cli.version()
        );
    }
}

/// Automatically determines the project root directory and loads the Aspect configuration.
///
/// Two-pass walk over the ancestors of the current working directory, deepest
/// to shallowest:
/// 1. Returns the first ancestor containing any [`ASPECT_BOUNDARY_FILES`] entry
///    (`MODULE.aspect` or `.aspect/version.axl`), excluding the home
///    directories (`$HOME`, and the account's home under a `$HOME` set
///    elsewhere) so a user-level `.aspect/version.axl` never acts as a
///    project root.
/// 2. If none found, returns the first ancestor containing any [`BAZEL_BOUNDARY_FILES`] entry.
/// 3. If still none found, the current working directory is used.
///
/// The Aspect-first ordering lets a nested Aspect workspace inside a Bazel
/// monorepo opt out of the surrounding Bazel root by dropping a `.aspect/`
/// directory or a `MODULE.aspect` file at its boundary.
///
/// The config for the resolved root is loaded via [`resolve_config`], which
/// falls back to `~/.aspect/version.axl` and then the built-in default. The
/// returned root directory is unaffected by that fallback.
///
/// **Returns**
///
/// A `Result` containing a tuple `(PathBuf, AspectLauncherConfig)` where:
/// - The first element is the determined root directory.
/// - The second element is the loaded `AspectLauncherConfig`.
///
/// **Errors**
///
/// Returns an error if the current working directory cannot be obtained or if loading the config fails.
pub fn autoconf() -> Result<(PathBuf, AspectLauncherConfig)> {
    let current_dir =
        current_dir().map_err(|e| miette!("failed to get current directory: {}", e))?;

    autoconf_in(
        &current_dir,
        &Homes::of_process(),
        dirs::home_dir().as_deref(),
    )
}

/// [`autoconf`] from `start`, with `homes` the home directories root finding
/// passes over and `home_dir` the one config falls back to.
fn autoconf_in(
    start: &Path,
    homes: &Homes,
    home_dir: Option<&Path>,
) -> Result<(PathBuf, AspectLauncherConfig)> {
    let root_dir = find_root(start, homes);
    let config = resolve_config(&root_dir, home_dir)?;
    Ok((root_dir, config))
}

/// Load the launcher config for a resolved `root_dir`, falling back to the
/// user-level home directory before defaulting.
///
/// Resolution order:
/// 1. `.aspect/version.axl` under `root_dir`, if it exists.
/// 2. `.aspect/version.axl` under `home_dir`, if a home dir is known and it exists.
/// 3. [`default_config`].
fn resolve_config(root_dir: &Path, home_dir: Option<&Path>) -> Result<AspectLauncherConfig> {
    let version_axl = root_dir.join(AXL_VERSION_AXL_REL);
    if version_axl.exists() {
        return load_config(&version_axl);
    }

    if let Some(home_version_axl) = home_dir.map(|h| h.join(AXL_VERSION_AXL_REL))
        && home_version_axl.exists()
    {
        return load_config(&home_version_axl);
    }

    Ok(default_config())
}
