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

//! Test-only fixtures for tests that need a served [`Router`](axum::Router).
//!
//! [`build_router`](crate::server::route::build_router) takes an [`AppState`], whose tool catalog
//! holds [`McpHandle`]s wrapping a private rmcp `Peer<RoleClient>` that only a completed MCP
//! handshake produces.
//!
//! [`stub_mcp`] stands TWO stub MCP servers up on `tokio::io::duplex` pairs — [`FIXTURE_SERVERS`]:
//! `datacenter` and `eng`, advertising the same tool names — so every handshake completes in
//! memory with no live server and no network, and every tool call a router-level test makes
//! crosses the multi-server catalog (a call routed by its bare wire name, or to the wrong server,
//! shows up in the per-server counts). A stub fails the test (on drop) if it was sent a name it
//! does not advertise — e.g. a prefixed name on the wire. [`app_state`] wraps it into a full
//! `AppState`.
//!
//! Everything here is `#[cfg(test)]` and lives behind dev-dependencies, so none of it reaches the
//! shipped binary.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, ServiceExt};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Layer as _, SubscriberExt};

use crate::appstate::{AppRuntime, AppState, LlmDefaults, PromptBank};
use crate::config::AppConfig;
use crate::mcp_client::{ClientEvents, McpClient, McpHandle, ProbeSignal};
use crate::mcp_topology::ServerName;
use crate::runtime::audit::{AuditFailurePolicy, NoopAuditSink};
use crate::runtime::config::RuntimeConfig;
use crate::runtime::input::pipeline::InputPipeline;
use crate::runtime::registry::BuiltinRegistry;
use crate::server::falcon::{
    FalconHosts, Permissions, PermissionsFailure, PermissionsProvider, PermissionsResult,
};
use crate::tool_catalog::{ServerListing, ToolCatalog};

/// The single (default) Falcon host every test `AppState` is configured with.
pub(crate) const TEST_FALCON_HOST: &str = "https://falcon.test";

/// The two servers of the default stub setup ([`stub_mcp_with_tools`]).
pub(crate) const FIXTURE_SERVERS: [&str; 2] = ["datacenter", "eng"];

/// Every wire name the shipped `config/config.toml` grants (all on server `datacenter`): the six
/// starcharger tools, then the six 星星電力 ones.
pub(crate) const SHIPPED_TOOLS: [&str; 12] = [
    "bill_revenue",
    "bill_charge",
    "member_analysis",
    "business_metrics",
    "station_revenue_ranking",
    "bill_member_analysis",
    "ss_sunshine_hours",
    "ss_energy_storage",
    "ss_power_wheeling",
    "ss_power_pipeline",
    "ss_btm_projects",
    "ss_ftm_projects",
];

/// What one stub server saw: every `tools/call` name, and the ones it does not advertise.
#[derive(Clone, Default)]
struct StubRecord {
    received: Arc<StdMutex<Vec<String>>>,
    violations: Arc<StdMutex<Vec<String>>>,
}

impl StubRecord {
    fn received(&self) -> Vec<String> {
        self.received.lock().expect("stub record lock").clone()
    }

    fn violations(&self) -> Vec<String> {
        self.violations.lock().expect("stub record lock").clone()
    }
}

/// The stub MCP server. It advertises a caller-supplied tool set and returns deterministic text
/// for each call, while still using the production rmcp client path over an in-memory transport.
/// A call naming a tool it does not advertise (a prefixed name sent on the wire, say) is answered
/// with a JSON-RPC error and recorded as a violation, which fails the test when the session drops.
#[derive(Clone)]
struct StubMcpServer {
    tools: Arc<Vec<Tool>>,
    record: StubRecord,
}

impl ServerHandler for StubMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::default()
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_
    {
        std::future::ready(Ok(ListToolsResult::with_all_items(
            self.tools.as_ref().clone(),
        )))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResponse, rmcp::ErrorData>> + Send + '_
    {
        let name = request.name.to_string();
        self.record
            .received
            .lock()
            .expect("stub record lock")
            .push(name.clone());
        if !self.tools.iter().any(|tool| tool.name.as_ref() == name) {
            self.record
                .violations
                .lock()
                .expect("stub record lock")
                .push(name.clone());
            return std::future::ready(Err(rmcp::ErrorData::invalid_params(
                format!("stub does not advertise {name}"),
                None,
            )));
        }
        let text = format!("stub data for {name}");
        std::future::ready(Ok(
            CallToolResult::success(vec![ContentBlock::text(text)]).into()
        ))
    }
}

/// The default stub setup: two live in-memory MCP servers ([`FIXTURE_SERVERS`]) and the
/// [`ToolCatalog`] over them.
///
/// Hold this for as long as the catalog is used: dropping it tears the duplex pairs down, which
/// ends the sessions. Dropping it also fails the test if either stub was sent a name it does not
/// advertise.
pub(crate) struct StubMcpSession {
    /// The `datacenter` server's call handle (tests that call it directly, by wire name).
    pub(crate) handle: McpHandle,
    /// The catalog over both servers.
    pub(crate) catalog: Arc<ToolCatalog>,
    datacenter: Option<StubRecord>,
    eng: StubRecord,
    _clients: Vec<McpClient>,
}

/// Stand up the default stub setup with no tools.
pub(crate) async fn stub_mcp() -> StubMcpSession {
    stub_mcp_with_tools(std::iter::empty::<String>()).await
}

/// Stand up the default stub setup: `datacenter` and `eng` both advertise exactly `tool_names`
/// (a collision on every name), so `datacenter__x` and `eng__x` are two catalog entries and a
/// call routed to the wrong one is counted on the wrong server.
pub(crate) async fn stub_mcp_with_tools<I, S>(tool_names: I) -> StubMcpSession
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    stub_mcp_with_conventions(tool_names, [None, None]).await
}

/// [`stub_mcp_with_tools`], with `conventions` as the `datacenter` and `eng` servers' handshake
/// instructions (in [`FIXTURE_SERVERS`] order).
pub(crate) async fn stub_mcp_with_conventions<I, S>(
    tool_names: I,
    conventions: [Option<&str>; 2],
) -> StubMcpSession
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let names: Vec<String> = tool_names.into_iter().map(Into::into).collect();
    let (datacenter_client, datacenter) = stub_server(&names).await;
    let handle = datacenter_client.handle();
    let mut session = stub_mcp_beside(handle, names, Some(datacenter_client), conventions).await;
    session.datacenter = Some(datacenter);
    session
}

/// The default stub setup with `datacenter` being `datacenter` — e.g. a real HTTP handle onto a
/// [`FakeMcpHttp`] — and an in-memory `eng` stub advertising the same names. `datacenter` must
/// answer `tools/list` now.
pub(crate) async fn stub_mcp_over(datacenter: McpHandle) -> StubMcpSession {
    let names: Vec<String> = datacenter
        .list_tools_unbounded()
        .await
        .expect("the datacenter upstream lists its tools")
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    let mut session = stub_mcp_beside(datacenter.clone(), names, None, [None, None]).await;
    session.handle = datacenter;
    session
}

async fn stub_mcp_beside(
    datacenter: McpHandle,
    names: Vec<String>,
    datacenter_client: Option<McpClient>,
    conventions: [Option<&str>; 2],
) -> StubMcpSession {
    let (eng_client, eng) = stub_server(&names).await;
    let mut listings = Vec::new();
    for ((name, handle), conventions) in [
        (FIXTURE_SERVERS[0], datacenter.clone()),
        (FIXTURE_SERVERS[1], eng_client.handle()),
    ]
    .into_iter()
    .zip(conventions)
    {
        let tools = handle
            .list_tools_unbounded()
            .await
            .expect("a stub lists its tools");
        listings.push(ServerListing {
            name: ServerName::parse(name).expect("fixture server name"),
            handle,
            tools,
            conventions: conventions.map(str::to_string),
        });
    }
    let mut clients = vec![eng_client];
    clients.extend(datacenter_client);
    StubMcpSession {
        handle: datacenter,
        catalog: Arc::new(ToolCatalog::build(listings)),
        datacenter: None,
        eng,
        _clients: clients,
    }
}

/// One in-memory stub server advertising `names`, and a client connected to it.
async fn stub_server(names: &[String]) -> (McpClient, StubRecord) {
    let record = StubRecord::default();
    let server_handler = StubMcpServer {
        tools: Arc::new(names.iter().cloned().map(stub_tool).collect()),
        record: record.clone(),
    };
    let (server_io, client_io) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        // A stub server that loses its transport is not a test failure: the client half may finish
        // and drop its end first. Swallow it rather than panicking inside the task.
        if let Ok(running) = server_handler.serve(server_io).await {
            let _ = running.waiting().await;
        }
    });
    // `ClientEvents` is the client handler production uses, so the client half is the shipped
    // path, only over a different transport.
    let probe = ProbeSignal::default();
    let service = ClientEvents::new(probe.clone())
        .serve(client_io)
        .await
        .expect("in-memory MCP handshake should succeed");
    (
        McpClient::from_service_for_tests(service, &crate::config::McpConfig::default(), probe)
            .await,
        record,
    )
}

impl StubMcpSession {
    /// `tools/call`s the in-memory `datacenter` stub received (0 when `datacenter` is not a stub).
    pub(crate) fn tool_calls(&self) -> usize {
        self.datacenter_calls().len()
    }

    /// The names the in-memory `datacenter` stub received, in order.
    pub(crate) fn datacenter_calls(&self) -> Vec<String> {
        self.datacenter
            .as_ref()
            .map(StubRecord::received)
            .unwrap_or_default()
    }

    /// The names the `eng` stub received, in order.
    pub(crate) fn eng_calls(&self) -> Vec<String> {
        self.eng.received()
    }
}

impl Drop for StubMcpSession {
    fn drop(&mut self) {
        if thread::panicking() {
            return;
        }
        let mut violations = self.eng.violations();
        if let Some(datacenter) = &self.datacenter {
            violations.extend(datacenter.violations());
        }
        assert!(
            violations.is_empty(),
            "a stub MCP server was sent names it does not advertise (a prefixed name on the \
             wire?): {violations:?}"
        );
    }
}

fn stub_tool(name: String) -> Tool {
    Tool::new(
        name,
        "deterministic test data tool",
        Arc::new(
            serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": true
            })
            .as_object()
            .expect("stub schema is an object")
            .clone(),
        ),
    )
}

/// How a [`in_memory_client`] stub answers `tools/list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StubListing {
    /// At once.
    Answer,
    /// After this delay (tokio time, so a paused clock advances it).
    After(Duration),
    /// Never.
    Never,
    /// At once, with a JSON-RPC `invalid_params` error carrying this message.
    Error(&'static str),
}

/// What a [`StubControl`] stub does and has seen; shared with the test that holds the control.
struct StubControlState {
    tools: Vec<String>,
    listing: StubListing,
    instructions: Option<String>,
    /// `tools/call` answers with rmcp's session-expired notice (→ `SessionLost`).
    calls_lose_session: bool,
    /// The n-th `tools/call` (from 0) answers after n × this (tokio time): calls in flight
    /// together fail one after another, straddling a probe.
    call_stagger: Duration,
    /// Every `tools/call` answers after this (tokio time), before the stagger.
    call_delay: Duration,
    /// Every second `tools/list` (the 2nd, 4th, …, counted across sessions) fails.
    fail_every_second_list: bool,
    /// Each new session is sent `notifications/tools/list_changed` right after its handshake.
    notify_after_connect: bool,
    /// A connect fails at once (no server is started).
    refuse_connect: bool,
    /// A connect waits this long (tokio time) before its handshake.
    connect_delay: Option<Duration>,
    connects: usize,
    lists: usize,
    calls: usize,
    /// The live sessions' server peers (for `notifications/tools/list_changed`).
    peers: Vec<rmcp::Peer<RoleServer>>,
}

/// A handle onto in-memory stub servers a test can change while they run: their tool list, how
/// `tools/list` answers, whether `tools/call` loses the session; and that counts `tools/list` and
/// `tools/call` across every session opened through it ([`in_memory_client_with`]).
#[derive(Clone)]
pub(crate) struct StubControl(Arc<StdMutex<StubControlState>>);

impl StubControl {
    pub(crate) fn new(tools: &[&str], listing: StubListing, instructions: Option<&str>) -> Self {
        Self(Arc::new(StdMutex::new(StubControlState {
            tools: tools.iter().map(|t| (*t).to_string()).collect(),
            listing,
            instructions: instructions.map(str::to_string),
            calls_lose_session: false,
            call_stagger: Duration::ZERO,
            call_delay: Duration::ZERO,
            fail_every_second_list: false,
            notify_after_connect: false,
            refuse_connect: false,
            connect_delay: None,
            connects: 0,
            lists: 0,
            calls: 0,
            peers: Vec::new(),
        })))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, StubControlState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn set_tools(&self, tools: &[&str]) {
        self.state().tools = tools.iter().map(|t| (*t).to_string()).collect();
    }

    pub(crate) fn set_listing(&self, listing: StubListing) {
        self.state().listing = listing;
    }

    pub(crate) fn set_calls_lose_session(&self, lose: bool) {
        self.state().calls_lose_session = lose;
    }

    pub(crate) fn set_call_stagger(&self, step: Duration) {
        self.state().call_stagger = step;
    }

    pub(crate) fn set_call_delay(&self, delay: Duration) {
        self.state().call_delay = delay;
    }

    pub(crate) fn set_fail_every_second_list(&self, fail: bool) {
        self.state().fail_every_second_list = fail;
    }

    pub(crate) fn set_notify_after_connect(&self, notify: bool) {
        self.state().notify_after_connect = notify;
    }

    pub(crate) fn set_refuse_connect(&self, refuse: bool) {
        self.state().refuse_connect = refuse;
    }

    pub(crate) fn set_connect_delay(&self, delay: Option<Duration>) {
        self.state().connect_delay = delay;
    }

    /// Connect attempts made through this control, refused ones included.
    pub(crate) fn connects(&self) -> usize {
        self.state().connects
    }

    /// `tools/list` requests received, every session together.
    pub(crate) fn lists(&self) -> usize {
        self.state().lists
    }

    /// `tools/call` requests received, every session together.
    pub(crate) fn calls(&self) -> usize {
        self.state().calls
    }

    /// Send `notifications/tools/list_changed` on every live session.
    pub(crate) async fn notify_list_changed(&self) {
        let peers = self.state().peers.clone();
        for peer in peers {
            let _ = peer.notify_tool_list_changed().await;
        }
    }
}

/// A stub server driven by its [`StubControl`].
#[derive(Clone)]
struct ListingStub {
    control: StubControl,
}

impl ServerHandler for ListingStub {
    fn get_info(&self) -> ServerConfig {
        match &self.control.state().instructions {
            Some(instructions) => ServerConfig::default().with_instructions(instructions.clone()),
            None => ServerConfig::default(),
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let (listing, tools) = {
            let mut state = self.control.state();
            state.lists += 1;
            if state.fail_every_second_list && state.lists.is_multiple_of(2) {
                return Err(rmcp::ErrorData::invalid_params(
                    "every second list fails",
                    None,
                ));
            }
            (state.listing, state.tools.clone())
        };
        match listing {
            StubListing::Answer => {}
            StubListing::After(delay) => tokio::time::sleep(delay).await,
            StubListing::Never => std::future::pending::<()>().await,
            StubListing::Error(message) => {
                return Err(rmcp::ErrorData::invalid_params(message, None));
            }
        }
        Ok(ListToolsResult::with_all_items(
            tools.into_iter().map(stub_tool).collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let (lose, wait) = {
            let mut state = self.control.state();
            let wait = state.call_delay + state.call_stagger * state.calls as u32;
            state.calls += 1;
            (state.calls_lose_session, wait)
        };
        tokio::time::sleep(wait).await;
        if lose {
            return Err(rmcp::ErrorData::internal_error(
                "Session expired (HTTP 404)",
                None,
            ));
        }
        let text = format!("stub data for {}", request.name);
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

/// An [`McpClient`](crate::mcp_client::McpClient) onto an in-memory stub server advertising
/// `tool_names` and `instructions`, whose `tools/list` answers as `listing` says, with `config`'s
/// call timeout. No socket is involved, so a test may pause tokio's clock.
pub(crate) async fn in_memory_client(
    tool_names: &[&str],
    listing: StubListing,
    instructions: Option<&str>,
    config: &crate::config::McpConfig,
    probe: ProbeSignal,
) -> anyhow::Result<crate::mcp_client::McpClient> {
    in_memory_client_with(
        &StubControl::new(tool_names, listing, instructions),
        config,
        probe,
    )
    .await
}

/// A new session onto a fresh in-memory stub server driven by `control`.
pub(crate) async fn in_memory_client_with(
    control: &StubControl,
    config: &crate::config::McpConfig,
    probe: ProbeSignal,
) -> anyhow::Result<crate::mcp_client::McpClient> {
    let (refuse, delay) = {
        let mut state = control.state();
        state.connects += 1;
        (state.refuse_connect, state.connect_delay)
    };
    if refuse {
        anyhow::bail!("stub connect refused");
    }
    if let Some(delay) = delay {
        tokio::time::sleep(delay).await;
    }
    let stub = ListingStub {
        control: control.clone(),
    };
    let (server_io, client_io) = tokio::io::duplex(4096);
    let peers = control.clone();
    tokio::spawn(async move {
        if let Ok(running) = stub.serve(server_io).await {
            let notify = {
                let mut state = peers.state();
                state.peers.push(running.peer().clone());
                state.notify_after_connect
            };
            if notify {
                let _ = running.peer().notify_tool_list_changed().await;
            }
            let _ = running.waiting().await;
        }
    });
    let service = ClientEvents::new(probe.clone()).serve(client_io).await?;
    Ok(crate::mcp_client::McpClient::from_service_for_tests(service, config, probe).await)
}

// ──── a fake MCP server over real loopback HTTP ────

/// How the [`FakeMcpHttp`] server answers `tools/call` (everything else — `initialize`,
/// `tools/list`, notifications — is always answered normally, so the handshake succeeds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FakeMcpMode {
    /// A normal `CallToolResult` with one text block.
    Healthy,
    /// A successful tool call carrying this fixture text.
    ToolText(String),
    /// `500 Internal Server Error`, `text/plain` body (carrying the path marker).
    Http500,
    /// `500 Internal Server Error`, `application/json` body that is not JSON-RPC
    /// (`{"error": "…"}`, the usual gateway shape).
    Http500Json,
    /// Read the request, then close the socket without answering.
    CloseWithoutAnswer,
    /// Answer normally, but only after this delay, with a plain JSON (non-SSE) response — the
    /// headers leave only when the result is ready.
    SlowJson(Duration),
    /// `401 Unauthorized` with a `WWW-Authenticate` challenge (carrying the token marker).
    Http401,
    /// Accept the request and never answer it (no response headers).
    Hang,
    /// Answer `200 OK` with `text/event-stream` headers and then never send anything — an SSE
    /// stream with no event, so no event id to resume from. Not what the datacenter MCP sends
    /// (see [`HangAfterPriming`](Self::HangAfterPriming)); kept as the stream rmcp cannot resume.
    HangAfterSseHeaders,
    /// What the rmcp 0.17 datacenter-mcp sends first on every request stream — `text/event-stream`
    /// headers and a priming event (`data:`, `id: 0`, `retry: <ms>`; the real server's retry is
    /// 3000 ms) — and then nothing. The client can resume this stream by event id.
    HangAfterPriming {
        /// The `retry` field of the priming event, in milliseconds.
        retry_ms: u64,
    },
    /// A healthy but slow SSE answer: the priming event, then a keep-alive comment every
    /// `keep_alive` (none if `None`) until `delay` has passed, then the result event. The real
    /// server sends keep-alives every 15 s.
    SlowSse {
        /// How long the tool takes.
        delay: Duration,
        /// The keep-alive interval, if any.
        keep_alive: Option<Duration>,
    },
    /// `200 OK`, `application/json`, a body that is not JSON.
    MalformedJson,
    /// `200 OK` with a `Content-Type` that is neither JSON nor SSE and echoes the endpoint's path
    /// and token markers (`text/html; p=/<path>/mcp?token=<token>`): server text in a header.
    HostileContentType,
    /// `404 Not Found` to every `tools/call`, whatever its session — what rmcp's own server answers
    /// once it has forgotten a session, and keeps answering after a new handshake (a server whose
    /// sessions do not survive; see [`FakeMcpHttp::forget_sessions`] for a one-off loss).
    SessionLost,
    /// A JSON-RPC error response with this `message` (and a `data` member that must be dropped).
    JsonRpcError {
        /// JSON-RPC error code.
        code: i32,
        /// Server-authored error message.
        message: String,
    },
    /// A successful JSON-RPC response whose `CallToolResult` has `isError: true` and this text —
    /// the tool ran and reported its own failure.
    ToolErrorResult(String),
    /// A redirect (`status`, e.g. `307`) to `target`, with an empty body. The redirected request
    /// is recorded (see [`FakeMcpHttp::moved_requests`]) and, when it is a `tools/call` with a live
    /// session, answered like [`Healthy`](Self::Healthy).
    Redirect {
        /// The redirect status.
        status: u16,
        /// Where the `Location` header points.
        target: FakeRedirectTarget,
    },
}

/// Where a [`FakeMcpMode::Redirect`] points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FakeRedirectTarget {
    /// `/<path-marker>/moved` on the same origin (scheme, host and port of the endpoint URL).
    SameOrigin,
    /// The same path on the same server, but under the other loopback host name (`localhost` for
    /// an endpoint on `127.0.0.1` and back): a different origin.
    CrossOrigin,
    /// The endpoint URL itself: every redirect is followed by another, for ever.
    Itself,
}

/// One request that reached a redirect target, as the fake saw it.
#[derive(Debug, Clone)]
pub(crate) struct FakeRecordedRequest {
    /// The request line's method, lowercase (`post`, `get`).
    pub(crate) method: String,
    /// The `Mcp-Session-Id` header, if any.
    pub(crate) session: Option<String>,
    /// The JSON body (`Null` if none or not JSON).
    pub(crate) body: serde_json::Value,
    /// The `Authorization` header, if any (lower-cased, as the whole head is).
    pub(crate) authorization: Option<String>,
}

/// Where the endpoint URL's two secrets sit, so a taint test can look for them anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FakeMcpUrlShape {
    /// `http://127.0.0.1:<port>/<path-marker>/mcp?token=<token-marker>`
    Plain,
    /// The same with a trailing slash on the path: `…/mcp/?token=…`
    TrailingSlash,
    /// `http://localhost:<port>/…` — a host name instead of an address.
    Localhost,
}

/// A fake MCP server on a real loopback TCP socket, speaking just enough streamable HTTP for the
/// production [`McpClient::connect_http`](crate::mcp_client::McpClient::connect_http) handshake,
/// `tools/list`, and a `tools/call` whose failure mode the test switches at will.
///
/// The URL carries two random markers — one in the path, one in a `token` query parameter — so
/// a test can assert that neither escapes into any outward artifact.
pub(crate) struct FakeMcpHttp {
    /// The endpoint URL handed to `connect_http`.
    pub(crate) url: String,
    /// The random marker in the URL path.
    pub(crate) path_marker: String,
    /// The random marker in the URL's `token` query parameter.
    pub(crate) token_marker: String,
    /// A random bearer token for a client of this fake to send (it is not checked, only recorded),
    /// so a taint test can look for it anywhere.
    pub(crate) bearer_marker: String,
    port: u16,
    state: Arc<FakeMcpState>,
    accept: StdMutex<Option<tokio::task::AbortHandle>>,
}

/// How the [`FakeMcpHttp`] server answers `initialize` (everything else about the handshake is
/// always normal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FakeInitMode {
    /// A normal answer with a fresh `Mcp-Session-Id`.
    Healthy,
    /// Accept the request and never answer it.
    Hang,
    /// `500 Internal Server Error`, `text/plain`.
    Http500,
    /// `500 Internal Server Error` after this delay.
    DelayedHttp500(Duration),
    /// What a stalled rmcp 0.17 handler looks like on the wire: `200 text/event-stream`, a
    /// priming event, then a keep-alive comment every interval and never an answer (counted in
    /// `hung_open`).
    PrimedKeepAlive(Duration),
    /// `server/discover` and `initialize` both answered `200 application/json` with a body that is
    /// not JSON-RPC and echoes the request line (path and `?token=` query) and the
    /// `Authorization` header, raw and percent-encoded: server text carrying every secret.
    EchoJson,
}

/// Everything the accept loop and the connection tasks share.
type FakeToolResponder = dyn Fn(&serde_json::Value) -> serde_json::Value + Send + Sync;

struct FakeMcpState {
    mode: StdMutex<FakeMcpMode>,
    init_mode: StdMutex<FakeInitMode>,
    /// `tools/call` requests that reached the server (any session, any answer).
    calls: AtomicUsize,
    /// `initialize` requests that reached the server.
    initializes: AtomicUsize,
    /// `server/discover` requests that reached the server.
    discovers: AtomicUsize,
    /// The `protocolVersion` the last `initialize` asked for.
    init_protocol_version: StdMutex<Option<String>>,
    /// `notifications/cancelled` messages that reached the server.
    cancellations: AtomicUsize,
    /// Hung `tools/call` requests whose connection the client has not closed yet.
    hung_open: AtomicUsize,
    /// Connections (of any kind) the client has open on the server right now.
    open_conns: AtomicUsize,
    /// When set, every notification POST (`notifications/cancelled` included) is read and never
    /// answered — a server that stalls control messages too.
    stall_notifications: std::sync::atomic::AtomicBool,
    /// How a `GET` with a live session is answered: `None` → `405` (no standalone stream, the
    /// default); `Some(keep_alive)` → an SSE stream with a priming event and then a keep-alive
    /// comment every `keep_alive` (none if `None`).
    standalone_stream: StdMutex<Option<Option<Duration>>>,
    /// `GET` requests that reached the server.
    gets: AtomicUsize,
    /// How `tools/list` stalls: `None` → it is answered; `Some(None)` → read and never answered,
    /// no bytes; `Some(Some(keep_alive))` → SSE headers, a priming event and a keep-alive every
    /// `keep_alive`, never an answer. Both stalls are counted in `hung_open`.
    stall_tools_list: StdMutex<Option<Option<Duration>>>,
    /// When set, `server/discover` is read and never answered (no bytes) instead of `422`.
    silent_discover: std::sync::atomic::AtomicBool,
    /// When set, `tools/list` is answered `400 text/plain` echoing the request line and the
    /// `Authorization` header (raw and percent-encoded).
    echo_tools_list: std::sync::atomic::AtomicBool,
    /// When set, a `tools/list` answer carries this `ttlMs` (SEP-2549): the client may treat the
    /// list as fresh that long — and rmcp's cache, unless turned off, keeps it after it expires.
    tools_list_ttl_ms: StdMutex<Option<u64>>,
    /// The `serverInfo` `(name, version)` the handshake answers with.
    server_info: StdMutex<(String, String)>,
    /// The parameters of every `tools/call` that reached the server, in order.
    called: StdMutex<Vec<serde_json::Value>>,
    tool_responder: StdMutex<Option<Arc<FakeToolResponder>>>,
    /// Session `DELETE`s that reached the server.
    deletes: AtomicUsize,
    /// When set, a `DELETE` is read and never answered.
    stall_deletes: std::sync::atomic::AtomicBool,
    /// Every request's method and `Authorization` header (lower-cased), in arrival order.
    authorizations: StdMutex<Vec<(String, Option<String>)>>,
    /// The endpoint URL's host (`127.0.0.1` or `localhost`).
    host: String,
    /// The port the fake listens on.
    port: u16,
    /// Requests that reached a redirect target (a path ending in `/moved`).
    moved: StdMutex<Vec<FakeRecordedRequest>>,
    /// Session ids issued and not forgotten; a request carrying any other id is answered `404`.
    sessions: StdMutex<std::collections::HashSet<String>>,
    next_session: AtomicUsize,
    conns: StdMutex<Vec<tokio::task::AbortHandle>>,
    tools: Vec<serde_json::Value>,
    path_marker: String,
    token_marker: String,
}

/// The text the fake server puts in a JSON-RPC error's `data` member, which must never reach the
/// model (only the `message` does).
pub(crate) const FAKE_MCP_ERROR_DATA: &str = "fake-jsonrpc-data-member-must-be-dropped";

impl FakeMcpHttp {
    /// Bind a loopback listener and start serving `tool_names` in [`FakeMcpMode::Healthy`].
    pub(crate) async fn start(shape: FakeMcpUrlShape, tool_names: &[&str]) -> Self {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind fake MCP listener");
        let port = listener.local_addr().expect("fake MCP address").port();
        let path_marker = format!("pathmk{}", uuid::Uuid::new_v4().simple());
        let token_marker = format!("tokmk{}", uuid::Uuid::new_v4().simple());
        let bearer_marker = format!("bearermk{}", uuid::Uuid::new_v4().simple());
        let url = match shape {
            FakeMcpUrlShape::Plain => {
                format!("http://127.0.0.1:{port}/{path_marker}/mcp?token={token_marker}")
            }
            FakeMcpUrlShape::TrailingSlash => {
                format!("http://127.0.0.1:{port}/{path_marker}/mcp/?token={token_marker}")
            }
            FakeMcpUrlShape::Localhost => {
                format!("http://localhost:{port}/{path_marker}/mcp?token={token_marker}")
            }
        };
        let state = Arc::new(FakeMcpState {
            mode: StdMutex::new(FakeMcpMode::Healthy),
            init_mode: StdMutex::new(FakeInitMode::Healthy),
            calls: AtomicUsize::new(0),
            initializes: AtomicUsize::new(0),
            discovers: AtomicUsize::new(0),
            init_protocol_version: StdMutex::new(None),
            cancellations: AtomicUsize::new(0),
            hung_open: AtomicUsize::new(0),
            open_conns: AtomicUsize::new(0),
            stall_notifications: Default::default(),
            standalone_stream: StdMutex::new(None),
            gets: AtomicUsize::new(0),
            stall_tools_list: StdMutex::new(None),
            silent_discover: Default::default(),
            echo_tools_list: Default::default(),
            tools_list_ttl_ms: StdMutex::new(None),
            server_info: StdMutex::new(("fake-mcp".into(), "0".into())),
            called: StdMutex::new(Vec::new()),
            tool_responder: StdMutex::new(None),
            deletes: AtomicUsize::new(0),
            stall_deletes: Default::default(),
            authorizations: StdMutex::new(Vec::new()),
            host: match shape {
                FakeMcpUrlShape::Localhost => "localhost".to_string(),
                _ => "127.0.0.1".to_string(),
            },
            moved: StdMutex::new(Vec::new()),
            port,
            sessions: StdMutex::new(std::collections::HashSet::new()),
            next_session: AtomicUsize::new(1),
            conns: StdMutex::new(Vec::new()),
            tools: tool_names
                .iter()
                .map(|name| {
                    serde_json::json!({
                        "name": name,
                        "description": "fake data tool",
                        "inputSchema": {"type": "object", "properties": {}}
                    })
                })
                .collect(),
            path_marker: path_marker.clone(),
            token_marker: token_marker.clone(),
        });

        let accept = spawn_fake_mcp_accept_loop(listener, state.clone());
        Self {
            url,
            path_marker,
            token_marker,
            bearer_marker,
            port,
            state,
            accept: StdMutex::new(Some(accept)),
        }
    }

    /// After [`shut_down`](Self::shut_down): listen on the same port again, with every session
    /// forgotten — a server that was down and came back.
    pub(crate) async fn listen_again(&self) {
        self.forget_sessions();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", self.port))
            .await
            .expect("rebind the fake MCP port");
        let accept = spawn_fake_mcp_accept_loop(listener, self.state.clone());
        *self.accept.lock().expect("fake MCP task lock") = Some(accept);
    }

    /// Switch how subsequent `tools/call` requests are answered.
    pub(crate) fn set_mode(&self, mode: FakeMcpMode) {
        *self.state.mode.lock().expect("fake MCP mode lock") = mode;
    }

    /// Switch how subsequent `initialize` requests are answered.
    pub(crate) fn set_init_mode(&self, mode: FakeInitMode) {
        *self.state.init_mode.lock().expect("fake MCP mode lock") = mode;
    }

    /// How many `tools/call` requests reached the server.
    pub(crate) fn tool_calls(&self) -> usize {
        self.state.calls.load(Ordering::SeqCst)
    }

    /// How many `initialize` requests reached the server (the first handshake included).
    pub(crate) fn initializes(&self) -> usize {
        self.state.initializes.load(Ordering::SeqCst)
    }

    /// How many `server/discover` requests reached the server.
    pub(crate) fn discovers(&self) -> usize {
        self.state.discovers.load(Ordering::SeqCst)
    }

    /// The `protocolVersion` the last `initialize` asked for.
    pub(crate) fn init_protocol_version(&self) -> Option<String> {
        self.state
            .init_protocol_version
            .lock()
            .expect("fake MCP lock")
            .clone()
    }

    /// How many `notifications/cancelled` messages reached the server.
    pub(crate) fn cancellations(&self) -> usize {
        self.state.cancellations.load(Ordering::SeqCst)
    }

    /// How many hung `tools/call` requests still have an open connection: the server is holding
    /// the socket and has not seen the client close it.
    pub(crate) fn hung_open(&self) -> usize {
        self.state.hung_open.load(Ordering::SeqCst)
    }

    /// How many connections the client has open on the server right now (requests, SSE streams,
    /// hung or not).
    pub(crate) fn open_connections(&self) -> usize {
        self.state.open_conns.load(Ordering::SeqCst)
    }

    /// Stall every notification POST (`notifications/cancelled` included) from now on, or stop.
    pub(crate) fn set_stall_notifications(&self, stall: bool) {
        self.state
            .stall_notifications
            .store(stall, Ordering::SeqCst);
    }

    /// Answer a `GET` with a live session with a standalone SSE stream (priming event, then a
    /// keep-alive comment every `keep_alive`, none if `None`) instead of `405`.
    pub(crate) fn serve_standalone_stream(&self, keep_alive: Option<Duration>) {
        *self.state.standalone_stream.lock().expect("fake MCP lock") = Some(keep_alive);
    }

    /// Never answer `tools/list` from now on (sending no bytes), or answer it again.
    pub(crate) fn set_stall_tools_list(&self, stall: bool) {
        *self.state.stall_tools_list.lock().expect("fake MCP lock") = stall.then_some(None);
    }

    /// Never answer `tools/list` from now on, the way a stalled rmcp 0.17 handler does: SSE
    /// headers, a priming event, then a keep-alive comment every `keep_alive`.
    pub(crate) fn stall_tools_list_with_keep_alives(&self, keep_alive: Duration) {
        *self.state.stall_tools_list.lock().expect("fake MCP lock") = Some(Some(keep_alive));
    }

    /// Never answer `server/discover` (no bytes) instead of rejecting it with `422`.
    pub(crate) fn set_silent_discover(&self, silent: bool) {
        self.state.silent_discover.store(silent, Ordering::SeqCst);
    }

    /// Answer the handshake with this `serverInfo` name and version.
    pub(crate) fn set_server_info(&self, name: &str, version: &str) {
        *self
            .state
            .server_info
            .lock()
            .expect("fake MCP server info lock") = (name.to_string(), version.to_string());
    }

    /// Answer `tools/list` with a `400` echoing the request line and `Authorization` header.
    pub(crate) fn set_echo_tools_list(&self, echo: bool) {
        self.state.echo_tools_list.store(echo, Ordering::SeqCst);
    }

    /// Answer `tools/list` with this `ttlMs` from now on (`None`: without one, the default).
    pub(crate) fn set_tools_list_ttl_ms(&self, ttl_ms: Option<u64>) {
        *self.state.tools_list_ttl_ms.lock().expect("fake MCP lock") = ttl_ms;
    }

    /// The tool name of every `tools/call` that reached the server so far, in order.
    pub(crate) fn called_tools(&self) -> Vec<String> {
        self.called_tool_params()
            .iter()
            .filter_map(|params| params["name"].as_str().map(str::to_string))
            .collect()
    }

    /// The names and arguments observed on the MCP wire.
    pub(crate) fn called_tool_params(&self) -> Vec<serde_json::Value> {
        self.state.called.lock().expect("fake MCP lock").clone()
    }

    /// Provide a call result based on the raw MCP tool name and arguments.
    pub(crate) fn respond_to_tools(
        &self,
        responder: impl Fn(&serde_json::Value) -> serde_json::Value + Send + Sync + 'static,
    ) {
        *self.state.tool_responder.lock().expect("fake MCP lock") = Some(Arc::new(responder));
    }

    /// How many session `DELETE`s reached the server.
    pub(crate) fn deletes(&self) -> usize {
        self.state.deletes.load(Ordering::SeqCst)
    }

    /// Never answer a session `DELETE` from now on, or answer it again.
    pub(crate) fn set_stall_deletes(&self, stall: bool) {
        self.state.stall_deletes.store(stall, Ordering::SeqCst);
    }

    /// Every request's method and `Authorization` header (lower-cased) so far.
    pub(crate) fn authorizations(&self) -> Vec<(String, Option<String>)> {
        self.state
            .authorizations
            .lock()
            .expect("fake MCP lock")
            .clone()
    }

    /// Every request that reached a redirect target so far.
    pub(crate) fn moved_requests(&self) -> Vec<FakeRecordedRequest> {
        self.state.moved.lock().expect("fake MCP lock").clone()
    }

    /// How many `GET` requests reached the server.
    pub(crate) fn gets(&self) -> usize {
        self.state.gets.load(Ordering::SeqCst)
    }

    /// Forget every session issued so far, as a restarted server does: from now on a request
    /// carrying one of them is answered `404 Not Found`.
    pub(crate) fn forget_sessions(&self) {
        self.state
            .sessions
            .lock()
            .expect("fake MCP session lock")
            .clear();
    }

    /// A restart on the same port: every open connection is dropped (an in-flight request ends
    /// without an answer) and every session is forgotten; the listener keeps accepting.
    pub(crate) async fn restart(&self) {
        self.forget_sessions();
        for task in self
            .state
            .conns
            .lock()
            .expect("fake MCP task lock")
            .drain(..)
        {
            task.abort();
        }
        // Let the aborted tasks run their drop glue so their sockets are really closed.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// Stop listening and drop every open connection: from now on a connect is refused.
    pub(crate) async fn shut_down(&self) {
        self.abort_all();
        // Let the aborted tasks run their drop glue so the listener socket is really closed.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    fn abort_all(&self) {
        if let Ok(mut accept) = self.accept.lock() {
            if let Some(task) = accept.take() {
                task.abort();
            }
        }
        if let Ok(mut conns) = self.state.conns.lock() {
            for task in conns.drain(..) {
                task.abort();
            }
        }
    }
}

impl Drop for FakeMcpHttp {
    /// Also fails the test if a `tools/call` carried a name with `__` that this fake does not
    /// advertise — a model-facing `{server}__{tool}` name sent on the wire. (Other unadvertised
    /// names are allowed: some tests call made-up tools on purpose.)
    fn drop(&mut self) {
        self.abort_all();
        if thread::panicking() {
            return;
        }
        let advertised: Vec<&str> = self
            .state
            .tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        let prefixed: Vec<String> = self
            .called_tools()
            .into_iter()
            .filter(|name| name.contains("__") && !advertised.contains(&name.as_str()))
            .collect();
        assert!(
            prefixed.is_empty(),
            "the fake MCP server was sent prefixed names on the wire: {prefixed:?}"
        );
    }
}

fn spawn_fake_mcp_accept_loop(
    listener: tokio::net::TcpListener,
    state: Arc<FakeMcpState>,
) -> tokio::task::AbortHandle {
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            state.open_conns.fetch_add(1, Ordering::SeqCst);
            let guard = OpenConnGuard(state.clone());
            let conn = tokio::spawn(async move {
                let _guard = guard;
                serve_fake_mcp_connection(socket, _guard.0.clone()).await
            });
            let mut conns = state.conns.lock().expect("fake MCP task lock");
            conns.retain(|task| !task.is_finished());
            conns.push(conn.abort_handle());
        }
    })
    .abort_handle()
}

/// Decrements [`FakeMcpState::open_conns`] however the connection ends (served, closed by the
/// client, or aborted by a restart).
struct OpenConnGuard(Arc<FakeMcpState>);

impl Drop for OpenConnGuard {
    fn drop(&mut self) {
        self.0.open_conns.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Decrements [`FakeMcpState::hung_open`] however the hung request ends (client close or abort).
struct HungGuard(Arc<FakeMcpState>);

impl Drop for HungGuard {
    fn drop(&mut self) {
        self.0.hung_open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The response head of every SSE answer the fake sends.
const SSE_HEAD: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\
                        Content-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n";

async fn serve_fake_mcp_connection(mut socket: tokio::net::TcpStream, state: Arc<FakeMcpState>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Read one request (head + Content-Length body).
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let Ok(read) = socket.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let raw_head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let head = raw_head.to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let Ok(read) = socket.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body: serde_json::Value =
        serde_json::from_slice(&buf[header_end..]).unwrap_or(serde_json::Value::Null);
    let session = head
        .lines()
        .find_map(|line| line.strip_prefix("mcp-session-id:"))
        .map(|value| value.trim().to_string());
    let authorization = head
        .lines()
        .find_map(|line| line.strip_prefix("authorization:"))
        .map(|value| value.trim().to_string());
    state.authorizations.lock().expect("fake MCP lock").push((
        head.split_whitespace().next().unwrap_or("").to_string(),
        authorization.clone(),
    ));

    async fn respond(
        socket: &mut tokio::net::TcpStream,
        status: &str,
        extra_headers: &str,
        content_type: Option<&str>,
        body: &str,
    ) {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{extra_headers}",
            body.len()
        );
        if let Some(content_type) = content_type {
            out.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        out.push_str("\r\n");
        out.push_str(body);
        let _ = socket.write_all(out.as_bytes()).await;
        let _ = socket.shutdown().await;
    }

    /// Keep an SSE stream open: a `:` comment every `keep_alive` (nothing if `None`), until the
    /// client closes the connection.
    async fn sse_silence(socket: &mut tokio::net::TcpStream, keep_alive: Option<Duration>) {
        let mut sink = [0_u8; 1024];
        loop {
            let tick = async {
                match keep_alive {
                    Some(interval) => tokio::time::sleep(interval).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                read = socket.read(&mut sink) => {
                    if !matches!(read, Ok(n) if n > 0) {
                        return;
                    }
                }
                () = tick => {
                    if socket.write_all(b":\n\n").await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Hold the socket and never answer, counted in `hung_open` until the client closes it.
    async fn hang(socket: &mut tokio::net::TcpStream, state: &Arc<FakeMcpState>) {
        state.hung_open.fetch_add(1, Ordering::SeqCst);
        let _guard = HungGuard(state.clone());
        let mut sink = [0_u8; 1024];
        // Returns once the client closes the connection (EOF) or resets it.
        while matches!(socket.read(&mut sink).await, Ok(n) if n > 0) {}
    }

    /// Like `hang`, but the way a stalled rmcp 0.17 handler looks: SSE headers, a priming event,
    /// then a keep-alive comment every `keep_alive`, until the client closes the connection.
    async fn hang_primed(
        socket: &mut tokio::net::TcpStream,
        state: &Arc<FakeMcpState>,
        keep_alive: Duration,
    ) {
        state.hung_open.fetch_add(1, Ordering::SeqCst);
        let _guard = HungGuard(state.clone());
        let primed = format!("{SSE_HEAD}data:\nid: 0\nretry: 3000\n\n");
        if socket.write_all(primed.as_bytes()).await.is_ok() {
            sse_silence(socket, Some(keep_alive)).await;
        }
    }

    // A request at a redirect target is recorded, then served like any other.
    let request_path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
        .to_string();
    if request_path
        .split('?')
        .next()
        .unwrap_or("")
        .ends_with("/moved")
    {
        state
            .moved
            .lock()
            .expect("fake MCP lock")
            .push(FakeRecordedRequest {
                method: head.split_whitespace().next().unwrap_or("").to_string(),
                session: session.clone(),
                body: body.clone(),
                authorization: authorization.clone(),
            });
    }

    if head.starts_with("get") {
        state.gets.fetch_add(1, Ordering::SeqCst);
        // What the rmcp 0.17 server answers a GET (standalone stream, or a resume by
        // `Last-Event-ID`): `400` without a session, `404` for a session it does not know.
        let known = session.as_ref().is_some_and(|session| {
            state
                .sessions
                .lock()
                .expect("fake MCP session lock")
                .contains(session)
        });
        if session.is_none() {
            let body = "Bad Request: Session ID is required";
            respond(&mut socket, "400 Bad Request", "", Some("text/plain"), body).await;
            return;
        }
        if !known {
            let body = "Not Found: Session not found";
            respond(&mut socket, "404 Not Found", "", Some("text/plain"), body).await;
            return;
        }
        let standalone = *state.standalone_stream.lock().expect("fake MCP lock");
        match standalone {
            None => respond(&mut socket, "405 Method Not Allowed", "", None, "").await,
            Some(keep_alive) => {
                let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\
                            Content-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n\
                            data:\nid: 0\nretry: 3000\n\n";
                if socket.write_all(head.as_bytes()).await.is_ok() {
                    sse_silence(&mut socket, keep_alive).await;
                }
            }
        }
        return;
    }
    if head.starts_with("delete") {
        state.deletes.fetch_add(1, Ordering::SeqCst);
        if state.stall_deletes.load(Ordering::SeqCst) {
            hang(&mut socket, &state).await;
            return;
        }
    }
    if !head.starts_with("post") {
        // No session DELETE (rmcp takes `405` as "nothing to delete").
        respond(&mut socket, "405 Method Not Allowed", "", None, "").await;
        return;
    }
    let id = body["id"].clone();
    let method = body["method"].as_str().unwrap_or("");
    // What an echoing server writes back: the request line and the `Authorization` header as
    // sent, plus the header percent-encoded.
    let echo = {
        let request_line = raw_head.lines().next().unwrap_or("");
        let authorization = raw_head
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
            .map(|line| line["authorization:".len()..].trim().to_string())
            .unwrap_or_default();
        let encoded = authorization.replace(' ', "%20");
        format!("bad request: {request_line} | authorization: {authorization} | {encoded}")
    };
    if matches!(method, "server/discover" | "initialize")
        && *state.init_mode.lock().expect("fake MCP mode lock") == FakeInitMode::EchoJson
    {
        let body = serde_json::json!({ "error": echo }).to_string();
        respond(&mut socket, "200 OK", "", Some("application/json"), &body).await;
        return;
    }
    match method {
        // What the rmcp 0.17 server answers a session-less request that is not `initialize`.
        "server/discover" => {
            state.discovers.fetch_add(1, Ordering::SeqCst);
            if state.silent_discover.load(Ordering::SeqCst) {
                hang(&mut socket, &state).await;
                return;
            }
            respond(
                &mut socket,
                "422 Unprocessable Entity",
                "",
                Some("text/plain"),
                "Unexpected message, expect initialize request",
            )
            .await;
            return;
        }
        "initialize" => {
            state.initializes.fetch_add(1, Ordering::SeqCst);
            *state.init_protocol_version.lock().expect("fake MCP lock") = body["params"]
                ["protocolVersion"]
                .as_str()
                .map(str::to_string);
            let init_mode = *state.init_mode.lock().expect("fake MCP mode lock");
            match init_mode {
                FakeInitMode::Hang => {
                    hang(&mut socket, &state).await;
                    return;
                }
                FakeInitMode::PrimedKeepAlive(keep_alive) => {
                    hang_primed(&mut socket, &state, keep_alive).await;
                    return;
                }
                FakeInitMode::DelayedHttp500(delay) => {
                    tokio::time::sleep(delay).await;
                    respond(
                        &mut socket,
                        "500 Internal Server Error",
                        "",
                        Some("text/plain"),
                        "initialize failed",
                    )
                    .await;
                    return;
                }
                FakeInitMode::Http500 => {
                    respond(
                        &mut socket,
                        "500 Internal Server Error",
                        "",
                        Some("text/plain"),
                        "initialize failed",
                    )
                    .await;
                    return;
                }
                FakeInitMode::Healthy | FakeInitMode::EchoJson => {}
            }
            let session = format!(
                "fake-session-{}",
                state.next_session.fetch_add(1, Ordering::SeqCst)
            );
            state
                .sessions
                .lock()
                .expect("fake MCP session lock")
                .insert(session.clone());
            let (info_name, info_version) = state
                .server_info
                .lock()
                .expect("fake MCP server info lock")
                .clone();
            let result = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": body["params"]["protocolVersion"],
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": info_name, "version": info_version}
                }
            });
            respond(
                &mut socket,
                "200 OK",
                &format!("Mcp-Session-Id: {session}\r\n"),
                Some("application/json"),
                &result.to_string(),
            )
            .await;
            return;
        }
        _ => {}
    }

    // Everything else needs a live session: what the rmcp 0.17 server answers otherwise.
    let known = session.as_ref().is_some_and(|session| {
        state
            .sessions
            .lock()
            .expect("fake MCP session lock")
            .contains(session)
    });
    if session.is_none() {
        respond(
            &mut socket,
            "422 Unprocessable Entity",
            "",
            Some("text/plain"),
            "Unexpected message, expect initialize request",
        )
        .await;
        return;
    }
    if method == "tools/call" {
        state.calls.fetch_add(1, Ordering::SeqCst);
        state
            .called
            .lock()
            .expect("fake MCP lock")
            .push(body["params"].clone());
    }
    if !known {
        respond(
            &mut socket,
            "404 Not Found",
            "",
            Some("text/plain"),
            "Not Found: Session not found",
        )
        .await;
        return;
    }
    let (path_marker, token_marker) = (&state.path_marker, &state.token_marker);
    match method {
        "tools/list"
            if state
                .stall_tools_list
                .lock()
                .expect("fake MCP lock")
                .is_some() =>
        {
            let stall = *state.stall_tools_list.lock().expect("fake MCP lock");
            match stall {
                Some(Some(keep_alive)) => hang_primed(&mut socket, &state, keep_alive).await,
                _ => hang(&mut socket, &state).await,
            }
        }
        "tools/list" if state.echo_tools_list.load(Ordering::SeqCst) => {
            respond(
                &mut socket,
                "400 Bad Request",
                "",
                Some("text/plain"),
                &echo,
            )
            .await;
        }
        "tools/list" => {
            let mut result = serde_json::json!({
                "jsonrpc": "2.0", "id": id, "result": {"tools": state.tools}
            });
            if let Some(ttl_ms) = *state.tools_list_ttl_ms.lock().expect("fake MCP lock") {
                result["result"]["ttlMs"] = ttl_ms.into();
            }
            respond(
                &mut socket,
                "200 OK",
                "",
                Some("application/json"),
                &result.to_string(),
            )
            .await;
        }
        "tools/call" => {
            let fixture = state.tool_responder.lock().expect("fake MCP lock").clone();
            if let Some(fixture) = fixture {
                let result = serde_json::json!({
                    "jsonrpc": "2.0", "id": id, "result": fixture(&body["params"])
                });
                respond(
                    &mut socket,
                    "200 OK",
                    "",
                    Some("application/json"),
                    &result.to_string(),
                )
                .await;
                return;
            }
            let current = state.mode.lock().expect("fake MCP mode lock").clone();
            match current {
                FakeMcpMode::Healthy | FakeMcpMode::ToolText(_) => {
                    let text = match current {
                        FakeMcpMode::ToolText(text) => text,
                        _ => "fake data".to_string(),
                    };
                    let result = serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {"content": [{"type": "text", "text": text}]}
                    });
                    respond(
                        &mut socket,
                        "200 OK",
                        "",
                        Some("application/json"),
                        &result.to_string(),
                    )
                    .await;
                }
                FakeMcpMode::Http500 => {
                    respond(
                        &mut socket,
                        "500 Internal Server Error",
                        "",
                        Some("text/plain"),
                        &format!("internal failure at /{path_marker}/mcp"),
                    )
                    .await;
                }
                FakeMcpMode::Http500Json => {
                    respond(
                        &mut socket,
                        "500 Internal Server Error",
                        "",
                        Some("application/json"),
                        &serde_json::json!({"error": format!("upstream failed at /{path_marker}")})
                            .to_string(),
                    )
                    .await;
                }
                FakeMcpMode::CloseWithoutAnswer => {
                    let _ = socket.shutdown().await;
                }
                FakeMcpMode::SlowJson(delay) => {
                    tokio::time::sleep(delay).await;
                    let result = serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {"content": [{"type": "text", "text": "fake data"}]}
                    });
                    respond(
                        &mut socket,
                        "200 OK",
                        "",
                        Some("application/json"),
                        &result.to_string(),
                    )
                    .await;
                }
                FakeMcpMode::Http401 => {
                    respond(
                        &mut socket,
                        "401 Unauthorized",
                        &format!("WWW-Authenticate: Bearer realm=\"{token_marker}\"\r\n"),
                        Some("text/plain"),
                        "unauthorized",
                    )
                    .await;
                }
                FakeMcpMode::Hang => hang(&mut socket, &state).await,
                FakeMcpMode::HangAfterSseHeaders => {
                    if socket.write_all(SSE_HEAD.as_bytes()).await.is_ok() {
                        hang(&mut socket, &state).await;
                    }
                }
                FakeMcpMode::HangAfterPriming { retry_ms } => {
                    let primed = format!("{SSE_HEAD}data:\nid: 0\nretry: {retry_ms}\n\n");
                    if socket.write_all(primed.as_bytes()).await.is_ok() {
                        hang(&mut socket, &state).await;
                    }
                }
                FakeMcpMode::SlowSse { delay, keep_alive } => {
                    let primed = format!("{SSE_HEAD}data:\nid: 0\nretry: 3000\n\n");
                    if socket.write_all(primed.as_bytes()).await.is_err() {
                        return;
                    }
                    if tokio::time::timeout(delay, sse_silence(&mut socket, keep_alive))
                        .await
                        .is_ok()
                    {
                        return; // the client went away
                    }
                    let result = serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {"content": [{"type": "text", "text": "fake data"}]}
                    });
                    let event = format!("data: {result}\nid: 1\n\n");
                    let _ = socket.write_all(event.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
                FakeMcpMode::Redirect { status, target }
                    if !request_path
                        .split('?')
                        .next()
                        .unwrap_or("")
                        .ends_with("/moved") =>
                {
                    let host = match (target, state.host.as_str()) {
                        (FakeRedirectTarget::CrossOrigin, "localhost") => "127.0.0.1",
                        (FakeRedirectTarget::CrossOrigin, _) => "localhost",
                        _ => state.host.as_str(),
                    };
                    let path = match target {
                        FakeRedirectTarget::Itself => request_path.clone(),
                        _ => format!("/{path_marker}/moved"),
                    };
                    let location = format!("http://{host}:{}{path}", state.port);
                    let reason = match status {
                        301 => "Moved Permanently",
                        302 => "Found",
                        303 => "See Other",
                        307 => "Temporary Redirect",
                        308 => "Permanent Redirect",
                        _ => "Redirect",
                    };
                    respond(
                        &mut socket,
                        &format!("{status} {reason}"),
                        &format!("Location: {location}\r\n"),
                        None,
                        "",
                    )
                    .await;
                }
                FakeMcpMode::Redirect { .. } => {
                    let result = serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {"content": [{"type": "text", "text": "fake data"}]}
                    });
                    respond(
                        &mut socket,
                        "200 OK",
                        "",
                        Some("application/json"),
                        &result.to_string(),
                    )
                    .await;
                }
                FakeMcpMode::HostileContentType => {
                    respond(
                        &mut socket,
                        "200 OK",
                        "",
                        Some(&format!(
                            "text/html; p=/{path_marker}/mcp?token={token_marker}"
                        )),
                        "<html></html>",
                    )
                    .await;
                }
                FakeMcpMode::MalformedJson => {
                    respond(
                        &mut socket,
                        "200 OK",
                        "",
                        Some("application/json"),
                        &format!("{{not json /{path_marker}"),
                    )
                    .await;
                }
                FakeMcpMode::SessionLost => {
                    respond(
                        &mut socket,
                        "404 Not Found",
                        "",
                        Some("text/plain"),
                        "Not Found: Session not found",
                    )
                    .await;
                }
                FakeMcpMode::ToolErrorResult(text) => {
                    let result = serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {
                            "content": [{"type": "text", "text": text}],
                            "isError": true
                        }
                    });
                    respond(
                        &mut socket,
                        "200 OK",
                        "",
                        Some("application/json"),
                        &result.to_string(),
                    )
                    .await;
                }
                FakeMcpMode::JsonRpcError { code, message } => {
                    let error = serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {
                            "code": code,
                            "message": message,
                            "data": {"detail": FAKE_MCP_ERROR_DATA}
                        }
                    });
                    respond(
                        &mut socket,
                        "200 OK",
                        "",
                        Some("application/json"),
                        &error.to_string(),
                    )
                    .await;
                }
            }
        }
        // Notifications (`notifications/initialized`, `notifications/cancelled`, …).
        other => {
            if other == "notifications/cancelled" {
                state.cancellations.fetch_add(1, Ordering::SeqCst);
            }
            if state.stall_notifications.load(Ordering::SeqCst) {
                let mut sink = [0_u8; 1024];
                while matches!(socket.read(&mut sink).await, Ok(n) if n > 0) {}
                return;
            }
            respond(&mut socket, "202 Accepted", "", None, "").await
        }
    }
}

/// An audit sink that keeps every record, serialized, for assertions on what audit received.
#[derive(Default)]
pub(crate) struct CapturingAuditSink {
    records: StdMutex<Vec<String>>,
}

impl CapturingAuditSink {
    /// Every record written so far, serialized to JSON.
    pub(crate) fn records(&self) -> Vec<String> {
        self.records.lock().expect("audit capture lock").clone()
    }
}

#[async_trait]
impl crate::runtime::audit::AuditSink for CapturingAuditSink {
    async fn write(
        &self,
        ctx: &crate::runtime::audit::AuditCtx,
        seq: u64,
        event: crate::runtime::audit::AuditEvent,
    ) -> crate::runtime::error::RuntimeResult<()> {
        let record = crate::runtime::audit::AuditRecord::from_event(ctx, seq, event);
        self.records
            .lock()
            .expect("audit capture lock")
            .push(serde_json::to_string(&record).expect("audit record serializes"));
        Ok(())
    }
}

/// LLM defaults with placeholder values.
///
/// Built literally rather than through `LlmDefaults::from_env`, so tests neither read nor need
/// `OPENROUTER_API_KEY`. Nothing here is dialled: the router tests below never reach an LLM.
fn llm_defaults_with_base_url(base_url: impl Into<String>) -> LlmDefaults {
    LlmDefaults {
        api_key: "test-key".to_string(),
        base_url: base_url.into(),
        model: "test/model".to_string(),
        app_url: None,
        app_title: None,
        temperature: 0.0,
        top_p: 1.0,
        max_tokens: 16,
    }
}

pub(crate) fn llm_defaults() -> LlmDefaults {
    llm_defaults_with_base_url("http://127.0.0.1:1/v1")
}

/// Empty prompt bodies. The retired-path tests never run a pipeline, so the contents are irrelevant
/// — only that the field is populated.
fn prompt_bank() -> PromptBank {
    PromptBank {
        engineering_fetcher_system: None,
        engineering_analyst_system: None,
        greeting_fetcher_system: String::new(),
        greeting_analyst_system: String::new(),
        greeting_user: String::new(),
        fetcher_system: String::new(),
        analyst_system: String::new(),
        charter_system: String::new(),
        report_analyst_system: String::new(),
        ss_report_analyst_system: String::new(),
        ss_report_composer_system: String::new(),
        report_composer_system: String::new(),
        ss_fetcher_system: String::new(),
        ss_analyst_system: String::new(),
        ss_charter_system: String::new(),
    }
}

#[derive(Clone)]
struct SharedTracingWriter {
    buffer: Arc<StdMutex<Vec<u8>>>,
}

impl Write for SharedTracingWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buffer
            .lock()
            .expect("tracing capture lock should not be poisoned")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedTracingWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

static TRACING_CAPTURE: OnceLock<Arc<StdMutex<Vec<u8>>>> = OnceLock::new();
static TRACING_CAPTURE_INIT: OnceLock<()> = OnceLock::new();

/// Install one process-wide tracing capture for tests and return its shared buffer.
///
/// The global installation is intentionally test-only. Production logging remains configured by
/// `main`, while this fixture lets assertions observe events emitted by spawned async tasks.
pub(crate) fn install_tracing_capture() -> Arc<StdMutex<Vec<u8>>> {
    let buffer = TRACING_CAPTURE
        .get_or_init(|| Arc::new(StdMutex::new(Vec::new())))
        .clone();
    TRACING_CAPTURE_INIT.get_or_init(|| {
        let writer = SharedTracingWriter {
            buffer: buffer.clone(),
        };
        // async-openai's own lines print a provider's raw error body (`Server error: …`) and a
        // raw unparsable stream frame; production turns them off (`logging`, `async_openai=off`,
        // pinned by `fault_taint::the_default_log_filter_keeps_provider_text_out_of_the_log`).
        // The capture drops them the same way, so the taint tests see the lines production keeps.
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer)
                .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                    !metadata.target().starts_with("async_openai")
                })),
        );
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
    buffer
}

/// The bearer token [`app_state`] accepts.
pub(crate) const TEST_TOKEN: &str = "test-token";

/// Default provider for route-table tests. The identity middleware is not reached by those tests;
/// tests that exercise it replace this field with a scripted provider.
pub(crate) struct UnusedPermissionsProvider;

#[async_trait]
impl PermissionsProvider for UnusedPermissionsProvider {
    async fn permissions(&self, _token: &str) -> Result<Permissions, PermissionsFailure> {
        Err(PermissionsFailure::Unavailable)
    }
}

/// Scriptable in-process Falcon provider for identity and router tests.
///
/// Responses are consumed in order and then the last configured response is replayed. The call
/// counter makes cache assertions independent from the provider implementation.
pub(crate) struct ScriptedPermissionsProvider {
    responses: tokio::sync::Mutex<VecDeque<PermissionsResult>>,
    fallback: PermissionsResult,
    calls: AtomicUsize,
}

impl ScriptedPermissionsProvider {
    pub(crate) fn new(responses: impl IntoIterator<Item = PermissionsResult>) -> Arc<Self> {
        let responses = responses.into_iter().collect::<VecDeque<_>>();
        let fallback = responses
            .back()
            .cloned()
            .unwrap_or(Err(PermissionsFailure::Unavailable));
        Arc::new(Self {
            responses: tokio::sync::Mutex::new(responses),
            fallback,
            calls: AtomicUsize::new(0),
        })
    }

    pub(crate) fn documented(user_id: i64, codes: &[&str]) -> Arc<Self> {
        let permissions = Permissions {
            user_id,
            codes: codes.iter().map(|code| (*code).to_string()).collect(),
        };
        Self::new([Ok(permissions)])
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PermissionsProvider for ScriptedPermissionsProvider {
    async fn permissions(&self, _token: &str) -> PermissionsResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.responses
            .lock()
            .await
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone())
    }
}

/// A full [`AppState`] backed by the in-memory MCP session (both stubs advertising
/// [`SHIPPED_TOOLS`]).
///
/// `runtime: None` on purpose — the runtime is not wired, so the prompt endpoints answer `503`.
/// That is enough for route-table assertions (a missing route is a `404` regardless) and keeps the
/// fixture free of runtime config loading.
pub(crate) async fn app_state() -> (AppState, StubMcpSession) {
    app_state_with_provider(Arc::new(UnusedPermissionsProvider)).await
}

/// A full app state with an injectable permissions provider on the single test host.
pub(crate) async fn app_state_with_provider(
    provider: Arc<dyn PermissionsProvider>,
) -> (AppState, StubMcpSession) {
    app_state_with_hosts(FalconHosts::single(TEST_FALCON_HOST, provider)).await
}

/// A full app state with an injectable Falcon host table (several hosts, several providers).
pub(crate) async fn app_state_with_hosts(hosts: FalconHosts) -> (AppState, StubMcpSession) {
    // Every shipped grant is in the catalog, so a permitted request passes the availability check.
    let session = stub_mcp_with_tools(SHIPPED_TOOLS).await;
    let config = AppConfig::load("config/config.toml").expect("shipped config should load");

    let state = AppState {
        catalogs: Arc::new(crate::catalog_router::CatalogRouter::single(publish(
            &session.catalog,
        ))),
        llm: llm_defaults(),
        prompts: Arc::new(prompt_bank()),
        http: Client::new(),
        auth_token: Arc::new(TEST_TOKEN.to_string()),
        actor_key_pepper: Arc::new(b"test-actor-key-pepper-0123456789".to_vec()),
        falcon_hosts: Arc::new(hosts),
        greetings: Arc::new(crate::appstate::Greetings::new(1)),
        runtime: None,
        insight_grants: config.insight_grants.clone(),
        ss_chat_grants: config.ss_chat_grants.clone(),
        report_template: Arc::new(String::new()),
        ss_report_template: Arc::new(String::new()),
        ss_report_grants: config.ss_report_grants.clone(),
        rate_limit: crate::config::RateLimitConfig::default(),
        authz: config.authz.expect("shipped config declares authz"),
        report_grants: config.report_grants,
    };

    (state, session)
}

/// The same fixture with the shipped runtime capability pack fully wired.
///
/// The LLM/MCP handles remain deterministic test doubles; callers can exercise the runtime prelude,
/// actor-scoped memory, audit sequencing, and identity path without depending on process ENV or a
/// live Falcon/OpenRouter service.
pub(crate) async fn runtime_app_state(
    provider: Arc<dyn PermissionsProvider>,
) -> (AppState, StubMcpSession) {
    let (mut state, session) = app_state_with_provider(provider).await;
    let app_config = AppConfig::load("config/config.toml").expect("shipped config should load");
    let refs = app_config
        .runtime
        .as_ref()
        .expect("runtime refs should exist");
    let registry = BuiltinRegistry::default();
    let runtime_config = RuntimeConfig::load(refs, &registry).expect("runtime config should load");
    let answer_policy = registry
        .build_answer_policy(&runtime_config)
        .expect("answer policy should build");
    let llm_normalizer = registry
        .build_llm_normalizer(&runtime_config)
        .expect("normalizer should build");
    let sessions = registry
        .build_memory(&runtime_config)
        .expect("memory should build");
    state.runtime = Some(Arc::new(AppRuntime {
        enabled: true,
        config: Arc::new(runtime_config),
        input_pipeline: InputPipeline::default(),
        answer_policy,
        llm_normalizer,
        sessions,
        audit_sink: Arc::new(NoopAuditSink),
        audit_failure_policy: AuditFailurePolicy::FailClosed,
    }));
    (state, session)
}

/// The runtime-wired fixture with production prompt/tool discovery and a caller-supplied local
/// OpenAI-compatible endpoint. This is used by integration tests that must cross the handler →
/// pipeline → MCP boundary without credentials or live services.
pub(crate) async fn runtime_app_state_with_fixtures(
    provider: Arc<dyn PermissionsProvider>,
    llm_base_url: impl Into<String>,
    tool_names: &[&str],
) -> (AppState, StubMcpSession) {
    let session = stub_mcp_with_tools(tool_names.iter().copied()).await;
    let state = runtime_app_state_over_mcp(
        provider,
        llm_base_url,
        session.catalog.clone(),
        Arc::new(NoopAuditSink),
    )
    .await;
    (state, session)
}

/// The fixture behind [`runtime_app_state_with_fixtures`], over a caller-supplied catalog and
/// audit sink — e.g. [`stub_mcp_over`] a real HTTP handle onto a [`FakeMcpHttp`] and a
/// [`CapturingAuditSink`], so a test can drive the real handlers against a failing upstream and
/// read what audit received.
pub(crate) async fn runtime_app_state_over_mcp(
    provider: Arc<dyn PermissionsProvider>,
    llm_base_url: impl Into<String>,
    catalog: Arc<ToolCatalog>,
    audit_sink: Arc<dyn crate::runtime::audit::AuditSink>,
) -> AppState {
    runtime_app_state_over_catalog(provider, llm_base_url, publish(&catalog), audit_sink).await
}

/// [`runtime_app_state_over_mcp`] over a live catalog channel — e.g. a running fleet's
/// [`subscribe`](crate::mcp_fleet::McpFleet::subscribe), so the supervisor's snapshots reach the
/// handlers as in production.
pub(crate) async fn runtime_app_state_over_catalog(
    provider: Arc<dyn PermissionsProvider>,
    llm_base_url: impl Into<String>,
    catalog: crate::tool_catalog::CatalogReceiver,
    audit_sink: Arc<dyn crate::runtime::audit::AuditSink>,
) -> AppState {
    let config = AppConfig::load("config/config.toml").expect("shipped config should load");
    let refs = config.runtime.as_ref().expect("runtime refs should exist");
    let registry = BuiltinRegistry::default();
    let runtime_config = RuntimeConfig::load(refs, &registry).expect("runtime config should load");
    let answer_policy = registry
        .build_answer_policy(&runtime_config)
        .expect("answer policy should build");
    let llm_normalizer = registry
        .build_llm_normalizer(&runtime_config)
        .expect("normalizer should build");
    let sessions = registry
        .build_memory(&runtime_config)
        .expect("memory should build");
    let prompts = PromptBank::from_app_config(&config).expect("shipped prompts should load");
    AppState {
        catalogs: Arc::new(crate::catalog_router::CatalogRouter::single(catalog)),
        llm: llm_defaults_with_base_url(llm_base_url),
        prompts: Arc::new(prompts),
        http: Client::new(),
        auth_token: Arc::new(TEST_TOKEN.to_string()),
        actor_key_pepper: Arc::new(b"test-actor-key-pepper-0123456789".to_vec()),
        falcon_hosts: Arc::new(FalconHosts::single(TEST_FALCON_HOST, provider)),
        ss_chat_grants: config.ss_chat_grants.clone(),
        greetings: Arc::new(crate::appstate::Greetings::new(1)),
        runtime: Some(Arc::new(AppRuntime {
            enabled: true,
            config: Arc::new(runtime_config),
            input_pipeline: InputPipeline::default(),
            answer_policy,
            llm_normalizer,
            sessions,
            audit_sink,
            audit_failure_policy: AuditFailurePolicy::FailClosed,
        })),
        insight_grants: config.insight_grants.clone(),
        report_template: Arc::new(config.report_template.clone()),
        ss_report_template: Arc::new(config.ss_report_template.clone()),
        ss_report_grants: config.ss_report_grants.clone(),
        rate_limit: config.rate_limit.clone(),
        authz: config.authz.expect("shipped config declares authz"),
        report_grants: config.report_grants,
    }
}

/// `catalog` published as `AppState` holds it (the sender is dropped: a receiver keeps the value).
pub(crate) fn publish(catalog: &Arc<ToolCatalog>) -> crate::tool_catalog::CatalogReceiver {
    tokio::sync::watch::channel(catalog.clone()).1
}

/// A local streaming `chat/completions` endpoint for tests of the real async-openai adapter.
///
/// The script chooses a data-tool call, `emit_chart`, or `emit_report` from the advertised tool
/// names, then returns a final message after the tool result is present. It is deliberately a
/// tiny HTTP listener rather than an HTTP mock dependency, so the request URL, JSON body, and
/// stream framing all cross the same client code used in production.
pub(crate) struct ScriptedChatCompletions {
    pub(crate) base_url: String,
    requests: Arc<AtomicUsize>,
    /// Every request body the stub served, in order. Lets a test assert *what* reached the
    /// LLM — e.g. that a second turn's fetcher request carries the first turn's memory
    /// context — rather than only how many calls happened.
    bodies: Arc<StdMutex<Vec<serde_json::Value>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl ScriptedChatCompletions {
    pub(crate) fn start() -> Self {
        Self::start_with_data_tool_rounds(1)
    }

    /// Like [`start`](Self::start), but the model keeps calling the first advertised data tool
    /// until `rounds` tool results are in its transcript — e.g. `2` drives one tool into the
    /// second-failure (fatal) path when the upstream keeps failing.
    pub(crate) fn start_with_data_tool_rounds(rounds: usize) -> Self {
        Self::start_scripted(rounds, false)
    }

    /// The model calls a *different* advertised data tool on each round — the first, then the
    /// second, … wrapping around — until `rounds` tool results are in its transcript. This is the
    /// worst case for a failing upstream: each tool absorbs its own first failure.
    pub(crate) fn start_rotating_data_tools(rounds: usize) -> Self {
        Self::start_scripted(rounds, true)
    }

    fn start_scripted(rounds: usize, rotate: bool) -> Self {
        Self::start_responding(move |request| {
            let (kind, name, arguments, text) = scripted_reply(request, rounds, rotate);
            match kind {
                ScriptedReply::Tool => tool_call_stream(&name, &arguments),
                ScriptedReply::Message => message_stream(&text),
            }
        })
    }

    /// Serve a per-request streaming fixture while retaining real model HTTP request accounting.
    pub(crate) fn start_responding(
        reply: impl Fn(&serde_json::Value) -> String + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind scripted LLM listener");
        listener
            .set_nonblocking(true)
            .expect("scripted listener should be nonblocking");
        let address = listener.local_addr().expect("scripted listener address");
        let requests = Arc::new(AtomicUsize::new(0));
        let bodies: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = requests.clone();
        let thread_bodies = bodies.clone();
        let thread_stop = stop.clone();
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        thread_requests.fetch_add(1, Ordering::SeqCst);
                        stream
                            .set_nonblocking(false)
                            .expect("scripted connection should be blocking");
                        if let Err(err) = serve_scripted_completion(stream, &thread_bodies, &reply)
                        {
                            eprintln!("scripted LLM listener failed: {err}");
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(err) => {
                        eprintln!("scripted LLM listener accept failed: {err}");
                        break;
                    }
                }
            }
        });
        Self {
            base_url: format!("http://{address}/v1"),
            requests,
            bodies,
            stop,
            thread: Some(thread),
        }
    }

    pub(crate) fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    /// Every request body served so far, serialized to one string per request.
    pub(crate) fn request_bodies(&self) -> Vec<String> {
        self.bodies
            .lock()
            .expect("scripted LLM body lock should not be poisoned")
            .iter()
            .map(|body| body.to_string())
            .collect()
    }
}

impl Drop for ScriptedChatCompletions {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve_scripted_completion(
    mut stream: TcpStream,
    bodies: &StdMutex<Vec<serde_json::Value>>,
    reply: &impl Fn(&serde_json::Value) -> String,
) -> std::io::Result<()> {
    let body = read_http_body(&mut stream)?;
    let request: serde_json::Value = serde_json::from_slice(&body).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid request: {err}"),
        )
    })?;
    bodies
        .lock()
        .expect("scripted LLM body lock should not be poisoned")
        .push(request.clone());
    let payload = reply(&request);
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
    )?;
    stream.write_all(payload.as_bytes())?;
    stream.flush()
}

fn read_http_body(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    let (header_end, content_length) = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "request ended before headers",
            ));
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let header_end = end + 4;
            let headers = String::from_utf8_lossy(&bytes[..end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("Content-Length:")
                        .or_else(|| line.strip_prefix("content-length:"))
                })
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (header_end, length);
        }
    };
    while bytes.len() < header_end + content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "request ended before body",
            ));
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Ok(bytes[header_end..header_end + content_length].to_vec())
}

#[derive(Clone, Copy)]
enum ScriptedReply {
    Tool,
    Message,
}

fn scripted_reply(
    request: &serde_json::Value,
    data_tool_rounds: usize,
    rotate: bool,
) -> (ScriptedReply, String, String, String) {
    let tool_names = request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect::<Vec<_>>();
    let tool_results = request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["role"] == "tool")
        .count();
    let has_tool_result = tool_results > 0;

    if !has_tool_result {
        if tool_names.contains(&"emit_report") {
            return (
                ScriptedReply::Tool,
                "emit_report".into(),
                serde_json::to_string(&sample_report_data()).expect("sample report serializes"),
                String::new(),
            );
        }
        if tool_names.contains(&"emit_chart") {
            return (
                ScriptedReply::Tool,
                "emit_chart".into(),
                r#"{"charts":[]}"#.into(),
                String::new(),
            );
        }
    }
    // The first advertised data tool, whatever pipeline this is — hardcoding a name here
    // silently pins the stub to the starcharger tool set and breaks any other pipeline.
    if tool_results < data_tool_rounds {
        let data_tools = tool_names
            .iter()
            .filter(|name| **name != "emit_chart" && **name != "emit_report")
            .collect::<Vec<_>>();
        let index = if rotate && !data_tools.is_empty() {
            tool_results % data_tools.len()
        } else {
            0
        };
        if let Some(name) = data_tools.get(index) {
            return (
                ScriptedReply::Tool,
                (*name).to_string(),
                "{}".into(),
                String::new(),
            );
        }
    }

    (
        ScriptedReply::Message,
        String::new(),
        String::new(),
        "scripted stage complete".into(),
    )
}

fn sample_report_data() -> serde_json::Value {
    serde_json::json!({
        "report": {
            "title": "測試報告",
            "organization": "測試網路",
            "brand": "Test",
            "periodLabel": "2026年",
            "dateFrom": "2026-01-01",
            "dateTo": "2026-01-31",
            "asOf": "2026-01-31",
            "locale": "zh-TW",
            "currency": "TWD",
            "partialPeriodNote": ""
        },
        "summary": {
            "latestCompletedPeriod": "2026-01",
            "topStationPeriodLabel": "2026年"
        },
        "insight": {"headline": "測試摘要", "paragraphs": ["測試段落"]},
        "periods": [{
            "period": "2026-01",
            "revenue": 1.0,
            "revenueMom": 0.0,
            "kwh": 1.0,
            "sessions": 1,
            "newMembers": 1,
            "totalMembers": 1,
            "activeMembers": 1,
            "stations": 1,
            "chargers": 1,
            "partial": false
        }],
        "stationRanking": []
    })
}

pub(crate) fn tool_call_stream(name: &str, arguments: &str) -> String {
    let chunk = serde_json::json!({
        "id": "chatcmpl-scripted",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test/model",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": "call-scripted",
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": null,
        "system_fingerprint": null
    });
    let usage = usage_chunk();
    format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
}

pub(crate) fn message_stream(text: &str) -> String {
    let chunk = serde_json::json!({
        "id": "chatcmpl-scripted",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test/model",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": "stop"
        }],
        "usage": null,
        "system_fingerprint": null
    });
    let usage = usage_chunk();
    format!("data: {chunk}\n\ndata: {usage}\n\ndata: [DONE]\n\n")
}

fn usage_chunk() -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-scripted",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test/model",
        "choices": [],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        "system_fingerprint": null
    })
}

/// How a [`FailingChatCompletions`] answers every `chat/completions` request.
#[derive(Clone, Debug)]
pub(crate) enum LlmFailure {
    /// This HTTP error status with this body (e.g. an OpenAI-style `{"error": {"message": …}}`,
    /// whose text the provider wrote).
    HttpError {
        /// The status line's code.
        status: u16,
        /// The response body, sent as `application/json`.
        body: String,
    },
    /// `200 text/event-stream` whose first `data:` frame is this text — not a chunk, so the
    /// client's frame parse fails (and quotes the frame).
    BrokenFrame(String),
    /// `200 application/json`: a well-formed buffered completion with an empty `choices` array.
    NoChoices,
    /// `200 text/event-stream`: one content chunk that stops with this `finish_reason`
    /// (`length`, `content_filter`), then `[DONE]`.
    StreamStoppedBy(&'static str),
}

/// A local `chat/completions` endpoint that fails every request the way [`LlmFailure`] says, for
/// taint tests of the LLM error path. Its base URL carries a path marker and a `token` query
/// marker, so a transport error that prints the URL is caught too.
pub(crate) struct FailingChatCompletions {
    pub(crate) base_url: String,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl FailingChatCompletions {
    pub(crate) fn start(failure: LlmFailure, path_marker: &str, token_marker: &str) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind failing LLM listener");
        listener
            .set_nonblocking(true)
            .expect("failing listener should be nonblocking");
        let address = listener.local_addr().expect("failing listener address");
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = requests.clone();
        let thread_stop = stop.clone();
        let thread = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        thread_requests.fetch_add(1, Ordering::SeqCst);
                        stream
                            .set_nonblocking(false)
                            .expect("failing connection should be blocking");
                        // A client that never finishes its request must not hang this thread
                        // (and with it the test's `Drop`).
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .expect("failing connection read timeout");
                        let _ = read_http_body(&mut stream);
                        let response = match &failure {
                            LlmFailure::HttpError { status, body } => format!(
                                "HTTP/1.1 {status} Failed\r\nContent-Type: application/json\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            ),
                            LlmFailure::BrokenFrame(frame) => format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                                 Cache-Control: no-cache\r\nConnection: close\r\n\r\n\
                                 data: {frame}\n\n"
                            ),
                            LlmFailure::NoChoices => {
                                let body = serde_json::json!({
                                    "id": "chatcmpl-empty",
                                    "object": "chat.completion",
                                    "created": 1,
                                    "model": "test/model",
                                    "choices": [],
                                    "usage": null
                                })
                                .to_string();
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                )
                            }
                            LlmFailure::StreamStoppedBy(reason) => {
                                let chunk = serde_json::json!({
                                    "id": "chatcmpl-stopped",
                                    "object": "chat.completion.chunk",
                                    "created": 1,
                                    "model": "test/model",
                                    "choices": [{
                                        "index": 0,
                                        "delta": {"role": "assistant", "content": "partial"},
                                        "finish_reason": reason
                                    }],
                                    "usage": null,
                                    "system_fingerprint": null
                                });
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                                     Cache-Control: no-cache\r\nConnection: close\r\n\r\n\
                                     data: {chunk}\n\ndata: [DONE]\n\n"
                                )
                            }
                        };
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{address}/{path_marker}/v1?token={token_marker}"),
            requests,
            stop,
            thread: Some(thread),
        }
    }

    /// A base URL of the same shape on a loopback port nothing listens on: every connect is
    /// refused, and the client's error prints the URL.
    pub(crate) fn refused_base_url(path_marker: &str, token_marker: &str) -> String {
        let port = {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind a port to free");
            listener.local_addr().expect("local addr").port()
        };
        format!("http://127.0.0.1:{port}/{path_marker}/v1?token={token_marker}")
    }

    pub(crate) fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

impl Drop for FailingChatCompletions {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// An audit sink whose every write fails with this text (an internal error: a path, a DSN) —
/// under the runtime's fail-closed policy the turn fails before any pipeline runs.
pub(crate) struct FailingAuditSink(pub(crate) String);

#[async_trait]
impl crate::runtime::audit::AuditSink for FailingAuditSink {
    async fn write(
        &self,
        _ctx: &crate::runtime::audit::AuditCtx,
        _seq: u64,
        _event: crate::runtime::audit::AuditEvent,
    ) -> crate::runtime::error::RuntimeResult<()> {
        Err(crate::runtime::error::RuntimeError::AuditSink(
            self.0.clone(),
        ))
    }
}

/// An audit sink that records nothing and fails only the `PermissionDegraded` write, with this
/// text — the authorization-audit failure after a successful prelude.
pub(crate) struct FailingDegradedAuditSink(pub(crate) String);

#[async_trait]
impl crate::runtime::audit::AuditSink for FailingDegradedAuditSink {
    async fn write(
        &self,
        _ctx: &crate::runtime::audit::AuditCtx,
        _seq: u64,
        event: crate::runtime::audit::AuditEvent,
    ) -> crate::runtime::error::RuntimeResult<()> {
        match event {
            crate::runtime::audit::AuditEvent::PermissionDegraded { .. } => Err(
                crate::runtime::error::RuntimeError::AuditSink(self.0.clone()),
            ),
            _ => Ok(()),
        }
    }
}

/// A loopback address whose TCP connect never completes, for connect-timeout tests: a listener
/// that never accepts, with its accept queue filled by held connections. How many connections a
/// queue admits is platform-specific (macOS: `backlog`; Linux: `backlog + 1`), so this opens and
/// holds connections until one does not complete within a short window, and fails loudly if none
/// ever hangs. Keep the value alive for as long as the address must stay a black hole.
pub(crate) struct ConnectBlackHole {
    /// The address a connect to hangs.
    pub(crate) addr: std::net::SocketAddr,
    listener: tokio::net::TcpListener,
    held: Vec<tokio::net::TcpStream>,
}

impl ConnectBlackHole {
    /// How long a connect may take before it counts as hanging.
    const PROBE: Duration = Duration::from_millis(300);
    /// How many connections may complete before the helper gives up.
    const MAX_HELD: usize = 64;

    pub(crate) async fn open() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket
            .bind("127.0.0.1:0".parse().expect("addr"))
            .expect("bind");
        let addr = socket.local_addr().expect("addr");
        let listener = socket.listen(1).expect("listen");
        let mut held = Vec::new();
        while held.len() < Self::MAX_HELD {
            match tokio::time::timeout(Self::PROBE, tokio::net::TcpStream::connect(addr)).await {
                Err(_) => {
                    return Self {
                        addr,
                        listener,
                        held,
                    }
                }
                Ok(Ok(stream)) => held.push(stream),
                Ok(Err(err)) => panic!(
                    "ConnectBlackHole: a connect to a full accept queue was refused ({err}) after \
                     {} held connections; this platform rejects instead of dropping, so no \
                     offline connect timeout can be produced this way",
                    held.len()
                ),
            }
        }
        panic!(
            "ConnectBlackHole: {} connects to a listener that never accepts all completed; no \
             connect ever hung on this platform",
            Self::MAX_HELD
        )
    }

    /// Accepts everything in the listener's queue and returns the peer addresses that are not
    /// the hole's own held connections: a connection that got there completed its connect.
    /// Call it only once nothing can still be connecting — accepting frees queue slots, so a
    /// connect still retrying afterwards would complete.
    pub(crate) async fn completed_connects(self) -> Vec<std::net::SocketAddr> {
        let held: std::collections::HashSet<_> = self
            .held
            .iter()
            .map(|stream| stream.local_addr().expect("local addr"))
            .collect();
        let mut others = Vec::new();
        while let Ok(accepted) =
            tokio::time::timeout(Duration::from_millis(100), self.listener.accept()).await
        {
            let (_, peer) = accepted.expect("accept");
            if !held.contains(&peer) {
                others.push(peer);
            }
        }
        others
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracing_capture_observes_output_from_a_spawned_task() {
        // Must NOT clear() the buffer (finding #7): TRACING_CAPTURE is process-global and shared
        // with every other test, including AC-002 which asserts the *absence* of a secret in it.
        // A clear() landing between AC-002's request and its read would mask a real leak. This
        // canary instead emits a unique marker and only checks that marker is present.
        let buffer = install_tracing_capture();
        let marker = "ss-canary-marker-7f3a-spawned";

        std::thread::spawn(move || {
            tracing::info!(target: "test_support", fixture_marker = marker, "fixture event");
        })
        .join()
        .expect("spawned tracing task should finish");

        let output = String::from_utf8(
            buffer
                .lock()
                .expect("tracing capture lock should not be poisoned")
                .clone(),
        )
        .expect("captured tracing output should be UTF-8");
        assert!(
            output.contains(marker),
            "the spawned task's marker must reach the process-global capture buffer"
        );
    }
}
