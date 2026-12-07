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
//! a warning is logged naming the server and the (escaped) wire name, when its wire name is empty
//! or has a character outside the function-name charset `[A-Za-z0-9_-]`, when its prefixed name
//! is longer than [`TOOL_NAME_MAX_LEN`], or when the server listed the name twice.
//!
//! **Routing.** There is no route table: [`ToolCatalog::route`] looks the prefixed name up in the
//! snapshot and returns that server's handle and the wire name. Two servers advertising the same
//! wire name are two different tools.
//!
//! **Publication.** The snapshot is published through a [`tokio::sync::watch`] channel
//! ([`ToolCatalog::publish`]); [`AppState`](crate::appstate::AppState) holds the receiver. A request
//! takes ONE snapshot (an `Arc`) at its start and hands it down, so its prompt, tool array,
//! authorization and routing all come from the same catalog even if a newer one is published
//! meanwhile.
//!
//! **Grant checks.** [`check_grants`] is the static half (config only, no network, the first
//! thing boot does); [`check_grants_advertised`] is the one place that compares grants with what
//! the connected servers advertised.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use tokio::sync::watch;

use crate::config::AppConfig;
use crate::mcp_client::{log_field, ListedTool, McpHandle};
use crate::mcp_fleet::McpFleet;
use crate::mcp_topology::ServerName;

/// The longest model-facing tool name (the function-name limit of the chat-completions API).
pub const TOOL_NAME_MAX_LEN: usize = 64;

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

/// One connected server in the snapshot.
#[derive(Clone)]
pub struct CatalogServer {
    name: ServerName,
    handle: McpHandle,
    conventions: Option<String>,
    tools: Vec<String>,
}

impl CatalogServer {
    /// The server's config name.
    pub fn name(&self) -> &ServerName {
        &self.name
    }

    /// The server's handshake instructions (its tool conventions), if it sent any.
    pub fn conventions(&self) -> Option<&str> {
        self.conventions.as_deref()
    }

    /// Its admitted tools' model-facing names, in the order it listed them.
    pub fn tools(&self) -> &[String] {
        &self.tools
    }
}

impl fmt::Debug for CatalogServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatalogServer")
            .field("name", &self.name)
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

/// The immutable snapshot (see the module docs).
#[derive(Clone, Debug)]
pub struct ToolCatalog {
    servers: BTreeMap<ServerName, CatalogServer>,
    tools: BTreeMap<String, McpToolEntry>,
}

/// The receiving end AppState holds; `borrow().clone()` is one snapshot.
pub type CatalogReceiver = watch::Receiver<Arc<ToolCatalog>>;

impl ToolCatalog {
    /// Build the snapshot from each server's listing, admitting every tool whose name passes (see
    /// the module docs) and logging every one that does not.
    pub(crate) fn build(listings: Vec<ServerListing>) -> Self {
        let mut servers = BTreeMap::new();
        let mut tools = BTreeMap::new();
        for listing in listings {
            let mut admitted = Vec::new();
            for tool in listing.tools {
                let prefixed = prefixed_name(&listing.name, &tool.name);
                let rejected =
                    if tool.name.is_empty() || !tool.name.chars().all(is_function_name_char) {
                        Some("the name is empty or has a character outside [A-Za-z0-9_-]")
                    } else if prefixed.len() > TOOL_NAME_MAX_LEN {
                        Some("the prefixed name is longer than 64 characters")
                    } else if tools.contains_key(&prefixed) {
                        Some("the server listed this name more than once")
                    } else {
                        None
                    };
                if let Some(reason) = rejected {
                    // `?` quotes the escaped name, so nothing in it can pose as another field.
                    tracing::warn!(
                        server = %listing.name,
                        tool = ?log_field(&tool.name),
                        reason,
                        "MCP tool not admitted to the tool catalog"
                    );
                    continue;
                }
                admitted.push(prefixed.clone());
                tools.insert(
                    prefixed,
                    McpToolEntry {
                        server: listing.name.clone(),
                        wire_name: tool.name,
                        description: tool.description,
                        parameters: tool.parameters,
                    },
                );
            }
            servers.insert(
                listing.name.clone(),
                CatalogServer {
                    name: listing.name,
                    handle: listing.handle,
                    conventions: listing.conventions,
                    tools: admitted,
                },
            );
        }
        Self { servers, tools }
    }

    /// The snapshot of every server `fleet` connected.
    pub fn from_fleet(fleet: &McpFleet) -> Self {
        Self::build(
            fleet
                .servers()
                .iter()
                .map(|server| ServerListing {
                    name: server.name().clone(),
                    handle: server.handle(),
                    tools: server.tools().to_vec(),
                    conventions: server.instructions().map(str::to_string),
                })
                .collect(),
        )
    }

    /// Publish this snapshot: the sender is what replaces it later (T08), the receiver is what
    /// [`AppState`](crate::appstate::AppState) holds.
    pub fn publish(self) -> (watch::Sender<Arc<ToolCatalog>>, CatalogReceiver) {
        watch::channel(Arc::new(self))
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
        let server = self.servers.get(&entry.server)?;
        Some((server.handle.clone(), entry.wire_name.as_str()))
    }

    /// Every admitted MCP tool's model-facing name, sorted.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// Every server, in name order.
    pub fn servers(&self) -> impl Iterator<Item = &CatalogServer> {
        self.servers.values()
    }

    /// Every server's non-blank conventions, in server-name order, joined by a blank line —
    /// `None` when no server sent any. With one server this is its instructions unchanged.
    /// (T07 replaces this with a per-stage rendering.)
    pub fn conventions_text(&self) -> Option<String> {
        let parts: Vec<&str> = self
            .servers
            .values()
            .filter_map(|server| server.conventions())
            .filter(|text| !text.trim().is_empty())
            .collect();
        (!parts.is_empty()).then(|| parts.join("\n\n"))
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
    /// The `/ss-chat` fetcher grant is empty.
    #[error(
        "config_error: [ss_chat.grants].fetcher must not be empty; an empty grant boots a \
         fetcher with no tools that answers ungrounded"
    )]
    EmptySsChatFetcher,
    /// A granted tool its (connected) server did not advertise.
    #[error(
        "config_error: {list} grants `{name}`, but MCP server `{server}` did not advertise a tool \
         by that name"
    )]
    NotAdvertised {
        /// The grant list.
        list: String,
        /// The granted name.
        name: String,
        /// The server it names.
        server: String,
    },
}

/// Every grant list in `config`, with the name it is reported under.
fn grant_lists(config: &AppConfig) -> Vec<(String, &[String])> {
    let mut lists: Vec<(String, &[String])> = vec![
        (
            "[insight.grants].fetcher".into(),
            &config.insight_grants.fetcher,
        ),
        (
            "[insight.grants].charter".into(),
            &config.insight_grants.charter,
        ),
        (
            "[ss_chat.grants].fetcher".into(),
            &config.ss_chat_grants.fetcher,
        ),
        (
            "[ss_chat.grants].charter".into(),
            &config.ss_chat_grants.charter,
        ),
        (
            "[ss_report.grants].fetcher".into(),
            &config.ss_report_grants.fetcher,
        ),
        (
            "[report.grants].fetcher".into(),
            &config.report_grants.fetcher,
        ),
    ];
    if let Some(authz) = &config.authz {
        for (code, tools) in &authz.permission_tools {
            lists.push((format!("[authz.permission_tools].\"{code}\""), tools));
        }
        for (intent, tools) in &authz.intent_tools {
            lists.push((format!("[authz.intent_tools].{intent}"), tools));
        }
    }
    lists
}

/// The static grant check — config only, no network; boot runs it first. Each rule is a
/// [`GrantError`]:
///
/// - every `[mcp.servers]` key is a valid [`ServerName`];
/// - no grant name contains `*` (no wildcard of any kind);
/// - every grant name is a built-in or `<server>__<tool>`, and `<server>` is declared;
/// - `[ss_chat.grants].fetcher` is not empty.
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
    if config.ss_chat_grants.fetcher.is_empty() {
        return Err(GrantError::EmptySsChatFetcher);
    }
    Ok(())
}

/// The one place grants meet what the servers advertised: every non-built-in grant name must be
/// an admitted tool of `catalog`. Until T08 a miss aborts boot.
///
/// # Errors
///
/// [`GrantError::NotAdvertised`] for the first miss, naming the list, the tool and its server.
pub fn check_grants_advertised(
    config: &AppConfig,
    catalog: &ToolCatalog,
) -> Result<(), GrantError> {
    for (list, names) in grant_lists(config) {
        for name in names {
            if catalog.lookup(name).is_none() {
                let server = split_prefixed(name).map_or("", |(server, _)| server);
                return Err(GrantError::NotAdvertised {
                    list,
                    name: name.clone(),
                    server: server.to_string(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
