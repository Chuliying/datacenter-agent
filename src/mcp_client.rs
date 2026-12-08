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

//! The rmcp **client** side of the agent.
//!
//! ## Friendly note
//!
//! [`McpClient`] connects to one MCP server over HTTP and performs the MCP handshake; the
//! [`McpFleet`](crate::mcp_fleet::McpFleet) opens one per declared server.
//!
//! During the handshake the server may send its instructions (tool conventions), which reach
//! the LLM through the [`ToolCatalog`](crate::tool_catalog::ToolCatalog).
//!
//! Each server's [`McpHandle`] lives in the tool catalog, which every request reads once; a
//! tool call reaches its server through [`ToolCatalog::route`](crate::tool_catalog::ToolCatalog::route).
//!
//! ## The tool-call error boundary
//!
//! [`McpHandle::call_tool_text`] fails with a [`ToolCallError`], never with an rmcp or `anyhow`
//! error. rmcp's error text carries the endpoint URL (reqwest appends ` for url (…)`) and Rust type
//! paths, and it is only ever seen inside this module: one private classification function reduces
//! it to a closed [`ToolFailureKind`] plus an [`ErrorRef`], logs the full chain once (`scheme://…`
//! text redacted, control characters escaped, length capped) together with that ref, and drops
//! it. The one piece of upstream text that survives is a JSON-RPC error's `message`, sanitised,
//! as an [`UpstreamMessage`] that only [`ToolCallError::model_text`] renders.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use crate::config::McpConfig;
use crate::mcp_topology::{BearerToken, Endpoint};
use anyhow::{Context, Result};
use rmcp::{
    model::{
        CallToolRequestParams, CallToolResult, PaginatedRequestParams, ProtocolVersion,
        DEFAULT_LIST_ALL_MAX_PAGES,
    },
    service::{ClientCacheConfig, ClientLifecycleMode, NotificationContext, RunningService},
    transport::{
        streamable_http_client::{StreamableHttpClientTransportConfig, StreamableHttpError},
        StreamableHttpClientTransport,
    },
    ClientHandler, ClientServiceExt, Peer, RoleClient, ServiceError,
};

/// One tool a server listed, under the server's own (wire) name. Nothing about it is checked
/// yet: the [`ToolCatalog`](crate::tool_catalog::ToolCatalog) decides whether it is admitted.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedTool {
    /// The server's own name for the tool — upstream text, unchecked.
    pub name: String,
    /// The server's description (empty when it sent none).
    pub description: String,
    /// The tool's JSON-Schema input object.
    pub parameters: serde_json::Value,
}

/// A failed `tools/list`: the same closed [`ToolFailureKind`] as a `tools/call` failure, an
/// [`ErrorRef`] for the one log line the caller writes about it, and that line's detail — built
/// through the same allow-list as a `tools/call` failure's ([`log_detail_of`]), not yet escaped.
/// Neither `Display` (an operator-facing boot error) nor `Debug` shows the detail.
#[derive(Clone, PartialEq, Eq)]
pub struct ListToolsError {
    kind: ToolFailureKind,
    ref_id: ErrorRef,
    detail: String,
}

impl fmt::Debug for ListToolsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListToolsError")
            .field("kind", &self.kind)
            .field("ref_id", &self.ref_id)
            .finish_non_exhaustive()
    }
}

impl ListToolsError {
    /// Why the listing failed.
    pub fn kind(&self) -> ToolFailureKind {
        self.kind
    }

    /// The id the caller logs the detail under.
    pub fn ref_id(&self) -> &ErrorRef {
        &self.ref_id
    }

    /// Allow-listed detail, which can retain JSON-RPC message and data. The caller
    /// passes it through [`log_detail`] before logging.
    pub(crate) fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for ListToolsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "tools/list failed ({:?}; detail in the log under {})",
            self.kind, self.ref_id
        )
    }
}

impl std::error::Error for ListToolsError {}

/// The most characters of an upstream JSON-RPC error `message` that reach the model.
pub const UPSTREAM_MESSAGE_MAX_CHARS: usize = 500;

/// Asks one server's supervisor ([`McpFleet`](crate::mcp_fleet::McpFleet)) to probe it — re-list
/// its tools now instead of at the next periodic refresh. Shared by every session of that server
/// (each connect attempt gets a clone), so a request survives a reconnect.
///
/// Two kinds of request, coalesced differently:
///
/// - a **failure nudge** ([`McpHandle::call_tool_text`] failing as
///   [`ToolFailureKind::Unreachable`] or [`ToolFailureKind::SessionLost`]) is dropped while a
///   probe is already requested or running, and also when a probe has *finished* since the failed
///   call started — that probe already saw the state the call failed on. So any number of calls
///   failing together trigger exactly one probe;
/// - a **list change** (`notifications/tools/list_changed`) is never dropped: one that arrives
///   during a probe causes one more probe after it, since that probe may have listed before the
///   change.
#[derive(Clone, Default)]
pub struct ProbeSignal(Arc<ProbeState>);

#[derive(Default)]
struct ProbeState {
    /// A probe is requested or running; cleared when it finishes.
    pending: AtomicBool,
    /// A list change arrived since the last probe started.
    relist: AtomicBool,
    /// How many probes have finished.
    generation: AtomicU64,
    wake: tokio::sync::Notify,
}

impl ProbeSignal {
    /// The number of probes finished so far — what a call records when it starts.
    pub(crate) fn generation(&self) -> u64 {
        self.0.generation.load(Ordering::Acquire)
    }

    /// A call that started at `generation` failed on the connection or the session: request a
    /// probe unless one is pending, running, or finished after the call started.
    pub(crate) fn nudge(&self, generation: u64) {
        if self.generation() != generation {
            return;
        }
        if !self.0.pending.swap(true, Ordering::AcqRel) {
            self.0.wake.notify_one();
        }
    }

    /// The server's tool list changed: request a probe, even if one is running.
    pub(crate) fn list_changed(&self) {
        // `SeqCst`, paired with `finish`: see there.
        self.0.relist.store(true, Ordering::SeqCst);
        self.0.pending.store(true, Ordering::SeqCst);
        self.0.wake.notify_one();
    }

    /// Wait until a probe is requested. Cancel-safe.
    pub(crate) async fn requested(&self) {
        loop {
            if self.0.pending.load(Ordering::Acquire) {
                return;
            }
            self.0.wake.notified().await;
        }
    }

    /// A probe starts now: a list change that arrives from here on asks for another one.
    pub(crate) fn begin(&self) {
        self.0.pending.store(true, Ordering::Release);
        self.0.relist.store(false, Ordering::Release);
    }

    /// The probe that [`begin`](Self::begin) started has finished.
    ///
    /// Clear `pending` (1), count the probe (2), then re-check `relist` (3) and request another
    /// probe if a list change arrived since `begin`. Every interleaving:
    ///
    /// - `list_changed` (store `relist`, then `pending`, all four stores/loads `SeqCst`): if (3)
    ///   reads `relist` false, that store comes after (3), so its `pending` store comes after (1)
    ///   and `pending` ends true; otherwise (3) sets it. A change is never lost. (Storing the
    ///   value of a `relist` read made *before* the clear, as this did, let a change landing in
    ///   between be overwritten with `false` until the next refresh.)
    /// - `nudge` from a call that started before (2): dropped if it reads the generation after (2)
    ///   or swaps `pending` before (1); if it swaps after (1) it requests one more probe or
    ///   coalesces into the one (3) requested — at most one extra, never a loss. From a call that
    ///   started after (2): its swap comes after (1) (it read the generation (2) wrote), so it
    ///   requests a probe or coalesces likewise.
    /// - `requested` / `begin` run on the supervisor that calls this, so neither overlaps it; the
    ///   supervisor reads `pending` before waiting, so (3) needs no wake-up.
    ///
    /// No endless re-probing: (3) requests a probe only if `relist` is set, which only
    /// `list_changed` sets and `begin` clears — each extra probe needs a change after its `begin`.
    pub(crate) fn finish(&self) {
        self.0.pending.store(false, Ordering::SeqCst);
        self.0.generation.fetch_add(1, Ordering::AcqRel);
        if self.0.relist.load(Ordering::SeqCst) {
            self.0.pending.store(true, Ordering::SeqCst);
        }
    }
}

/// The client half's handler: rmcp's do-nothing handler, except that
/// `notifications/tools/list_changed` asks the server's supervisor to re-list
/// ([`ProbeSignal::list_changed`]).
#[derive(Clone, Default)]
pub(crate) struct ClientEvents {
    probe: ProbeSignal,
}

impl ClientEvents {
    /// The handler of a session of the server `probe` belongs to.
    pub(crate) fn new(probe: ProbeSignal) -> Self {
        Self { probe }
    }
}

impl ClientHandler for ClientEvents {
    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        tracing::debug!("MCP server announced a tool list change");
        self.probe.list_changed();
        std::future::ready(())
    }
}

/// Owns the running MCP connection.
pub struct McpClient {
    service: RunningService<RoleClient, ClientEvents>,
    tool_call_timeout: Duration,
    probe: ProbeSignal,
}

/// Cloneable call handle, wrapping an rmcp [`Peer`].
#[derive(Clone)]
pub struct McpHandle {
    peer: Peer<RoleClient>,
    tool_call_timeout: Duration,
    probe: ProbeSignal,
}

impl McpClient {
    /// Connect to a MCP server over HTTP, with no bearer token.
    ///
    /// `config` is the `[mcp]` policy; it is required so no caller can end up with the default
    /// timeout by forgetting to pass the configured one. The whole handshake is given up after
    /// `config.tool_call_timeout_ms`, and every `tools/call` through a [`handle`](Self::handle)
    /// fails as [`ToolFailureKind::Timeout`] after it.
    ///
    /// Boot does not use this: [`McpFleet`](crate::mcp_fleet::McpFleet) connects every declared
    /// server under one deadline of its own. This is for this crate's tests, which hold one URL.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the handshake fails or does not finish within the call timeout. The
    /// error text carries no URL.
    #[cfg(test)]
    pub(crate) async fn connect_http(url: &str, config: &McpConfig) -> Result<Self> {
        let timeout = config.tool_call_timeout();
        let endpoint = Endpoint::new(url);
        let open = Self::open(&endpoint, None, config, ProbeSignal::default());
        match tokio::time::timeout(timeout, open).await {
            Ok(client) => client,
            Err(_) => anyhow::bail!(
                "MCP initialize handshake did not finish within {} ms",
                timeout.as_millis()
            ),
        }
    }

    /// Connect to `endpoint`, sending `token` (if any) as `Authorization: Bearer …` on every
    /// request to it, and run the handshake — **unbounded**: the caller bounds it
    /// ([`connect_http`](Self::connect_http)), or, as the fleet does, never gives up on it (see
    /// below). `probe` is the server's [`ProbeSignal`]: the session's list-change notifications
    /// and its handles' connection failures go to it.
    ///
    /// The token goes only to `endpoint`'s origin: the HTTP client follows same-origin `307`/`308`
    /// redirects only ([`same_origin_redirect_policy`]), so no request carrying it leaves for
    /// another origin. reqwest marks the header sensitive.
    ///
    /// What giving up on the handshake (dropping this future) does NOT do (rmcp 3.12.1,
    /// `transport/`; the one place this is written down — the docs and tests point here): it does
    /// not end the two handshake requests the worker awaits inline. Dropping the half-built
    /// service drops the `WorkerTransport`, whose drop guard cancels the worker's token
    /// (`worker.rs` 264); the worker task itself is spawned (229) and its `JoinHandle` (262) is
    /// dropped, not aborted, so it runs on. A request the main loop tracks (`posts`/`control_posts`,
    /// e.g. `notifications/initialized`) IS ended: each POST watches a child of that token
    /// (`streamable_http_client.rs` 787–793) and so does the loop (1529), which then exits through
    /// the session cleanup (1987–2005). But these two awaits do not watch it:
    /// - `server/discover` never answered: the startup phase awaits the first response inline
    ///   (`streamable_http_client.rs` 1267–1290);
    /// - `server/discover` rejected, then `initialize` never answered: the fallback branch of
    ///   the main loop awaits it inline inside the `StartPost` handler (1647–1718), so the
    ///   loop's `transport_task_ct.cancelled()` arm (1529) is not polled.
    ///
    /// So the worker and its connection live until that response ends: at the read timeout
    /// (call + 5 s) for a silent server, never for one that sends keep-alives
    /// (`mcp_error_taint::a_handshake_the_server_never_answers_ends_at_the_call_timeout`).
    /// If such a late fallback `initialize` answer does arrive, the server's session is never
    /// deleted: `send_to_handler(..).await?` (1718) fails with the handler gone and returns
    /// from `run` before the session cleanup (1987–2005). Every caller today exits the process
    /// when a handshake is given up ([`connect_http`](Self::connect_http)'s tests), which closes
    /// everything; a caller that retries handshakes must not rely on giving up to free anything.
    /// The fleet does not give up: it runs each attempt to its end and starts no other one for
    /// that server meanwhile ([`McpFleet`](crate::mcp_fleet::McpFleet)).
    pub(crate) async fn open(
        endpoint: &Endpoint,
        token: Option<&BearerToken>,
        config: &McpConfig,
        probe: ProbeSignal,
    ) -> Result<Self> {
        let mut transport_config = transport_config(endpoint.expose_url());
        if let Some(token) = token {
            transport_config = transport_config.auth_header(token.expose_secret());
        }
        let transport =
            StreamableHttpClientTransport::with_client(http_client(config)?, transport_config);

        // `ClientEvents` services no server-initiated request; it only turns a tool-list change
        // into a probe. The lifecycle runs the handshake: `server/discover` first, the legacy
        // `initialize` handshake when the server is older than `2026-07-28`.
        let service = ClientEvents::new(probe.clone())
            .serve_with_lifecycle(transport, lifecycle())
            .await
            .context("MCP initialize handshake failed")?;

        // Only logs a subset of fiends, avoid display full instruction.
        let (server, version) = service
            .peer()
            .peer_info()
            .and_then(|info| {
                info.server_info
                    .as_ref()
                    .map(|server| (server.name.clone(), server.version.clone()))
            })
            .unwrap_or_else(|| ("unknown".into(), "unknown".into()));
        // The origin only: the path and query of an MCP endpoint may carry a credential.
        let endpoint = endpoint_origin(endpoint.expose_url());
        // The upstream wrote `server` and `version`: escaped and bounded, quoted by `?`, so neither
        // can start a line or pose as another field.
        tracing::info!(
            %endpoint,
            server = ?log_field(&server),
            version = ?log_field(&version),
            "registered as MCP client"
        );
        Ok(Self::from_service(service, config, probe).await)
    }

    /// Wrap a connected service. rmcp 3.12.1's client caches `tools/list` answers and, by default,
    /// serves an expired one when a re-fetch fails on the transport (`ClientCacheConfig`'s
    /// `serve_stale_on_error`): a probe of a server that went away would then "succeed" with the
    /// old list. The cache is turned off, so every `tools/list` asks the server.
    async fn from_service(
        service: RunningService<RoleClient, ClientEvents>,
        config: &McpConfig,
        probe: ProbeSignal,
    ) -> Self {
        service
            .peer()
            .set_response_cache_config(ClientCacheConfig::disabled())
            .await;
        Self {
            service,
            tool_call_timeout: config.tool_call_timeout(),
            probe,
        }
    }

    /// Wrap a service a test connected over an in-memory transport, with `config`'s call timeout;
    /// `probe` must be the signal the service's [`ClientEvents`] holds.
    #[cfg(test)]
    pub(crate) async fn from_service_for_tests(
        service: RunningService<RoleClient, ClientEvents>,
        config: &McpConfig,
        probe: ProbeSignal,
    ) -> Self {
        Self::from_service(service, config, probe).await
    }

    /// A cloneable handle for issuing tool calls. Crate-private: outside the crate a server is
    /// reached through the [`ToolCatalog`](crate::tool_catalog::ToolCatalog), which routes by the
    /// model-facing name.
    pub(crate) fn handle(&self) -> McpHandle {
        McpHandle {
            peer: self.service.peer().clone(),
            tool_call_timeout: self.tool_call_timeout,
            probe: self.probe.clone(),
        }
    }

    /// The server's handshake `instructions` block, if any.
    ///
    /// These carry information that the LLM should see once up front,
    /// so LLM doesn't have to guess how to use the tools.
    pub fn server_instructions(&self) -> Option<String> {
        self.service
            .peer()
            .peer_info()
            .and_then(|info| info.instructions.clone())
    }

    /// Gracefully cancel the connection.
    ///
    /// # Errors
    ///
    /// Returns `Err` if cancelling the underlying rmcp service fails.
    pub async fn shutdown(self) -> Result<()> {
        self.service
            .cancel()
            .await
            .context("cancelling the MCP service")?;
        Ok(())
    }
}

/// How much longer than one `tools/call` may take a read on an MCP connection may wait for its
/// next bytes (see [`http_client`]).
pub(crate) const READ_TIMEOUT_MARGIN: Duration = Duration::from_secs(5);

/// The HTTP client of the MCP transport. rmcp's own (`StreamableHttpClientTransport::from_config`)
/// has no time bound at all. `tools/call`, the handshake and `tools/list` are bounded by the call
/// timeout above this layer, the session `DELETE` at `shutdown` by rmcp's own 5 s; this client
/// adds one bound of its own:
///
/// - `read_timeout` = `[mcp].tool_call_timeout_ms` + [`READ_TIMEOUT_MARGIN`]. In reqwest 0.13 it
///   bounds the wait from `send()` to the response headers — its timer is created in
///   `execute_request` and polled ahead of the in-flight hyper future, so it covers the connect
///   too (`async_impl/client.rs` 2661–2665, 3082–3088) — and then each wait for the next body
///   bytes (it restarts after every read; `async_impl/client.rs` `PendingRequest::poll`,
///   `async_impl/body.rs` `ReadTimeoutBody`). Being longer than the call timeout, it never ends a
///   request we still wait for. What it is for: a stream on which the server sends nothing — the
///   standalone notification stream is then cut and reopened; a reconnect of that stream stuck in
///   a connect that never completes; and a connection a server holds without sending a byte after
///   its caller has gone. It cannot end a stream that receives
///   keep-alives (the real server sends one every 15 s on every stream), and it fires only while
///   the body is being read: rmcp stops reading a request stream once the call is cancelled, so
///   it does not close that one (see `mcp-client.md`, 卡住的呼叫).
/// - No total `timeout`: it would cut a healthy stream (the standalone notification stream lives
///   as long as the session).
/// - No `connect_timeout`: every connect it could end is already ended by the call timeout (a
///   request we wait for) or by the read timeout (anything else, the stream reconnects included).
///
/// rmcp's own client settings are kept on purpose (rmcp 3.12.1
/// `transport/common/reqwest/streamable_http_client.rs` 584–631): no idle pooled connections
/// (`pool_max_idle_per_host(0)`), and only same-origin `307`/`308` redirects followed, at most 10
/// — a `301`–`303` would turn the POST into a bodyless GET, and a cross-origin redirect would
/// replay the session id elsewhere ([`same_origin_redirect_policy`]).
fn http_client(config: &McpConfig) -> Result<reqwest::Client> {
    let call = config.tool_call_timeout();
    reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(same_origin_redirect_policy())
        .read_timeout(call + READ_TIMEOUT_MARGIN)
        .build()
        .context("building the MCP HTTP client")
}

/// rmcp 3.12.1's `same_origin_redirect_policy` (private there), without its `debug` line: only a
/// same-origin `307` or `308` is followed (they keep the method and body), at most 10 times; any
/// other redirect is returned to rmcp as the response.
fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    const MAX_REDIRECTS: usize = 10;
    reqwest::redirect::Policy::custom(|attempt| {
        let preserves_body = matches!(
            attempt.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|original| original.origin() == attempt.url().origin());
        if !preserves_body || !same_origin {
            attempt.stop()
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(format!("exceeded {MAX_REDIRECTS} redirects"))
        } else {
            attempt.follow()
        }
    })
}

/// The streamable-HTTP transport policy for `url`.
///
/// `reinit_on_expired_session` is rmcp's default; it is set here anyway so the behaviour is pinned
/// in this crate: when the server answers a request on our session with `404` (it restarted, or
/// expired the session), the transport re-runs the `initialize` handshake once and retries the
/// request on the new session (`mcp_session_recovery` tests). The rest is rmcp 3.12.1's default
/// (`transport/streamable_http_client.rs` 2400–2418): at most 16 ordinary POSTs in flight (a POST
/// that has opened an SSE stream no longer counts), cancellation and reply POSTs run one at a
/// time, each bounded at 5 s, a session re-handshake bounded at 5 s, SSE reconnects with
/// exponential backoff from 1 s (or the server's `retry`) and no attempt limit.
fn transport_config(url: &str) -> StreamableHttpClientTransportConfig {
    StreamableHttpClientTransportConfig::with_uri(url.to_string()).reinit_on_expired_session(true)
}

/// `server/discover` first (protocol `2026-07-28`, no session), falling back to the legacy
/// `initialize` handshake at `2025-11-25` when the server rejects discovery with a correlated
/// error (the rmcp 0.17 datacenter-mcp answers `422` at once). The server picks the version it
/// actually speaks in its `initialize` answer.
///
/// A discover the server never answers does NOT fall back, although rmcp's `Auto` mode has a 10 s
/// probe timeout for it: on streamable HTTP the transport worker's startup phase awaits the first
/// request's response and takes no other message until it ends, so the fallback `initialize` is
/// never sent (`streamable_http_client.rs` 1267–1290). The handshake bound (the call timeout:
/// [`McpClient::connect_http`]'s, or the fleet's deadline) ends it; what that leaves running is
/// written down on `McpClient::open` (`mcp_error_taint::a_server_discover_never_answered_ends_the_handshake_at_the_call_timeout_without_fallback`).
fn lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::LATEST],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    }
}

/// Maximum number of entries (valid or invalid) per server across a whole tool listing.
const MAX_LISTED_TOOLS: usize = 1024;

impl McpHandle {
    /// List the server's tools (`tools/list`, every page) as [`ListedTool`]s, by the server's own
    /// names — **unbounded**: the caller bounds it (the fleet's one deadline). Dropping the future
    /// drops rmcp's `list_tools` request, whose `AbandonedRequestGuard` sends
    /// `notifications/cancelled`; the worker then releases the request's stream as it does for an
    /// abandoned `tools/call` (see `mcp-client.md`, 卡住的呼叫). A server that keeps the stream
    /// alive with keep-alives is not ended by the read timeout, so the caller's bound is the only
    /// one.
    ///
    /// Listings over [`MAX_LISTED_TOOLS`] entries fail as a whole before catalog admission.
    /// The [`ToolCatalog`](crate::tool_catalog::ToolCatalog) checks individual names.
    ///
    /// # Errors
    ///
    /// [`ListToolsError`]: the rmcp error is classified like a `tools/call` failure and dropped;
    /// what may be logged of it is the error's [`detail`](ListToolsError::detail), which the caller
    /// logs once under the error's ref (the fleet does, with the server's token redacted).
    pub async fn list_tools_unbounded(&self) -> Result<Vec<ListedTool>, ListToolsError> {
        let mut tools = Vec::new();
        let mut cursor = None;
        for _ in 0..DEFAULT_LIST_ALL_MAX_PAGES {
            let params = PaginatedRequestParams::default().with_cursor(cursor);
            let page = self.peer.list_tools(Some(params)).await.map_err(|err| {
                let (kind, _) = kind_of(&err);
                ListToolsError {
                    kind,
                    ref_id: ErrorRef::generate(),
                    detail: log_detail_of(&err),
                }
            })?;
            if page.tools.len() > MAX_LISTED_TOOLS - tools.len() {
                return Err(ListToolsError {
                    kind: ToolFailureKind::Unclassified,
                    ref_id: ErrorRef::generate(),
                    detail: format!("tools/list exceeded the {MAX_LISTED_TOOLS}-entry limit"),
                });
            }
            cursor = page.next_cursor;
            tools.extend(page.tools);
            if cursor.is_none() {
                break;
            }
        }
        if cursor.is_some() {
            let err = ServiceError::ListPaginationExceeded {
                max_pages: DEFAULT_LIST_ALL_MAX_PAGES,
            };
            return Err(ListToolsError {
                kind: ToolFailureKind::Unclassified,
                ref_id: ErrorRef::generate(),
                detail: log_detail_of(&err),
            });
        }
        Ok(tools
            .into_iter()
            .map(|tool| ListedTool {
                name: tool.name.to_string(),
                description: tool.description.map(|d| d.to_string()).unwrap_or_default(),
                // The MCP input schema is a JSON Schema object.
                parameters: serde_json::Value::Object((*tool.input_schema).clone()),
            })
            .collect())
    }

    /// Call a tool by name and return its text content joined into a single
    /// string.
    ///
    /// # Errors
    ///
    /// Returns a [`ToolCallError`] if the `tools/call` request fails — at the transport, with a
    /// JSON-RPC error, or by not completing within the handle's tool-call timeout
    /// ([`ToolFailureKind::Timeout`]). The rmcp error itself is logged here, once, and dropped.
    ///
    /// A tool that *runs* but reports an error result is returned as `Ok` (with
    /// a warning logged) so the caller can feed the detail back to the model for
    /// self-correction.
    pub async fn call_tool_text(
        &self,
        name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Result<String, ToolCallError> {
        self.call_tool(name, args, self.tool_call_timeout)
            .await
            .map(|result| tool_result_text(&result))
    }

    pub(crate) fn tool_call_budget(&self) -> Duration {
        self.tool_call_timeout
    }

    /// Prefer structured data and retain the MCP execution-error bit for engineering checks.
    pub(crate) async fn call_tool_result_text(
        &self,
        name: &str,
        args: serde_json::Map<String, serde_json::Value>,
        budget: Duration,
    ) -> Result<(String, bool), ToolCallError> {
        let result = self.call_tool(name, args, budget).await?;
        let text = match &result.structured_content {
            Some(value) if !value.is_null() => value.to_string(),
            _ => tool_result_text(&result),
        };
        Ok((text, result.is_error == Some(true)))
    }

    async fn call_tool(
        &self,
        name: &str,
        args: serde_json::Map<String, serde_json::Value>,
        budget: Duration,
    ) -> Result<CallToolResult, ToolCallError> {
        let params = CallToolRequestParams::new(name.to_string()).with_arguments(args);
        let probes_seen = self.probe.generation();
        // Dropping `call_tool`'s future when the timeout fires is what frees the handle: rmcp's
        // `call_tool` sends `notifications/cancelled` for an abandoned request, and the
        // streamable-HTTP worker then closes that request's POST at once if it is still waiting
        // for its headers. An SSE response stream it releases only when that cancellation POST
        // has finished — answered, or after rmcp's 5 s control timeout, one at a time — so a
        // server that stalls both keeps those streams open meanwhile (`mcp_error_taint::
        // stalled_sse_streams_wait_for_their_cancellation_and_drain_when_the_server_recovers`).
        // `Peer::send_request` has no such guard — do not switch to it.
        let result = match tokio::time::timeout(budget, self.peer.call_tool(params)).await {
            Ok(Ok(result)) => result,
            Ok(Err(err)) => {
                let error = classify(name, &err);
                // The connection or the session failed: ask the supervisor to probe the server
                // now (coalesced: see `ProbeSignal`).
                if matches!(
                    error.kind(),
                    ToolFailureKind::Unreachable | ToolFailureKind::SessionLost
                ) {
                    self.probe.nudge(probes_seen);
                }
                return Err(error);
            }
            Err(_elapsed) => {
                let detail = format!(
                    "tools/call did not complete within {} ms",
                    budget.as_millis()
                );
                return Err(fail(name, ToolFailureKind::Timeout, None, &detail));
            }
        };

        if result.is_error == Some(true) {
            tracing::warn!(tool = %log_field(name), "MCP tool reported an error result");
        }
        Ok(result)
    }
}

fn tool_result_text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|t| t.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

// ──── the tool-call error boundary ────

/// Why a `tools/call` failed — a closed set, so nothing outside this module ever sees rmcp's own
/// error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolFailureKind {
    /// The request could not be delivered: the connection was refused, the transport reported an
    /// I/O error before a response, or the client's own transport was closed.
    ///
    /// Not every lost connection is this: a server that reads the request and then closes the
    /// socket without answering ends up [`Unclassified`](Self::Unclassified).
    Unreachable,
    /// The call did not complete within the tool-call timeout.
    Timeout,
    /// The server answered with a JSON-RPC error carrying this code.
    Protocol {
        /// The JSON-RPC error code.
        code: i32,
    },
    /// The server no longer knew our session (`404`) and the transport could not re-establish
    /// it: the re-handshake failed or timed out, or the retried request was refused again.
    SessionLost,
    /// The server refused the request's credentials (`401`/`403` with a `WWW-Authenticate`
    /// challenge).
    Unauthorized,
    /// The server answered with this HTTP error status (`429` or `5xx`) and no JSON-RPC error.
    ServerStatus {
        /// The HTTP status code.
        status: u16,
    },
    /// Anything this module cannot classify more precisely (e.g. a body that is not JSON-RPC, a
    /// `401` without a challenge, a connection closed before any answer). The conservative
    /// default: never more specific than the evidence.
    Unclassified,
}

/// A short opaque id for one failed call. Generated once, where the failure is classified, and
/// carried outward unchanged, so an id a user reports matches the one full log line about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorRef(String);

impl ErrorRef {
    pub(crate) fn generate() -> Self {
        Self::with_prefix("mcp")
    }

    /// A fresh ref for a fault that did not start as a [`ToolCallError`]: `err-` followed by 12
    /// hex digits. Only [`crate::fault::seal`] calls it; a tool-call failure keeps the ref its
    /// [`ToolCallError`] was born with.
    pub(crate) fn generate_sealed() -> Self {
        Self::with_prefix("err")
    }

    fn with_prefix(prefix: &str) -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        Self(format!("{prefix}-{}", &id[..12]))
    }

    /// The id as text (`mcp-` or `err-`, followed by 12 hex digits).
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ErrorRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The `message` of an upstream JSON-RPC error — `scheme://…` fragments redacted, then every
/// character in the ranges listed in `docs/reference/modules/mcp-client.md` (C0/C1 controls,
/// U+061C, U+200B–U+200F, U+2028–U+202E, U+2060–U+2069, U+FEFF, U+E0000–U+E007F) replaced by a space — other invisible characters such as U+00AD or U+180E pass through — then
/// truncated to [`UPSTREAM_MESSAGE_MAX_CHARS`] characters; the error's `data` member is
/// dropped.
///
/// It is server-authored text with the same trust as a tool's normal result, so the model may see
/// it — that is how it learns which argument to correct. It can only be built inside this module,
/// from rmcp's protocol-error value, and it has no accessor, no `Display` and no `Debug`: the only
/// way out is [`ToolCallError::model_text`].
///
/// Building one outside this module does not compile:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn forge() {
///     let text = String::from("invented by a caller");
///     let truncated = false;
///     let _forged = UpstreamMessage { text: text.clone(), truncated };
///     let _ = (&text, &truncated);
/// }
/// ```
///
/// Control — the same code minus the forging line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn forge() {
///     let text = String::from("invented by a caller");
///     let truncated = false;
///     let _ = (&text, &truncated);
/// }
/// ```
///
/// Nor can it be printed with `{:?}`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn render(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     let _leak = format!("{:?}", message);
///     label
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn render(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     label
/// }
/// ```
///
/// Nor with `{}`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn render(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     let _leak = format!("{}", message);
///     label
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn render(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     label
/// }
/// ```
///
/// Its text cannot be read from outside this module:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn read(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     let _leak = message.text.clone();
///     label
/// }
/// ```
///
/// Control — the same code minus the field read, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn read(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     label
/// }
/// ```
///
/// Nor can code outside this module build one from an rmcp error:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn build() {
///     let error = rmcp::ErrorData::new(rmcp::model::ErrorCode(-32602), "m".to_string(), None);
///     let _built = UpstreamMessage::from_protocol_error(&error);
///     let _ = &error;
/// }
/// ```
///
/// Control — the same code minus the constructor call, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn build() {
///     let error = rmcp::ErrorData::new(rmcp::model::ErrorCode(-32602), "m".to_string(), None);
///     let _ = &error;
/// }
/// ```
pub struct UpstreamMessage {
    text: String,
    truncated: bool,
}

impl UpstreamMessage {
    /// `scheme://…` fragments are redacted first, on the raw text (a server echoing its own
    /// endpoint must not hand it to the model; flattening first would let a control character
    /// after the `://` split a URL from its query); then every [`is_unsafe_char`] becomes a space, and the result
    /// is cut to [`UPSTREAM_MESSAGE_MAX_CHARS`] characters.
    fn from_protocol_error(error: &rmcp::ErrorData) -> Self {
        let clean: String = redact_urls(&error.message)
            .chars()
            .map(|c| if is_unsafe_char(c) { ' ' } else { c })
            .collect();
        let truncated = clean.chars().count() > UPSTREAM_MESSAGE_MAX_CHARS;
        let text = clean.chars().take(UPSTREAM_MESSAGE_MAX_CHARS).collect();
        Self { text, truncated }
    }
}

/// A failed `tools/call`.
///
/// It holds a [`ToolFailureKind`], an [`ErrorRef`], and — for a JSON-RPC error only — the
/// [`UpstreamMessage`]. No transport, connection or rmcp text is in it. It deliberately has no
/// `Display`, no `std::error::Error`, no conversion to or from `anyhow::Error`, and no public
/// constructor; the hand-written `Debug` prints the kind and ref only.
///
/// `?` cannot turn it into an `anyhow::Error`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn forward(result: Result<String, ToolCallError>) -> anyhow::Result<String> {
///     let text = String::from("placeholder");
///     let _text = result?;
///     Ok(text)
/// }
/// ```
///
/// Control — the same code minus the `?` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn forward(result: Result<String, ToolCallError>) -> anyhow::Result<String> {
///     let text = String::from("placeholder");
///     Ok(text)
/// }
/// ```
///
/// Nor can `anyhow::Error::from`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn sink(err: ToolCallError) -> String {
///     let text = err.model_text("bill_revenue");
///     let _chain = anyhow::Error::from(err);
///     text
/// }
/// ```
///
/// Control — the same code minus the conversion line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn sink(err: ToolCallError) -> String {
///     let text = err.model_text("bill_revenue");
///     text
/// }
/// ```
///
/// It cannot be formatted with `{}`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn render(err: &ToolCallError) -> String {
///     let ref_id = err.ref_id().to_string();
///     let _leak = format!("{}", err);
///     ref_id
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn render(err: &ToolCallError) -> String {
///     let ref_id = err.ref_id().to_string();
///     ref_id
/// }
/// ```
///
/// Nor with `{:#}`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn render(err: &ToolCallError) -> String {
///     let summary = err.summary().to_string();
///     let _leak = format!("{:#}", err);
///     summary
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn render(err: &ToolCallError) -> String {
///     let summary = err.summary().to_string();
///     summary
/// }
/// ```
///
/// And code outside this module cannot build one:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::{ToolCallError, ToolFailureKind, UpstreamMessage};
/// fn forge(seen: &ToolCallError) {
///     let kind = ToolFailureKind::Unreachable;
///     let ref_id = seen.ref_id().clone();
///     let upstream: Option<UpstreamMessage> = None;
///     let _forged = ToolCallError { kind, ref_id, upstream };
/// }
/// ```
///
/// Control — the same code minus the forging line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::{ToolCallError, ToolFailureKind, UpstreamMessage};
/// fn forge(seen: &ToolCallError) {
///     let kind = ToolFailureKind::Unreachable;
///     let ref_id = seen.ref_id().clone();
///     let upstream: Option<UpstreamMessage> = None;
/// }
/// ```
///
/// Not through its constructor either:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::{ToolCallError, ToolFailureKind};
/// fn forge() {
///     let kind = ToolFailureKind::Unreachable;
///     let _forged = ToolCallError::new(kind, None);
///     let _ = kind;
/// }
/// ```
///
/// Control — the same code minus the constructor call, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::{ToolCallError, ToolFailureKind};
/// fn forge() {
///     let kind = ToolFailureKind::Unreachable;
///     let _ = kind;
/// }
/// ```
///
/// And its fields cannot be read from outside (only through the accessors):
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn read(err: &ToolCallError) -> bool {
///     let present = err.kind() == err.kind();
///     let _upstream = &err.upstream;
///     present
/// }
/// ```
///
/// Control — the same code minus the field read, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn read(err: &ToolCallError) -> bool {
///     let present = err.kind() == err.kind();
///     present
/// }
/// ```
pub struct ToolCallError {
    kind: ToolFailureKind,
    ref_id: ErrorRef,
    upstream: Option<UpstreamMessage>,
}

impl fmt::Debug for ToolCallError {
    /// Kind and ref only — the upstream message is model-facing and stays out of `{:?}`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCallError")
            .field("kind", &self.kind)
            .field("ref_id", &self.ref_id)
            .finish_non_exhaustive()
    }
}

/// JSON-RPC "invalid params": the only code that means the caller's arguments were wrong.
const JSONRPC_INVALID_PARAMS: i32 = -32602;

/// The instruction every failure ends with: the model must not paper over the gap.
const DO_NOT_INVENT: &str = "If it fails again, do NOT invent or estimate the missing figures — \
     call the other granted tools, then state plainly which data could not be retrieved.";

impl ToolCallError {
    /// The one constructor: a fresh [`ErrorRef`] per failure.
    fn new(kind: ToolFailureKind, upstream: Option<UpstreamMessage>) -> Self {
        Self {
            kind,
            ref_id: ErrorRef::generate(),
            upstream,
        }
    }

    /// Why the call failed.
    pub fn kind(&self) -> ToolFailureKind {
        self.kind
    }

    /// The id under which the full error was logged.
    pub fn ref_id(&self) -> &ErrorRef {
        &self.ref_id
    }

    /// A fixed, static description of the kind — for the client-facing and audit-facing paths,
    /// which must not carry runtime text.
    pub fn summary(&self) -> &'static str {
        match self.kind {
            ToolFailureKind::Unreachable => "the data server could not be reached",
            ToolFailureKind::Timeout => "the data server did not answer in time",
            ToolFailureKind::Protocol { .. } => "the data server reported an error",
            ToolFailureKind::SessionLost => "the data server lost the session",
            ToolFailureKind::Unauthorized => "the data server refused the credentials",
            ToolFailureKind::ServerStatus { .. } => "the data server failed with an error status",
            ToolFailureKind::Unclassified => "the data server returned an unusable response",
        }
    }

    /// The tool message for the model: a fixed sentence per kind. The only runtime text in it is
    /// `tool`, the ref id, the status of a [`ToolFailureKind::ServerStatus`], and — for
    /// [`ToolFailureKind::Protocol`] — the JSON-RPC code and the sanitised, truncated
    /// [`UpstreamMessage`]. Only `-32602` (invalid params) tells the model
    /// its arguments were wrong; any other code gets a neutral sentence.
    pub fn model_text(&self, tool: &str) -> String {
        let ref_id = &self.ref_id;
        let retry_same = |what: &str| {
            format!(
                "{what}, so this call returned NO data and nothing was recorded (error ref \
                 {ref_id}). You may call `{tool}` once more with the same arguments. \
                 {DO_NOT_INVENT}"
            )
        };
        match self.kind {
            ToolFailureKind::Unreachable => retry_same("the data server could not be reached"),
            ToolFailureKind::Timeout => retry_same("the data server did not answer in time"),
            ToolFailureKind::Unclassified => {
                retry_same("the data server returned an unusable response")
            }
            ToolFailureKind::SessionLost => {
                retry_same("the data server lost the session and it could not be re-established")
            }
            // A retry cannot fix refused credentials: no "call once more" here.
            ToolFailureKind::Unauthorized => format!(
                "the data server refused the credentials of this agent, so this call returned NO \
                 data and nothing was recorded (error ref {ref_id}). Calling `{tool}` again will \
                 not help: this data is unavailable for now, so do NOT invent or estimate the \
                 missing figures — call the other granted tools, then state plainly which data \
                 could not be retrieved."
            ),
            ToolFailureKind::ServerStatus { status } => retry_same(&format!(
                "the data server failed with error status {status}"
            )),
            ToolFailureKind::Protocol { code } => {
                // A message that is empty once sanitised (or only spaces) says nothing: no clause.
                let server_says = match &self.upstream {
                    Some(UpstreamMessage { text, truncated }) if !text.trim().is_empty() => {
                        format!(
                            " The server's message{}: \"{text}\".",
                            if *truncated { " (truncated)" } else { "" }
                        )
                    }
                    _ => String::new(),
                };
                if code == JSONRPC_INVALID_PARAMS {
                    format!(
                        "the data server rejected the arguments of this call to `{tool}` (error \
                         code {code}), so it returned NO data and nothing was recorded (error \
                         ref {ref_id}).{server_says} Correct the arguments according to that \
                         message and the tool's schema before calling `{tool}` again — do NOT \
                         repeat the same arguments. {DO_NOT_INVENT}"
                    )
                } else {
                    format!(
                        "the data server reported an error for this call to `{tool}` (error code \
                         {code}), so it returned NO data and nothing was recorded (error ref \
                         {ref_id}).{server_says} You may call `{tool}` once more, changing the \
                         arguments only if that message says they were the problem. \
                         {DO_NOT_INVENT}"
                    )
                }
            }
        }
    }
}

/// Reduce an rmcp error to a [`ToolCallError`], logging the original once.
///
/// This is the only place that looks inside rmcp's error types, so the rmcp upgrade changes this
/// function (and [`log_detail_of`]) and nothing else. Anything not recognised is
/// [`ToolFailureKind::Unclassified`].
fn classify(tool: &str, err: &ServiceError) -> ToolCallError {
    let (kind, upstream) = kind_of(err);
    fail(tool, kind, upstream, &log_detail_of(err))
}

/// The [`ToolFailureKind`] of an rmcp error, and the sanitised JSON-RPC `message` when it is a
/// protocol error. Shared by `tools/call` ([`classify`]) and `tools/list`.
fn kind_of(err: &ServiceError) -> (ToolFailureKind, Option<UpstreamMessage>) {
    match err {
        ServiceError::McpError(data) if is_rmcp_session_notice(data) => {
            (ToolFailureKind::SessionLost, None)
        }
        ServiceError::McpError(data) => (
            ToolFailureKind::Protocol { code: data.code.0 },
            Some(UpstreamMessage::from_protocol_error(data)),
        ),
        ServiceError::Timeout { .. } => (ToolFailureKind::Timeout, None),
        ServiceError::TransportClosed => (ToolFailureKind::Unreachable, None),
        ServiceError::TransportSend(transport) => {
            let kind = match http_error(transport) {
                // A timeout first: reqwest flags a timed-out connect as both.
                Some(StreamableHttpError::Client(e)) if e.is_timeout() => ToolFailureKind::Timeout,
                Some(StreamableHttpError::Client(e)) if e.is_connect() => {
                    ToolFailureKind::Unreachable
                }
                Some(StreamableHttpError::Io(_) | StreamableHttpError::TransportChannelClosed) => {
                    ToolFailureKind::Unreachable
                }
                Some(
                    StreamableHttpError::SessionExpired
                    | StreamableHttpError::SessionRecoveryTimeout
                    | StreamableHttpError::ReinitializationFailed(_),
                ) => ToolFailureKind::SessionLost,
                Some(
                    StreamableHttpError::AuthRequired(_)
                    | StreamableHttpError::InsufficientScope(_),
                ) => ToolFailureKind::Unauthorized,
                Some(StreamableHttpError::HttpStatus(status)) => ToolFailureKind::ServerStatus {
                    status: status.status,
                },
                _ => ToolFailureKind::Unclassified,
            };
            (kind, None)
        }
        _ => (ToolFailureKind::Unclassified, None),
    }
}

/// The streamable-HTTP error inside a transport error, if that is what it is.
fn http_error(
    transport: &rmcp::transport::DynamicTransportError,
) -> Option<&StreamableHttpError<reqwest::Error>> {
    transport
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
}

/// The two JSON-RPC errors rmcp 3.12's streamable-HTTP worker synthesises for a caller whose
/// request was lost with the session (`streamable_http_client.rs`: the SSE stream of an in-flight
/// request ended with a `404`, or the session was re-initialised before the answer arrived).
/// They are rmcp's words, not the server's, and say "HTTP": they become
/// [`ToolFailureKind::SessionLost`] with no [`UpstreamMessage`]. A server sending exactly these
/// words (code `-32603`, no `data`) is classified the same way, which only makes its error less
/// specific.
fn is_rmcp_session_notice(data: &rmcp::ErrorData) -> bool {
    const NOTICES: [&str; 2] = [
        "Session expired (HTTP 404)",
        "streamable HTTP session was re-initialized before the response arrived",
    ];
    data.code == rmcp::model::ErrorCode::INTERNAL_ERROR
        && data.data.is_none()
        && NOTICES.contains(&data.message.as_ref())
}

/// The text logged for `err`, before redaction and escaping. An **allow-list**: only the rmcp
/// errors audited (rmcp 3.12.1, variant by variant) to carry no text the *server* wrote log their
/// `source()` chain (plus reqwest's own chain: `StreamableHttpError::Client` declares no
/// `source()`, so the root cause — refused, DNS, TLS, reset — would otherwise be lost). Every
/// other variant, and any variant a later rmcp adds, logs a fixed description, keeping a status
/// or code rmcp exposes as a number. A server echoing the request's path or query into a body or
/// header would otherwise put the endpoint's secrets into our log, and [`redact_urls`] only
/// recognises `scheme://…`.
///
/// `ServiceError` (`rmcp::service`):
/// - chain logged: `McpError` (the JSON-RPC error the server sent: `message` and `data` are
///   logged *by design*, redacted, escaped and capped like every detail), `Timeout { timeout }`,
///   `TransportClosed`, `UnexpectedResponse`, `SubscriptionLagged { capacity }`,
///   `InputRequiredRoundsExceeded { max_rounds }`, `ListPaginationExceeded { max_pages }` —
///   fixed words and numbers;
/// - `TransportSend` is decided by [`transport_log_detail`];
/// - everything else falls to the default arm, a fixed description: `Cancelled { reason }` (the
///   reason comes from the server's `notifications/cancelled`) and any variant a later rmcp adds.
fn log_detail_of(err: &ServiceError) -> String {
    match err {
        ServiceError::McpError(_)
        | ServiceError::Timeout { .. }
        | ServiceError::TransportClosed
        | ServiceError::UnexpectedResponse
        | ServiceError::SubscriptionLagged { .. }
        | ServiceError::InputRequiredRoundsExceeded { .. }
        | ServiceError::ListPaginationExceeded { .. } => error_chain(err),
        ServiceError::TransportSend(transport) => {
            format!("Transport send error: {}", transport_log_detail(transport))
        }
        // `Cancelled { reason }` and anything rmcp adds.
        _ => "rmcp error not audited as free of server text (text withheld)".to_string(),
    }
}

/// [`log_detail_of`] for a transport error. `StreamableHttpError` (rmcp 3.12.1,
/// `transport/streamable_http_client.rs` 215–268, built in
/// `transport/common/reqwest/streamable_http_client.rs`):
/// - chain logged — no server text: `Sse` (sse-stream's parse errors are fixed words, its `Body`
///   wraps a reqwest body error), `Io`, `Client` (reqwest: its URL is redacted, its sources are
///   hyper's fixed words), `HttpStatus` (displays only `HTTP <status>`; `Retry-After` is not in
///   its `Display`), `UnexpectedEndOfStream`, `ResponseBodyTooLarge { max_size }`,
///   `ServerDoesNotSupportSse`, `ServerDoesNotSupportDeleteSession`, `TransportChannelClosed`,
///   `MissingSessionIdInResponse`, `ReservedHeaderConflict` (a header name from our own
///   config), `SessionExpired`, `SessionRecoveryTimeout`, `ControlRequestTimeout`;
/// - withheld — server text: `UnexpectedServerResponse` (a response body; its leading
///   `HTTP <status>` is kept), `UnexpectedContentType` (the `Content-Type` header),
///   `AuthRequired` and `InsufficientScope` (the `WWW-Authenticate` challenge),
///   `ReinitializationFailed` (the server's JSON-RPC message; its code is kept);
/// - everything else falls to the default arm, a fixed description: `Deserialize` (serde_json
///   quotes unknown variants and fields from the body), `TokioJoinError` (a panic message), the
///   `auth` feature's `Auth` (not compiled here), and any variant a later rmcp adds; a transport
///   error of another type gets its own fixed description.
fn transport_log_detail(transport: &rmcp::transport::DynamicTransportError) -> String {
    let Some(http) = http_error(transport) else {
        return "transport error of an unexpected type (text withheld)".to_string();
    };
    match http {
        StreamableHttpError::Client(e) => {
            let mut detail = error_chain(http);
            append_sources(&mut detail, e);
            detail
        }
        StreamableHttpError::Sse(_)
        | StreamableHttpError::Io(_)
        | StreamableHttpError::HttpStatus(_)
        | StreamableHttpError::UnexpectedEndOfStream
        | StreamableHttpError::ResponseBodyTooLarge { .. }
        | StreamableHttpError::ServerDoesNotSupportSse
        | StreamableHttpError::ServerDoesNotSupportDeleteSession
        | StreamableHttpError::TransportChannelClosed
        | StreamableHttpError::MissingSessionIdInResponse
        | StreamableHttpError::ReservedHeaderConflict(_)
        | StreamableHttpError::SessionExpired
        | StreamableHttpError::SessionRecoveryTimeout
        | StreamableHttpError::ControlRequestTimeout => error_chain(http),
        StreamableHttpError::UnexpectedServerResponse(text) => {
            static STATUS: OnceLock<regex::Regex> = OnceLock::new();
            let status = STATUS
                .get_or_init(|| regex::Regex::new(r"^HTTP \d{3}").expect("status pattern is valid"))
                .find(text)
                .map_or("unexpected server response", |m| m.as_str());
            format!("{status} (server text withheld)")
        }
        StreamableHttpError::UnexpectedContentType(_) => {
            "unexpected content type (server text withheld)".to_string()
        }
        StreamableHttpError::AuthRequired(_) => {
            "authorization required (challenge withheld)".to_string()
        }
        StreamableHttpError::InsufficientScope(_) => {
            "insufficient scope (challenge withheld)".to_string()
        }
        StreamableHttpError::ReinitializationFailed(error) => format!(
            "session re-initialization failed with JSON-RPC error {} (server text withheld)",
            error.code.0
        ),
        // `Deserialize`, `TokioJoinError`, the `auth` feature's `Auth`, anything rmcp adds.
        _ => "transport error not audited as free of server text (text withheld)".to_string(),
    }
}

/// The text logged for a failed [`McpClient::open`], before redaction and escaping: the same
/// allow-list as a `tools/call` failure. A handshake error (`ClientInitializeError`, rmcp 3.12.1
/// `service/client.rs` 77–125) logs, variant by variant:
/// - `TransportError { error, context }`: rmcp's fixed context, then [`transport_log_detail`];
/// - `JsonRpcError`: the JSON-RPC error the server sent, logged *by design* like a `tools/call`'s
///   ([`log_detail_of`]'s `McpError`);
/// - `ConnectionClosed` (rmcp's own context words), `NoPreferredProtocolVersion`, `Cancelled`:
///   their own text;
/// - `LegacyFallbackFailed`: both halves, each by these rules;
/// - withheld — server text: `ExpectedInitResponse`/`ExpectedInitResult` (a `Debug` of what the
///   server sent), `ConflictInitResponseId`/`UncorrelatedErrorResponse` (ids the server chose),
///   `NoCompatibleProtocolVersion` (the server's version list); and any variant a later rmcp adds.
///
/// Any other error is the HTTP client failing to build (reqwest's builder: no server involved,
/// its chain is logged) or, in tests, an error of another type, which gets a fixed description.
pub(crate) fn connect_log_detail(err: &anyhow::Error) -> String {
    if let Some(init) = err.downcast_ref::<rmcp::service::ClientInitializeError>() {
        return format!(
            "MCP initialize handshake failed: {}",
            handshake_log_detail(init)
        );
    }
    if let Some(build) = err.downcast_ref::<reqwest::Error>() {
        return format!("building the MCP HTTP client: {}", error_chain(build));
    }
    "connect failed with an error of an unexpected type (text withheld)".to_string()
}

/// [`connect_log_detail`] for one handshake error.
fn handshake_log_detail(err: &rmcp::service::ClientInitializeError) -> String {
    use rmcp::service::ClientInitializeError as E;
    match err {
        E::TransportError { error, context } => {
            format!("{context}: {}", transport_log_detail(error))
        }
        E::JsonRpcError(_)
        | E::ConnectionClosed(_)
        | E::NoPreferredProtocolVersion
        | E::Cancelled => error_chain(err),
        E::LegacyFallbackFailed { discover, fallback } => format!(
            "discover: {}; legacy initialize: {}",
            handshake_log_detail(discover),
            handshake_log_detail(fallback)
        ),
        E::ExpectedInitResponse(_) | E::ExpectedInitResult(_) => {
            "unexpected handshake response (server text withheld)".to_string()
        }
        E::ConflictInitResponseId(..) | E::UncorrelatedErrorResponse { .. } => {
            "handshake response with an unexpected id (server text withheld)".to_string()
        }
        E::NoCompatibleProtocolVersion { .. } => {
            "no compatible protocol version (server's list withheld)".to_string()
        }
        _ => "handshake error not audited as free of server text (text withheld)".to_string(),
    }
}

/// Build the [`ToolCallError`] and write the one log line about it.
fn fail(
    tool: &str,
    kind: ToolFailureKind,
    upstream: Option<UpstreamMessage>,
    detail: &str,
) -> ToolCallError {
    let error = ToolCallError::new(kind, upstream);
    // Every non-constant string field goes through the same escaping and cap: a tool name is
    // third-party input (the model's, or a server's).
    tracing::warn!(
        tool = %log_field(tool),
        error_ref = %error.ref_id,
        kind = ?kind,
        detail = %log_detail(detail),
        "MCP tools/call failed"
    );
    error
}

/// An error and its `source()` chain as one line, skipping a source whose text the line
/// already contains (rmcp's `Display` impls often embed their inner error). Shared with the LLM
/// adapter, whose async-openai errors keep the root cause (`Connection refused`) in a source.
pub(crate) fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut line = err.to_string();
    if let Some(source) = err.source() {
        append_sources(&mut line, source);
    }
    line
}

/// Append `err` and every error under it to `line`, skipping text the line already contains.
fn append_sources(line: &mut String, err: &(dyn std::error::Error + 'static)) {
    let mut next = Some(err);
    while let Some(inner) = next {
        let text = inner.to_string();
        if !line.contains(&text) {
            line.push_str(": ");
            line.push_str(&text);
        }
        next = inner.source();
    }
}

/// The most characters of an error chain written to the log line.
const LOG_DETAIL_MAX_CHARS: usize = 2000;

/// The most characters of any other runtime string field (a tool name) written to a log line.
pub(crate) const LOG_FIELD_MAX_CHARS: usize = 200;

/// Characters that can break a log line, make text read differently from what it is, or hide
/// text — an explicit list of ranges, so what is covered is reviewable:
///
/// - U+0000–U+001F, U+007F–U+009F: C0 controls, DEL, C1 controls (incl. NEL U+0085);
/// - U+061C: ARABIC LETTER MARK (a bidi control);
/// - U+200B–U+200F: zero-width space/non-joiner/joiner, LRM, RLM;
/// - U+2028–U+202E: line and paragraph separators, bidi embeddings and overrides;
/// - U+2060–U+2069: word joiner, invisible operators, bidi isolates (and the unassigned
///   U+2065 between them);
/// - U+FEFF: zero-width no-break space / BOM;
/// - U+E0000–U+E007F: the tag block.
fn is_unsafe_char(c: char) -> bool {
    matches!(
        c,
        '\u{0}'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{61c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// The logged form of an error chain: see [`log_safe`], capped at [`LOG_DETAIL_MAX_CHARS`].
///
/// Shared with [`crate::fault::seal`]: every error detail this crate logs, whatever its source,
/// goes through this one function.
pub(crate) fn log_detail(raw: &str) -> String {
    log_safe(raw, LOG_DETAIL_MAX_CHARS)
}

/// The logged form of any other runtime string field: see [`log_safe`], capped at
/// [`LOG_FIELD_MAX_CHARS`].
pub(crate) fn log_field(raw: &str) -> String {
    log_safe(raw, LOG_FIELD_MAX_CHARS)
}

/// `scheme://…` fragments redacted, every [`is_unsafe_char`] escaped (`\u{a}`, `\u{1b}`, …) so the
/// text cannot start a forged log line, and cut so the escaped text is at most `max` characters,
/// followed by a ` …[cut]` marker when cut.
fn log_safe(raw: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for c in redact_urls(raw).chars() {
        let piece: String = if is_unsafe_char(c) {
            c.escape_unicode().collect()
        } else {
            c.to_string()
        };
        let len = piece.chars().count();
        if count + len > max {
            out.push_str(" …[cut]");
            break;
        }
        out.push_str(&piece);
        count += len;
    }
    out
}

/// `scheme://host:port` of `url`, for logging an endpoint without its path or query.
fn endpoint_origin(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|parsed| parsed.origin().ascii_serialization())
        .unwrap_or_else(|_| "[unparseable-url]".to_string())
}

/// What a `scheme://…` fragment becomes, in the log and in the model's copy.
const REDACTED_URL: &str = "[redacted-url]";

/// Replace every `scheme://…` fragment — from the scheme up to the next ASCII whitespace
/// character (space, tab, LF, VT, FF, CR) — with [`REDACTED_URL`]. A URL without a scheme is not
/// recognised.
///
/// It deliberately does not search for the configured endpoint: reqwest prints a normalized URL
/// (default port dropped, path possibly re-slashed), so a literal match would miss it. Once the
/// `://` has matched, only ASCII whitespace ends a fragment: a control, format or Unicode-space
/// character (NUL, ESC, LRM, U+00A0, U+2028, …) after it does not split the URL from its query.
/// Not covered: any such character inside or before the `://` (`http:\u{0}//…`, `http\u{200b}://…`,
/// a JSON-escaped `http:\/\/`, a full-width scheme) means no match at all, and an ASCII tab or
/// newline inside the URL ends the fragment and leaves the tail behind. Consuming that far also swallows a closing `)` or quote, or text glued to the URL — cosmetic,
/// and safer than stopping early.
fn redact_urls(text: &str) -> String {
    static URL: OnceLock<regex::Regex> = OnceLock::new();
    URL.get_or_init(|| {
        regex::Regex::new(r"(?i)[a-z][a-z0-9+.\-]*://[^ \t\n\x0B\x0C\r]*")
            .expect("URL pattern is valid")
    })
    .replace_all(text, REDACTED_URL)
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The most any async test here may take. Several of them talk to a listener that never
    /// answers; if the timeout under test stopped working they would hang, so a hang is turned
    /// into a failure and `cargo test` still exits.
    async fn bounded<F: std::future::Future>(test: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(30), test)
            .await
            .expect("the test hung past 30 s — did a timeout under test stop working?")
    }

    /// Whether a probe is requested right now: `requested()` resolves without waiting.
    fn probe_requested(signal: &ProbeSignal) -> bool {
        use futures::FutureExt;
        signal.requested().now_or_never().is_some()
    }

    /// A list change that arrives while a probe runs asks for one more probe after it.
    #[test]
    fn a_list_change_during_a_probe_requests_another_after_it() {
        let signal = ProbeSignal::default();
        signal.list_changed();
        assert!(probe_requested(&signal));
        signal.begin();
        signal.list_changed();
        signal.finish();
        assert!(
            probe_requested(&signal),
            "the change during the probe is not lost"
        );
        signal.begin();
        signal.finish();
        assert!(!probe_requested(&signal), "and only one more probe");
    }

    /// A probe with no list change during it leaves no probe requested.
    #[test]
    fn a_probe_without_a_list_change_requests_none_after_it() {
        let signal = ProbeSignal::default();
        signal.list_changed();
        signal.begin();
        signal.finish();
        assert!(!probe_requested(&signal));
    }

    fn protocol_error(message: String) -> rmcp::ErrorData {
        rmcp::ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            message,
            Some(serde_json::json!({"detail": "data member"})),
        )
    }

    fn protocol_error_with_code(code: i32, message: &str) -> ServiceError {
        ServiceError::McpError(rmcp::ErrorData::new(
            rmcp::model::ErrorCode(code),
            message.to_string(),
            None,
        ))
    }

    type HttpTransport = StreamableHttpClientTransport<reqwest::Client>;

    fn transport_error(inner: StreamableHttpError<reqwest::Error>) -> ServiceError {
        ServiceError::TransportSend(rmcp::transport::DynamicTransportError::new::<
            HttpTransport,
            RoleClient,
        >(inner))
    }

    #[test]
    fn the_log_detail_is_one_bounded_line() {
        let raw = format!(
            "boom\nFORGED ERROR line\r\u{1b}[2J\u{202e}x {} http://h.example/p?token=t",
            "y".repeat(10_000)
        );
        let logged = log_detail(&raw);
        assert!(!logged.chars().any(is_unsafe_char), "{logged:?}");
        assert!(
            logged.starts_with("boom\\u{a}FORGED ERROR line\\u{d}\\u{1b}"),
            "{logged:?}"
        );
        assert!(
            logged.ends_with(" …[cut]"),
            "{}",
            &logged[logged.len() - 40..]
        );
        assert_eq!(logged.chars().count(), 2000 + " …[cut]".chars().count());
        // Below the cap nothing is cut and the URL is redacted.
        let short = log_detail("refused for url (http://h.example/p?token=t)");
        assert_eq!(short, "refused for url ([redacted-url]");
    }

    #[test]
    fn redaction_covers_every_url_in_the_text_and_any_scheme() {
        let text = "first http://a.example/one?token=t1 then ws://b.example:9/two and \
                    postgres://user:pw@db.example/three, done";
        let redacted = redact_urls(text);
        for secret in [
            "a.example",
            "t1",
            "b.example",
            "user:pw",
            "db.example",
            "three",
        ] {
            assert!(!redacted.contains(secret), "{secret} survives: {redacted}");
        }
        assert_eq!(redacted.matches(REDACTED_URL).count(), 3, "{redacted}");
        assert!(
            redacted.starts_with("first ") && redacted.ends_with("done"),
            "{redacted}"
        );
    }

    #[test]
    fn upstream_message_has_no_control_or_bidi_characters_and_no_urls() {
        let err = classify(
            "bill_revenue",
            &protocol_error_with_code(
                -32602,
                "bad arg\nFORGED\r\u{0}\u{1b}[31m\u{85}\u{202e}evil\u{2066} see \
                 https://internal.example:8443/mcp?token=leak",
            ),
        );
        let upstream = err
            .upstream
            .as_ref()
            .expect("a JSON-RPC error keeps its message");
        assert!(
            !upstream.text.chars().any(|c| c.is_control()
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c)),
            "{:?}",
            upstream.text
        );
        assert!(
            upstream.text.contains("bad arg FORGED"),
            "{:?}",
            upstream.text
        );
        assert!(
            !upstream.text.contains("internal.example"),
            "{:?}",
            upstream.text
        );
        assert!(!upstream.text.contains("leak"), "{:?}", upstream.text);
        assert!(upstream.text.contains(REDACTED_URL), "{:?}", upstream.text);
    }

    #[test]
    fn upstream_message_cap_is_500_chars_counted_in_chars() {
        // Pinned to the literal: changing the constant must fail a test.
        let over = "x".repeat(501);
        let err = classify("t", &protocol_error_with_code(-32602, &over));
        let upstream = err.upstream.as_ref().expect("kept");
        assert_eq!(upstream.text.chars().count(), 500);
        assert!(upstream.truncated);

        // Exactly 500 multi-byte chars (1500 bytes) is at the cap, not over it.
        let exact = "電".repeat(500);
        let err = classify("t", &protocol_error_with_code(-32602, &exact));
        let upstream = err.upstream.as_ref().expect("kept");
        assert_eq!(upstream.text, exact);
        assert!(
            !upstream.truncated,
            "`truncated` must count chars, not bytes"
        );
    }

    #[test]
    fn debug_never_shows_the_upstream_message() {
        let err = classify(
            "t",
            &protocol_error_with_code(-32602, "UPSTREAM-SECRET-WORDING"),
        );
        let debug = format!("{err:?}");
        assert!(!debug.contains("UPSTREAM-SECRET-WORDING"), "{debug}");
        assert!(debug.contains(err.ref_id().as_str()), "{debug}");
        assert!(debug.contains("Protocol { code: -32602 }"), "{debug}");
    }

    /// The documented unsafe ranges (inclusive) — a literal list, deliberately not derived from
    /// `is_unsafe_char`, so widening, narrowing or punching a hole in any range fails.
    const UNSAFE_RANGES: &[(u32, u32)] = &[
        (0x0000, 0x001f),   // C0
        (0x007f, 0x009f),   // DEL + C1
        (0x061c, 0x061c),   // ARABIC LETTER MARK
        (0x200b, 0x200f),   // zero-width space/non-joiner/joiner, LRM, RLM
        (0x2028, 0x202e),   // line/para separators, embeddings, overrides
        (0x2060, 0x2069),   // word joiner .. isolates
        (0xfeff, 0xfeff),   // BOM / ZWNBSP
        (0xe0000, 0xe007f), // tag block
    ];

    fn in_unsafe_ranges(c: char) -> bool {
        UNSAFE_RANGES
            .iter()
            .any(|&(lo, hi)| (lo..=hi).contains(&(c as u32)))
    }

    /// The neighbours just outside those ranges, which pass through untouched.
    const MUST_KEEP: &[char] = &[
        '!',
        '\u{7e}',
        '\u{a0}',
        '\u{a1}',
        '\u{61b}',
        '\u{61d}',
        '\u{200a}',
        '\u{2010}',
        '\u{2027}',
        '\u{202f}',
        '\u{205f}',
        '\u{206a}',
        '\u{fefe}',
        '\u{ff00}',
        '\u{dffff}',
        '\u{e0080}',
        '電',
    ];

    #[test]
    fn the_unsafe_set_is_exactly_the_documented_ranges_on_both_paths() {
        // Every scalar value: the predicate is exactly the literal ranges.
        for c in (0..=0x10_FFFF_u32).filter_map(char::from_u32) {
            assert_eq!(
                is_unsafe_char(c),
                in_unsafe_ranges(c),
                "is_unsafe_char disagrees with the documented ranges at U+{:04X}",
                c as u32
            );
        }
        // Every member of every range is neutralised on both paths.
        let members = UNSAFE_RANGES
            .iter()
            .flat_map(|&(lo, hi)| (lo..=hi).filter_map(char::from_u32));
        for c in members {
            let raw = format!("a{c}b");
            let model = UpstreamMessage::from_protocol_error(&rmcp::ErrorData::new(
                rmcp::model::ErrorCode(-32602),
                raw.clone(),
                None,
            ));
            assert_eq!(model.text, "a b", "model path keeps U+{:04X}", c as u32);
            let logged = log_detail(&raw);
            assert_eq!(
                logged,
                format!("a{}b", c.escape_unicode()),
                "log path keeps U+{:04X}",
                c as u32
            );
        }
        for &c in MUST_KEEP {
            let raw = format!("a{c}b");
            let model = classify("t", &protocol_error_with_code(-32602, &raw));
            let model = &model.upstream.as_ref().expect("kept").text;
            assert_eq!(model, &raw, "model path changes U+{:04X}", c as u32);
            assert_eq!(log_detail(&raw), raw, "log path changes U+{:04X}", c as u32);
        }
    }

    /// Redaction runs on the raw text, and once `://` has matched only ASCII whitespace ends the
    /// fragment: a control, format or Unicode-space character after it does not split the URL
    /// from its query. (Not covered, and documented as such: a character inside or before the
    /// `://`, which prevents the match, and an ASCII tab or newline inside the URL.)
    #[test]
    fn a_control_format_or_unicode_space_after_the_scheme_separator_does_not_split_a_url() {
        for c in [
            '\u{0}', '\u{1b}', '\u{85}', '\u{200e}', '\u{a0}', '\u{2028}', '\u{3000}', '\u{feff}',
        ] {
            let raw = format!("see http://h.example/x{c}?token=SECRET3 then more");
            let model = classify("t", &protocol_error_with_code(-32602, &raw));
            let model = model.upstream.as_ref().expect("kept").text.clone();
            let logged = log_detail(&raw);
            for (path, text) in [("model", &model), ("log", &logged)] {
                assert!(
                    !text.contains("SECRET3") && !text.contains("h.example"),
                    "{path} path, U+{:04X}: {text:?}",
                    c as u32
                );
                assert!(
                    text.starts_with("see [redacted-url]") && text.ends_with(" then more"),
                    "{path} path, U+{:04X}: {text:?}",
                    c as u32
                );
            }
        }
    }

    #[test]
    fn exactly_invalid_params_gets_the_correct_the_arguments_sentence() {
        for code in [-32700, -32600, -32601, -32602, -32603, -32000, -1, 0, 1] {
            let err = classify("t", &protocol_error_with_code(code, "m"));
            let text = err.model_text("t");
            let invalid_params = code == -32602;
            assert_eq!(
                text.contains("Correct the arguments"),
                invalid_params,
                "{code}: {text}"
            );
            assert_eq!(
                text.contains("do NOT repeat"),
                invalid_params,
                "{code}: {text}"
            );
            assert!(text.contains(err.ref_id().as_str()), "{code}: {text}");
            assert!(
                text.contains(&format!("(error code {code})")),
                "{code}: {text}"
            );
        }
    }

    #[test]
    fn each_kind_says_only_its_own_thing() {
        let phrases = [
            (ToolFailureKind::Unreachable, "could not be reached"),
            (ToolFailureKind::Timeout, "did not answer in time"),
            (ToolFailureKind::Unclassified, "unusable response"),
            (ToolFailureKind::SessionLost, "lost the session"),
            (ToolFailureKind::Unauthorized, "refused the credentials"),
            (
                ToolFailureKind::ServerStatus { status: 503 },
                "error status 503",
            ),
            (
                ToolFailureKind::Protocol { code: -32603 },
                "reported an error",
            ),
            (
                ToolFailureKind::Protocol { code: -32602 },
                "rejected the arguments",
            ),
        ];
        for (kind, own) in phrases {
            let text = ToolCallError::new(kind, None).model_text("t");
            assert!(text.contains(own), "{kind:?}: {text}");
            for (_, other) in phrases.iter().filter(|(_, p)| *p != own) {
                assert!(!text.contains(other), "{kind:?} says `{other}`: {text}");
            }
        }
    }

    #[test]
    fn an_error_ref_is_mcp_and_twelve_hex_digits_and_fresh_each_time() {
        let shape = regex::Regex::new(r"^mcp-[0-9a-f]{12}$").expect("valid");
        let refs: std::collections::HashSet<String> = (0..200)
            .map(|_| ErrorRef::generate().as_str().to_string())
            .collect();
        assert_eq!(refs.len(), 200, "refs repeat");
        for r in &refs {
            assert!(shape.is_match(r), "{r}");
        }
    }

    /// A reqwest timeout on an established connection (`is_timeout`, not `is_connect`) is
    /// `Timeout`. Deterministic and offline: the loopback listener accepts and never answers.
    ///
    /// The arm *order* (timeout before connect, for an error that is both — a timed-out connect)
    /// is not pinned here: no offline, deterministic way to make reqwest produce such an error was
    /// found.
    #[tokio::test]
    async fn a_reqwest_timeout_on_an_open_connection_is_timeout() {
        bounded(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let holder = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((socket, _)) = listener.accept().await {
                    held.push(socket);
                }
            });
            let reqwest_error = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("client")
                .post(format!("http://{addr}/pathsecret/mcp?token=tokensecret"))
                .timeout(Duration::from_millis(200))
                .send()
                .await
                .expect_err("the listener never answers");
            assert!(
                reqwest_error.is_timeout() && !reqwest_error.is_connect(),
                "precondition: {reqwest_error:?}"
            );
            let err = transport_error(StreamableHttpError::Client(reqwest_error));
            let classified = classify("t", &err);
            assert_eq!(classified.kind(), ToolFailureKind::Timeout);
            assert!(
                classified.upstream.is_none(),
                "only a JSON-RPC error carries an upstream message"
            );
            holder.abort();
        })
        .await
    }

    /// A connect that times out is flagged by reqwest as both a connect error and a timeout; it is
    /// a `Timeout` (the order of the two arms in `classify`). Driven offline by
    /// [`ConnectBlackHole`](crate::test_support::ConnectBlackHole): a listener whose accept queue
    /// is full leaves a further connect unanswered.
    #[tokio::test]
    async fn a_reqwest_connect_timeout_is_timeout() {
        bounded(async {
            let hole = crate::test_support::ConnectBlackHole::open().await;
            let addr = hole.addr;
            let reqwest_error = reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_millis(300))
                .build()
                .expect("client")
                .post(format!("http://{addr}/mcp"))
                .send()
                .await
                .expect_err("the connect is never answered");
            assert!(
                reqwest_error.is_connect() && reqwest_error.is_timeout(),
                "precondition: {reqwest_error:?}"
            );
            let err = transport_error(StreamableHttpError::Client(reqwest_error));
            assert_eq!(classify("t", &err).kind(), ToolFailureKind::Timeout);
        })
        .await
    }

    #[tokio::test]
    async fn a_refused_reqwest_connect_is_unreachable() {
        bounded(async {
            let addr = std::net::TcpListener::bind("127.0.0.1:0")
                .expect("bind")
                .local_addr()
                .expect("addr");
            let reqwest_error = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("client")
                .post(format!("http://{addr}/mcp"))
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .expect_err("nothing listens");
            assert!(
                reqwest_error.is_connect() && !reqwest_error.is_timeout(),
                "precondition: {reqwest_error:?}"
            );
            let err = transport_error(StreamableHttpError::Client(reqwest_error));
            let classified = classify("t", &err);
            assert_eq!(classified.kind(), ToolFailureKind::Unreachable);
            assert!(
                classified.upstream.is_none(),
                "only a JSON-RPC error carries an upstream message"
            );
        })
        .await
    }

    /// The timeout path through `fail` (not `classify`), over the real transport: no upstream
    /// message either.
    #[tokio::test]
    async fn a_call_timeout_carries_no_upstream_message() {
        bounded(async {
            use crate::test_support::{FakeMcpHttp, FakeMcpMode, FakeMcpUrlShape};
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["bill_revenue"]).await;
            let config = McpConfig {
                tool_call_timeout_ms: std::num::NonZeroU64::new(300).expect("non-zero"),
                ..McpConfig::default()
            };
            let client = McpClient::connect_http(&fake.url, &config)
                .await
                .expect("handshake");
            fake.set_mode(FakeMcpMode::Hang);
            let err = client
                .handle()
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await
                .expect_err("a hung call times out");
            assert_eq!(err.kind(), ToolFailureKind::Timeout);
            assert!(err.upstream.is_none());
        })
        .await
    }

    /// The lifecycle is `Auto`: `server/discover` first; a legacy server (here the fake, which
    /// answers it as the rmcp 0.17 datacenter-mcp does: `422`, "expect initialize request") gets
    /// the `initialize` handshake at `2025-11-25`, and the client works. The plain `initialize`
    /// lifecycle would send no `server/discover`.
    #[tokio::test]
    async fn connect_probes_server_discover_then_falls_back_to_the_initialize_handshake() {
        bounded(async {
            use crate::test_support::{FakeMcpHttp, FakeMcpUrlShape};
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["bill_revenue"]).await;
            let started = std::time::Instant::now();
            let client = McpClient::connect_http(&fake.url, &McpConfig::default())
                .await
                .expect("handshake");
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "the fallback follows the rejection at once, not rmcp's 10 s probe timeout"
            );
            assert_eq!(fake.discovers(), 1, "probed with server/discover");
            assert_eq!(fake.initializes(), 1, "then the legacy handshake");
            assert_eq!(fake.init_protocol_version().as_deref(), Some("2025-11-25"));
            client
                .handle()
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await
                .expect("the client works after the fallback");
        })
        .await
    }

    #[test]
    fn only_invalid_params_tells_the_model_to_correct_its_arguments() {
        let invalid = classify("t", &protocol_error_with_code(-32602, "unknown field `x`"));
        let text = invalid.model_text("t");
        assert!(text.contains("do NOT repeat the same arguments"), "{text}");
        assert!(text.contains("unknown field `x`"), "{text}");

        for code in [-32603, -32601, -32000] {
            let other = classify("t", &protocol_error_with_code(code, "database is down"));
            assert_eq!(other.kind(), ToolFailureKind::Protocol { code });
            let text = other.model_text("t");
            assert!(!text.contains("Correct the arguments"), "{code}: {text}");
            assert!(!text.contains("do NOT repeat"), "{code}: {text}");
            assert!(text.contains(&code.to_string()), "{code}: {text}");
            assert!(text.contains("database is down"), "{code}: {text}");
            assert!(text.contains("NO data"), "{code}: {text}");
            assert!(text.contains("do NOT invent"), "{code}: {text}");
        }
    }

    /// rmcp 3.12's `ServiceError::TransportSend` declares `#[source]` (0.17's did not), and
    /// `StreamableHttpError` chains `#[from]`/`#[source]` errors below it; `error_chain` walks them
    /// and drops a source whose text its parent already printed.
    #[test]
    fn the_error_chain_walks_every_source_and_skips_repeated_text() {
        #[derive(Debug)]
        struct Layer(&'static str, Option<Box<Layer>>);
        impl fmt::Display for Layer {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for Layer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.1.as_deref().map(|e| e as _)
            }
        }
        let root = Layer("Connection refused (os error 61)", None);
        let middle = Layer("tcp connect error", Some(Box::new(root)));
        let top = Layer("send failed: tcp connect error", Some(Box::new(middle)));

        assert_eq!(
            error_chain(&top),
            "send failed: tcp connect error: Connection refused (os error 61)"
        );
    }

    /// Every arm of `classify`, against rmcp 3.12's own error values. `upstream` is whether the
    /// error keeps an [`UpstreamMessage`]: only a JSON-RPC error the *server* sent does — the two
    /// errors rmcp synthesises locally as `-32603` JSON-RPC errors do not.
    #[test]
    fn each_rmcp_error_arm_maps_to_its_kind() {
        use rmcp::transport::streamable_http_client::{
            AuthRequiredError, HttpStatusError, InsufficientScopeError,
        };
        let cases: Vec<(ServiceError, ToolFailureKind, bool)> = vec![
            (
                ServiceError::Timeout {
                    timeout: Duration::from_secs(1),
                },
                ToolFailureKind::Timeout,
                false,
            ),
            (
                ServiceError::TransportClosed,
                ToolFailureKind::Unreachable,
                false,
            ),
            (
                transport_error(StreamableHttpError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "reset by peer",
                ))),
                ToolFailureKind::Unreachable,
                false,
            ),
            (
                transport_error(StreamableHttpError::TransportChannelClosed),
                ToolFailureKind::Unreachable,
                false,
            ),
            (
                transport_error(StreamableHttpError::SessionExpired),
                ToolFailureKind::SessionLost,
                false,
            ),
            (
                transport_error(StreamableHttpError::SessionRecoveryTimeout),
                ToolFailureKind::SessionLost,
                false,
            ),
            (
                transport_error(StreamableHttpError::ReinitializationFailed(
                    rmcp::ErrorData::internal_error("no", None),
                )),
                ToolFailureKind::SessionLost,
                false,
            ),
            (
                transport_error(StreamableHttpError::HttpStatus(HttpStatusError::new(
                    503,
                    Some("5".into()),
                ))),
                ToolFailureKind::ServerStatus { status: 503 },
                false,
            ),
            (
                transport_error(StreamableHttpError::HttpStatus(HttpStatusError::new(
                    429, None,
                ))),
                ToolFailureKind::ServerStatus { status: 429 },
                false,
            ),
            (
                transport_error(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                    "Bearer realm=\"r\"".into(),
                ))),
                ToolFailureKind::Unauthorized,
                false,
            ),
            (
                transport_error(StreamableHttpError::InsufficientScope(
                    InsufficientScopeError::new("Bearer scope=\"s\"".into(), Some("s".into())),
                )),
                ToolFailureKind::Unauthorized,
                false,
            ),
            // A 401 without a challenge: rmcp keeps the status only inside a string.
            (
                transport_error(StreamableHttpError::UnexpectedServerResponse(
                    "HTTP 401 Unauthorized: go away".into(),
                )),
                ToolFailureKind::Unclassified,
                false,
            ),
            (
                transport_error(StreamableHttpError::UnexpectedContentType(Some(
                    "text/plain".into(),
                ))),
                ToolFailureKind::Unclassified,
                false,
            ),
            (
                transport_error(StreamableHttpError::UnexpectedEndOfStream),
                ToolFailureKind::Unclassified,
                false,
            ),
            (
                ServiceError::UnexpectedResponse,
                ToolFailureKind::Unclassified,
                false,
            ),
            (
                ServiceError::Cancelled { reason: None },
                ToolFailureKind::Unclassified,
                false,
            ),
            (
                protocol_error_with_code(-32603, "m"),
                ToolFailureKind::Protocol { code: -32603 },
                true,
            ),
            // What rmcp's streamable-HTTP worker sends the caller, as a JSON-RPC error, when the
            // SSE stream of an in-flight request ends with a 404, or the session is re-initialised
            // before the answer arrived. Not the server's words: no upstream message.
            (
                protocol_error_with_code(-32603, "Session expired (HTTP 404)"),
                ToolFailureKind::SessionLost,
                false,
            ),
            (
                protocol_error_with_code(
                    -32603,
                    "streamable HTTP session was re-initialized before the response arrived",
                ),
                ToolFailureKind::SessionLost,
                false,
            ),
            // The same words with another code, or with `data`, are the server's own.
            (
                protocol_error_with_code(-32602, "Session expired (HTTP 404)"),
                ToolFailureKind::Protocol { code: -32602 },
                true,
            ),
            (
                ServiceError::McpError(rmcp::ErrorData::internal_error(
                    "Session expired (HTTP 404)",
                    Some(serde_json::json!({"x": 1})),
                )),
                ToolFailureKind::Protocol { code: -32603 },
                true,
            ),
        ];
        for (err, expected, upstream) in cases {
            let label = err.to_string();
            let classified = classify("t", &err);
            assert_eq!(classified.kind(), expected, "{label}");
            assert_eq!(classified.upstream.is_some(), upstream, "{label}");
        }
    }

    /// Text the *server* wrote that rmcp carries inside a transport error — a non-JSON-RPC body,
    /// a `WWW-Authenticate` challenge, the message of a failed re-handshake — is not copied into
    /// the log line: a server echoing the request path or query there would put the endpoint's
    /// secrets into our log, and `redact_urls` only catches `scheme://…`. The HTTP status that
    /// leads such a body stays.
    /// C1. Every rmcp 3.12.1 error value we can construct — each `StreamableHttpError` variant
    /// inside a `TransportSend`, each other `ServiceError` variant, and a transport error of
    /// another type — with a marker in every position the server controls: `log_detail_of`
    /// never carries the marker, and the allow-listed variants still carry their own words (a
    /// refused connect still says `refused`). rmcp's enums are `#[non_exhaustive]`, so a
    /// variant added by a later rmcp cannot be listed here; it falls to the default arm, which
    /// `Deserialize`, `TokioJoinError` and `Cancelled` exercise.
    #[tokio::test]
    async fn no_rmcp_error_value_puts_server_text_into_the_log_detail() {
        use rmcp::transport::streamable_http_client::{
            AuthRequiredError, HttpStatusError, InsufficientScopeError, SseError,
        };
        const M: &str = "SRVMARK/p4th/mcp?token=t0kmark";
        let leaks = |detail: &str| detail.contains("SRVMARK") || detail.contains("t0kmark");

        let refused = bounded(async {
            let addr = std::net::TcpListener::bind("127.0.0.1:0")
                .expect("bind")
                .local_addr()
                .expect("addr");
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("client")
                .post(format!("http://{addr}/mcp"))
                .send()
                .await
                .expect_err("nothing listens")
        })
        .await;
        let join_error = tokio::spawn(async move { panic!("{M}") })
            .await
            .expect_err("the task panicked");
        #[derive(Debug, serde::Deserialize)]
        enum Shape {
            #[allow(dead_code)]
            Known,
        }
        let serde_error =
            serde_json::from_str::<Shape>(&format!("\"{M}\"")).expect_err("unknown variant");
        assert!(serde_error.to_string().contains("SRVMARK"), "precondition");

        // (error, words the logged detail must keep). A `None` means the variant is withheld.
        let allowed: Vec<(ServiceError, &str)> = vec![
            (
                transport_error(StreamableHttpError::Client(refused)),
                "refused",
            ),
            (
                transport_error(StreamableHttpError::Sse(SseError::InvalidLine)),
                "invalid line",
            ),
            (
                transport_error(StreamableHttpError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "reset by peer",
                ))),
                "reset by peer",
            ),
            (
                // `Retry-After` is the server's text; only the status is displayed.
                transport_error(StreamableHttpError::HttpStatus(HttpStatusError::new(
                    503,
                    Some(M.to_string()),
                ))),
                "HTTP 503",
            ),
            (
                transport_error(StreamableHttpError::UnexpectedEndOfStream),
                "unexpected end of stream",
            ),
            (
                transport_error(StreamableHttpError::ResponseBodyTooLarge { max_size: 4096 }),
                "4096",
            ),
            (
                transport_error(StreamableHttpError::ServerDoesNotSupportSse),
                "does not support SSE",
            ),
            (
                transport_error(StreamableHttpError::ServerDoesNotSupportDeleteSession),
                "delete session",
            ),
            (
                transport_error(StreamableHttpError::TransportChannelClosed),
                "channel closed",
            ),
            (
                transport_error(StreamableHttpError::MissingSessionIdInResponse),
                "Missing session id",
            ),
            (
                transport_error(StreamableHttpError::ReservedHeaderConflict(
                    "mcp-session-id".to_string(),
                )),
                "mcp-session-id",
            ),
            (
                transport_error(StreamableHttpError::SessionExpired),
                "Session expired",
            ),
            (
                transport_error(StreamableHttpError::SessionRecoveryTimeout),
                "recovery timed out",
            ),
            (
                transport_error(StreamableHttpError::ControlRequestTimeout),
                "Control POST timed out",
            ),
            (
                ServiceError::Timeout {
                    timeout: Duration::from_secs(3),
                },
                "request timeout",
            ),
            (ServiceError::TransportClosed, "Transport closed"),
            (ServiceError::UnexpectedResponse, "Unexpected response type"),
            (ServiceError::SubscriptionLagged { capacity: 7 }, "7"),
            (
                ServiceError::InputRequiredRoundsExceeded { max_rounds: 5 },
                "5 MRTR rounds",
            ),
            (
                ServiceError::ListPaginationExceeded { max_pages: 9 },
                "9 pages",
            ),
        ];
        for (err, kept) in &allowed {
            let detail = log_detail_of(err);
            assert!(!leaks(&detail), "{detail}");
            assert!(detail.contains(kept), "`{kept}` missing: {detail}");
            assert!(!detail.contains("withheld"), "allow-listed: {detail}");
        }

        let (sender, receiver) =
            futures::channel::mpsc::channel::<rmcp::model::ClientJsonRpcMessage>(0);
        drop(receiver);
        let mut sender = sender;
        let send_error = sender
            .try_send(rmcp::model::ClientJsonRpcMessage::notification(
                rmcp::model::ClientNotification::InitializedNotification(Default::default()),
            ))
            .expect_err("the receiver is gone")
            .into_send_error();
        type OtherTransport = rmcp::transport::sink_stream::SinkStreamTransport<
            futures::channel::mpsc::Sender<rmcp::model::ClientJsonRpcMessage>,
            futures::stream::Empty<rmcp::model::ServerJsonRpcMessage>,
        >;
        let other_transport =
            ServiceError::TransportSend(rmcp::transport::DynamicTransportError::new::<
                OtherTransport,
                RoleClient,
            >(send_error));

        let withheld: Vec<(ServiceError, &str)> = vec![
            (
                transport_error(StreamableHttpError::UnexpectedServerResponse(
                    format!("HTTP 418 I'm a teapot: {M}").into(),
                )),
                "HTTP 418",
            ),
            (
                transport_error(StreamableHttpError::UnexpectedServerResponse(
                    format!("could not parse JSON response as ServerJsonRpcMessage: {M}").into(),
                )),
                "unexpected server response",
            ),
            (
                transport_error(StreamableHttpError::UnexpectedContentType(Some(format!(
                    "text/html; p={M}"
                )))),
                "unexpected content type",
            ),
            (
                transport_error(StreamableHttpError::AuthRequired(AuthRequiredError::new(
                    format!("Bearer realm=\"{M}\""),
                ))),
                "authorization required",
            ),
            (
                transport_error(StreamableHttpError::InsufficientScope(
                    InsufficientScopeError::new(format!("Bearer scope=\"{M}\""), None),
                )),
                "insufficient scope",
            ),
            (
                transport_error(StreamableHttpError::ReinitializationFailed(
                    rmcp::ErrorData::new(
                        rmcp::model::ErrorCode(-32001),
                        M.to_string(),
                        Some(serde_json::json!({ "detail": M })),
                    ),
                )),
                "-32001",
            ),
            (
                transport_error(StreamableHttpError::Deserialize(serde_error)),
                "not audited",
            ),
            (
                transport_error(StreamableHttpError::TokioJoinError(join_error)),
                "not audited",
            ),
            (
                ServiceError::Cancelled {
                    reason: Some(M.to_string()),
                },
                "not audited",
            ),
            (other_transport, "unexpected type"),
        ];
        for (err, kept) in &withheld {
            // Precondition: rmcp's own rendering of the value carries the marker (except where
            // the value has no server text slot to show).
            let detail = log_detail_of(err);
            assert!(!leaks(&detail), "{detail}");
            assert!(detail.contains(kept), "`{kept}` missing: {detail}");
            assert!(detail.contains("withheld"), "{detail}");
        }
        // Precondition: the values really carry the marker where rmcp renders them.
        for (err, _) in withheld.iter().take(9) {
            assert!(leaks(&error_chain(err)), "no marker to withhold: {err}");
        }

        // `McpError` is the server's JSON-RPC error: logged by design (then redacted, escaped
        // and capped by `log_detail`).
        let mcp = ServiceError::McpError(rmcp::ErrorData::new(
            rmcp::model::ErrorCode(-32000),
            "database is down".to_string(),
            None,
        ));
        assert!(log_detail_of(&mcp).contains("database is down"));
    }

    #[test]
    fn redaction_replaces_normalized_and_raw_url_shapes_wholesale() {
        // What reqwest prints for a configured `http://127.0.0.1:80/secret/mcp/?token=t0k`: the
        // default port is gone, so a literal match against the configured string would miss it.
        for text in [
            "error sending request for url (http://127.0.0.1/secret/mcp/?token=t0k)",
            "error sending request for url (http://127.0.0.1:80/secret/mcp?token=t0k)",
            "error sending request for url (HTTPS://internal.example:8443/secret/mcp/)",
            "url: \"http://localhost:5555/secret/mcp?token=t0k\", source: hyper",
        ] {
            let redacted = redact_urls(text);
            assert!(!redacted.contains("secret"), "{redacted}");
            assert!(!redacted.contains("t0k"), "{redacted}");
            assert!(
                !redacted.to_ascii_lowercase().contains("http"),
                "{redacted}"
            );
            assert!(redacted.contains(REDACTED_URL), "{redacted}");
        }
    }

    #[tokio::test]
    async fn a_real_reqwest_error_for_a_default_port_url_is_classified_and_redacted() {
        bounded(async {
            // A genuine reqwest error for a URL with an explicit default port, wrapped exactly as
            // rmcp's streamable-HTTP worker wraps it, to check redaction of reqwest's normalized URL.
            // Offline, but its kind is NOT deterministic: the 1 ns timer races a connect to :80
            // (refused, or accepted if something listens), so only "classified, and redacted" is
            // asserted here. The kinds are pinned deterministically by
            // `a_reqwest_timeout_on_an_open_connection_is_timeout` and
            // `a_refused_reqwest_connect_is_unreachable`.
            let reqwest_error = reqwest::Client::new()
                .post("http://127.0.0.1:80/pathsecret/mcp/?token=tokensecret")
                .timeout(Duration::from_nanos(1))
                .send()
                .await
                .expect_err("a 1 ns timeout cannot succeed");
            let raw = format!("{reqwest_error:#}");
            assert!(
                raw.contains("pathsecret"),
                "precondition: reqwest prints the URL: {raw}"
            );
            assert!(
                !raw.contains(":80/"),
                "precondition: reqwest drops the default port: {raw}"
            );

            type Transport = StreamableHttpClientTransport<reqwest::Client>;
            let err = ServiceError::TransportSend(rmcp::transport::DynamicTransportError::new::<
                Transport,
                RoleClient,
            >(StreamableHttpError::Client(
                reqwest_error,
            )));
            let classified = classify("bill_revenue", &err);
            let log_line = log_detail(&log_detail_of(&err));
            assert!(log_line.contains("[redacted-url]"), "{log_line}");
            assert!(!log_line.contains("pathsecret"), "{log_line}");
            assert!(!log_line.contains("tokensecret"), "{log_line}");
            for rendered in [
                classified.model_text("bill_revenue"),
                classified.summary().to_string(),
                format!("{classified:?}"),
            ] {
                assert!(!rendered.contains("pathsecret"), "{rendered}");
                assert!(!rendered.contains("reqwest"), "{rendered}");
                assert!(
                    !rendered.to_ascii_lowercase().contains("http"),
                    "{rendered}"
                );
            }
        })
        .await
    }

    #[test]
    fn upstream_message_is_truncated_on_a_char_boundary_and_data_is_dropped() {
        // 499 ASCII chars then multi-byte chars straddling the limit.
        let long = format!(
            "{}{}",
            "a".repeat(UPSTREAM_MESSAGE_MAX_CHARS - 1),
            "電力".repeat(10)
        );
        let err = classify(
            "bill_revenue",
            &ServiceError::McpError(protocol_error(long.clone())),
        );
        assert_eq!(err.kind(), ToolFailureKind::Protocol { code: -32602 });
        let upstream = err
            .upstream
            .as_ref()
            .expect("a JSON-RPC error keeps its message");
        assert!(upstream.truncated);
        assert_eq!(upstream.text.chars().count(), UPSTREAM_MESSAGE_MAX_CHARS);
        assert!(upstream.text.ends_with('電'));
        assert!(!upstream.text.contains('力'));

        let text = err.model_text("bill_revenue");
        assert!(text.contains(&upstream.text), "{text}");
        assert!(text.contains("(truncated)"), "{text}");
        assert!(!text.contains("data member"), "{text}");
        assert!(text.contains("-32602"), "{text}");
        // The static summary never carries it.
        assert!(!err.summary().contains("aaaaa"));

        // A short message is passed whole and not marked truncated.
        let short = classify(
            "bill_revenue",
            &ServiceError::McpError(protocol_error("unknown parameter `metric`".into())),
        );
        let text = short.model_text("bill_revenue");
        assert!(text.contains("\"unknown parameter `metric`\""), "{text}");
        assert!(!text.contains("(truncated)"), "{text}");
    }

    #[test]
    fn every_kind_has_a_fixed_template_naming_the_tool_and_the_ref() {
        for kind in [
            ToolFailureKind::Unreachable,
            ToolFailureKind::Timeout,
            ToolFailureKind::Unclassified,
            ToolFailureKind::SessionLost,
            ToolFailureKind::Unauthorized,
            ToolFailureKind::ServerStatus { status: 502 },
            ToolFailureKind::Protocol { code: -32602 },
        ] {
            let err = ToolCallError::new(kind, None);
            let text = err.model_text("bill_revenue");
            assert!(text.contains("`bill_revenue`"), "{text}");
            assert!(text.contains(err.ref_id().as_str()), "{text}");
            assert!(text.contains("NO data"), "{text}");
            assert!(text.contains("do NOT invent"), "{text}");
        }
        let ref_id = ErrorRef::generate();
        assert!(ref_id.as_str().starts_with("mcp-"));
        assert_eq!(ref_id.as_str().len(), 16);
        assert_ne!(ref_id, ErrorRef::generate());
    }

    #[test]
    fn a_logged_tool_name_is_cut_at_200_chars() {
        // Pinned to the literal: changing the cap must fail a test.
        let name = "n".repeat(5_000);
        assert_eq!(log_field(&name), format!("{} …[cut]", "n".repeat(200)));
        let exact = "n".repeat(200);
        assert_eq!(log_field(&exact), exact);
    }

    /// The model's sentences, verbatim. A wording change must be a deliberate edit of these
    /// strings — they are what the model is told to do (and not to do) after a failure.
    #[test]
    fn the_model_text_of_every_kind_is_exactly_the_golden_sentence() {
        const TAIL: &str = "If it fails again, do NOT invent or estimate the missing figures — \
                            call the other granted tools, then state plainly which data could \
                            not be retrieved.";
        let retry = |what: &str| {
            format!(
                "{what}, so this call returned NO data and nothing was recorded (error ref REF). \
                 You may call `bill_revenue` once more with the same arguments. {TAIL}"
            )
        };
        let invalid = |says: &str| {
            format!(
                "the data server rejected the arguments of this call to `bill_revenue` (error \
                 code -32602), so it returned NO data and nothing was recorded (error ref REF).\
                 {says} Correct the arguments according to that message and the tool's schema \
                 before calling `bill_revenue` again — do NOT repeat the same arguments. {TAIL}"
            )
        };
        let other = |says: &str| {
            format!(
                "the data server reported an error for this call to `bill_revenue` (error code \
                 -32603), so it returned NO data and nothing was recorded (error ref REF).\
                 {says} You may call `bill_revenue` once more, changing the arguments only if \
                 that message says they were the problem. {TAIL}"
            )
        };
        let cases: Vec<(ToolCallError, String)> = vec![
            (
                ToolCallError::new(ToolFailureKind::Unreachable, None),
                retry("the data server could not be reached"),
            ),
            (
                ToolCallError::new(ToolFailureKind::Timeout, None),
                retry("the data server did not answer in time"),
            ),
            (
                ToolCallError::new(ToolFailureKind::Unclassified, None),
                retry("the data server returned an unusable response"),
            ),
            (
                ToolCallError::new(ToolFailureKind::SessionLost, None),
                retry("the data server lost the session and it could not be re-established"),
            ),
            (
                ToolCallError::new(ToolFailureKind::Unauthorized, None),
                "the data server refused the credentials of this agent, so this call returned NO \
                 data and nothing was recorded (error ref REF). Calling `bill_revenue` again will \
                 not help: this data is unavailable for now, so do NOT invent or estimate the \
                 missing figures — call the other granted tools, then state plainly which data \
                 could not be retrieved."
                    .to_string(),
            ),
            (
                ToolCallError::new(ToolFailureKind::ServerStatus { status: 503 }, None),
                retry("the data server failed with error status 503"),
            ),
            (
                classify("t", &protocol_error_with_code(-32602, "unknown field `x`")),
                invalid(" The server's message: \"unknown field `x`\"."),
            ),
            (
                classify("t", &protocol_error_with_code(-32603, "database is down")),
                other(" The server's message: \"database is down\"."),
            ),
            (
                ToolCallError::new(ToolFailureKind::Protocol { code: -32602 }, None),
                invalid(""),
            ),
            (
                ToolCallError::new(ToolFailureKind::Protocol { code: -32603 }, None),
                other(""),
            ),
        ];
        for (err, golden) in cases {
            let golden = golden.replace("REF", err.ref_id().as_str());
            assert_eq!(err.model_text("bill_revenue"), golden, "{err:?}");
        }
    }

    /// The static summaries, verbatim (they reach the HTTP response and audit through `McpTool`'s
    /// fatal error), and each one distinct.
    #[test]
    fn every_kind_has_its_own_static_summary() {
        let cases = [
            (
                ToolFailureKind::Unreachable,
                "the data server could not be reached",
            ),
            (
                ToolFailureKind::Timeout,
                "the data server did not answer in time",
            ),
            (
                ToolFailureKind::Protocol { code: -32603 },
                "the data server reported an error",
            ),
            (
                ToolFailureKind::SessionLost,
                "the data server lost the session",
            ),
            (
                ToolFailureKind::Unauthorized,
                "the data server refused the credentials",
            ),
            (
                ToolFailureKind::ServerStatus { status: 500 },
                "the data server failed with an error status",
            ),
            (
                ToolFailureKind::Unclassified,
                "the data server returned an unusable response",
            ),
        ];
        for (kind, summary) in cases {
            assert_eq!(
                ToolCallError::new(kind, None).summary(),
                summary,
                "{kind:?}"
            );
        }
        let distinct: std::collections::HashSet<_> = cases.iter().map(|(_, s)| *s).collect();
        assert_eq!(distinct.len(), cases.len());
    }

    #[test]
    fn an_empty_upstream_message_adds_no_clause() {
        for message in ["", "   ", "\n\t\u{200b}"] {
            for code in [-32602, -32603] {
                let err = classify("t", &protocol_error_with_code(code, message));
                assert!(err.upstream.is_some(), "a JSON-RPC error keeps its message");
                let bare = ToolCallError::new(ToolFailureKind::Protocol { code }, None);
                let text = err.model_text("t");
                assert!(
                    !text.contains("The server's message"),
                    "{code} {message:?}: {text}"
                );
                assert_eq!(
                    text,
                    bare.model_text("t")
                        .replace(bare.ref_id().as_str(), err.ref_id().as_str()),
                    "{code} {message:?}"
                );
            }
        }
    }
}
