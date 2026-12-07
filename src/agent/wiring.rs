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

//! Production assembly of the pipelines — the seam that turns one [`ToolCatalog`] snapshot + the
//! environment's LLM defaults + the **config-driven tool grants** into a runnable
//! [`Orchestrator`].
//!
//! This is the wiring the server handlers use after the runtime prelude has completed: it builds
//! the four-stage `fetcher → analyst → charter → finalizer` pipeline
//! ([`crate::agent::pipeline`]) from live parts and hands back an [`Orchestrator`] ready to
//! [`run`](Orchestrator::run) (buffered) or [`run_emitting`](Orchestrator::run_emitting)
//! (streaming). The handlers own the runtime `plan_stream_turn` prelude and pass this module the
//! already-authorized per-turn data grant.
//!
//! **Tool grants come from config, not code** (`[insight.grants]` in `config.toml`, see
//! [`InsightGrants`](crate::config::InsightGrants)). Each stage's grant is a list of model-facing
//! names, each looked up in the request's [`ToolCatalog`] snapshot:
//!
//! - a **built-in code-backed** name (`emit_chart`, `emit_report`, `emit_ss_report`) resolves to
//!   its Rust sink — whatever any server advertises;
//! - a `{server}__{tool}` name resolves to an **MCP tool** with that server's handle, its wire
//!   name and its advertised schema (boot already checked every grant is in the catalog:
//!   [`crate::tool_catalog::check_grants_advertised`]). There is no wildcard.
//!
//! Each MCP tool fills a distinct artifact slot `{stage}.{name}` (e.g.
//! `fetcher.datacenter__bill_revenue`), so granting several tools never has one clobber another's
//! result.
//!
//! Two shapes from one builder, selected by the `sink` argument:
//!
//! - **buffered** (`sink = None`) — every stage runs on one shared buffered
//!   [`OpenAiLlm`]; nothing is emitted. This backs the non-streaming `/v1/chat/completions`.
//! - **streaming** (`sink = Some(_)`) — every LLM stage runs on a shared [`StreamingOpenAiLlm`], so
//!   each one's tokens stream live, delimited by the orchestrator's `StageStarted` /
//!   `StageFinished` events. This backs the SSE path of `/agent/stream`.
//!
//! The terminal [`Finalizer`] is pure logic and emits no tokens of its own — it assembles the
//! analyst's report and the charter's charts into the final answer.
//!
//! # References
//!
//! - Sub-agent plan §4 — the closed/config tool layer (grants resolved at boot, fail-fast)
//! - Sub-agent plan §9 — the pipeline builders used by the runtime-protected handlers
//! - Sub-agent plan §10 — the endpoint pipelines (the `/agent` → `/insight` conversion)

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};

use crate::agent::config::{
    OutputShape, PipelineConfig, PipelineId, ReasoningEffort, ResolvedLlm, SubAgentConfig,
    SubAgentId,
};
use crate::agent::engine::{resolve_pipeline, ConfiguredAgent, Orchestrator, SubAgent};
use crate::agent::events::EventSink;
use crate::agent::llm::{OpenAiLlm, StreamingOpenAiLlm};
use crate::agent::payload::{ArtifactKey, LlmCapability, PayloadKind, Tool};
use crate::agent::pipeline::{
    agent_pipeline_id, analyst_config, charter_config, fetcher_config, report_analyst_config,
    report_composer_config, report_pipeline_id, ss_chat_pipeline_id, ss_report_analyst_config,
    ss_report_composer_config, ss_report_pipeline_id, Finalizer, Renderer,
};
use crate::agent::tools::{emit_chart_tool, emit_report_tool, emit_ss_report_tool, McpTool};
use crate::tool_catalog::{BuiltinTool, CatalogTool, ToolCatalog};

/// The reasoning budget for **mechanical** stages — a data `fetcher` (fetch args, no analysis) and
/// the report `composer` (transcribe fetched numbers into a fixed shape). These tasks need no
/// chain-of-thought, so the smallest budget stops them silently burning the output token limit on
/// reasoning (a `truncated at token limit` with an otherwise empty stream). Reasoning stages (the
/// `analyst`, the `charter`) keep the provider default.
const MECHANICAL_REASONING: ReasoningEffort = ReasoningEffort::Minimal;

/// Builds one stage's LLM capability: the streaming adapter when `sink` is `Some` (tokens stream
/// onto it), else the buffered adapter. Factored so a pipeline can build a second, lower-reasoning
/// client for its mechanical stages from a tweaked [`ResolvedLlm`].
fn build_stage_llm(
    resolved: &ResolvedLlm,
    sink: &Option<Arc<dyn EventSink>>,
) -> Result<Arc<dyn LlmCapability>> {
    Ok(match sink {
        Some(sink) => Arc::new(
            StreamingOpenAiLlm::from_resolved(resolved, sink.clone())
                .context("build streaming stage LLM")?,
        ),
        None => Arc::new(OpenAiLlm::from_resolved(resolved).context("build buffered stage LLM")?),
    })
}

/// Builds the `/insight` pipeline as a runnable [`Orchestrator`], registered under
/// [`agent_pipeline_id`].
///
/// One LLM client is built and shared by every stage: the [`StreamingOpenAiLlm`] when `sink` is
/// `Some` (so every stage's tokens stream), else the buffered [`OpenAiLlm`]. Each stage's tools
/// are resolved from its config grant (see the module docs).
///
/// # Arguments
///
/// - `catalog`: the request's ONE tool-catalog snapshot — every MCP grant's handle, wire name and
///   schema come from it, and its servers' conventions
///   ([`ToolCatalog::conventions_text`]) are appended to the `fetcher`'s instruction (the
///   data-tool-bearing stage) when present.
/// - `fetcher_instruction` / `analyst_instruction` / `charter_instruction`: the three LLM stages'
///   system prompts, resolved at boot from `config.toml`'s `[prompts.*]` section.
/// - `fetcher_grant` / `charter_grant`: the config-driven tool grants for those stages.
/// - `resolved`: the fully-resolved LLM every stage runs on.
/// - `sink`: `Some` selects the streaming shape; `None` is fully buffered.
///
/// # Returns
///
/// Returns an [`Orchestrator`] holding exactly the `agent_pipeline_id()` pipeline.
///
/// # Errors
///
/// - a granted name is not in `catalog` (boot already checks every grant against the catalog);
/// - the vendor HTTP client could not be built from `resolved`;
/// - a pipeline stage reference failed to resolve (an internal wiring bug).
#[allow(clippy::too_many_arguments)]
pub fn build_insight_pipeline(
    catalog: &ToolCatalog,
    fetcher_instruction: &str,
    analyst_instruction: &str,
    charter_instruction: &str,
    fetcher_grant: &[String],
    charter_grant: &[String],
    resolved: &ResolvedLlm,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<Orchestrator> {
    build_chat_pipeline(
        agent_pipeline_id(),
        catalog,
        fetcher_instruction,
        analyst_instruction,
        charter_instruction,
        fetcher_grant,
        charter_grant,
        resolved,
        sink,
    )
}

/// Builds the `/ss-chat` pipeline as a runnable [`Orchestrator`], registered under
/// [`ss_chat_pipeline_id`].
///
/// The **same four-stage chat pipeline** as [`build_insight_pipeline`] — it shares the builder
/// below, so the two cannot drift — over the 星星電力 investor-platform tools instead of the
/// EV-charging ones. Everything that differs is an argument: the stage instructions
/// (`ss_*_system` prompts) and the fetcher's grant (`[ss_chat.grants]`, the six `ss_*` tools).
///
/// # Arguments
///
/// As for [`build_insight_pipeline`], except `fetcher_grant` / `charter_grant` come from
/// [`SsChatGrants`](crate::config::SsChatGrants) and the instructions from the `ss_*` prompt ids.
///
/// # Errors
///
/// As for [`build_insight_pipeline`]: a granted name absent from the catalog, an LLM client that
/// fails to build, or an unresolvable stage reference.
#[allow(clippy::too_many_arguments)]
pub fn build_ss_chat_pipeline(
    catalog: &ToolCatalog,
    fetcher_instruction: &str,
    analyst_instruction: &str,
    charter_instruction: &str,
    fetcher_grant: &[String],
    charter_grant: &[String],
    resolved: &ResolvedLlm,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<Orchestrator> {
    build_chat_pipeline(
        ss_chat_pipeline_id(),
        catalog,
        fetcher_instruction,
        analyst_instruction,
        charter_instruction,
        fetcher_grant,
        charter_grant,
        resolved,
        sink,
    )
}

/// The shared four-stage `fetcher → analyst → charter → finalizer` assembly behind both
/// [`build_insight_pipeline`] and [`build_ss_chat_pipeline`].
///
/// The two front doors differ only in their `id`, their stage instructions, and the fetcher's tool
/// grant — every structural decision (which stage gets the minimal-reasoning client, which stages
/// are `Intermediate`, which is terminal) lives here once so a change to one pipeline's shape can
/// never silently skip the other.
#[allow(clippy::too_many_arguments)]
fn build_chat_pipeline(
    id: PipelineId,
    catalog: &ToolCatalog,
    fetcher_instruction: &str,
    analyst_instruction: &str,
    charter_instruction: &str,
    fetcher_grant: &[String],
    charter_grant: &[String],
    resolved: &ResolvedLlm,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<Orchestrator> {
    // ── resolve each stage's config grant into concrete tools ──
    let fetcher_tools = build_stage_tools("fetcher", fetcher_grant, catalog)?;
    let charter_tools = build_stage_tools("charter", charter_grant, catalog)?;

    // ── two LLM clients (streaming or buffered per `sink`): the default for the reasoning stages,
    //    and a minimal-reasoning one for the mechanical `fetcher` (plan: cut the hidden reasoning
    //    budget that silently truncated tool-heavy stages) ──
    let llm = build_stage_llm(resolved, &sink).context("build chat pipeline LLM")?;
    let llm_low = build_stage_llm(&resolved.with_reasoning_effort(MECHANICAL_REASONING), &sink)
        .context("build minimal-reasoning chat pipeline LLM")?;

    // ── the fetcher instruction, composed with the MCP server's conventions when present ──
    let mut fetcher_cfg = fetcher_config(fetcher_instruction);
    fetcher_cfg.instruction = compose_fetcher_instruction(
        &fetcher_cfg.instruction,
        fetcher_grant,
        catalog,
        FetchTask::Chat,
    );

    // ── the four stages; upstream shapes are Intermediate, the finalizer is the terminal Final ──
    let fetcher: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &fetcher_cfg,
        llm_low, // mechanical fetch — minimal reasoning
        fetcher_tools,
        OutputShape::Intermediate,
    ));
    let analyst: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &analyst_config(analyst_instruction),
        llm.clone(),
        vec![], // the analyst only reasons over provided material
        OutputShape::Intermediate,
    ));
    let charter: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &charter_config(charter_instruction),
        llm, // chart selection is a judgment — keep the default reasoning budget
        charter_tools,
        OutputShape::Intermediate,
    ));
    let finalizer: Arc<dyn SubAgent> = Arc::new(Finalizer::default_stage());

    let agents: HashMap<SubAgentId, Arc<dyn SubAgent>> = [
        (SubAgentId("fetcher".into()), fetcher),
        (SubAgentId("analyst".into()), analyst),
        (SubAgentId("charter".into()), charter),
        (SubAgentId("finalizer".into()), finalizer),
    ]
    .into_iter()
    .collect();

    let pipeline = PipelineConfig {
        id,
        stages: vec![
            SubAgentId("fetcher".into()),
            SubAgentId("analyst".into()),
            SubAgentId("charter".into()),
            SubAgentId("finalizer".into()),
        ],
    };
    let stages = resolve_pipeline(&pipeline, &agents)
        .map_err(|e| anyhow!("resolve `{}` chat pipeline: {e}", pipeline.id.0))?;

    let mut orchestrator = Orchestrator::new();
    orchestrator.insert(pipeline.id, stages);
    Ok(orchestrator)
}

/// Builds the `/report` pipeline as a runnable [`Orchestrator`], registered under
/// [`report_pipeline_id`].
///
/// A four-stage `fetcher → analyst → composer → renderer` chain. The `fetcher` pulls the datacenter
/// data using the caller-provided report grant, the `analyst` writes the executive insight
/// narrative, the `composer` maps the data + narrative into a schema-validated
/// [`ReportData`](crate::agent::report::ReportData) via its built-in `emit_report` sink, and the
/// **terminal** pure-logic [`Renderer`] injects that `report.data` into the boot-loaded HTML
/// `template`, producing the `falcon-report` `Final` answer. The LLM never writes HTML.
///
/// Buffered/streaming is selected by `sink`, exactly as [`build_insight_pipeline`]: the three LLM
/// stages share one client, streaming their tokens onto `sink` when it is `Some`; the renderer is
/// pure logic and emits none of its own.
///
/// # Arguments
///
/// - `catalog`: as for [`build_insight_pipeline`].
/// - `fetcher_instruction` / `analyst_instruction` / `composer_instruction`: the three LLM stages'
///   system prompts, resolved at boot from `config.toml`'s `[prompts.*]` section.
/// - `fetcher_grant`: the datacenter tools the report fetcher may call after the report-specific
///   boot ceiling and the caller's permission intersection have been applied.
/// - `resolved`: the fully-resolved LLM every LLM stage runs on.
/// - `template`: the boot-loaded HTML template the renderer fills (its `__REPORT_DATA_JSON__`
///   placeholder is validated present at boot, see [`AppState::new`](crate::appstate::AppState)).
/// - `sink`: `Some` selects the streaming shape; `None` is fully buffered.
///
/// # Errors
///
/// As for [`build_insight_pipeline`]: a granted name absent from the catalog, an LLM client that
/// fails to build, or an unresolvable stage reference.
#[allow(clippy::too_many_arguments)]
pub fn build_report_pipeline(
    catalog: &ToolCatalog,
    fetcher_instruction: &str,
    analyst_instruction: &str,
    composer_instruction: &str,
    fetcher_grant: &[String],
    resolved: &ResolvedLlm,
    template: Arc<String>,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<Orchestrator> {
    // ── resolve each tool-bearing stage's grant into concrete tools ──
    let fetcher_tools = build_stage_tools("fetcher", fetcher_grant, catalog)?;
    // The composer's only tool is the built-in `emit_report` sink (code-backed, no MCP).
    let composer_tools = vec![code_tool(BuiltinTool::EmitReport)];

    // ── two LLM clients (streaming or buffered per `sink`): the default for the reasoning `analyst`,
    //    and a minimal-reasoning one for the mechanical `fetcher` + `composer`. The composer only
    //    transcribes fetched numbers into a fixed shape, so full reasoning was ~86% wasted output
    //    and the cause of the token-limit truncations. ──
    let llm = build_stage_llm(resolved, &sink).context("build report LLM")?;
    let llm_low = build_stage_llm(&resolved.with_reasoning_effort(MECHANICAL_REASONING), &sink)
        .context("build minimal-reasoning report LLM")?;

    // ── the fetcher instruction, composed with the MCP server's conventions when present ──
    let mut fetcher_cfg = fetcher_config(fetcher_instruction);
    fetcher_cfg.instruction = compose_fetcher_instruction(
        &fetcher_cfg.instruction,
        fetcher_grant,
        catalog,
        FetchTask::Report,
    );

    // ── the four stages; upstream shapes are Intermediate, the renderer is the terminal Final ──
    let fetcher: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &fetcher_cfg,
        llm_low.clone(), // mechanical fetch — minimal reasoning
        fetcher_tools,
        OutputShape::Intermediate,
    ));
    let analyst: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &report_analyst_config(analyst_instruction),
        llm,    // the analyst genuinely reasons — keep the default budget
        vec![], // the analyst only reasons over provided material
        OutputShape::Intermediate,
    ));
    let composer: Arc<dyn SubAgent> = Arc::new(
        ConfiguredAgent::new(
            &report_composer_config(composer_instruction),
            llm_low, // mechanical transcription — minimal reasoning
            composer_tools,
            OutputShape::Intermediate,
        )
        // The composer's whole job is the `emit_report` sink. Require its output so a model that
        // ends without calling the tool is retried, and ultimately fails *here* (not cryptically at
        // the renderer) if it never produces `report.data`.
        .with_required_output(ArtifactKey::report_data()),
    );
    let renderer: Arc<dyn SubAgent> = Arc::new(Renderer::with_template(template));

    let agents: HashMap<SubAgentId, Arc<dyn SubAgent>> = [
        (SubAgentId("fetcher".into()), fetcher),
        (SubAgentId("analyst".into()), analyst),
        (SubAgentId("composer".into()), composer),
        (SubAgentId("renderer".into()), renderer),
    ]
    .into_iter()
    .collect();

    let pipeline = PipelineConfig {
        id: report_pipeline_id(),
        stages: vec![
            SubAgentId("fetcher".into()),
            SubAgentId("analyst".into()),
            SubAgentId("composer".into()),
            SubAgentId("renderer".into()),
        ],
    };
    let stages = resolve_pipeline(&pipeline, &agents)
        .map_err(|e| anyhow!("resolve report pipeline: {e}"))?;

    let mut orchestrator = Orchestrator::new();
    orchestrator.insert(pipeline.id, stages);
    Ok(orchestrator)
}

/// Assembles the **`/ss-report`** pipeline: `fetcher → analyst → composer → renderer`.
///
/// [`build_report_pipeline`]'s sibling, and deliberately the same four stages in the same order:
/// the `fetcher` pulls the 星星電力 investor-platform data with the caller-provided grant, the
/// `analyst` writes the executive narrative, the `composer` maps data + narrative into a
/// schema-validated [`SsReportData`](crate::agent::ss_report::SsReportData) via its built-in
/// `emit_ss_report` sink, and the **terminal** pure-logic [`Renderer`] injects that
/// `ss_report.data` into the boot-loaded SS HTML `template`. The LLM never writes HTML.
///
/// Three things differ from the starcharger report, all of them arguments or data rather than
/// structure — which is the point of the sub-agent decomposition:
///
/// - the stage prompts (`ss_report_*`, investor-platform framing);
/// - the tool grant (the six `ss_*` tools);
/// - the payload protocol and its template — section-shaped rather than period-shaped, because
///   four of the six SS tools return a current-stage snapshot with no time axis
///   (see [`crate::agent::ss_report`]).
///
/// # Arguments
///
/// - `catalog`: as for [`build_insight_pipeline`].
/// - `fetcher_instruction` / `analyst_instruction` / `composer_instruction`: the three LLM stages'
///   system prompts, resolved at boot from `config.toml`'s `[prompts.*]` section.
/// - `fetcher_grant`: the `ss_*` tools the report fetcher may call, after the SS report ceiling and
///   the caller's permission intersection have been applied.
/// - `sweep_all_tools`: whether this turn is a **report** turn, in which case the fetcher is told
///   outright to call every granted tool. Passed in rather than inferred because the caller
///   (`select_ss_report_pipeline`) is what reads the request's report keywords — see
///   [`report_sweep_directive`] for why the sweep has to be an instruction and not a hope.
/// - `resolved`: the fully-resolved LLM every LLM stage runs on.
/// - `template`: the boot-loaded SS HTML template (its `__REPORT_DATA_JSON__` placeholder is
///   validated present at boot, see [`AppState::new`](crate::appstate::AppState)).
/// - `sink`: `Some` selects the streaming shape; `None` is fully buffered.
///
/// # Errors
///
/// As for [`build_report_pipeline`]: a granted name absent from the catalog, an LLM client that
/// fails to build, or an unresolvable stage reference.
#[allow(clippy::too_many_arguments)]
pub fn build_ss_report_pipeline(
    catalog: &ToolCatalog,
    fetcher_instruction: &str,
    analyst_instruction: &str,
    composer_instruction: &str,
    fetcher_grant: &[String],
    sweep_all_tools: bool,
    resolved: &ResolvedLlm,
    template: Arc<String>,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<Orchestrator> {
    // ── resolve each tool-bearing stage's grant into concrete tools ──
    let fetcher_tools = build_stage_tools("fetcher", fetcher_grant, catalog)?;
    // The composer's only tool is the built-in `emit_ss_report` sink (code-backed, no MCP).
    let composer_tools = vec![code_tool(BuiltinTool::EmitSsReport)];

    // ── the reasoning analyst on the default budget; the mechanical fetcher + composer lowered.
    //    Same split, and same reasoning, as `build_report_pipeline`: the composer transcribes
    //    fetched numbers into a fixed shape, so full reasoning is wasted output and the direct
    //    cause of token-limit truncations on a payload this wide. ──
    let llm = build_stage_llm(resolved, &sink).context("build ss report LLM")?;
    let llm_low = build_stage_llm(&resolved.with_reasoning_effort(MECHANICAL_REASONING), &sink)
        .context("build minimal-reasoning ss report LLM")?;

    // ── the fetcher instruction, composed with the MCP conventions and this turn's task ──
    let mut fetcher_cfg = fetcher_config(fetcher_instruction);
    fetcher_cfg.instruction = compose_fetcher_instruction(
        &fetcher_cfg.instruction,
        fetcher_grant,
        catalog,
        if sweep_all_tools {
            FetchTask::Report
        } else {
            FetchTask::Chat
        },
    );

    // ── the four stages; upstream shapes are Intermediate, the renderer is the terminal Final ──
    let fetcher: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &fetcher_cfg,
        llm_low.clone(), // mechanical fetch — minimal reasoning
        fetcher_tools,
        OutputShape::Intermediate,
    ));
    let analyst: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &ss_report_analyst_config(analyst_instruction),
        llm,    // the analyst genuinely reasons — keep the default budget
        vec![], // the analyst only reasons over provided material
        OutputShape::Intermediate,
    ));
    let composer: Arc<dyn SubAgent> = Arc::new(
        ConfiguredAgent::new(
            &ss_report_composer_config(composer_instruction),
            llm_low, // mechanical transcription — minimal reasoning
            composer_tools,
            OutputShape::Intermediate,
        )
        // The composer's whole job is the `emit_ss_report` sink. Require its output so a model that
        // ends without calling the tool is retried, and ultimately fails *here* (not cryptically at
        // the renderer) if it never produces `ss_report.data`.
        .with_required_output(ArtifactKey::ss_report_data()),
    );
    let renderer: Arc<dyn SubAgent> = Arc::new(Renderer::with_ss_template(template));

    let agents: HashMap<SubAgentId, Arc<dyn SubAgent>> = [
        (SubAgentId("fetcher".into()), fetcher),
        (SubAgentId("analyst".into()), analyst),
        (SubAgentId("composer".into()), composer),
        (SubAgentId("renderer".into()), renderer),
    ]
    .into_iter()
    .collect();

    let pipeline = PipelineConfig {
        id: ss_report_pipeline_id(),
        stages: vec![
            SubAgentId("fetcher".into()),
            SubAgentId("analyst".into()),
            SubAgentId("composer".into()),
            SubAgentId("renderer".into()),
        ],
    };
    let stages = resolve_pipeline(&pipeline, &agents)
        .map_err(|e| anyhow!("resolve ss report pipeline: {e}"))?;

    let mut orchestrator = Orchestrator::new();
    orchestrator.insert(pipeline.id, stages);
    Ok(orchestrator)
}

/// The pipeline id the greeting pipeline is registered under.
pub fn greeting_pipeline_id() -> PipelineId {
    PipelineId("greeting".into())
}

/// Builds the greeting pipeline as a runnable [`Orchestrator`], registered under
/// [`greeting_pipeline_id`].
///
/// A two-stage `fetcher → analyst` chain, always **buffered** (greetings are produced by a
/// boot-time background task, not streamed): the fetcher pulls a broad datacenter snapshot with its
/// granted tools, and the **terminal** analyst turns that material into one short C-suite greeting
/// — its model message *is* the `Final` answer. There is no charter/finalizer: a greeting has no
/// charts.
///
/// # Arguments
///
/// - `catalog`: as for [`build_insight_pipeline`].
/// - `fetcher_grant`: the datacenter tools the boot-time greeting fetcher may call. Greeting is a
///   separate boot-time path and is intentionally not identity-scoped by this slice.
/// - `fetcher_instruction` / `analyst_instruction`: the two greeting stage prompts.
/// - `resolved`: the fully-resolved LLM both stages run on.
///
/// # Errors
///
/// As for [`build_insight_pipeline`]: a granted name absent from the catalog, an LLM client that
/// fails to build, or an unresolvable stage reference.
pub fn build_greeting_pipeline(
    catalog: &ToolCatalog,
    fetcher_grant: &[String],
    fetcher_instruction: &str,
    analyst_instruction: &str,
    resolved: &ResolvedLlm,
) -> Result<Orchestrator> {
    let fetcher_tools = build_stage_tools("fetcher", fetcher_grant, catalog)?;
    // Buffered (greetings are boot-time, not streamed): the default client for the reasoning
    // analyst, a minimal-reasoning one for the mechanical fetcher.
    let llm: Arc<dyn LlmCapability> =
        Arc::new(OpenAiLlm::from_resolved(resolved).context("build greeting LLM")?);
    let llm_low: Arc<dyn LlmCapability> = Arc::new(
        OpenAiLlm::from_resolved(&resolved.with_reasoning_effort(MECHANICAL_REASONING))
            .context("build minimal-reasoning greeting LLM")?,
    );

    let fetcher_cfg = SubAgentConfig {
        id: SubAgentId("fetcher".into()),
        instruction: compose_fetcher_instruction(
            fetcher_instruction,
            fetcher_grant,
            catalog,
            FetchTask::Chat,
        ),
        llm: None,
        tools: vec![],
        accepts: vec![PayloadKind::Initial],
        output: None,
        capture_message: false, // tool-only stage — its note is throwaway
    };
    let analyst_cfg = SubAgentConfig {
        id: SubAgentId("analyst".into()),
        instruction: analyst_instruction.to_string(),
        llm: None,
        tools: vec![],
        accepts: vec![PayloadKind::Intermediate],
        output: None,
        capture_message: false, // terminal — its message *is* the greeting (the Final answer)
    };

    let fetcher: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &fetcher_cfg,
        llm_low, // mechanical fetch — minimal reasoning
        fetcher_tools,
        OutputShape::Intermediate,
    ));
    let analyst: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &analyst_cfg,
        llm,    // the greeting writer reasons over the snapshot — keep the default budget
        vec![], // the analyst writes from provided material; no tools
        OutputShape::Final,
    ));

    let agents: HashMap<SubAgentId, Arc<dyn SubAgent>> = [
        (SubAgentId("fetcher".into()), fetcher),
        (SubAgentId("analyst".into()), analyst),
    ]
    .into_iter()
    .collect();

    let pipeline = PipelineConfig {
        id: greeting_pipeline_id(),
        stages: vec![SubAgentId("fetcher".into()), SubAgentId("analyst".into())],
    };
    let stages = resolve_pipeline(&pipeline, &agents)
        .map_err(|e| anyhow!("resolve greeting pipeline: {e}"))?;

    let mut orchestrator = Orchestrator::new();
    orchestrator.insert(pipeline.id, stages);
    Ok(orchestrator)
}

/// Appends the catalog's server conventions ([`ToolCatalog::conventions_text`]) to a tool-bearing
/// stage's instruction. Returns the instruction unchanged when there are none. With the one
/// shipped server this is that server's instructions, exactly as before the catalog (T07 renders
/// conventions per stage instead).
fn compose_with_mcp(instruction: &str, conventions: Option<&str>) -> String {
    match conventions.filter(|s| !s.trim().is_empty()) {
        Some(instr) => {
            format!("{instruction}\n\n# MCP server conventions (apply to all tools)\n{instr}")
        }
        None => instruction.to_string(),
    }
}

/// What the fetcher is fetching *for* — the one thing that changes how hard its grant binds.
///
/// A chat turn should fetch the minimum the question needs; a report turn must sweep the whole
/// grant, because the report template renders a fixed set of charts and tables whose data comes
/// from *different* tools. The pipeline builder knows which it is, so the fetcher is told outright
/// instead of being left to infer it from the user's wording.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FetchTask {
    /// A conversational / insight turn: fetch only what the question needs.
    Chat,
    /// A report turn: every granted tool feeds a section of the template.
    Report,
}

/// Append the concrete per-pipeline data-tool grant to the fetcher's instruction.
///
/// The checked-in prompt deliberately contains no closed list of tool names: `/report` may be
/// narrowed per request and the same builder is also used by the greeting pipeline. Listing the
/// effective grant here keeps the model's instructions aligned with the tools actually exposed by
/// `build_stage_tools`.
///
/// `task` decides how the grant binds — see [`FetchTask`] and [`report_sweep_directive`].
fn compose_fetcher_instruction(
    instruction: &str,
    grant: &[String],
    catalog: &ToolCatalog,
    task: FetchTask,
) -> String {
    let granted = dedup_grant(grant);
    let grant_text = if granted.is_empty() {
        "No data tools are granted for this turn. Do not make a tool call.".to_string()
    } else {
        let names = granted
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ");
        match task {
            FetchTask::Chat => format!(
                "For this turn you may call only these granted data tools: {names}. Fetch only what \
                 the question needs; never call a tool that is not listed."
            ),
            FetchTask::Report => format!(
                "For this turn you may call only these granted data tools: {names}.\n\n{}",
                report_sweep_directive(granted.len())
            ),
        }
    };
    compose_with_mcp(
        &format!("{instruction}\n\n## Per-turn tool grant\n{grant_text}"),
        catalog.conventions_text().as_deref(),
    )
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

/// Resolves one stage's config grant into concrete [`Tool`]s from `catalog` (§ module docs).
///
/// # Errors
///
/// A granted name the catalog does not have — boot checks every grant against the catalog, so
/// this is a request racing a newer catalog (T08) or a wiring bug.
fn build_stage_tools(
    stage: &str,
    grant: &[String],
    catalog: &ToolCatalog,
) -> Result<Vec<Box<dyn Tool>>> {
    dedup_grant(grant)
        .iter()
        .map(|name| build_tool(stage, name, catalog))
        .collect()
}

/// `grant` de-duplicated in first-seen order.
pub(crate) fn dedup_grant(grant: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    grant
        .iter()
        .filter(|name| seen.insert(name.as_str()))
        .cloned()
        .collect()
}

/// Builds one granted tool from the catalog: the built-in sink a built-in name names, else the
/// MCP tool — its server's handle, its wire name, its schema — filling the `{stage}.{name}` slot.
fn build_tool(stage: &str, name: &str, catalog: &ToolCatalog) -> Result<Box<dyn Tool>> {
    match catalog.lookup(name) {
        Some(CatalogTool::Builtin(builtin)) => Ok(code_tool(builtin)),
        Some(CatalogTool::Mcp(entry)) => {
            let (handle, wire) = catalog
                .route(name)
                .ok_or_else(|| anyhow!("tool `{name}` has no server in the catalog"))?;
            Ok(Box::new(McpTool::from_name(
                handle,
                name, // model-facing, prefixed
                wire, // the server's own name, sent on the wire only
                entry.description(),
                entry.parameters().clone(),
                ArtifactKey::new(stage, name), // a distinct slot per tool: `{stage}.{name}`
            )))
        }
        None => Err(anyhow!(
            "a grant names tool `{name}`, which is not in the tool catalog"
        )),
    }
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
mod tests {
    use super::*;
    use crate::mcp_error_taint::guarded;
    use crate::test_support::stub_mcp_with_tools;

    fn names(grant: &[&str]) -> Vec<String> {
        grant.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn dedup_grant_keeps_first_seen_order() {
        assert_eq!(
            dedup_grant(&names(&["b", "a", "b", "c", "a"])),
            names(&["b", "a", "c"])
        );
    }

    /// D10: with `datacenter` and `eng` both advertising `emit_chart`, `emit_report` and
    /// `emit_ss_report`, every stage's built-in name still resolves to the Rust sink, and the
    /// upstream ones exist only under their prefixes.
    #[tokio::test]
    async fn a_builtin_name_is_always_the_builtin_even_when_a_server_advertises_it() {
        guarded(async {
            let session =
                stub_mcp_with_tools(["emit_chart", "emit_report", "emit_ss_report"]).await;
            let catalog = &session.catalog;
            for builtin in BuiltinTool::ALL {
                for stage in ["fetcher", "charter", "composer"] {
                    let tool = build_tool(stage, builtin.name(), catalog).expect("resolves");
                    let sink = code_tool(builtin);
                    assert_eq!(tool.schema().name, builtin.name());
                    assert_eq!(tool.schema().description, sink.schema().description);
                    assert_eq!(tool.target(), sink.target(), "{stage}: {}", builtin.name());
                }
                let prefixed = format!("datacenter__{}", builtin.name());
                let upstream = build_tool("fetcher", &prefixed, catalog).expect("resolves");
                assert_eq!(upstream.schema().name, prefixed);
                assert_eq!(upstream.target(), ArtifactKey::new("fetcher", &prefixed));
            }
        })
        .await;
    }

    /// An MCP grant becomes an `McpTool` under the prefixed name, filling `{stage}.{prefixed}`,
    /// and its call reaches its own server under the wire name.
    #[tokio::test]
    async fn an_mcp_grant_is_named_and_keyed_by_its_prefixed_name_and_routes_to_its_server() {
        guarded(async {
            let session = stub_mcp_with_tools(["bill_revenue"]).await;
            let tools = build_stage_tools(
                "fetcher",
                &names(&["eng__bill_revenue", "datacenter__bill_revenue"]),
                &session.catalog,
            )
            .expect("both resolve");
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
    async fn a_grant_missing_from_the_catalog_fails_to_build() {
        guarded(async {
            let session = stub_mcp_with_tools(["bill_revenue"]).await;
            let err = build_stage_tools("fetcher", &names(&["datacenter__nope"]), &session.catalog)
                .err()
                .expect("not in the catalog");
            assert!(err.to_string().contains("datacenter__nope"), "{err}");
        })
        .await;
    }

    #[tokio::test]
    async fn fetcher_instruction_lists_only_the_effective_grant() {
        guarded(async {
            let session = stub_mcp_with_tools(["bill_revenue", "member_analysis"]).await;
            let narrowed = compose_fetcher_instruction(
                "base instruction",
                &names(&["datacenter__bill_revenue"]),
                &session.catalog,
                FetchTask::Chat,
            );
            assert!(narrowed.contains("`datacenter__bill_revenue`"));
            assert!(!narrowed.contains("member_analysis"));
            assert!(
                !narrowed.contains("MCP server conventions"),
                "the stubs send none"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn a_report_turn_orders_the_fetcher_to_sweep_every_granted_tool() {
        guarded(async {
            let session = stub_mcp_with_tools(["bill_revenue", "member_analysis"]).await;
            let grant = names(&["datacenter__bill_revenue", "datacenter__member_analysis"]);
            let report = compose_fetcher_instruction(
                "base instruction",
                &grant,
                &session.catalog,
                FetchTask::Report,
            );
            // The count is spelled out, so "every one of them" is checkable by the model itself.
            assert!(report.contains("every one of the 2 granted tools"));
            assert!(report.contains("REPORT request"));
            // …and the coverage the fixed template needs is named, not left to inference.
            assert!(report.contains("live stations and chargers"));

            // A chat turn keeps the narrow-fetch instruction and never sees the sweep.
            let chat = compose_fetcher_instruction(
                "base instruction",
                &grant,
                &session.catalog,
                FetchTask::Chat,
            );
            assert!(chat.contains("Fetch only what the question needs"));
            assert!(!chat.contains("REPORT request"));
        })
        .await;
    }

    /// The single-server conventions reach the fetcher exactly as before the catalog: the
    /// server's instructions, under the same heading, after the grant.
    #[test]
    fn conventions_are_appended_under_the_same_heading() {
        assert_eq!(
            compose_with_mcp("base", Some("use UTC")),
            "base\n\n# MCP server conventions (apply to all tools)\nuse UTC"
        );
        assert_eq!(compose_with_mcp("base", Some("  ")), "base");
        assert_eq!(compose_with_mcp("base", None), "base");
    }
}
