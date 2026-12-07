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

//! Taint tests for the MCP tool-call error boundary (`mcp_client::ToolCallError`).
//!
//! Every test here goes through the **real** HTTP transport: `McpClient::connect_http` against a
//! [`FakeMcpHttp`] on loopback, whose URL carries a random marker in its path and another in a
//! `token` query parameter. Each failure mode is driven to every outward artifact it can reach —
//! the model's tool message, the fatal `AgentError`, and, through the real handlers, the SSE error
//! frame, the OpenAI-compatible error object and the audit records — and each artifact is checked for the markers, `reqwest`, `rmcp::` and `http`. The server log
//! must carry the `ref_id` the artifacts show, and our own log lines must not carry the markers.
//!
//! They live in the crate (not `tests/`) because the handler-level half needs `test_support`,
//! which is `#[cfg(test)]`. Run them with `cargo test --lib mcp_error_taint`.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use tower::ServiceExt;

use crate::agent::payload::{AgentError, ArtifactKey, Tool, ToolOutcome};
use crate::agent::tools::McpTool;
use crate::config::McpConfig;
use crate::fault::FaultCode;
use crate::fault_taint::{assert_fault_outward, Outward, SealLedger, Surface};
use crate::mcp_client::{McpClient, ToolFailureKind, UPSTREAM_MESSAGE_MAX_CHARS};
use crate::mcp_topology::{BearerToken, Endpoint};
use crate::test_support::{
    install_tracing_capture, runtime_app_state_over_mcp, CapturingAuditSink, FakeMcpHttp,
    FakeMcpMode, FakeMcpUrlShape, FakeRedirectTarget, ScriptedChatCompletions,
    ScriptedPermissionsProvider, FAKE_MCP_ERROR_DATA, TEST_TOKEN,
};

/// The call timeout for tests whose upstream answers (or refuses) — generous, so a loaded machine
/// never turns an expected error into a `Timeout`.
pub(crate) const GENEROUS_TIMEOUT: Duration = Duration::from_secs(10);

/// The call timeout for tests whose upstream never answers and whose expected kind is `Timeout`:
/// only that outcome (and, in the seven-call test, a lower bound on the elapsed time) is asserted,
/// so load cannot break them. A test expecting any other kind uses [`GENEROUS_TIMEOUT`].
pub(crate) const SHORT_TIMEOUT: Duration = Duration::from_millis(300);

/// The call timeout of the one test that bounds the elapsed time from above: `[1 s, 3 s)`
/// leaves seconds of headroom for a loaded machine, yet fails a timeout applied at 3× or more.
pub(crate) const PRECISION_TIMEOUT: Duration = Duration::from_secs(1);

/// The most any test here may take. Without the call timeout a hung upstream never returns;
/// this turns that hang into a failure, so `cargo test` still exits.
const TEST_GUARD: Duration = Duration::from_secs(30);

pub(crate) async fn guarded<F: std::future::Future>(test: F) -> F::Output {
    tokio::time::timeout(TEST_GUARD, test)
        .await
        .expect("the test hung past TEST_GUARD — did the tool-call timeout stop working?")
}

/// An `[mcp]` policy with this call timeout.
pub(crate) fn timeout_config(timeout: Duration) -> McpConfig {
    McpConfig {
        tool_call_timeout_ms: std::num::NonZeroU64::new(timeout.as_millis() as u64)
            .expect("non-zero"),
        ..McpConfig::default()
    }
}

/// The whole fatal error `McpTool` returns for a repeated failure: the sealed fault it ADOPTED
/// from the failing call's `ToolCallError` — code `upstream.error`, that call's `mcp-` ref, and
/// nothing else.
fn assert_fatal_fault(fatal: &AgentError) -> String {
    let AgentError::Capability(fault) = fatal else {
        panic!("the fatal error must be AgentError::Capability, got {fatal:?}");
    };
    assert_eq!(fault.code(), FaultCode::UpstreamError, "{fatal:?}");
    let ref_id = fault.ref_id().as_str().to_string();
    assert!(
        regex::Regex::new(r"^mcp-[0-9a-f]{12}$")
            .expect("valid")
            .is_match(&ref_id),
        "the fatal fault adopts the MCP client's ref, it does not mint its own: {ref_id}"
    );
    assert_eq!(
        format!("{fatal}"),
        format!("capability error: upstream.error (error ref {ref_id})")
    );
    ref_id
}

/// The tools the fake advertises — the report fetcher's grant, so the real pipelines run.
pub(crate) const DATA_TOOLS: &[&str] = &[
    "bill_revenue",
    "bill_charge",
    "member_analysis",
    "business_metrics",
    "station_revenue_ranking",
    "bill_member_analysis",
];

const ALL_SHAPES: [FakeMcpUrlShape; 3] = [
    FakeMcpUrlShape::Plain,
    FakeMcpUrlShape::TrailingSlash,
    FakeMcpUrlShape::Localhost,
];

/// How the upstream fails after the handshake.
#[derive(Debug, Clone)]
enum Failure {
    /// The server is gone: every connect is refused.
    Gone,
    /// The server answers `tools/call` this way.
    Mode(FakeMcpMode),
}

impl Failure {
    async fn apply(&self, fake: &FakeMcpHttp) {
        match self {
            Failure::Gone => fake.shut_down().await,
            Failure::Mode(mode) => fake.set_mode(mode.clone()),
        }
    }
}

/// Assert one outward artifact carries none of the endpoint's secrets or transport vocabulary.
pub(crate) fn assert_clean(label: &str, text: &str, fake: &FakeMcpHttp) {
    for needle in [
        fake.path_marker.as_str(),
        fake.token_marker.as_str(),
        fake.bearer_marker.as_str(),
        "reqwest",
        "rmcp::",
    ] {
        assert!(!text.contains(needle), "{label} leaks `{needle}`:\n{text}");
    }
    assert!(
        !text.to_ascii_lowercase().contains("http"),
        "{label} leaks `http`:\n{text}"
    );
}

/// Every `ErrorRef` (`mcp-` + 12 hex digits) in `text`.
pub(crate) fn ref_ids(text: &str) -> Vec<String> {
    regex::Regex::new(r"mcp-[0-9a-f]{12}")
        .expect("ref pattern is valid")
        .find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect()
}

pub(crate) fn captured_log() -> String {
    String::from_utf8_lossy(
        &install_tracing_capture()
            .lock()
            .expect("tracing capture lock")
            .clone(),
    )
    .into_owned()
}

/// The server log carries each ref an artifact showed — on the `mcp_client` line that logged the
/// full error — and none of this crate's log lines carries the markers.
///
/// rmcp's own log lines (target `rmcp::…`) are not ours to shape and are not asserted on; see the
/// T01 evidence for what they contain.
pub(crate) fn assert_log_correlates(refs: &[String], fake: &FakeMcpHttp) {
    assert!(
        !refs.is_empty(),
        "the outward artifacts must carry an error ref"
    );
    let log = captured_log();
    for ref_id in refs {
        detail_line(&log, ref_id);
    }
    // Every line that is not rmcp's own: ours (`datacenter_agent::…`, `agent::probe`), tower's,
    // anything else that shares the process.
    for line in log.lines().filter(|line| !is_rmcp_line(line)) {
        assert!(
            !line.contains(&fake.path_marker) && !line.contains(&fake.token_marker),
            "a non-rmcp log line leaks a marker:\n{line}"
        );
    }
    // `agent::tools` logs kind and ref only, never the model's sentence.
    for line in log
        .lines()
        .filter(|line| line_target(line) == Some("datacenter_agent::agent::tools"))
    {
        assert!(
            !line.contains("returned NO data"),
            "agent::tools logged the model text:\n{line}"
        );
    }
}

/// The tracing target of a captured fmt line: the first `a::b:` token after the level (span
/// prefixes such as `serve_inner:` or `request{…}:` carry no `::`).
pub(crate) fn line_target(line: &str) -> Option<&str> {
    let mut tokens = line.split_whitespace();
    tokens.next()?; // timestamp
    let level = tokens.next()?;
    if !matches!(level, "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR") {
        return None;
    }
    tokens
        .find(|token| token.ends_with(':') && token.contains("::") && !token.contains('{'))
        .map(|token| token.trim_end_matches(':'))
}

pub(crate) fn is_rmcp_line(line: &str) -> bool {
    line_target(line).is_some_and(|target| target == "rmcp" || target.starts_with("rmcp::"))
}

/// The one `mcp_client` line that logged the full error under `ref_id` — exactly one, with a
/// non-empty `detail`.
pub(crate) fn detail_line<'a>(log: &'a str, ref_id: &str) -> &'a str {
    let lines: Vec<&str> = log
        .lines()
        .filter(|line| {
            line.contains(ref_id)
                && line_target(line) == Some("datacenter_agent::mcp_client")
                && line.contains("detail=")
        })
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "the full error must be logged exactly once in mcp_client under {ref_id}: {lines:#?}"
    );
    // WARN: production's default filter is `info`, so a quieter level would drop the only record.
    let level = lines[0].split_whitespace().nth(1);
    assert_eq!(level, Some("WARN"), "{}", lines[0]);
    for field in ["tool=", "kind=", "error_ref="] {
        assert!(lines[0].contains(field), "missing `{field}`: {}", lines[0]);
    }
    let detail = lines[0]
        .split("detail=")
        .nth(1)
        .expect("detail field present");
    assert!(
        !detail.trim().is_empty() && !detail.starts_with(' '),
        "the logged detail is empty: {}",
        lines[0]
    );
    lines[0]
}

async fn connect(fake: &FakeMcpHttp) -> McpClient {
    connect_with(fake, GENEROUS_TIMEOUT).await
}

pub(crate) async fn connect_with(fake: &FakeMcpHttp, timeout: Duration) -> McpClient {
    // The capture must be installed before anything is logged, or the lines are lost.
    install_tracing_capture();
    // With the fake's bearer marker as its token, so every taint assertion also covers the token.
    let (endpoint, token) = (
        Endpoint::new(fake.url.clone()),
        BearerToken::for_tests(fake.bearer_marker.clone()),
    );
    let config = timeout_config(timeout);
    tokio::time::timeout(
        timeout,
        McpClient::open(&endpoint, Some(&token), &config, Default::default()),
    )
    .await
    .expect("the fake MCP handshake should finish within the call timeout")
    .expect("the fake MCP handshake should succeed")
}

fn bill_revenue_tool(client: &McpClient) -> McpTool {
    McpTool::from_name(
        client.handle(),
        "bill_revenue",
        "bill_revenue",
        "revenue",
        serde_json::json!({"type": "object", "properties": {}}),
        ArtifactKey::new("fetcher", "bill_revenue"),
    )
}

/// Drive one failure mode, over one URL shape, through `call_tool_text` and both [`McpTool`]
/// outcomes; check every artifact and the log. Returns the `Rejected.reason` for extra checks.
async fn tool_level(
    shape: FakeMcpUrlShape,
    failure: &Failure,
    expected: ToolFailureKind,
) -> String {
    tool_level_with(shape, failure, expected, GENEROUS_TIMEOUT)
        .await
        .0
}

/// [`tool_level`] at this call timeout, also returning the fake (for its counters).
async fn tool_level_with(
    shape: FakeMcpUrlShape,
    failure: &Failure,
    expected: ToolFailureKind,
    timeout: Duration,
) -> (String, FakeMcpHttp) {
    let fake = FakeMcpHttp::start(shape, DATA_TOOLS).await;
    let client = connect_with(&fake, timeout).await;
    let handle = client.handle();
    let tool = bill_revenue_tool(&client);
    failure.apply(&fake).await;

    // The error value itself.
    let err = handle
        .call_tool_text("bill_revenue", serde_json::Map::new())
        .await
        .expect_err("the upstream is failing");
    assert_eq!(err.kind(), expected, "{failure:?} over {shape:?}");
    let model_text = err.model_text("bill_revenue");
    assert!(model_text.contains(err.ref_id().as_str()));

    // First failure: retryable, fed back to the model.
    let first = tool.call(serde_json::json!({})).await;
    let Ok(ToolOutcome::Rejected { reason }) = first else {
        panic!("the first failure must be Rejected, got {first:?}");
    };
    // Second failure: fatal.
    let second = tool.call(serde_json::json!({})).await;
    let Err(fatal @ AgentError::Capability(_)) = second else {
        panic!("the second failure must be AgentError::Capability, got {second:?}");
    };

    let artifacts = [
        ("call_tool_text model_text", model_text.clone()),
        ("call_tool_text {:?}", format!("{err:?}")),
        ("call_tool_text summary", err.summary().to_string()),
        ("Rejected.reason", reason.clone()),
        ("AgentError {}", format!("{fatal}")),
        ("AgentError {:#}", format!("{fatal:#}")),
        ("AgentError {:?}", format!("{fatal:?}")),
    ];
    let mut refs = Vec::new();
    for (label, text) in &artifacts {
        assert_clean(&format!("{label} ({failure:?}, {shape:?})"), text, &fake);
        refs.extend(ref_ids(text));
    }
    // The fatal error is the adopted fault: its ref is the second call's own, logged once.
    let fatal_ref = assert_fatal_fault(&fatal);
    assert!(refs.contains(&fatal_ref));
    assert_ne!(
        fatal_ref,
        err.ref_id().as_str(),
        "each call has its own ref"
    );
    assert_log_correlates(&refs, &fake);
    // The logged kind is the returned kind, for every failure the artifacts referred to.
    let log = captured_log();
    for ref_id in &refs {
        assert_logged_kind(detail_line(&log, ref_id), expected);
    }
    (reason, fake)
}

/// The `kind=` value of a detail line is exactly `expected`.
pub(crate) fn assert_logged_kind(line: &str, expected: ToolFailureKind) {
    assert!(
        line.contains(&format!(" kind={expected:?} ")),
        "the log line must record kind {expected:?}: {line}"
    );
}

/// The `tool=` value of a detail line (fields are logged in the order tool, error_ref, kind,
/// detail).
fn logged_tool_field(line: &str) -> &str {
    line.split(" tool=")
        .nth(1)
        .and_then(|rest| rest.split(" error_ref=").next())
        .expect("a tool field before error_ref")
}

#[tokio::test]
async fn connection_refused_after_the_handshake_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            let reason = tool_level(shape, &Failure::Gone, ToolFailureKind::Unreachable).await;
            assert!(reason.contains("could not be reached"), "{reason}");
            // The log keeps the OS-level cause, so refused / DNS / TLS / reset stay distinguishable.
            let refs = ref_ids(&reason);
            let line = detail_line_owned(&refs[0]);
            assert!(
                line.to_ascii_lowercase().contains("refused"),
                "the log line must carry the root cause: {line}"
            );
        }
    })
    .await
}

pub(crate) fn detail_line_owned(ref_id: &str) -> String {
    let log = captured_log();
    detail_line(&log, ref_id).to_string()
}

/// T06 close-out D: the upstream writes its `serverInfo` name and version; on the "registered as
/// MCP client" line both are escaped and quoted, so a newline cannot start a forged line and a
/// `key="value"` pair cannot pose as a field.
#[tokio::test]
async fn the_registered_line_escapes_the_upstreams_name_and_version() {
    guarded(async {
        let tag = format!("INFO-{}", uuid::Uuid::new_v4().simple());
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        // T07 close-out D: the name also carries a credentialed URL and 10 kB of padding, so the
        // line shows both fields went through `log_field` (URL redacted, length capped).
        fake.set_server_info(
            &format!(
                "name-{tag}\nlevel=ERROR forged=\"value\" \
                 https://user:pass@h3host.example/h3path?token=H3TOKEN {}",
                "N".repeat(10_000)
            ),
            &format!("version-{tag}\r\nforged=\"value\""),
        );
        let _client = connect(&fake).await;
        let log = captured_log();
        // rmcp's own `Service initialized` line (off in production, see `logging`) is not ours.
        let lines: Vec<&str> = log
            .lines()
            .filter(|line| line.contains(&tag) && !line.contains("rmcp::"))
            .collect();
        assert_eq!(lines.len(), 1, "one line carries both fields: {lines:#?}");
        assert!(
            lines[0].contains("registered as MCP client"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains(&format!("name-{tag}\\")), "{}", lines[0]);
        assert!(
            lines[0].contains(&format!("version-{tag}\\")),
            "{}",
            lines[0]
        );
        assert!(
            !log.contains("forged=\"value\""),
            "an unescaped forged field: {}",
            lines[0]
        );
        assert!(
            !log.lines()
                .any(|line| line.starts_with("level=ERROR forged")),
            "a forged line"
        );
        for secret in ["user:pass", "h3host.example", "h3path", "H3TOKEN"] {
            assert!(
                !lines[0].contains(secret),
                "`{secret}` in the registered line"
            );
        }
        assert!(lines[0].contains("…[cut]"), "the name is capped");
        assert!(
            lines[0].len() < 2 * crate::mcp_client::LOG_FIELD_MAX_CHARS + 1_000,
            "the line is bounded: {} bytes",
            lines[0].len()
        );
    })
    .await;
}

/// A JSON-RPC message with a newline and 300 KB of padding: the log line stays one line,
/// bounded. Connected with [`GENEROUS_TIMEOUT`] — the payload's round trip must not race it.
#[tokio::test]
async fn a_hostile_json_rpc_message_cannot_forge_or_flood_a_log_line() {
    guarded(async {
        let forged = format!("FORGED-LOG-LINE-{}", uuid::Uuid::new_v4().simple());
        let message = format!("bad arg\n{forged} ERROR fake\r\n{}", "p".repeat(300_000));
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect(&fake).await;
        fake.set_mode(FakeMcpMode::JsonRpcError {
            code: -32602,
            message,
        });
        let err = client
            .handle()
            .call_tool_text("bill_revenue", serde_json::Map::new())
            .await
            .expect_err("JSON-RPC error");
        assert_eq!(err.kind(), ToolFailureKind::Protocol { code: -32602 });
        let log = captured_log();
        let line = detail_line(&log, err.ref_id().as_str());
        assert_logged_kind(line, ToolFailureKind::Protocol { code: -32602 });
        assert!(
            line.contains(&forged),
            "the text stays on the detail line: {}",
            &line[..200.min(line.len())]
        );
        assert!(
            !log.lines().any(|l| l.starts_with(&forged)),
            "a newline in the upstream message started a forged log line"
        );
        assert!(
            line.len() < 8_000,
            "the detail line is {} bytes",
            line.len()
        );
        // And the model's copy has no line breaks either.
        assert!(!err.model_text("bill_revenue").contains('\n'));
    })
    .await
}

/// What a hostile tool name puts after its newline: the start of a plausible fmt log line.
const FORGED_LOG_PREFIX: &str = "2099-01-01T00:00:00.000000Z ERROR datacenter_agent::server: ";

/// No log line starts with the forged prefix, and every non-rmcp line carrying `forged` also
/// carries `marker` (the one line it was logged on).
fn assert_not_forged(log: &str, forged: &str, marker: &str) {
    assert!(
        !log.lines().any(|l| l.starts_with("2099-01-01")),
        "a newline in the tool name started a forged log line"
    );
    let ours: Vec<&str> = log
        .lines()
        .filter(|l| l.contains(forged) && !is_rmcp_line(l))
        .collect();
    assert!(
        ours.iter().all(|l| l.contains(marker)),
        "the forged text escaped its line: {ours:#?}"
    );
}

/// A 5,000-char tool name is cut to 200 chars (plus the cut marker) in the logged `tool=` field.
#[tokio::test]
async fn a_long_tool_name_is_cut_in_the_log_line() {
    guarded(async {
        let name = format!("long{}", "n".repeat(4_996));
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect(&fake).await;
        fake.shut_down().await;
        let err = client
            .handle()
            .call_tool_text(&name, serde_json::Map::new())
            .await
            .expect_err("the server is gone");
        let log = captured_log();
        let field = logged_tool_field(detail_line(&log, err.ref_id().as_str()));
        assert_eq!(field, format!("long{} …[cut]", "n".repeat(196)));
    })
    .await
}

/// A tool that runs but reports `isError: true` is `Ok(text)` — tool output for the model to
/// correct itself — with exactly one WARN line; a hostile tool name cannot forge a line there
/// either.
#[tokio::test]
async fn an_is_error_result_is_ok_with_one_warning_and_no_forged_line() {
    guarded(async {
        let text = format!("no data for station {}", uuid::Uuid::new_v4().simple());
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect(&fake).await;
        fake.set_mode(FakeMcpMode::ToolErrorResult(text.clone()));
        let handle = client.handle();

        // A unique name, so the WARN lines of other tests cannot be counted.
        let name = format!("probe_{}", uuid::Uuid::new_v4().simple());
        let result = handle.call_tool_text(&name, serde_json::Map::new()).await;
        assert_eq!(result.ok().as_deref(), Some(text.as_str()));
        let warnings = |log: &str, needle: &str| -> Vec<String> {
            log.lines()
                .filter(|l| {
                    l.contains("MCP tool reported an error result")
                        && l.contains(needle)
                        && line_target(l) == Some("datacenter_agent::mcp_client")
                })
                .map(str::to_string)
                .collect()
        };
        let lines = warnings(&captured_log(), &name);
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert_eq!(
            lines[0].split_whitespace().nth(1),
            Some("WARN"),
            "{}",
            lines[0]
        );

        let forged = format!("FORGED-ISERROR-LINE-{}", uuid::Uuid::new_v4().simple());
        let marker = format!("probe_{}", uuid::Uuid::new_v4().simple());
        let hostile = format!("{marker}\n{FORGED_LOG_PREFIX}{forged}\r\u{1b}[2K");
        let result = handle
            .call_tool_text(&hostile, serde_json::Map::new())
            .await;
        assert_eq!(result.ok().as_deref(), Some(text.as_str()));
        let log = captured_log();
        let lines = warnings(&log, &marker);
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].contains(&format!("{marker}\\u{{a}}2099-01-01")),
            "{}",
            lines[0]
        );
        assert_not_forged(&log, &forged, &marker);

        // A 5,000-char name is cut to the 200-char cap on this line too (`tool=` is its only
        // field, so the value runs to the end of the line).
        let long = format!("probe_{}", uuid::Uuid::new_v4().simple());
        let long_name = format!("{long}{}", "n".repeat(5_000 - long.len()));
        let result = handle
            .call_tool_text(&long_name, serde_json::Map::new())
            .await;
        assert_eq!(result.ok().as_deref(), Some(text.as_str()));
        let lines = warnings(&captured_log(), &long);
        assert_eq!(lines.len(), 1, "{lines:#?}");
        let field = lines[0].split(" tool=").nth(1).expect("a tool field");
        assert_eq!(
            field,
            format!("{long}{} …[cut]", "n".repeat(200 - long.len()))
        );
    })
    .await
}

/// A tool name is third-party input (servers advertise them): a newline in it must not start a
/// forged line in our log.
#[tokio::test]
async fn a_hostile_tool_name_cannot_forge_a_log_line() {
    guarded(async {
        let forged = format!("FORGED-TOOL-LINE-{}", uuid::Uuid::new_v4().simple());
        let name = format!("bill_revenue\n{FORGED_LOG_PREFIX}{forged}\r\u{1b}[2K");
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect(&fake).await;
        fake.shut_down().await;
        let err = client
            .handle()
            .call_tool_text(&name, serde_json::Map::new())
            .await
            .expect_err("the server is gone");
        let log = captured_log();
        let line = detail_line(&log, err.ref_id().as_str());
        assert!(
            line.contains("bill_revenue\\u{a}2099-01-01"),
            "the name is escaped on the one line: {line}"
        );
        assert_not_forged(&log, &forged, err.ref_id().as_str());
    })
    .await
}

/// `Rejected.reason` names the advertised tool, which is the only name the model knows; the fatal
/// error (an operator-facing artifact) names the wire tool.
#[tokio::test]
async fn the_rejection_names_the_advertised_tool_not_the_wire_name() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect(&fake).await;
        let tool = McpTool::from_name(
            client.handle(),
            "advertised_revenue",
            "bill_revenue",
            "revenue",
            serde_json::json!({"type": "object", "properties": {}}),
            ArtifactKey::new("fetcher", "advertised_revenue"),
        );
        fake.shut_down().await;
        let outcome = tool.call(serde_json::json!({})).await;
        let Ok(ToolOutcome::Rejected { reason }) = outcome else {
            panic!("expected Rejected, got {outcome:?}");
        };
        assert!(reason.contains("`advertised_revenue`"), "{reason}");
        assert!(!reason.contains("bill_revenue"), "{reason}");
        let fatal = tool
            .call(serde_json::json!({}))
            .await
            .expect_err("the second failure is fatal");
        let fatal_ref = assert_fatal_fault(&fatal);
        // The ref's log line names the WIRE tool (the operator's view); the client sees neither.
        assert!(
            detail_line_owned(&fatal_ref).contains("bill_revenue"),
            "{fatal_ref}"
        );
    })
    .await
}

/// A `500` with a `text/plain` body (carrying the path marker): rmcp 3.x reports the status
/// without reading the body, so it is `ServerStatus { 500 }` (rmcp 0.17: `Unclassified`).
#[tokio::test]
async fn http_500_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            let reason = tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::Http500),
                ToolFailureKind::ServerStatus { status: 500 },
            )
            .await;
            assert!(reason.contains("error status 500"), "{reason}");
        }
    })
    .await
}

/// A `401` whose `WWW-Authenticate` challenge carries the token marker: rmcp 3.x reports it as
/// an authorization failure, so it is `Unauthorized` (rmcp 0.17: `Unclassified`); the challenge
/// itself is withheld from our log line (`assert_log_correlates` checks no marker reaches it).
#[tokio::test]
async fn http_401_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            let reason = tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::Http401),
                ToolFailureKind::Unauthorized,
            )
            .await;
            assert!(reason.contains("refused the credentials"), "{reason}");
            let line = detail_line_owned(&ref_ids(&reason)[0]);
            assert!(line.contains("challenge withheld"), "{line}");
        }
    })
    .await
}

/// C1. A `200` whose `Content-Type` echoes the endpoint's path and token: rmcp reports it as an
/// unexpected content type carrying the header's text. The header is withheld from our log line
/// (`tool_level` checks no marker reaches any artifact or log line; this checks the line says so).
#[tokio::test]
async fn a_hostile_content_type_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            let reason = tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::HostileContentType),
                ToolFailureKind::Unclassified,
            )
            .await;
            assert!(reason.contains("unusable response"), "{reason}");
            let line = detail_line_owned(&ref_ids(&reason)[0]);
            assert!(
                line.contains("unexpected content type (server text withheld)"),
                "{line}"
            );
        }
    })
    .await
}

/// A `tool_level` run against an upstream that never answers, at [`SHORT_TIMEOUT`].
async fn bounded_tool_level(
    shape: FakeMcpUrlShape,
    failure: &Failure,
    expected: ToolFailureKind,
) -> String {
    tool_level_with(shape, failure, expected, SHORT_TIMEOUT)
        .await
        .0
}

#[tokio::test]
async fn a_hung_upstream_times_out_as_timeout_and_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            let reason = bounded_tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::Hang),
                ToolFailureKind::Timeout,
            )
            .await;
            assert!(reason.contains("did not answer in time"), "{reason}");
        }

        // One call ends at the configured limit — not before it, and not at some multiple of it.
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, PRECISION_TIMEOUT).await;
        fake.set_mode(FakeMcpMode::Hang);
        let started = std::time::Instant::now();
        let err = client
            .handle()
            .call_tool_text("bill_revenue", serde_json::Map::new())
            .await
            .expect_err("a hung call fails");
        let elapsed = started.elapsed();
        assert_eq!(err.kind(), ToolFailureKind::Timeout);
        assert!(
            elapsed >= PRECISION_TIMEOUT,
            "one hung call took {elapsed:?} with a {PRECISION_TIMEOUT:?} limit"
        );
        assert_ends_at_the_call_timeout("tools/call", elapsed, PRECISION_TIMEOUT);
        // The log line says which limit was hit.
        let line = detail_line_owned(err.ref_id().as_str());
        assert!(
            line.contains(&format!("within {} ms", PRECISION_TIMEOUT.as_millis())),
            "{line}"
        );
        assert_logged_kind(&line, ToolFailureKind::Timeout);
    })
    .await
}

/// A `200 application/json` body that is not JSON (carrying the path marker): rmcp 3.x fails the
/// request at once with an "unexpected server response" that quotes the body, so it is
/// `Unclassified` (rmcp 0.17 treated it as "accepted" and waited: `Timeout`). The body is withheld
/// from our log line. At [`GENEROUS_TIMEOUT`], so it must not race the call timeout.
#[tokio::test]
async fn a_malformed_json_body_is_unclassified_and_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            let reason = tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::MalformedJson),
                ToolFailureKind::Unclassified,
            )
            .await;
            let line = detail_line_owned(&ref_ids(&reason)[0]);
            assert!(line.contains("server text withheld"), "{line}");
        }
    })
    .await
}

/// A server that answers every `tools/call` with `404` for our session, also after a new
/// handshake: rmcp 3.x re-handshakes once per failed call, retries it once, gets `404` again and
/// gives up with `SessionExpired`, so it is `SessionLost` (rmcp 0.17: `Unclassified`, no
/// re-handshake). The fake saw one extra `initialize` per failed call: three calls (the
/// `call_tool_text` probe and both `McpTool` calls), four handshakes.
#[tokio::test]
async fn a_lost_session_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            let (reason, fake) = tool_level_with(
                shape,
                &Failure::Mode(FakeMcpMode::SessionLost),
                ToolFailureKind::SessionLost,
                GENEROUS_TIMEOUT,
            )
            .await;
            assert!(reason.contains("lost the session"), "{reason}");
            assert_eq!(fake.initializes(), 4, "{shape:?}");
            assert_eq!(fake.tool_calls(), 6, "each call is sent, and retried once");
        }
    })
    .await
}

/// A `500` whose body is JSON but not JSON-RPC (a typical gateway error page, carrying the path
/// marker): rmcp 3.x reads it, finds no JSON-RPC error and reports the status, so it is
/// `ServerStatus { 500 }` (rmcp 0.17 treated it as "accepted" and waited: `Timeout`).
#[tokio::test]
async fn http_500_with_a_json_body_is_a_server_status_and_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::Http500Json),
                ToolFailureKind::ServerStatus { status: 500 },
            )
            .await;
        }
    })
    .await
}

/// A server that reads the request and closes the socket without answering. Pinned as observed
/// (rmcp 0.17 and 3.12 alike): reqwest reports neither a connect error nor a timeout, so it is
/// `Unclassified`, not `Unreachable` — the server may have run the call. At [`GENEROUS_TIMEOUT`]:
/// the expected kind is not `Timeout`, so it must not race the call timeout.
#[tokio::test]
async fn a_connection_closed_without_an_answer_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::CloseWithoutAnswer),
                ToolFailureKind::Unclassified,
            )
            .await;
        }
    })
    .await
}

/// Three concurrent calls on one handle to a server that answers POSTs with plain JSON after 1 s
/// each, with a 1.5 s limit (0.5 s of margin either way): all three succeed. rmcp 3.x sends up to
/// [`RMCP_MAX_IN_FLIGHT_POSTS`] POSTs at once, so a slow call no longer queues the others behind
/// it (rmcp 0.17 sent one POST at a time: one call succeeded and two hit the limit in the queue).
#[tokio::test]
async fn concurrent_slow_calls_on_one_handle_all_succeed_against_a_json_mode_server() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, Duration::from_millis(1_500)).await;
        fake.set_mode(FakeMcpMode::SlowJson(Duration::from_secs(1)));
        let handle = client.handle();
        let call = || {
            let handle = handle.clone();
            async move {
                handle
                    .call_tool_text("bill_revenue", serde_json::Map::new())
                    .await
                    .map(|_| ())
                    .map_err(|e| e.kind())
            }
        };
        let (a, b, c) = tokio::join!(call(), call(), call());
        assert_eq!(vec![a, b, c], vec![Ok(()); 3]);
    })
    .await
}

/// rmcp 3.12's default limit on ordinary POSTs in flight per transport
/// (`StreamableHttpClientTransportConfig::max_concurrent_requests`).
const RMCP_MAX_IN_FLIGHT_POSTS: usize = 16;

/// How long a stalled request may stay open on the server side after its caller timed out, when
/// the server answers `notifications/cancelled` at once (as the fake does unless told to stall
/// it). A POST still waiting for its headers is cancelled in-process at once; an SSE stream is
/// released when the cancellation POST has finished. This is headroom for a loaded machine; when
/// the server stalls the cancellation too, see
/// [`stalled_sse_streams_wait_for_their_cancellation_and_drain_when_the_server_recovers`].
const STALLED_REQUEST_GRACE: Duration = Duration::from_secs(5);

/// Wait until the fake holds no hung request open — the client closed every stalled connection —
/// or fail after [`STALLED_REQUEST_GRACE`].
async fn assert_stalled_requests_end(fake: &FakeMcpHttp, label: &str) {
    let started = std::time::Instant::now();
    while fake.hung_open() > 0 {
        assert!(
            started.elapsed() < STALLED_REQUEST_GRACE,
            "{label}: {} stalled request(s) still open on the server {STALLED_REQUEST_GRACE:?} \
             after their callers timed out — the client did not end them",
            fake.hung_open()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The modes in which a `tools/call` stalls: before the response headers (`Hang`), after
/// `200 text/event-stream` headers with no event (`HangAfterSseHeaders`), and after the headers
/// and a priming event (`HangAfterPriming`, what the datacenter MCP sends first).
const STALLING_MODES: [FakeMcpMode; 3] = [
    FakeMcpMode::Hang,
    FakeMcpMode::HangAfterSseHeaders,
    FakeMcpMode::HangAfterPriming { retry_ms: 3000 },
];

/// The wedge rmcp 0.17 had (T1 pinned it as a characterisation), now closed: one call stalls and
/// times out, the upstream recovers, and the next call on the same handle reaches it and
/// succeeds. The server receives `notifications/cancelled` for the stalled request and, as it
/// answers that at once, sees the stalled connection closed within [`STALLED_REQUEST_GRACE`].
///
/// What ends it: the call timeout drops `call_tool`'s future; rmcp's `call_tool` sends
/// `notifications/cancelled` for an abandoned request; the streamable-HTTP worker cancels a POST
/// still waiting for its headers at once, and releases an SSE response stream when that
/// cancellation POST has finished (answered, or after rmcp's 5 s control timeout — see
/// [`stalled_sse_streams_wait_for_their_cancellation_and_drain_when_the_server_recovers`]).
#[tokio::test]
async fn one_hung_call_does_not_wedge_the_handle_after_the_upstream_recovers() {
    guarded(async {
        for stall in STALLING_MODES {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            let client = connect_with(&fake, PRECISION_TIMEOUT).await;
            let handle = client.handle();
            let call = || handle.call_tool_text("bill_revenue", serde_json::Map::new());

            call().await.expect("healthy before the hang");
            fake.set_mode(stall.clone());
            let hung = call().await.expect_err("the hung call times out");
            assert_eq!(hung.kind(), ToolFailureKind::Timeout, "{stall:?}");
            assert_stalled_requests_end(&fake, &format!("{stall:?}")).await;

            fake.set_mode(FakeMcpMode::Healthy);
            let reached_upstream = fake.tool_calls();
            for attempt in 0..3 {
                call()
                    .await
                    .unwrap_or_else(|e| panic!("{stall:?}: call {attempt} after recovery: {e:?}"));
            }
            assert_eq!(
                fake.tool_calls(),
                reached_upstream + 3,
                "{stall:?}: every call after the recovery reached the upstream"
            );
            assert_eq!(
                fake.cancellations(),
                1,
                "{stall:?}: the server is told the stalled call was cancelled"
            );
        }
    })
    .await
}

/// More stalled calls than rmcp keeps in flight ([`RMCP_MAX_IN_FLIGHT_POSTS`] + 2, all at once):
/// every one times out, the stalled requests do not accumulate — the server sees every
/// connection closed — and after the upstream recovers the next call succeeds. Had the stalled
/// POSTs stayed open, the first 16 would occupy every slot for good and every later call would
/// queue behind them and time out. Before the response headers only 16 ever reach the server
/// (the in-flight limit); with SSE headers, all of them.
#[tokio::test]
async fn more_hung_calls_than_the_in_flight_limit_do_not_wedge_the_handle() {
    guarded(async {
        for stall in STALLING_MODES {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            let client = connect_with(&fake, PRECISION_TIMEOUT).await;
            let handle = client.handle();
            fake.set_mode(stall.clone());

            let stalled = futures::future::join_all((0..RMCP_MAX_IN_FLIGHT_POSTS + 2).map(|_| {
                let handle = handle.clone();
                async move {
                    handle
                        .call_tool_text("bill_revenue", serde_json::Map::new())
                        .await
                        .map(|_| ())
                        .map_err(|e| e.kind())
                }
            }))
            .await;
            assert_eq!(
                stalled,
                vec![Err(ToolFailureKind::Timeout); RMCP_MAX_IN_FLIGHT_POSTS + 2],
                "{stall:?}"
            );
            // A POST stops counting against the limit once it has opened an SSE response stream,
            // so in SSE mode every call reaches the server; before the headers, only 16 do.
            let reached = match stall {
                FakeMcpMode::Hang => RMCP_MAX_IN_FLIGHT_POSTS,
                _ => RMCP_MAX_IN_FLIGHT_POSTS + 2,
            };
            assert_eq!(fake.tool_calls(), reached, "{stall:?}: the in-flight limit");
            assert_stalled_requests_end(&fake, &format!("{stall:?}")).await;

            fake.set_mode(FakeMcpMode::Healthy);
            let reached_upstream = fake.tool_calls();
            handle
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await
                .unwrap_or_else(|e| panic!("{stall:?}: the call after recovery: {e:?}"));
            assert_eq!(fake.tool_calls(), reached_upstream + 1, "{stall:?}");
        }
    })
    .await
}

// ──── time bounds of the HTTP client (I1) ────

/// The read timeout `mcp_client::http_client` derives from a call timeout.
fn read_timeout_for(call: Duration) -> Duration {
    call + crate::mcp_client::READ_TIMEOUT_MARGIN
}

/// Stalled calls, every way they can stall, while the server ALSO stalls every notification
/// (`notifications/cancelled` included): the client cannot rely on the server to end anything.
/// Before the response headers (`Hang`), the client closes the stalled POSTs itself at once,
/// also for more calls than the in-flight limit; what stays open is the one cancellation POST
/// rmcp has in flight (they run one at a time, each ended by rmcp after 5 s). The handle keeps
/// working throughout and after recovery.
#[tokio::test]
async fn stalled_posts_are_closed_by_the_client_even_when_the_server_stalls_cancellations() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, SHORT_TIMEOUT).await;
        let handle = client.handle();
        let call = || handle.call_tool_text("bill_revenue", serde_json::Map::new());
        call().await.expect("healthy");
        fake.set_mode(FakeMcpMode::Hang);
        fake.set_stall_notifications(true);

        let stalled = futures::future::join_all(
            (0..RMCP_MAX_IN_FLIGHT_POSTS + 2).map(|_| async { call().await.map_err(|e| e.kind()) }),
        )
        .await;
        assert!(stalled.iter().all(|r| *r == Err(ToolFailureKind::Timeout)));
        let started = std::time::Instant::now();
        while fake.hung_open() > 0 {
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "{} stalled POST(s) still open: the client did not close them itself",
                fake.hung_open()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            fake.open_connections() <= 1,
            "only the cancellation POST in flight may stay open, found {}",
            fake.open_connections()
        );

        fake.set_mode(FakeMcpMode::Healthy);
        fake.set_stall_notifications(false);
        call().await.expect("the call after recovery");
    })
    .await
}

/// The same with SSE response streams (`HangAfterPriming`, the datacenter MCP's shape) — and here
/// the client does NOT close the stream itself. Pinned as observed on rmcp 3.12.1: on the
/// legacy protocol rmcp stops reading a cancelled request's stream but keeps it until its
/// `notifications/cancelled` POST has finished (`streamable_http_client.rs` `run_response_stream`),
/// and those POSTs run one at a time, each ended after 5 s. While the server stalls them, the
/// stalled streams are released one per ≤ 5 s; our read timeout does not fire on a stream nobody
/// reads. Once the server answers again, the queued cancellations go through and every stream
/// is released within 5 s (the one cancellation then in flight runs out) plus a margin.
#[tokio::test]
async fn stalled_sse_streams_wait_for_their_cancellation_and_drain_when_the_server_recovers() {
    guarded(async {
        const CALLS: usize = 6;
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, SHORT_TIMEOUT).await;
        let handle = client.handle();
        let call = || handle.call_tool_text("bill_revenue", serde_json::Map::new());
        call().await.expect("healthy");
        fake.set_mode(FakeMcpMode::HangAfterPriming { retry_ms: 3000 });
        fake.set_stall_notifications(true);

        let stalled = futures::future::join_all(
            (0..CALLS).map(|_| async { call().await.map_err(|e| e.kind()) }),
        )
        .await;
        assert!(stalled.iter().all(|r| *r == Err(ToolFailureKind::Timeout)));
        // One stream is released per 5 s control timeout: the first 5 s after the calls returned,
        // the next at 10 s (measured: 5013–5015 ms and 10019–10021 ms over 8 concurrent runs).
        // Sampled at 7.5 s, midway, so either release may drift 2.5 s before this fails.
        tokio::time::sleep(Duration::from_millis(7500)).await;
        let open = fake.hung_open();
        assert_eq!(
            open,
            CALLS - 1,
            "one stream released per control timeout while cancellations stall"
        );

        // The server answers again: the next call succeeds, and the queue drains.
        fake.set_mode(FakeMcpMode::Healthy);
        fake.set_stall_notifications(false);
        call().await.expect("the call after recovery");
        let started = std::time::Instant::now();
        while fake.hung_open() > 0 {
            assert!(
                started.elapsed() < Duration::from_secs(5) + STALLED_REQUEST_GRACE,
                "{} stream(s) still open after recovery",
                fake.hung_open()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(fake.cancellations(), CALLS, "every call was cancelled");
    })
    .await
}

/// The two ways the fake stalls a request it never answers: silently (no bytes at all), and the
/// way a stalled rmcp 0.17 handler looks on the wire — SSE headers, a priming event, then a
/// keep-alive comment every 200 ms (the real server: every 15 s), which keeps the read timeout
/// from ever firing.
const NEVER_ANSWERED: [Option<Duration>; 2] = [None, Some(Duration::from_millis(200))];

/// `elapsed` is the call timeout `call` (not later, not the read timeout): within
/// `[call − 50 ms, call + 300 ms)`. Tight on purpose, so a bound doubled or 500 ms late fails: over
/// 20 runs of the two MCP modules 6 at a time (macOS) every use ended 0–6 ms after `call`.
fn assert_ends_at_the_call_timeout(label: &str, elapsed: Duration, call: Duration) {
    assert!(
        elapsed >= call - Duration::from_millis(50) && elapsed < call + Duration::from_millis(300),
        "{label}: ended at the call timeout ({call:?}), not the read timeout ({:?}): {elapsed:?}",
        read_timeout_for(call)
    );
}

/// A handshake the server never answers is given up at the call timeout — also when the server
/// keeps the `initialize` stream alive with keep-alives, where no read timeout could end it.
///
/// The fake rejects `server/discover`, so the `initialize` here is rmcp's fallback one. What
/// happens to it once abandoned is rmcp's, pinned as observed on 3.12.1 and explained (with the
/// source lines) at the handshake bound in [`McpClient::connect_http`]: giving up does not end it,
/// so its connection stays open until the response ends — at the read timeout for a silent
/// server, and not at all for one that sends keep-alives.
#[tokio::test]
async fn a_handshake_the_server_never_answers_ends_at_the_call_timeout() {
    guarded(async {
        for keep_alive in NEVER_ANSWERED {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            fake.set_init_mode(match keep_alive {
                None => crate::test_support::FakeInitMode::Hang,
                Some(every) => crate::test_support::FakeInitMode::PrimedKeepAlive(every),
            });
            let started = std::time::Instant::now();
            let connected =
                McpClient::connect_http(&fake.url, &timeout_config(PRECISION_TIMEOUT)).await;
            let elapsed = started.elapsed();
            let Err(err) = connected else {
                panic!("{keep_alive:?}: the handshake never answered");
            };
            assert_ends_at_the_call_timeout(&format!("{keep_alive:?}"), elapsed, PRECISION_TIMEOUT);
            assert!(
                format!("{err:#}").contains("did not finish within 1000 ms"),
                "{err:#}"
            );
            match keep_alive {
                None => {
                    while fake.hung_open() > 0 {
                        assert!(
                            started.elapsed()
                                < read_timeout_for(PRECISION_TIMEOUT) + Duration::from_secs(2),
                            "the abandoned silent initialize outlived the read timeout"
                        );
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    assert!(
                        started.elapsed()
                            >= read_timeout_for(PRECISION_TIMEOUT) - Duration::from_millis(100),
                        "closed at the read timeout, not when the handshake was given up: {:?}",
                        started.elapsed()
                    );
                }
                Some(_) => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    assert_eq!(
                        fake.hung_open(),
                        1,
                        "rmcp keeps the abandoned initialize stream open while keep-alives arrive"
                    );
                }
            }
        }
    })
    .await
}

/// `tools/list` the server never answers ends when its caller's bound fires (the fleet's
/// deadline in production; here a `tokio::time::timeout` of the call timeout) — also when the
/// server keeps its stream alive with keep-alives. Dropping the listing cancels the request
/// (`notifications/cancelled`), its connection is released, and the same handle then serves a
/// `tools/call` and a `tools/list`.
#[tokio::test]
async fn tools_list_the_server_never_answers_ends_at_the_callers_bound() {
    guarded(async {
        for keep_alive in NEVER_ANSWERED {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            let client = connect_with(&fake, PRECISION_TIMEOUT).await;
            let handle = client.handle();
            match keep_alive {
                None => fake.set_stall_tools_list(true),
                Some(every) => fake.stall_tools_list_with_keep_alives(every),
            }
            let started = std::time::Instant::now();
            let listed =
                tokio::time::timeout(PRECISION_TIMEOUT, handle.list_tools_unbounded()).await;
            let elapsed = started.elapsed();
            assert!(listed.is_err(), "{keep_alive:?}: tools/list never answered");
            let label = format!("{keep_alive:?}");
            assert_ends_at_the_call_timeout(&label, elapsed, PRECISION_TIMEOUT);

            let closing = std::time::Instant::now();
            while fake.hung_open() > 0 {
                assert!(
                    closing.elapsed() < STALLED_REQUEST_GRACE,
                    "{label}: the abandoned tools/list is still open"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // The cancellation is its own POST, which may be counted after the stalled
            // connection closed: wait for it (bounded), then require exactly one.
            while fake.cancellations() == 0 {
                assert!(
                    closing.elapsed() < STALLED_REQUEST_GRACE,
                    "{label}: the abandoned list was never cancelled"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(
                fake.cancellations(),
                1,
                "{label}: the abandoned list was cancelled"
            );

            fake.set_stall_tools_list(false);
            handle
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await
                .expect("a tools/call after the abandoned list");
            assert_eq!(
                handle.list_tools_unbounded().await.expect("listed").len(),
                DATA_TOOLS.len()
            );
            assert_eq!(fake.cancellations(), 1, "{label}: no second cancellation");
        }
    })
    .await
}

/// A connect that never completes (a listener whose accept queue is full drops the SYN) ends at
/// the call timeout (the handshake bound), well before the read timeout would.
///
/// That the connect really hung is checked from the listener's side, which works the same on
/// every platform: once the abandoned discover POST is surely over (its read timeout, which
/// covers the connect, plus a margin — giving up the handshake does not end it, see
/// [`McpClient::connect_http`]), the listener's queue holds no connection but the hole's own.
/// A connect that had completed would sit there.
#[tokio::test]
async fn a_connect_that_never_completes_ends_at_the_call_timeout() {
    guarded(async {
        let hole = crate::test_support::ConnectBlackHole::open().await;
        let started = std::time::Instant::now();
        let connected = McpClient::connect_http(
            &format!("http://{}/mcp", hole.addr),
            &timeout_config(PRECISION_TIMEOUT),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(connected.is_err());
        assert_ends_at_the_call_timeout("connect", elapsed, PRECISION_TIMEOUT);

        let over = read_timeout_for(PRECISION_TIMEOUT) + Duration::from_millis(500);
        tokio::time::sleep(over.saturating_sub(started.elapsed())).await;
        let completed = hole.completed_connects().await;
        assert!(
            completed.is_empty(),
            "the client's connect completed, so this proved nothing about a hung connect: {completed:?}"
        );
    })
    .await
}

// ──── redirects (N2) ────

/// A redirect to another origin is not followed — a `307`/`308` keeps the method and the body,
/// so following it would replay the `tools/call` and the `Mcp-Session-Id` to a server we were not
/// configured to talk to. The other origin (the same fake under the other loopback host name)
/// receives nothing; the call fails with the redirect as an unexpected response and leaks nothing.
#[tokio::test]
async fn a_cross_origin_redirect_is_not_followed_and_leaks_nothing() {
    guarded(async {
        for status in [307, 308] {
            for shape in [FakeMcpUrlShape::Plain, FakeMcpUrlShape::Localhost] {
                let failure = Failure::Mode(FakeMcpMode::Redirect {
                    status,
                    target: FakeRedirectTarget::CrossOrigin,
                });
                let (_, fake) = tool_level_with(
                    shape,
                    &failure,
                    ToolFailureKind::Unclassified,
                    GENEROUS_TIMEOUT,
                )
                .await;
                assert!(
                    fake.moved_requests().is_empty(),
                    "{status} over {shape:?}: the other origin received {:?}",
                    fake.moved_requests()
                );
            }
        }
    })
    .await
}

/// `301`, `302` and `303` are not followed even on the same origin (reqwest would turn the POST
/// into a bodyless GET): no request reaches the target.
#[tokio::test]
async fn a_redirect_that_drops_the_body_is_not_followed() {
    guarded(async {
        for status in [301, 302, 303] {
            let failure = Failure::Mode(FakeMcpMode::Redirect {
                status,
                target: FakeRedirectTarget::SameOrigin,
            });
            let (_, fake) = tool_level_with(
                FakeMcpUrlShape::Plain,
                &failure,
                ToolFailureKind::Unclassified,
                GENEROUS_TIMEOUT,
            )
            .await;
            assert!(
                fake.moved_requests().is_empty(),
                "{status}: the target received {:?}",
                fake.moved_requests()
            );
        }
    })
    .await
}

/// A same-origin `307`/`308` is followed: the target receives the POST with its body and the
/// session header, and the call succeeds (so a policy that followed nothing would fail here).
#[tokio::test]
async fn a_same_origin_redirect_that_keeps_the_body_is_followed() {
    guarded(async {
        for status in [307, 308] {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
            fake.set_mode(FakeMcpMode::Redirect {
                status,
                target: FakeRedirectTarget::SameOrigin,
            });
            let text = client
                .handle()
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await
                .expect("the redirected call succeeds");
            assert_eq!(text, "fake data");
            let moved = fake.moved_requests();
            assert_eq!(moved.len(), 1, "{status}: {moved:?}");
            assert_eq!(moved[0].method, "post", "{status}");
            assert!(
                moved[0]
                    .session
                    .as_deref()
                    .is_some_and(|s| s.starts_with("fake-session-")),
                "{status}: the session header was carried: {moved:?}"
            );
            assert_eq!(moved[0].body["method"], "tools/call", "{status}");
            assert_eq!(moved[0].body["params"]["name"], "bill_revenue", "{status}");
        }
    })
    .await
}

/// More than 10 same-origin `307`s end in an error (no loop for ever) and leak nothing: 11
/// requests reach the server per call (the first and 10 followed redirects).
#[tokio::test]
async fn a_same_origin_redirect_loop_ends_after_ten_redirects_and_leaks_nothing() {
    guarded(async {
        let failure = Failure::Mode(FakeMcpMode::Redirect {
            status: 307,
            target: FakeRedirectTarget::Itself,
        });
        let (_, fake) = tool_level_with(
            FakeMcpUrlShape::Plain,
            &failure,
            ToolFailureKind::Unclassified,
            GENEROUS_TIMEOUT,
        )
        .await;
        // `tool_level_with` makes three calls.
        assert_eq!(fake.tool_calls(), 3 * 11);
    })
    .await
}

/// The standalone notification stream rmcp opens after the handshake (a `GET`): a server that
/// sends keep-alives more often than the read timeout keeps it — one `GET` over two read
/// timeouts (the real server sends one every 15 s; our default read timeout is 65 s). A server
/// that sends nothing has it cut at each read timeout, and rmcp reopens it at once (a `GET` per
/// read timeout, no error for the caller). The handle works either way.
#[tokio::test]
async fn a_standalone_stream_with_keep_alives_is_kept_and_a_silent_one_is_reopened() {
    guarded(async {
        let observe = |keep_alive: Option<Duration>| async move {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            fake.serve_standalone_stream(keep_alive);
            let client = connect_with(&fake, SHORT_TIMEOUT).await;
            tokio::time::sleep(read_timeout_for(SHORT_TIMEOUT) * 2 + Duration::from_secs(1)).await;
            let gets = fake.gets();
            client
                .handle()
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await
                .expect("the handle works");
            gets
        };
        let (kept, silent) =
            futures::future::join(observe(Some(Duration::from_millis(500))), observe(None)).await;
        assert_eq!(kept, 1, "a stream with keep-alives is never cut");
        assert!(
            silent >= 3,
            "a silent stream is cut and reopened at each read timeout: {silent}"
        );
    })
    .await
}

/// A slow but healthy tool call on an SSE stream is not cut by the read timeout, with or without
/// keep-alives: the read timeout is the call timeout plus a margin, so on a request stream it can
/// never fire before the call timeout has ended the call anyway. Keep-alives on a request stream
/// therefore matter only past the call timeout, where the call is already over.
#[tokio::test]
async fn a_slow_sse_call_is_not_cut_by_the_read_timeout_with_or_without_keep_alives() {
    guarded(async {
        let call_timeout = Duration::from_secs(2);
        let delay = Duration::from_millis(1500);
        let slow = |keep_alive: Option<Duration>| async move {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            let client = connect_with(&fake, call_timeout).await;
            fake.set_mode(FakeMcpMode::SlowSse { delay, keep_alive });
            client
                .handle()
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await
                .map_err(|e| e.kind())
        };
        let (with, without) =
            futures::future::join(slow(Some(Duration::from_millis(200))), slow(None)).await;
        assert_eq!(with, Ok("fake data".to_string()), "with keep-alives");
        assert_eq!(without, Ok("fake data".to_string()), "without keep-alives");
    })
    .await
}

/// An over-long JSON-RPC error message: the first `UPSTREAM_MESSAGE_MAX_CHARS` chars, cut on a char
/// boundary, plus a marker of what comes after (which must not reach the model).
fn long_upstream_message() -> (String, String, String) {
    let kept = format!(
        "invalid parameter `metric`: {}",
        "電".repeat(UPSTREAM_MESSAGE_MAX_CHARS)
    );
    let kept: String = kept.chars().take(UPSTREAM_MESSAGE_MAX_CHARS).collect();
    let tail = "TAIL-BEYOND-THE-LIMIT".to_string();
    (format!("{kept}{tail}"), kept, tail)
}

#[tokio::test]
async fn a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error() {
    guarded(async {
        let (message, kept, tail) = long_upstream_message();
        let failure = Failure::Mode(FakeMcpMode::JsonRpcError {
            code: -32602,
            message,
        });
        for shape in ALL_SHAPES {
            let reason =
                tool_level(shape, &failure, ToolFailureKind::Protocol { code: -32602 }).await;
            assert!(
                reason.contains(&kept),
                "the model must see the message: {reason}"
            );
            assert!(
                !reason.contains(&tail),
                "the message must be truncated: {reason}"
            );
            assert!(
                !reason.contains(FAKE_MCP_ERROR_DATA),
                "`data` must be dropped: {reason}"
            );
            assert!(reason.contains("do NOT repeat the same"), "{reason}");
            // The operator's log line keeps the JSON-RPC `data` member the model never sees.
            let line = detail_line_owned(&ref_ids(&reason)[0]);
            assert!(
                line.contains(FAKE_MCP_ERROR_DATA),
                "the log line must carry the `data` member: {line}"
            );
        }

        // And not in the fatal error, rendered any way.
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect(&fake).await;
        let tool = bill_revenue_tool(&client);
        failure.apply(&fake).await;
        let _ = tool.call(serde_json::json!({})).await;
        let fatal = tool
            .call(serde_json::json!({}))
            .await
            .expect_err("the second JSON-RPC error is fatal");
        for rendered in [
            format!("{fatal}"),
            format!("{fatal:#}"),
            format!("{fatal:?}"),
        ] {
            assert!(!rendered.contains("invalid parameter"), "{rendered}");
            assert!(!rendered.contains('電'), "{rendered}");
            assert!(!rendered.contains(FAKE_MCP_ERROR_DATA), "{rendered}");
        }
    })
    .await
}

/// The tool messages the model was sent, in order.
fn tool_messages(llm: &ScriptedChatCompletions) -> Vec<String> {
    llm.request_bodies()
        .iter()
        .filter_map(|body| serde_json::from_str::<serde_json::Value>(body).ok())
        .flat_map(|body| {
            body["messages"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|message| message["role"] == "tool")
                .map(|message| message["content"].to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

// ──── through the real handlers ────

/// What one request through the real router left behind.
struct HandlerRun {
    fake: FakeMcpHttp,
    /// The two-server catalog the run used (the in-memory `eng` beside the fake `datacenter`).
    _mcp: crate::test_support::StubMcpSession,
    status: StatusCode,
    body: String,
    audit: Vec<String>,
    model_tool_messages: Vec<String>,
    last_request_tool_messages: Vec<String>,
}

async fn handler_run(failure: &Failure, uri: &str, body: serde_json::Value) -> HandlerRun {
    // Two data-tool rounds: the first failure is Rejected, the second is fatal.
    handler_run_with(
        failure,
        uri,
        body,
        ScriptedChatCompletions::start_with_data_tool_rounds(2),
        &["hdrenewables:elecsvc:starcharger:finance"],
        GENEROUS_TIMEOUT,
    )
    .await
}

async fn handler_run_with(
    failure: &Failure,
    uri: &str,
    body: serde_json::Value,
    llm: ScriptedChatCompletions,
    permission_codes: &[&str],
    timeout: Duration,
) -> HandlerRun {
    let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
    let client = connect_with(&fake, timeout).await;
    let provider = ScriptedPermissionsProvider::documented(123, permission_codes);
    let audit = Arc::new(CapturingAuditSink::default());
    let mcp = crate::test_support::stub_mcp_over(client.handle()).await;
    let state = runtime_app_state_over_mcp(
        provider,
        llm.base_url.clone(),
        mcp.catalog.clone(),
        audit.clone(),
    )
    .await;
    failure.apply(&fake).await;

    let response = crate::server::route::build_router(state)
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", format!("Bearer {TEST_TOKEN}"))
                .header("x-falcon-authorization", "Bearer delegated-local-token")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router request should complete");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    HandlerRun {
        fake,
        _mcp: mcp,
        status,
        body: String::from_utf8(bytes.to_vec()).expect("utf8 body"),
        audit: audit.records(),
        model_tool_messages: tool_messages(&llm),
        last_request_tool_messages: last_request_tool_messages(&llm),
    }
}

/// The tool messages in the last request the model received (its whole transcript at the end).
fn last_request_tool_messages(llm: &ScriptedChatCompletions) -> Vec<String> {
    llm.request_bodies()
        .last()
        .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
        .and_then(|body| body["messages"].as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].to_string())
        .collect()
}

/// One MCP-sourced failure through a real handler: every outward artifact passes
/// [`assert_fault_outward`] for `upstream.error` (no fake marker, no internal vocabulary, the
/// golden sentence plus a ref), the ref is an `mcp-` ref — ADOPTED from the failing call, not
/// minted again — and it is the very ref on the one `MCP tools/call failed` line
/// ([`assert_sealed_once`]), whose kind is `kind`. The model's tool messages are clean too.
/// Returns the client's ref.
fn assert_handler_run_clean(
    label: &str,
    run: &HandlerRun,
    surface: Surface,
    status: StatusCode,
    kind: ToolFailureKind,
) -> String {
    for message in &run.model_tool_messages {
        assert_clean(&format!("{label} model tool message"), message, &run.fake);
    }
    let out = Outward {
        status: run.status,
        body: run.body.clone(),
        audit: run.audit.clone(),
    };
    let markers = [
        run.fake.path_marker.as_str(),
        run.fake.token_marker.as_str(),
        run.fake.bearer_marker.as_str(),
    ];
    let ref_id = assert_fault_outward(
        label,
        &out,
        surface,
        status,
        "upstream.error",
        true,
        &markers,
    );
    assert!(
        ref_id.starts_with("mcp-"),
        "{label}: an MCP failure keeps the client's ref, it is not sealed again: {ref_id}"
    );
    let mut refs = vec![ref_id.clone()];
    refs.extend(run.model_tool_messages.iter().flat_map(|m| ref_ids(m)));
    let mut ledger = SealLedger::new(&markers);
    for model_ref in &refs[1..] {
        ledger.also_logged(model_ref);
    }
    let line = ledger.sealed_once(&ref_id, "upstream.error");
    assert_logged_kind(&line, kind);
    assert_log_correlates(&refs, &run.fake);
    ref_id
}

fn report_prompt_stream_body() -> serde_json::Value {
    serde_json::json!({"prompt": "給我一份完整的報告"})
}

fn openai_body(stream: bool) -> serde_json::Value {
    serde_json::json!({
        "model": "test/model",
        "messages": [{"role": "user", "content": "給我一份完整的報告"}],
        "stream": stream
    })
}

#[tokio::test]
async fn an_unreachable_mcp_leaks_nothing_into_the_sse_error_frame_or_audit() {
    guarded(async {
        let run = handler_run(&Failure::Gone, "/agent/stream", report_prompt_stream_body()).await;
        assert_handler_run_clean(
            "/agent/stream",
            &run,
            Surface::SseFrame,
            StatusCode::OK,
            ToolFailureKind::Unreachable,
        );
    })
    .await
}

#[tokio::test]
async fn an_unreachable_mcp_leaks_nothing_into_the_openai_error_object_or_audit() {
    guarded(async {
        let run = handler_run(&Failure::Gone, "/v1/chat/completions", openai_body(false)).await;
        assert_handler_run_clean(
            "/v1/chat/completions",
            &run,
            Surface::OpenAiObject,
            StatusCode::BAD_GATEWAY,
            ToolFailureKind::Unreachable,
        );
    })
    .await
}

#[tokio::test]
async fn an_unreachable_mcp_leaks_nothing_into_the_streamed_openai_error_or_audit() {
    guarded(async {
        let run = handler_run(&Failure::Gone, "/v1/chat/completions", openai_body(true)).await;
        assert_handler_run_clean(
            "/v1/chat/completions stream",
            &run,
            Surface::OpenAiStream,
            StatusCode::OK,
            ToolFailureKind::Unreachable,
        );
    })
    .await
}

#[tokio::test]
async fn a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact() {
    guarded(async {
        let (message, kept, _tail) = long_upstream_message();
        let failure = Failure::Mode(FakeMcpMode::JsonRpcError {
            code: -32602,
            message,
        });
        for (uri, body, surface, status) in [
            (
                "/agent/stream",
                report_prompt_stream_body(),
                Surface::SseFrame,
                StatusCode::OK,
            ),
            (
                "/v1/chat/completions",
                openai_body(false),
                Surface::OpenAiObject,
                StatusCode::BAD_GATEWAY,
            ),
        ] {
            let run = handler_run(&failure, uri, body).await;
            assert!(
                run.model_tool_messages
                    .iter()
                    .any(|message| message.contains(&kept)),
                "{uri}: the model must see the upstream message: {:?}",
                run.model_tool_messages
            );
            assert!(
                run.model_tool_messages
                    .iter()
                    .all(|message| !message.contains(FAKE_MCP_ERROR_DATA)),
                "{uri}: `data` reached the model: {:?}",
                run.model_tool_messages
            );
            for (label, text) in std::iter::once(("body", &run.body))
                .chain(run.audit.iter().map(|record| ("audit", record)))
            {
                assert!(
                    !text.contains("invalid parameter")
                        && !text.contains('電')
                        && !text.contains(FAKE_MCP_ERROR_DATA),
                    "{uri} {label} carries the upstream message:\n{text}"
                );
                assert_clean(&format!("{uri} {label}"), text, &run.fake);
            }
            assert_handler_run_clean(
                uri,
                &run,
                surface,
                status,
                ToolFailureKind::Protocol { code: -32602 },
            );
        }
    })
    .await
}

/// B2's Rust-type-path case (`500`, `text/plain`) through the real SSE handler.
#[tokio::test]
async fn an_http_500_leaks_nothing_into_the_sse_error_frame_or_audit() {
    guarded(async {
        let run = handler_run(
            &Failure::Mode(FakeMcpMode::Http500),
            "/agent/stream",
            report_prompt_stream_body(),
        )
        .await;
        assert!(run.fake.tool_calls() >= 2, "the 500s were really served");
        assert_handler_run_clean(
            "/agent/stream (500)",
            &run,
            Surface::SseFrame,
            StatusCode::OK,
            ToolFailureKind::ServerStatus { status: 500 },
        );
    })
    .await
}

/// The worst case of the retry-once rule on a hung upstream, pinned: the counter is per
/// `McpTool`, so a model that tries each granted data tool in turn gets one `Rejected` per tool
/// and the stage fails only on the first *repeat* — (granted data tools + 1) calls, each ending
/// at the timeout. With all six report-fetcher tools granted that is 7 calls.
#[tokio::test]
async fn a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls() {
    guarded(async {
        let started = std::time::Instant::now();
        let run = handler_run_with(
            &Failure::Mode(FakeMcpMode::Hang),
            "/v1/chat/completions",
            openai_body(false),
            ScriptedChatCompletions::start_rotating_data_tools(usize::MAX),
            &[
                "hdrenewables:elecsvc:starcharger:finance",
                "hdrenewables:elecsvc:starcharger:opperf",
                "hdrenewables:elecsvc:starcharger:bizdev",
            ],
            SHORT_TIMEOUT,
        )
        .await;
        let elapsed = started.elapsed();
        assert_handler_run_clean(
            "/v1/chat/completions (hung)",
            &run,
            Surface::OpenAiObject,
            StatusCode::BAD_GATEWAY,
            ToolFailureKind::Timeout,
        );
        let rejected = &run.last_request_tool_messages;
        assert_eq!(
            rejected.len(),
            6,
            "one Rejected per granted tool before the fatal repeat: {rejected:#?}"
        );
        assert!(rejected
            .iter()
            .all(|m| m.contains("did not answer in time")));
        assert!(
            elapsed >= SHORT_TIMEOUT * 7,
            "seven calls, each ending at the timeout, took only {elapsed:?}"
        );
    })
    .await
}

// ──── the binary's default log filter ────

/// A writer into a shared buffer, for a subscriber of one test's own.
#[derive(Clone)]
pub(crate) struct BufferWriter(pub(crate) Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for BufferWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("log buffer lock")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BufferWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Drive the MCP failure modes that make rmcp log (a refused connect at startup, every
/// `tools/call` failure mode, a failed re-handshake, a restart with an SSE call in flight, a
/// shutdown while the server is gone) with every log line of this thread going to a subscriber
/// built from `directives` alone. Returns the log and every URL marker used.
///
/// Must run on a current-thread runtime: the subscriber is this thread's default, and rmcp's
/// worker tasks are spawned onto the same thread.
async fn log_of_failure_modes(directives: &str) -> (String, Vec<String>) {
    use tracing_subscriber::layer::SubscriberExt;
    let buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(directives))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(BufferWriter(buffer.clone())),
        );
    let _default = tracing::subscriber::set_default(subscriber);
    let mut markers = Vec::new();
    let call = |client: &McpClient| {
        let handle = client.handle();
        async move {
            let _ = handle
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await;
        }
    };

    // A refused connect at startup.
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr");
    let (path, token) = (
        format!("deadpath{}", uuid::Uuid::new_v4().simple()),
        format!("deadtok{}", uuid::Uuid::new_v4().simple()),
    );
    let refused = McpClient::connect_http(
        &format!("http://{dead}/{path}/mcp?token={token}"),
        &McpConfig::default(),
    )
    .await;
    assert!(refused.is_err(), "nothing listens on {dead}");
    markers.extend([path, token]);

    // Every tools/call failure mode, then a clean shutdown.
    for mode in [
        FakeMcpMode::Http500,
        FakeMcpMode::Http500Json,
        FakeMcpMode::Http401,
        FakeMcpMode::MalformedJson,
        FakeMcpMode::HostileContentType,
        FakeMcpMode::SessionLost,
        FakeMcpMode::CloseWithoutAnswer,
        FakeMcpMode::Hang,
        FakeMcpMode::HangAfterSseHeaders,
        FakeMcpMode::JsonRpcError {
            code: -32603,
            message: "boom".into(),
        },
    ] {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        markers.extend([fake.path_marker.clone(), fake.token_marker.clone()]);
        let client = connect_with(&fake, SHORT_TIMEOUT).await;
        fake.set_mode(mode);
        call(&client).await;
        fake.set_mode(FakeMcpMode::Healthy);
        client.shutdown().await.expect("shutdown");
    }

    // A failed re-handshake; a restart with an SSE call in flight, after which the listener GET
    // is refused; calls and a shutdown while the server is gone.
    let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
    markers.extend([fake.path_marker.clone(), fake.token_marker.clone()]);
    let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
    fake.forget_sessions();
    fake.set_init_mode(crate::test_support::FakeInitMode::Http500);
    call(&client).await;
    fake.set_init_mode(crate::test_support::FakeInitMode::Healthy);
    fake.set_mode(FakeMcpMode::HangAfterSseHeaders);
    let in_flight = tokio::spawn(call(&client));
    while fake.hung_open() == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fake.set_mode(FakeMcpMode::Healthy);
    fake.restart().await;
    in_flight.await.expect("call task");
    call(&client).await;
    fake.shut_down().await;
    call(&client).await;
    let _ = client.handle().list_tools_unbounded().await;
    let _ = client.shutdown().await;

    let log = String::from_utf8_lossy(&buffer.lock().expect("log buffer lock")).into_owned();
    (log, markers)
}

/// The lines of `log` that carry any of `markers`.
fn lines_with_markers<'a>(log: &'a str, markers: &[String]) -> Vec<&'a str> {
    log.lines()
        .filter(|line| markers.iter().any(|m| line.contains(m.as_str())))
        .collect()
}

/// rmcp's own log lines print the endpoint URL, query string included (precondition: under the
/// pre-T2 default, `info,hyper=warn,h2=warn,rustls=warn`, these failure modes put the URL markers
/// into rmcp WARN/ERROR lines). Under the binary's default directives — with and without
/// `--debug` — no line at all carries them, while our own `MCP tools/call failed` lines, which
/// record each failure, are still there.
#[tokio::test(flavor = "current_thread")]
async fn the_default_log_filter_keeps_the_endpoint_out_of_every_log_line() {
    guarded(async {
        let (log, markers) = log_of_failure_modes("info,hyper=warn,h2=warn,rustls=warn").await;
        let leaking = lines_with_markers(&log, &markers);
        assert!(
            leaking.iter().any(|line| is_rmcp_line(line)
                && matches!(line.split_whitespace().nth(1), Some("WARN" | "ERROR"))),
            "precondition: rmcp prints the URL at WARN/ERROR when not filtered:\n{log}"
        );

        for debug in [false, true] {
            let directives = crate::logging::default_log_directives(debug);
            let (log, markers) = log_of_failure_modes(directives).await;
            let leaking = lines_with_markers(&log, &markers);
            assert!(
                leaking.is_empty(),
                "`{directives}` lets the endpoint into the log:\n{leaking:#?}"
            );
            let ours = log
                .lines()
                .filter(|line| line.contains("MCP tools/call failed"))
                .count();
            assert!(
                ours >= 10,
                "`{directives}`: our own failure lines must remain ({ours}):\n{log}"
            );
        }
    })
    .await
}

/// A `server/discover` the server never answers (the real rmcp 0.17 server rejects it with `422`
/// at once, which is what makes the client fall back): the client does NOT fall back to
/// `initialize`, not even after rmcp's 10 s discover-probe timeout. On streamable HTTP the
/// transport worker's startup phase awaits the first request's response (`streamable_http_client.rs`
/// 1267–1290) and takes no other message until it ends, so the fallback `initialize` is never
/// sent. The handshake bound ends it at the call timeout; without the bound it would end only when
/// the discover POST fails (at the read timeout, as "Transport channel closed"). What the abandoned
/// discover then does: see the handshake bound in [`McpClient::connect_http`].
#[tokio::test]
async fn a_server_discover_never_answered_ends_the_handshake_at_the_call_timeout_without_fallback()
{
    guarded(async {
        let past_the_probe_timeout = Duration::from_millis(10_500);
        let runs = [PRECISION_TIMEOUT, past_the_probe_timeout].map(|call| async move {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            fake.set_silent_discover(true);
            let started = std::time::Instant::now();
            let connected = McpClient::connect_http(&fake.url, &timeout_config(call)).await;
            let elapsed = started.elapsed();
            assert!(
                connected.is_err(),
                "{call:?}: the handshake cannot complete"
            );
            assert_ends_at_the_call_timeout(&format!("discover, {call:?}"), elapsed, call);
            assert_eq!(fake.discovers(), 1, "{call:?}");
            assert_eq!(
                fake.initializes(),
                0,
                "{call:?}: no fallback initialize was sent"
            );
        });
        futures::future::join_all(runs).await;
    })
    .await
}
