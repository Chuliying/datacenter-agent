// Copyright (c) 2026 datacenter-agent contributors. All rights reserved.

//! The availability half of authorization (T08), through the real router: a fleet with one
//! server down, both prompt routes (`/agent/stream`, `/v1/chat/completions`), `/ready`, and the
//! one-snapshot-per-request rule. Test-only.
//!
//! The fixture adds an `eng` server whose one tool `eng__e_charge` the `charging` intent and the
//! `opperf` permission need (the shipped config grants nothing on `eng`, so the test grants it on
//! the state it drives). A `revenue` question needs only `datacenter`.
//!
//! These tests talk to the scripted LLM over a real socket, so they run on real time with short
//! timeouts (the fleet's deadline is [`DEADLINE`]); the in-memory MCP stubs need no socket.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::StatusCode;
use tower::ServiceExt;

use crate::appstate::AppState;
use crate::config::{AppConfig, McpConfig};
use crate::fault::StableCode;
use crate::fault_taint::{drive, INSIGHT_PROMPT, SS_TOOLS, STARCHARGER_FINANCE, STARTRADE_FINANCE};
use crate::mcp_error_taint::{captured_log, guarded, timeout_config, DATA_TOOLS};
use crate::mcp_fleet::{McpFleet, StartMode};
use crate::mcp_topology::ServerName;
use crate::test_support::{
    install_tracing_capture, runtime_app_state_over_catalog, stub_mcp_with_tools,
    CapturingAuditSink, ScriptedChatCompletions, ScriptedPermissionsProvider, StubControl,
    StubListing, TEST_TOKEN,
};
use crate::tool_catalog::{CatalogReceiver, ToolCatalog};

/// The fleet's start deadline (= call timeout) in these tests.
const DEADLINE: Duration = Duration::from_millis(300);
const OPPERF: &str = "hdrenewables:elecsvc:starcharger:opperf";
/// A `charging` question: with the fixture's grants it needs `eng__e_charge`.
const CHARGING_PROMPT: &str = "最近三個月的充電度數";
const ENG_TOOL: &str = "eng__e_charge";
/// An `eng` tool the fixture grants to both SS routes.
const ENG_SS_TOOL: &str = "eng__e_ss";
/// The SS routes (any prompt: they gate on `[authz].ss_chat_permissions`, not on the intent).
const SS_ROUTES: [&str; 2] = ["/ss-chat/stream", "/ss-report"];
const SENTENCE: &str = "A data source this request needs is temporarily unavailable.";

fn fleet_config() -> McpConfig {
    McpConfig {
        retry_backoff_max_ms: std::num::NonZeroU64::new(50).expect("non-zero"),
        refresh_interval_ms: std::num::NonZeroU64::new(3_600_000).expect("non-zero"),
        ..timeout_config(DEADLINE)
    }
}

/// Every MCP tool the fixture grants: the shipped grants plus `eng__e_charge`.
fn granted() -> BTreeSet<String> {
    let config = AppConfig::load("config/config.toml").expect("shipped config should load");
    let mut granted = crate::tool_catalog::granted_tools(&config);
    granted.insert(ENG_TOOL.into());
    granted.insert(ENG_SS_TOOL.into());
    granted
}

/// `datacenter` (every shipped data tool, answering) and `eng` (`e_charge`, listing as `eng_listing`).
fn controls(eng_listing: StubListing) -> (StubControl, StubControl) {
    (
        StubControl::new(&[DATA_TOOLS, SS_TOOLS].concat(), StubListing::Answer, None),
        StubControl::new(&["e_charge", "e_ss"], eng_listing, None),
    )
}

async fn start_fleet(datacenter: &StubControl, eng: &StubControl) -> McpFleet {
    McpFleet::start_over_stubs(
        &[("datacenter", datacenter), ("eng", eng)],
        &fleet_config(),
        StartMode::Degraded,
        granted(),
    )
    .await
    .expect("a degraded start never fails on upstream state")
}

/// The runtime-wired state over `catalog`, granting `eng__e_charge` to the `charging` intent, the
/// `opperf` permission and the insight fetcher, and `eng__e_ss` to both SS fetchers.
async fn state_over(
    llm: &ScriptedChatCompletions,
    catalog: CatalogReceiver,
    audit: Arc<CapturingAuditSink>,
) -> AppState {
    let mut state = runtime_app_state_over_catalog(
        ScriptedPermissionsProvider::documented(123, &[]),
        llm.base_url.clone(),
        catalog,
        audit,
    )
    .await;
    state
        .authz
        .intent_tools
        .insert("charging".into(), vec![ENG_TOOL.into()]);
    state
        .authz
        .permission_tools
        .insert(OPPERF.into(), vec![ENG_TOOL.into()]);
    state.insight_grants.fetcher.push(ENG_TOOL.into());
    state.ss_chat_grants.fetcher.push(ENG_SS_TOOL.into());
    state.ss_report_grants.fetcher.push(ENG_SS_TOOL.into());
    state
}

/// `state` with the caller holding exactly `permissions`.
fn as_user(state: &AppState, permissions: &[&str]) -> AppState {
    let mut state = state.clone();
    state.falcon_hosts = std::sync::Arc::new(crate::server::falcon::FalconHosts::single(
        crate::test_support::TEST_FALCON_HOST,
        ScriptedPermissionsProvider::documented(123, permissions),
    ));
    state
}

fn body_for(uri: &str, prompt: &str) -> serde_json::Value {
    if uri.starts_with("/v1") {
        serde_json::json!({
            "model": "test/model",
            "messages": [{"role": "user", "content": prompt}],
            "stream": false,
        })
    } else {
        serde_json::json!({ "prompt": prompt })
    }
}

const ROUTES: [&str; 2] = ["/agent/stream", "/v1/chat/completions"];

/// A `200` answer: no error object, no `error` SSE frame, no refusal.
fn assert_answered(uri: &str, status: StatusCode, text: &str) {
    assert_eq!(status, StatusCode::OK, "{uri}: {text}");
    assert!(!text.contains("\"error\""), "{uri}: {text}");
    assert!(!text.contains("refusal"), "{uri}: {text}");
}

/// The authorization refusal (`200`, `authz.insufficient`).
fn assert_refused(uri: &str, status: StatusCode, text: &str) {
    assert_eq!(status, StatusCode::OK, "{uri}: {text}");
    if uri.starts_with("/v1") {
        let json: serde_json::Value = serde_json::from_str(text).expect("JSON");
        assert_eq!(json["x_refusal_code"], "authz.insufficient", "{text}");
    } else {
        assert!(
            text.contains(r#"{"event":"refusal","code":"authz.insufficient"}"#),
            "{text}"
        );
    }
    assert!(!text.contains("upstream.source_unavailable"), "{text}");
}

/// The new code: `503`, the fixed sentence and a ref, nothing else — exactly the shape each route
/// gives a sealed fault before its stream (the JSON envelope; the OpenAI error object). Returns
/// the ref.
fn assert_source_unavailable(uri: &str, status: StatusCode, text: &str) -> String {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {text}");
    let json: serde_json::Value = serde_json::from_str(text).unwrap_or_else(|_| panic!("{text}"));
    let (message, object) = if uri.starts_with("/v1") {
        assert_eq!(json["error"]["type"], "server_error", "{text}");
        assert_eq!(
            json["error"]["code"], "upstream.source_unavailable",
            "{text}"
        );
        assert_eq!(
            json["error"].as_object().expect("object").len(),
            3,
            "{text}"
        );
        (json["error"]["message"].as_str().expect("message"), &json)
    } else {
        assert_eq!(json["code"], "upstream.source_unavailable", "{text}");
        assert_eq!(json.as_object().expect("object").len(), 2, "{text}");
        (json["error"].as_str().expect("error"), &json)
    };
    let reference = message
        .strip_prefix(SENTENCE)
        .and_then(|rest| rest.strip_prefix(" (error ref "))
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("{uri}: not the fixed sentence + ref: {object}"));
    assert!(reference.starts_with("err-"), "{message}");
    for leak in ["eng", "e_charge", "datacenter", "memory", "http"] {
        assert!(!text.contains(leak), "{uri}: `{leak}` on the wire: {text}");
    }
    reference.to_string()
}

/// The `error_code` of every `response_failed` audit record.
fn failed_codes(audit: &CapturingAuditSink) -> Vec<String> {
    audit
        .records()
        .iter()
        .map(|r| serde_json::from_str::<serde_json::Value>(r).expect("JSON"))
        .filter(|r| r["event"]["type"] == "response_failed")
        .map(|r| {
            r["event"]["error_code"]
                .as_str()
                .expect("string")
                .to_string()
        })
        .collect()
}

async fn wait_for(rx: &mut CatalogReceiver, ready: impl Fn(&ToolCatalog) -> bool) {
    rx.wait_for(|catalog| ready(catalog))
        .await
        .expect("the fleet is alive");
}

fn is_ready(catalog: &ToolCatalog, server: &str) -> bool {
    catalog.server(server).is_some_and(|s| s.is_ready())
}

/// Degraded boot, permission first, the new code on both routes, and recovery without restart:
/// `eng` never answers `tools/list`, so the fleet starts at the deadline with `datacenter` only.
/// A revenue question (datacenter only) is answered; a charging question from an `opperf` user is
/// `503 upstream.source_unavailable` — audited as that stable code, its log line naming the
/// missing tool and server under the client's ref — not `authz.insufficient`; the same question
/// from a user without `opperf` is `authz.insufficient` while `eng` is still down (permission is
/// decided first). Once `eng` answers, the next charging question is answered and reaches `eng`.
#[tokio::test]
async fn a_request_needing_a_down_server_is_source_unavailable_and_recovers_without_restart() {
    guarded(async {
        install_tracing_capture();
        let llm = ScriptedChatCompletions::start();
        let (datacenter, eng) = controls(StubListing::Never);
        let started = std::time::Instant::now();
        let fleet = start_fleet(&datacenter, &eng).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= DEADLINE && elapsed < DEADLINE * 3,
            "serving starts at the deadline: {elapsed:?}"
        );
        assert!(is_ready(&fleet.catalog(), "datacenter"));
        assert!(!is_ready(&fleet.catalog(), "eng"));
        let audit = Arc::new(CapturingAuditSink::default());
        let state = state_over(&llm, fleet.subscribe(), audit.clone()).await;
        let stable: Vec<&str> = StableCode::ALL.iter().map(|c| c.as_str()).collect();

        for uri in ROUTES {
            // Needs only the ready server.
            let calls = datacenter.calls();
            let user = as_user(&state, &[STARCHARGER_FINANCE, OPPERF]);
            let (status, text) = drive(user, uri, body_for(uri, INSIGHT_PROMPT)).await;
            assert_answered(uri, status, &text);
            assert!(datacenter.calls() > calls, "{uri}: datacenter was called");

            // Needs the down one.
            let before = failed_codes(&audit).len();
            let user = as_user(&state, &[OPPERF]);
            let (status, text) = drive(user, uri, body_for(uri, CHARGING_PROMPT)).await;
            let reference = assert_source_unavailable(uri, status, &text);
            let codes = failed_codes(&audit);
            assert_eq!(codes.len(), before + 1, "{uri}: one ResponseFailed");
            let recorded = codes.last().expect("recorded").as_str();
            assert_eq!(recorded, "upstream.source_unavailable", "{uri}");
            assert!(stable.contains(&recorded), "{uri}: {recorded}");
            let log = captured_log();
            let line = log
                .lines()
                .find(|line| line.contains(&reference))
                .unwrap_or_else(|| panic!("{uri}: no log line under {reference}"));
            assert!(line.contains(ENG_TOOL), "{line}");
            assert!(line.contains("server eng"), "{line}");

            // Same question, no permission: refused, while eng is still down.
            let user = as_user(&state, &[STARCHARGER_FINANCE]);
            let (status, text) = drive(user, uri, body_for(uri, CHARGING_PROMPT)).await;
            assert_refused(uri, status, &text);
            assert_eq!(
                failed_codes(&audit).last().map(String::as_str),
                Some("authz.insufficient")
            );
        }
        // The SS routes: their grant holds `eng__e_ss`, on the down server. A permitted caller
        // gets 503 before any LLM or MCP call; an unpermitted one is refused — never told the
        // source is down (permission first).
        for uri in SS_ROUTES {
            let (llm_before, dc_before) = (llm.requests(), datacenter.calls());
            let before = failed_codes(&audit).len();
            let user = as_user(&state, &[STARTRADE_FINANCE]);
            let (status, text) = drive(user, uri, body_for(uri, "日照時數")).await;
            assert_source_unavailable(uri, status, &text);
            let codes = failed_codes(&audit);
            assert_eq!(codes.len(), before + 1, "{uri}: one ResponseFailed");
            assert_eq!(codes[before], "upstream.source_unavailable", "{uri}");
            assert_eq!(llm.requests(), llm_before, "{uri}: no LLM call");
            assert_eq!(datacenter.calls(), dc_before, "{uri}: no MCP call");

            let user = as_user(&state, &[STARCHARGER_FINANCE]);
            let (status, text) = drive(user, uri, body_for(uri, "日照時數")).await;
            assert_refused(uri, status, &text);
            assert_eq!(
                failed_codes(&audit).last().map(String::as_str),
                Some("authz.insufficient"),
                "{uri}"
            );
        }
        assert_eq!(eng.calls(), 0);

        // Recovery: the next request succeeds, no restart.
        eng.set_listing(StubListing::Answer);
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| is_ready(c, "eng")).await;
        for uri in ROUTES {
            let calls = eng.calls();
            let user = as_user(&state, &[OPPERF]);
            let (status, text) = drive(user, uri, body_for(uri, CHARGING_PROMPT)).await;
            assert_answered(uri, status, &text);
            assert!(eng.calls() > calls, "{uri}: eng was called");
        }
        fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn unused_charter_tools_cannot_block_agent_or_openai_requests() {
    guarded(async {
        let llm = ScriptedChatCompletions::start();
        let (datacenter, eng) = controls(StubListing::Never);
        let fleet = start_fleet(&datacenter, &eng).await;
        assert!(!is_ready(&fleet.catalog(), "eng"));
        assert!(fleet.catalog().lookup(ENG_TOOL).is_none());
        let mut state = state_over(
            &llm,
            fleet.subscribe(),
            Arc::new(CapturingAuditSink::default()),
        )
        .await;
        state.insight_grants.charter.push(ENG_TOOL.into());

        for uri in ROUTES {
            // Reports have no charter, even if this caller holds its tool's permission.
            let report = as_user(&state, &[STARCHARGER_FINANCE, OPPERF]);
            let (status, text) = drive(report, uri, body_for(uri, "給我一份完整的報告")).await;
            assert_answered(uri, status, &text);
            assert!(text.contains("falcon-report"), "{uri}: {text}");

            // The insight charter is built with the caller's narrowed grant.
            let insight = as_user(&state, &[STARCHARGER_FINANCE]);
            let (status, text) = drive(insight, uri, body_for(uri, INSIGHT_PROMPT)).await;
            assert_answered(uri, status, &text);
        }
        fleet.shutdown().await;
    })
    .await;
}

/// A granted tool the server stops advertising (here on `notifications/tools/list_changed`; the
/// periodic refresh takes the same path) leaves the published snapshot: the supervisor logs the
/// server and the tool, and a request that needs it is `503 upstream.source_unavailable` on both
/// routes.
#[tokio::test]
async fn a_granted_tool_that_disappears_on_refresh_is_source_unavailable_and_logged() {
    guarded(async {
        install_tracing_capture();
        let llm = ScriptedChatCompletions::start();
        let (datacenter, eng) = controls(StubListing::Answer);
        let fleet = start_fleet(&datacenter, &eng).await;
        assert!(fleet.catalog().lookup(ENG_TOOL).is_some());
        let audit = Arc::new(CapturingAuditSink::default());
        let state = state_over(&llm, fleet.subscribe(), audit.clone()).await;

        eng.set_tools(&["e_other"]);
        eng.notify_list_changed().await;
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| c.lookup(ENG_TOOL).is_none()).await;
        let log = captured_log();
        let line = log
            .lines()
            .find(|line| line.contains("granted MCP tool unavailable") && line.contains(ENG_TOOL))
            .expect("the supervisor logs the missing granted tool");
        assert!(line.contains("server=eng"), "{line}");
        assert!(line.contains("not advertised"), "{line}");

        for uri in ROUTES {
            let user = as_user(&state, &[OPPERF]);
            let (status, text) = drive(user, uri, body_for(uri, CHARGING_PROMPT)).await;
            assert_source_unavailable(uri, status, &text);
        }
        assert_eq!(
            failed_codes(&audit),
            ["upstream.source_unavailable", "upstream.source_unavailable"]
        );
        fleet.shutdown().await;
    })
    .await;
}

/// An audit sink that publishes `replacement` on every write: the first write is the prelude's
/// `RequestReceived`, after the handler took its snapshot and before authorization, the prompt,
/// the tool array and every tool call.
struct PublishingAuditSink {
    inner: CapturingAuditSink,
    tx: tokio::sync::watch::Sender<Arc<ToolCatalog>>,
    replacement: Arc<ToolCatalog>,
}

#[async_trait::async_trait]
impl crate::runtime::audit::AuditSink for PublishingAuditSink {
    async fn write(
        &self,
        ctx: &crate::runtime::audit::AuditCtx,
        seq: u64,
        event: crate::runtime::audit::AuditEvent,
    ) -> crate::runtime::error::RuntimeResult<()> {
        self.tx.send_replace(self.replacement.clone());
        self.inner.write(ctx, seq, event).await
    }
}

/// Request consistency, on the agent, OpenAI and both SS routes: a request uses the ONE snapshot
/// it took at its start. A new snapshot —
/// every server unavailable — is published as soon as the request's prelude writes its first
/// audit record and again at every later record; the request still authorizes, prompts, offers
/// tools and routes its calls from the old snapshot: it is answered, every LLM request carried
/// the same non-empty data-tool array, and the calls reached the old server. A handler that reads
/// the catalog a second time (for authorization, the pipeline or a call) sees no tools and fails
/// this test (checked by making `authorize_agent_route` read `state.tool_catalog()`: 503).
#[tokio::test]
async fn a_snapshot_published_mid_request_does_not_change_that_request() {
    guarded(async {
        install_tracing_capture();
        for uri in ROUTES.into_iter().chain(SS_ROUTES) {
            let llm = ScriptedChatCompletions::start();
            let session = stub_mcp_with_tools(DATA_TOOLS.iter().chain(SS_TOOLS).copied()).await;
            let (tx, rx) = tokio::sync::watch::channel(session.catalog.clone());
            let now = SystemTime::now();
            let replacement = Arc::new(ToolCatalog::assemble(
                Vec::new(),
                ["datacenter", "eng"]
                    .into_iter()
                    .map(|name| (ServerName::parse(name).expect("name"), now))
                    .collect(),
            ));
            let sink = Arc::new(PublishingAuditSink {
                inner: CapturingAuditSink::default(),
                tx,
                replacement: replacement.clone(),
            });
            let state = runtime_app_state_over_catalog(
                ScriptedPermissionsProvider::documented(
                    123,
                    &[STARCHARGER_FINANCE, STARTRADE_FINANCE],
                ),
                llm.base_url.clone(),
                rx,
                sink.clone(),
            )
            .await;
            let (status, text) = drive(state.clone(), uri, body_for(uri, INSIGHT_PROMPT)).await;
            if uri == "/ss-report" {
                // The scripted LLM cannot fill `emit_ss_report`, so this run ends in a composer
                // error frame; what matters here is that it got past authorization and fetched
                // from the old snapshot.
                assert_eq!(status, StatusCode::OK, "{uri}: {text}");
                assert!(
                    !text.contains("upstream.source_unavailable"),
                    "{uri}: {text}"
                );
            } else {
                assert_answered(uri, status, &text);
            }
            assert!(
                Arc::ptr_eq(&state.tool_catalog(), &replacement),
                "{uri}: the new snapshot was published during the request"
            );
            assert!(
                session.tool_calls() > 0,
                "{uri}: calls reached the old server"
            );
            let data_tool_arrays: Vec<Vec<String>> = llm
                .request_bodies()
                .iter()
                .map(|body| serde_json::from_str::<serde_json::Value>(body).expect("JSON"))
                .map(|body| {
                    body["tools"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|tool| tool["function"]["name"].as_str())
                        .filter(|name| name.starts_with("datacenter__"))
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .filter(|names| !names.is_empty())
                .collect();
            assert!(!data_tool_arrays.is_empty(), "{uri}: no data tools offered");
            assert!(
                data_tool_arrays.windows(2).all(|w| w[0] == w[1]),
                "{uri}: {data_tool_arrays:?}"
            );
        }
    })
    .await;
}

/// A local endpoint that answers every request `200` with no body (the `/ready` LLM probe).
pub(crate) async fn reachable_llm() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });
    format!("http://{addr}/v1")
}

async fn get_ready(state: AppState, query: &str) -> (StatusCode, String) {
    let response = crate::server::route::build_router(state)
        .oneshot(
            axum::http::Request::builder()
                .method("GET")
                .uri(format!("/ready{query}"))
                .header("authorization", format!("Bearer {TEST_TOKEN}"))
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router request should complete");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (status, String::from_utf8(bytes.to_vec()).expect("utf8"))
}

/// `/ready`: `200` while the LLM settings are complete and at least one server is ready, whatever
/// the others; `?strict=true` is `503` while any server is unavailable or any granted tool is
/// missing. The body lists every server's state and its missing granted tools by config name only
/// — no URL, no error text. No ready server is `503` even without `strict`; a malformed `strict`
/// is `400`.
#[tokio::test]
async fn ready_reports_each_server_and_strict_requires_every_granted_tool() {
    guarded(async {
        let llm_url = reachable_llm().await;
        let (datacenter, eng) = controls(StubListing::Never);
        let fleet = start_fleet(&datacenter, &eng).await;
        let audit = Arc::new(CapturingAuditSink::default());
        let mut state = runtime_app_state_over_catalog(
            ScriptedPermissionsProvider::documented(123, &[]),
            llm_url.clone(),
            fleet.subscribe(),
            audit,
        )
        .await;

        // An unavailable server holding NO granted tool: default 200, strict 503 (strict checks
        // server state, not only missing tools).
        let (status, text) = get_ready(state.clone(), "").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let (status, text) = get_ready(state.clone(), "?strict=true").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(
            json["mcp"][1],
            serde_json::json!({"name": "eng", "state": "unavailable", "missing_tools": []}),
            "{text}"
        );

        state.insight_grants.fetcher.push(ENG_TOOL.into());

        let expected_mcp = serde_json::json!([
            {"name": "datacenter", "state": "ready", "missing_tools": []},
            {"name": "eng", "state": "unavailable", "missing_tools": [ENG_TOOL]},
        ]);
        let (status, text) = get_ready(state.clone(), "").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(json["ready"], true);
        assert_eq!(json["strict"], false);
        assert_eq!(json["mcp"], expected_mcp, "{text}");
        for leak in ["http", "memory", "error", "since"] {
            assert!(!text.contains(leak), "`{leak}` in /ready: {text}");
        }

        let (status, text) = get_ready(state.clone(), "?strict=true").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(json["ready"], false);
        assert_eq!(json["strict"], true);
        assert_eq!(json["mcp"], expected_mcp, "{text}");

        let (status, _) = get_ready(state.clone(), "?strict=maybe").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        eng.set_listing(StubListing::Answer);
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| is_ready(c, "eng")).await;
        let (status, text) = get_ready(state.clone(), "?strict=true").await;
        assert_eq!(status, StatusCode::OK, "{text}");

        // A granted tool no server advertises fails strict even with every server ready.
        let mut typo = state.clone();
        typo.insight_grants.fetcher.push("eng__e_chrage".into());
        let (status, text) = get_ready(typo, "?strict=true").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        assert!(text.contains("eng__e_chrage"), "{text}");
        fleet.shutdown().await;

        // No server ready: 503 without strict.
        let none = Arc::new(ToolCatalog::assemble(
            Vec::new(),
            vec![(
                ServerName::parse("datacenter").expect("name"),
                SystemTime::now(),
            )],
        ));
        let mut down = state.clone();
        down.set_single_catalog(crate::test_support::publish(&none));
        let (status, text) = get_ready(down, "").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(json["checks"]["base_url_reachable"], true, "{text}");
    })
    .await;
}

/// FIX 2 — greetings recover after a degraded boot. `datacenter` (every tool the greeting's grant
/// needs) is down at start: the greeting task does not build over that snapshot — no LLM request —
/// and `/greeting` is `503` for a full-scope caller. Once `datacenter` is ready, the task's next
/// snapshot has every tool, the greeting is generated without a restart, and `/greeting` serves
/// it through the real router. One deferral line, then one "ready after waiting" line.
#[tokio::test]
async fn a_greeting_deferred_at_a_degraded_boot_is_generated_once_its_source_is_ready() {
    guarded(async {
        install_tracing_capture();
        let (llm_url, llm_requests) = buffered_llm().await;
        let (datacenter, eng) = controls(StubListing::Answer);
        datacenter.set_listing(StubListing::Never);
        let fleet = start_fleet(&datacenter, &eng).await;
        assert!(!is_ready(&fleet.catalog(), "datacenter"));
        let state = runtime_app_state_over_catalog(
            ScriptedPermissionsProvider::documented(123, &[]),
            llm_url,
            fleet.subscribe(),
            Arc::new(CapturingAuditSink::default()),
        )
        .await;
        crate::server::greeting::spawn_greeting_tasks(state.clone(), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            llm_requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "nothing is built over a snapshot that lacks a tool"
        );
        let (status, _) = get_greeting(state.clone()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        datacenter.set_listing(StubListing::Answer);
        let started = std::time::Instant::now();
        while state
            .greetings
            .pool(0)
            .expect("one variant")
            .lock()
            .await
            .is_empty()
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the greeting was not generated after the source became ready: {}",
                captured_log()
                    .lines()
                    .filter(|l| l.contains("greeting") || l.contains("client fault sealed"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (status, text) = get_greeting(state.clone()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(json["scope"], "full", "{text}");
        assert_eq!(json["greeting"], "GREETING-TEXT", "{text}");
        let log = captured_log();
        assert_eq!(
            log.matches("greeting.deferred").count(),
            1,
            "one deferral line"
        );
        assert_eq!(
            log.matches("greeting.ready after waiting for MCP tools")
                .count(),
            1
        );
        assert_eq!(
            state
                .greetings
                .pool(0)
                .expect("one variant")
                .lock()
                .await
                .len(),
            1
        );
        fleet.shutdown().await;
    })
    .await;
}

async fn get_greeting(state: AppState) -> (StatusCode, String) {
    let response = crate::server::route::build_router(state)
        .oneshot(
            axum::http::Request::builder()
                .method("GET")
                .uri("/greeting")
                .header("authorization", format!("Bearer {TEST_TOKEN}"))
                .body(axum::body::Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router request should complete");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (status, String::from_utf8(bytes.to_vec()).expect("utf8"))
}

/// A local buffered `chat/completions` endpoint (the greeting pipeline is not streamed): every
/// request is answered with one plain assistant message. Returns its base URL and a request count.
async fn buffered_llm() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0_u8; 4096];
                loop {
                    let Ok(n) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(end) = text.find("\r\n\r\n") else {
                        continue;
                    };
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if buf.len() >= end + 4 + length {
                        break;
                    }
                }
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let body = serde_json::json!({
                    "id": "chatcmpl-buffered",
                    "object": "chat.completion",
                    "created": 1,
                    "model": "test/model",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "GREETING-TEXT"},
                        "finish_reason": "stop"
                    }]
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}/v1"), requests)
}
