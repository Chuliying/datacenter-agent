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

//! Per-Falcon-host MCP routing through the real router (SEAM-001 of
//! `docs/work/mcp-per-env-routing/spec.md`): two variants, each an in-memory stub setup that counts
//! its `tools/call`s, behind the identity layer and the prompt handlers. Test-only.

use std::sync::Arc;

use axum::http::StatusCode;
use tower::ServiceExt;

use crate::appstate::AppState;
use crate::catalog_router::{CatalogRouter, RoutedVariant};
use crate::server::falcon::{FalconHosts, PermissionsProvider};
use crate::server::identity::FALCON_API_BASE_URL_HEADER;
use crate::test_support::{
    install_tracing_capture, publish, runtime_app_state_over_mcp, stub_mcp_with_tools,
    CapturingAuditSink, ScriptedChatCompletions, ScriptedPermissionsProvider, StubMcpSession,
    TEST_FALCON_HOST, TEST_TOKEN,
};

const RT_HOST: &str = "https://rt.falcon.test";
const FINANCE: &str = "hdrenewables:elecsvc:starcharger:finance";
const REPORT_PROMPT: &str = "給我一份完整的報告";
const TOOLS: [&str; 6] = [
    "bill_revenue",
    "bill_charge",
    "member_analysis",
    "business_metrics",
    "station_revenue_ranking",
    "bill_member_analysis",
];

/// A runtime state whose default host (`TEST_FALCON_HOST`) and `RT_HOST` are two variants over two
/// stub setups. `rt_tools` is what the rt setup advertises.
async fn two_variants(
    llm_base_url: &str,
    rt_tools: &[&str],
) -> (AppState, StubMcpSession, StubMcpSession) {
    two_variants_audited(
        llm_base_url,
        rt_tools,
        Arc::new(CapturingAuditSink::default()),
    )
    .await
}

/// [`two_variants`] writing audit records to `audit`.
async fn two_variants_audited(
    llm_base_url: &str,
    rt_tools: &[&str],
    audit: Arc<CapturingAuditSink>,
) -> (AppState, StubMcpSession, StubMcpSession) {
    let provider: Arc<dyn PermissionsProvider> =
        ScriptedPermissionsProvider::documented(123, &[FINANCE]);
    let default = stub_mcp_with_tools(TOOLS).await;
    let mut state = runtime_app_state_over_mcp(
        provider.clone(),
        llm_base_url,
        default.catalog.clone(),
        audit,
    )
    .await;
    let rt = stub_mcp_with_tools(rt_tools.iter().copied()).await;
    state.falcon_hosts = Arc::new(
        FalconHosts::single(TEST_FALCON_HOST, provider.clone()).with_host(RT_HOST, provider),
    );
    state.catalogs = Arc::new(
        CatalogRouter::new(
            TEST_FALCON_HOST,
            vec![
                RoutedVariant::new(
                    "falcon.test",
                    vec![TEST_FALCON_HOST.into()],
                    publish(&default.catalog),
                ),
                RoutedVariant::new("rt.falcon.test", vec![RT_HOST.into()], publish(&rt.catalog)),
            ],
        )
        .expect("two variants"),
    );
    state.greetings = Arc::new(crate::appstate::Greetings::new(2));
    (state, default, rt)
}

/// One `/v1/chat/completions` report turn, optionally naming a Falcon host.
async fn report_turn(state: AppState, host: Option<&str>) -> (StatusCode, String) {
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", format!("Bearer {TEST_TOKEN}"))
        .header("x-falcon-authorization", "Bearer delegated-local-token")
        .header("content-type", "application/json");
    if let Some(host) = host {
        request = request.header(FALCON_API_BASE_URL_HEADER, host);
    }
    let response = crate::server::route::build_router(state)
        .oneshot(
            request
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "model": "test/model",
                        "messages": [{"role": "user", "content": REPORT_PROMPT}],
                        "stream": false
                    })
                    .to_string(),
                ))
                .expect("request"),
        )
        .await
        .expect("router request completes");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// TC-001 / AC-001: an rt request reaches only the rt variant's upstream.
#[tokio::test]
async fn env_routing_an_rt_request_reaches_only_the_rt_variant() {
    crate::mcp_error_taint::guarded(async {
        let llm = ScriptedChatCompletions::start();
        let (state, default, rt) = two_variants(&llm.base_url, &TOOLS).await;
        let (status, body) = report_turn(state, Some(RT_HOST)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(rt.tool_calls(), 1, "{body}");
        assert_eq!(default.tool_calls(), 0, "{body}");
    })
    .await;
}

/// TC-002 / AC-002: a request without a host header uses the default host's variant.
#[tokio::test]
async fn env_routing_a_request_without_a_host_uses_the_default_variant() {
    crate::mcp_error_taint::guarded(async {
        let llm = ScriptedChatCompletions::start();
        let (state, default, rt) = two_variants(&llm.base_url, &TOOLS).await;
        let (status, body) = report_turn(state, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(default.tool_calls(), 1, "{body}");
        assert_eq!(rt.tool_calls(), 0, "{body}");
    })
    .await;
}

/// TC-004 / AC-004 / ERR-003 and TC-007 / AC-007 / ERR-005: when the rt variant lacks the source
/// (down, or disabled for rt), the request is refused as unavailable and the default variant is
/// never used instead.
#[tokio::test]
async fn env_routing_a_missing_source_in_the_rt_variant_never_falls_back_to_the_default() {
    crate::mcp_error_taint::guarded(async {
        let llm = ScriptedChatCompletions::start();
        let (state, default, rt) = two_variants(&llm.base_url, &[]).await;
        let (_, body) = report_turn(state, Some(RT_HOST)).await;
        assert!(body.contains("upstream.source_unavailable"), "{body}");
        assert_eq!(default.tool_calls(), 0, "{body}");
        assert_eq!(rt.tool_calls(), 0, "{body}");
        assert_eq!(llm.requests(), 0, "no model call without the source");
    })
    .await;
}

/// TC-009 / AC-009: the turn's log lines, including those of the spawned pipeline task, carry the
/// Falcon host.
#[tokio::test]
async fn env_routing_the_pipeline_logs_carry_the_falcon_host() {
    crate::mcp_error_taint::guarded(async {
        let capture = install_tracing_capture();
        let llm = ScriptedChatCompletions::start();
        let (state, _default, rt) = two_variants(&llm.base_url, &TOOLS).await;
        let (status, body) = report_turn(state, Some(RT_HOST)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(rt.tool_calls(), 1);
        let logs = String::from_utf8_lossy(&capture.lock().expect("capture")).into_owned();
        let pipeline_line = logs.lines().any(|line| {
            line.contains("falcon_host=rt.falcon.test") && line.contains("datacenter_agent::agent")
        });
        assert!(
            pipeline_line,
            "no pipeline log line carries falcon_host=rt.falcon.test"
        );
    })
    .await;
}

/// FR-005: the turn's audit records say which environment it served.
#[tokio::test]
async fn env_routing_the_audit_records_name_the_falcon_host() {
    crate::mcp_error_taint::guarded(async {
        let llm = ScriptedChatCompletions::start();
        let audit = Arc::new(CapturingAuditSink::default());
        let (state, _default, rt) =
            two_variants_audited(&llm.base_url, &TOOLS, audit.clone()).await;
        let (status, body) = report_turn(state, Some(RT_HOST)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(rt.tool_calls(), 1);
        let completed = audit
            .records()
            .into_iter()
            .find(|record| record.contains("response_completed"))
            .expect("a response_completed record");
        assert!(
            completed.contains("\"falcon_host\":\"rt.falcon.test\""),
            "{completed}"
        );
    })
    .await;
}

/// TC-001 on the SSE path (`run_chat_stream`, shared by `/agent/stream`, `/ss-chat/stream` and
/// `/ss-report`): an rt request reaches only the rt variant.
#[tokio::test]
async fn env_routing_the_sse_route_also_uses_the_rt_variant() {
    crate::mcp_error_taint::guarded(async {
        let llm = ScriptedChatCompletions::start();
        let (state, default, rt) = two_variants(&llm.base_url, &TOOLS).await;
        let response = crate::server::route::build_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/agent/stream")
                    .header("authorization", format!("Bearer {TEST_TOKEN}"))
                    .header("x-falcon-authorization", "Bearer delegated-local-token")
                    .header(FALCON_API_BASE_URL_HEADER, RT_HOST)
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({ "prompt": REPORT_PROMPT }).to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("router request completes");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let body = String::from_utf8_lossy(&bytes);
        assert_eq!(rt.tool_calls(), 1, "{body}");
        assert_eq!(default.tool_calls(), 0, "{body}");
    })
    .await;
}

/// One `GET` with the service bearer, optionally naming a Falcon host; the status and JSON body.
async fn get(state: AppState, uri: &str, host: Option<&str>) -> (StatusCode, serde_json::Value) {
    let mut request = axum::http::Request::builder()
        .method("GET")
        .uri(uri)
        .header("authorization", format!("Bearer {TEST_TOKEN}"));
    if let Some(host) = host {
        request = request.header(FALCON_API_BASE_URL_HEADER, host);
    }
    let response = crate::server::route::build_router(state)
        .oneshot(request.body(axum::body::Body::empty()).expect("request"))
        .await
        .expect("router request completes");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

/// A two-variant state whose LLM base URL answers `/ready`'s probe: the default variant
/// advertises every granted `datacenter` tool, the rt variant is `rt_catalog`. Keep the returned
/// stub alive.
async fn ready_state(
    rt_catalog: Arc<crate::tool_catalog::ToolCatalog>,
) -> (AppState, StubMcpSession) {
    let llm_url = crate::source_availability::reachable_llm().await;
    let (mut state, _default, _rt) = two_variants(&llm_url, &TOOLS).await;
    let granted: Vec<String> = state
        .granted_tools()
        .into_iter()
        .filter_map(|tool| tool.strip_prefix("datacenter__").map(str::to_string))
        .collect();
    let full = stub_mcp_with_tools(granted).await;
    state.catalogs = Arc::new(
        CatalogRouter::new(
            TEST_FALCON_HOST,
            vec![
                RoutedVariant::new(
                    "falcon.test",
                    vec![TEST_FALCON_HOST.into()],
                    publish(&full.catalog),
                ),
                RoutedVariant::new("rt.falcon.test", vec![RT_HOST.into()], publish(&rt_catalog)),
            ],
        )
        .expect("two variants"),
    );
    (state, full)
}

/// TC-006 / AC-006: strict `/ready` covers every variant; the `mcp` field still describes the
/// default host's variant only, and the variants are named without URLs.
#[tokio::test]
async fn env_routing_strict_ready_reports_every_variant() {
    crate::mcp_error_taint::guarded(async {
        let rt = stub_mcp_with_tools(std::iter::empty::<String>()).await;
        let (state, _full) = ready_state(rt.catalog.clone()).await;
        let (status, body) = get(state.clone(), "/ready?strict=true", None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        let variants = body["mcp_variants"].as_array().expect("mcp_variants");
        assert_eq!(variants.len(), 2, "{body}");
        let rt_variant = variants
            .iter()
            .find(|v| v["falcon_hosts"] == serde_json::json!(["rt.falcon.test"]))
            .expect("rt variant listed by host name");
        let rt_datacenter = rt_variant["mcp"]
            .as_array()
            .expect("servers")
            .iter()
            .find(|server| server["name"] == "datacenter")
            .expect("datacenter");
        assert!(
            !rt_datacenter["missing_tools"]
                .as_array()
                .expect("missing")
                .is_empty(),
            "{body}"
        );
        // The default variant is complete: `mcp` (the default host's view) misses nothing.
        assert!(
            body["mcp"]
                .as_array()
                .expect("mcp")
                .iter()
                .all(|server| server["missing_tools"]
                    .as_array()
                    .expect("missing")
                    .is_empty()),
            "{body}"
        );
        assert!(!body.to_string().contains("http"), "{body}");
        // Non-strict readiness follows the default variant, as before.
        let (status, _) = get(state, "/ready", None).await;
        assert_eq!(status, StatusCode::OK);
    })
    .await;
}

/// TC-007 / AC-007 (`/ready` half): a variant without a server (disabled for its hosts) does not
/// require that server's granted tools.
#[tokio::test]
async fn env_routing_strict_ready_ignores_servers_a_variant_does_not_declare() {
    crate::mcp_error_taint::guarded(async {
        let empty = Arc::new(crate::tool_catalog::ToolCatalog::build(Vec::new()));
        let (state, _full) = ready_state(empty).await;
        let (status, body) = get(state, "/ready?strict=true", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    })
    .await;
}

/// TC-010 / AC-010: each environment's greeting comes from its own variant's pool.
#[tokio::test]
async fn env_routing_greetings_come_from_the_callers_variant() {
    crate::mcp_error_taint::guarded(async {
        let llm = ScriptedChatCompletions::start();
        let (state, _default, _rt) = two_variants(&llm.base_url, &TOOLS).await;
        state
            .greetings
            .pool(0)
            .expect("default pool")
            .lock()
            .await
            .push("dev 的歡迎詞".into());
        state
            .greetings
            .pool(1)
            .expect("rt pool")
            .lock()
            .await
            .push("rt 的歡迎詞".into());
        let (_, default) = get(state.clone(), "/greeting", None).await;
        assert_eq!(default["greeting"], "dev 的歡迎詞");
        let (_, rt) = get(state, "/greeting", Some(RT_HOST)).await;
        assert_eq!(rt["greeting"], "rt 的歡迎詞");
    })
    .await;
}
