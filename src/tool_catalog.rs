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

//! The tool catalog: one immutable snapshot of every tool the agent can offer a model, and the
//! only way a tool call finds its server.
//!
//! **Naming.** A model-facing MCP tool name is `{server}__{tool}`: the server's config name, two
//! underscores, the upstream's own (wire) name. Everything inside the agent — grants, prompts,
//! artifact keys, logs, audit, the SSE `tool_call` frame — uses that prefixed name; the wire name
//! is used only to send the request ([`McpTool`](crate::agent::tools::McpTool)). The first `__`
//! splits server from tool ([`split_prefixed`]): a server name never contains `__`
//! ([`ServerName`]), so a wire name that does (`x__y`) still splits correctly. The built-in sinks
//! ([`BuiltinTool`]) never contain `__`, so the two namespaces cannot meet: an upstream that
//! advertises `emit_chart` gets `{server}__emit_chart`, and `emit_chart` is always the built-in.
//!
//! **Admission.** [`ToolCatalog`] is built from what each server listed. A tool is left out, and
//! a warning is logged (up to eight entries and one summary per listing) when its wire name is empty
//! or has a character outside the function-name charset `[A-Za-z0-9_-]`, when its prefixed name
//! is longer than [`TOOL_NAME_MAX_LEN`], or when the server listed the name twice.
//!
//! **Routing.** There is no route table: [`ToolCatalog::route`] looks the prefixed name up in the
//! snapshot and returns that server's handle and the wire name. Two servers advertising the same
//! wire name are two different tools.
//!
//! **Server states.** Every declared server is in every snapshot, [`ServerState::Ready`] (with
//! its tools and conventions) or [`ServerState::Unavailable`] (no tools). A tool of an unavailable
//! server is simply not in the catalog.
//!
//! **Publication.** The snapshot is published through a [`tokio::sync::watch`] channel whose
//! sender the fleet's supervisor owns ([`McpFleet`](crate::mcp_fleet::McpFleet)); every change of
//! a server's state or tool list publishes a new one. [`AppState`](crate::appstate::AppState)
//! holds the receiver. A request takes ONE snapshot (an `Arc`) at its start and hands it down, so
//! its authorization, prompt, tool array and routing all come from the same catalog even if a
//! newer one is published meanwhile.
//!
//! **Grant checks.** [`check_grants`] is the static half (config only, no network, the first
//! thing boot does). Grants meet what the servers advertised only through
//! [`ToolCatalog::missing`]: a granted tool that is not in a snapshot does not stop anything at
//! boot; the supervisor logs it (server and tool) whenever it publishes, and a request that needs
//! it is answered `upstream.source_unavailable`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use tokio::sync::watch;

use crate::config::{
    AppConfig, AuthzConfig, InsightGrants, ReportGrants, SsChatGrants, SsReportGrants,
};
use crate::mcp_client::{log_field, ListedTool, McpHandle};
use crate::mcp_topology::ServerName;

/// The longest model-facing tool name (the function-name limit of the chat-completions API).
pub const TOOL_NAME_MAX_LEN: usize = 64;

const REJECTION_WARNING_LIMIT: usize = 8;

/// What separates the server from the wire name in a model-facing name.
pub const PREFIX_SEPARATOR: &str = "__";

/// The code-backed sinks. Their names never contain [`PREFIX_SEPARATOR`]
/// (`builtin_names_never_contain_the_prefix_separator`), so no MCP tool can take one's place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinTool {
    /// The charter's chart sink.
    EmitChart,
    /// The report composer's sink.
    EmitReport,
    /// The 星星電力 report composer's sink.
    EmitSsReport,
}

impl BuiltinTool {
    /// Every built-in.
    pub const ALL: [BuiltinTool; 3] = [Self::EmitChart, Self::EmitReport, Self::EmitSsReport];

    /// The model-facing name.
    pub fn name(self) -> &'static str {
        match self {
            Self::EmitChart => "emit_chart",
            Self::EmitReport => "emit_report",
            Self::EmitSsReport => "emit_ss_report",
        }
    }

    /// The built-in called `name`, if any.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.name() == name)
    }
}

/// `{server}__{wire}`.
pub fn prefixed_name(server: &ServerName, wire: &str) -> String {
    format!("{server}{PREFIX_SEPARATOR}{wire}")
}

/// Split a model-facing name at its FIRST `__` into `(server, wire name)`; `None` when it has none.
pub fn split_prefixed(name: &str) -> Option<(&str, &str)> {
    name.split_once(PREFIX_SEPARATOR)
}

/// The function-name charset: ASCII letters, digits, `_` and `-`.
fn is_function_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// One admitted MCP tool.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolEntry {
    server: ServerName,
    wire_name: String,
    description: String,
    parameters: serde_json::Value,
}

impl McpToolEntry {
    /// The server that advertised it.
    pub fn server(&self) -> &ServerName {
        &self.server
    }

    /// The server's own name for it — only ever sent on the wire.
    pub fn wire_name(&self) -> &str {
        &self.wire_name
    }

    /// The server's description.
    pub fn description(&self) -> &str {
        &self.description
    }

    /// The tool's JSON-Schema input object.
    pub fn parameters(&self) -> &serde_json::Value {
        &self.parameters
    }
}

/// What a model-facing name resolves to: the two namespaces are disjoint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CatalogTool<'a> {
    /// A code-backed sink.
    Builtin(BuiltinTool),
    /// A tool of a connected MCP server.
    Mcp(&'a McpToolEntry),
}

/// Whether a server can be called in a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    /// Connected and listed: its admitted tools are in the catalog.
    Ready,
    /// Not connected, or its last `tools/list` failed, since this time. None of its tools is in
    /// the catalog; the supervisor keeps retrying.
    Unavailable {
        /// When it became unavailable (for a server never ready: when boot started).
        since: SystemTime,
    },
}

/// One declared server in the snapshot.
#[derive(Clone)]
pub struct CatalogServer {
    name: ServerName,
    state: ServerState,
    handle: Option<McpHandle>,
    conventions: Option<String>,
    tools: Vec<String>,
}

impl CatalogServer {
    /// The server's config name.
    pub fn name(&self) -> &ServerName {
        &self.name
    }

    /// Ready or unavailable.
    pub fn state(&self) -> ServerState {
        self.state
    }

    /// Whether it is [`ServerState::Ready`].
    pub fn is_ready(&self) -> bool {
        self.state == ServerState::Ready
    }

    /// The server's handshake instructions (its tool conventions), if it sent any; `None` while
    /// unavailable.
    pub fn conventions(&self) -> Option<&str> {
        self.conventions.as_deref()
    }

    /// Its admitted tools' model-facing names, in the order it listed them; empty while
    /// unavailable.
    pub fn tools(&self) -> &[String] {
        &self.tools
    }
}

impl fmt::Debug for CatalogServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatalogServer")
            .field("name", &self.name)
            .field("state", &self.state)
            .field("tools", &self.tools)
            .finish_non_exhaustive()
    }
}

/// What one server contributes to a catalog: its name, call handle, listed tools and handshake
/// instructions.
pub(crate) struct ServerListing {
    pub(crate) name: ServerName,
    pub(crate) handle: McpHandle,
    pub(crate) tools: Vec<ListedTool>,
    pub(crate) conventions: Option<String>,
}

/// One ready server after admission: built once per `tools/list`, so a rejected tool is logged
/// once per listing, not once per published snapshot.
#[derive(Clone)]
pub(crate) struct AdmittedServer {
    server: CatalogServer,
    tools: Vec<(String, McpToolEntry)>,
}

impl AdmittedServer {
    /// Admit tools with valid, unique names, keeping the first entry and bounding rejection logs.
    pub(crate) fn admit(listing: ServerListing) -> Self {
        let mut admitted = Vec::new();
        let mut entries: Vec<(String, McpToolEntry)> = Vec::new();
        let mut seen = HashSet::new();
        let mut rejected_count = 0;
        for tool in listing.tools {
            let rejected = if listing.name.as_str().len() + PREFIX_SEPARATOR.len() + tool.name.len()
                > TOOL_NAME_MAX_LEN
            {
                Some("the prefixed name is longer than 64 characters")
            } else if tool.name.is_empty() || !tool.name.chars().all(is_function_name_char) {
                Some("the name is empty or has a character outside [A-Za-z0-9_-]")
            } else if !seen.insert(tool.name.clone()) {
                Some("the server listed this name more than once")
            } else {
                None
            };
            if let Some(reason) = rejected {
                rejected_count += 1;
                if rejected_count <= REJECTION_WARNING_LIMIT {
                    // `?` quotes the escaped name, so nothing can pose as another field.
                    tracing::warn!(
                        server = %listing.name,
                        tool = ?log_field(&tool.name),
                        reason,
                        "MCP tool not admitted to the tool catalog"
                    );
                }
                continue;
            }
            let prefixed = prefixed_name(&listing.name, &tool.name);
            admitted.push(prefixed.clone());
            entries.push((
                prefixed,
                McpToolEntry {
                    server: listing.name.clone(),
                    wire_name: tool.name,
                    description: tool.description,
                    parameters: tool.parameters,
                },
            ));
        }
        if rejected_count > REJECTION_WARNING_LIMIT {
            tracing::warn!(
                server = %listing.name,
                suppressed = rejected_count - REJECTION_WARNING_LIMIT,
                "additional MCP tool admission warnings suppressed"
            );
        }
        Self {
            server: CatalogServer {
                name: listing.name,
                state: ServerState::Ready,
                handle: Some(listing.handle),
                conventions: listing.conventions,
                tools: admitted,
            },
            tools: entries,
        }
    }
}

/// A granted tool a snapshot does not have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingTool {
    /// The granted (model-facing) name — config text.
    pub name: String,
    /// The server its prefix names — config text.
    pub server: String,
    /// Why it is missing.
    pub cause: MissingCause,
}

/// Why a granted tool is missing from a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingCause {
    /// Its server is unavailable.
    ServerUnavailable,
    /// Its server is ready but did not advertise it.
    NotAdvertised,
}

impl MissingCause {
    /// A fixed phrase for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ServerUnavailable => "server unavailable",
            Self::NotAdvertised => "not advertised by its server",
        }
    }
}

/// The immutable snapshot (see the module docs).
#[derive(Clone, Debug)]
pub struct ToolCatalog {
    servers: BTreeMap<ServerName, CatalogServer>,
    tools: BTreeMap<String, McpToolEntry>,
}

/// The receiving end AppState holds; `borrow().clone()` is one snapshot.
pub type CatalogReceiver = watch::Receiver<Arc<ToolCatalog>>;

impl ToolCatalog {
    /// The snapshot of `listings`, every server ready (admission as in [`AdmittedServer::admit`]).
    #[cfg(test)]
    pub(crate) fn build(listings: Vec<ServerListing>) -> Self {
        Self::assemble(
            listings.into_iter().map(AdmittedServer::admit).collect(),
            Vec::new(),
        )
    }

    /// The snapshot of `ready` servers and `unavailable` ones.
    pub(crate) fn assemble(
        ready: Vec<AdmittedServer>,
        unavailable: Vec<(ServerName, SystemTime)>,
    ) -> Self {
        let mut servers = BTreeMap::new();
        let mut tools = BTreeMap::new();
        for admitted in ready {
            tools.extend(admitted.tools);
            servers.insert(admitted.server.name.clone(), admitted.server);
        }
        for (name, since) in unavailable {
            servers.insert(
                name.clone(),
                CatalogServer {
                    name,
                    state: ServerState::Unavailable { since },
                    handle: None,
                    conventions: None,
                    tools: Vec::new(),
                },
            );
        }
        Self { servers, tools }
    }

    /// What `name` is: a built-in, an admitted MCP tool, or nothing.
    pub fn lookup(&self, name: &str) -> Option<CatalogTool<'_>> {
        match BuiltinTool::from_name(name) {
            Some(builtin) => Some(CatalogTool::Builtin(builtin)),
            None => self.tools.get(name).map(CatalogTool::Mcp),
        }
    }

    /// The MCP tool called `name` (model-facing), if admitted.
    pub fn mcp_tool(&self, name: &str) -> Option<&McpToolEntry> {
        self.tools.get(name)
    }

    /// Where a call to `name` goes: its server's handle and the wire name to send.
    pub fn route(&self, name: &str) -> Option<(McpHandle, &str)> {
        let entry = self.tools.get(name)?;
        let handle = self.servers.get(&entry.server)?.handle.clone()?;
        Some((handle, entry.wire_name.as_str()))
    }

    /// Every admitted MCP tool's model-facing name, sorted.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// Every server, in name order.
    pub fn servers(&self) -> impl Iterator<Item = &CatalogServer> {
        self.servers.values()
    }

    /// The server called `name`, if declared.
    pub fn server(&self, name: &str) -> Option<&CatalogServer> {
        self.servers
            .values()
            .find(|server| server.name.as_str() == name)
    }

    /// The names among `granted` this snapshot cannot serve, de-duplicated, in first-seen order,
    /// each with its server and why. A built-in is never missing.
    pub fn missing<'a>(&self, granted: impl IntoIterator<Item = &'a String>) -> Vec<MissingTool> {
        let mut seen = BTreeSet::new();
        let mut missing = Vec::new();
        for name in granted {
            if self.lookup(name).is_some() || !seen.insert(name.as_str()) {
                continue;
            }
            let server = split_prefixed(name).map_or("", |(server, _)| server);
            let cause = match self.server(server) {
                Some(found) if found.is_ready() => MissingCause::NotAdvertised,
                _ => MissingCause::ServerUnavailable,
            };
            missing.push(MissingTool {
                name: name.clone(),
                server: server.to_string(),
                cause,
            });
        }
        missing
    }
}

/// Log what changed from `old` to `new`: each server whose state changed, and the admitted tool
/// names each server gained or lost. Every name is a config name or an admitted tool name
/// (`[A-Za-z0-9_-]`, see the module docs), so nothing here is raw upstream text.
pub(crate) fn log_changes(old: &ToolCatalog, new: &ToolCatalog) {
    for server in new.servers() {
        let before = old.server(server.name.as_str());
        let was_ready = before.is_some_and(CatalogServer::is_ready);
        if was_ready != server.is_ready() {
            if server.is_ready() {
                tracing::info!(server = %server.name, tools = server.tools.len(), "MCP server ready");
            } else {
                tracing::warn!(server = %server.name, "MCP server unavailable");
            }
        }
        let old_tools: BTreeSet<&String> = before
            .map(|before| before.tools.iter().collect())
            .unwrap_or_default();
        let new_tools: BTreeSet<&String> = server.tools.iter().collect();
        let added: Vec<&String> = new_tools.difference(&old_tools).copied().collect();
        let removed: Vec<&String> = old_tools.difference(&new_tools).copied().collect();
        if !added.is_empty() || !removed.is_empty() {
            tracing::info!(
                server = %server.name,
                added = ?added,
                removed = ?removed,
                "MCP tool catalog changed"
            );
        }
    }
}

/// Log every name of `granted` that `catalog` cannot serve, naming its server and why.
pub(crate) fn log_missing(catalog: &ToolCatalog, granted: &BTreeSet<String>) {
    for missing in catalog.missing(granted) {
        tracing::warn!(
            server = %missing.server,
            tool = %missing.name,
            cause = missing.cause.as_str(),
            "granted MCP tool unavailable; a request that needs it is answered \
             upstream.source_unavailable"
        );
    }
}

// ──── grant checks ────

/// A grant that cannot work. Names only config text (list, grant name, server name).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GrantError {
    /// A `[mcp.servers.<name>]` key is not a valid server name.
    #[error("config_error: [mcp.servers.{name}]: {reason}")]
    ServerName {
        /// The key as written.
        name: String,
        /// Why it is invalid.
        reason: String,
    },
    /// A grant uses a wildcard.
    #[error(
        "config_error: {list} names `{name}`: wildcards are not supported — list every tool by \
         its `<server>__<tool>` name"
    )]
    Wildcard {
        /// The grant list.
        list: String,
        /// The name as written.
        name: String,
    },
    /// A grant names neither a built-in nor a `<server>__<tool>` name.
    #[error(
        "config_error: {list} names `{name}`, which is neither a built-in tool (emit_chart, \
         emit_report, emit_ss_report) nor a `<server>__<tool>` name"
    )]
    Unprefixed {
        /// The grant list.
        list: String,
        /// The name as written.
        name: String,
    },
    /// A grant's prefix is not a declared server.
    #[error("config_error: {list} names `{name}`, but no [mcp.servers.{server}] is declared")]
    UndeclaredServer {
        /// The grant list.
        list: String,
        /// The name as written.
        name: String,
        /// Its prefix.
        server: String,
    },
    /// A fetcher grant that must not be empty is (`[ss_chat.grants]`, `[ss_report.grants]`).
    #[error(
        "config_error: {list} must not be empty; an empty grant boots a fetcher with no tools \
         that answers ungrounded"
    )]
    EmptyFetcher {
        /// The grant list.
        list: String,
    },
}

/// Every grant list in `config`, with the name it is reported under.
fn grant_lists(config: &AppConfig) -> Vec<(String, &[String])> {
    grant_lists_of(
        &config.insight_grants,
        &config.ss_chat_grants,
        &config.ss_report_grants,
        &config.report_grants,
        config.authz.as_ref(),
    )
}

/// [`grant_lists`] over the grant sections themselves (what `AppState` holds).
fn grant_lists_of<'a>(
    insight: &'a InsightGrants,
    ss_chat: &'a SsChatGrants,
    ss_report: &'a SsReportGrants,
    report: &'a ReportGrants,
    authz: Option<&'a AuthzConfig>,
) -> Vec<(String, &'a [String])> {
    let mut lists: Vec<(String, &[String])> = vec![
        ("[insight.grants].fetcher".into(), &insight.fetcher),
        ("[insight.grants].charter".into(), &insight.charter),
        ("[ss_chat.grants].fetcher".into(), &ss_chat.fetcher),
        ("[ss_chat.grants].charter".into(), &ss_chat.charter),
        ("[ss_report.grants].fetcher".into(), &ss_report.fetcher),
        ("[report.grants].fetcher".into(), &report.fetcher),
    ];
    if let Some(authz) = authz {
        for (code, tools) in &authz.permission_tools {
            lists.push((format!("[authz.permission_tools].\"{code}\""), tools));
        }
        for (intent, tools) in &authz.intent_tools {
            lists.push((format!("[authz.intent_tools].{intent}"), tools));
        }
    }
    lists
}

/// Every MCP tool name any grant list of `config` names (built-ins left out): what the supervisor
/// logs as missing and strict `/ready` requires.
pub fn granted_tools(config: &AppConfig) -> BTreeSet<String> {
    collect_granted(grant_lists(config))
}

/// [`granted_tools`] over the grant sections themselves.
pub fn granted_tools_of(
    insight: &InsightGrants,
    ss_chat: &SsChatGrants,
    ss_report: &SsReportGrants,
    report: &ReportGrants,
    authz: &AuthzConfig,
) -> BTreeSet<String> {
    collect_granted(grant_lists_of(
        insight,
        ss_chat,
        ss_report,
        report,
        Some(authz),
    ))
}

fn collect_granted(lists: Vec<(String, &[String])>) -> BTreeSet<String> {
    lists
        .into_iter()
        .flat_map(|(_, names)| names.iter())
        .filter(|name| BuiltinTool::from_name(name).is_none())
        .cloned()
        .collect()
}

/// The static grant check — config only, no network; boot runs it first. Each rule is a
/// [`GrantError`]:
///
/// - every `[mcp.servers]` key is a valid [`ServerName`];
/// - no grant name contains `*` (no wildcard of any kind);
/// - every grant name is a built-in or `<server>__<tool>`, and `<server>` is declared;
/// - `[ss_chat.grants].fetcher` and `[ss_report.grants].fetcher` are not empty.
///
/// # Errors
///
/// The first rule broken, in that order.
pub fn check_grants(config: &AppConfig) -> Result<(), GrantError> {
    for name in config.mcp.servers.keys() {
        ServerName::parse(name).map_err(|err| GrantError::ServerName {
            name: name.clone(),
            reason: err.to_string(),
        })?;
    }
    let declared: BTreeSet<&str> = config.mcp.servers.keys().map(String::as_str).collect();
    for (list, names) in grant_lists(config) {
        for name in names {
            if name.contains('*') {
                return Err(GrantError::Wildcard {
                    list,
                    name: name.clone(),
                });
            }
            if BuiltinTool::from_name(name).is_some() {
                continue;
            }
            let Some((server, _)) = split_prefixed(name) else {
                return Err(GrantError::Unprefixed {
                    list,
                    name: name.clone(),
                });
            };
            if !declared.contains(server) {
                return Err(GrantError::UndeclaredServer {
                    list,
                    name: name.clone(),
                    server: server.to_string(),
                });
            }
        }
    }
    for (list, grant) in [
        ("[ss_chat.grants].fetcher", &config.ss_chat_grants.fetcher),
        (
            "[ss_report.grants].fetcher",
            &config.ss_report_grants.fetcher,
        ),
    ] {
        if grant.is_empty() {
            return Err(GrantError::EmptyFetcher { list: list.into() });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
