//! First engineering slice through the real router, model HTTP adapter and MCP fleet.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tower::ServiceExt;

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

#[tokio::test]
async fn engineering_greeting_advertises_the_grant_before_the_shared_summary_is_ready() {
    guarded(async {
        let ops = "hdrenewables:elecsvc:starcharger:opperf";
        let bizdev = "hdrenewables:elecsvc:starcharger:bizdev";
        for (permissions, expected_status) in [
            (
                vec![STARCHARGER_FINANCE, ops, bizdev, ENGINEERING],
                StatusCode::OK,
            ),
            (
                vec![STARCHARGER_FINANCE, ops, bizdev],
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let fixture = Fixture::start(&permissions).await;
            let request = axum::http::Request::builder()
                .uri("/greeting")
                .header(
                    "authorization",
                    format!("Bearer {}", fixture.state.auth_token),
                )
                .header("x-falcon-authorization", "Bearer delegated-local-token")
                .body(axum::body::Body::empty())
                .unwrap();
            let response = crate::server::route::build_router(fixture.state.clone())
                .oneshot(request)
                .await
                .unwrap();
            assert_eq!(response.status(), expected_status);
            if expected_status == StatusCode::OK {
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["scope"], "neutral");
                assert!(body["capabilities"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("engineering")));
            }
            fixture.mcp.fleet.shutdown().await;
        }
    })
    .await;
}

#[tokio::test]
async fn engineering_suggestion_routes_the_prd_text_to_engineering() {
    guarded(async {
        let fixture = Fixture::start(&[ENGINEERING]).await;
        let (status, sse) = drive(
            fixture.state.clone(),
            "/agent/stream",
            json!({
                "session_id":"engineering-suggestion",
                "option_id":"eng-online",
                "prompt":"目前有哪些站點預計近期上線、或已進入外線請電與驗收測試階段？各站型的平均建置週期超標多少天？"
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{sse}");
        assert!(sse.contains(r#""intent":"engineering""#), "{sse}");
        assert!(!sse.contains("authz.insufficient"), "{sse}");
        fixture.mcp.fleet.shutdown().await;
    }).await;
}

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
        Self::with_model(permissions, model_fixture).await
    }

    async fn with_model(
        permissions: &[&str],
        model: impl Fn(&Value) -> String + Send + 'static,
    ) -> Self {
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
        let model = ScriptedChatCompletions::start_responding(model);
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

const PERIODS: &str = "starcharger_get_dashboard_periods";
const DASHBOARD: &str = "starcharger_get_engineering_dashboard";
const SITES: &str = "starcharger_search_sites";
const WEEKLY: &str = "starcharger_search_weekly_reports";
const SURVEY: &str = "starcharger_search_survey_cases";
const COMPARE: &str = "starcharger_compare_snapshots";
const NEWER: &str = "2026-12-07";
const WARNING: &str = "有 2 個站點未填分類";
const SPACED_YEAR: &str = "請查星舟工程看板 2024 年六類上線站數。";
const ACTUAL_CUTOFF: &str = "2026-11-04";
const ANNUAL_CUTOFF: &str = "2026-11-29";
const FORECAST_CODE: &str = "no_same_cutoff_data";
const FORECAST_REASON: &str = "無同截止日資料";
const REPEAT_SITES: &str = "請查星舟工程站點，先依狀態分組再列一筆樣本。";

struct Question {
    prompt: &'static str,
    tool: &'static str,
    model_args: Value,
    wire_args: Value,
    result: Value,
    answer: &'static str,
}

fn question_set() -> Vec<Question> {
    vec![
        Question {
            prompt: "星舟工程最早可以查哪一天？",
            tool: PERIODS,
            model_args: json!({}),
            wire_args: json!({}),
            result: json!({"earliest_snapshot": "2026-05-04", "default_period": "前一週"}),
            answer: "最早快照日為 2026-05-04",
        },
        Question {
            prompt: "請整理目前星舟工程整體進度重點",
            tool: DASHBOARD,
            model_args: json!({"year":2099, "month":1, "quarter":1, "week":1, "as_of_date":"2099-01-01"}),
            wire_args: json!({}),
            result: json!({"source":{"data_as_of":ACTUAL_CUTOFF,"snapshot_data_cutoff_date":CUTOFF,
                "year_snapshot_data_cutoff_date":ANNUAL_CUTOFF,"warnings":[WARNING]},
                "online_count":12,"average_days":null,
                "blocks":{"online_stations_chart":{"forecast_unavailable_reason":FORECAST_CODE}},
                "field_notes":{"forecast_unavailable_reason":"no_same_cutoff_data 表示無同截止日資料"}}),
            answer: "已上線 12 站，平均建置週期尚無資料",
        },
        Question {
            prompt: "星舟工程延遲案件按原因分組",
            tool: SITES,
            model_args: json!({"group_by":"delay_reason","as_of_date":"2099-01-01"}),
            wire_args: json!({"group_by":"delay_reason"}),
            result: json!({"source":{"data_as_of":CUTOFF},"total":7,"returned_count":2,"truncated":true,
                "items":[{"reason":"請電","count":4},{"reason":"交期","count":3}]}),
            answer: "延遲原因包含請電 4 站及交期 3 站",
        },
        Question {
            prompt: ASK,
            tool: DETAIL,
            model_args: json!({"site_code":"SC0153","as_of_date":"2099-01-01"}),
            wire_args: json!({"site_code":"SC0153"}),
            result: json!({"source":{"data_as_of":CUTOFF},"site_code":"SC0153","progress":PROGRESS}),
            answer: PROGRESS,
        },
        Question {
            prompt: "查星舟工程最近一週含請電的內部待協助週報",
            tool: WEEKLY,
            model_args: json!({"keyword":"請電","section":"internal_assistance","start_date":"2026-11-30"}),
            wire_args: json!({"keyword":"請電","section":"internal_assistance","start_date":"2026-11-30"}),
            result: json!({"source":{"data_as_of":CUTOFF},"total":1,"items":[{"assistance":ASSISTANCE}]}),
            answer: ASSISTANCE,
        },
        Question {
            prompt: "星舟工程初勘按工程負責人分組",
            tool: SURVEY,
            model_args: json!({"group_by":"engineering","as_of_date":"2099-01-01"}),
            wire_args: json!({"group_by":"engineering"}),
            result: json!({"source":{"data_as_of":CUTOFF},"total":3,"items":[{"stage":"A3","price_per_kw":1200}]}),
            answer: "初勘共 3 案，A3 樣本每 kW 單價 1200",
        },
        Question {
            prompt: "比較星舟工程 2026-11-24 與 2026-12-01 的快照異動",
            tool: COMPARE,
            model_args: json!({"from_date":"2026-11-24","to_date":CUTOFF}),
            wire_args: json!({"from_date":"2026-11-24","to_date":CUTOFF}),
            result: json!({"source":{"data_as_of":ACTUAL_CUTOFF},"from_data_as_of":"2026-11-24","to_data_as_of":CUTOFF,
                "change_counts":{"newly_delayed":2}}),
            answer: "新增延遲 2 站",
        },
    ]
}

fn phase_two_model(request: &Value) -> String {
    let messages = request["messages"].as_array().expect("model messages");
    let subject = messages
        .iter()
        .filter(|msg| msg["role"] == "user")
        .filter_map(|msg| msg["content"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let tool_result = messages.iter().find(|msg| msg["role"] == "tool");
    let tool_names = request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect::<Vec<_>>();
    if tool_names.contains(&"emit_chart") && tool_result.is_none() {
        return tool_call_stream("emit_chart", r#"{"charts":[]}"#);
    }
    if tool_result.is_none() {
        let selected = if subject.contains("最新") && subject.contains("SC0153") {
            Some((
                DETAIL,
                json!({"site_code":"SC0153","as_of_date":"2099-01-01"}),
            ))
        } else if subject.contains("最新") && subject.contains("看板") {
            Some((PERIODS, json!({})))
        } else if subject.contains(SPACED_YEAR) {
            Some((
                DASHBOARD,
                json!({"year":2024,"blocks":["online_stations_chart"]}),
            ))
        } else if subject.contains(REPEAT_SITES) {
            Some((SITES, json!({"group_by":"status"})))
        } else {
            question_set()
                .into_iter()
                .find(|case| subject.contains(case.prompt))
                .map(|case| (case.tool, case.model_args))
        };
        if let Some((tool, args)) = selected {
            let advertised = format!("starcharger_eng__{tool}");
            if tool_names.contains(&advertised.as_str()) {
                return tool_call_stream(&advertised, &args.to_string());
            }
        }
    }
    if subject.contains(REPEAT_SITES)
        && tool_names.contains(&"starcharger_eng__starcharger_search_sites")
        && messages.iter().filter(|msg| msg["role"] == "tool").count() == 1
    {
        return tool_call_stream(
            "starcharger_eng__starcharger_search_sites",
            r#"{"limit":1}"#,
        );
    }
    if tool_result.is_some()
        && subject.contains("最新")
        && subject.contains("看板")
        && tool_names.contains(&"starcharger_eng__starcharger_get_engineering_dashboard")
    {
        let results: Vec<&Value> = messages
            .iter()
            .filter(|msg| msg["role"] == "tool")
            .collect();
        if results.len() == 1 {
            let content: Value = serde_json::from_str(results[0]["content"].as_str().unwrap_or(""))
                .unwrap_or(Value::Null);
            if let Some(week) = content["latest_week"].as_str() {
                return tool_call_stream(
                    "starcharger_eng__starcharger_get_engineering_dashboard",
                    &json!({"week":week}).to_string(),
                );
            }
        }
    }
    // The fake model deliberately omits source metadata from prose; the runtime must carry it.
    let transcript = request["messages"].to_string();
    for text in ["驗收已完成", "已上線 17 站"]
        .into_iter()
        .chain(question_set().into_iter().map(|case| case.answer))
    {
        if transcript.contains(text) {
            return message_stream(text);
        }
    }
    message_stream("已查詢工程資料")
}

async fn phase_two_fixture() -> Fixture {
    let fixture = Fixture::with_model(&[ENGINEERING], phase_two_model).await;
    fixture.engineering.respond_to_tools(|params| {
        let tool = params["name"].as_str().expect("wire tool name");
        let args = &params["arguments"];
        let content = match tool {
            PERIODS => json!({"earliest_snapshot":"2026-05-04","default_period":"前一週",
                "latest_week":"2026-W49","source":{"data_as_of":CUTOFF},"answer":"最早快照日為 2026-05-04"}),
            DASHBOARD if args["week"] == "2026-W49" =>
                json!({"online_count":17,"source":{"data_as_of":NEWER},"answer":"已上線 17 站"}),
            DETAIL if args["as_of_date"] == NEWER => json!({"site_code":"SC0153",
                "source":{"data_as_of":NEWER},"progress":"驗收已完成"}),
            _ => {
                let case = question_set().into_iter().find(|case| case.tool == tool).expect("fixture for tool");
                let mut body = case.result;
                body["answer"] = json!(case.answer);
                if tool == DETAIL { body["source"]["newer_data_as_of"] = json!(NEWER); }
                body
            }
        };
        if tool == DASHBOARD {
            json!({"structuredContent":content})
        } else {
            json!({"content":[{"type":"text","text":content.to_string()}]})
        }
    });
    fixture
}

fn terminal_answer(sse: &str) -> String {
    let mut answer = String::new();
    for line in sse.lines().filter_map(|line| line.strip_prefix("data: ")) {
        let frame: Value = serde_json::from_str(line).expect("JSON SSE frame");
        match frame["event"].as_str() {
            Some("clear") => answer.clear(),
            Some("token") => answer.push_str(frame["data"].as_str().expect("token text")),
            _ => {}
        }
    }
    answer
}

#[tokio::test]
async fn phase_two_seven_questions_use_expected_tools_arguments_and_source_reminders() {
    guarded(async {
        let fixture = phase_two_fixture().await;
        for case in question_set() {
            let before = fixture.engineering.tool_calls();
            let text = terminal_answer(&fixture.turn(case.prompt).await);
            let calls = fixture.engineering.called_tool_params();
            assert_eq!(calls.len(), before + 1, "{}: {text}", case.prompt);
            assert_eq!(calls[before]["name"], case.tool);
            assert_eq!(calls[before]["arguments"], case.wire_args, "{}", case.tool);
            assert!(text.contains(case.answer), "{}: {text}", case.tool);
            assert!(text.contains("資料截止日"), "{}: {text}", case.tool);
            match case.tool {
                DASHBOARD => {
                    assert!(text.contains(WARNING), "{text}");
                    assert!(text.contains("預估未提供：無同截止日資料"), "{text}");
                    assert!(!text.contains(FORECAST_CODE), "{text}");
                    assert!(!text.contains("2099"), "{text}");
                }
                SITES => {
                    assert!(
                        text.contains("共 7 筆") && text.contains("尚有 5 筆未列"),
                        "{text}"
                    );
                }
                _ => {}
            }
            println!("{} args={}", case.tool, calls[before]["arguments"]);
        }
        assert_eq!(fixture.operations.tool_calls(), 0);
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn phase_two_year_with_whitespace_is_kept_on_the_wire() {
    guarded(async {
        let fixture = phase_two_fixture().await;
        fixture.turn(SPACED_YEAR).await;
        let calls = fixture.engineering.called_tool_params();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["name"], DASHBOARD);
        assert_eq!(
            calls[0]["arguments"],
            json!({"year":2024,"blocks":["online_stations_chart"]})
        );
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn phase_two_forecast_reason_is_localized_before_the_model_sees_it() {
    guarded(async {
        let fixture = phase_two_fixture().await;
        let answer = terminal_answer(&fixture.turn(SPACED_YEAR).await);
        let requests = fixture.model.request_bodies();
        assert!(requests
            .iter()
            .any(|request| request.contains(FORECAST_REASON)));
        assert!(requests
            .iter()
            .all(|request| !request.contains(FORECAST_CODE)));
        assert!(answer.contains("預估未提供：無同截止日資料"), "{answer}");
        assert!(!answer.contains(FORECAST_CODE), "{answer}");
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn phase_two_dashboard_and_comparison_name_each_cutoff() {
    guarded(async {
        let fixture = phase_two_fixture().await;
        let dashboard = terminal_answer(&fixture.turn(SPACED_YEAR).await);
        let compare = question_set()
            .into_iter()
            .find(|case| case.tool == COMPARE)
            .unwrap();
        let comparison = terminal_answer(&fixture.turn(compare.prompt).await);
        for (answer, expected) in [
            (&dashboard, format!("**實績資料截止日：** {ACTUAL_CUTOFF}")),
            (&dashboard, format!("**本期快照資料截止日：** {CUTOFF}")),
            (
                &dashboard,
                format!("**年度指標資料截止日：** {ANNUAL_CUTOFF}"),
            ),
            (&comparison, "**起點快照資料截止日：** 2026-11-24".into()),
            (&comparison, format!("**迄點快照資料截止日：** {CUTOFF}")),
            (
                &comparison,
                format!("**實際上線資料截止日：** {ACTUAL_CUTOFF}"),
            ),
        ] {
            assert!(
                answer.contains(&expected),
                "missing {expected:?} from {answer}"
            );
            assert!(!answer.contains("**資料截止日：**"), "{answer}");
        }
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn phase_two_repeated_tool_keeps_the_first_sources_reminders() {
    guarded(async {
        let fixture = phase_two_fixture().await;
        fixture.engineering.respond_to_tools(|params| {
            let body = if params["arguments"]["group_by"] == "status" {
                json!({"source":{"data_as_of":"2026-11-29","warnings":[WARNING]},
                    "total":9,"returned":2,"truncated":true,
                    "groups":[{"count":2},{"count":1}],"group_by":"status"})
            } else {
                json!({"source":{"data_as_of":CUTOFF},"total":1,"returned":1,"truncated":false,"items":[{}]})
            };
            json!({"structuredContent":body})
        });
        let answer = terminal_answer(&fixture.turn(REPEAT_SITES).await);
        assert_eq!(fixture.engineering.tool_calls(),2);
        assert!(answer.contains(WARNING), "{answer}");
        assert!(answer.contains("2026-11-29") && answer.contains(CUTOFF), "{answer}");
        assert!(answer.contains("共 9 筆，未列筆數無法從來源確認"), "{answer}");
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn phase_two_latest_station_reads_newer_snapshot_once_and_shows_only_actual_cutoff() {
    guarded(async {
        let fixture = phase_two_fixture().await;
        let text = terminal_answer(&fixture.turn("SC0153 最新進度如何？").await);
        let calls = fixture.engineering.called_tool_params();
        assert_eq!(calls.len(), 2, "{calls:?}: {text}");
        assert_eq!(calls[0]["name"], DETAIL);
        assert_eq!(calls[0]["arguments"], json!({"site_code":"SC0153"}));
        assert_eq!(calls[1]["name"], DETAIL);
        assert_eq!(
            calls[1]["arguments"],
            json!({"site_code":"SC0153","as_of_date":NEWER})
        );
        assert!(
            text.contains("驗收已完成") && text.contains(NEWER),
            "{text}"
        );
        assert!(!text.contains(CUTOFF) && !text.contains(PROGRESS), "{text}");
        println!(
            "最新站點 wire: {} -> {}",
            calls[0]["arguments"], calls[1]["arguments"]
        );
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn phase_two_latest_station_does_not_accept_a_stale_snapshot_as_latest() {
    guarded(async {
        for execution_error in [false, true] {
            let fixture = phase_two_fixture().await;
            fixture.engineering.respond_to_tools(move |params| {
                let is_error = execution_error && params["arguments"]["as_of_date"] == NEWER;
                let content = json!({"site_code":"SC0153","progress":PROGRESS,
                    "source":{"data_as_of":CUTOFF,"newer_data_as_of":NEWER}});
                json!({"isError":is_error,"content":[{"type":"text","text":content.to_string()}]})
            });
            let sse = fixture.turn("SC0153 最新進度如何？").await;
            let calls = fixture.engineering.called_tool_params();
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert_eq!(calls[1]["arguments"]["as_of_date"], NEWER);
            assert!(sse.contains(r#""code":"upstream.error""#), "{sse}");
            assert!(!sse.contains(CUTOFF) && !sse.contains(PROGRESS), "{sse}");
            fixture.mcp.fleet.shutdown().await;
        }
    })
    .await;
}

#[tokio::test]
async fn phase_two_latest_dashboard_uses_advertised_week_instead_of_as_of_date() {
    guarded(async {
        let fixture = phase_two_fixture().await;
        let text = terminal_answer(&fixture.turn("請查星舟工程看板的最新一週").await);
        let calls = fixture.engineering.called_tool_params();
        assert_eq!(calls.len(), 2, "{calls:?}: {text}");
        assert_eq!(calls[0]["name"], PERIODS);
        assert_eq!(calls[0]["arguments"], json!({}));
        assert_eq!(calls[1]["name"], DASHBOARD);
        assert_eq!(calls[1]["arguments"], json!({"week":"2026-W49"}));
        assert!(
            text.contains("已上線 17 站") && text.contains(NEWER),
            "{text}"
        );
        assert!(!text.contains(CUTOFF), "{text}");
        println!(
            "最新看板 wire: {} -> {} {}",
            PERIODS, DASHBOARD, calls[1]["arguments"]
        );
        fixture.mcp.fleet.shutdown().await;
    })
    .await;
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
        fixture.state.falcon_hosts =
            std::sync::Arc::new(crate::server::falcon::FalconHosts::single(
                crate::test_support::TEST_FALCON_HOST,
                ScriptedPermissionsProvider::documented(123, &[STARCHARGER_FINANCE]),
            ));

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
