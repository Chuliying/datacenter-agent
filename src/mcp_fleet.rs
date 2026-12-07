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

//! The crate's one implementation of "connect every declared MCP server, with a deadline, and
//! close them": [`McpFleet`]. The server binary and the eval CLI both start one (through
//! [`crate::boot::start_mcp`]).
//!
//! [`McpFleet::start`] runs every server's handshake and whole `tools/list` **concurrently** under
//! ONE overall deadline, `[mcp].tool_call_timeout_ms`, so the worst case is one server's time, not
//! the sum. Startup is all-or-nothing: the first server to fail, or the deadline, ends it with a
//! [`FleetError`] that names servers by their config name only (never a URL), after every session
//! that did open has been closed — each close bounded by the same value, so a server that hangs on
//! close cannot hang boot.
//!
//! What giving up leaves running: a server whose handshake is still in flight when start fails is
//! abandoned by dropping its future, and rmcp 3.12.1 does not end the handshake request its worker
//! awaits inline (see [`McpClient::open`](crate::mcp_client::McpClient)) — that worker and its
//! connection live until the server answers or the read timeout (call + 5 s) ends a silent one;
//! against a server that sends keep-alives, for ever. Here that is harmless: a failed start aborts
//! boot (and the eval run), and the process exits, which closes every socket. It stops being
//! harmless once start no longer aborts the process: a background retry (T08) must not abandon a
//! handshake per attempt without bounding what that leaves open (retry rate, a fresh HTTP client
//! per attempt that can be dropped, or a measured cap), and must test it.

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};

use crate::config::McpConfig;
use crate::mcp_client::{
    connect_log_detail, log_detail, ErrorRef, ListToolsError, ListedTool, McpClient, McpHandle,
};
use crate::mcp_topology::{BearerToken, ServerName, Topology};

/// One server the fleet connected: its name, its session, the tools it listed and its handshake
/// instructions.
pub struct ConnectedServer {
    name: ServerName,
    client: McpClient,
    tools: Vec<ListedTool>,
    instructions: Option<String>,
}

impl ConnectedServer {
    /// The server's config name.
    pub fn name(&self) -> &ServerName {
        &self.name
    }

    /// A call handle onto the server's session (the catalog routes through it).
    pub(crate) fn handle(&self) -> McpHandle {
        self.client.handle()
    }

    /// The tools the server listed at start, by its own names, unchecked (the
    /// [`ToolCatalog`](crate::tool_catalog::ToolCatalog) admits them).
    pub(crate) fn tools(&self) -> &[ListedTool] {
        &self.tools
    }

    /// The server's handshake `instructions`, if it sent any.
    pub fn instructions(&self) -> Option<&str> {
        self.instructions.as_deref()
    }
}

/// Every declared server, connected and listed.
pub struct McpFleet {
    servers: Vec<ConnectedServer>,
    close_bound: Duration,
}

/// Which step of a server's start failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FleetStage {
    /// The HTTP client or the MCP handshake.
    Connect,
    /// `tools/list`.
    ListTools,
}

impl FleetStage {
    fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::ListTools => "tools/list",
        }
    }
}

/// Why [`McpFleet::start`] failed. Names servers by config name only; the failure detail is in
/// the log under the error ref (see [`failure_detail`] for what it may contain).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetError {
    /// These servers had not finished their handshake and `tools/list` at the deadline.
    NotReady {
        /// The servers still pending, in name order.
        servers: Vec<ServerName>,
        /// The deadline.
        deadline: Duration,
    },
    /// A server failed before the deadline.
    Failed {
        /// The failing server.
        server: ServerName,
        /// The step that failed.
        stage: FleetStage,
        /// The ref of the log line holding the detail.
        ref_id: ErrorRef,
    },
}

impl fmt::Display for FleetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotReady { servers, deadline } => {
                let names: Vec<String> = servers.iter().map(|s| format!("`{s}`")).collect();
                write!(
                    f,
                    "mcp_error: MCP server {} not ready (handshake and tools/list) within {} ms",
                    names.join(", "),
                    deadline.as_millis()
                )
            }
            Self::Failed {
                server,
                stage,
                ref_id,
            } => write!(
                f,
                "mcp_error: MCP server `{server}` failed at {} (detail in the log under {ref_id})",
                stage.as_str()
            ),
        }
    }
}

impl std::error::Error for FleetError {}

/// Why one server's start failed.
enum StartFailure {
    /// The HTTP client or the handshake; the error is not logged yet.
    Connect(anyhow::Error),
    /// `tools/list`; already logged by `mcp_client` under its ref.
    ListTools(ListToolsError),
}

/// One server's start outcome: its listed tools and instructions, or why it failed.
type Started = Result<(Vec<ListedTool>, Option<String>), StartFailure>;

impl McpFleet {
    /// Connect every server of `topology` and list its tools, concurrently, under the one
    /// deadline `config.tool_call_timeout_ms`. Each server's handle has the same call timeout.
    ///
    /// # Errors
    ///
    /// [`FleetError`] when a server fails or the deadline passes; every session that opened is
    /// closed (each close bounded by the same value) before it returns.
    pub async fn start(topology: &Topology, config: &McpConfig) -> Result<Self, FleetError> {
        let specs = topology.servers();
        let entries = specs
            .iter()
            .map(|spec| (spec.name().clone(), spec.token().cloned()))
            .collect();
        Self::start_with(entries, config.tool_call_timeout(), |i| {
            let spec = &specs[i];
            McpClient::open(spec.endpoint(), spec.token(), config)
        })
        .await
    }

    /// [`start`](Self::start) over any `connect(i)` for the `i`-th entry — the seam the in-memory
    /// tests use. `deadline` is the overall start deadline and the bound of each close.
    pub(crate) async fn start_with<F, Fut>(
        entries: Vec<(ServerName, Option<BearerToken>)>,
        deadline: Duration,
        connect: F,
    ) -> Result<Self, FleetError>
    where
        F: Fn(usize) -> Fut,
        Fut: Future<Output = anyhow::Result<McpClient>>,
    {
        let deadline_at = tokio::time::Instant::now() + deadline;
        // A session that opened is parked here at once, so it is closed on failure even if its
        // `tools/list` is still in flight when start gives up.
        let sessions: Vec<Mutex<Option<McpClient>>> =
            entries.iter().map(|_| Mutex::new(None)).collect();
        let mut listed: Vec<Option<(Vec<ListedTool>, Option<String>)>> =
            entries.iter().map(|_| None).collect();
        let mut pending: BTreeSet<usize> = (0..entries.len()).collect();

        let failure = {
            let mut starts: FuturesUnordered<_> = (0..entries.len())
                .map(|i| {
                    let (connect, sessions) = (&connect, &sessions);
                    async move {
                        let started: Started = async {
                            let client = connect(i).await.map_err(StartFailure::Connect)?;
                            let handle = client.handle();
                            let instructions = client.server_instructions();
                            *lock(&sessions[i]) = Some(client);
                            let tools = handle
                                .list_tools_unbounded()
                                .await
                                .map_err(StartFailure::ListTools)?;
                            Ok((tools, instructions))
                        }
                        .await;
                        (i, started)
                    }
                })
                .collect();
            loop {
                match tokio::time::timeout_at(deadline_at, starts.next()).await {
                    Ok(None) => break None,
                    Ok(Some((i, Ok(started)))) => {
                        pending.remove(&i);
                        listed[i] = Some(started);
                    }
                    Ok(Some((i, Err(StartFailure::Connect(err))))) => {
                        let (server, token) = &entries[i];
                        let detail = connect_log_detail(&err);
                        break Some(log_failure(
                            server,
                            FleetStage::Connect,
                            ErrorRef::generate(),
                            &failure_detail(&detail, token.as_ref()),
                        ));
                    }
                    Ok(Some((i, Err(StartFailure::ListTools(err))))) => {
                        let (server, token) = &entries[i];
                        break Some(log_failure(
                            server,
                            FleetStage::ListTools,
                            err.ref_id().clone(),
                            &failure_detail(err.detail(), token.as_ref()),
                        ));
                    }
                    Err(_elapsed) => {
                        break Some(FleetError::NotReady {
                            servers: pending.iter().map(|&i| entries[i].0.clone()).collect(),
                            deadline,
                        })
                    }
                }
            }
            // Leaving this block drops every start still in flight (an abandoned handshake: see
            // the module docs).
        };

        let opened = entries.into_iter().zip(sessions).zip(listed).filter_map(
            |(((name, _), session), listed)| {
                let client = session.into_inner().unwrap_or_else(|e| e.into_inner())?;
                Some((name, client, listed))
            },
        );
        if let Some(err) = failure {
            let opened = opened.map(|(name, client, _)| (name, client)).collect();
            close_all(opened, deadline).await;
            return Err(err);
        }
        let servers = opened
            .map(|(name, client, listed)| {
                let (tools, instructions) = listed.expect("every start finished without failure");
                tracing::info!(server = %name, tools = tools.len(), "MCP server ready");
                ConnectedServer {
                    name,
                    client,
                    tools,
                    instructions,
                }
            })
            .collect();
        Ok(Self {
            servers,
            close_bound: deadline,
        })
    }

    /// Every server, in name order.
    pub fn servers(&self) -> &[ConnectedServer] {
        &self.servers
    }

    /// Close every session concurrently, each bounded by the call timeout. Failures are logged by
    /// server name; nothing is returned because nothing can be done about them.
    pub async fn shutdown(self) {
        let sessions = self
            .servers
            .into_iter()
            .map(|server| (server.name, server.client))
            .collect();
        close_all(sessions, self.close_bound).await;
    }
}

/// Close `sessions` concurrently, each given up after `bound`.
async fn close_all(sessions: Vec<(ServerName, McpClient)>, bound: Duration) {
    futures::future::join_all(sessions.into_iter().map(|(name, client)| async move {
        match tokio::time::timeout(bound, client.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => log_close_failure(&name, &err),
            Err(_) => tracing::warn!(
                server = %name,
                bound_ms = bound.as_millis() as u64,
                "MCP session close did not finish in time; abandoned"
            ),
        }
    }))
    .await;
}

/// Log a failed close. rmcp's `cancel` fails only on a join error of its own task, but the chain
/// is still escaped and bounded like every other logged detail.
fn log_close_failure(server: &ServerName, err: &anyhow::Error) {
    tracing::warn!(
        server = %server,
        detail = %log_detail(&format!("{err:#}")),
        "MCP session close failed"
    );
}

/// What a start failure logs. Two layers: `detail` is already built through the allow-list a
/// `tools/call` failure uses ([`connect_log_detail`], or the `tools/list` error's own detail), so
/// no text the server wrote is in it — no echoed path, query or header, and none of rmcp's or
/// reqwest's type names; then the server's own token, raw or percent-encoded, is replaced in
/// case anything left carries it. [`log_detail`] (at the log line) redacts `scheme://…` URLs and
/// escapes control characters. Not covered: a token that only part of is present (a cut
/// preview) — which is why the allow-list, not this replace, is what keeps server text out.
fn failure_detail(detail: &str, token: Option<&BearerToken>) -> String {
    let Some(token) = token else {
        return detail.to_string();
    };
    let raw = token.expose_secret();
    let encoded = percent_encode(raw);
    detail
        .replace(raw, "[redacted-token]")
        .replace(&encoded, "[redacted-token]")
}

/// `text` with every byte outside RFC 3986's unreserved set percent-encoded (uppercase hex).
fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Log a server's start failure once, under `ref_id`, and return the error naming it.
fn log_failure(
    server: &ServerName,
    stage: FleetStage,
    ref_id: ErrorRef,
    detail: &str,
) -> FleetError {
    tracing::error!(
        server = %server,
        stage = stage.as_str(),
        error_ref = %ref_id,
        detail = %log_detail(detail),
        "MCP server failed to start"
    );
    FleetError::Failed {
        server: server.clone(),
        stage,
        ref_id,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests;
