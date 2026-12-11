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

//! The crate's one implementation of "connect every declared MCP server, keep it connected, keep
//! its tool list current, and close it": [`McpFleet`], the fleet's **supervisor**. The server
//! binary and the eval CLI both start one (through [`crate::boot`]).
//!
//! **One task per server**, all owned by the fleet, which owns the catalog's `watch` sender. Each
//! task moves its server between two states and publishes a new [`ToolCatalog`] on every change
//! (and on every successful re-list), logging what changed ([`log_changes`]):
//!
//! | trigger | action |
//! |---|---|
//! | start | connect and `tools/list`, every server concurrently |
//! | a connect or `tools/list` fails | unavailable; retry after a backoff (500 ms doubling up to `[mcp].retry_backoff_max_ms`) |
//! | a `tools/call` fails as `Unreachable` / `SessionLost` | probe (re-list) now; concurrent failures coalesce into one probe ([`ProbeSignal`]) |
//! | `notifications/tools/list_changed`, or `[mcp].refresh_interval_ms` passed | probe |
//! | a probe fails | unavailable; retry after the current backoff, like any failure |
//!
//! Backoff: each failure waits the current backoff, which then doubles up to the cap. It returns
//! to its initial value only when a session that stayed ready for at least the cap fails. Probes
//! of one server are spaced: a probe starts no sooner than the initial backoff after the previous
//! listing ended; a request arriving earlier waits for the gap and is not lost.
//!
//! **Start** ([`McpFleet::start`]) waits under ONE deadline, `[mcp].tool_call_timeout_ms`, so the
//! worst case is one server's time, not the sum. [`StartMode::Degraded`] (the server binary)
//! returns once every server's first attempt has ended, or at the deadline, whatever is ready:
//! upstream state never stops boot. [`StartMode::AllReady`] (the eval CLI) keeps the old
//! all-or-nothing contract: the first failed server, or the deadline, ends it with a
//! [`FleetError`] after the fleet is shut down. Errors and logs name servers by config name only.
//!
//! **Handshakes are never abandoned.** rmcp 3.12.1 does not end a handshake request its worker
//! awaits inline when the handshake future is dropped (see
//! [`McpClient::open`](crate::mcp_client::McpClient)): the worker and its connection live until the
//! server answers, until the read timeout (call + 5 s) ends a silent server, or — against one that
//! sends keep-alives — for ever; and a late `initialize` answer then leaves a session the server
//! never sees deleted. Dropping a fresh HTTP client per attempt would not help (the worker holds
//! its own clone of it). So each connect attempt runs as its own task to its end, a server has at
//! most ONE attempt in flight, and the next one starts only after it ended: a retry loop leaves at
//! most one handshake connection per server open, however many retry periods pass
//! (`retries_never_stack_handshakes_on_a_server_that_never_answers`). A late answer is not lost:
//! the server becomes ready, and its session is closed (with its `DELETE`) at shutdown. The cost:
//! a server that holds a handshake open with keep-alives stays unavailable until it ends it.
//!
//! **Shutdown** ([`McpFleet::shutdown`]): the supervisor stops first — every task leaves its loop,
//! an attempt in flight is aborted (the process is ending), and each task hands back its session —
//! then the sessions are closed concurrently, each bounded by the call timeout. A session is only
//! reachable through its task, so nothing can reconnect after the close.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::Instrument;

use crate::config::McpConfig;
use crate::mcp_client::{
    connect_log_detail, log_detail, ErrorRef, ListedTool, McpClient, ProbeSignal,
};
use crate::mcp_topology::{BearerToken, ServerName, Topology};
use crate::tool_catalog::{
    log_changes, log_missing, AdmittedServer, CatalogReceiver, ServerListing, ToolCatalog,
};

/// The first wait before retrying a server (capped by `[mcp].retry_backoff_max_ms`).
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);

/// How [`McpFleet::start`] treats servers that are not ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartMode {
    /// Serve with whatever is ready once every server's first attempt ended, or at the deadline;
    /// the rest are unavailable and retried (the server binary, Q3).
    Degraded,
    /// Every server ready, or a [`FleetError`] (the eval CLI: a measurement over a partial fleet
    /// would be wrong without saying so).
    AllReady,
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

/// Why [`McpFleet::start`] failed ([`StartMode::AllReady`] only). Names servers by config name
/// only; the failure detail is in the log under the error ref (see [`failure_detail`] for what it
/// may contain).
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

/// Opens a session to the `i`-th server, with that server's probe signal.
pub(crate) type Connect = Arc<
    dyn Fn(usize, ProbeSignal) -> Pin<Box<dyn Future<Output = anyhow::Result<McpClient>> + Send>>
        + Send
        + Sync,
>;

/// The timings every server task runs on.
#[derive(Debug, Clone, Copy)]
struct Policy {
    /// Bounds a `tools/list` and a close.
    call: Duration,
    backoff_max: Duration,
    refresh: Duration,
}

impl Policy {
    fn of(config: &McpConfig) -> Self {
        Self {
            call: config.tool_call_timeout(),
            backoff_max: config.retry_backoff_max(),
            refresh: config.refresh_interval(),
        }
    }

    fn initial_backoff(self) -> Duration {
        INITIAL_BACKOFF.min(self.backoff_max)
    }
}

/// A server's slot in the published catalog.
enum Slot {
    Ready(Box<AdmittedServer>),
    Unavailable(SystemTime),
}

/// How a server's first attempt ended.
#[derive(Debug, Clone)]
enum FirstOutcome {
    Ready,
    Failed(FleetStage, ErrorRef),
}

/// What the tasks share: the slots the catalog is built from, and the catalog's sender.
struct Shared {
    state: Mutex<FleetState>,
    tx: watch::Sender<Arc<ToolCatalog>>,
    /// Bumped after every update, so `start` can wait for the first outcomes.
    events: watch::Sender<u64>,
    granted: BTreeSet<String>,
}

struct FleetState {
    slots: BTreeMap<ServerName, Slot>,
    first: BTreeMap<ServerName, FirstOutcome>,
    /// `start` has returned: from now on a change in the missing granted tools is logged.
    started: bool,
}

impl Shared {
    /// Put `slot` in place for `server`, record its first outcome (if this is it), and publish a
    /// new snapshot unless an unavailable server simply stayed unavailable.
    fn update(&self, server: &ServerName, slot: Slot, first: FirstOutcome) {
        let mut state = lock(&self.state);
        state.first.entry(server.clone()).or_insert(first);
        let unchanged = matches!(
            (&slot, state.slots.get(server)),
            (Slot::Unavailable(_), Some(Slot::Unavailable(_)))
        );
        if !unchanged {
            state.slots.insert(server.clone(), slot);
            let new = Arc::new(build_catalog(&state.slots));
            let old = self.tx.borrow().clone();
            log_changes(&old, &new);
            if state.started && old.missing(&self.granted) != new.missing(&self.granted) {
                log_missing(&new, &self.granted);
            }
            self.tx.send_replace(new);
        }
        drop(state);
        self.events.send_modify(|n| *n += 1);
    }
}

fn build_catalog(slots: &BTreeMap<ServerName, Slot>) -> ToolCatalog {
    let mut ready = Vec::new();
    let mut unavailable = Vec::new();
    for (name, slot) in slots {
        match slot {
            Slot::Ready(admitted) => ready.push(AdmittedServer::clone(admitted)),
            Slot::Unavailable(since) => unavailable.push((name.clone(), *since)),
        }
    }
    ToolCatalog::assemble(ready, unavailable)
}

/// The supervisor of every declared server (see the module docs).
pub struct McpFleet {
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
    tasks: Vec<JoinHandle<Option<(ServerName, McpClient)>>>,
    names: Vec<ServerName>,
    close_bound: Duration,
}

impl McpFleet {
    /// Start a supervisor for every server of `topology` under its `[mcp]` policy, and wait as
    /// `mode` says, at most `config.tool_call_timeout_ms`. `granted` is every granted MCP tool
    /// name: a change in which of them a snapshot lacks is logged by server and tool.
    ///
    /// # Errors
    ///
    /// [`FleetError`] under [`StartMode::AllReady`] only, after the fleet is shut down (every
    /// session that opened closed, each close bounded by the call timeout).
    pub async fn start(
        topology: &Topology,
        config: &McpConfig,
        mode: StartMode,
        granted: BTreeSet<String>,
    ) -> Result<Self, FleetError> {
        Self::start_labeled(topology, config, mode, granted, "all").await
    }

    /// [`start`](Self::start) for one Falcon-host variant: every supervisor log line carries
    /// `variant = label` (a URL-free group name, see
    /// [`Variant::label`](crate::mcp_topology::Variant::label)).
    ///
    /// # Errors
    ///
    /// As [`start`](Self::start).
    pub async fn start_labeled(
        topology: &Topology,
        config: &McpConfig,
        mode: StartMode,
        granted: BTreeSet<String>,
        label: &str,
    ) -> Result<Self, FleetError> {
        let specs = topology.servers().to_vec();
        let entries = specs
            .iter()
            .map(|spec| (spec.name().clone(), spec.token().cloned()))
            .collect();
        let open_config = config.clone();
        let connect: Connect = Arc::new(move |i, probe| {
            let spec = specs[i].clone();
            let config = open_config.clone();
            Box::pin(
                async move { McpClient::open(spec.endpoint(), spec.token(), &config, probe).await },
            )
        });
        Self::start_with(entries, config, mode, granted, connect, label).await
    }

    /// A fleet over in-memory stubs driven by `servers`' controls (tests; no socket, so a test
    /// may pause tokio's clock).
    #[cfg(test)]
    pub(crate) async fn start_over_stubs(
        servers: &[(&str, &crate::test_support::StubControl)],
        config: &McpConfig,
        mode: StartMode,
        granted: BTreeSet<String>,
    ) -> Result<Self, FleetError> {
        let entries = servers
            .iter()
            .map(|(name, _)| (ServerName::parse(name).expect("valid name"), None))
            .collect();
        let controls: Vec<crate::test_support::StubControl> = servers
            .iter()
            .map(|(_, control)| (*control).clone())
            .collect();
        let open_config = config.clone();
        let connect: Connect = Arc::new(move |i, probe| {
            let control = controls[i].clone();
            let config = open_config.clone();
            Box::pin(async move {
                crate::test_support::in_memory_client_with(&control, &config, probe).await
            })
        });
        Self::start_with(entries, config, mode, granted, connect, "test").await
    }

    /// [`start`](Self::start) over any `connect` — the seam the in-memory tests use.
    pub(crate) async fn start_with(
        entries: Vec<(ServerName, Option<BearerToken>)>,
        config: &McpConfig,
        mode: StartMode,
        granted: BTreeSet<String>,
        connect: Connect,
        label: &str,
    ) -> Result<Self, FleetError> {
        let span = tracing::info_span!("mcp_variant", variant = %label);
        let policy = Policy::of(config);
        let deadline = policy.call;
        let deadline_at = tokio::time::Instant::now() + deadline;
        let boot = SystemTime::now();
        let slots = entries
            .iter()
            .map(|(name, _)| (name.clone(), Slot::Unavailable(boot)))
            .collect();
        let (tx, _) = watch::channel(Arc::new(build_catalog(&slots)));
        let (events, mut changed) = watch::channel(0);
        let shared = Arc::new(Shared {
            state: Mutex::new(FleetState {
                slots,
                first: BTreeMap::new(),
                started: false,
            }),
            tx,
            events,
            granted,
        });
        let (stop, _) = watch::channel(false);
        let names: Vec<ServerName> = entries.iter().map(|(name, _)| name.clone()).collect();
        let tasks = entries
            .into_iter()
            .enumerate()
            .map(|(index, (name, token))| {
                let task = ServerTask {
                    index,
                    name,
                    token,
                    connect: connect.clone(),
                    probe: ProbeSignal::default(),
                    shared: shared.clone(),
                    policy,
                    stop: stop.subscribe(),
                };
                tokio::spawn(task.run().instrument(span.clone()))
            })
            .collect();
        let fleet = Self {
            shared,
            stop,
            tasks,
            names,
            close_bound: deadline,
        };

        let verdict = loop {
            if let Some(verdict) = fleet.verdict(mode) {
                break verdict;
            }
            match tokio::time::timeout_at(deadline_at, changed.changed()).await {
                Ok(_) => {}
                Err(_elapsed) => break fleet.at_deadline(mode, deadline),
            }
        };
        match verdict {
            Ok(()) => {
                let catalog = {
                    let mut state = lock(&fleet.shared.state);
                    state.started = true;
                    fleet.shared.tx.borrow().clone()
                };
                for server in catalog.servers().filter(|server| !server.is_ready()) {
                    tracing::warn!(
                        server = %server.name(),
                        "MCP server not ready at start; serving without it and retrying"
                    );
                }
                log_missing(&catalog, &fleet.shared.granted);
                Ok(fleet)
            }
            Err(err) => {
                fleet.shutdown().await;
                Err(err)
            }
        }
    }

    /// What start should do now, if it need not wait any longer.
    fn verdict(&self, mode: StartMode) -> Option<Result<(), FleetError>> {
        let state = lock(&self.shared.state);
        match mode {
            StartMode::Degraded => self
                .names
                .iter()
                .all(|name| state.first.contains_key(name))
                .then_some(Ok(())),
            StartMode::AllReady => {
                let failed = self
                    .names
                    .iter()
                    .find_map(|name| match state.first.get(name) {
                        Some(FirstOutcome::Failed(stage, ref_id)) => Some(FleetError::Failed {
                            server: name.clone(),
                            stage: *stage,
                            ref_id: ref_id.clone(),
                        }),
                        _ => None,
                    });
                match failed {
                    Some(err) => Some(Err(err)),
                    None => self
                        .names
                        .iter()
                        .all(|name| matches!(state.slots.get(name), Some(Slot::Ready(_))))
                        .then_some(Ok(())),
                }
            }
        }
    }

    /// What start returns at the deadline.
    fn at_deadline(&self, mode: StartMode, deadline: Duration) -> Result<(), FleetError> {
        match mode {
            StartMode::Degraded => Ok(()),
            StartMode::AllReady => {
                let state = lock(&self.shared.state);
                Err(FleetError::NotReady {
                    servers: self
                        .names
                        .iter()
                        .filter(|name| !matches!(state.slots.get(*name), Some(Slot::Ready(_))))
                        .cloned()
                        .collect(),
                    deadline,
                })
            }
        }
    }

    /// The current snapshot.
    pub fn catalog(&self) -> Arc<ToolCatalog> {
        self.shared.tx.borrow().clone()
    }

    /// A receiver of every snapshot the supervisor publishes, for
    /// [`AppState`](crate::appstate::AppState).
    pub fn subscribe(&self) -> CatalogReceiver {
        self.shared.tx.subscribe()
    }

    /// Every declared server's name, in name order.
    pub fn server_names(&self) -> &[ServerName] {
        &self.names
    }

    /// Stop the supervisor, then close every session concurrently, each bounded by the call
    /// timeout (see the module docs). Failures are logged by server name.
    pub async fn shutdown(mut self) {
        let _ = self.stop.send(true);
        let tasks = std::mem::take(&mut self.tasks);
        let sessions = futures::future::join_all(tasks)
            .await
            .into_iter()
            .filter_map(|joined| joined.ok().flatten())
            .collect();
        close_all(sessions, self.close_bound, McpClient::shutdown).await;
    }
}

impl Drop for McpFleet {
    /// A fleet dropped without [`shutdown`](Self::shutdown) still stops its tasks (their sessions
    /// are dropped, not closed).
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// One server's supervisor task.
struct ServerTask {
    index: usize,
    name: ServerName,
    token: Option<BearerToken>,
    connect: Connect,
    probe: ProbeSignal,
    shared: Arc<Shared>,
    policy: Policy,
    stop: watch::Receiver<bool>,
}

/// How a bounded `tools/list` ended.
enum Listed {
    Tools(Vec<ListedTool>),
    Failed(FleetStage, ErrorRef),
    Stopped,
}

/// How serving a ready session ended. Both arms hand the session back: the fleet closes it or
/// returns it to the caller. An enum rather than a `Result`, whose `Err` arm would carry the
/// whole session (clippy `result_large_err`).
enum Served {
    /// The fleet is stopping.
    Stopped(McpClient),
    /// A probe failed; the session must be closed and the server marked unavailable.
    ProbeFailed(McpClient, FleetStage, ErrorRef),
}

impl ServerTask {
    /// Connect, list, serve probes; on any failure become unavailable and retry. Returns the
    /// session it holds when the fleet stops.
    async fn run(mut self) -> Option<(ServerName, McpClient)> {
        let mut backoff = self.policy.initial_backoff();
        loop {
            // ONE attempt at a time, run to its end (see the module docs).
            let mut attempt = tokio::spawn((self.connect)(self.index, self.probe.clone()));
            let opened = tokio::select! {
                joined = &mut attempt => joined,
                () = stopped(&mut self.stop) => {
                    attempt.abort();
                    return None;
                }
            };
            let failure = match opened {
                Ok(Ok(client)) => match self.list(&client).await {
                    Listed::Tools(tools) => {
                        self.set_ready(&client, tools);
                        let ready_at = tokio::time::Instant::now();
                        match self.serve(client).await {
                            Served::Stopped(client) => return Some((self.name, client)),
                            Served::ProbeFailed(client, stage, ref_id) => {
                                // A failed probe is a failure like any other. Only a session that
                                // stayed ready for at least the backoff cap earns a fresh backoff,
                                // so a flapping server is retried exponentially slower.
                                if ready_at.elapsed() >= self.policy.backoff_max {
                                    backoff = self.policy.initial_backoff();
                                }
                                self.shared.update(
                                    &self.name,
                                    Slot::Unavailable(SystemTime::now()),
                                    FirstOutcome::Failed(stage, ref_id.clone()),
                                );
                                self.close(client).await;
                                (stage, ref_id)
                            }
                        }
                    }
                    Listed::Stopped => return Some((self.name, client)),
                    Listed::Failed(stage, ref_id) => {
                        self.close(client).await;
                        (stage, ref_id)
                    }
                },
                Ok(Err(err)) => {
                    let detail = connect_log_detail(&err);
                    let ref_id = ErrorRef::generate();
                    self.log_failure(FleetStage::Connect, &ref_id, &detail);
                    (FleetStage::Connect, ref_id)
                }
                Err(join) => {
                    let ref_id = ErrorRef::generate();
                    let detail = if join.is_panic() {
                        "the connect task panicked"
                    } else {
                        "the connect task was cancelled"
                    };
                    self.log_failure(FleetStage::Connect, &ref_id, detail);
                    (FleetStage::Connect, ref_id)
                }
            };
            self.shared.update(
                &self.name,
                Slot::Unavailable(SystemTime::now()),
                FirstOutcome::Failed(failure.0, failure.1),
            );
            tokio::select! {
                () = tokio::time::sleep(backoff) => {}
                () = stopped(&mut self.stop) => return None,
            }
            backoff = (backoff * 2).min(self.policy.backoff_max);
        }
    }

    /// Serve a ready session: probe on request or when the refresh interval passes, each probe
    /// starting no sooner than [`Policy::initial_backoff`] after the previous listing ended (a
    /// request arriving earlier stays pending and runs after the gap). [`Served::Stopped`] when the
    /// fleet stops; [`Served::ProbeFailed`] with the session and probe failure so the caller can
    /// measure its ready uptime and publish unavailable before waiting for close.
    async fn serve(&mut self, client: McpClient) -> Served {
        let mut listed_at = tokio::time::Instant::now();
        loop {
            tokio::select! {
                () = self.probe.requested() => {}
                () = tokio::time::sleep(self.policy.refresh) => {}
                () = stopped(&mut self.stop) => return Served::Stopped(client),
            }
            tokio::select! {
                () = tokio::time::sleep_until(listed_at + self.policy.initial_backoff()) => {}
                () = stopped(&mut self.stop) => return Served::Stopped(client),
            }
            self.probe.begin();
            let listed = self.list(&client).await;
            self.probe.finish();
            listed_at = tokio::time::Instant::now();
            match listed {
                Listed::Tools(tools) => self.set_ready(&client, tools),
                Listed::Stopped => return Served::Stopped(client),
                Listed::Failed(stage, ref_id) => return Served::ProbeFailed(client, stage, ref_id),
            }
        }
    }

    /// `tools/list` on `client`, bounded by the call timeout; a failure is logged once.
    async fn list(&mut self, client: &McpClient) -> Listed {
        let handle = client.handle();
        let call = self.policy.call;
        let listed = tokio::select! {
            listed = tokio::time::timeout(call, handle.list_tools_unbounded()) => listed,
            () = stopped(&mut self.stop) => return Listed::Stopped,
        };
        match listed {
            Ok(Ok(tools)) => Listed::Tools(tools),
            Ok(Err(err)) => {
                let ref_id = err.ref_id().clone();
                self.log_failure(FleetStage::ListTools, &ref_id, err.detail());
                Listed::Failed(FleetStage::ListTools, ref_id)
            }
            Err(_elapsed) => {
                let ref_id = ErrorRef::generate();
                let detail = format!("tools/list did not complete within {} ms", call.as_millis());
                self.log_failure(FleetStage::ListTools, &ref_id, &detail);
                Listed::Failed(FleetStage::ListTools, ref_id)
            }
        }
    }

    /// Publish `client`'s listing as this server's ready slot.
    fn set_ready(&self, client: &McpClient, tools: Vec<ListedTool>) {
        let admitted = AdmittedServer::admit(ServerListing {
            name: self.name.clone(),
            handle: client.handle(),
            tools,
            conventions: client.server_instructions(),
        });
        self.shared.update(
            &self.name,
            Slot::Ready(Box::new(admitted)),
            FirstOutcome::Ready,
        );
    }

    /// Close a session this task gives up, bounded by the call timeout.
    async fn close(&self, client: McpClient) {
        close_all(
            vec![(self.name.clone(), client)],
            self.policy.call,
            McpClient::shutdown,
        )
        .await;
    }

    fn log_failure(&self, stage: FleetStage, ref_id: &ErrorRef, detail: &str) {
        log_failure(
            &self.name,
            stage,
            ref_id,
            &failure_detail(detail, self.token.as_ref()),
        );
    }
}

/// Resolves once the fleet is told to stop (or the fleet is gone).
async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

/// Close `sessions` concurrently with `close`, each given up after `bound`. Generic over the
/// session and its close so a test can drive the failure log line with a close that fails.
async fn close_all<S, F, Fut>(sessions: Vec<(ServerName, S)>, bound: Duration, close: F)
where
    F: Fn(S) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    futures::future::join_all(sessions.into_iter().map(|(name, session)| {
        let closing = close(session);
        async move {
            match tokio::time::timeout(bound, closing).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => log_close_failure(&name, &err),
                Err(_) => tracing::warn!(
                    server = %name,
                    bound_ms = bound.as_millis() as u64,
                    "MCP session close did not finish in time; abandoned"
                ),
            }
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

/// Redact the server's configured token in the allow-listed failure detail. Connect errors
/// omit upstream response text, while list errors can retain JSON-RPC message and data.
/// [`log_detail`] then redacts URLs, escapes control characters and caps the final field.
/// Exact token replacement does not cover a token fragment or an arbitrary bare path.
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

/// Log a server's failed connect or `tools/list` once, under `ref_id`.
fn log_failure(server: &ServerName, stage: FleetStage, ref_id: &ErrorRef, detail: &str) {
    tracing::error!(
        server = %server,
        stage = stage.as_str(),
        error_ref = %ref_id,
        detail = %log_detail(detail),
        "MCP server failed to start"
    );
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests;
