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

//! One stage's tools, resolved once: [`StageToolset`].
//!
//! A stage's grant is expanded against the request's [`ToolCatalog`] snapshot exactly once, by
//! [`StageToolset::resolve`]. Everything the stage shows the model comes out of that one value:
//!
//! - the **tool array** ([`StageToolset::tool_array`]);
//! - the **grant sentence** ([`StageToolset::grant_sentence`]) — the tool names the prompt says
//!   the stage may call, which are exactly the array's names, in grant order;
//! - the **conventions block** ([`StageToolset::conventions_block`]) — only the servers with at
//!   least one tool in this toolset, each under an attribution heading naming the server, its
//!   `{server}__` prefix and the tools of that server this toolset holds.
//!
//! So no stage can be built whose prompt names a tool missing from its array, or whose
//! conventions come from a server it holds no tool of. There is no single-server special case: a
//! one-server deployment gets the same attribution heading.
//!
//! Every header string that introduces tools or conventions in a prompt is defined here, once.

use std::collections::{BTreeMap, HashSet};

use anyhow::{anyhow, Result};

use crate::agent::payload::{ArtifactKey, Tool};
use crate::agent::tools::{emit_chart_tool, emit_report_tool, emit_ss_report_tool, McpTool};
use crate::mcp_client::McpHandle;
use crate::mcp_topology::ServerName;
use crate::tool_catalog::{prefixed_name, BuiltinTool, CatalogTool, ToolCatalog};

/// The heading of the grant section of a fetcher prompt.
const GRANT_HEADER: &str = "## Per-turn tool grant";

/// The heading of the conventions block.
const CONVENTIONS_HEADER: &str = "# MCP server conventions";

/// What the fetcher is fetching *for* — the one thing that changes how hard its grant binds.
///
/// A chat turn should fetch the minimum the question needs; a report turn must sweep the whole
/// grant, because the report template renders a fixed set of charts and tables whose data comes
/// from *different* tools. The pipeline builder knows which it is, so the fetcher is told outright
/// instead of being left to infer it from the user's wording.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FetchTask {
    /// A conversational / insight turn: fetch only what the question needs.
    Chat,
    /// A report turn: every granted tool feeds a section of the template.
    Report,
}

/// One resolved tool of a stage.
#[derive(Clone)]
enum StageTool {
    /// A code-backed sink.
    Builtin(BuiltinTool),
    /// An MCP tool.
    Mcp(Box<StageMcpTool>),
}

/// An MCP tool of a stage: its model-facing (prefixed) name, its server, the handle and wire name
/// a call uses, and the advertised description and schema.
#[derive(Clone)]
struct StageMcpTool {
    name: String,
    server: ServerName,
    handle: McpHandle,
    wire: String,
    description: String,
    parameters: serde_json::Value,
}

impl StageTool {
    fn name(&self) -> &str {
        match self {
            Self::Builtin(builtin) => builtin.name(),
            Self::Mcp(tool) => &tool.name,
        }
    }

    fn server(&self) -> Option<&ServerName> {
        match self {
            Self::Builtin(_) => None,
            Self::Mcp(tool) => Some(&tool.server),
        }
    }
}

/// One stage's tools, resolved once from its grant (see the module docs).
#[derive(Clone)]
pub struct StageToolset {
    /// The granted tools, de-duplicated, in first-seen grant order.
    tools: Vec<StageTool>,
    /// Each catalog server that sent non-blank conventions, in server-name order, with those
    /// conventions. Only [`conventions_block`](Self::conventions_block) reads it, and it renders
    /// only the servers holding one of `tools`.
    conventions: BTreeMap<ServerName, String>,
}

impl std::fmt::Debug for StageToolset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StageToolset")
            .field("tools", &self.names())
            .field("conventions", &self.conventions.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl StageToolset {
    /// Expand `grant` against `catalog`: each name, de-duplicated in first-seen order, becomes the
    /// built-in it names or the catalog's MCP tool; each server holding one of them contributes its
    /// conventions, if it sent any.
    ///
    /// # Errors
    ///
    /// A granted name the catalog does not have — boot checks every grant against the catalog, so
    /// this is a request racing a newer catalog (T08) or a wiring bug.
    pub fn resolve(catalog: &ToolCatalog, grant: &[String]) -> Result<Self> {
        let mut tools = Vec::new();
        for name in dedup_grant(grant) {
            tools.push(match catalog.lookup(&name) {
                Some(CatalogTool::Builtin(builtin)) => StageTool::Builtin(builtin),
                Some(CatalogTool::Mcp(entry)) => {
                    let (handle, wire) = catalog
                        .route(&name)
                        .ok_or_else(|| anyhow!("tool `{name}` has no server in the catalog"))?;
                    let wire = wire.to_string();
                    StageTool::Mcp(Box::new(StageMcpTool {
                        name,
                        server: entry.server().clone(),
                        handle,
                        wire,
                        description: entry.description().to_string(),
                        parameters: entry.parameters().clone(),
                    }))
                }
                None => {
                    return Err(anyhow!(
                        "a grant names tool `{name}`, which is not in the tool catalog"
                    ))
                }
            });
        }
        let conventions = catalog
            .servers()
            .filter_map(|server| {
                server
                    .conventions()
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| (server.name().clone(), text.to_string()))
            })
            .collect();
        Ok(Self { tools, conventions })
    }

    /// The tools' model-facing names, in grant order.
    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(StageTool::name).collect()
    }

    /// The tool array offered to the model: each built-in's Rust sink, and each MCP tool filling
    /// its own artifact slot `{stage}.{name}`.
    pub fn tool_array(&self, stage: &str) -> Vec<Box<dyn Tool>> {
        self.tool_array_with_timing(stage, None)
    }

    pub(crate) fn tool_array_with_timing(
        &self,
        stage: &str,
        timing: Option<crate::starcharger_engineering::Timing>,
    ) -> Vec<Box<dyn Tool>> {
        self.tools
            .iter()
            .map(|tool| match tool {
                StageTool::Builtin(builtin) => code_tool(*builtin),
                StageTool::Mcp(tool) => Box::new(
                    McpTool::from_name(
                        tool.handle.clone(),
                        tool.name.as_str(), // model-facing, prefixed
                        tool.wire.as_str(), // the server's own name, sent on the wire only
                        tool.description.as_str(),
                        tool.parameters.clone(),
                        ArtifactKey::new(stage, &tool.name), // a distinct slot per tool: `{stage}.{name}`
                    )
                    .with_engineering_timing(timing),
                ) as Box<dyn Tool>,
            })
            .collect()
    }

    /// The grant sentence: every tool of this toolset, by name, and how `task` makes the grant
    /// bind. With no tools, the stage is told not to call any.
    pub fn grant_sentence(&self, task: FetchTask) -> String {
        if self.tools.is_empty() {
            return "No data tools are granted for this turn. Do not make a tool call.".to_string();
        }
        let lead = format!(
            "For this turn you may call only these granted data tools: {}.",
            backticked(self.names())
        );
        match task {
            FetchTask::Chat => format!(
                "{lead} Fetch only what the question needs; never call a tool that is not listed."
            ),
            FetchTask::Report => format!("{lead}\n\n{}", report_sweep_directive(self.tools.len())),
        }
    }

    /// The conventions block: for each server holding a tool of this toolset and having sent
    /// conventions, in server-name order, the attribution heading (the server, its prefix, its tools
    /// in this toolset) and then the server's text, unchanged. `None` when no server qualifies.
    pub fn conventions_block(&self) -> Option<String> {
        let blocks: Vec<String> = self
            .conventions
            .iter()
            .filter_map(|(server, text)| {
                let held: Vec<&str> = self
                    .tools
                    .iter()
                    .filter(|tool| tool.server() == Some(server))
                    .map(StageTool::name)
                    .collect();
                (!held.is_empty()).then(|| format!("{}\n{text}", server_heading(server, &held)))
            })
            .collect();
        (!blocks.is_empty()).then(|| format!("{CONVENTIONS_HEADER}\n{}", blocks.join("\n\n")))
    }

    /// A fetcher's instruction: `instruction`, the grant section, then the conventions block.
    pub fn fetcher_instruction(&self, instruction: &str, task: FetchTask) -> String {
        self.stage_instruction(&format!(
            "{instruction}\n\n{GRANT_HEADER}\n{}",
            self.grant_sentence(task)
        ))
    }

    /// Any other tool-bearing stage's instruction: `instruction`, then the conventions block if
    /// there is one (never, when the stage holds only built-ins).
    pub fn stage_instruction(&self, instruction: &str) -> String {
        match self.conventions_block() {
            Some(block) => format!("{instruction}\n\n{block}"),
            None => instruction.to_string(),
        }
    }
}

/// `grant` de-duplicated in first-seen order. [`StageToolset::resolve`] expands a grant through
/// it; the authorization layer uses it to know which names a grant requires.
pub(crate) fn dedup_grant(grant: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    grant
        .iter()
        .filter(|name| seen.insert(name.as_str()))
        .cloned()
        .collect()
}

/// The attribution heading of one server's conventions (refactor plan §5.3): which server the text
/// comes from, that its tools carry the `{server}__` prefix while the text names them without it,
/// and which of its tools this stage holds.
fn server_heading(server: &ServerName, held: &[&str]) -> String {
    let prefix = prefixed_name(server, "");
    format!(
        "## Server `{server}`\nThe conventions below come from MCP server `{server}`. Its tools \
         carry the `{prefix}` prefix here; the text below names them without it. Its tools you \
         hold this turn: {}.\n",
        backticked(held.iter().copied())
    )
}

/// `` `a`, `b` ``.
fn backticked<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    names
        .into_iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The report fetcher's non-negotiable sweep instruction.
///
/// The report template is a **fixed layout**: four trend charts (revenue, charging, membership,
/// infrastructure), a monthly table and a station ranking. Each is fed by a different tool, and the
/// composer is forbidden from inventing figures — so a tool the fetcher skipped becomes a chart
/// rendered flat at zero, with nothing downstream able to notice or recover. The stage therefore
/// gets an unconditional "call all of them" rather than the chat path's "fetch what you need":
/// deciding a topic is uninteresting is not the fetcher's call to make on a report turn.
///
/// It is written against the report's *data needs*, not tool names, because the grant is narrowed
/// per caller by their Falcon permissions — whatever survives that narrowing must still be swept in
/// full, and the sections nothing covers degrade rather than being silently guessed at.
fn report_sweep_directive(granted: usize) -> String {
    format!(
        "**This turn is a REPORT request, and the rules above about fetching only what is needed do \
         NOT apply.** The report is a fixed template whose sections are each fed by a different \
         tool, so you MUST call **every one of the {granted} granted tools** — all of them, in this \
         turn, over the full requested date range — before you stop. Do not decide that a topic is \
         irrelevant, redundant or uninteresting; that judgement is not yours to make here, and a \
         tool you skip becomes an empty chart in the delivered report.\n\n\
         Between them, the granted tools must cover a monthly series for the whole window of:\n\
         - revenue per month;\n\
         - energy delivered (kWh) and charging sessions per month;\n\
         - new, total and active members per month;\n\
         - live stations and chargers at each month end;\n\
         - the per-station revenue ranking for the window.\n\n\
         Use the same date range and monthly granularity for every call so the series line up. If a \
         call is rejected or returns no data, retry it once, then move on and call the remaining \
         tools anyway — never abandon the sweep because one tool failed, and never substitute a \
         figure you did not fetch. Never call a tool that is not listed."
    )
}

/// The Rust sink behind a built-in tool. This closed set is the only place a config grant reaches
/// Rust-defined tools.
fn code_tool(builtin: BuiltinTool) -> Box<dyn Tool> {
    match builtin {
        BuiltinTool::EmitChart => Box::new(emit_chart_tool()),
        BuiltinTool::EmitReport => Box::new(emit_report_tool()),
        BuiltinTool::EmitSsReport => Box::new(emit_ss_report_tool()),
    }
}

#[cfg(test)]
mod tests;
