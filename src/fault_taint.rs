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

//! Taint tests for the outward error boundary (`fault::ClientFault`), for the sources that are
//! not an MCP tool call: **the LLM returns an error** (a provider HTTP error with a hostile body,
//! a broken stream frame, a refused connection), **pipeline construction fails** (each handler
//! site that builds a pipeline), and **the runtime prelude fails** (the audit sink).
//!
//! Every test drives the real router. Random markers are planted in every piece of internal text
//! the failure produces — the provider's URL path and `token` query, its error body, a forged log
//! line inside that body, a tool name in a grant, an audit sink's error — and each outward
//! artifact (response body, SSE `error` frame, OpenAI error object, audit records) is checked by
//! [`assert_fault_outward`]: no marker, no transport or type vocabulary, exactly the code's
//! golden sentence plus a ref, the expected HTTP status and code, and an audit `error_code` that
//! is a member of the stable-code set. [`assert_sealed_once`] then checks the server log: the ref
//! the client saw is on exactly one `client fault sealed` line (or, for an MCP failure, the one
//! `MCP tools/call failed` line), and no other line of ours carries a marker.
//!
//! The MCP-sourced handler tests in [`crate::mcp_error_taint`] use the same two helpers.
//! Run with `cargo test --lib fault_taint`.

use std::sync::Arc;

use axum::http::StatusCode;
use tower::ServiceExt;

use crate::appstate::AppState;
use crate::fault::StableCode;
use crate::mcp_error_taint::{captured_log, guarded, is_rmcp_line, line_target, DATA_TOOLS};
use crate::test_support::{
    install_tracing_capture, runtime_app_state_over_mcp, stub_mcp_with_tools, CapturingAuditSink,
    FailingAuditSink, FailingChatCompletions, FailingDegradedAuditSink, LlmFailure,
    ScriptedChatCompletions, ScriptedPermissionsProvider, StubMcpSession, TEST_TOKEN,
};

/// A fresh random marker, prefixed for readability in a failure message.
pub(crate) fn marker(label: &str) -> String {
    format!(
        "{label}{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

/// What a hostile text puts after its newline: the start of a plausible fmt log line.
const FORGED_LOG_PREFIX: &str = "2099-01-01T00:00:00.000000Z ERROR datacenter_agent::server: ";

/// The golden client sentence per wire code, written out here (not read from `fault`), so a
/// sentence swapped between codes fails these tests as well as `fault::tests`.
fn golden_sentence(code: &str) -> &'static str {
    match code {
        "upstream.error" => "An upstream service failed while handling this request.",
        "upstream.source_unavailable" => {
            "A data source this request needs is temporarily unavailable."
        }
        "server.unavailable" => "The service is temporarily unavailable.",
        "server.internal" => "The server failed while handling this request.",
        other => panic!("no golden sentence for `{other}` in this test module"),
    }
}

/// The OpenAI error `type` a fault with this wire code carries.
fn golden_openai_type(code: &str) -> &'static str {
    match code {
        "upstream.error" => "upstream_error",
        "request.invalid" => "invalid_request_error",
        _ => "server_error",
    }
}

/// Where the failure shows up on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Surface {
    /// One SSE `error` frame (`{"event":"error","data","code"}`) on a `200` stream.
    SseFrame,
    /// The standard JSON envelope `{"error","code"}` with a non-2xx status.
    JsonEnvelope,
    /// The OpenAI error object `{"error":{"message","type","code"}}` with a non-2xx status.
    OpenAiObject,
    /// The OpenAI error object as one `data:` line of a `200` stream, then `data: [DONE]`.
    OpenAiStream,
}

/// What one request through the real router left behind.
pub(crate) struct Outward {
    pub(crate) status: StatusCode,
    pub(crate) body: String,
    pub(crate) audit: Vec<String>,
}

/// Vocabulary no outward artifact may carry, whatever the source: transport and library names,
/// Rust paths, `anyhow` context words of the failing sites.
const INTERNAL_VOCABULARY: &[&str] = &[
    "reqwest",
    "rmcp::",
    "async_openai",
    "anyhow",
    "::",
    "error sending request",
    "Connection refused",
    "failed to deserialize",
    "stream failed",
    "capability error",
    "chat completion",
    "chat stream",
    "build ",
    "header value",
    "OPENROUTER",
    "advertise",
    "runtime prelude",
    "audit authorization",
    "audit sink",
    "AgentRequest",
    "ChatCompletionRequest",
];

/// `<sentence> (error ref <ref>)` → the ref, if `text` is exactly that for `code`.
fn ref_of_client_message(text: &str, code: &str) -> Option<String> {
    let pattern = regex::Regex::new(&format!(
        r"^{} \(error ref ((?:err|mcp)-[0-9a-f]{{12}})\)$",
        regex::escape(golden_sentence(code))
    ))
    .expect("valid pattern");
    pattern
        .captures(text)
        .map(|captures| captures[1].to_string())
}

/// The JSON object's keys, sorted.
fn keys(value: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {value}"))
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

/// The payloads of every `data: …` line of an SSE body, in order.
fn sse_data(body: &str) -> Vec<String> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(str::to_string)
        .collect()
}

/// Every wire string of the stable-code set (`server::codes`, via `StableCode::ALL`).
fn stable_code_set() -> Vec<&'static str> {
    StableCode::ALL.iter().map(|code| code.as_str()).collect()
}

/// Assert one failed request's outward artifacts carry only `code`, its golden sentence and a
/// ref — no marker in `forbidden`, none of [`INTERNAL_VOCABULARY`] — with `status`, and (when
/// `audited`) exactly one `ResponseFailed` audit whose `error_code` is in the stable-code set and
/// equals `code`. Returns the ref the client saw.
pub(crate) fn assert_fault_outward(
    label: &str,
    out: &Outward,
    surface: Surface,
    status: StatusCode,
    code: &str,
    audited: bool,
    forbidden: &[&str],
) -> String {
    assert_eq!(out.status, status, "{label}: status; body: {}", out.body);
    for text in std::iter::once(&out.body).chain(out.audit.iter()) {
        for needle in forbidden.iter().chain(INTERNAL_VOCABULARY.iter()) {
            assert!(!text.contains(needle), "{label} leaks `{needle}`:\n{text}");
        }
        assert!(
            !text.to_ascii_lowercase().contains("http"),
            "{label} leaks `http`:\n{text}"
        );
    }

    let ref_id = match surface {
        Surface::SseFrame => {
            let frames: Vec<serde_json::Value> = sse_data(&out.body)
                .iter()
                .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                .filter(|frame| frame["event"] == "error")
                .collect();
            assert_eq!(frames.len(), 1, "{label}: one error frame: {}", out.body);
            let frame = &frames[0];
            assert_eq!(keys(frame), ["code", "data", "event"], "{label}: {frame}");
            assert_eq!(frame["code"], code, "{label}: {frame}");
            ref_of_client_message(frame["data"].as_str().expect("data is a string"), code)
                .unwrap_or_else(|| panic!("{label}: data is not sentence + ref: {frame}"))
        }
        Surface::JsonEnvelope => {
            let body: serde_json::Value =
                serde_json::from_str(&out.body).expect("a JSON error envelope");
            assert_eq!(keys(&body), ["code", "error"], "{label}: {body}");
            assert_eq!(body["code"], code, "{label}: {body}");
            ref_of_client_message(body["error"].as_str().expect("error is a string"), code)
                .unwrap_or_else(|| panic!("{label}: error is not sentence + ref: {body}"))
        }
        Surface::OpenAiObject | Surface::OpenAiStream => {
            let object: serde_json::Value = if surface == Surface::OpenAiObject {
                serde_json::from_str(&out.body).expect("an OpenAI error object")
            } else {
                let data = sse_data(&out.body);
                assert_eq!(
                    data.last().map(String::as_str),
                    Some("[DONE]"),
                    "{label}: {}",
                    out.body
                );
                let objects: Vec<serde_json::Value> = data
                    .iter()
                    .filter_map(|d| serde_json::from_str::<serde_json::Value>(d).ok())
                    .filter(|v| v.get("error").is_some())
                    .collect();
                assert_eq!(objects.len(), 1, "{label}: one error object: {}", out.body);
                objects[0].clone()
            };
            assert_eq!(keys(&object), ["error"], "{label}: {object}");
            let error = &object["error"];
            assert_eq!(
                keys(error),
                ["code", "message", "type"],
                "{label}: {object}"
            );
            assert_eq!(error["code"], code, "{label}: {object}");
            assert_eq!(error["type"], golden_openai_type(code), "{label}: {object}");
            ref_of_client_message(error["message"].as_str().expect("message"), code)
                .unwrap_or_else(|| panic!("{label}: message is not sentence + ref: {object}"))
        }
    };

    if audited {
        let failed: Vec<serde_json::Value> = out
            .audit
            .iter()
            .map(|record| serde_json::from_str::<serde_json::Value>(record).expect("JSON"))
            .filter(|record| record["event"]["type"] == "response_failed")
            .collect();
        assert_eq!(
            failed.len(),
            1,
            "{label}: one ResponseFailed: {:?}",
            out.audit
        );
        let recorded = failed[0]["event"]["error_code"]
            .as_str()
            .unwrap_or_else(|| panic!("{label}: error_code is a string: {}", failed[0]));
        assert!(
            stable_code_set().contains(&recorded),
            "{label}: audit error_code `{recorded}` is not a stable code"
        );
        assert_eq!(recorded, code, "{label}: audit error_code");
    }
    ref_id
}

/// The sealed lines one test's failures left in the server log, counted.
///
/// A test drives failures whose internal text carries `markers` (unique to the test, so other
/// tests running in the same process cannot interfere). For each ref a client saw,
/// [`sealed_once`](Self::sealed_once) checks there is exactly one line that logged the detail
/// under it — `client fault sealed` (target `datacenter_agent::fault`, with `code=<code>`) for an
/// `err-` ref, `MCP tools/call failed` (target `datacenter_agent::mcp_client`) for an `mcp-` ref —
/// and then that **every** line of ours (anything but rmcp's and async-openai's own) carrying a
/// marker is the sealed line of a ref the client saw. So a fault sealed twice (a second line under
/// a ref nobody received) fails, and so does any other line of ours carrying a marker.
pub(crate) struct SealLedger<'a> {
    markers: Vec<&'a str>,
    refs: Vec<String>,
}

impl<'a> SealLedger<'a> {
    pub(crate) fn new(markers: &[&'a str]) -> Self {
        Self {
            markers: markers.to_vec(),
            refs: Vec::new(),
        }
    }

    /// A ref whose one log line the caller verified by other means (an MCP failure the model saw
    /// in a tool message rather than the client in an error).
    pub(crate) fn also_logged(&mut self, ref_id: &str) {
        self.refs.push(ref_id.to_string());
    }

    /// The one sealed line of `ref_id` (the ref a client saw), after checking the whole log as
    /// described on [`SealLedger`]. Returns that line.
    pub(crate) fn sealed_once(&mut self, ref_id: &str, code: &str) -> String {
        let log = captured_log();
        let (target, message) = if ref_id.starts_with("err-") {
            ("datacenter_agent::fault", "client fault sealed")
        } else {
            ("datacenter_agent::mcp_client", "MCP tools/call failed")
        };
        let lines: Vec<&str> = log
            .lines()
            .filter(|line| {
                line.contains(ref_id)
                    && line.contains("detail=")
                    && sealed_ref(line).as_deref() == Some(ref_id)
            })
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "the detail must be logged exactly once under {ref_id}: {lines:#?}"
        );
        let line = lines[0];
        assert_eq!(line_target(line), Some(target), "{line}");
        assert!(line.contains(message), "{line}");
        assert_eq!(line.split_whitespace().nth(1), Some("WARN"), "{line}");
        if target == "datacenter_agent::fault" {
            assert!(
                line.contains(&format!(" code=\"{code}\""))
                    || line.contains(&format!(" code={code}")),
                "{line}"
            );
        }
        self.refs.push(ref_id.to_string());
        for ours in log.lines().filter(|l| !is_third_party(l)) {
            let Some(marker) = self.markers.iter().find(|m| ours.contains(**m)) else {
                continue;
            };
            assert!(
                is_sealed_line(ours),
                "a log line other than a sealed one carries `{marker}`:\n{ours}"
            );
            let sealed =
                sealed_ref(ours).unwrap_or_else(|| panic!("a sealed line has a ref: {ours}"));
            assert!(
                self.refs.contains(&sealed),
                "a sealed line under {sealed}, a ref no client received, carries `{marker}` — \
                 the same failure was sealed twice:\n{ours}"
            );
        }
        line.to_string()
    }
}

/// [`SealLedger::sealed_once`] for a test that drives a single failure with `markers`.
pub(crate) fn assert_sealed_once(ref_id: &str, code: &str, markers: &[&str]) -> String {
    SealLedger::new(markers).sealed_once(ref_id, code)
}

/// The `error_ref` field of a sealed line.
fn sealed_ref(line: &str) -> Option<String> {
    // Compiled once: the ledger scans the whole process-wide log, often several times per test.
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(r#"\berror_ref="?((?:err|mcp)-[0-9a-f]{12})\b"#).expect("valid")
        })
        .captures(line)
        .map(|c| c[1].to_string())
}

/// A line that is itself one failure's single sealed log line (of whichever ref).
fn is_sealed_line(line: &str) -> bool {
    match line_target(line) {
        Some("datacenter_agent::fault") => line.contains("client fault sealed"),
        Some("datacenter_agent::mcp_client") => line.contains("MCP tools/call failed"),
        _ => false,
    }
}

/// A line written by rmcp or async-openai themselves (not ours to shape; the binary's default
/// filter turns both off — see `logging`).
fn is_third_party(line: &str) -> bool {
    is_rmcp_line(line) || line_target(line).is_some_and(|target| target.starts_with("async_openai"))
}

// ──── fixtures ────

/// A runtime app state over an in-memory MCP advertising `tools`, an LLM at `llm_base_url`, the
/// given permissions and a capturing audit sink.
pub(crate) async fn state_with(
    llm_base_url: &str,
    tools: &[&str],
    permissions: &[&str],
) -> (AppState, StubMcpSession, Arc<CapturingAuditSink>) {
    install_tracing_capture();
    let session = stub_mcp_with_tools(tools.iter().copied()).await;
    let audit = Arc::new(CapturingAuditSink::default());
    let state = runtime_app_state_over_mcp(
        ScriptedPermissionsProvider::documented(123, permissions),
        llm_base_url.to_string(),
        session.catalog.clone(),
        audit.clone(),
    )
    .await;
    (state, session, audit)
}

/// POST `body` to `uri` through the real router.
pub(crate) async fn drive(
    state: AppState,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, String) {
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
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("utf8 body"),
    )
}

pub(crate) const STARCHARGER_FINANCE: &str = "hdrenewables:elecsvc:starcharger:finance";
pub(crate) const STARTRADE_FINANCE: &str = "hdrenewables:elecsvc:startrade-power:finance";
pub(crate) const SS_TOOLS: &[&str] = &[
    "ss_sunshine_hours",
    "ss_energy_storage",
    "ss_power_wheeling",
    "ss_power_pipeline",
    "ss_btm_projects",
    "ss_ftm_projects",
];

/// A prompt that routes to the report pipeline.
const REPORT_PROMPT: &str = "給我一份完整的報告";
/// A prompt that routes to the insight (chat) pipeline, allowed with the finance permission.
pub(crate) const INSIGHT_PROMPT: &str = "分析最近三個月的營收";

fn stream_body(prompt: &str) -> serde_json::Value {
    serde_json::json!({ "prompt": prompt })
}

fn openai_body(prompt: &str, stream: bool) -> serde_json::Value {
    serde_json::json!({
        "model": "test/model",
        "messages": [{"role": "user", "content": prompt}],
        "stream": stream,
    })
}

/// The three surfaces a failure *during* a run reaches, with the status each carries for an
/// upstream failure.
fn run_surfaces(prompt: &str) -> [(&'static str, serde_json::Value, Surface, StatusCode); 3] {
    [
        (
            "/agent/stream",
            stream_body(prompt),
            Surface::SseFrame,
            StatusCode::OK,
        ),
        (
            "/v1/chat/completions",
            openai_body(prompt, false),
            Surface::OpenAiObject,
            StatusCode::BAD_GATEWAY,
        ),
        (
            "/v1/chat/completions",
            openai_body(prompt, true),
            Surface::OpenAiStream,
            StatusCode::OK,
        ),
    ]
}

// ──── the LLM returns an error ────

/// Drive one LLM failure through every run surface; return each surface's sealed log line.
async fn llm_failure_leaks_nothing(label: &str, base_url: &str, markers: &[&str]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut ledger = SealLedger::new(markers);
    for (uri, body, surface, status) in run_surfaces(REPORT_PROMPT) {
        let (state, _mcp, audit) = state_with(base_url, DATA_TOOLS, &[STARCHARGER_FINANCE]).await;
        let (got_status, got_body) = drive(state, uri, body).await;
        let out = Outward {
            status: got_status,
            body: got_body,
            audit: audit.records(),
        };
        let label = format!("{label} via {uri} {surface:?}");
        let ref_id = assert_fault_outward(
            &label,
            &out,
            surface,
            status,
            "upstream.error",
            true,
            markers,
        );
        assert!(ref_id.starts_with("err-"), "{label}: {ref_id}");
        lines.push(ledger.sealed_once(&ref_id, "upstream.error"));
    }
    lines
}

/// The provider answers `500` with a raw body that carries markers, a newline followed by a
/// forged log line, and 300 KB of padding: nothing reaches a client or the audit; the one sealed
/// line holds the body escaped (no forged line) and capped (the tail never logged).
#[tokio::test]
async fn an_llm_http_500_with_a_hostile_body_leaks_nothing_and_cannot_forge_or_flood_the_log() {
    guarded(async {
        let (path, token, body_marker, forged, tail) = (
            marker("llmpath"),
            marker("llmtoken"),
            marker("llmbody"),
            marker("forged"),
            marker("tail"),
        );
        let body = format!(
            "{body_marker} upstream at /internal/{path}\n{FORGED_LOG_PREFIX}{forged}{}{tail}",
            "x".repeat(300_000)
        );
        let llm = FailingChatCompletions::start(
            LlmFailure::HttpError { status: 500, body },
            &path,
            &token,
        );
        let markers = [
            path.as_str(),
            token.as_str(),
            body_marker.as_str(),
            forged.as_str(),
            tail.as_str(),
        ];
        let lines = llm_failure_leaks_nothing("LLM 500", &llm.base_url, &markers).await;
        assert!(llm.requests() >= 3, "the provider was really called");
        let log = captured_log();
        assert!(
            !log.lines().any(|l| l.starts_with("2099-01-01")),
            "the provider body started a forged log line"
        );
        for line in &lines {
            // The detail is there, escaped, and capped well before the tail.
            assert!(line.contains(&body_marker), "{line}");
            assert!(line.contains("\\u{a}"), "the newline is escaped: {line}");
            assert!(!line.contains(&tail), "the padding was not cut: {line}");
            assert!(line.contains(" …[cut]"), "{line}");
            assert!(
                line.chars().count() < 2_600,
                "an unbounded line: {}",
                line.len()
            );
        }
    })
    .await
}

/// The provider answers `400` with an OpenAI-style error object whose `message`, `type` and
/// `code` carry markers.
#[tokio::test]
async fn an_llm_http_400_error_object_leaks_nothing() {
    guarded(async {
        let (path, token, message, kind, code) = (
            marker("llmpath"),
            marker("llmtoken"),
            marker("llmmessage"),
            marker("llmtype"),
            marker("llmcode"),
        );
        let body = serde_json::json!({
            "error": {"message": format!("{message} rejected"), "type": kind, "code": code}
        })
        .to_string();
        let llm = FailingChatCompletions::start(
            LlmFailure::HttpError { status: 400, body },
            &path,
            &token,
        );
        let markers = [
            path.as_str(),
            token.as_str(),
            message.as_str(),
            kind.as_str(),
            code.as_str(),
        ];
        let lines = llm_failure_leaks_nothing("LLM 400", &llm.base_url, &markers).await;
        for line in &lines {
            assert!(line.contains(&message), "the detail is logged: {line}");
        }
    })
    .await
}

/// The provider answers `200` and then a stream frame that is not a chunk (it carries markers):
/// the client's parse error quotes the frame.
#[tokio::test]
async fn a_broken_llm_stream_frame_leaks_nothing() {
    guarded(async {
        let (path, token, frame) = (marker("llmpath"), marker("llmtoken"), marker("frame"));
        let llm = FailingChatCompletions::start(
            LlmFailure::BrokenFrame(format!("{{\"not_a_chunk\": \"{frame}\"}}")),
            &path,
            &token,
        );
        let markers = [path.as_str(), token.as_str(), frame.as_str()];
        let lines = llm_failure_leaks_nothing("broken frame", &llm.base_url, &markers).await;
        for line in &lines {
            assert!(line.contains(&frame), "the detail is logged: {line}");
        }
    })
    .await
}

/// Nothing listens at the provider's address: the transport error prints the URL, path and
/// `token` query included. Neither reaches a client, the audit, or — redacted — any log line.
#[tokio::test]
async fn a_refused_llm_connection_leaks_nothing() {
    guarded(async {
        let (path, token) = (marker("llmpath"), marker("llmtoken"));
        let base_url = FailingChatCompletions::refused_base_url(&path, &token);
        let markers = [path.as_str(), token.as_str()];
        let lines = llm_failure_leaks_nothing("refused", &base_url, &markers).await;
        for line in &lines {
            assert!(line.contains("[redacted-url]"), "{line}");
            assert!(
                line.to_ascii_lowercase().contains("refused"),
                "the root cause is logged: {line}"
            );
        }
    })
    .await
}

// ──── pipeline construction fails ────

/// One handler site that builds a pipeline, made to fail.
struct BuildFailure {
    uri: &'static str,
    body: serde_json::Value,
    surface: Surface,
    tools: &'static [&'static str],
    permission: &'static str,
    /// Break the LLM client (an attribution header that is not a valid header value) instead of
    /// the charter grant.
    break_llm: bool,
}

/// Each handler site that builds a pipeline — the four `select_*` selectors and the OpenAI
/// endpoint's buffered and streaming builds — fails, and the client sees the sentence of its code
/// and a ref, and audit one `ResponseFailed` with that code.
///
/// Two ways to fail: an LLM client whose `X-Title` header value is invalid (the chain names the
/// env var and the header) → `server.internal` (`500`); or a charter grant naming a tool the
/// request's snapshot does not have (a marker) → since T08 the pre-run availability check answers
/// `upstream.source_unavailable` (`503`) before any build — the marker only in the log line under
/// the client's ref, never on the wire or in audit.
#[tokio::test]
async fn every_pipeline_construction_site_fails_sealed_and_leaks_nothing() {
    guarded(async {
        let sites = [
            BuildFailure {
                uri: "/agent/stream",
                body: stream_body(REPORT_PROMPT),
                surface: Surface::JsonEnvelope,
                tools: DATA_TOOLS,
                permission: STARCHARGER_FINANCE,
                break_llm: true,
            },
            BuildFailure {
                uri: "/agent/stream",
                body: stream_body(INSIGHT_PROMPT),
                surface: Surface::JsonEnvelope,
                tools: DATA_TOOLS,
                permission: STARCHARGER_FINANCE,
                break_llm: false,
            },
            BuildFailure {
                uri: "/ss-chat/stream",
                body: stream_body("太陽光電案場的日照時數狀況"),
                surface: Surface::JsonEnvelope,
                tools: SS_TOOLS,
                permission: STARTRADE_FINANCE,
                break_llm: false,
            },
            BuildFailure {
                uri: "/ss-report",
                body: stream_body("請產生完整的報告"),
                surface: Surface::JsonEnvelope,
                tools: SS_TOOLS,
                permission: STARTRADE_FINANCE,
                break_llm: true,
            },
            BuildFailure {
                uri: "/v1/chat/completions",
                body: openai_body(INSIGHT_PROMPT, false),
                surface: Surface::OpenAiObject,
                tools: DATA_TOOLS,
                permission: STARCHARGER_FINANCE,
                break_llm: false,
            },
            BuildFailure {
                uri: "/v1/chat/completions",
                body: openai_body(REPORT_PROMPT, true),
                surface: Surface::OpenAiObject,
                tools: DATA_TOOLS,
                permission: STARCHARGER_FINANCE,
                break_llm: true,
            },
        ];
        for site in sites {
            let llm = ScriptedChatCompletions::start();
            let (mut state, _mcp, audit) =
                state_with(&llm.base_url, site.tools, &[site.permission]).await;
            let tool = marker("ghosttool");
            if site.break_llm {
                state.llm.app_title = Some(format!("title\n{tool}"));
            } else {
                state.insight_grants.charter = vec!["emit_chart".to_string(), tool.clone()];
                state.ss_chat_grants.charter = vec!["emit_chart".to_string(), tool.clone()];
            }
            let (status, body) = drive(state, site.uri, site.body.clone()).await;
            let label = format!("{} {} (break_llm={})", site.uri, site.body, site.break_llm);
            let out = Outward {
                status,
                body,
                audit: audit.records(),
            };
            let (status, code) = if site.break_llm {
                (StatusCode::INTERNAL_SERVER_ERROR, "server.internal")
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "upstream.source_unavailable",
                )
            };
            let ref_id = assert_fault_outward(
                &label,
                &out,
                site.surface,
                status,
                code,
                true,
                &[tool.as_str()],
            );
            let line = assert_sealed_once(&ref_id, code, &[tool.as_str()]);
            if !site.break_llm {
                assert!(
                    line.contains(&tool),
                    "{label}: the detail is logged: {line}"
                );
            }
            assert_eq!(llm.requests(), 0, "{label}: no LLM call without a pipeline");
        }
    })
    .await
}

// ──── the runtime prelude fails ────

/// The audit sink fails (fail-closed) with an error text carrying a marker — a DSN with a
/// password, a file path. The prelude fails before any pipeline: `server.unavailable` (`503`),
/// the marker only on the sealed line. No audit record can be written (the sink is the failure).
#[tokio::test]
async fn a_failing_audit_sink_fails_the_prelude_as_server_unavailable_and_leaks_nothing() {
    guarded(async {
        let secret = marker("auditsecret");
        let mut ledger = SealLedger::new(&[secret.as_str()]);
        for (uri, body, surface) in [
            (
                "/agent/stream",
                stream_body(REPORT_PROMPT),
                Surface::JsonEnvelope,
            ),
            (
                "/v1/chat/completions",
                openai_body(REPORT_PROMPT, false),
                Surface::OpenAiObject,
            ),
        ] {
            install_tracing_capture();
            let llm = ScriptedChatCompletions::start();
            let session = stub_mcp_with_tools(DATA_TOOLS.iter().copied()).await;
            let state = runtime_app_state_over_mcp(
                ScriptedPermissionsProvider::documented(123, &[STARCHARGER_FINANCE]),
                llm.base_url.clone(),
                session.catalog.clone(),
                Arc::new(FailingAuditSink(format!(
                    "postgres://audit:{secret}@10.0.0.9/audit: disk /var/{secret} full"
                ))),
            )
            .await;
            let (status, body) = drive(state, uri, body).await;
            let out = Outward {
                status,
                body,
                audit: Vec::new(),
            };
            let label = format!("audit sink via {uri}");
            let ref_id = assert_fault_outward(
                &label,
                &out,
                surface,
                StatusCode::SERVICE_UNAVAILABLE,
                "server.unavailable",
                false,
                &[secret.as_str()],
            );
            let line = ledger.sealed_once(&ref_id, "server.unavailable");
            assert!(line.contains(&secret), "the detail is logged: {line}");
            assert!(!line.contains("postgres://"), "the DSN is redacted: {line}");
        }
    })
    .await
}

// ──── the authorization audit fails ────

/// The prelude succeeds, the turn is degraded (finance only, report asked), and the
/// `PermissionDegraded` audit write fails with internal text: `503 server.unavailable`, sealed,
/// nothing of the sink's error outward.
#[tokio::test]
async fn a_failing_authorization_audit_is_server_unavailable_and_leaks_nothing() {
    guarded(async {
        let secret = marker("degradedsecret");
        let mut ledger = SealLedger::new(&[secret.as_str()]);
        for (uri, body, surface) in [
            (
                "/agent/stream",
                stream_body(REPORT_PROMPT),
                Surface::JsonEnvelope,
            ),
            (
                "/v1/chat/completions",
                openai_body(REPORT_PROMPT, false),
                Surface::OpenAiObject,
            ),
        ] {
            install_tracing_capture();
            let llm = ScriptedChatCompletions::start();
            let session = stub_mcp_with_tools(DATA_TOOLS.iter().copied()).await;
            let state = runtime_app_state_over_mcp(
                ScriptedPermissionsProvider::documented(123, &[STARCHARGER_FINANCE]),
                llm.base_url.clone(),
                session.catalog.clone(),
                Arc::new(FailingDegradedAuditSink(format!(
                    "audit table /var/lib/{secret} is read-only"
                ))),
            )
            .await;
            let (status, body) = drive(state, uri, body).await;
            let out = Outward {
                status,
                body,
                audit: Vec::new(),
            };
            let label = format!("authorization audit via {uri}");
            let ref_id = assert_fault_outward(
                &label,
                &out,
                surface,
                StatusCode::SERVICE_UNAVAILABLE,
                "server.unavailable",
                false,
                &[secret.as_str()],
            );
            let line = ledger.sealed_once(&ref_id, "server.unavailable");
            assert!(line.contains(&secret), "the detail is logged: {line}");
            assert_eq!(llm.requests(), 0, "{label}: no LLM call after the failure");
        }
    })
    .await
}

// ──── a malformed request body ────

/// axum's JSON rejection text quotes serde, which names the target type (`AgentRequest`,
/// `ChatCompletionRequest`) and echoes the body. Every kind of rejection on both routes answers
/// `request.invalid` with a fixed sentence per kind instead, at the status the route always used.
#[tokio::test]
async fn a_malformed_request_body_is_request_invalid_without_type_names_or_body_echo() {
    guarded(async {
        let echo = marker("bodyecho");
        let wrong_shape = format!("{{\"prompt\": 5, \"{echo}\": true}}");
        let not_json = format!("{{\"prompt\": \"{echo}");
        // (uri, content-type, body, status, expected message)
        let cases: Vec<(&str, Option<&str>, String, StatusCode, &str)> = vec![
            (
                "/agent/stream",
                Some("application/json"),
                wrong_shape.clone(),
                StatusCode::BAD_REQUEST,
                "invalid json: the body does not match the expected request shape",
            ),
            (
                "/agent/stream",
                Some("application/json"),
                not_json.clone(),
                StatusCode::BAD_REQUEST,
                "invalid json: the body is not valid JSON",
            ),
            (
                "/agent/stream",
                None,
                wrong_shape.clone(),
                StatusCode::BAD_REQUEST,
                "invalid json: expected `Content-Type: application/json`",
            ),
            (
                "/v1/chat/completions",
                Some("application/json"),
                format!("{{\"model\": 5, \"messages\": [], \"{echo}\": 1}}"),
                StatusCode::BAD_REQUEST,
                "invalid json: the body does not match the expected request shape",
            ),
            (
                "/v1/chat/completions",
                Some("application/json"),
                not_json.clone(),
                StatusCode::BAD_REQUEST,
                "invalid json: the body is not valid JSON",
            ),
            (
                "/v1/chat/completions",
                None,
                wrong_shape.clone(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "invalid json: expected `Content-Type: application/json`",
            ),
        ];
        for (uri, content_type, body, status, message) in cases {
            let llm = ScriptedChatCompletions::start();
            let (state, _mcp, audit) =
                state_with(&llm.base_url, DATA_TOOLS, &[STARCHARGER_FINANCE]).await;
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", format!("Bearer {TEST_TOKEN}"))
                .header("x-falcon-authorization", "Bearer delegated-local-token");
            if let Some(content_type) = content_type {
                request = request.header("content-type", content_type);
            }
            let response = crate::server::route::build_router(state)
                .oneshot(
                    request
                        .body(axum::body::Body::from(body))
                        .expect("request builds"),
                )
                .await
                .expect("router request should complete");
            let label = format!("{uri} {content_type:?} {message}");
            assert_eq!(response.status(), status, "{label}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read body");
            let text = String::from_utf8(bytes.to_vec()).expect("utf8");
            for needle in [
                echo.as_str(),
                "AgentRequest",
                "ChatCompletionRequest",
                "struct",
                "::",
                "line 1",
            ] {
                assert!(!text.contains(needle), "{label} leaks `{needle}`: {text}");
            }
            let json: serde_json::Value = serde_json::from_str(&text).expect("JSON error");
            if uri.starts_with("/v1") {
                assert_eq!(keys(&json["error"]), ["code", "message", "type"], "{label}");
                assert_eq!(json["error"]["code"], "request.invalid", "{label}");
                assert_eq!(json["error"]["type"], "invalid_request_error", "{label}");
                assert_eq!(json["error"]["message"], message, "{label}");
            } else {
                assert_eq!(keys(&json), ["code", "error"], "{label}");
                assert_eq!(json["code"], "request.invalid", "{label}");
                assert_eq!(json["error"], message, "{label}");
            }
            assert!(
                audit.records().is_empty(),
                "{label}: rejected before the prelude"
            );
            assert_eq!(llm.requests(), 0, "{label}");
        }
    })
    .await
}

// ──── the binary's default log filter ────

/// Drive an LLM `500` whose body forges a log line, and a broken stream frame, through `/v1`,
/// with every log line of this thread going to a subscriber built from `directives` alone.
/// Returns the log and the markers. Must run on a current-thread runtime (the subscriber is this
/// thread's default, and the pipeline task is spawned onto the same thread).
async fn log_of_llm_failures(directives: &str) -> (String, Vec<String>) {
    use crate::mcp_error_taint::BufferWriter;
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

    let (path, token, body_marker, forged, frame) = (
        marker("llmpath"),
        marker("llmtoken"),
        marker("llmbody"),
        marker("forged"),
        marker("frame"),
    );
    for failure in [
        LlmFailure::HttpError {
            status: 500,
            body: format!("{body_marker}\n{FORGED_LOG_PREFIX}{forged}"),
        },
        LlmFailure::BrokenFrame(format!("{{\"not_a_chunk\": \"{frame}\"}}")),
    ] {
        let llm = FailingChatCompletions::start(failure, &path, &token);
        let (state, _mcp, _audit) =
            state_with(&llm.base_url, DATA_TOOLS, &[STARCHARGER_FINANCE]).await;
        let (status, body) = drive(
            state,
            "/v1/chat/completions",
            openai_body(REPORT_PROMPT, false),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    }
    let log = String::from_utf8_lossy(&buffer.lock().expect("log buffer lock")).into_owned();
    (log, vec![path, token, body_marker, forged, frame])
}

/// async-openai logs provider text itself — a 5xx body raw at WARN, an undecodable frame at
/// ERROR (precondition: under a filter without `async_openai=off`, the forged line starts a line
/// of its own and the markers are in async-openai's lines). Under the binary's default
/// directives — with and without `--debug` — no line starts with the forged prefix and the only
/// lines carrying a marker are our own sealed lines, which are still there.
#[tokio::test(flavor = "current_thread")]
async fn the_default_log_filter_keeps_provider_text_out_of_the_log() {
    guarded(async {
        let (log, markers) =
            log_of_llm_failures("info,hyper=warn,h2=warn,rustls=warn,rmcp=off").await;
        assert!(
            log.lines().any(|line| line.starts_with("2099-01-01")),
            "precondition: async-openai prints the raw body (a forged line) when not filtered:\n{log}"
        );
        assert!(
            log.lines().any(|line| line_target(line)
                .is_some_and(|t| t.starts_with("async_openai"))
                && markers.iter().any(|m| line.contains(m.as_str()))),
            "precondition: async-openai's own lines carry provider text:\n{log}"
        );

        for debug in [false, true] {
            let directives = crate::logging::default_log_directives(debug);
            let (log, markers) = log_of_llm_failures(directives).await;
            assert!(
                !log.lines().any(|line| line.starts_with("2099-01-01")),
                "{directives}: a forged line:\n{log}"
            );
            let carrying: Vec<&str> = log
                .lines()
                .filter(|line| markers.iter().any(|m| line.contains(m.as_str())))
                .collect();
            for line in &carrying {
                assert!(is_sealed_line(line), "{directives}: provider text outside a sealed line:\n{line}");
            }
            assert!(
                log.lines()
                    .filter(|line| line.contains("client fault sealed") && line.contains("code=\"upstream.error\""))
                    .count()
                    >= 2,
                "{directives}: each failure is still logged once, sealed:\n{log}"
            );
        }
    })
    .await
}

// ──── every authored code, through the router ────

/// POST `body` to `uri` through the real router with this service bearer.
async fn drive_with_bearer(
    state: AppState,
    uri: &str,
    bearer: &str,
    body: serde_json::Value,
) -> (StatusCode, String) {
    let response = crate::server::route::build_router(state)
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("authorization", format!("Bearer {bearer}"))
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
    (status, String::from_utf8(bytes.to_vec()).expect("utf8"))
}

/// The `code` of a standard envelope or an OpenAI error object.
fn code_of(body: &str) -> String {
    let json: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|_| panic!("{body}"));
    json["code"]
        .as_str()
        .or_else(|| json["error"]["code"].as_str())
        .unwrap_or_else(|| panic!("no code: {body}"))
        .to_string()
}

/// The codes with authored (not sealed) text keep their statuses: a bad service bearer
/// (`418` standard / `401` OpenAI), the runtime disabled (`503`), a prompt the prelude rejects
/// (`400`), and an authorization refusal (`200`, a `refusal` frame / `x_refusal_code`, audited as
/// `authz.insufficient`). Identity codes: `identity::tests::identity_middleware_distinguishes_missing_unauthorized_and_unavailable`
/// (all six, status + code); rate-limit codes: `rate_limit::tests` (`ac015_…`, AC-018).
#[tokio::test]
async fn every_authored_code_keeps_its_status_through_the_router() {
    guarded(async {
        let llm = ScriptedChatCompletions::start();
        let stable = stable_code_set();

        // auth.service_token_invalid
        for (uri, body, status) in [
            (
                "/agent/stream",
                stream_body(INSIGHT_PROMPT),
                StatusCode::IM_A_TEAPOT,
            ),
            (
                "/v1/chat/completions",
                openai_body(INSIGHT_PROMPT, false),
                StatusCode::UNAUTHORIZED,
            ),
        ] {
            let (state, _mcp, _audit) =
                state_with(&llm.base_url, DATA_TOOLS, &[STARCHARGER_FINANCE]).await;
            let (got, text) = drive_with_bearer(state, uri, "wrong-service-token", body).await;
            assert_eq!(got, status, "{uri}: {text}");
            assert_eq!(code_of(&text), "auth.service_token_invalid", "{uri}");
        }

        // server.unavailable: the runtime is disabled.
        for (uri, body) in [
            ("/agent/stream", stream_body(INSIGHT_PROMPT)),
            ("/v1/chat/completions", openai_body(INSIGHT_PROMPT, false)),
        ] {
            let (mut state, _mcp, _audit) =
                state_with(&llm.base_url, DATA_TOOLS, &[STARCHARGER_FINANCE]).await;
            state.runtime = None;
            let (got, text) = drive(state, uri, body).await;
            assert_eq!(got, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {text}");
            assert_eq!(code_of(&text), "server.unavailable", "{uri}");
        }

        // request.invalid: the prelude rejects an empty prompt.
        for (uri, body) in [
            ("/agent/stream", stream_body("")),
            ("/v1/chat/completions", openai_body(" ", false)),
        ] {
            let (state, _mcp, _audit) =
                state_with(&llm.base_url, DATA_TOOLS, &[STARCHARGER_FINANCE]).await;
            let (got, text) = drive(state, uri, body).await;
            assert_eq!(got, StatusCode::BAD_REQUEST, "{uri}: {text}");
            assert_eq!(code_of(&text), "request.invalid", "{uri}");
        }

        // authz.insufficient: a starcharger-only caller on the SS route; no permission on /v1.
        let refusals: [(&str, serde_json::Value, &[&str]); 2] = [
            (
                "/ss-chat/stream",
                stream_body(INSIGHT_PROMPT),
                &[STARCHARGER_FINANCE],
            ),
            (
                "/v1/chat/completions",
                openai_body(INSIGHT_PROMPT, false),
                &[],
            ),
        ];
        for (uri, body, permissions) in refusals {
            let (state, _mcp, audit) = state_with(&llm.base_url, SS_TOOLS, permissions).await;
            let (got, text) = drive(state, uri, body).await;
            assert_eq!(got, StatusCode::OK, "{uri}: {text}");
            if uri.starts_with("/v1") {
                let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
                assert_eq!(json["x_refusal_code"], "authz.insufficient", "{text}");
            } else {
                let frames: Vec<serde_json::Value> = sse_data(&text)
                    .iter()
                    .filter_map(|d| serde_json::from_str::<serde_json::Value>(d).ok())
                    .filter(|f| f["event"] == "refusal")
                    .collect();
                assert_eq!(
                    frames,
                    vec![serde_json::json!({"event": "refusal", "code": "authz.insufficient"})],
                    "{text}"
                );
            }
            let failed: Vec<serde_json::Value> = audit
                .records()
                .iter()
                .map(|r| serde_json::from_str::<serde_json::Value>(r).expect("JSON"))
                .filter(|r| r["event"]["type"] == "response_failed")
                .collect();
            assert_eq!(failed.len(), 1, "{uri}: {:?}", audit.records());
            let recorded = failed[0]["event"]["error_code"].as_str().expect("string");
            assert!(
                stable.contains(&recorded),
                "{uri}: `{recorded}` is not a stable code"
            );
            assert_eq!(recorded, "authz.insufficient", "{uri}");
        }
    })
    .await
}
