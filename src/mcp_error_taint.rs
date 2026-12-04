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
//! the model's tool message (pipeline and legacy loop), the fatal `AgentError`, and, through the
//! real handlers, the SSE error frame, the OpenAI-compatible error object and the audit records —
//! and each artifact is checked for the markers, `reqwest`, `rmcp::` and `http`. The server log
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
use crate::mcp_client::{McpClient, ToolFailureKind, UPSTREAM_MESSAGE_MAX_CHARS};
use crate::model::GenerationConfig;
use crate::test_support::{
    install_tracing_capture, runtime_app_state_over_mcp, CapturingAuditSink, FakeMcpHttp,
    FakeMcpMode, FakeMcpUrlShape, ScriptedChatCompletions, ScriptedPermissionsProvider,
    FAKE_MCP_ERROR_DATA, TEST_TOKEN,
};

/// The call timeout for tests whose upstream answers (or refuses) — generous, so a loaded machine
/// never turns an expected error into a `Timeout`.
const GENEROUS_TIMEOUT: Duration = Duration::from_secs(10);

/// The call timeout for tests whose upstream never answers and whose expected kind is `Timeout`:
/// only that outcome (and, in the seven-call test, a lower bound on the elapsed time) is asserted,
/// so load cannot break them. A test expecting any other kind uses [`GENEROUS_TIMEOUT`].
const SHORT_TIMEOUT: Duration = Duration::from_millis(300);

/// The call timeout of the one test that bounds the elapsed time from above: `[1 s, 3 s)`
/// leaves seconds of headroom for a loaded machine, yet fails a timeout applied at 3× or more.
const PRECISION_TIMEOUT: Duration = Duration::from_secs(1);

/// The most any test here may take. Without the call timeout a hung upstream never returns;
/// this turns that hang into a failure, so `cargo test` still exits.
const TEST_GUARD: Duration = Duration::from_secs(30);

async fn guarded<F: std::future::Future>(test: F) -> F::Output {
    tokio::time::timeout(TEST_GUARD, test)
        .await
        .expect("the test hung past TEST_GUARD — did the tool-call timeout stop working?")
}

/// An `[mcp]` policy with this call timeout.
fn timeout_config(timeout: Duration) -> McpConfig {
    McpConfig {
        tool_call_timeout_ms: std::num::NonZeroU64::new(timeout.as_millis() as u64)
            .expect("non-zero"),
    }
}

/// The summaries `McpTool`'s fatal error may name — the closed set `ToolCallError::summary`
/// returns, listed literally so a changed summary fails here.
const FATAL_SUMMARIES: &str = "the data server could not be reached|the data server did not \
     answer in time|the data server reported an error|the data server returned an unusable response";

/// The whole fatal sentence `McpTool` puts into `AgentError::Capability` for `tool`: wire name,
/// count, one static summary, the ref — nothing else.
fn fatal_sentence(tool: &str) -> regex::Regex {
    regex::Regex::new(&format!(
        r"mcp tool `{}` failed 2 times: ({FATAL_SUMMARIES}) \(error ref mcp-[0-9a-f]{{12}}\)",
        regex::escape(tool)
    ))
    .expect("fatal pattern is valid")
}

/// The tools the fake advertises — the report fetcher's grant, so the real pipelines run.
const DATA_TOOLS: &[&str] = &[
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
fn assert_clean(label: &str, text: &str, fake: &FakeMcpHttp) {
    for needle in [
        fake.path_marker.as_str(),
        fake.token_marker.as_str(),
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
fn ref_ids(text: &str) -> Vec<String> {
    regex::Regex::new(r"mcp-[0-9a-f]{12}")
        .expect("ref pattern is valid")
        .find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect()
}

fn captured_log() -> String {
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
fn assert_log_correlates(refs: &[String], fake: &FakeMcpHttp) {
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
fn line_target(line: &str) -> Option<&str> {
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

fn is_rmcp_line(line: &str) -> bool {
    line_target(line).is_some_and(|target| target == "rmcp" || target.starts_with("rmcp::"))
}

/// The one `mcp_client` line that logged the full error under `ref_id` — exactly one, with a
/// non-empty `detail`.
fn detail_line<'a>(log: &'a str, ref_id: &str) -> &'a str {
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

async fn connect_with(fake: &FakeMcpHttp, timeout: Duration) -> McpClient {
    // The capture must be installed before anything is logged, or the lines are lost.
    install_tracing_capture();
    McpClient::connect_http(&fake.url, &timeout_config(timeout))
        .await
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
    tool_level_with(shape, failure, expected, GENEROUS_TIMEOUT).await
}

async fn tool_level_with(
    shape: FakeMcpUrlShape,
    failure: &Failure,
    expected: ToolFailureKind,
    timeout: Duration,
) -> String {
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
    // The fatal error is exactly the wire name, the count, the kind's static summary and the ref.
    let fatal_text = format!("{fatal}");
    let whole = regex::Regex::new(&format!(
        "^capability error: {}$",
        fatal_sentence("bill_revenue").as_str()
    ))
    .expect("valid");
    assert!(whole.is_match(&fatal_text), "{fatal_text}");
    assert!(fatal_text.contains(err.summary()), "{fatal_text}");
    assert_log_correlates(&refs, &fake);
    // The logged kind is the returned kind, for every failure the artifacts referred to.
    let log = captured_log();
    for ref_id in &refs {
        assert_logged_kind(detail_line(&log, ref_id), expected);
    }
    reason
}

/// The `kind=` value of a detail line is exactly `expected`.
fn assert_logged_kind(line: &str, expected: ToolFailureKind) {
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

fn detail_line_owned(ref_id: &str) -> String {
    let log = captured_log();
    detail_line(&log, ref_id).to_string()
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

/// A tool name is third-party input (the legacy loop passes the model's; later, servers advertise
/// them): a newline in it must not start a forged line in our log.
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
        let fatal = format!("{fatal}");
        let whole = regex::Regex::new(&format!(
            "^capability error: {}$",
            fatal_sentence("bill_revenue").as_str()
        ))
        .expect("valid");
        assert!(whole.is_match(&fatal), "{fatal}");
    })
    .await
}

#[tokio::test]
async fn http_500_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::Http500),
                ToolFailureKind::Unclassified,
            )
            .await;
        }
    })
    .await
}

#[tokio::test]
async fn http_401_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::Http401),
                ToolFailureKind::Unclassified,
            )
            .await;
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
    tool_level_with(shape, failure, expected, SHORT_TIMEOUT).await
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
            elapsed >= PRECISION_TIMEOUT && elapsed < PRECISION_TIMEOUT * 3,
            "one hung call took {elapsed:?} with a {PRECISION_TIMEOUT:?} limit"
        );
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

/// rmcp 0.17 treats an unparseable `application/json` body as "accepted" and keeps waiting for a
/// response that never comes, so this mode ends at the call timeout.
#[tokio::test]
async fn a_malformed_json_body_ends_at_the_timeout_and_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            bounded_tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::MalformedJson),
                ToolFailureKind::Timeout,
            )
            .await;
        }
    })
    .await
}

/// rmcp 0.17 does not expose the `404`'s status, so a lost session is `Unclassified` (there is no
/// session-specific kind until the rmcp upgrade can tell it apart).
#[tokio::test]
async fn a_lost_session_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::SessionLost),
                ToolFailureKind::Unclassified,
            )
            .await;
        }
    })
    .await
}

/// A `500` whose body is JSON but not JSON-RPC (a typical gateway error page): rmcp 0.17 cannot
/// parse it as a JSON-RPC message, treats the POST as "accepted", and waits — so it ends at the
/// call timeout. Pinned as observed.
#[tokio::test]
async fn http_500_with_a_json_body_ends_at_the_timeout_and_leaks_nothing() {
    guarded(async {
        for shape in ALL_SHAPES {
            bounded_tool_level(
                shape,
                &Failure::Mode(FakeMcpMode::Http500Json),
                ToolFailureKind::Timeout,
            )
            .await;
        }
    })
    .await
}

/// A server that reads the request and closes the socket without answering. Pinned as observed
/// on rmcp 0.17: `Unclassified`, not `Unreachable`. At [`GENEROUS_TIMEOUT`]: the expected kind is
/// not `Timeout`, so it must not race the call timeout.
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

/// Characterisation (rmcp 0.17, a server answering POSTs with plain JSON): the client worker sends
/// one POST at a time and our timeout clock starts before the request leaves its queue. Three
/// concurrent calls to a server that takes 1 s each, with a 1.5 s limit (0.5 s of margin either
/// way): the observed outcome is pinned here so the rmcp upgrade shows whether it changed.
#[tokio::test]
async fn characterisation_concurrent_calls_queue_behind_a_json_mode_server() {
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
                    .map_err(|e| e.kind())
            }
        };
        let (a, b, c) = tokio::join!(call(), call(), call());
        let mut outcomes = [a, b, c]
            .into_iter()
            .map(|r| match r {
                Ok(_) => "ok".to_string(),
                Err(kind) => format!("{kind:?}"),
            })
            .collect::<Vec<_>>();
        outcomes.sort();
        assert_eq!(
            outcomes, CHARACTERISED_JSON_QUEUE_OUTCOMES,
            "observed: {outcomes:?}"
        );
    })
    .await
}

/// Observed on rmcp 0.17 (sorted, so the order of the calls is not asserted): one call completes
/// at ~1 s; the other two, queued behind it in the client worker, reach the 1.5 s limit before
/// their own answers would arrive (by inference ~2 s and ~3 s).
const CHARACTERISED_JSON_QUEUE_OUTCOMES: [&str; 3] = ["Timeout", "Timeout", "ok"];

/// CHARACTERISATION of a known, pre-existing limitation — not desired behaviour; T2 (the rmcp
/// upgrade) is expected to flip it. On rmcp 0.17 one call that hangs before the response headers
/// leaves the client worker stuck in that POST (our timeout drops our future, not rmcp's request,
/// and no `notifications/cancelled` is sent). Every later call on the handle then queues behind it
/// and times out without ever leaving the client — even after the upstream has recovered.
#[tokio::test]
async fn characterisation_one_hung_call_wedges_the_handle_after_the_upstream_recovers() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, PRECISION_TIMEOUT).await;
        let handle = client.handle();
        let call = || handle.call_tool_text("bill_revenue", serde_json::Map::new());

        call().await.expect("healthy before the hang");
        fake.set_mode(FakeMcpMode::Hang);
        let hung = call().await.expect_err("the hung call times out");
        assert_eq!(hung.kind(), ToolFailureKind::Timeout);

        fake.set_mode(FakeMcpMode::Healthy);
        let reached_upstream = fake.tool_calls();
        let mut outcomes = Vec::new();
        for _ in 0..3 {
            outcomes.push(call().await.map(|_| ()).map_err(|e| e.kind()));
        }
        assert_eq!(
            outcomes,
            vec![Err(ToolFailureKind::Timeout); 3],
            "WEDGE CHARACTERISATION CHANGED — if the handle now recovers, flip this test"
        );
        assert_eq!(
            fake.tool_calls(),
            reached_upstream,
            "no call after the hang reached the recovered upstream"
        );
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

// ──── the legacy loop (`llm_connector`, the eval runner's path) ────

fn legacy_cfg(base_url: &str) -> GenerationConfig {
    GenerationConfig {
        system: "system".into(),
        user_prompt: "revenue please".into(),
        history: Vec::new(),
        api_key: "test-key".into(),
        model: "test/model".into(),
        base_url: base_url.into(),
        app_url: None,
        app_title: None,
        temperature: 0.0,
        top_p: 1.0,
        max_tokens: 16,
    }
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

async fn legacy_loop_tool_message(failure: &Failure) -> (FakeMcpHttp, String) {
    let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
    let client = connect(&fake).await;
    let handle = client.handle();
    let tools = Arc::new(handle.list_openrouter_tools().await.expect("tools/list"));
    failure.apply(&fake).await;
    let llm = ScriptedChatCompletions::start();
    crate::llm_connector::generate(legacy_cfg(&llm.base_url), tools, handle)
        .await
        .expect("the legacy loop answers after a failed tool call");
    let messages = tool_messages(&llm);
    let message = messages
        .first()
        .cloned()
        .expect("the failed call must reach the model as a tool message");
    (fake, message)
}

#[tokio::test]
async fn the_legacy_loop_tool_message_leaks_nothing() {
    guarded(async {
        for failure in [
            Failure::Gone,
            Failure::Mode(FakeMcpMode::Http500),
            Failure::Mode(FakeMcpMode::SessionLost),
        ] {
            let (fake, message) = legacy_loop_tool_message(&failure).await;
            assert!(message.contains("ERROR: tool call failed"), "{message}");
            assert_clean(
                &format!("legacy tool message ({failure:?})"),
                &message,
                &fake,
            );
            assert_log_correlates(&ref_ids(&message), &fake);
        }
    })
    .await
}

#[tokio::test]
async fn the_legacy_loop_shows_the_model_a_json_rpc_error_message() {
    guarded(async {
        let (message, kept, tail) = long_upstream_message();
        let (fake, tool_message) =
            legacy_loop_tool_message(&Failure::Mode(FakeMcpMode::JsonRpcError {
                code: -32602,
                message,
            }))
            .await;
        assert_clean("legacy tool message (JSON-RPC)", &tool_message, &fake);
        // JSON-escaped in the request body; the kept prefix is plain text plus `電`, which serde_json
        // leaves unescaped.
        assert!(tool_message.contains(&kept), "{tool_message}");
        assert!(!tool_message.contains(&tail), "{tool_message}");
    })
    .await
}

// ──── through the real handlers ────

/// What one request through the real router left behind.
struct HandlerRun {
    fake: FakeMcpHttp,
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
    let state = runtime_app_state_over_mcp(
        provider,
        llm.base_url.clone(),
        client.handle(),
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

/// The `ResponseFailed` audit record(s) of a run.
fn failed_audit(run: &HandlerRun) -> Vec<&String> {
    run.audit
        .iter()
        .filter(|record| record.contains("response_failed"))
        .collect()
}

fn assert_handler_run_clean(label: &str, run: &HandlerRun) -> Vec<String> {
    assert_clean(&format!("{label} body"), &run.body, &run.fake);
    for record in &run.audit {
        assert_clean(&format!("{label} audit record"), record, &run.fake);
    }
    for message in &run.model_tool_messages {
        assert_clean(&format!("{label} model tool message"), message, &run.fake);
    }
    let failed = failed_audit(run);
    assert_eq!(
        failed.len(),
        1,
        "{label}: one ResponseFailed audit: {:?}",
        run.audit
    );
    // The body and the failure audit carry the same fatal sentence `McpTool` built — and the
    // sentence is the whole of it (wire name, count, static summary, ref).
    let sentence = regex::Regex::new(
        r"mcp tool `[a-z_]+` failed 2 times: [^`(]*\(error ref mcp-[0-9a-f]{12}\)",
    )
    .expect("valid")
    .find(&run.body)
    .unwrap_or_else(|| panic!("{label}: no fatal sentence in the body: {}", run.body))
    .as_str()
    .to_string();
    let tool = sentence
        .split('`')
        .nth(1)
        .expect("the sentence names a tool");
    assert!(
        fatal_sentence(tool).find(&sentence).map(|m| m.as_str()) == Some(sentence.as_str()),
        "{label}: the fatal sentence carries more than name, count, summary, ref: {sentence}"
    );
    assert!(
        failed.iter().all(|record| record.contains(&sentence)),
        "{label}: the failure audit does not carry the body's sentence `{sentence}`: {failed:?}"
    );
    let mut refs = ref_ids(&run.body);
    refs.extend(failed.iter().flat_map(|record| ref_ids(record)));
    refs.extend(run.model_tool_messages.iter().flat_map(|m| ref_ids(m)));
    assert_log_correlates(&refs, &run.fake);
    refs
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
        assert_eq!(run.status, StatusCode::OK, "{}", run.body);
        assert!(
            run.body.contains("\"error\""),
            "an SSE error frame: {}",
            run.body
        );
        assert!(run.body.contains("could not be reached"), "{}", run.body);
        let refs = assert_handler_run_clean("/agent/stream", &run);
        assert!(
            !ref_ids(&run.body).is_empty(),
            "the error frame names the ref: {}",
            run.body
        );
        assert!(!refs.is_empty());
    })
    .await
}

#[tokio::test]
async fn an_unreachable_mcp_leaks_nothing_into_the_openai_error_object_or_audit() {
    guarded(async {
        let run = handler_run(&Failure::Gone, "/v1/chat/completions", openai_body(false)).await;
        assert_eq!(run.status, StatusCode::BAD_GATEWAY, "{}", run.body);
        let body: serde_json::Value = serde_json::from_str(&run.body).expect("OpenAI error JSON");
        let message = body["error"]["message"]
            .as_str()
            .expect("an OpenAI error object");
        assert!(message.contains("could not be reached"), "{message}");
        assert!(!ref_ids(message).is_empty(), "{message}");
        assert_handler_run_clean("/v1/chat/completions", &run);
    })
    .await
}

#[tokio::test]
async fn an_unreachable_mcp_leaks_nothing_into_the_streamed_openai_error_or_audit() {
    guarded(async {
        let run = handler_run(&Failure::Gone, "/v1/chat/completions", openai_body(true)).await;
        assert_eq!(run.status, StatusCode::OK, "{}", run.body);
        assert!(run.body.contains("could not be reached"), "{}", run.body);
        assert!(!ref_ids(&run.body).is_empty(), "{}", run.body);
        assert_handler_run_clean("/v1/chat/completions stream", &run);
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
        for (uri, body) in [
            ("/agent/stream", report_prompt_stream_body()),
            ("/v1/chat/completions", openai_body(false)),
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
            assert!(
                run.body.contains("reported an error"),
                "{uri}: {}",
                run.body
            );
            assert_eq!(failed_audit(&run).len(), 1, "{uri}: {:?}", run.audit);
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
        assert_eq!(run.status, StatusCode::OK, "{}", run.body);
        assert!(run.fake.tool_calls() >= 2, "the 500s were really served");
        assert!(run.body.contains("unusable response"), "{}", run.body);
        assert!(!ref_ids(&run.body).is_empty(), "{}", run.body);
        assert_handler_run_clean("/agent/stream (500)", &run);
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
        assert_eq!(run.status, StatusCode::BAD_GATEWAY, "{}", run.body);
        assert!(run.body.contains("did not answer in time"), "{}", run.body);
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
