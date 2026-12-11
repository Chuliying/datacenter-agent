// Copyright 2026 Wayne Hong (h-alice) <contact@halice.art>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Which MCP servers this deployment connects: the declared topology.
//!
//! The set of servers is a config fact (`[mcp.servers.<name>]` in `config.toml`); their URLs and
//! bearer tokens are environment facts, named by each declaration (`url_env`, `token_env`).
//! [`Topology::resolve`] joins the two. It is a pure function over the config and an [`EnvView`]
//! (nothing here reads `std::env` except [`EnvView::from_process`]), so every rule is tested
//! without touching the process environment.
//!
//! The rules, each a [`TopologyError`] that names only what is at fault:
//!
//! - at least one server is declared;
//! - a server name is 1–[`SERVER_NAME_MAX_LEN`] lowercase ASCII letters, digits and single
//!   underscores, starting with a letter and not ending in `_` (so `{server}__{tool}` splits at
//!   its first `__` unambiguously);
//! - `url_env` names an upper-case variable ending in `_MCP_URL`, `token_env` one ending in
//!   `_MCP_TOKEN`, and no two declarations share a variable;
//! - a declared server's URL variable is set to an `http://` or `https://` URL;
//! - a declared `token_env` is set to a token of printable ASCII without spaces, `"` or `\`;
//! - every variable in the environment whose name ends in `_MCP_URL` or `_MCP_TOKEN` (any case)
//!   and whose value is not blank is used by some declaration. This is how "an MCP variable no
//!   declaration uses" is recognised: by the same suffix convention the declarations must follow,
//!   so a URL or token left behind for a server that is not declared (or declared under another
//!   variable) stops the boot instead of being silently ignored.
//!
//! Blank (empty or whitespace-only) means unset everywhere: a declared variable that is blank is
//! "unset", and a blank MCP variable nobody uses is not an error.
//!
//! **Per-Falcon-host endpoints.** A server is declared either with one endpoint for every Falcon
//! host (`url_env`, `token_env`) or with `by_falcon_host`: one entry per Falcon base URL, each a
//! `url_env` (and optional `token_env`) or `disabled = true`. [`Topology::resolve_variants`]
//! resolves the declarations against the Falcon allowlist into a [`VariantPlan`]: hosts whose
//! servers reach the same endpoints share one [`Variant`]. Its extra rules:
//!
//! - the two forms exclude each other, and every entry has a `url_env` or is disabled;
//! - keys are normalized like the allowlist and must be unique after it;
//! - every allowed host is listed (there is no implicit default; several hosts may name the same
//!   variables) — a listed host outside the allowlist is only a [`TopologyWarning`];
//! - several hosts of one server may share a variable; two servers still may not;
//! - only the variables of allowed hosts must be set; the others still count as used;
//! - no allowed host is left without any server.
//!
//! [`Topology::resolve`] (the single-variant entry point) accepts a `by_falcon_host` table only
//! when every entry names the same variables and none is disabled.

use std::collections::BTreeMap;
use std::fmt;

use crate::config::McpConfig;

/// The longest server name. A model-facing tool name is `{server}__{tool}` and at most 64
/// characters, so 16 leaves 46 for the upstream tool name (the longest known one has 37).
pub const SERVER_NAME_MAX_LEN: usize = 16;

/// The suffix every `url_env` must carry.
const URL_SUFFIX: &str = "_MCP_URL";
/// The suffix every `token_env` must carry.
const TOKEN_SUFFIX: &str = "_MCP_TOKEN";

/// A declared server's name: the `<name>` of `[mcp.servers.<name>]`, and the only identity of a
/// server anywhere downstream (logs and errors name a server by it, never by its URL).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServerName(String);

impl ServerName {
    /// Validate `name` against the server-name rule.
    ///
    /// # Errors
    ///
    /// [`TopologyError::InvalidServerName`] when it breaks the rule.
    pub fn parse(name: &str) -> Result<Self, TopologyError> {
        let invalid = |reason| {
            Err(TopologyError::InvalidServerName {
                name: name.to_string(),
                reason,
            })
        };
        if name.is_empty() || name.len() > SERVER_NAME_MAX_LEN {
            return invalid("it must be 1 to 16 characters long");
        }
        if !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return invalid("it may only contain lowercase ASCII letters, digits and `_`");
        }
        if !name.as_bytes()[0].is_ascii_lowercase() {
            return invalid("it must start with a lowercase letter");
        }
        if name.ends_with('_') || name.contains("__") {
            return invalid("it may not end in `_` or contain `__`");
        }
        Ok(Self(name.to_string()))
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ServerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A server's `/mcp` endpoint URL. Its `Debug` is redacted and it has no `Display`: the raw URL
/// (whose path or query may carry a credential) is only reachable through
/// [`expose_url`](Self::expose_url), so every place that uses it can be found with `grep`.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint(String);

impl Endpoint {
    /// Wrap a URL a test already holds. Production endpoints come only from
    /// [`Topology::resolve`].
    #[cfg(test)]
    pub(crate) fn new(url: impl Into<String>) -> Self {
        Self(url.into())
    }

    /// The raw URL. Only the transport needs it.
    pub fn expose_url(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Endpoint([redacted-url])")
    }
}

/// A server's bearer token, sent as `Authorization: Bearer …` on that server's requests only.
/// No `Display`, a redacted `Debug`, and no public way to read it.
#[derive(Clone, PartialEq, Eq)]
pub struct BearerToken(String);

impl BearerToken {
    /// The raw token, for the transport's `Authorization` header and nothing else.
    pub(crate) fn expose_secret(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn for_tests(token: impl Into<String>) -> Self {
        Self(token.into())
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken([redacted])")
    }
}

/// One resolved server: its name, its endpoint, and its token if it declares one.
#[derive(Debug, Clone)]
pub struct ServerSpec {
    name: ServerName,
    endpoint: Endpoint,
    token: Option<BearerToken>,
}

impl ServerSpec {
    /// The server's name.
    pub fn name(&self) -> &ServerName {
        &self.name
    }

    /// The server's endpoint.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The server's bearer token, if it declares one.
    pub fn token(&self) -> Option<&BearerToken> {
        self.token.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn for_tests(name: &str, url: &str, token: Option<&str>) -> Self {
        Self {
            name: ServerName::parse(name).expect("a valid test server name"),
            endpoint: Endpoint::new(url),
            token: token.map(BearerToken::for_tests),
        }
    }
}

/// The resolved topology: every declared server, in name order.
#[derive(Debug, Clone)]
pub struct Topology {
    servers: Vec<ServerSpec>,
}

impl Topology {
    /// Resolve the `[mcp.servers.*]` declarations of `config` against `env` as ONE topology —
    /// the single-variant entry point (the eval CLI's old path, integration tests). A server
    /// declared with `by_falcon_host` is accepted only when every entry names the same variables
    /// and none is `disabled`, which is one topology for every Falcon host; anything else is
    /// [`TopologyError::MultipleVariants`] (use [`Topology::resolve_variants`]). Pure: see the
    /// module docs for the rules.
    ///
    /// # Errors
    ///
    /// The first rule broken, in this order: no server; a server name, form or variable name; a
    /// shared variable; a per-host declaration that is not uniform; each server's URL then token
    /// (servers in name order); an unused MCP variable (variables in name order).
    pub fn resolve(config: &McpConfig, env: &EnvView) -> Result<Self, TopologyError> {
        let forms = check_forms(config)?;
        let used = check_variables(&forms)?;
        let mut servers = Vec::with_capacity(forms.len());
        for (name, form) in &forms {
            let endpoint = form.uniform(name)?;
            servers.push(resolve_endpoint(name, endpoint, env)?);
        }
        check_unused(env, &used)?;
        Ok(Self { servers })
    }

    /// Resolve the declarations into one topology per group of Falcon hosts that reach the same
    /// endpoints. `allowed_hosts` is the resolved Falcon allowlist (normalized, default host
    /// first); every server declared with `by_falcon_host` must list each of them. Hosts whose
    /// servers resolve to the same `(name, url, token)` set share one [`Variant`].
    ///
    /// # Errors
    ///
    /// As [`resolve`](Self::resolve), plus: a `by_falcon_host` that misses an allowed host
    /// ([`TopologyError::MissingHostMapping`]), and a host that has no server left after its
    /// `disabled` entries ([`TopologyError::EmptyVariant`]). A listed host outside the allowlist
    /// is not an error but a [`TopologyWarning`].
    ///
    /// # Panics
    ///
    /// When `allowed_hosts` is empty: the identity layer always puts the default host first.
    pub fn resolve_variants(
        config: &McpConfig,
        env: &EnvView,
        allowed_hosts: &[String],
    ) -> Result<VariantPlan, TopologyError> {
        let default_host = allowed_hosts
            .first()
            .expect("the Falcon allowlist always holds the default host")
            .clone();
        let forms = check_forms(config)?;
        let used = check_variables(&forms)?;

        let mut warnings = Vec::new();
        for (name, form) in &forms {
            if let Form::PerHost(entries) = form {
                for host in entries.keys() {
                    if !allowed_hosts.contains(host) {
                        warnings.push(TopologyWarning::HostNotAllowed {
                            server: name.clone(),
                            host: host.clone(),
                        });
                    }
                }
                for host in allowed_hosts {
                    if !entries.contains_key(host) {
                        return Err(TopologyError::MissingHostMapping {
                            server: name.clone(),
                            host: host.clone(),
                        });
                    }
                }
            }
        }

        // One resolution per (server, endpoint): several hosts naming the same variables share it.
        let mut resolved: BTreeMap<(ServerName, EndpointRef<'_>), ServerSpec> = BTreeMap::new();
        let mut variants: Vec<(VariantKey, Vec<String>, Vec<ServerSpec>)> = Vec::new();
        for host in allowed_hosts {
            let mut specs = Vec::with_capacity(forms.len());
            for (name, form) in &forms {
                let Some(endpoint) = form.endpoint_for(host) else {
                    continue;
                };
                let key = (name.clone(), endpoint);
                let spec = match resolved.get(&key) {
                    Some(spec) => spec.clone(),
                    None => {
                        let spec = resolve_endpoint(name, endpoint, env)?;
                        resolved.insert(key, spec.clone());
                        spec
                    }
                };
                specs.push(spec);
            }
            if specs.is_empty() {
                return Err(TopologyError::EmptyVariant { host: host.clone() });
            }
            let key = variant_key(&specs);
            match variants.iter_mut().find(|(k, _, _)| *k == key) {
                Some((_, hosts, _)) => hosts.push(host.clone()),
                None => variants.push((key, vec![host.clone()], specs)),
            }
        }
        check_unused(env, &used)?;

        let single = variants.len() == 1;
        let variants = variants
            .into_iter()
            .map(|(_, hosts, servers)| Variant {
                label: if single {
                    "all".to_string()
                } else {
                    variant_label(&hosts)
                },
                hosts,
                topology: Self { servers },
            })
            .collect();
        Ok(VariantPlan {
            default_host,
            variants,
            warnings,
        })
    }

    /// The servers, in name order.
    pub fn servers(&self) -> &[ServerSpec] {
        &self.servers
    }

    #[cfg(test)]
    pub(crate) fn for_tests(servers: Vec<ServerSpec>) -> Self {
        Self { servers }
    }
}

/// One group of Falcon hosts that reach the same endpoints, and the topology they share.
#[derive(Debug, Clone)]
pub struct Variant {
    label: String,
    hosts: Vec<String>,
    topology: Topology,
}

impl Variant {
    /// A short, URL-free name for logs and `/ready`: `all` when there is one group, else the
    /// hosts' names joined with `+`.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The normalized Falcon hosts of this group, in allowlist order.
    pub fn hosts(&self) -> &[String] {
        &self.hosts
    }

    /// The servers this group connects.
    pub fn topology(&self) -> &Topology {
        &self.topology
    }
}

/// Every group of Falcon hosts with its topology, plus the config warnings found on the way.
#[derive(Debug, Clone)]
pub struct VariantPlan {
    default_host: String,
    variants: Vec<Variant>,
    warnings: Vec<TopologyWarning>,
}

impl VariantPlan {
    /// The default Falcon host (requests without `X-Falcon-Api-Base-Url` use its group).
    pub fn default_host(&self) -> &str {
        &self.default_host
    }

    /// The groups, in the allowlist order of their first host (the default host's group first).
    pub fn variants(&self) -> &[Variant] {
        &self.variants
    }

    /// The group the default host belongs to.
    pub fn default_variant(&self) -> &Variant {
        self.variants
            .iter()
            .find(|variant| variant.hosts.contains(&self.default_host))
            .expect("every allowed host, the default one included, is in exactly one group")
    }

    /// Non-fatal config findings, for the boot log.
    pub fn warnings(&self) -> &[TopologyWarning] {
        &self.warnings
    }

    /// The default host's group alone: the eval CLI connects only it.
    pub fn into_default_variant(self) -> Variant {
        let default_host = self.default_host;
        self.variants
            .into_iter()
            .find(|variant| variant.hosts.contains(&default_host))
            .expect("every allowed host, the default one included, is in exactly one group")
    }
}

/// A non-fatal finding in the declared topology. Names a server and host only.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TopologyWarning {
    /// A `by_falcon_host` entry names a host the Falcon allowlist does not contain, so no request
    /// can ever select it.
    #[error(
        "config_warning: [mcp.servers.{server}.by_falcon_host] lists {host}, which is not an allowed Falcon host; the entry is never used"
    )]
    HostNotAllowed {
        /// The declaring server.
        server: ServerName,
        /// The normalized host.
        host: String,
    },
}

/// Which variables a server reads for one endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct EndpointRef<'a> {
    url_env: &'a str,
    token_env: Option<&'a str>,
}

/// One `by_falcon_host` entry, checked.
#[derive(Debug, Clone, Copy)]
enum HostEntry<'a> {
    Endpoint(EndpointRef<'a>),
    Disabled,
}

/// A declaration whose form is checked: one shared endpoint, or one entry per normalized host.
#[derive(Debug)]
enum Form<'a> {
    Shared(EndpointRef<'a>),
    PerHost(BTreeMap<String, HostEntry<'a>>),
}

impl<'a> Form<'a> {
    /// The endpoint `host` uses, or `None` when the server is disabled for it (or, for a
    /// per-host form, does not list it).
    fn endpoint_for(&self, host: &str) -> Option<EndpointRef<'a>> {
        match self {
            Form::Shared(endpoint) => Some(*endpoint),
            Form::PerHost(entries) => match entries.get(host) {
                Some(HostEntry::Endpoint(endpoint)) => Some(*endpoint),
                Some(HostEntry::Disabled) | None => None,
            },
        }
    }

    /// The one endpoint every host uses (the single-variant path).
    fn uniform(&self, server: &ServerName) -> Result<EndpointRef<'a>, TopologyError> {
        match self {
            Form::Shared(endpoint) => Ok(*endpoint),
            Form::PerHost(entries) => {
                let mut endpoints = entries.values().map(|entry| match entry {
                    HostEntry::Endpoint(endpoint) => Some(*endpoint),
                    HostEntry::Disabled => None,
                });
                let first = endpoints.next().flatten();
                match first {
                    Some(first) if endpoints.all(|e| e == Some(first)) => Ok(first),
                    _ => Err(TopologyError::MultipleVariants {
                        server: server.clone(),
                    }),
                }
            }
        }
    }

    /// Every variable this declaration names.
    fn variables(&self) -> Vec<&'a str> {
        let endpoints: Vec<EndpointRef<'a>> = match self {
            Form::Shared(endpoint) => vec![*endpoint],
            Form::PerHost(entries) => entries
                .values()
                .filter_map(|entry| match entry {
                    HostEntry::Endpoint(endpoint) => Some(*endpoint),
                    HostEntry::Disabled => None,
                })
                .collect(),
        };
        endpoints
            .into_iter()
            .flat_map(|endpoint| std::iter::once(endpoint.url_env).chain(endpoint.token_env))
            .collect()
    }
}

/// Parse every declaration's name and check its form and variable names, in name order.
fn check_forms(config: &McpConfig) -> Result<Vec<(ServerName, Form<'_>)>, TopologyError> {
    if config.servers.is_empty() {
        return Err(TopologyError::NoServers);
    }
    let mut forms = Vec::with_capacity(config.servers.len());
    for (name, decl) in &config.servers {
        let name = ServerName::parse(name)?;
        let form = check_form(&name, decl)?;
        forms.push((name, form));
    }
    Ok(forms)
}

/// One declaration: exactly one of the shared form and `by_falcon_host`; each entry either
/// `disabled` or with a `url_env`; host keys normalized and unique; variable names valid.
fn check_form<'a>(
    name: &ServerName,
    decl: &'a crate::config::McpServerConfig,
) -> Result<Form<'a>, TopologyError> {
    let endpoint = |url_env: Option<&'a str>, token_env: Option<&'a str>| {
        let url_env = url_env.ok_or_else(|| TopologyError::NoEndpoint {
            server: name.clone(),
        })?;
        check_variable_name(name, VarRole::Url, url_env)?;
        if let Some(token_env) = token_env {
            check_variable_name(name, VarRole::Token, token_env)?;
        }
        Ok(EndpointRef { url_env, token_env })
    };
    if decl.by_falcon_host.is_empty() {
        return endpoint(decl.url_env.as_deref(), decl.token_env.as_deref()).map(Form::Shared);
    }
    if decl.url_env.is_some() || decl.token_env.is_some() {
        return Err(TopologyError::AmbiguousEndpoint {
            server: name.clone(),
        });
    }
    let mut entries = BTreeMap::new();
    for (raw, entry) in &decl.by_falcon_host {
        let host = crate::server::falcon::normalize_base_url(raw).map_err(|_| {
            TopologyError::InvalidHost {
                server: name.clone(),
                host: raw.clone(),
            }
        })?;
        let entry = if entry.disabled {
            if entry.url_env.is_some() || entry.token_env.is_some() {
                return Err(TopologyError::AmbiguousEndpoint {
                    server: name.clone(),
                });
            }
            HostEntry::Disabled
        } else {
            HostEntry::Endpoint(endpoint(
                entry.url_env.as_deref(),
                entry.token_env.as_deref(),
            )?)
        };
        if entries.insert(host.clone(), entry).is_some() {
            return Err(TopologyError::DuplicateHost {
                server: name.clone(),
                host,
            });
        }
    }
    Ok(Form::PerHost(entries))
}

/// No variable is named by two servers. Several hosts of one server may name the same variable
/// (a variable cannot serve as both URL and token: the two roles have different suffixes).
/// Returns every named variable.
fn check_variables<'a>(
    forms: &[(ServerName, Form<'a>)],
) -> Result<BTreeMap<&'a str, ServerName>, TopologyError> {
    let mut used: BTreeMap<&'a str, ServerName> = BTreeMap::new();
    for (name, form) in forms {
        for variable in form.variables() {
            match used.get(variable) {
                None => {
                    used.insert(variable, name.clone());
                }
                Some(first) if first == name => {}
                Some(first) => {
                    return Err(TopologyError::SharedVariable {
                        variable: variable.to_string(),
                        first: first.clone(),
                        second: name.clone(),
                    });
                }
            }
        }
    }
    Ok(used)
}

/// Read one endpoint's variables from `env` and check their values.
fn resolve_endpoint(
    name: &ServerName,
    endpoint: EndpointRef<'_>,
    env: &EnvView,
) -> Result<ServerSpec, TopologyError> {
    let url = env.require(name, VarRole::Url, endpoint.url_env)?;
    if !is_http_url(&url) {
        return Err(TopologyError::InvalidUrl {
            server: name.clone(),
            variable: endpoint.url_env.to_string(),
        });
    }
    let token = match endpoint.token_env {
        None => None,
        Some(token_env) => {
            let token = env.require(name, VarRole::Token, token_env)?;
            if !is_token_charset(&token) {
                return Err(TopologyError::InvalidToken {
                    server: name.clone(),
                    variable: token_env.to_string(),
                });
            }
            Some(BearerToken(token))
        }
    };
    Ok(ServerSpec {
        name: name.clone(),
        endpoint: Endpoint(url),
        token,
    })
}

/// Every non-blank MCP variable in `env` is named by some declaration.
fn check_unused(env: &EnvView, used: &BTreeMap<&str, ServerName>) -> Result<(), TopologyError> {
    if let Some(variable) = env.mcp_variables().find(|key| !used.contains_key(key)) {
        return Err(TopologyError::UnusedVariable {
            variable: variable.to_string(),
        });
    }
    Ok(())
}

/// What makes two hosts one group: the same servers at the same URLs with the same tokens.
type VariantKey = Vec<(String, String, Option<String>)>;

fn variant_key(specs: &[ServerSpec]) -> VariantKey {
    specs
        .iter()
        .map(|spec| {
            (
                spec.name.as_str().to_string(),
                spec.endpoint.0.clone(),
                spec.token.as_ref().map(|token| token.0.clone()),
            )
        })
        .collect()
}

/// `dev.hdre-eomc.com+stage.hdre-eomc.com`: the hosts without scheme, joined.
fn variant_label(hosts: &[String]) -> String {
    hosts
        .iter()
        .map(|host| {
            host.split_once("://")
                .map_or(host.as_str(), |(_, rest)| rest)
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// `token` is printable ASCII without `"` and `\` (no space, control or non-ASCII character).
/// That is every real token shape (`id|secret`, `a:b`, JWTs, base64 with `+/=`), and none of the
/// characters a log's JSON escaping would rewrite, so the start-failure log's token replacement
/// (raw and percent-encoded) always finds the token.
fn is_token_charset(token: &str) -> bool {
    !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
}

/// `url` parses as an absolute `http://` or `https://` URL with no userinfo (`user:pass@`).
fn is_http_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
    })
}

/// Which of a server's two variables a rule is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VarRole {
    /// `url_env`.
    Url,
    /// `token_env`.
    Token,
}

impl VarRole {
    fn key(self) -> &'static str {
        match self {
            Self::Url => "url_env",
            Self::Token => "token_env",
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Url => URL_SUFFIX,
            Self::Token => TOKEN_SUFFIX,
        }
    }

    fn what(self) -> &'static str {
        match self {
            Self::Url => "URL",
            Self::Token => "bearer token",
        }
    }
}

/// `variable` is an upper-case name starting with a letter and ending in the role's suffix, with
/// something before the suffix.
fn check_variable_name(
    server: &ServerName,
    role: VarRole,
    variable: &str,
) -> Result<(), TopologyError> {
    let valid = variable.len() > role.suffix().len()
        && variable.ends_with(role.suffix())
        && variable.as_bytes()[0].is_ascii_uppercase()
        && variable
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if valid {
        Ok(())
    } else {
        Err(TopologyError::InvalidVariableName {
            server: server.clone(),
            role,
        })
    }
}

/// A read-only view of the environment, so [`Topology::resolve`] never reads `std::env`. Its
/// `Debug` lists the variable names only: the values include tokens.
#[derive(Clone, Default)]
pub struct EnvView {
    /// Variable name → value; `None` when the value is not valid UTF-8.
    vars: BTreeMap<String, Option<String>>,
}

impl EnvView {
    /// A snapshot of the process environment (after `.env` has been loaded into it).
    pub fn from_process() -> Self {
        Self {
            vars: std::env::vars_os()
                .map(|(key, value)| (key.to_string_lossy().into_owned(), value.into_string().ok()))
                .collect(),
        }
    }

    /// A view holding exactly `pairs`.
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            vars: pairs
                .into_iter()
                .map(|(key, value)| (key.into(), Some(value.into())))
                .collect(),
        }
    }

    /// A view holding `pairs` plus one variable whose value is not valid UTF-8.
    #[cfg(test)]
    pub(crate) fn with_non_unicode(mut self, key: &str) -> Self {
        self.vars.insert(key.to_string(), None);
        self
    }

    /// The trimmed value of a declared variable, which must be set, UTF-8 and not blank.
    fn require(
        &self,
        server: &ServerName,
        role: VarRole,
        variable: &str,
    ) -> Result<String, TopologyError> {
        match self.vars.get(variable) {
            Some(Some(value)) if !value.trim().is_empty() => Ok(value.trim().to_string()),
            Some(None) => Err(TopologyError::NotUnicode {
                server: server.clone(),
                role,
                variable: variable.to_string(),
            }),
            _ => Err(TopologyError::Unset {
                server: server.clone(),
                role,
                variable: variable.to_string(),
            }),
        }
    }

    /// Every variable that looks like an MCP URL or token (`…_MCP_URL`, `…_MCP_TOKEN`, any case)
    /// and is not blank, in name order.
    fn mcp_variables(&self) -> impl Iterator<Item = &str> {
        self.vars.iter().filter_map(|(key, value)| {
            let upper = key.to_ascii_uppercase();
            let is_mcp = upper.ends_with(URL_SUFFIX) || upper.ends_with(TOKEN_SUFFIX);
            let blank = value
                .as_deref()
                .is_some_and(|value| value.trim().is_empty());
            (is_mcp && !blank).then_some(key.as_str())
        })
    }
}

impl fmt::Debug for EnvView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvView")
            .field("names", &self.vars.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Why the declared topology cannot be used. Each message names the server and variable at fault
/// and no other; no message carries a variable's value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TopologyError {
    /// `[mcp.servers]` declares nothing.
    #[error(
        "config_error: no MCP server is declared — add a [mcp.servers.<name>] table with a url_env"
    )]
    NoServers,
    /// A server name breaks the rule.
    #[error("config_error: [mcp.servers.{name:?}] is not a valid MCP server name: {reason}")]
    InvalidServerName {
        /// The name as written.
        name: String,
        /// Which part of the rule it breaks.
        reason: &'static str,
    },
    /// A `url_env` or `token_env` value is not a valid variable name for its role. What was
    /// written is not kept: a mistake here is often the URL or token itself pasted in place of
    /// the variable's name.
    #[error(
        "config_error: [mcp.servers.{server}].{key} is not a valid variable name — it must be upper-case letters, digits and `_`, start with a letter and end in `{suffix}` (give the variable's name, not its value)",
        key = role.key(),
        suffix = role.suffix()
    )]
    InvalidVariableName {
        /// The declaring server.
        server: ServerName,
        /// `url_env` or `token_env`.
        role: VarRole,
    },
    /// Two declarations name the same variable.
    #[error(
        "config_error: [mcp.servers.{first}] and [mcp.servers.{second}] both use the environment variable {variable} — each server needs its own"
    )]
    SharedVariable {
        /// The shared variable.
        variable: String,
        /// The first declaration using it (name order).
        first: ServerName,
        /// The second.
        second: ServerName,
    },
    /// A declared variable is unset or blank.
    #[error(
        "env_error: {variable} (the {what} of MCP server `{server}`) is unset or blank",
        what = role.what()
    )]
    Unset {
        /// The declaring server.
        server: ServerName,
        /// URL or token.
        role: VarRole,
        /// The variable.
        variable: String,
    },
    /// A declared variable's value is not valid UTF-8.
    #[error(
        "env_error: {variable} (the {what} of MCP server `{server}`) is not valid UTF-8",
        what = role.what()
    )]
    NotUnicode {
        /// The declaring server.
        server: ServerName,
        /// URL or token.
        role: VarRole,
        /// The variable.
        variable: String,
    },
    /// A URL variable's value is not an `http://` or `https://` URL, or carries a
    /// `user:password@` part (a credential belongs in `token_env`).
    #[error(
        "env_error: {variable} (the URL of MCP server `{server}`) is not an http:// or https:// URL without a user:password@ part — a credential goes in the server's token_env"
    )]
    InvalidUrl {
        /// The declaring server.
        server: ServerName,
        /// The variable.
        variable: String,
    },
    /// A token variable's value holds a space, a control or non-ASCII character, `"` or `\`.
    #[error(
        "env_error: {variable} (the bearer token of MCP server `{server}`) may only hold printable ASCII other than `\"` and `\\` (no spaces) — give the token alone, without a `Bearer ` prefix"
    )]
    InvalidToken {
        /// The declaring server.
        server: ServerName,
        /// The variable.
        variable: String,
    },
    /// An MCP URL or token variable is set that no declaration uses.
    #[error(
        "env_error: {variable} is set, but no [mcp.servers.*] declaration uses it — declare the server it belongs to in the config file this deployment loads, or unset it"
    )]
    UnusedVariable {
        /// The variable.
        variable: String,
    },
    /// A declaration has both the shared form (`url_env`/`token_env`) and `by_falcon_host`, or a
    /// `by_falcon_host` entry is `disabled` and still names a variable.
    #[error(
        "config_error: [mcp.servers.{server}] mixes forms — declare either url_env (and token_env) for every Falcon host, or by_falcon_host, not both; a by_falcon_host entry is either `disabled = true` or has a url_env"
    )]
    AmbiguousEndpoint {
        /// The declaring server.
        server: ServerName,
    },
    /// A declaration (or one of its `by_falcon_host` entries) has no `url_env` and is not
    /// `disabled`.
    #[error(
        "config_error: [mcp.servers.{server}] has no endpoint — give it a url_env, or a by_falcon_host table whose entries each have a url_env or `disabled = true`"
    )]
    NoEndpoint {
        /// The declaring server.
        server: ServerName,
    },
    /// A `by_falcon_host` key is not a valid Falcon base URL.
    #[error(
        "config_error: [mcp.servers.{server}.by_falcon_host] key {host:?} is not a Falcon base URL (scheme and host, no path query or credentials)"
    )]
    InvalidHost {
        /// The declaring server.
        server: ServerName,
        /// The key as written.
        host: String,
    },
    /// Two `by_falcon_host` keys normalize to the same host.
    #[error(
        "config_error: [mcp.servers.{server}.by_falcon_host] lists {host} twice (after normalizing case and the trailing slash)"
    )]
    DuplicateHost {
        /// The declaring server.
        server: ServerName,
        /// The normalized host.
        host: String,
    },
    /// A `by_falcon_host` table misses an allowed Falcon host: there is no implicit default.
    #[error(
        "config_error: [mcp.servers.{server}.by_falcon_host] has no entry for the allowed Falcon host {host} — add one (it may name the same variables as another host, or be `disabled = true`)"
    )]
    MissingHostMapping {
        /// The declaring server.
        server: ServerName,
        /// The normalized host.
        host: String,
    },
    /// After `disabled` entries, an allowed host has no MCP server at all.
    #[error(
        "config_error: the Falcon host {host} has no MCP server left (every by_falcon_host entry for it is disabled)"
    )]
    EmptyVariant {
        /// The normalized host.
        host: String,
    },
    /// The single-variant entry point met a `by_falcon_host` table whose entries differ (or one
    /// is `disabled`).
    #[error(
        "config_error: [mcp.servers.{server}.by_falcon_host] gives Falcon hosts different endpoints; this entry point connects one topology — the server binary resolves per-host variants"
    )]
    MultipleVariants {
        /// The declaring server.
        server: ServerName,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::McpServerConfig;

    const DC_URL: &str = "http://127.0.0.1:8000/mcp";
    const ENG_URL: &str = "https://eng.example.internal/mcp";
    const ENG_TOKEN: &str = "eng-secret-tok3n";

    fn config(servers: &[(&str, &str, Option<&str>)]) -> McpConfig {
        McpConfig {
            servers: servers
                .iter()
                .map(|(name, url_env, token_env)| {
                    (
                        (*name).to_string(),
                        McpServerConfig::shared(*url_env, token_env.map(str::to_string)),
                    )
                })
                .collect(),
            ..McpConfig::default()
        }
    }

    /// The two-server shape of the refactor plan: `datacenter` without a token, `eng` with one.
    fn two_servers() -> McpConfig {
        config(&[
            ("datacenter", "DATACENTER_MCP_URL", None),
            ("eng", "ENG_MCP_URL", Some("ENG_MCP_TOKEN")),
        ])
    }

    fn full_env() -> Vec<(&'static str, &'static str)> {
        vec![
            ("DATACENTER_MCP_URL", DC_URL),
            ("ENG_MCP_URL", ENG_URL),
            ("ENG_MCP_TOKEN", ENG_TOKEN),
            ("PATH", "/usr/bin"),
            ("FALCON_API_BASE_URL", "http://127.0.0.1:8787"),
        ]
    }

    fn resolve(config: &McpConfig, env: &[(&str, &str)]) -> Result<Topology, TopologyError> {
        Topology::resolve(config, &EnvView::from_pairs(env.iter().copied()))
    }

    fn env_without(name: &str) -> Vec<(&'static str, &'static str)> {
        full_env().into_iter().filter(|(k, _)| *k != name).collect()
    }

    fn env_with(name: &'static str, value: &'static str) -> Vec<(&'static str, &'static str)> {
        let mut env = env_without(name);
        env.push((name, value));
        env
    }

    /// The error's message names every one of `at_fault` and none of `innocent`, and carries no
    /// variable value.
    fn assert_names_only(err: &TopologyError, at_fault: &[&str], innocent: &[&str]) {
        let text = err.to_string();
        for name in at_fault {
            assert!(text.contains(name), "`{text}` must name `{name}`");
        }
        for name in innocent {
            assert!(!text.contains(name), "`{text}` must not name `{name}`");
        }
        for value in [DC_URL, ENG_URL, ENG_TOKEN, "127.0.0.1", "example.internal"] {
            assert!(!text.contains(value), "`{text}` carries a value");
        }
    }

    #[test]
    fn a_complete_environment_resolves_every_declared_server_in_name_order() {
        let topology = resolve(&two_servers(), &full_env()).expect("resolves");
        let servers = topology.servers();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].name().as_str(), "datacenter");
        assert_eq!(servers[0].endpoint().expose_url(), DC_URL);
        assert!(servers[0].token().is_none());
        assert_eq!(servers[1].name().as_str(), "eng");
        assert_eq!(servers[1].endpoint().expose_url(), ENG_URL);
        assert_eq!(
            servers[1].token().map(BearerToken::expose_secret),
            Some(ENG_TOKEN)
        );
    }

    #[test]
    fn values_are_trimmed() {
        let env = [
            ("DATACENTER_MCP_URL", " http://127.0.0.1:8000/mcp\n"),
            ("ENG_MCP_URL", ENG_URL),
            ("ENG_MCP_TOKEN", "  eng-secret-tok3n \n"),
        ];
        let topology = resolve(&two_servers(), &env).expect("resolves");
        assert_eq!(topology.servers()[0].endpoint().expose_url(), DC_URL);
        assert_eq!(
            topology.servers()[1]
                .token()
                .map(BearerToken::expose_secret),
            Some(ENG_TOKEN)
        );
    }

    #[test]
    fn no_declared_server_is_an_error() {
        let err = resolve(&config(&[]), &[]).expect_err("nothing declared");
        assert_eq!(err, TopologyError::NoServers);
        assert!(err.to_string().contains("[mcp.servers.<name>]"));
    }

    #[test]
    fn declared_with_its_url_unset_names_that_server_and_variable_only() {
        let err = resolve(&two_servers(), &env_without("ENG_MCP_URL")).expect_err("URL unset");
        assert!(matches!(
            &err,
            TopologyError::Unset { server, role: VarRole::Url, variable }
                if server.as_str() == "eng" && variable == "ENG_MCP_URL"
        ));
        assert_names_only(
            &err,
            &["ENG_MCP_URL", "`eng`"],
            &["datacenter", "DATACENTER"],
        );

        let err =
            resolve(&two_servers(), &env_without("DATACENTER_MCP_URL")).expect_err("URL unset");
        assert_names_only(
            &err,
            &["DATACENTER_MCP_URL", "`datacenter`"],
            &["ENG", "`eng`"],
        );
    }

    #[test]
    fn a_blank_url_is_unset() {
        let err = resolve(&two_servers(), &env_with("ENG_MCP_URL", "  ")).expect_err("blank");
        assert!(matches!(
            err,
            TopologyError::Unset {
                role: VarRole::Url,
                ..
            }
        ));
    }

    #[test]
    fn a_url_that_is_not_http_names_its_server_and_variable_and_not_its_value() {
        for bad in [
            "127.0.0.1:8000/mcp",
            "ftp://eng.example.internal/mcp",
            "not a url",
        ] {
            let err = resolve(&two_servers(), &env_with("ENG_MCP_URL", bad)).expect_err(bad);
            assert!(
                matches!(&err, TopologyError::InvalidUrl { .. }),
                "{bad}: {err}"
            );
            assert_names_only(&err, &["ENG_MCP_URL", "`eng`"], &["datacenter", bad]);
        }
    }

    #[test]
    fn a_non_unicode_url_names_its_server_and_variable() {
        let env = EnvView::from_pairs(env_without("ENG_MCP_URL")).with_non_unicode("ENG_MCP_URL");
        let err = Topology::resolve(&two_servers(), &env).expect_err("not UTF-8");
        assert!(matches!(
            &err,
            TopologyError::NotUnicode {
                role: VarRole::Url,
                ..
            }
        ));
        assert_names_only(&err, &["ENG_MCP_URL", "`eng`"], &["datacenter"]);
    }

    #[test]
    fn a_declared_token_env_must_be_set() {
        let err = resolve(&two_servers(), &env_without("ENG_MCP_TOKEN")).expect_err("unset");
        assert!(matches!(
            &err,
            TopologyError::Unset { role: VarRole::Token, variable, .. } if variable == "ENG_MCP_TOKEN"
        ));
        assert_names_only(
            &err,
            &["ENG_MCP_TOKEN", "`eng`", "bearer token"],
            &["datacenter"],
        );

        let err = resolve(&two_servers(), &env_with("ENG_MCP_TOKEN", "")).expect_err("blank");
        assert!(matches!(
            err,
            TopologyError::Unset {
                role: VarRole::Token,
                ..
            }
        ));
    }

    #[test]
    fn a_token_with_a_space_or_a_non_ascii_character_is_rejected_without_echoing_it() {
        for bad in [
            "Bearer eng-secret-tok3n",
            "eng secret",
            "tok\u{e9}n",
            "tok\u{7}en",
            "tok\"en",
            "tok\\en",
            "tok en",
            "tok\ten",
            "tok\nen",
        ] {
            let err = resolve(&two_servers(), &env_with("ENG_MCP_TOKEN", bad)).expect_err(bad);
            assert!(
                matches!(&err, TopologyError::InvalidToken { .. }),
                "{bad:?}: {err}"
            );
            assert_names_only(&err, &["ENG_MCP_TOKEN", "`eng`"], &["datacenter", bad]);
        }
    }

    /// T07 close-out A: every printable-ASCII token shape but `"` and `\` is accepted, and the
    /// resolved token is the value, byte for byte.
    #[test]
    fn printable_ascii_tokens_are_accepted_as_given() {
        for good in [
            "id|secret",
            "a:b",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig-_value~",
            "dGVzdCt0b2tlbi8xMjM+/==",
            "tok=en",
            "eng-secret-tok3n",
        ] {
            let topology = resolve(&two_servers(), &env_with("ENG_MCP_TOKEN", good)).expect(good);
            let eng = topology
                .servers()
                .iter()
                .find(|server| server.name().as_str() == "eng")
                .expect("eng is declared");
            assert_eq!(
                eng.token().map(BearerToken::expose_secret),
                Some(good),
                "{good:?}"
            );
        }
    }

    /// D2: a token is set but no declaration uses it.
    #[test]
    fn a_token_no_declaration_uses_is_an_error_naming_only_it() {
        let only_dc = config(&[("datacenter", "DATACENTER_MCP_URL", None)]);
        let env = [
            ("DATACENTER_MCP_URL", DC_URL),
            ("STARCHARGER_ENG_MCP_TOKEN", ENG_TOKEN),
        ];
        let err = resolve(&only_dc, &env).expect_err("unused token");
        assert_eq!(
            err,
            TopologyError::UnusedVariable {
                variable: "STARCHARGER_ENG_MCP_TOKEN".into()
            }
        );
        assert_names_only(
            &err,
            &["STARCHARGER_ENG_MCP_TOKEN"],
            &["datacenter", "DATACENTER"],
        );
    }

    /// D2/D3: a URL is set for a server that is not declared (the half-configured second server
    /// the spike skipped silently); the message names that variable, not `DATACENTER_MCP_URL`.
    #[test]
    fn a_url_no_declaration_uses_is_an_error_naming_only_it() {
        let only_dc = config(&[("datacenter", "DATACENTER_MCP_URL", None)]);
        let env = [("DATACENTER_MCP_URL", DC_URL), ("ENG_MCP_URL", ENG_URL)];
        let err = resolve(&only_dc, &env).expect_err("unused URL");
        assert_eq!(
            err,
            TopologyError::UnusedVariable {
                variable: "ENG_MCP_URL".into()
            }
        );
        assert_names_only(&err, &["ENG_MCP_URL"], &["datacenter", "DATACENTER"]);
    }

    /// The convention is matched in any case, so a mis-cased variable is not silently ignored;
    /// a blank one carries no configuration and is not an error.
    #[test]
    fn unused_mcp_variables_are_recognised_by_suffix_in_any_case_unless_blank() {
        let only_dc = config(&[("datacenter", "DATACENTER_MCP_URL", None)]);
        let err = resolve(
            &only_dc,
            &[("DATACENTER_MCP_URL", DC_URL), ("eng_mcp_url", ENG_URL)],
        )
        .expect_err("lower-case MCP variable");
        assert_eq!(
            err,
            TopologyError::UnusedVariable {
                variable: "eng_mcp_url".into()
            }
        );
        resolve(
            &only_dc,
            &[
                ("DATACENTER_MCP_URL", DC_URL),
                ("ENG_MCP_TOKEN", " "),
                ("ENG_MCP_URL", ""),
                ("MCP_URL_NOTE", "x"),
            ],
        )
        .expect("blank MCP variables and other names are ignored");
    }

    #[test]
    fn server_names_follow_the_rule() {
        for good in [
            "datacenter",
            "eng",
            "a",
            "eng_2",
            "a1b2_c3",
            "abcdefghijklmnop",
        ] {
            assert!(ServerName::parse(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "Eng",
            "eng-ops",
            "eng__ops",
            "eng_",
            "_eng",
            "1eng",
            "abcdefghijklmnopq",
            "\u{e9}ng",
            "eng ops",
        ] {
            assert!(
                matches!(
                    ServerName::parse(bad),
                    Err(TopologyError::InvalidServerName { .. })
                ),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn an_invalid_server_name_names_only_that_declaration() {
        let bad = config(&[
            ("datacenter", "DATACENTER_MCP_URL", None),
            ("Eng", "ENG_MCP_URL", Some("ENG_MCP_TOKEN")),
        ]);
        let err = resolve(&bad, &full_env()).expect_err("invalid name");
        assert!(matches!(&err, TopologyError::InvalidServerName { name, .. } if name == "Eng"));
        assert_names_only(&err, &["\"Eng\""], &["datacenter", "DATACENTER", "ENG_MCP"]);
    }

    #[test]
    fn variable_names_must_carry_their_suffix() {
        for (url_env, token_env) in [
            ("ENG_URL", None),
            ("_MCP_URL", None),
            ("eng_mcp_url", None),
            ("ENG_MCP_TOKEN", None),
            ("ENG_MCP_URL", Some("ENG_TOKEN")),
            ("ENG_MCP_URL", Some("ENG_MCP_URL2")),
            ("1ENG_MCP_URL", None),
        ] {
            let bad = config(&[
                ("datacenter", "DATACENTER_MCP_URL", None),
                ("eng", url_env, token_env),
            ]);
            let err = resolve(&bad, &full_env()).expect_err(url_env);
            // Only the cases with a valid `url_env` reach the token check.
            let role = if url_env == "ENG_MCP_URL" {
                VarRole::Token
            } else {
                VarRole::Url
            };
            assert!(
                matches!(&err, TopologyError::InvalidVariableName { server, role: r } if server.as_str() == "eng" && *r == role),
                "{url_env} / {token_env:?}: {err}"
            );
            assert_names_only(&err, &["mcp.servers.eng]"], &["datacenter", "DATACENTER"]);
        }
    }

    /// T05 close-out B: a URL or token pasted where a variable name belongs is not echoed —
    /// neither by `Display` nor by `Debug`; the message names the config key and the server.
    #[test]
    fn an_invalid_variable_name_does_not_echo_what_was_written() {
        let pasted_url = "http://admin:hunter2@eng.example.internal/mcp?token=pastedtok3n";
        let pasted_token = "sk-live-ABCDEF0123456789pastedsecret";
        for (url_env, token_env, role, key) in [
            (pasted_url, None, VarRole::Url, "url_env"),
            (
                "ENG_MCP_URL",
                Some(pasted_token),
                VarRole::Token,
                "token_env",
            ),
        ] {
            let bad = config(&[("eng", url_env, token_env)]);
            let err = resolve(&bad, &full_env()).expect_err("invalid variable name");
            assert!(
                matches!(&err, TopologyError::InvalidVariableName { server, role: r } if server.as_str() == "eng" && *r == role),
                "{err}"
            );
            let text = format!("{err} {err:?}");
            for secret in [
                "hunter2",
                "admin",
                "pastedtok3n",
                "example.internal",
                "pastedsecret",
            ] {
                assert!(!text.contains(secret), "`{secret}` in {text}");
            }
            assert!(text.contains(&format!("[mcp.servers.eng].{key}")), "{text}");
        }
    }

    /// T05 close-out C: a URL with a `user:password@` part is rejected as `InvalidUrl`, naming
    /// the server and variable, not the value.
    #[test]
    fn a_url_with_userinfo_is_rejected() {
        for bad in [
            "http://admin:hunter2@eng.example.internal/mcp",
            "https://admin@eng.example.internal/mcp",
            // T06 close-out G: a password with no user name.
            "https://:hunter2@eng.example.internal/mcp",
        ] {
            let err = resolve(&two_servers(), &env_with("ENG_MCP_URL", bad)).expect_err(bad);
            assert!(
                matches!(&err, TopologyError::InvalidUrl { server, variable } if server.as_str() == "eng" && variable == "ENG_MCP_URL"),
                "{bad}: {err}"
            );
            assert_names_only(
                &err,
                &["ENG_MCP_URL", "`eng`"],
                &["datacenter", "hunter2", "admin"],
            );
        }
    }

    /// T05 close-out D: a URL variable reused as another server's token is rejected — by the
    /// suffix rule (`InvalidVariableName`, token role), before the shared-name rule could see it:
    /// a `…_MCP_URL` name is never a valid token variable — and one token variable used by two
    /// servers is `SharedVariable`.
    #[test]
    fn a_variable_shared_as_url_and_token_or_as_two_tokens_is_rejected() {
        let url_vs_token = config(&[
            ("datacenter", "DATACENTER_MCP_URL", None),
            ("eng", "ENG_MCP_URL", Some("DATACENTER_MCP_URL")),
        ]);
        let err = resolve(&url_vs_token, &full_env()).expect_err("url as token");
        assert!(
            matches!(
                &err,
                TopologyError::InvalidVariableName {
                    role: VarRole::Token,
                    ..
                }
            ),
            "{err}"
        );

        let token_vs_token = config(&[
            ("datacenter", "DATACENTER_MCP_URL", Some("SHARED_MCP_TOKEN")),
            ("eng", "ENG_MCP_URL", Some("SHARED_MCP_TOKEN")),
        ]);
        let err = resolve(
            &token_vs_token,
            &[
                ("DATACENTER_MCP_URL", DC_URL),
                ("ENG_MCP_URL", ENG_URL),
                ("SHARED_MCP_TOKEN", ENG_TOKEN),
            ],
        )
        .expect_err("shared token");
        assert!(
            matches!(&err, TopologyError::SharedVariable { variable, first, second }
                if variable == "SHARED_MCP_TOKEN" && first.as_str() == "datacenter" && second.as_str() == "eng"),
            "{err}"
        );
        assert_names_only(&err, &["SHARED_MCP_TOKEN", "datacenter", "eng"], &[]);
    }

    /// T05 close-out D: a token variable whose value is not UTF-8 is `NotUnicode` with the token
    /// role.
    #[test]
    fn a_non_unicode_token_names_its_server_and_variable() {
        let env =
            EnvView::from_pairs(env_without("ENG_MCP_TOKEN")).with_non_unicode("ENG_MCP_TOKEN");
        let err = Topology::resolve(&two_servers(), &env).expect_err("not UTF-8");
        assert!(
            matches!(&err, TopologyError::NotUnicode { server, role: VarRole::Token, variable }
                if server.as_str() == "eng" && variable == "ENG_MCP_TOKEN"),
            "{err}"
        );
        assert_names_only(
            &err,
            &["ENG_MCP_TOKEN", "`eng`", "bearer token"],
            &["datacenter"],
        );
    }

    #[test]
    fn two_declarations_may_not_share_a_variable() {
        let bad = config(&[
            ("datacenter", "SHARED_MCP_URL", None),
            ("eng", "SHARED_MCP_URL", None),
            ("ops", "OPS_MCP_URL", None),
        ]);
        let err = resolve(
            &bad,
            &[("SHARED_MCP_URL", DC_URL), ("OPS_MCP_URL", ENG_URL)],
        )
        .expect_err("shared");
        assert!(matches!(
            &err,
            TopologyError::SharedVariable { variable, first, second }
                if variable == "SHARED_MCP_URL" && first.as_str() == "datacenter" && second.as_str() == "eng"
        ));
        assert_names_only(
            &err,
            &["SHARED_MCP_URL", "datacenter", "eng"],
            &["ops", "OPS"],
        );
    }

    /// The shipped config declares exactly `datacenter` on `DATACENTER_MCP_URL`, so an existing
    /// deployment's environment keeps working unchanged.
    #[test]
    fn the_shipped_config_declares_only_datacenter_on_its_existing_variable() {
        let shipped = crate::config::AppConfig::load("config/config.toml").expect("loads");
        let topology = Topology::resolve(
            &shipped.mcp,
            &EnvView::from_pairs([("DATACENTER_MCP_URL", DC_URL)]),
        )
        .expect("the existing environment resolves");
        let names: Vec<&str> = topology
            .servers()
            .iter()
            .map(|server| server.name().as_str())
            .collect();
        assert_eq!(names, ["datacenter"]);
        assert!(topology.servers()[0].token().is_none());
    }

    /// Nothing a topology prints carries a URL or a token.
    #[test]
    fn debug_output_carries_no_url_or_token() {
        let env = EnvView::from_pairs(full_env());
        let topology = Topology::resolve(&two_servers(), &env).expect("resolves");
        for text in [
            format!("{topology:?}"),
            format!("{topology:#?}"),
            format!("{env:?}"),
        ] {
            for value in [DC_URL, ENG_URL, ENG_TOKEN, "127.0.0.1", "example.internal"] {
                assert!(!text.contains(value), "`{value}` in {text}");
            }
        }
        assert!(format!("{topology:?}").contains("datacenter"));
        assert_eq!(
            format!("{:?}", BearerToken::for_tests(ENG_TOKEN)),
            "BearerToken([redacted])"
        );
        assert_eq!(
            format!("{:?}", Endpoint::new(ENG_URL)),
            "Endpoint([redacted-url])"
        );
    }

    /// T09: the text of a bad variable name is exact for both roles — the config key
    /// (`VarRole::key`), the suffix it must end in, and nothing that was written.
    #[test]
    fn an_invalid_variable_names_text_is_exact_for_both_roles() {
        for (url_env, token_env, key, suffix) in [
            ("ENG_URL", None, "url_env", "_MCP_URL"),
            ("ENG_MCP_URL", Some("ENG_TOKEN"), "token_env", "_MCP_TOKEN"),
        ] {
            let err = resolve(&config(&[("eng", url_env, token_env)]), &full_env())
                .expect_err("invalid variable name");
            assert_eq!(
                err.to_string(),
                format!(
                    "config_error: [mcp.servers.eng].{key} is not a valid variable name — it must \
                     be upper-case letters, digits and `_`, start with a letter and end in \
                     `{suffix}` (give the variable's name, not its value)"
                )
            );
        }
    }

    /// T09: `EnvView::from_process` is the process environment — every variable name, and a
    /// value read through it (a `Default` view has none). Reads only; sets nothing.
    #[test]
    fn the_process_view_holds_every_process_variable() {
        let view = EnvView::from_process();
        let mut names: Vec<String> = std::env::vars_os()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names.dedup();
        assert!(
            !names.is_empty(),
            "precondition: the test process has an environment"
        );
        assert_eq!(
            format!("{view:?}"),
            format!("EnvView {{ names: {names:?} }}")
        );
        let (key, value) = std::env::vars()
            .find(|(_, value)| !value.trim().is_empty())
            .expect("precondition: some variable has a non-blank UTF-8 value");
        let server = ServerName::parse("probe").expect("valid name");
        assert_eq!(
            view.require(&server, VarRole::Url, &key).expect("set"),
            value.trim()
        );
    }

    // ──── per-Falcon-host variants ───

    const DEV: &str = "https://dev.example";
    const RT: &str = "https://rt.example";
    const PROD: &str = "https://prod.example";
    const RT_ENG_URL: &str = "https://gw.example/mcp/starcharger/rt";

    fn hosts(list: &[&str]) -> Vec<String> {
        list.iter().map(|h| (*h).to_string()).collect()
    }

    fn entry(url_env: &str, token_env: Option<&str>) -> crate::config::McpEndpointConfig {
        crate::config::McpEndpointConfig {
            url_env: Some(url_env.to_string()),
            token_env: token_env.map(str::to_string),
            disabled: false,
        }
    }

    fn disabled() -> crate::config::McpEndpointConfig {
        crate::config::McpEndpointConfig {
            disabled: true,
            ..Default::default()
        }
    }

    fn per_host(entries: &[(&str, crate::config::McpEndpointConfig)]) -> McpServerConfig {
        McpServerConfig {
            by_falcon_host: entries
                .iter()
                .map(|(host, e)| ((*host).to_string(), e.clone()))
                .collect(),
            ..Default::default()
        }
    }

    /// `datacenter` shared, `eng` per host: dev+prod on ENG_MCP_URL, rt on its own URL.
    fn split_config() -> McpConfig {
        let mut config = config(&[("datacenter", "DATACENTER_MCP_URL", None)]);
        config.servers.insert(
            "eng".into(),
            per_host(&[
                (DEV, entry("ENG_MCP_URL", Some("ENG_MCP_TOKEN"))),
                (RT, entry("ENG_RT_MCP_URL", None)),
                (PROD, entry("ENG_MCP_URL", Some("ENG_MCP_TOKEN"))),
            ]),
        );
        config
    }

    fn split_env() -> Vec<(&'static str, &'static str)> {
        let mut env = full_env();
        env.push(("ENG_RT_MCP_URL", RT_ENG_URL));
        env
    }

    fn variants(
        config: &McpConfig,
        env: &[(&str, &str)],
        allowed: &[&str],
    ) -> Result<VariantPlan, TopologyError> {
        Topology::resolve_variants(
            config,
            &EnvView::from_pairs(env.iter().copied()),
            &hosts(allowed),
        )
    }

    fn eng_url(variant: &Variant) -> Option<&str> {
        variant
            .topology()
            .servers()
            .iter()
            .find(|s| s.name().as_str() == "eng")
            .map(|s| s.endpoint().expose_url())
    }

    /// TC-B04: hosts that reach the same endpoints share one group; the default host's group
    /// comes first.
    #[test]
    fn hosts_with_the_same_endpoints_share_one_variant() {
        let plan = variants(&split_config(), &split_env(), &[DEV, RT, PROD]).expect("valid");
        assert_eq!(plan.variants().len(), 2);
        let first = &plan.variants()[0];
        assert_eq!(first.hosts(), &hosts(&[DEV, PROD])[..]);
        assert_eq!(eng_url(first), Some(ENG_URL));
        let rt = &plan.variants()[1];
        assert_eq!(rt.hosts(), &hosts(&[RT])[..]);
        assert_eq!(eng_url(rt), Some(RT_ENG_URL));
        assert_eq!(rt.label(), "rt.example");
        assert_eq!(plan.default_variant().hosts()[0], DEV);
        assert!(plan.warnings().is_empty());
    }

    /// TC-003 / AC-003 / ERR-001: no implicit default — a missing allowed host stops the boot.
    #[test]
    fn a_by_falcon_host_table_missing_an_allowed_host_is_rejected() {
        let mut config = split_config();
        config.servers.insert(
            "eng".into(),
            per_host(&[(DEV, entry("ENG_MCP_URL", Some("ENG_MCP_TOKEN")))]),
        );
        let err = variants(&config, &full_env(), &[DEV, RT]).expect_err("rt is not mapped");
        assert_eq!(
            err,
            TopologyError::MissingHostMapping {
                server: ServerName::parse("eng").expect("name"),
                host: RT.into(),
            }
        );
        // TC-ERR01: names the server and host only, never a value.
        let text = err.to_string();
        assert!(text.contains("eng") && text.contains(RT));
        assert!(!text.contains(ENG_URL) && !text.contains(ENG_TOKEN));
    }

    /// TC-008 / AC-008 / ERR-002: an allowlist narrowed by the environment keeps only its hosts;
    /// a listed host outside it is a warning, not an error.
    #[test]
    fn a_listed_host_outside_the_allowlist_is_only_a_warning() {
        let plan = variants(&split_config(), &split_env(), &[DEV, RT]).expect("valid");
        let covered: Vec<&String> = plan.variants().iter().flat_map(|v| v.hosts()).collect();
        assert_eq!(covered, vec![DEV, RT]);
        assert_eq!(
            plan.warnings(),
            &[TopologyWarning::HostNotAllowed {
                server: ServerName::parse("eng").expect("name"),
                host: PROD.into(),
            }]
        );
    }

    /// A host's own endpoint variable may stay unset when that host is not allowed.
    #[test]
    fn variables_of_hosts_outside_the_allowlist_are_not_required() {
        let plan = variants(&split_config(), &full_env(), &[DEV, PROD]).expect("rt not allowed");
        assert_eq!(plan.variants().len(), 1);
    }

    /// TC-ERR04 / ERR-004: the two forms exclude each other, and every entry has an endpoint or is
    /// disabled.
    #[test]
    fn ambiguous_or_missing_endpoints_are_rejected() {
        let name = || ServerName::parse("eng").expect("name");
        let mut both = per_host(&[(DEV, entry("ENG_MCP_URL", None))]);
        both.url_env = Some("ENG_MCP_URL".into());
        let mut config = two_servers();
        config.servers.insert("eng".into(), both);
        assert_eq!(
            variants(&config, &full_env(), &[DEV]).expect_err("both forms"),
            TopologyError::AmbiguousEndpoint { server: name() }
        );

        config
            .servers
            .insert("eng".into(), McpServerConfig::default());
        assert_eq!(
            variants(&config, &full_env(), &[DEV]).expect_err("no form"),
            TopologyError::NoEndpoint { server: name() }
        );

        let mut disabled_with_url = disabled();
        disabled_with_url.url_env = Some("ENG_MCP_URL".into());
        config
            .servers
            .insert("eng".into(), per_host(&[(DEV, disabled_with_url)]));
        assert_eq!(
            variants(&config, &full_env(), &[DEV]).expect_err("disabled and url"),
            TopologyError::AmbiguousEndpoint { server: name() }
        );

        config.servers.insert(
            "eng".into(),
            per_host(&[(DEV, crate::config::McpEndpointConfig::default())]),
        );
        assert_eq!(
            variants(&config, &full_env(), &[DEV]).expect_err("entry without url"),
            TopologyError::NoEndpoint { server: name() }
        );
    }

    /// TC-B01: two keys that normalize to the same host.
    #[test]
    fn keys_that_normalize_to_the_same_host_are_rejected() {
        let mut config = two_servers();
        config.servers.insert(
            "eng".into(),
            per_host(&[
                ("https://RT.example/", entry("ENG_MCP_URL", None)),
                (RT, entry("ENG_MCP_URL", None)),
            ]),
        );
        assert_eq!(
            variants(&config, &full_env(), &[RT]).expect_err("duplicate"),
            TopologyError::DuplicateHost {
                server: ServerName::parse("eng").expect("name"),
                host: RT.into(),
            }
        );
    }

    /// A key that is not a base URL.
    #[test]
    fn a_key_that_is_not_a_base_url_is_rejected() {
        let mut config = two_servers();
        config.servers.insert(
            "eng".into(),
            per_host(&[("rt", entry("ENG_MCP_URL", None))]),
        );
        assert!(matches!(
            variants(&config, &full_env(), &[RT]),
            Err(TopologyError::InvalidHost { .. })
        ));
    }

    /// TC-B02: one variable as a URL for one host and a token for another cannot pass the
    /// variable-name rule (the roles have different suffixes).
    #[test]
    fn a_variable_used_as_url_and_token_by_one_server_is_rejected() {
        let mut config = config(&[("datacenter", "DATACENTER_MCP_URL", None)]);
        config.servers.insert(
            "eng".into(),
            per_host(&[
                (DEV, entry("ENG_MCP_URL", None)),
                (RT, entry("ENG_RT_MCP_URL", Some("ENG_MCP_URL"))),
            ]),
        );
        assert!(matches!(
            variants(&config, &split_env(), &[DEV, RT]),
            Err(TopologyError::InvalidVariableName {
                role: VarRole::Token,
                ..
            })
        ));
    }

    /// Two servers still may not share a variable through their per-host entries.
    #[test]
    fn two_servers_sharing_a_variable_through_by_falcon_host_is_rejected() {
        let mut config = config(&[("datacenter", "DATACENTER_MCP_URL", None)]);
        config.servers.insert(
            "eng".into(),
            per_host(&[(DEV, entry("DATACENTER_MCP_URL", None))]),
        );
        assert!(matches!(
            variants(&config, &full_env(), &[DEV]),
            Err(TopologyError::SharedVariable { .. })
        ));
    }

    /// TC-B03: a host whose every server is disabled.
    #[test]
    fn a_host_with_no_server_left_is_rejected() {
        let mut config = McpConfig::default();
        config.servers.insert(
            "eng".into(),
            per_host(&[(DEV, entry("ENG_MCP_URL", None)), (RT, disabled())]),
        );
        assert_eq!(
            variants(&config, &[("ENG_MCP_URL", ENG_URL)], &[DEV, RT]).expect_err("empty"),
            TopologyError::EmptyVariant { host: RT.into() }
        );
    }

    /// A disabled entry leaves that host's group without the server.
    #[test]
    fn a_disabled_host_gets_a_variant_without_that_server() {
        let mut config = split_config();
        config.servers.insert(
            "eng".into(),
            per_host(&[
                (DEV, entry("ENG_MCP_URL", Some("ENG_MCP_TOKEN"))),
                (RT, disabled()),
            ]),
        );
        let plan = variants(&config, &full_env(), &[DEV, RT]).expect("valid");
        let rt = plan
            .variants()
            .iter()
            .find(|v| v.hosts().contains(&RT.to_string()))
            .expect("rt group");
        assert_eq!(eng_url(rt), None);
        assert_eq!(rt.topology().servers().len(), 1, "datacenter only");
    }

    /// The unused-variable rule still holds with variants.
    #[test]
    fn an_unused_mcp_variable_still_stops_variants() {
        let env = {
            let mut env = split_env();
            env.push(("STRAY_MCP_URL", "http://x"));
            env
        };
        assert_eq!(
            variants(&split_config(), &env, &[DEV, RT, PROD]).expect_err("stray"),
            TopologyError::UnusedVariable {
                variable: "STRAY_MCP_URL".into()
            }
        );
    }

    /// TC-011 / AC-011: the single-variant entry point accepts a uniform table and rejects one that
    /// differs or disables a host.
    #[test]
    fn single_variant_resolve_accepts_only_a_uniform_by_falcon_host_table() {
        let mut uniform = config(&[]);
        uniform.servers.insert(
            "datacenter".into(),
            per_host(&[
                (DEV, entry("DATACENTER_MCP_URL", None)),
                (RT, entry("DATACENTER_MCP_URL", None)),
            ]),
        );
        let topology = resolve(&uniform, &[("DATACENTER_MCP_URL", DC_URL)]).expect("uniform");
        assert_eq!(topology.servers().len(), 1);
        assert_eq!(topology.servers()[0].endpoint().expose_url(), DC_URL);

        assert!(matches!(
            resolve(&split_config(), &split_env()),
            Err(TopologyError::MultipleVariants { .. })
        ));

        let mut with_disabled = config(&[("datacenter", "DATACENTER_MCP_URL", None)]);
        with_disabled.servers.insert(
            "eng".into(),
            per_host(&[(DEV, entry("ENG_MCP_URL", None)), (RT, disabled())]),
        );
        assert!(matches!(
            resolve(&with_disabled, &full_env()),
            Err(TopologyError::MultipleVariants { .. })
        ));
    }

    /// TC-005 / AC-005: the shipped config is one variant for the shipped allowlist.
    #[test]
    fn shipped_config_resolves_to_one_variant() {
        let config = crate::config::AppConfig::load("config/config.toml").expect("shipped config");
        let identity = config.identity.as_ref().expect("[identity]");
        let mut allowed = vec!["http://127.0.0.1:8787".to_string()];
        allowed.extend(identity.allowed_base_urls.iter().cloned());
        let plan = Topology::resolve_variants(
            &config.mcp,
            &EnvView::from_pairs([("DATACENTER_MCP_URL", DC_URL)]),
            &allowed,
        )
        .expect("shipped config resolves");
        assert_eq!(plan.variants().len(), 1);
        assert_eq!(plan.variants()[0].label(), "all");
        assert!(plan.warnings().is_empty());
    }
}
