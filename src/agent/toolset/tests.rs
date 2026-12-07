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

//! `StageToolset` tests. Catalogs are built over the in-memory stubs of
//! [`crate::test_support`].

use super::*;
use crate::mcp_client::ListedTool;
use crate::mcp_error_taint::guarded;
use crate::test_support::{stub_mcp, stub_mcp_with_tools};
use crate::tool_catalog::ServerListing;

fn names(grant: &[&str]) -> Vec<String> {
    grant.iter().map(|name| (*name).to_string()).collect()
}

/// A catalog over one listing per `(server, wire tools, conventions)`, every server reached
/// through `handle` (enough for everything but routing assertions).
fn catalog_of(handle: &McpHandle, servers: &[(&str, &[&str], Option<&str>)]) -> ToolCatalog {
    ToolCatalog::build(
        servers
            .iter()
            .map(|(name, tools, conventions)| ServerListing {
                name: ServerName::parse(name).expect("valid server name"),
                handle: handle.clone(),
                tools: tools
                    .iter()
                    .map(|tool| ListedTool {
                        name: (*tool).to_string(),
                        description: format!("{tool} description"),
                        parameters: serde_json::json!({"type": "object"}),
                    })
                    .collect(),
                conventions: conventions.map(str::to_string),
            })
            .collect(),
    )
}

fn array_names(toolset: &StageToolset, stage: &str) -> Vec<String> {
    toolset
        .tool_array(stage)
        .iter()
        .map(|tool| tool.schema().name.clone())
        .collect()
}

#[test]
fn dedup_grant_keeps_first_seen_order() {
    assert_eq!(
        dedup_grant(&names(&["b", "a", "b", "c", "a"])),
        names(&["b", "a", "c"])
    );
}

// ──── the tool array ────

/// D10: with `datacenter` and `eng` both advertising `emit_chart`, `emit_report` and
/// `emit_ss_report`, every stage's built-in name still resolves to the Rust sink, and the
/// upstream ones exist only under their prefixes.
#[tokio::test]
async fn a_builtin_name_is_always_the_builtin_even_when_a_server_advertises_it() {
    guarded(async {
        let session = stub_mcp_with_tools(["emit_chart", "emit_report", "emit_ss_report"]).await;
        let catalog = &session.catalog;
        for builtin in BuiltinTool::ALL {
            let toolset =
                StageToolset::resolve(catalog, &names(&[builtin.name()])).expect("resolves");
            for stage in ["fetcher", "charter", "composer"] {
                let tools = toolset.tool_array(stage);
                let sink = code_tool(builtin);
                assert_eq!(tools.len(), 1);
                assert_eq!(tools[0].schema().name, builtin.name());
                assert_eq!(tools[0].schema().description, sink.schema().description);
                assert_eq!(
                    tools[0].target(),
                    sink.target(),
                    "{stage}: {}",
                    builtin.name()
                );
            }
            let prefixed = format!("datacenter__{}", builtin.name());
            let upstream = StageToolset::resolve(catalog, std::slice::from_ref(&prefixed))
                .expect("resolves")
                .tool_array("fetcher");
            assert_eq!(upstream[0].schema().name, prefixed);
            assert_eq!(upstream[0].target(), ArtifactKey::new("fetcher", &prefixed));
        }
    })
    .await;
}

/// An MCP grant becomes an `McpTool` under the prefixed name, filling `{stage}.{prefixed}`, and
/// its call reaches its own server under the wire name.
#[tokio::test]
async fn an_mcp_grant_is_named_and_keyed_by_its_prefixed_name_and_routes_to_its_server() {
    guarded(async {
        let session = stub_mcp_with_tools(["bill_revenue"]).await;
        let toolset = StageToolset::resolve(
            &session.catalog,
            &names(&["eng__bill_revenue", "datacenter__bill_revenue"]),
        )
        .expect("both resolve");
        let tools = toolset.tool_array("fetcher");
        assert_eq!(tools[0].schema().name, "eng__bill_revenue");
        assert_eq!(
            tools[0].target(),
            ArtifactKey::new("fetcher", "eng__bill_revenue")
        );
        tools[0]
            .call(serde_json::json!({}))
            .await
            .expect("the eng stub answers");
        assert_eq!(session.eng_calls(), vec!["bill_revenue"]);
        assert!(session.datacenter_calls().is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_grant_missing_from_the_catalog_fails_to_resolve() {
    guarded(async {
        let session = stub_mcp_with_tools(["bill_revenue"]).await;
        let err = StageToolset::resolve(&session.catalog, &names(&["datacenter__nope"]))
            .expect_err("not in the catalog");
        assert!(err.to_string().contains("datacenter__nope"), "{err}");
    })
    .await;
}

// ──── the grant sentence ────

#[tokio::test]
async fn the_grant_sentence_lists_only_the_effective_grant() {
    guarded(async {
        let session = stub_mcp_with_tools(["bill_revenue", "member_analysis"]).await;
        let narrowed =
            StageToolset::resolve(&session.catalog, &names(&["datacenter__bill_revenue"]))
                .expect("resolves")
                .fetcher_instruction("base instruction", FetchTask::Chat);
        assert!(narrowed.contains("`datacenter__bill_revenue`"));
        assert!(!narrowed.contains("member_analysis"));
        assert!(
            !narrowed.contains(CONVENTIONS_HEADER),
            "the stubs send none"
        );

        let none = StageToolset::resolve(&session.catalog, &[]).expect("resolves");
        assert_eq!(
            none.fetcher_instruction("base", FetchTask::Chat),
            "base\n\n## Per-turn tool grant\nNo data tools are granted for this turn. Do not \
             make a tool call."
        );
    })
    .await;
}

#[tokio::test]
async fn a_report_turn_orders_the_fetcher_to_sweep_every_granted_tool() {
    guarded(async {
        let session = stub_mcp_with_tools(["bill_revenue", "member_analysis"]).await;
        let toolset = StageToolset::resolve(
            &session.catalog,
            &names(&[
                "datacenter__bill_revenue",
                "datacenter__member_analysis",
                "datacenter__bill_revenue",
            ]),
        )
        .expect("resolves");
        let report = toolset.fetcher_instruction("base instruction", FetchTask::Report);
        // The count is spelled out (duplicates counted once), so "every one of them" is checkable
        // by the model itself.
        assert!(report.contains("every one of the 2 granted tools"));
        assert!(report.contains("REPORT request"));
        // …and the coverage the fixed template needs is named, not left to inference.
        assert!(report.contains("live stations and chargers"));

        // A chat turn keeps the narrow-fetch instruction and never sees the sweep.
        let chat = toolset.fetcher_instruction("base instruction", FetchTask::Chat);
        assert!(chat.contains("Fetch only what the question needs"));
        assert!(!chat.contains("REPORT request"));
    })
    .await;
}

// ──── the conventions block ────

const DC_TEXT: &str = "DC-CONVENTIONS: dates are ISO-8601.";
const ENG_TEXT: &str = "ENG-CONVENTIONS: station ids are strings.";

/// The exact rendering for one stage over two servers: the grant section, then one attributed
/// block per server in server-name order, each listing only that server's tools of this toolset
/// (grant order) and then its text unchanged. Pins every header string (N3).
#[tokio::test]
async fn the_rendering_for_one_stage_over_two_servers_is_exact() {
    guarded(async {
        let session = stub_mcp().await;
        let catalog = catalog_of(
            &session.handle,
            &[
                ("eng", &["gamma", "delta"], Some(ENG_TEXT)),
                ("datacenter", &["alpha", "beta"], Some(DC_TEXT)),
            ],
        );
        let toolset = StageToolset::resolve(
            &catalog,
            &names(&[
                "eng__gamma",
                "datacenter__beta",
                "emit_chart",
                "datacenter__alpha",
            ]),
        )
        .expect("resolves");
        assert_eq!(
            toolset.fetcher_instruction("BASE", FetchTask::Chat),
            "BASE\n\
             \n\
             ## Per-turn tool grant\n\
             For this turn you may call only these granted data tools: `eng__gamma`, \
             `datacenter__beta`, `emit_chart`, `datacenter__alpha`. Fetch only what the question \
             needs; never call a tool that is not listed.\n\
             \n\
             # MCP server conventions\n\
             ## Server `datacenter`\n\
             The conventions below come from MCP server `datacenter`. Its tools carry the \
             `datacenter__` prefix here; the text below names them without it. Its tools you hold \
             this turn: `datacenter__beta`, `datacenter__alpha`.\n\
             \n\
             DC-CONVENTIONS: dates are ISO-8601.\n\
             \n\
             ## Server `eng`\n\
             The conventions below come from MCP server `eng`. Its tools carry the `eng__` prefix \
             here; the text below names them without it. Its tools you hold this turn: \
             `eng__gamma`.\n\
             \n\
             ENG-CONVENTIONS: station ids are strings."
        );
    })
    .await;
}

/// The exact grant section of a REPORT turn (the Chat one is pinned above): the lead naming every
/// tool, then the sweep directive counting them. T07 close-out B.
#[tokio::test]
async fn the_report_grant_sentence_is_exact() {
    guarded(async {
        let session = stub_mcp().await;
        let catalog = catalog_of(&session.handle, &[("datacenter", &["alpha", "beta"], None)]);
        let toolset =
            StageToolset::resolve(&catalog, &names(&["datacenter__beta", "datacenter__alpha"]))
                .expect("resolves");
        assert_eq!(
            toolset.fetcher_instruction("BASE", FetchTask::Report),
            "BASE\n\
             \n\
             ## Per-turn tool grant\n\
             For this turn you may call only these granted data tools: `datacenter__beta`, \
             `datacenter__alpha`.\n\
             \n\
             **This turn is a REPORT request, and the rules above about fetching only what is \
             needed do NOT apply.** The report is a fixed template whose sections are each fed by \
             a different tool, so you MUST call **every one of the 2 granted tools** — all of \
             them, in this turn, over the full requested date range — before you stop. Do not \
             decide that a topic is irrelevant, redundant or uninteresting; that judgement is not \
             yours to make here, and a tool you skip becomes an empty chart in the delivered \
             report.\n\
             \n\
             Between them, the granted tools must cover a monthly series for the whole window of:\n\
             - revenue per month;\n\
             - energy delivered (kWh) and charging sessions per month;\n\
             - new, total and active members per month;\n\
             - live stations and chargers at each month end;\n\
             - the per-station revenue ranking for the window.\n\
             \n\
             Use the same date range and monthly granularity for every call so the series line \
             up. If a call is rejected or returns no data, retry it once, then move on and call \
             the remaining tools anyway — never abandon the sweep because one tool failed, and \
             never substitute a figure you did not fetch. Never call a tool that is not listed."
        );
    })
    .await;
}

/// No single-server special case: one server gets the same attribution heading, and its text
/// follows unchanged (whitespace included).
#[tokio::test]
async fn a_single_server_gets_the_attribution_heading() {
    guarded(async {
        let session = stub_mcp().await;
        let catalog = catalog_of(
            &session.handle,
            &[("datacenter", &["alpha"], Some("  use UTC\n"))],
        );
        let toolset =
            StageToolset::resolve(&catalog, &names(&["datacenter__alpha"])).expect("resolves");
        assert_eq!(
            toolset.conventions_block().as_deref(),
            Some(
                "# MCP server conventions\n\
                 ## Server `datacenter`\n\
                 The conventions below come from MCP server `datacenter`. Its tools carry the \
                 `datacenter__` prefix here; the text below names them without it. Its tools you \
                 hold this turn: `datacenter__alpha`.\n\
                 \n  use UTC\n"
            )
        );
    })
    .await;
}

/// A server whose tools the stage holds but which sent no (or blank) conventions has no block;
/// a toolset of built-ins only has none at all, and its stage instruction is unchanged.
#[tokio::test]
async fn servers_without_conventions_and_builtin_only_stages_get_no_block() {
    guarded(async {
        let session = stub_mcp().await;
        let catalog = catalog_of(
            &session.handle,
            &[
                ("datacenter", &["alpha"], Some(" \n")),
                ("eng", &["gamma"], None),
                ("ops", &["omega"], Some("OPS")),
            ],
        );
        let toolset = StageToolset::resolve(&catalog, &names(&["datacenter__alpha", "eng__gamma"]))
            .expect("resolves");
        assert_eq!(toolset.conventions_block(), None);
        let builtin_only =
            StageToolset::resolve(&catalog, &names(&["emit_chart"])).expect("resolves");
        assert_eq!(builtin_only.conventions_block(), None);
        assert_eq!(builtin_only.stage_instruction("charter"), "charter");
    })
    .await;
}

/// The words of `text`: maximal runs of `[A-Za-z0-9_]` (a tool name, prefixed or not, is one
/// word; backticks, commas and spaces split).
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

/// The property (exhaustive, not sampled — the crate has no property-test dependency, and a fixed
/// catalog of six grantable names has only 64 subsets): over a two-server catalog in which both
/// servers advertise the wire name `alpha`, `eng` advertises `x__y` (a wire name holding the
/// separator) and `datacenter` advertises `emit_chart` (a built-in's name, so
/// `datacenter__emit_chart` sits beside the built-in), for EVERY grant subset, in two orders and
/// with a duplicate, under every combination of which servers sent conventions, for both fetch
/// tasks —
///
/// - every catalog tool name (prefixed or built-in) the prompt shows as a word is in the same
///   toolset's tool array; and the text WE generate (the prompt minus the upstream conventions
///   texts) shows no bare wire name (`alpha`, `beta`, `x__y`) and no built-in it does not hold;
/// - every tool in the array is named in the grant sentence, and the array is the grant
///   de-duplicated;
/// - a server's heading and text appear iff it sent conventions and holds a tool of the array,
///   and its heading lists exactly its own tools of the array.
#[tokio::test]
async fn every_name_the_prompt_shows_is_in_the_array_for_every_grant_subset() {
    guarded(async {
        let session = stub_mcp().await;
        let grantable = [
            "datacenter__alpha",
            "datacenter__beta",
            "datacenter__emit_chart",
            "eng__alpha",
            "eng__x__y",
            "emit_chart",
        ];
        // Every name the catalog can resolve, granted or not.
        let catalog_names = [
            "datacenter__alpha",
            "datacenter__beta",
            "datacenter__emit_chart",
            "eng__alpha",
            "eng__x__y",
            "emit_chart",
            "emit_report",
            "emit_ss_report",
        ];
        // The servers' own names for their tools (never shown bare in text we generate).
        let wire_names = ["alpha", "beta", "x__y"];
        let texts = [("datacenter", DC_TEXT), ("eng", ENG_TEXT)];
        let mut cases = 0;
        for conventions_mask in 0..4_u32 {
            let conventions =
                |bit: u32, text: &'static str| (conventions_mask & bit != 0).then_some(text);
            let catalog = catalog_of(
                &session.handle,
                &[
                    (
                        "datacenter",
                        &["alpha", "beta", "emit_chart"],
                        conventions(1, DC_TEXT),
                    ),
                    ("eng", &["alpha", "x__y"], conventions(2, ENG_TEXT)),
                ],
            );
            assert_eq!(
                catalog.tool_names(),
                [
                    "datacenter__alpha",
                    "datacenter__beta",
                    "datacenter__emit_chart",
                    "eng__alpha",
                    "eng__x__y"
                ]
            );
            for subset in 0..(1_u32 << grantable.len()) {
                let picked: Vec<String> = grantable
                    .iter()
                    .enumerate()
                    .filter(|(bit, _)| subset & (1 << bit) != 0)
                    .map(|(_, name)| (*name).to_string())
                    .collect();
                let reversed: Vec<String> = picked.iter().rev().cloned().collect();
                let duplicated: Vec<String> =
                    picked.iter().chain(picked.first()).cloned().collect();
                for grant in [&picked, &reversed, &duplicated] {
                    let toolset = StageToolset::resolve(&catalog, grant).expect("resolves");
                    let array = array_names(&toolset, "fetcher");
                    assert_eq!(array, dedup_grant(grant), "{grant:?}");
                    for task in [FetchTask::Chat, FetchTask::Report] {
                        cases += 1;
                        let sentence = toolset.grant_sentence(task);
                        let prompt = toolset.fetcher_instruction("BASE", task);
                        for word in words(&prompt) {
                            if catalog_names.contains(&word) {
                                assert!(
                                    array.iter().any(|held| held == word),
                                    "`{word}` is in the prompt but not the array: {grant:?}\n\
                                     {prompt}"
                                );
                            }
                        }
                        let generated = texts.iter().fold(prompt.clone(), |text, (_, upstream)| {
                            text.replace(upstream, "")
                        });
                        for word in words(&generated) {
                            assert!(
                                !wire_names.contains(&word),
                                "bare wire name `{word}` in generated text: {grant:?}\n{prompt}"
                            );
                        }
                        for held in &array {
                            assert!(
                                sentence.contains(&format!("`{held}`")),
                                "`{held}` is in the array but not the grant sentence: {sentence}"
                            );
                        }
                        let block = toolset.conventions_block().unwrap_or_default();
                        for (bit, (server, text)) in texts.iter().enumerate() {
                            let own: Vec<&String> = array
                                .iter()
                                .filter(|name| name.starts_with(&format!("{server}__")))
                                .collect();
                            let shown = conventions_mask & (1 << bit) != 0 && !own.is_empty();
                            let heading = format!("## Server `{server}`");
                            assert_eq!(prompt.contains(&heading), shown, "{grant:?}\n{prompt}");
                            assert_eq!(prompt.contains(text), shown, "{grant:?}\n{prompt}");
                            if shown {
                                let listed = block
                                    .split(&heading)
                                    .nth(1)
                                    .and_then(|rest| rest.split("hold this turn: ").nth(1))
                                    .and_then(|rest| rest.split(".\n").next())
                                    .expect("the heading lists its tools");
                                let expected = own
                                    .iter()
                                    .map(|name| format!("`{name}`"))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                assert_eq!(listed, expected, "{grant:?}");
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 4 * 64 * 3 * 2);
    })
    .await;
}

/// The tool definition a stage sends the LLM carries the upstream's own description and
/// parameter schema, unchanged, under the prefixed name (T09: nothing pinned this before).
#[tokio::test]
async fn the_tool_array_carries_each_upstream_description_and_schema() {
    guarded(async {
        let session = stub_mcp().await;
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"month": {"type": "string", "pattern": "^[0-9]{4}-[0-9]{2}$"}},
            "required": ["month"]
        });
        let catalog = ToolCatalog::build(vec![ServerListing {
            name: ServerName::parse("eng").expect("valid server name"),
            handle: session.handle.clone(),
            tools: vec![ListedTool {
                name: "bill_revenue".to_string(),
                description: "Monthly billed revenue per site.".to_string(),
                parameters: schema.clone(),
            }],
            conventions: None,
        }]);
        let toolset =
            StageToolset::resolve(&catalog, &names(&["eng__bill_revenue"])).expect("resolves");
        for stage in ["fetcher", "charter", "composer"] {
            let tools = toolset.tool_array(stage);
            assert_eq!(tools.len(), 1, "{stage}");
            let sent = tools[0].schema();
            assert_eq!(sent.name, "eng__bill_revenue", "{stage}");
            assert_eq!(
                sent.description, "Monthly billed revenue per site.",
                "{stage}"
            );
            assert_eq!(sent.parameters, schema, "{stage}");
        }
    })
    .await;
}
