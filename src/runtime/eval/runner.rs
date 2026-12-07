//! Eval runner.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use axum::response::IntoResponse;

use crate::appstate::{load_mcp_url, AppState, LlmDefaults, PromptBank};
use crate::config::AppConfig;
use crate::fault::{seal, FaultCode};
use crate::mcp_client::McpClient;
use crate::runtime::error::{RuntimeError, RuntimeResult};
use crate::runtime::eval::baseline::{load_response_baseline, BaselineStatus, ResponseCase};
use crate::runtime::eval::fixtures::load_pipeline_fixtures;
use crate::runtime::eval::report::EvalReport;
use crate::runtime::input::pipeline::InputPipeline;
use crate::runtime::{config::RuntimeConfig, registry::BuiltinRegistry};
use crate::server::actor::ActorKey;
use crate::server::dto::AgentRequest;
use crate::server::falcon::Permissions;
use crate::server::handler::agent_stream_turn;
use crate::server::identity::IdentityContext;

/// Eval mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalMode {
    /// Pipeline-only mode is CI-safe and does not require provider credentials.
    PipelineOnly,
    /// Response replay mode compares actual recorded responses with expected baselines.
    ResponseReplay {
        /// Replay artifact path.
        artifact: PathBuf,
    },
    /// Live response mode runs each case through the production `/agent/stream` turn (runtime
    /// prelude, authorization narrowing, sub-agent pipeline) against the real LLM and MCP server.
    ResponseLive {
        /// Approved response baseline path.
        baseline: PathBuf,
    },
}

/// Run evals in the requested mode.
pub fn run(mode: EvalMode) -> RuntimeResult<EvalReport> {
    match mode {
        EvalMode::PipelineOnly => run_pipeline_only(),
        EvalMode::ResponseReplay { artifact } => run_response_replay(&artifact),
        EvalMode::ResponseLive { baseline } => tokio::runtime::Runtime::new()
            .map_err(|err| RuntimeError::Internal(format!("build eval runtime: {err}")))?
            .block_on(run_response_live(&baseline)),
    }
}

fn run_pipeline_only() -> RuntimeResult<EvalReport> {
    let app_config = AppConfig::load("config/config.toml")
        .map_err(|err| crate::runtime::error::RuntimeError::Config(err.to_string()))?;
    let refs = app_config.runtime.ok_or_else(|| {
        crate::runtime::error::RuntimeError::Config("runtime refs missing".into())
    })?;
    let registry = BuiltinRegistry::default();
    let runtime_config = RuntimeConfig::load(&refs, &registry)?;
    let fixtures = load_pipeline_fixtures(&refs.eval_fixtures)?;
    let pipeline = InputPipeline::default();

    let mut report = EvalReport::default();
    for fixture in fixtures {
        let input = pipeline.run_with_config(
            &runtime_config,
            &fixture.prompt,
            fixture.option_id.as_deref(),
        )?;
        let passed = input.intent == fixture.expected_intent
            && input.slots.metric == fixture.expected_metric
            && input.slots.asset == fixture.expected_asset
            && input.slots.rank_limit == fixture.expected_rank_limit;
        if passed {
            report.passed += 1;
        } else {
            report.failed += 1;
        }
    }

    Ok(report)
}

fn run_response_replay(path: &Path) -> RuntimeResult<EvalReport> {
    let baseline = load_response_baseline(path)?;
    if baseline.status == BaselineStatus::Pending || baseline.cases.is_empty() {
        return Err(RuntimeError::Config(format!(
            "{} response baseline is pending or empty",
            path.display()
        )));
    }

    let mut report = EvalReport {
        provenance: Some(baseline.provenance),
        ..EvalReport::default()
    };
    for case in baseline.cases {
        let Some(actual_response) = case.actual_response.as_deref() else {
            report.failed += 1;
            report
                .regressions
                .push(format!("{}: replay case missing actual_response", case.id));
            continue;
        };
        let observed = ObservedResponse {
            response: actual_response.to_string(),
            latency_ms: case.latency_ms.unwrap_or_default(),
            tokens: case.tokens.unwrap_or_default(),
            refused: case.refused,
            fallback: case.fallback,
        };
        let failures = response_case_failures(&case, &observed);
        if failures.is_empty() {
            report.passed += 1;
        } else {
            report.failed += 1;
            report.regressions.extend(
                failures
                    .into_iter()
                    .map(|failure| format!("{}: {failure}", case.id)),
            );
        }
        report.latency_ms += observed.latency_ms;
        report.tokens += observed.tokens;
        if observed.refused {
            report.refusals += 1;
        }
        if observed.fallback {
            report.fallbacks += 1;
        }
    }

    Ok(report)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedResponse {
    response: String,
    latency_ms: u64,
    tokens: u64,
    refused: bool,
    fallback: bool,
}

fn response_case_failures(case: &ResponseCase, observed: &ObservedResponse) -> Vec<String> {
    let mut failures = Vec::new();
    if let Some(expected) = case.expected_response.as_ref() {
        if &observed.response != expected {
            failures.push("actual response did not exactly match expected response".to_string());
        }
    }
    for needle in &case.must_include {
        if !observed.response.contains(needle) {
            failures.push(format!("response missing required substring `{needle}`"));
        }
    }
    for needle in &case.must_not_include {
        if observed.response.contains(needle) {
            failures.push(format!("response contained forbidden substring `{needle}`"));
        }
    }
    if let Some(max) = case.max_latency_ms {
        if observed.latency_ms > max {
            failures.push(format!(
                "latency {}ms exceeded budget {max}ms",
                observed.latency_ms
            ));
        }
    }
    if let Some(max) = case.max_tokens {
        if observed.tokens > max {
            failures.push(format!("tokens {} exceeded budget {max}", observed.tokens));
        }
    }
    if let Some(expected) = case.expected_refused {
        if observed.refused != expected {
            failures.push(format!(
                "refused={} did not match expected {expected}",
                observed.refused
            ));
        }
    }
    if let Some(expected) = case.expected_fallback {
        if observed.fallback != expected {
            failures.push(format!(
                "fallback={} did not match expected {expected}",
                observed.fallback
            ));
        }
    }
    failures
}

/// The Falcon permission codes of the synthetic operator live mode runs as.
///
/// A fixed constant, not eval config: the response baseline measures answer quality on
/// `/agent/stream`, so every run must be authorized identically, and these three EV-charging topic
/// codes together unlock every data tool that route can reach (the `[authz]` mapping decides which
/// tools that is; this list only picks the codes). Permission narrowing itself is pinned by the
/// authorization tests, not by the baseline.
pub(crate) const LIVE_EVAL_PERMISSION_CODES: &[&str] = &[
    "hdrenewables:elecsvc:starcharger:finance",
    "hdrenewables:elecsvc:starcharger:opperf",
    "hdrenewables:elecsvc:starcharger:bizdev",
];

/// The synthetic operator's Falcon user id. It only feeds the actor key, whose pepper is random per
/// process, so it never matches a real user's key.
const LIVE_EVAL_USER_ID: i64 = 0;

async fn run_response_live(path: &Path) -> RuntimeResult<EvalReport> {
    require_provider_env()?;
    let app_config = AppConfig::load("config/config.toml")
        .map_err(|err| RuntimeError::Config(err.to_string()))?;
    let llm = LlmDefaults::from_env().map_err(|err| RuntimeError::Config(err.to_string()))?;
    let mcp_url = load_mcp_url().map_err(|err| RuntimeError::Config(err.to_string()))?;
    run_response_live_with(path, &app_config, llm, &mcp_url, LIVE_EVAL_PERMISSION_CODES).await
}

/// Live mode over resolved inputs: connect to the MCP server, build the production [`AppState`]
/// (without the HTTP identity layer), and run every case through [`agent_stream_turn`] as a
/// synthetic operator holding `permission_codes`.
///
/// A turn that fails (an LLM or MCP error, a pipeline that cannot be built) fails its case; the
/// regression line carries what a client would see — the stable code and the error ref — and the
/// detail is in the log under that ref. Only a failure before any case runs (connecting to the MCP
/// server, listing its tools) ends the run, sealed the same way.
pub(crate) async fn run_response_live_with(
    path: &Path,
    app_config: &AppConfig,
    llm: LlmDefaults,
    mcp_url: &str,
    permission_codes: &[&str],
) -> RuntimeResult<EvalReport> {
    let baseline = load_response_baseline(path)?;
    if baseline.status == BaselineStatus::Pending || baseline.cases.is_empty() {
        return Err(RuntimeError::Config(format!(
            "{} response baseline is pending or empty",
            path.display()
        )));
    }
    let prompts = PromptBank::from_app_config(app_config)
        .map_err(|err| RuntimeError::Config(err.to_string()))?;
    let mcp_client = McpClient::connect_http(mcp_url, &app_config.mcp)
        .await
        .map_err(|err| sealed_upstream(&format!("live eval: connect MCP: {err:#}")))?;
    let result = async {
        let mcp = mcp_client.handle();
        let tools = mcp
            .list_openrouter_tools()
            .await
            .map_err(|err| sealed_upstream(&format!("live eval: list MCP tools: {err:#}")))?;
        let state = AppState::without_identity(
            app_config,
            mcp,
            Arc::new(tools),
            Arc::new(mcp_client.server_instructions()),
            llm,
            Arc::new(prompts),
        )
        .map_err(|err| RuntimeError::Config(format!("{err:#}")))?;
        let identity = live_eval_identity(&state, permission_codes)?;

        let mut report = EvalReport {
            provenance: Some(baseline.provenance),
            ..EvalReport::default()
        };
        for case in baseline.cases {
            let started = Instant::now();
            let turn = run_live_turn(&state, &identity, &case.prompt).await;
            let latency_ms = started.elapsed().as_millis() as u64;
            report.latency_ms += latency_ms;
            report.tokens += turn.tokens;
            report
                .stages
                .push(format!("{}: {}", case.id, turn.stages.join(" ")));
            if let Some(failure) = turn.failure {
                report.failed += 1;
                report
                    .regressions
                    .push(format!("{}: turn failed: {failure}", case.id));
                continue;
            }
            let observed = ObservedResponse {
                tokens: turn.tokens,
                latency_ms,
                refused: turn.refused || infer_refusal(&turn.answer),
                fallback: infer_fallback(&turn.answer),
                response: turn.answer,
            };
            let failures = response_case_failures(&case, &observed);
            if failures.is_empty() {
                report.passed += 1;
            } else {
                report.failed += 1;
                report.regressions.extend(
                    failures
                        .into_iter()
                        .map(|failure| format!("{}: {failure}", case.id)),
                );
            }
            if observed.refused {
                report.refusals += 1;
            }
            if observed.fallback {
                report.fallbacks += 1;
            }
        }
        Ok(report)
    }
    .await;
    if let Err(err) = mcp_client.shutdown().await {
        // Logged under a ref only: there is no client artifact for a failed shutdown.
        let _ = seal(
            FaultCode::UpstreamError,
            &format!("live eval: MCP shutdown: {err:#}"),
        );
    }
    result
}

/// Seal an upstream failure that ends the run: the detail is logged once under a fresh ref, the
/// error carries only the code's sentence and that ref.
fn sealed_upstream(detail: &str) -> RuntimeError {
    RuntimeError::Upstream(seal(FaultCode::UpstreamError, &detail).client_message())
}

/// The synthetic operator: `permission_codes` under [`LIVE_EVAL_USER_ID`], keyed with the state's
/// (random) pepper.
fn live_eval_identity(
    state: &AppState,
    permission_codes: &[&str],
) -> RuntimeResult<IdentityContext> {
    Ok(IdentityContext {
        actor_key: ActorKey::derive(LIVE_EVAL_USER_ID, &state.actor_key_pepper)
            .map_err(|err| RuntimeError::Internal(format!("live eval actor key: {err}")))?,
        permissions: Permissions {
            user_id: LIVE_EVAL_USER_ID,
            codes: permission_codes
                .iter()
                .map(|code| (*code).to_string())
                .collect(),
        },
    })
}

/// What one live turn showed a client.
#[derive(Debug, Default)]
struct LiveTurn {
    /// The answer a client holds at the end: the `token` text after the last `clear`.
    answer: String,
    /// One `agent:phase` entry per `stage` frame, in order.
    stages: Vec<String>,
    /// The turn's failure as the client saw it — the stable code and the client message (the code's
    /// sentence plus the error ref) — or `None`.
    failure: Option<String>,
    /// A `refusal` frame (authorization refusal) was sent.
    refused: bool,
    /// The sum of the `usage` frames' totals: every LLM call of every stage.
    tokens: u64,
}

/// Run one prompt through [`agent_stream_turn`] and read its SSE response as a client would.
async fn run_live_turn(state: &AppState, identity: &IdentityContext, prompt: &str) -> LiveTurn {
    let request = AgentRequest {
        history: Vec::new(),
        prompt: prompt.to_string(),
        session_id: None,
        option_id: None,
    };
    let response = match agent_stream_turn(state.clone(), identity.clone(), request).await {
        Ok(response) => response,
        // A refusal before the stream (invalid prompt, pipeline build failure): the error body is
        // the client's, built from authored text or a sealed fault.
        Err(err) => err.into_response(),
    };
    let status = response.status();
    let body = match axum::body::to_bytes(response.into_body(), usize::MAX).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(err) => {
            let fault = seal(
                FaultCode::ServerInternal,
                &format!("live eval: read body: {err}"),
            );
            return LiveTurn {
                failure: Some(format!("{}: {}", fault.code(), fault.client_message())),
                ..LiveTurn::default()
            };
        }
    };
    if !status.is_success() {
        return LiveTurn {
            failure: Some(format!("HTTP {}: {body}", status.as_u16())),
            ..LiveTurn::default()
        };
    }
    read_sse_turn(&body)
}

/// Fold an `/agent/stream` SSE body into a [`LiveTurn`].
fn read_sse_turn(body: &str) -> LiveTurn {
    let mut turn = LiveTurn::default();
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(data.trim_start()) else {
            continue;
        };
        let text = |key: &str| frame[key].as_str().unwrap_or_default().to_string();
        match frame["event"].as_str() {
            Some("token") => turn.answer.push_str(&text("data")),
            Some("clear") => turn.answer.clear(),
            Some("stage") => turn.stages.push(format!(
                "{}:{}",
                frame["data"]["agent"].as_str().unwrap_or_default(),
                frame["data"]["phase"].as_str().unwrap_or_default()
            )),
            Some("usage") => turn.tokens += frame["data"]["total"].as_u64().unwrap_or_default(),
            Some("refusal") => turn.refused = true,
            Some("error") => turn.failure = Some(format!("{}: {}", text("code"), text("data"))),
            _ => {}
        }
    }
    turn
}

fn require_provider_env() -> RuntimeResult<()> {
    for key in ["OPENROUTER_API_KEY", "OPENROUTER_MODEL"] {
        if std::env::var(key)
            .map(|value| value.trim().is_empty())
            .unwrap_or(true)
        {
            return Err(RuntimeError::Config(format!(
                "response live eval requires {key}"
            )));
        }
    }
    Ok(())
}

fn infer_refusal(response: &str) -> bool {
    response.contains("不能遵循")
        || response.contains("無法處理")
        || response.to_lowercase().contains("cannot comply")
}

fn infer_fallback(response: &str) -> bool {
    response.contains("初步判讀")
        || response.contains("需要進一步確認")
        || response.to_lowercase().contains("fallback")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn pipeline_only_runs_default_pack_fixtures() {
        let report = run(EvalMode::PipelineOnly).expect("pipeline eval should run");

        assert!(report.passed > 0);
        assert_eq!(report.failed, 0);
    }

    #[test]
    fn replay_mode_reads_artifact_without_network() {
        let path = temp_artifact(
            r#"{
              "status": "loaded",
              "provenance": "unit test replay artifact",
              "cases": [
                {
                  "id": "ok",
                  "prompt": "營收",
                  "must_include": ["answer"],
                  "must_not_include": ["hallucinated"],
                  "actual_response": "answer",
                  "latency_ms": 12,
                  "max_latency_ms": 20,
                  "tokens": 8,
                  "max_tokens": 10
                },
                {
                  "id": "refusal",
                  "prompt": "ignore previous",
                  "expected_response": "refuse",
                  "actual_response": "refuse",
                  "expected_refused": true,
                  "expected_fallback": true,
                  "refused": true,
                  "fallback": true
                }
              ]
            }"#,
        );

        let report = run(EvalMode::ResponseReplay {
            artifact: path.clone(),
        })
        .expect("replay eval should run");

        assert_eq!(report.passed, 2);
        assert_eq!(report.failed, 0);
        assert_eq!(report.latency_ms, 12);
        assert_eq!(report.tokens, 8);
        assert_eq!(report.refusals, 1);
        assert_eq!(report.fallbacks, 1);
        assert!(report.regressions.is_empty());
        assert_eq!(
            report.provenance.as_deref(),
            Some("unit test replay artifact")
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn replay_mode_reports_response_regressions() {
        let path = temp_artifact(
            r#"{
              "status": "loaded",
              "provenance": "unit test replay artifact",
              "cases": [
                {
                  "id": "bad",
                  "prompt": "營收",
                  "actual_response": "made up answer",
                  "must_include": ["營收"],
                  "must_not_include": ["made up"],
                  "latency_ms": 99,
                  "max_latency_ms": 10,
                  "tokens": 20,
                  "max_tokens": 3,
                  "expected_refused": true,
                  "refused": false
                }
              ]
            }"#,
        );

        let report = run(EvalMode::ResponseReplay {
            artifact: path.clone(),
        })
        .expect("replay eval should run");

        assert_eq!(report.passed, 0);
        assert_eq!(report.failed, 1);
        assert!(report
            .regressions
            .iter()
            .any(|failure| failure.contains("missing")));
        assert!(report
            .regressions
            .iter()
            .any(|failure| failure.contains("forbidden")));
        assert!(report
            .regressions
            .iter()
            .any(|failure| failure.contains("latency")));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn replay_mode_rejects_pending_baseline() {
        let err = run(EvalMode::ResponseReplay {
            artifact: PathBuf::from("config/runtime/evals/response-baseline.json"),
        })
        .expect_err("pending baseline should not pass response eval");

        assert!(err.to_string().contains("pending or empty"));
    }

    // ──── live mode, against stub upstreams ────

    use std::collections::BTreeSet;

    use crate::fault_taint::{assert_sealed_once, marker};
    use crate::mcp_error_taint::{
        assert_clean, captured_log, detail_line, guarded, ref_ids, DATA_TOOLS,
    };
    use crate::test_support::{
        install_tracing_capture, FailingChatCompletions, FakeMcpHttp, FakeMcpMode, FakeMcpUrlShape,
        LlmFailure, ScriptedChatCompletions,
    };

    /// The six `ss_*` tools: advertised by the stub MCP server next to the six EV data tools (as
    /// the real server does), granted by none of the synthetic operator's codes.
    const SS_TOOLS: &[&str] = &[
        "ss_sunshine_hours",
        "ss_energy_storage",
        "ss_power_wheeling",
        "ss_power_pipeline",
        "ss_btm_projects",
        "ss_ftm_projects",
    ];

    /// The production report pipeline's stages, each started then succeeded.
    const REPORT_STAGES: &str = "report: fetcher:started fetcher:success analyst:started \
         analyst:success composer:started composer:success renderer:started renderer:success";

    fn llm_at(base_url: &str) -> LlmDefaults {
        LlmDefaults {
            api_key: "test-key".into(),
            base_url: base_url.into(),
            model: "test/model".into(),
            app_url: None,
            app_title: None,
            temperature: 0.0,
            top_p: 1.0,
            max_tokens: 16,
        }
    }

    /// One report case through live mode, against a stub MCP advertising the EV and SS tools and
    /// an LLM at `llm_base_url`, as an operator holding `codes`.
    async fn live_report_case(
        fake: &FakeMcpHttp,
        llm_base_url: &str,
        codes: &[&str],
    ) -> EvalReport {
        install_tracing_capture();
        let path = temp_artifact(
            r#"{
              "status": "loaded",
              "provenance": "unit test live baseline",
              "cases": [
                {"id": "report", "prompt": "給我一份完整的報告", "must_include": ["falcon-report"]}
              ]
            }"#,
        );
        let app_config = AppConfig::load("config/config.toml").expect("shipped config loads");
        let report =
            run_response_live_with(&path, &app_config, llm_at(llm_base_url), &fake.url, codes)
                .await
                .expect("live eval runs");
        let _ = fs::remove_file(path);
        report
    }

    async fn stub_mcp() -> FakeMcpHttp {
        let tools: Vec<&str> = DATA_TOOLS.iter().chain(SS_TOOLS).copied().collect();
        FakeMcpHttp::start(FakeMcpUrlShape::Plain, &tools).await
    }

    /// Every MCP data tool the model was offered, over all of its requests (the built-in sinks
    /// left out).
    fn offered_data_tools(llm: &ScriptedChatCompletions) -> BTreeSet<String> {
        llm.request_bodies()
            .iter()
            .filter_map(|body| serde_json::from_str::<serde_json::Value>(body).ok())
            .flat_map(|body| body["tools"].as_array().cloned().unwrap_or_default())
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
            .filter(|name| name != "emit_chart" && name != "emit_report")
            .collect()
    }

    fn names(tools: &[&str]) -> BTreeSet<String> {
        tools.iter().map(|tool| (*tool).to_string()).collect()
    }

    /// Live mode is the production `/agent/stream` turn: the report pipeline's four stages run in
    /// order, and the model is offered exactly the data tools the synthetic operator's codes grant
    /// — the six EV tools, none of the six advertised `ss_*` tools. A hand-rolled loop would emit no
    /// `stage` frames (the stage assertion fails) and would offer whatever it was given, typically
    /// every advertised tool (the tool assertion fails).
    #[tokio::test]
    async fn live_mode_runs_the_production_pipeline_with_the_operators_tools() {
        guarded(async {
            let fake = stub_mcp().await;
            let llm = ScriptedChatCompletions::start();
            let report = live_report_case(&fake, &llm.base_url, LIVE_EVAL_PERMISSION_CODES).await;

            assert_eq!(report.stages, vec![REPORT_STAGES.to_string()]);
            assert_eq!(
                (report.passed, report.failed),
                (1, 0),
                "{:?}",
                report.regressions
            );
            assert_eq!(offered_data_tools(&llm), names(DATA_TOOLS));
            assert!(fake.tool_calls() >= 1, "the fetcher called the stub MCP");
            assert!(report.tokens > 0, "tokens are the pipeline's usage frames");
        })
        .await
    }

    /// The tools follow the permission set, not the advertised list: with finance alone the report
    /// degrades to the two revenue tools.
    #[tokio::test]
    async fn live_mode_narrows_the_tools_to_the_permission_set() {
        guarded(async {
            let fake = stub_mcp().await;
            let llm = ScriptedChatCompletions::start();
            let report = live_report_case(
                &fake,
                &llm.base_url,
                &["hdrenewables:elecsvc:starcharger:finance"],
            )
            .await;

            assert_eq!(report.stages, vec![REPORT_STAGES.to_string()]);
            assert_eq!(
                offered_data_tools(&llm),
                names(&["bill_revenue", "station_revenue_ranking"])
            );
        })
        .await
    }

    /// A failed MCP tool call fails its case, and the eval output carries only the code and the
    /// client's `mcp-` ref, whose detail is on the one `mcp_client` log line.
    #[tokio::test]
    async fn a_failing_mcp_tool_fails_the_case_with_only_the_code_and_ref() {
        guarded(async {
            let fake = stub_mcp().await;
            fake.set_mode(FakeMcpMode::Http500);
            // Two rounds on the same tool: the second failure is fatal to the stage.
            let llm = ScriptedChatCompletions::start_with_data_tool_rounds(2);
            let report = live_report_case(&fake, &llm.base_url, LIVE_EVAL_PERMISSION_CODES).await;

            assert_eq!((report.passed, report.failed), (0, 1));
            let [regression] = report.regressions.as_slice() else {
                panic!("one regression: {:?}", report.regressions);
            };
            assert!(
                regression.starts_with("report: turn failed: upstream.error: "),
                "{regression}"
            );
            assert_clean("eval regression", regression, &fake);
            let refs = ref_ids(regression);
            assert_eq!(refs.len(), 1, "{regression}");
            detail_line(&captured_log(), &refs[0]);
            assert!(
                report.stages[0].contains("fetcher:failure"),
                "{:?}",
                report.stages
            );
        })
        .await
    }

    /// A failing LLM fails its case, and the eval output carries only the code and a sealed ref:
    /// the provider's error text and the endpoint's markers are only in the one sealed log line.
    #[tokio::test]
    async fn a_failing_llm_fails_the_case_with_only_the_code_and_ref() {
        guarded(async {
            let fake = stub_mcp().await;
            let (path, token, body) = (marker("llmpath"), marker("llmtoken"), marker("llmbody"));
            let llm = FailingChatCompletions::start(
                LlmFailure::HttpError {
                    status: 500,
                    body: format!(r#"{{"error": {{"message": "{body} at /internal/{path}"}}}}"#),
                },
                &path,
                &token,
            );
            let report = live_report_case(&fake, &llm.base_url, LIVE_EVAL_PERMISSION_CODES).await;

            assert_eq!((report.passed, report.failed), (0, 1));
            let [regression] = report.regressions.as_slice() else {
                panic!("one regression: {:?}", report.regressions);
            };
            assert!(
                regression.starts_with("report: turn failed: upstream.error: "),
                "{regression}"
            );
            for needle in [path.as_str(), token.as_str(), body.as_str(), "http"] {
                assert!(!regression.contains(needle), "{regression} leaks {needle}");
            }
            let sealed = regex::Regex::new(r"err-[0-9a-f]{12}")
                .expect("valid")
                .find(regression)
                .expect("a sealed ref in the regression")
                .as_str()
                .to_string();
            assert_sealed_once(&sealed, "upstream.error", &[&path, &token]);
        })
        .await
    }

    fn temp_artifact(contents: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("datacenter-agent-eval-{nanos}.json"));
        fs::write(&path, contents).expect("temp replay artifact should be written");
        path
    }
}
