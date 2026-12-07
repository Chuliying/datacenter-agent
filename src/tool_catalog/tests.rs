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

/// A name a server lists twice is admitted once.
#[tokio::test]
async fn a_name_listed_twice_by_one_server_is_admitted_once() {
    guarded(async {
        let session = stub_mcp_with_tools(std::iter::empty::<String>()).await;
        let catalog = catalog_of(&session.handle, &[("datacenter", &["a", "a"], None)]);
        assert_eq!(catalog.tool_names(), vec!["datacenter__a".to_string()]);
        assert_eq!(
            catalog.servers().next().map(|s| s.tools().to_vec()),
            Some(vec!["datacenter__a".to_string()])
        );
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
        let (sender, receiver) = session.catalog.as_ref().clone().publish();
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

// ──── conventions ────

#[tokio::test]
async fn conventions_are_each_servers_instructions_joined_in_name_order() {
    guarded(async {
        let session = stub_mcp_with_tools(std::iter::empty::<String>()).await;
        let one = catalog_of(&session.handle, &[("datacenter", &[], Some("  use UTC\n"))]);
        assert_eq!(one.conventions_text().as_deref(), Some("  use UTC\n"));
        let two = catalog_of(
            &session.handle,
            &[
                ("eng", &[], Some("ENG")),
                ("blank", &[], Some("  \n")),
                ("datacenter", &[], Some("DC")),
                ("none", &[], None),
            ],
        );
        assert_eq!(two.conventions_text().as_deref(), Some("DC\n\nENG"));
        let none = catalog_of(&session.handle, &[("datacenter", &[], None)]);
        assert_eq!(none.conventions_text(), None);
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
    assert_eq!(check_grants(&config), Err(GrantError::EmptySsChatFetcher));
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

// ──── the advertised-grant check ────

/// A granted tool its server did not advertise is reported naming the list, the tool and the
/// server — config names only.
#[tokio::test]
async fn a_granted_tool_the_server_did_not_advertise_is_reported_by_config_names() {
    guarded(async {
        let config = shipped();
        let all = stub_mcp_with_tools(SHIPPED_TOOLS).await;
        check_grants_advertised(&config, &all.catalog).expect("every shipped grant advertised");

        let missing = stub_mcp_with_tools(
            SHIPPED_TOOLS
                .iter()
                .copied()
                .filter(|tool| *tool != "ss_ftm_projects"),
        )
        .await;
        let err = check_grants_advertised(&config, &missing.catalog).expect_err("missing tool");
        assert_eq!(
            err,
            GrantError::NotAdvertised {
                list: "[ss_chat.grants].fetcher".into(),
                name: "datacenter__ss_ftm_projects".into(),
                server: "datacenter".into()
            }
        );
        assert!(
            err.to_string()
                .contains("MCP server `datacenter` did not advertise"),
            "{err}"
        );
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
