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

//! `ToolCatalog` and grant-check tests. Upstreams are the in-memory stubs of
//! [`crate::test_support`]; every routed call is asserted on what each stub received.

use super::*;
use crate::mcp_error_taint::{captured_log, guarded};
use crate::test_support::{install_tracing_capture, stub_mcp_with_tools, SHIPPED_TOOLS};

fn server(name: &str) -> ServerName {
    ServerName::parse(name).expect("valid server name")
}

fn listed(name: &str) -> ListedTool {
    ListedTool {
        name: name.to_string(),
        description: format!("{name} description"),
        parameters: serde_json::json!({"type": "object"}),
    }
}

/// A catalog over one listing per `(server, tools, conventions)`, every server reached through
/// `handle` (enough for everything but routing assertions).
fn catalog_of(handle: &McpHandle, servers: &[(&str, &[&str], Option<&str>)]) -> ToolCatalog {
    ToolCatalog::build(
        servers
            .iter()
            .map(|(name, tools, conventions)| ServerListing {
                name: server(name),
                handle: handle.clone(),
                tools: tools.iter().map(|tool| listed(tool)).collect(),
                conventions: conventions.map(str::to_string),
            })
            .collect(),
    )
}

fn shipped() -> AppConfig {
    AppConfig::load("config/config.toml").expect("shipped config loads")
}

// ──── naming ────

#[test]
fn builtin_names_never_contain_the_prefix_separator() {
    for builtin in BuiltinTool::ALL {
        assert!(
            !builtin.name().contains(PREFIX_SEPARATOR),
            "{} contains `__`",
            builtin.name()
        );
        assert_eq!(BuiltinTool::from_name(builtin.name()), Some(builtin));
    }
}

#[test]
fn a_prefixed_name_splits_at_its_first_separator() {
    assert_eq!(
        split_prefixed("datacenter__bill_revenue"),
        Some(("datacenter", "bill_revenue"))
    );
    assert_eq!(split_prefixed("eng__a__b"), Some(("eng", "a__b")));
    assert_eq!(split_prefixed("bill_revenue"), None);
    assert_eq!(
        prefixed_name(&server("eng"), "a__b"),
        "eng__a__b".to_string()
    );
}

// ──── admission ────

/// A prefixed name of exactly 64 characters is admitted; 65 is not, and the rejection is logged.
#[tokio::test]
async fn a_prefixed_name_longer_than_64_characters_is_not_admitted() {
    guarded(async {
        install_tracing_capture();
        let session = stub_mcp_with_tools(std::iter::empty::<String>()).await;
        // `datacenter__` is 12 characters.
        let fits = format!("fits{}", "x".repeat(64 - 12 - 4));
        let marker = uuid::Uuid::new_v4().simple().to_string();
        let too_long = format!("{marker}{}", "y".repeat(65 - 12 - marker.len()));
        let catalog = catalog_of(
            &session.handle,
            &[("datacenter", &[fits.as_str(), too_long.as_str()], None)],
        );
        let admitted = format!("datacenter__{fits}");
        assert_eq!(admitted.len(), 64);
        assert_eq!(catalog.tool_names(), vec![admitted]);
        assert!(catalog
            .mcp_tool(&format!("datacenter__{too_long}"))
            .is_none());
        let log = captured_log();
        let line = log
            .lines()
            .find(|line| line.contains(&marker))
            .expect("the rejection is logged");
        assert!(
            line.contains("MCP tool not admitted") && line.contains("server=datacenter"),
            "{line}"
        );
        assert!(line.contains("longer than 64"), "{line}");
    })
    .await;
}

/// A name with a character outside `[A-Za-z0-9_-]` (or an empty one) is not admitted, and the
/// log line carries it escaped: a newline in it cannot start a forged log line.
#[tokio::test]
async fn a_name_outside_the_function_name_charset_is_rejected_and_logged_escaped() {
    guarded(async {
        install_tracing_capture();
        let session = stub_mcp_with_tools(std::iter::empty::<String>()).await;
        let marker = uuid::Uuid::new_v4().simple().to_string();
        let forged = format!("{marker}\nERROR forged line");
        let dotted = format!("{marker}.dotted");
        let catalog = catalog_of(
            &session.handle,
            &[(
                "datacenter",
                &[forged.as_str(), dotted.as_str(), "", "ok-name_1"],
                None,
            )],
        );
        assert_eq!(
            catalog.tool_names(),
            vec!["datacenter__ok-name_1".to_string()]
        );
        let log = captured_log();
        let lines: Vec<&str> = log.lines().filter(|line| line.contains(&marker)).collect();
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(
            lines
                .iter()
                .any(|line| line.contains(r"\\u{a}ERROR forged line")),
            "the newline is escaped: {lines:#?}"
        );
        assert!(
            !log.lines()
                .any(|line| line.starts_with("ERROR forged line")),
            "a rejected name started its own log line"
        );
        for line in lines {
            assert!(line.contains("outside [A-Za-z0-9_-]"), "{line}");
        }
    })
    .await;
}

/// T06 close-out G: the charset is ASCII — a non-ASCII letter or digit (`tööl`, `工具`, `٣`) is
/// not admitted, though Unicode calls it alphanumeric.
#[tokio::test]
async fn a_non_ascii_alphanumeric_name_is_not_admitted() {
    guarded(async {
        let session = stub_mcp_with_tools(std::iter::empty::<String>()).await;
        let catalog = catalog_of(
            &session.handle,
            &[(
                "datacenter",
                &["t\u{f6}\u{f6}l", "\u{5de5}\u{5177}", "n\u{663}", "ok"],
                None,
            )],
        );
        assert_eq!(catalog.tool_names(), vec!["datacenter__ok".to_string()]);
    })
    .await;
}

/// A name a server lists twice is admitted once, and the second listing's rejection is logged.
#[tokio::test]
async fn a_name_listed_twice_by_one_server_is_admitted_once() {
    guarded(async {
        install_tracing_capture();
        let session = stub_mcp_with_tools(std::iter::empty::<String>()).await;
        let twice = format!("twice{}", uuid::Uuid::new_v4().simple());
        let catalog = catalog_of(
            &session.handle,
            &[("datacenter", &[twice.as_str(), twice.as_str()], None)],
        );
        let admitted = format!("datacenter__{twice}");
        assert_eq!(catalog.tool_names(), vec![admitted.clone()]);
        assert_eq!(
            catalog.servers().next().map(|s| s.tools().to_vec()),
            Some(vec![admitted])
        );
        let log = captured_log();
        let lines: Vec<&str> = log.lines().filter(|line| line.contains(&twice)).collect();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        assert!(
            lines[0].contains("MCP tool not admitted")
                && lines[0].contains("listed this name more than once"),
            "{}",
            lines[0]
        );
    })
    .await;
}

#[tokio::test]
async fn invalid_entries_have_a_per_listing_warning_budget() {
    guarded(async {
        install_tracing_capture();
        let session = stub_mcp_with_tools(std::iter::empty::<String>()).await;
        let marker = uuid::Uuid::new_v4().simple().to_string();
        let invalid = format!("{marker}.invalid");
        let mut names = vec![invalid.as_str(); 20];
        names.push("valid");
        let catalog = catalog_of(&session.handle, &[("warningbudget", &names, None)]);
        assert_eq!(catalog.tool_names(), ["warningbudget__valid"]);
        let log = captured_log();
        assert_eq!(log.lines().filter(|line| line.contains(&marker)).count(), 8);
        assert!(log
            .lines()
            .any(|line| line.contains("server=warningbudget") && line.contains("suppressed=12")));
    })
    .await;
}

/// D10: an upstream advertising `emit_chart` gets `datacenter__emit_chart`; `emit_chart` itself
/// is always the built-in.
#[tokio::test]
async fn an_upstream_emit_chart_is_prefixed_and_never_the_builtin() {
    guarded(async {
        let session = stub_mcp_with_tools(["emit_chart", "emit_report", "bill_revenue"]).await;
        let catalog = &session.catalog;
        assert_eq!(
            catalog.lookup("emit_chart"),
            Some(CatalogTool::Builtin(BuiltinTool::EmitChart))
        );
        assert_eq!(
            catalog.lookup("emit_report"),
            Some(CatalogTool::Builtin(BuiltinTool::EmitReport))
        );
        let Some(CatalogTool::Mcp(entry)) = catalog.lookup("datacenter__emit_chart") else {
            panic!("the upstream's emit_chart is an MCP tool under its prefix");
        };
        assert_eq!(entry.wire_name(), "emit_chart");
        assert_eq!(entry.server().as_str(), "datacenter");
        assert!(
            catalog.route("emit_chart").is_none(),
            "a built-in has no route"
        );
    })
    .await;
}

// ──── routing ────

/// Collision: both servers advertise `bill_revenue`; each prefixed name routes to its own server,
/// with the wire name only.
#[tokio::test]
async fn two_servers_with_the_same_tool_name_each_get_their_own_calls() {
    guarded(async {
        let session = stub_mcp_with_tools(["bill_revenue"]).await;
        let catalog = &session.catalog;
        assert_eq!(
            catalog.tool_names(),
            vec![
                "datacenter__bill_revenue".to_string(),
                "eng__bill_revenue".to_string()
            ]
        );
        for name in [
            "eng__bill_revenue",
            "datacenter__bill_revenue",
            "eng__bill_revenue",
        ] {
            let (handle, wire) = catalog.route(name).expect("routed");
            assert_eq!(wire, "bill_revenue");
            handle
                .call_tool_text(wire, Default::default())
                .await
                .expect("the stub answers");
        }
        assert_eq!(session.datacenter_calls(), vec!["bill_revenue"]);
        assert_eq!(session.eng_calls(), vec!["bill_revenue", "bill_revenue"]);
    })
    .await;
}

/// A wire name with its own `__` splits at the FIRST `__` and reaches its server unchanged.
#[tokio::test]
async fn a_wire_name_containing_the_separator_routes_by_the_first_one() {
    guarded(async {
        let session = stub_mcp_with_tools(["a__b"]).await;
        let (handle, wire) = session.catalog.route("eng__a__b").expect("routed");
        assert_eq!(wire, "a__b");
        handle
            .call_tool_text(wire, Default::default())
            .await
            .expect("the stub answers");
        assert_eq!(session.eng_calls(), vec!["a__b"]);
        assert!(session.datacenter_calls().is_empty());
        assert!(
            session.catalog.route("a__b").is_none(),
            "no server is named `a`"
        );
    })
    .await;
}

/// The stub itself fails the test when a prefixed (unadvertised) name reaches it on the wire —
/// the guard every router-level test relies on.
#[tokio::test]
#[should_panic(expected = "a prefixed name on the wire")]
async fn a_stub_sent_a_prefixed_name_fails_the_test() {
    let session = stub_mcp_with_tools(["bill_revenue"]).await;
    let refused = session
        .handle
        .call_tool_text("datacenter__bill_revenue", Default::default())
        .await;
    assert!(
        refused.is_err(),
        "the stub refuses a name it does not advertise"
    );
    drop(session);
}

/// One snapshot per request: a published replacement does not change a snapshot already taken.
#[tokio::test]
async fn a_taken_snapshot_survives_a_newer_publication() {
    guarded(async {
        let session = stub_mcp_with_tools(["bill_revenue"]).await;
        let (sender, receiver) = tokio::sync::watch::channel(session.catalog.clone());
        let taken = receiver.borrow().clone();
        sender
            .send(Arc::new(catalog_of(
                &session.handle,
                &[("other", &["x"], None)],
            )))
            .expect("a receiver is alive");
        assert_eq!(taken.tool_names().len(), 2);
        assert_eq!(receiver.borrow().tool_names(), vec!["other__x".to_string()]);
    })
    .await;
}

// ──── the static grant check ────

#[test]
fn the_shipped_grants_pass_the_static_check() {
    check_grants(&shipped()).expect("the shipped grants are valid");
}

#[test]
fn an_invalid_server_name_fails_the_static_check() {
    let mut config = shipped();
    let declaration = config.mcp.servers["datacenter"].clone();
    config.mcp.servers.insert("Bad__Name".into(), declaration);
    let err = check_grants(&config).expect_err("invalid server name");
    assert!(
        matches!(&err, GrantError::ServerName { name, .. } if name == "Bad__Name"),
        "{err}"
    );
}

#[test]
fn a_wildcard_of_any_kind_fails_the_static_check() {
    for wildcard in ["*", "datacenter__*", "datacenter__bill_*"] {
        let mut config = shipped();
        config.insight_grants.fetcher.push(wildcard.into());
        let err = check_grants(&config).expect_err("wildcard");
        assert_eq!(
            err,
            GrantError::Wildcard {
                list: "[insight.grants].fetcher".into(),
                name: wildcard.into()
            }
        );
    }
}

#[test]
fn an_unprefixed_name_fails_the_static_check() {
    let mut config = shipped();
    config.insight_grants.fetcher.push("bill_revenue".into());
    let err = check_grants(&config).expect_err("unprefixed");
    assert_eq!(
        err,
        GrantError::Unprefixed {
            list: "[insight.grants].fetcher".into(),
            name: "bill_revenue".into()
        }
    );
}

#[test]
fn a_prefix_that_is_no_declared_server_fails_the_static_check() {
    let mut config = shipped();
    config
        .insight_grants
        .fetcher
        .push("eng__bill_revenue".into());
    let err = check_grants(&config).expect_err("undeclared server");
    assert_eq!(
        err,
        GrantError::UndeclaredServer {
            list: "[insight.grants].fetcher".into(),
            name: "eng__bill_revenue".into(),
            server: "eng".into()
        }
    );
    assert!(err.to_string().contains("[mcp.servers.eng]"), "{err}");
}

#[test]
fn an_empty_ss_chat_fetcher_grant_fails_the_static_check() {
    let mut config = shipped();
    config.ss_chat_grants.fetcher.clear();
    let err = check_grants(&config).expect_err("empty");
    assert_eq!(
        err,
        GrantError::EmptyFetcher {
            list: "[ss_chat.grants].fetcher".into()
        }
    );
    assert!(
        err.to_string()
            .contains("[ss_chat.grants].fetcher must not be empty"),
        "{err}"
    );
}

/// T06 close-out A: an empty `/ss-report` fetcher grant would boot a report with no data tools.
#[test]
fn an_empty_ss_report_fetcher_grant_fails_the_static_check() {
    let mut config = shipped();
    config.ss_report_grants.fetcher.clear();
    let err = check_grants(&config).expect_err("empty");
    assert_eq!(
        err,
        GrantError::EmptyFetcher {
            list: "[ss_report.grants].fetcher".into()
        }
    );
    assert!(
        err.to_string()
            .contains("[ss_report.grants].fetcher must not be empty"),
        "{err}"
    );
}

/// Built-ins need no prefix, in any list.
#[test]
fn a_builtin_needs_no_prefix() {
    let mut config = shipped();
    config.insight_grants.fetcher.push("emit_chart".into());
    config.ss_chat_grants.charter.push("emit_ss_report".into());
    check_grants(&config).expect("built-ins pass");
}

/// Every grant list is checked, and the error names the list.
#[test]
fn every_grant_list_is_checked_and_named() {
    type Edit = fn(&mut AppConfig);
    let cases: [(&str, Edit); 8] = [
        ("[insight.grants].fetcher", |c| {
            c.insight_grants.fetcher.push("x".into())
        }),
        ("[insight.grants].charter", |c| {
            c.insight_grants.charter.push("x".into())
        }),
        ("[ss_chat.grants].fetcher", |c| {
            c.ss_chat_grants.fetcher.push("x".into())
        }),
        ("[ss_chat.grants].charter", |c| {
            c.ss_chat_grants.charter.push("x".into())
        }),
        ("[report.grants].fetcher", |c| {
            c.report_grants.fetcher.push("x".into())
        }),
        ("[ss_report.grants].fetcher", |c| {
            c.ss_report_grants.fetcher.push("x".into())
        }),
        (
            "[authz.permission_tools].\"hdrenewables:elecsvc:starcharger:finance\"",
            |c| {
                c.authz
                    .as_mut()
                    .expect("authz")
                    .permission_tools
                    .get_mut("hdrenewables:elecsvc:starcharger:finance")
                    .expect("row")
                    .push("x".into())
            },
        ),
        ("[authz.intent_tools].revenue", |c| {
            c.authz
                .as_mut()
                .expect("authz")
                .intent_tools
                .get_mut("revenue")
                .expect("row")
                .push("x".into())
        }),
    ];
    for (list, edit) in cases {
        let mut config = shipped();
        edit(&mut config);
        let err = check_grants(&config).expect_err(list);
        assert_eq!(
            err,
            GrantError::Unprefixed {
                list: list.into(),
                name: "x".into()
            }
        );
    }
}

// ──── granted tools a snapshot lacks ────

/// A granted tool its ready server did not advertise is missing as `NotAdvertised`; every tool
/// of an unavailable server is missing as `ServerUnavailable` — each naming the tool and its
/// server, config names only. Every shipped grant is present over the full tool set.
#[tokio::test]
async fn a_granted_tool_the_snapshot_lacks_is_reported_with_its_server_and_cause() {
    guarded(async {
        let granted = granted_tools(&shipped());
        let all = stub_mcp_with_tools(SHIPPED_TOOLS).await;
        assert_eq!(all.catalog.missing(&granted), vec![]);

        let lacking = stub_mcp_with_tools(
            SHIPPED_TOOLS
                .iter()
                .copied()
                .filter(|tool| *tool != "ss_ftm_projects"),
        )
        .await;
        assert_eq!(
            lacking.catalog.missing(&granted),
            vec![MissingTool {
                name: "datacenter__ss_ftm_projects".into(),
                server: "datacenter".into(),
                cause: MissingCause::NotAdvertised,
            }]
        );

        let down = ToolCatalog::assemble(
            Vec::new(),
            vec![(
                ServerName::parse("datacenter").expect("valid"),
                std::time::SystemTime::now(),
            )],
        );
        let missing = down.missing(&granted);
        assert_eq!(missing.len(), granted.len());
        assert!(missing.iter().all(
            |tool| tool.server == "datacenter" && tool.cause == MissingCause::ServerUnavailable
        ));
        assert!(!down.servers().next().expect("declared").is_ready());
    })
    .await;
}

/// The naming contract end to end over `/agent/stream`: the data tool the model calls reaches
/// the client in the SSE `tool_call` frame as `datacenter__<tool>`, the `datacenter` stub receives
/// the bare wire name, and `eng` — advertising the same names — receives nothing.
#[tokio::test]
async fn the_sse_tool_call_frame_is_prefixed_and_the_wire_name_is_bare() {
    use crate::fault_taint::{drive, state_with, INSIGHT_PROMPT, STARCHARGER_FINANCE};
    guarded(async {
        let llm = crate::test_support::ScriptedChatCompletions::start();
        let (state, session, _audit) =
            state_with(&llm.base_url, &SHIPPED_TOOLS, &[STARCHARGER_FINANCE]).await;
        let (status, body) = drive(
            state,
            "/agent/stream",
            serde_json::json!({ "prompt": INSIGHT_PROMPT }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let named: Vec<String> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .filter_map(|data| serde_json::from_str::<serde_json::Value>(data.trim()).ok())
            .filter(|frame| frame["event"] == "tool_call")
            .filter_map(|frame| frame["data"]["name"].as_str().map(str::to_string))
            .collect();
        let data_tools: Vec<&String> = named
            .iter()
            .filter(|name| BuiltinTool::from_name(name).is_none())
            .collect();
        assert!(!data_tools.is_empty(), "no data tool_call frame: {body}");
        for name in &data_tools {
            assert!(name.starts_with("datacenter__"), "{name}");
        }
        let received = session.datacenter_calls();
        assert!(!received.is_empty());
        for wire in &received {
            assert!(!wire.contains("__"), "a prefixed name on the wire: {wire}");
            assert!(
                data_tools
                    .iter()
                    .any(|name| **name == format!("datacenter__{wire}")),
                "{wire} vs {data_tools:?}"
            );
        }
        assert!(session.eng_calls().is_empty(), "{:?}", session.eng_calls());
    })
    .await;
}

/// T06 close-out B: the built-in sinks' parameter schemas name the shipped data tools only by
/// their model-facing `<server>__<tool>` names — the spelling the prompts and the Material keys
/// use — never by the bare wire name.
#[test]
fn builtin_schemas_name_data_tools_only_by_their_prefixed_names() {
    use crate::agent::payload::Tool;
    use crate::agent::tools::{emit_chart_tool, emit_report_tool, emit_ss_report_tool};
    let config = shipped();
    let mut prefixed: Vec<String> = grant_lists(&config)
        .into_iter()
        .flat_map(|(_, names)| names.iter().cloned())
        .filter(|name| split_prefixed(name).is_some())
        .collect();
    prefixed.sort_by_key(|name| std::cmp::Reverse(name.len()));
    prefixed.dedup();
    assert!(prefixed
        .iter()
        .any(|name| name.ends_with("__ss_ftm_projects")));
    let schemas = [
        emit_chart_tool().schema(),
        emit_report_tool().schema(),
        emit_ss_report_tool().schema(),
    ];
    for schema in schemas {
        let mut text = format!("{} {}", schema.description, schema.parameters);
        for name in &prefixed {
            text = text.replace(name.as_str(), "<granted>");
        }
        for name in &prefixed {
            let (_, wire) = split_prefixed(name).expect("prefixed");
            assert!(
                !text.contains(wire),
                "`{}` names `{wire}` without its prefix",
                schema.name
            );
        }
    }
}

/// T06 close-out E: `/ss-report` through real MCP calls. The authorization gate must be handed
/// the catalog's prefixed names (wire names or an empty list leave the fetcher no tool): every
/// granted `ss_*` tool reaches the `datacenter` stub under its bare wire name, the SSE
/// `tool_call` frames carry the prefixed names, and `eng` — advertising the same names — gets
/// nothing.
#[tokio::test]
async fn ss_report_calls_every_granted_tool_by_wire_name_and_frames_it_prefixed() {
    use crate::fault_taint::{drive, state_with, SS_TOOLS, STARTRADE_FINANCE};
    guarded(async {
        let llm =
            crate::test_support::ScriptedChatCompletions::start_rotating_data_tools(SS_TOOLS.len());
        let (state, session, _audit) =
            state_with(&llm.base_url, SS_TOOLS, &[STARTRADE_FINANCE]).await;
        let (status, body) = drive(
            state,
            "/ss-report",
            serde_json::json!({ "prompt": "請產生完整的營運報告" }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let framed: BTreeSet<String> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .filter_map(|data| serde_json::from_str::<serde_json::Value>(data.trim()).ok())
            .filter(|frame| frame["event"] == "tool_call")
            .filter_map(|frame| frame["data"]["name"].as_str().map(str::to_string))
            .filter(|name| BuiltinTool::from_name(name).is_none())
            .collect();
        let expected: BTreeSet<String> = SS_TOOLS
            .iter()
            .map(|tool| format!("datacenter__{tool}"))
            .collect();
        assert_eq!(framed, expected, "{body}");
        let received: BTreeSet<String> = session.datacenter_calls().into_iter().collect();
        let wire: BTreeSet<String> = SS_TOOLS.iter().map(|tool| (*tool).to_string()).collect();
        assert_eq!(received, wire);
        assert!(session.eng_calls().is_empty(), "{:?}", session.eng_calls());
    })
    .await;
}

/// T06 close-out F, after T08: a typo in `[authz.permission_tools]` or `[authz.intent_tools]` is a
/// granted tool the snapshot lacks, while every pipeline grant is advertised — so the granted set
/// must walk the authz lists too, not only the pipeline grants.
#[tokio::test]
async fn a_typo_in_an_authz_list_is_a_missing_granted_tool() {
    guarded(async {
        let session = stub_mcp_with_tools(SHIPPED_TOOLS).await;
        let typo = "datacenter__bil_revenue".to_string();
        let expected = vec![MissingTool {
            name: typo.clone(),
            server: "datacenter".into(),
            cause: MissingCause::NotAdvertised,
        }];

        let mut config = shipped();
        let authz = config.authz.as_mut().expect("shipped authz");
        let (_, tools) = authz
            .permission_tools
            .iter_mut()
            .next()
            .expect("a permission row");
        tools.push(typo.clone());
        assert_eq!(session.catalog.missing(&granted_tools(&config)), expected);

        let mut config = shipped();
        let authz = config.authz.as_mut().expect("shipped authz");
        let (_, tools) = authz.intent_tools.iter_mut().next().expect("an intent row");
        tools.push(typo.clone());
        assert_eq!(session.catalog.missing(&granted_tools(&config)), expected);
    })
    .await;
}
