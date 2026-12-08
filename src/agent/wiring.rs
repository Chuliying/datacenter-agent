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
//! Each tool-bearing stage's grant is resolved exactly once, into a
//! [`StageToolset`](crate::agent::toolset::StageToolset): the stage's tool array, the fetcher's
//! grant sentence and the conventions block all come from that one value.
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

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};

use crate::agent::config::{
    OutputShape, PipelineConfig, PipelineId, ReasoningEffort, ResolvedLlm, SubAgentConfig,
    SubAgentId,
};
use crate::agent::engine::{resolve_pipeline, ConfiguredAgent, Orchestrator, SubAgent};
use crate::agent::events::EventSink;
use crate::agent::llm::{OpenAiLlm, StreamingOpenAiLlm};
use crate::agent::payload::{ArtifactKey, LlmCapability, PayloadKind};
use crate::agent::pipeline::{
    agent_pipeline_id, analyst_config, charter_config, fetcher_config, report_analyst_config,
    report_composer_config, report_pipeline_id, ss_chat_pipeline_id, ss_report_analyst_config,
    ss_report_composer_config, ss_report_pipeline_id, Finalizer, Renderer,
};
use crate::agent::toolset::{FetchTask, StageToolset};
use crate::tool_catalog::{BuiltinTool, ToolCatalog};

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
/// - `catalog`: the request's ONE tool-catalog snapshot. Each tool-bearing stage's grant is
///   resolved against it once ([`StageToolset::resolve`]); that toolset gives the stage its tool
///   array, the `fetcher`'s grant sentence, and the conventions of the servers whose tools the
///   stage holds.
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
    build_insight_with_engineering_timing(
        catalog,
        fetcher_instruction,
        analyst_instruction,
        charter_instruction,
        fetcher_grant,
        charter_grant,
        resolved,
        sink,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_insight_with_engineering_timing(
    catalog: &ToolCatalog,
    fetcher_instruction: &str,
    analyst_instruction: &str,
    charter_instruction: &str,
    fetcher_grant: &[String],
    charter_grant: &[String],
    resolved: &ResolvedLlm,
    sink: Option<Arc<dyn EventSink>>,
    timing: Option<crate::starcharger_engineering::Timing>,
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
        timing,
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
        None,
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
    timing: Option<crate::starcharger_engineering::Timing>,
) -> Result<Orchestrator> {
    // ── resolve each tool-bearing stage's grant once: its tools, grant sentence, conventions ──
    let fetcher_set = StageToolset::resolve(catalog, fetcher_grant)?;
    let charter_set = StageToolset::resolve(catalog, charter_grant)?;

    // ── two LLM clients (streaming or buffered per `sink`): the default for the reasoning stages,
    //    and a minimal-reasoning one for the mechanical `fetcher` (plan: cut the hidden reasoning
    //    budget that silently truncated tool-heavy stages) ──
    let llm = build_stage_llm(resolved, &sink).context("build chat pipeline LLM")?;
    let llm_low = build_stage_llm(&resolved.with_reasoning_effort(MECHANICAL_REASONING), &sink)
        .context("build minimal-reasoning chat pipeline LLM")?;

    // ── each tool-bearing stage's instruction, from its own toolset ──
    let mut fetcher_cfg = fetcher_config(fetcher_instruction);
    fetcher_cfg.instruction =
        fetcher_set.fetcher_instruction(&fetcher_cfg.instruction, FetchTask::Chat);
    let mut charter_cfg = charter_config(charter_instruction);
    charter_cfg.instruction = charter_set.stage_instruction(&charter_cfg.instruction);

    // ── the four stages; upstream shapes are Intermediate, the finalizer is the terminal Final ──
    let fetcher: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &fetcher_cfg,
        llm_low, // mechanical fetch — minimal reasoning
        fetcher_set.tool_array_with_timing("fetcher", timing),
        OutputShape::Intermediate,
    ));
    let analyst: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &analyst_config(analyst_instruction),
        llm.clone(),
        vec![], // the analyst only reasons over provided material
        OutputShape::Intermediate,
    ));
    let charter: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &charter_cfg,
        llm, // chart selection is a judgment — keep the default reasoning budget
        charter_set.tool_array("charter"),
        OutputShape::Intermediate,
    ));
    let finalizer: Arc<dyn SubAgent> =
        Arc::new(Finalizer::default_stage().with_engineering_notes(timing.is_some()));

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
    // ── resolve each tool-bearing stage's grant once: its tools, grant sentence, conventions ──
    let fetcher_set = StageToolset::resolve(catalog, fetcher_grant)?;
    // The composer's only tool is the built-in `emit_report` sink (code-backed, no MCP).
    let composer_set = StageToolset::resolve(catalog, &[BuiltinTool::EmitReport.name().into()])?;

    // ── two LLM clients (streaming or buffered per `sink`): the default for the reasoning `analyst`,
    //    and a minimal-reasoning one for the mechanical `fetcher` + `composer`. The composer only
    //    transcribes fetched numbers into a fixed shape, so full reasoning was ~86% wasted output
    //    and the cause of the token-limit truncations. ──
    let llm = build_stage_llm(resolved, &sink).context("build report LLM")?;
    let llm_low = build_stage_llm(&resolved.with_reasoning_effort(MECHANICAL_REASONING), &sink)
        .context("build minimal-reasoning report LLM")?;

    // ── each tool-bearing stage's instruction, from its own toolset ──
    let mut fetcher_cfg = fetcher_config(fetcher_instruction);
    fetcher_cfg.instruction =
        fetcher_set.fetcher_instruction(&fetcher_cfg.instruction, FetchTask::Report);
    let mut composer_cfg = report_composer_config(composer_instruction);
    composer_cfg.instruction = composer_set.stage_instruction(&composer_cfg.instruction);

    // ── the four stages; upstream shapes are Intermediate, the renderer is the terminal Final ──
    let fetcher: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &fetcher_cfg,
        llm_low.clone(), // mechanical fetch — minimal reasoning
        fetcher_set.tool_array("fetcher"),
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
            &composer_cfg,
            llm_low, // mechanical transcription — minimal reasoning
            composer_set.tool_array("composer"),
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
    // ── resolve each tool-bearing stage's grant once: its tools, grant sentence, conventions ──
    let fetcher_set = StageToolset::resolve(catalog, fetcher_grant)?;
    // The composer's only tool is the built-in `emit_ss_report` sink (code-backed, no MCP).
    let composer_set = StageToolset::resolve(catalog, &[BuiltinTool::EmitSsReport.name().into()])?;

    // ── the reasoning analyst on the default budget; the mechanical fetcher + composer lowered.
    //    Same split, and same reasoning, as `build_report_pipeline`: the composer transcribes
    //    fetched numbers into a fixed shape, so full reasoning is wasted output and the direct
    //    cause of token-limit truncations on a payload this wide. ──
    let llm = build_stage_llm(resolved, &sink).context("build ss report LLM")?;
    let llm_low = build_stage_llm(&resolved.with_reasoning_effort(MECHANICAL_REASONING), &sink)
        .context("build minimal-reasoning ss report LLM")?;

    // ── each tool-bearing stage's instruction, from its own toolset and this turn's task ──
    let mut fetcher_cfg = fetcher_config(fetcher_instruction);
    fetcher_cfg.instruction = fetcher_set.fetcher_instruction(
        &fetcher_cfg.instruction,
        if sweep_all_tools {
            FetchTask::Report
        } else {
            FetchTask::Chat
        },
    );
    let mut composer_cfg = ss_report_composer_config(composer_instruction);
    composer_cfg.instruction = composer_set.stage_instruction(&composer_cfg.instruction);

    // ── the four stages; upstream shapes are Intermediate, the renderer is the terminal Final ──
    let fetcher: Arc<dyn SubAgent> = Arc::new(ConfiguredAgent::new(
        &fetcher_cfg,
        llm_low.clone(), // mechanical fetch — minimal reasoning
        fetcher_set.tool_array("fetcher"),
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
            &composer_cfg,
            llm_low, // mechanical transcription — minimal reasoning
            composer_set.tool_array("composer"),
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
    let fetcher_set = StageToolset::resolve(catalog, fetcher_grant)?;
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
        instruction: fetcher_set.fetcher_instruction(fetcher_instruction, FetchTask::Chat),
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
        fetcher_set.tool_array("fetcher"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::config::Provider;
    use crate::agent::events::test_support::CollectingSink;
    use crate::agent::payload::{AgentPayload, InitialPrompt};
    use crate::mcp_error_taint::guarded;
    use crate::test_support::{stub_mcp_with_conventions, ScriptedChatCompletions};

    fn names(grant: &[&str]) -> Vec<String> {
        grant.iter().map(|name| (*name).to_string()).collect()
    }

    fn resolved_at(base_url: &str) -> ResolvedLlm {
        ResolvedLlm {
            provider: Provider::OpenRouter,
            base_url: base_url.to_string(),
            model: "test/model".into(),
            temperature: 0.2,
            top_p: 0.1,
            max_tokens: 256,
            api_key: Some("sk-test".into()),
            reasoning_effort: None,
            app_url: None,
            app_title: None,
        }
    }

    /// Each request the model was sent: its system prompt and its tool array's names.
    fn stage_requests(llm: &ScriptedChatCompletions) -> Vec<(String, Vec<String>)> {
        llm.request_bodies()
            .iter()
            .map(|body| serde_json::from_str::<serde_json::Value>(body).expect("JSON body"))
            .map(|body| {
                let system = body["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|message| message["role"] == "system")
                    .and_then(|message| message["content"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let tools = body["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
                    .collect();
                (system, tools)
            })
            .collect()
    }

    /// The real `/insight` pipeline over two servers that both sent conventions: the fetcher,
    /// granted only `datacenter` tools, is shown `datacenter`'s conventions under its heading and
    /// nothing of `eng`'s; the charter, holding only `emit_chart`, is shown no conventions. Granted
    /// an `eng` tool too, the fetcher gets `eng`'s block as well — so the absence is the grant's
    /// doing, not the stub's.
    #[tokio::test]
    async fn a_built_stage_shows_only_the_conventions_of_servers_it_holds_tools_of() {
        guarded(async {
            let session = stub_mcp_with_conventions(
                ["bill_revenue", "member_analysis"],
                [Some("DC-CONVENTIONS"), Some("ENG-CONVENTIONS")],
            )
            .await;
            for (fetcher_grant, eng_shown) in [
                (
                    names(&["datacenter__bill_revenue", "datacenter__member_analysis"]),
                    false,
                ),
                (
                    names(&["datacenter__bill_revenue", "eng__member_analysis"]),
                    true,
                ),
            ] {
                let llm = ScriptedChatCompletions::start();
                let orchestrator = build_insight_pipeline(
                    &session.catalog,
                    "FETCHER",
                    "ANALYST",
                    "CHARTER",
                    &fetcher_grant,
                    &names(&["emit_chart"]),
                    &resolved_at(&llm.base_url),
                    Some(Arc::new(CollectingSink::new())),
                )
                .expect("the pipeline builds");
                orchestrator
                    .run(
                        &crate::agent::pipeline::agent_pipeline_id(),
                        AgentPayload::Initial(InitialPrompt {
                            prompt: "revenue?".into(),
                            history: Vec::new(),
                            now: chrono::DateTime::parse_from_rfc3339("2026-12-07T09:00:00+08:00")
                                .expect("a valid instant"),
                        }),
                    )
                    .await
                    .expect("the pipeline runs");
                let requests = stage_requests(&llm);
                let fetcher = requests
                    .iter()
                    .find(|(system, _)| system.contains("FETCHER"))
                    .expect("a fetcher request");
                assert_eq!(fetcher.1, fetcher_grant, "the fetcher's tool array");
                assert_eq!(granted_list(&fetcher.0), fetcher.1, "{}", fetcher.0);
                for server in ["datacenter", "eng"] {
                    let own: Vec<String> = fetcher
                        .1
                        .iter()
                        .filter(|name| name.starts_with(&format!("{server}__")))
                        .cloned()
                        .collect();
                    assert_eq!(heading_list(&fetcher.0, server), own, "{}", fetcher.0);
                }
                assert!(
                    fetcher.0.contains("## Server `datacenter`"),
                    "{}",
                    fetcher.0
                );
                assert!(fetcher.0.contains("DC-CONVENTIONS"), "{}", fetcher.0);
                assert_eq!(
                    fetcher.0.contains("## Server `eng`"),
                    eng_shown,
                    "{}",
                    fetcher.0
                );
                assert_eq!(
                    fetcher.0.contains("ENG-CONVENTIONS"),
                    eng_shown,
                    "{}",
                    fetcher.0
                );
                let charter = requests
                    .iter()
                    .find(|(system, _)| system.contains("CHARTER"))
                    .expect("a charter request");
                assert_eq!(charter.1, vec!["emit_chart".to_string()]);
                assert!(
                    !charter.0.contains("# MCP server conventions"),
                    "{}",
                    charter.0
                );
                assert!(!charter.0.contains("CONVENTIONS"), "{}", charter.0);
            }
        })
        .await;
    }

    /// The backticked names of a grant sentence (`… granted data tools: `a`, `b`.`), in order.
    fn granted_list(system: &str) -> Vec<String> {
        system
            .split("granted data tools: ")
            .nth(1)
            .and_then(|rest| rest.split(".\n").next())
            .and_then(|rest| rest.split(". ").next())
            .map(backticked_names)
            .unwrap_or_default()
    }

    /// The names `server`'s conventions heading lists (empty when there is no heading).
    fn heading_list(system: &str, server: &str) -> Vec<String> {
        system
            .split(&format!("## Server `{server}`"))
            .nth(1)
            .and_then(|rest| rest.split("hold this turn: ").nth(1))
            .and_then(|rest| rest.split(".\n").next())
            .map(backticked_names)
            .unwrap_or_default()
    }

    fn backticked_names(list: &str) -> Vec<String> {
        list.split(", ")
            .map(|name| name.trim_matches('`').to_string())
            .collect()
    }

    fn initial(prompt: &str) -> AgentPayload {
        AgentPayload::Initial(InitialPrompt {
            prompt: prompt.into(),
            history: Vec::new(),
            now: chrono::DateTime::parse_from_rfc3339("2026-12-07T09:00:00+08:00")
                .expect("a valid instant"),
        })
    }

    /// The request whose system prompt carries `marker`.
    fn stage<'a>(requests: &'a [(String, Vec<String>)], marker: &str) -> &'a (String, Vec<String>) {
        requests
            .iter()
            .find(|(system, _)| system.contains(marker))
            .unwrap_or_else(|| panic!("no request for {marker}"))
    }

    /// A fetcher request: its tool array is `grant`, its grant sentence names exactly that array,
    /// and it carries the REPORT sweep directive (counting the grant) iff `report`, the chat
    /// sentence otherwise.
    fn assert_fetcher(fetcher: &(String, Vec<String>), grant: &[String], report: bool) {
        let (system, tools) = fetcher;
        assert_eq!(tools, grant, "the fetcher's tool array");
        assert_eq!(&granted_list(system), tools, "{system}");
        let sweep = format!("every one of the {} granted tools", grant.len());
        assert_eq!(system.contains(&sweep), report, "{system}");
        assert_eq!(
            system.contains("This turn is a REPORT request"),
            report,
            "{system}"
        );
        assert_eq!(
            system.contains("Fetch only what the question needs"),
            !report,
            "{system}"
        );
    }

    async fn two_server_session() -> crate::test_support::StubMcpSession {
        stub_mcp_with_conventions(
            ["bill_revenue", "member_analysis", "ss_sunshine_hours"],
            [Some("DC-CONVENTIONS"), Some("ENG-CONVENTIONS")],
        )
        .await
    }

    /// T07 close-out B: the real `/report` pipeline's fetcher is sent the REPORT sweep directive
    /// counting its grant, and its tool array is the grant (building it with `FetchTask::Chat`
    /// fails this test).
    #[tokio::test]
    async fn the_report_fetcher_is_sent_the_sweep_directive_and_its_grant() {
        guarded(async {
            let session = two_server_session().await;
            let llm = ScriptedChatCompletions::start();
            let grant = names(&["datacenter__bill_revenue", "datacenter__member_analysis"]);
            let orchestrator = build_report_pipeline(
                &session.catalog,
                "FETCHER",
                "ANALYST",
                "COMPOSER",
                &grant,
                &resolved_at(&llm.base_url),
                Arc::new("__REPORT_DATA_JSON__".to_string()),
                None,
            )
            .expect("the pipeline builds");
            let _ = orchestrator
                .run(
                    &crate::agent::pipeline::report_pipeline_id(),
                    initial("report"),
                )
                .await;
            let requests = stage_requests(&llm);
            assert_fetcher(stage(&requests, "FETCHER"), &grant, true);
        })
        .await;
    }

    /// T07 close-out B: the `/ss-report` fetcher's directive follows `sweep_all_tools` — the sweep
    /// when true, the chat sentence when false (a builder that ignores the flag fails one side).
    #[tokio::test]
    async fn the_ss_report_fetcher_directive_follows_sweep_all_tools() {
        guarded(async {
            let session = two_server_session().await;
            let grant = names(&["datacenter__ss_sunshine_hours", "eng__ss_sunshine_hours"]);
            for sweep in [true, false] {
                let llm = ScriptedChatCompletions::start();
                let orchestrator = build_ss_report_pipeline(
                    &session.catalog,
                    "FETCHER",
                    "ANALYST",
                    "COMPOSER",
                    &grant,
                    sweep,
                    &resolved_at(&llm.base_url),
                    Arc::new("__REPORT_DATA_JSON__".to_string()),
                    None,
                )
                .expect("the pipeline builds");
                let _ = orchestrator
                    .run(
                        &crate::agent::pipeline::ss_report_pipeline_id(),
                        initial("report"),
                    )
                    .await;
                let requests = stage_requests(&llm);
                let fetcher = stage(&requests, "FETCHER");
                assert_fetcher(fetcher, &grant, sweep);
                assert_eq!(
                    heading_list(&fetcher.0, "eng"),
                    names(&["eng__ss_sunshine_hours"])
                );
            }
        })
        .await;
    }

    /// T07 close-out B: the greeting fetcher is sent the chat sentence (not the sweep) and its
    /// grant.
    #[tokio::test]
    async fn the_greeting_fetcher_is_sent_the_chat_sentence_and_its_grant() {
        guarded(async {
            let session = two_server_session().await;
            let llm = ScriptedChatCompletions::start();
            let grant = names(&["datacenter__bill_revenue"]);
            let orchestrator = build_greeting_pipeline(
                &session.catalog,
                &grant,
                "FETCHER",
                "ANALYST",
                &resolved_at(&llm.base_url),
            )
            .expect("the pipeline builds");
            let _ = orchestrator
                .run(&greeting_pipeline_id(), initial("hello"))
                .await;
            let requests = stage_requests(&llm);
            let fetcher = stage(&requests, "FETCHER");
            assert_fetcher(fetcher, &grant, false);
            assert!(fetcher.0.contains("DC-CONVENTIONS"), "{}", fetcher.0);
        })
        .await;
    }

    /// T07 close-out B: a charter whose grant holds an MCP tool is shown that server's conventions
    /// (and only that server's); one holding built-ins only is shown none (the insight test above).
    /// Building the charter without `stage_instruction` fails this test.
    #[tokio::test]
    async fn a_charter_granted_an_mcp_tool_is_shown_that_servers_conventions() {
        guarded(async {
            let session = two_server_session().await;
            let llm = ScriptedChatCompletions::start();
            let charter_grant = names(&["emit_chart", "eng__member_analysis"]);
            let orchestrator = build_insight_pipeline(
                &session.catalog,
                "FETCHER",
                "ANALYST",
                "CHARTER",
                &names(&["datacenter__bill_revenue"]),
                &charter_grant,
                &resolved_at(&llm.base_url),
                Some(Arc::new(CollectingSink::new())),
            )
            .expect("the pipeline builds");
            let _ = orchestrator
                .run(
                    &crate::agent::pipeline::agent_pipeline_id(),
                    initial("revenue?"),
                )
                .await;
            let requests = stage_requests(&llm);
            let charter = stage(&requests, "CHARTER");
            assert_eq!(charter.1, charter_grant);
            assert!(charter.0.contains("ENG-CONVENTIONS"), "{}", charter.0);
            assert_eq!(
                heading_list(&charter.0, "eng"),
                names(&["eng__member_analysis"])
            );
            assert!(!charter.0.contains("DC-CONVENTIONS"), "{}", charter.0);
        })
        .await;
    }
}
