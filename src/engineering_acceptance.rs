//! First engineering slice through the real router, model HTTP adapter and MCP fleet.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::appstate::AppState;
use crate::boot::{start_mcp, BootedMcp};
use crate::config::AppConfig;
use crate::fault_taint::{drive, STARCHARGER_FINANCE, STARTRADE_FINANCE};
use crate::mcp_error_taint::guarded;
use crate::mcp_topology::EnvView;
use crate::runtime::error::RuntimeResult;
use crate::runtime::llm_normalizer::LlmInputNormalizer;
use crate::runtime::schema::NormalizedInput;
use crate::starcharger_engineering::WIRE_TOOLS;
use crate::test_support::{
    message_stream, runtime_app_state_over_catalog, tool_call_stream, CapturingAuditSink,
    FakeMcpHttp, FakeMcpMode, FakeMcpUrlShape, ScriptedChatCompletions,
    ScriptedPermissionsProvider, SHIPPED_TOOLS,
};

const ENGINEERING: &str = "hdrenewables:elecsvc:starcharger:engproj";
const DETAIL: &str = "starcharger_get_site_detail";
const ADVERTISED_DETAIL: &str = "starcharger_eng__starcharger_get_site_detail";
const ASK: &str = "SC0153 目前進度如何";
const FOLLOW_UP: &str = "那它最近的待協助事項跟週報呢？";
const PROGRESS: &str = "外線請電測試中";
const ASSISTANCE: &str = "等待設備交期確認";
const CUTOFF: &str = "2026-12-01";

#[derive(Default)]
struct CountingNormalizer(AtomicUsize);

#[async_trait::async_trait]
impl LlmInputNormalizer for CountingNormalizer {
    async fn normalize(&self, input: NormalizedInput) -> RuntimeResult<NormalizedInput> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(input)
    }
}

fn model_fixture(request: &Value) -> String {
    let messages = request["messages"].as_array().expect("model messages");
    let subject = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let tools = request["tools"].as_array().into_iter().flatten();
    let tool = tools
        .filter_map(|tool| tool["function"]["name"].as_str())
        .find(|&name| name == ADVERTISED_DETAIL || name == "emit_chart");
    let contains_tool_result = messages.iter().any(|message| message["role"] == "tool");
    match tool {
        Some(ADVERTISED_DETAIL) if !contains_tool_result => {
            let site = subject
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .find(|word| word.starts_with("SC") && word.len() == 6);
            match site {
                Some(site) => {
                    tool_call_stream(ADVERTISED_DETAIL, &json!({"site_code": site}).to_string())
                }
                None => message_stream("請指定站點。"),
            }
        }
        Some("emit_chart") if !contains_tool_result => {
            tool_call_stream("emit_chart", r#"{"charts":[]}"#)
        }
        _ => {
            let input = request["messages"].to_string();
            let text = [PROGRESS, ASSISTANCE, CUTOFF]
                .into_iter()
                .filter(|value| input.contains(value))
                .collect::<Vec<_>>()
                .join("，");
            message_stream(&text)
        }
    }
}

struct Fixture {
    state: AppState,
    mcp: BootedMcp,
    operations: FakeMcpHttp,
    engineering: FakeMcpHttp,
    model: ScriptedChatCompletions,
    normalizer: Arc<CountingNormalizer>,
}

impl Fixture {
    async fn start(permissions: &[&str]) -> Self {
        let operations = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &SHIPPED_TOOLS).await;
        let engineering = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &WIRE_TOOLS).await;
        engineering.set_mode(FakeMcpMode::ToolText(
            json!({
                "site_code": "SC0153", "progress": PROGRESS,
                "weekly_report": {"assistance": ASSISTANCE}, "data_as_of": CUTOFF,
            })
            .to_string(),
        ));
        let env = EnvView::from_pairs([
            ("DATACENTER_MCP_URL", operations.url.clone()),
            ("STARCHARGER_ENGINEERING_MCP_URL", engineering.url.clone()),
        ]);
        let manifest = concat!(
            include_str!("../config/config.toml"),
            "\n[mcp.servers.starcharger_eng]\nurl_env = \"STARCHARGER_ENGINEERING_MCP_URL\"\n",
        );
        let config =
            AppConfig::parse(Path::new("config/config.toml"), manifest).expect("pilot manifest");

        let mcp = start_mcp(&config, &env)
            .await
            .expect("both local MCP servers boot");
        assert!(mcp.catalog.lookup(ADVERTISED_DETAIL).is_some());
        let model = ScriptedChatCompletions::start_responding(model_fixture);
        let mut state = runtime_app_state_over_catalog(
            ScriptedPermissionsProvider::documented(123, permissions),
            &model.base_url,
            mcp.fleet.subscribe(),
            Arc::new(CapturingAuditSink::default()),
        )
        .await;
        state.authz = config.authz.expect("authorization");
        state.insight_grants = config.insight_grants;
        let normalizer = Arc::new(CountingNormalizer::default());
        let runtime =
            Arc::get_mut(state.runtime.as_mut().expect("runtime")).expect("owned runtime");
        runtime.llm_normalizer = Some(normalizer.clone());
        Self {
            state,
            mcp,
            operations,
            engineering,
            model,
            normalizer,
        }
    }

    async fn turn(&self, prompt: &str) -> String {
        let (status, text) = drive(
            self.state.clone(),
            "/agent/stream",
            json!({"session_id":"sc0153-pilot","prompt":prompt}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        text
    }
}

#[tokio::test]
async fn station_query_and_follow_up_reach_the_same_engineering_site_on_wire() {
    guarded(async {
        let fixture = Fixture::start(&[ENGINEERING]).await;
        let first = fixture.turn(ASK).await;
        let first_model_calls = fixture.model.requests();
        assert!(first.contains(r#""intent":"engineering""#), "{first}");
        assert!(
            first.contains(PROGRESS) && first.contains(CUTOFF),
            "{first}"
        );
        let follow_up = fixture.turn(FOLLOW_UP).await;
        assert!(
            follow_up.contains(r#""intent":"engineering""#),
            "{follow_up}"
        );
        assert!(
            follow_up.contains(ASSISTANCE) && follow_up.contains(CUTOFF),
            "{follow_up}"
        );
        let calls = fixture.engineering.called_tool_params();
        assert_eq!(calls.len(), 2, "{calls:?}");
        for call in calls {
            assert_eq!(call["name"], DETAIL);
            assert_eq!(call["arguments"]["site_code"], "SC0153");
        }
        assert_eq!(fixture.operations.tool_calls(), 0);
        assert_eq!(fixture.normalizer.0.load(Ordering::SeqCst), 0);
        assert!(fixture.model.requests() > 0);
        println!(
            "SC0153: station MCP=1, model={first_model_calls}; follow-up MCP=1, model={}; operations MCP=0, normalizer=0",
            fixture.model.requests() - first_model_calls
        );
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn non_engineering_roles_are_refused_before_mcp_or_either_model_stage() {
    guarded(async {
        for permission in [
            STARCHARGER_FINANCE,
            "hdrenewables:elecsvc:starcharger:opperf",
            "hdrenewables:elecsvc:starcharger",
            STARTRADE_FINANCE,
            "hdrenewables:elecsvc:startrade-power:engproj",
        ] {
            let fixture = Fixture::start(&[permission]).await;
            for prompt in [ASK, "請整理星舟工程進度報告"] {
                let text = fixture.turn(prompt).await;
                assert!(text.contains("authz.insufficient"), "{permission}: {text}");
                assert!(text.contains("工程專案"), "{text}");
            }
            let (status, text) = drive(
                fixture.state.clone(),
                "/v1/chat/completions",
                json!({"model":"test/model","messages":[{"role":"user","content":ASK}]}),
            ).await;
            assert_eq!(status, StatusCode::OK);
            assert!(text.contains("authz.insufficient"), "{permission}: {text}");
            assert_eq!(fixture.engineering.tool_calls(), 0, "{permission}");
            assert_eq!(fixture.operations.tool_calls(), 0, "{permission}");
            assert_eq!(fixture.model.requests(), 0, "{permission}");
            assert_eq!(
                fixture.normalizer.0.load(Ordering::SeqCst),
                0,
                "{permission}"
            );
            println!("{permission}: 3 refusals; engineering MCP=0, operations MCP=0, model=0, normalizer=0");
            fixture.mcp.fleet.shutdown().await;
        }
    })
    .await;
}

#[tokio::test]
async fn revoked_permission_blocks_same_session_follow_up_without_replay() {
    guarded(async {
        let mut fixture = Fixture::start(&[ENGINEERING]).await;
        let first = fixture.turn(ASK).await;
        assert!(first.contains(PROGRESS), "{first}");
        let model_before = fixture.model.requests();
        let tool_before = fixture.engineering.tool_calls();
        assert_eq!(tool_before, 1);
        fixture.state.permissions_provider =
            ScriptedPermissionsProvider::documented(123, &[STARCHARGER_FINANCE]);

        let text = fixture.turn(FOLLOW_UP).await;
        assert!(text.contains("authz.insufficient"), "{text}");
        assert!(
            !text.contains("SC0153") && !text.contains(ASSISTANCE),
            "{text}"
        );
        assert_eq!(fixture.model.requests(), model_before);
        assert_eq!(fixture.engineering.tool_calls(), tool_before);
        assert_eq!(fixture.operations.tool_calls(), 0);
        assert_eq!(fixture.normalizer.0.load(Ordering::SeqCst), 0);
        println!(
            "SC0153 after revocation: engineering MCP=0, operations MCP=0, model=0, normalizer=0"
        );
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn startrade_routes_refuse_an_explicit_starcharger_station_without_dispatch() {
    guarded(async {
        let fixture = Fixture::start(&["hdrenewables:elecsvc:startrade-power:engproj"]).await;
        for uri in ["/ss-chat/stream", "/ss-report"] {
            let (status, text) = drive(fixture.state.clone(), uri, json!({"prompt": ASK})).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {text}");
            assert!(text.contains("authz.insufficient"), "{uri}: {text}");
        }
        assert_eq!(fixture.engineering.tool_calls(), 0);
        assert_eq!(fixture.operations.tool_calls(), 0);
        assert_eq!(fixture.model.requests(), 0);
        assert_eq!(fixture.normalizer.0.load(Ordering::SeqCst), 0);
        println!("Startrade endpoints: 2 refusals; engineering MCP=0, operations MCP=0, model=0, normalizer=0");
        fixture.mcp.fleet.shutdown().await;
    }).await;
}
