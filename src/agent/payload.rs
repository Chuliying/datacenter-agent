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

//! The payload contract: the value that flows between sub-agents, and the abstract capabilities
//! an agent is built from.
//!
//! Port of PART A (normative) plus the LLM/tool capability abstractions and the tool-use loop.
//!
//! The concrete async-openai implementation of [`LlmCapability`] is **not** here — it lives in
//! [`crate::agent::llm`], built against the async-openai already in the tree.
//! Keeping it out of this module leaves the payload layer SDK-agnostic and unit-testable with a
//! scripted LLM.
//!
//! Everything in PART A is binding: any code that consumes or produces a payload must speak
//! exactly these types.
//!
//! # References
//!
//! - Payload contract, PART A — `.spec/contract/agent_payload/agent_payload.rs`

#![allow(dead_code)] // groundwork: not every artifact key / value variant is wired yet.

use async_trait::async_trait;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

use crate::fault::{seal, ClientFault, FaultCode};

// ===========================================================================
// Data model (normative): the value every agent consumes and produces
// ===========================================================================

/// One user/assistant turn, used inside [`InitialPrompt::history`].
///
/// Structurally this is a `FinalResult` without metadata, but it is a *distinct* type on
/// purpose — the two are free to evolve independently.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exchange {
    pub user: String,
    pub assistant: String,
}

/// A value carried in the artifact map.
///
/// A *closed* enum. `Display` is the "cast to string if you don't care about the type" view;
/// a `match` is the checked "downcast".
///
/// Closedness is what lets the whole payload derive `Clone` + `Serialize`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ArtifactValue {
    Text(String),
    Json(serde_json::Value),
    Number(f64),
    // EXTEND: variants the orchestration designer needs (Rows, Table, Bytes, ...).
}

impl fmt::Display for ArtifactValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArtifactValue::Text(s) => f.write_str(s),
            ArtifactValue::Json(v) => write!(f, "{v}"),
            ArtifactValue::Number(n) => write!(f, "{n}"),
        }
    }
}

/// An **open, producer-namespaced** artifact key: `{agent}.{name}`.
///
/// Any agent freely names its outputs — there is no closed set to extend — so a tool result, an
/// agent's own message, or any computed value can all be keyed uniformly. The `agent` half is the
/// producer namespace (contract §2.5); the canonical dotted string (`fetcher.records`,
/// `analyst.message`) is *both* the log form and the serialized form (JSON object keys are
/// strings).
///
/// Prefer the named constructors ([`fetcher_records`](Self::fetcher_records),
/// [`charts_spec`](Self::charts_spec), [`message`](Self::message)) for the well-known wires so the
/// vocabulary stays in one place; use [`new`](Self::new) for anything else.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct ArtifactKey {
    agent: String,
    name: String,
}

impl ArtifactKey {
    /// Builds a key `{agent}.{name}` from an arbitrary producer + slot.
    pub fn new(agent: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            name: name.into(),
        }
    }

    /// The artifact holding an agent's own **message** — the prose its reasoning produced, keyed
    /// `{agent}.message`. Captured for every LLM stage so an `Intermediate` boundary never drops
    /// it (the analyst's report is exactly this).
    pub fn message(agent: &str) -> Self {
        Self::new(agent, "message")
    }

    /// The `fetcher`'s data records wire (`fetcher.records`).
    pub fn fetcher_records() -> Self {
        Self::new("fetcher", "records")
    }

    /// The `fetcher`'s schema wire (`fetcher.schema`).
    pub fn fetcher_schema() -> Self {
        Self::new("fetcher", "schema")
    }

    /// The `charter`'s schema-validated chart batch (`charts.spec`), a serialized
    /// [`ChartBatch`](crate::agent::chart::ChartBatch) from the `emit_chart` sink.
    pub fn charts_spec() -> Self {
        Self::new("charts", "spec")
    }

    /// The `composer`'s schema-validated report payload (`report.data`), a serialized
    /// [`ReportData`](crate::agent::report::ReportData) from the `emit_report` sink — the single
    /// artifact the `renderer` injects into the HTML template.
    pub fn report_data() -> Self {
        Self::new("report", "data")
    }

    /// The 星星電力 composer's schema-validated report payload (`ss_report.data`), a serialized
    /// [`SsReportData`](crate::agent::ss_report::SsReportData) from the `emit_ss_report` sink — the
    /// single artifact the `/ss-report` renderer injects into its HTML template.
    ///
    /// A distinct key from [`report_data`](Self::report_data) on purpose: the two payloads have
    /// different schemas, so a mis-wired pipeline fails as a missing artifact rather than handing
    /// the SS template a starcharger payload it cannot read.
    pub fn ss_report_data() -> Self {
        Self::new("ss_report", "data")
    }

    /// The producer namespace (the `agent` half).
    pub fn agent(&self) -> &str {
        &self.agent
    }

    /// The slot name (the `name` half).
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for ArtifactKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.agent, self.name)
    }
}

impl std::str::FromStr for ArtifactKey {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Split on the *first* dot: the producer namespace cannot contain one, the slot name may.
        match s.split_once('.') {
            Some((agent, name)) if !agent.is_empty() && !name.is_empty() => {
                Ok(Self::new(agent, name))
            }
            _ => Err(format!("artifact key must be `agent.name`, got: {s:?}")),
        }
    }
}

impl From<ArtifactKey> for String {
    fn from(k: ArtifactKey) -> String {
        k.to_string()
    }
}
impl TryFrom<String> for ArtifactKey {
    type Error = String;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

/// Pipeline entry: the user's request plus prior turns.
///
/// No system prompt — each agent carries its own designed instruction.
/// `history` is a plain `Vec` (no `Option`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialPrompt {
    pub prompt: String,
    pub history: Vec<Exchange>,
    /// The wall-clock instant this turn began, in an explicit offset (Asia/Taipei `+08:00` by
    /// default).
    ///
    /// Stamped **once at the boundary** and threaded as data — never read ambiently inside a stage
    /// — so every stage shares one consistent `now`, an eval fixture can pin it for
    /// reproducibility, and the value is auditable end to end. Each LLM stage renders it into a
    /// `# Current Time` header ([`current_time_header`](crate::agent::clock::current_time_header))
    /// so the model can tell an in-progress trailing period from a genuine drop.
    ///
    /// This is the seed of a broader per-turn context (request id, locale, tenant) — extend here.
    pub now: DateTime<FixedOffset>,
}

/// Intermediate working data — never the user-facing output.
///
/// `prompt` carries the instruction forward.
/// `artifacts` is the KV surface the orchestrator wires between agents.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IntermediateData {
    pub prompt: String,
    pub artifacts: HashMap<ArtifactKey, ArtifactValue>,
    /// The turn's timestamp, carried forward unchanged from [`InitialPrompt::now`] so every stage
    /// agrees on `now` (see there).
    pub now: DateTime<FixedOffset>,
}

/// The user-facing result.
///
/// Its own type (not `Exchange`) so metadata can land here later.
///
/// `assistant` is the terminal *projection* (what the user sees); `artifacts` carries the full,
/// lossless provenance the pipeline accumulated — every stage's tool outputs and messages — so the
/// result is auditable end to end and a caller can inspect what produced the answer. (No `Eq`:
/// [`ArtifactValue::Number`] holds an `f64`.)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FinalResult {
    pub user: String,
    pub assistant: String,
    /// The turn's timestamp (see [`InitialPrompt::now`]), stamped onto the terminal result so an
    /// audit record of the response carries when the turn occurred.
    pub now: DateTime<FixedOffset>,
    /// The accumulated artifact map — full provenance, carried through the terminal boundary
    /// rather than dropped. The producer decides what (if anything) a caller-facing view exposes.
    pub artifacts: HashMap<ArtifactKey, ArtifactValue>,
    // EXTEND: stop_reason, token usage, latency, ...
}

/// The value every agent consumes and produces.
///
/// This sum type IS the contract.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AgentPayload {
    Initial(InitialPrompt),
    Intermediate(IntermediateData),
    Final(FinalResult),
}

/// A cheap tag for a payload's variant.
///
/// Lets acceptance checks and mismatch errors avoid carrying a whole payload.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PayloadKind {
    Initial,
    Intermediate,
    Final,
}

impl AgentPayload {
    /// The [`PayloadKind`] tag of this payload.
    pub fn kind(&self) -> PayloadKind {
        match self {
            AgentPayload::Initial(_) => PayloadKind::Initial,
            AgentPayload::Intermediate(_) => PayloadKind::Intermediate,
            AgentPayload::Final(_) => PayloadKind::Final,
        }
    }
}

/// The shared error type every agent fails *into*.
///
/// Part of the contract: because all agents converge on this type, an orchestrator can route or
/// log failures uniformly.
/// `Mismatch` is the "falling convention" — being handed a variant an agent does not accept is
/// an error value, never a panic.
///
/// # References
///
/// - Payload contract — the falling convention
///
/// # What leaves the agent
///
/// `Capability` carries a [`ClientFault`] — a stable code and an error ref, no text: the failing
/// site [`seal`]ed it (logging the detail once) or adopted an MCP tool call's ref. The other
/// variants carry internal detail (payload kinds, an artifact key, a model-supplied tool name);
/// none of it may reach a client, so the only way out of the agent is [`AgentError::into_fault`],
/// which seals them. A `String` no longer fits into `Capability`:
///
/// ```compile_fail
/// use datacenter_agent::agent::payload::AgentError;
/// fn fail(detail: String) -> usize {
///     let len = detail.len();
///     let _err = AgentError::Capability(detail);
///     len
/// }
/// ```
///
/// Control — the same code minus the construction line, which compiles:
///
/// ```
/// use datacenter_agent::agent::payload::AgentError;
/// fn fail(detail: String) -> usize {
///     let len = detail.len();
///     len
/// }
/// ```
#[derive(Debug)]
pub enum AgentError {
    Mismatch {
        expected: &'static [PayloadKind],
        got: PayloadKind,
    },
    MissingArtifact(ArtifactKey),
    /// The LLM tried to call a tool this agent does not expose (isolation, at dispatch).
    UnknownTool(String),
    /// An underlying capability (LLM transport / tool) failed; already sealed or adopted.
    Capability(ClientFault),
}

impl AgentError {
    /// The form in which this error may leave the agent.
    ///
    /// `Capability` already is one (sealed where it happened). The others are sealed here, which
    /// logs their detail once under a fresh ref: `Mismatch` (a wiring bug) as
    /// [`FaultCode::ServerInternal`]; `MissingArtifact` and `UnknownTool` (the model did not
    /// produce its required output, or called a tool it does not hold) as
    /// [`FaultCode::UpstreamError`].
    pub fn into_fault(self) -> ClientFault {
        match &self {
            AgentError::Capability(fault) => fault.clone(),
            AgentError::Mismatch { .. } => seal(FaultCode::ServerInternal, &self),
            AgentError::MissingArtifact(_) | AgentError::UnknownTool(_) => {
                seal(FaultCode::UpstreamError, &self)
            }
        }
    }
}

impl fmt::Display for AgentError {
    /// Internal detail, for this crate's log and tests — never a client (see
    /// [`AgentError::into_fault`]). `Capability` shows only its code and ref: its detail was
    /// logged where it was sealed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AgentError::Mismatch { expected, got } => {
                write!(
                    f,
                    "payload mismatch: expected one of {expected:?}, got {got:?}"
                )
            }
            AgentError::MissingArtifact(k) => write!(f, "missing artifact: {k}"),
            AgentError::UnknownTool(name) => write!(f, "agent does not expose tool: {name}"),
            AgentError::Capability(fault) => write!(
                f,
                "capability error: {} (error ref {})",
                fault.code(),
                fault.ref_id()
            ),
        }
    }
}

impl std::error::Error for AgentError {}

// The NORMATIVE morphism, stated once: every agent behaves as
//     async fn(AgentPayload) -> Result<AgentPayload, AgentError>
// obeying the behavioral rules above. The `SubAgent` trait in `engine` is one *encoding* of
// this; it is advisory. The morphism, the falling convention, and the isolation semantics
// are what bind.

// ===========================================================================
// Capabilities (advisory shapes): the LLM transport and the tool
// ===========================================================================

/// A message in the chat protocol — minimal but sufficient for tool use.
///
/// Maps directly onto async-openai's message types (see [`crate::agent::llm`]).
#[derive(Clone, Debug)]
pub enum LlmMessage {
    System(String),
    User(String),
    Assistant {
        content: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        tool_call_id: String,
        content: String,
    },
}

/// A tool call the model decided to make.
#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// What the model returned: either a final message, or a batch of tool calls to run.
#[derive(Clone, Debug)]
pub enum LlmResponse {
    Message(String),
    ToolCalls(Vec<ToolCall>),
}

/// The function schema advertised to the model for one tool.
#[derive(Clone, Debug)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's arguments.
    pub parameters: serde_json::Value,
}

/// The capability common to every agent: talk to an LLM.
///
/// `async` to fit async-openai's client.
#[async_trait]
pub trait LlmCapability: Send + Sync {
    /// Performs one chat round-trip: sends `messages` with `tools` advertised and returns the
    /// model's reply.
    async fn chat(
        &self,
        messages: &[LlmMessage],
        tools: &[ToolSchema],
    ) -> Result<LlmResponse, AgentError>;
}

/// The result of one tool invocation.
///
/// **`Rejected` is not an error.** It is a retryable, model-facing outcome (bad arguments,
/// failed validation), distinct from a fatal `Err(AgentError)` (transport / wiring).
///
/// [`run_llm_loop`] feeds a `Rejected { reason }` back to the model so it can correct, and does
/// **not** record an artifact for it.
/// This is what makes a validating / sink tool "loop until valid" for free.
///
/// # References
///
/// - Tool contract — the `Rejected` retry model
#[derive(Clone, Debug)]
pub enum ToolOutcome {
    /// The call succeeded; the value fills the tool's `target` artifact slot.
    Produced(ArtifactValue),
    /// The call was rejected (e.g. schema validation failed). Fed back to the model as a
    /// tool message; no artifact is recorded. Retryable within the loop's step cap.
    Rejected { reason: String },
}

/// A tool the LLM may choose to call.
///
/// A **named capability the LLM invokes, whose result fills an artifact slot** (`target`).
/// This spans data fetches (MCP), output *sinks* that validate the model's own structured
/// output, and pure *validators / compute* (a calculator).
///
/// `target` is wired by the orchestration designer, never chosen by the LLM.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The schema advertised to the model for this tool.
    fn schema(&self) -> ToolSchema;
    /// The artifact slot a successful call fills.
    fn target(&self) -> ArtifactKey;
    /// Invokes the tool.
    ///
    /// `Ok(Produced)` fills `target`; `Ok(Rejected)` is fed back for a retry; `Err` is fatal.
    async fn call(&self, arguments: serde_json::Value) -> Result<ToolOutcome, AgentError>;
}

/// Drives the model's tool-use loop until it returns a final message.
///
/// The model sees `tools` and decides which to call.
/// Each call is dispatched to the matching [`Tool`], its result is fed back, and the loop
/// repeats until the model stops calling tools.
/// Results are collected into the produced map, keyed by each tool's `target`.
///
/// A call to a tool this agent does not own is rejected — an agent can only ever run tools in
/// its own set.
/// This is the isolation boundary, guarded at dispatch.
///
/// # Arguments
///
/// - `llm`: the chat capability the loop talks to.
/// - `system`: the agent's system instruction.
/// - `user`: the assembled user turn (prompt plus any carried material).
/// - `tools`: the agent's granted tools — the only ones the model may call.
/// - `required`: an artifact this stage **must** produce before it may finish (typically a sink
///   tool's target, e.g. the composer's `report.data`). When the model tries to end without it,
///   the loop nudges it to call the tool for real (up to `MAX_OUTPUT_RETRIES`); if it still hasn't
///   produced it, the loop fails with [`AgentError::MissingArtifact`] rather than returning a
///   spurious success. `None` imposes no requirement (the model may legitimately answer with prose
///   or call no tool).
///
/// # Returns
///
/// Returns `Ok((text, produced))` — the model's final message and the artifacts each tool
/// produced, keyed by `target`.
///
/// # Step cap
///
/// Hitting `MAX_STEPS` is not automatically a failure. What matters is whether the stage got what
/// it was asked for: a `required` output that is present (or a stage with no requirement that
/// nonetheless produced artifacts) returns `Ok` with an empty message and everything gathered so
/// far, because failing there would discard real fetched data and take the whole pipeline down
/// with it. Only a cap hit that produced *nothing* — or that left a `required` artifact unfilled —
/// is an error. Every cap hit is logged at `warn` either way.
///
/// # Errors
///
/// - [`AgentError::UnknownTool`] — the model called a tool outside this agent's set.
/// - [`AgentError::MissingArtifact`] — a `required` output was never produced, even after the
///   retry nudges (or after the step cap).
/// - [`AgentError::Capability`] — the LLM transport failed, a tool failed fatally, or the loop
///   exceeded its step cap (`MAX_STEPS`) having produced no artifact at all.
///
/// # References
///
/// - Payload contract §2.3 — tool isolation guarded at dispatch
pub async fn run_llm_loop<L: LlmCapability>(
    llm: &L,
    system: &str,
    user: &str,
    tools: &[Box<dyn Tool>],
    required: Option<&ArtifactKey>,
) -> Result<(String, HashMap<ArtifactKey, ArtifactValue>), AgentError> {
    let schemas: Vec<ToolSchema> = tools.iter().map(|t| t.schema()).collect();
    let mut messages = vec![
        LlmMessage::System(system.to_string()),
        LlmMessage::User(user.to_string()),
    ];
    let mut produced: HashMap<ArtifactKey, ArtifactValue> = HashMap::new();

    // Guard against a non-terminating tool loop. The bound must clear the *sequential* worst case
    // of the widest stage: the report fetcher holds six data tools, and a model that calls them one
    // per step needs six steps plus a closing message — before any rejection is retried. The old
    // cap of 8 left no headroom at all, so one rejected call cost the report a whole topic (and its
    // chart). 16 leaves room for a full sequential sweep plus retries.
    const MAX_STEPS: usize = 16;
    // How many times to nudge a model that ends without its `required` output before giving up.
    const MAX_OUTPUT_RETRIES: usize = 3;
    let mut output_retries = 0usize;
    // The most recent rejection per tool, kept so a failure can be *quoted back* to the model when
    // it gives up and answers in prose. A model that ends without its required output has almost
    // always just had a call rejected; repeating the concrete reason is what turns the nudge from
    // "try again" into "here is what was wrong".
    let mut last_rejections: Vec<(String, String)> = Vec::new();
    for step in 0..MAX_STEPS {
        match llm.chat(&messages, &schemas).await? {
            LlmResponse::Message(text) => {
                // Required-output guard. A stage with a mandatory output (the composer's
                // `report.data`) must not finish without it. When the model tries to terminate on a
                // bare message — e.g. it replied "報告已成功提交。" after a rejected tool call — nudge
                // it to call the tool for real, up to `MAX_OUTPUT_RETRIES`. This is what turns a
                // flaky model's premature "done" into an actual retry instead of a downstream
                // `missing artifact` failure.
                if let Some(key) = required {
                    if !produced.contains_key(key) {
                        if output_retries >= MAX_OUTPUT_RETRIES {
                            tracing::warn!(
                                artifact = %key,
                                retries = output_retries,
                                rejections = ?last_rejections,
                                "run_llm_loop: required output still missing after retries — failing stage"
                            );
                            return Err(AgentError::MissingArtifact(key.clone()));
                        }
                        output_retries += 1;
                        tracing::warn!(
                            artifact = %key,
                            attempt = output_retries,
                            max = MAX_OUTPUT_RETRIES,
                            text_preview = %text.chars().take(120).collect::<String>(),
                            rejections = ?last_rejections,
                            "run_llm_loop: model ended without its required output — nudging to retry"
                        );
                        // Keep the transcript coherent: record what the model said, then instruct it
                        // (as the user) to actually call the tool.
                        messages.push(LlmMessage::Assistant {
                            content: Some(text),
                            tool_calls: vec![],
                        });
                        messages.push(LlmMessage::User(retry_nudge(
                            key,
                            tools,
                            &last_rejections,
                            output_retries,
                            MAX_OUTPUT_RETRIES,
                        )));
                        continue;
                    }
                }
                // DEBUG PROBE (report.data SET path): the loop is terminating on a *text* message.
                // If a required sink tool (e.g. `emit_report`) was never Produced, `produced` is
                // empty/partial here and the downstream stage will fail with `missing artifact`.
                tracing::debug!(
                    target: "agent::probe",
                    step,
                    produced_keys = ?produced.keys().map(|k| k.to_string()).collect::<Vec<_>>(),
                    text_preview = %text.chars().take(120).collect::<String>(),
                    "run_llm_loop: model returned final MESSAGE (no further tool calls)"
                );
                return Ok((text, produced));
            }
            LlmResponse::ToolCalls(calls) => {
                messages.push(LlmMessage::Assistant {
                    content: None,
                    tool_calls: calls.clone(),
                });
                for call in calls {
                    let ToolCall {
                        id,
                        name,
                        arguments,
                    } = call;
                    let tool = tools
                        .iter()
                        .find(|t| t.schema().name == name)
                        .ok_or_else(|| AgentError::UnknownTool(name.clone()))?;
                    // A fatal `Err` aborts (`?`); a `Rejected` is fed back for a retry.
                    let content = match tool.call(arguments).await? {
                        ToolOutcome::Produced(value) => {
                            // DEBUG PROBE (report.data SET path): a tool successfully produced its
                            // target artifact. For the composer, `target` is `report.data`.
                            tracing::debug!(
                                target: "agent::probe",
                                step,
                                tool = %name,
                                artifact = %tool.target(),
                                "run_llm_loop: tool PRODUCED artifact"
                            );
                            let target = tool.target();
                            if let Some(previous) = produced.insert(target.clone(), value.clone()) {
                                crate::starcharger_engineering::archive_source(
                                    &mut produced,
                                    &target,
                                    previous,
                                );
                            }
                            value.to_string()
                        }
                        // Do NOT record an artifact: the model must correct and call again.
                        ToolOutcome::Rejected { reason } => {
                            // DEBUG PROBE: a tool call was rejected (schema/validation). Repeated
                            // rejections are a prime reason `report.data` never gets set.
                            tracing::debug!(
                                target: "agent::probe",
                                step,
                                tool = %name,
                                %reason,
                                "run_llm_loop: tool call REJECTED (fed back for retry)"
                            );
                            // Remember it: if the model later gives up and answers in prose, the
                            // nudge quotes this back instead of a generic "call the tool".
                            last_rejections.retain(|(t, _)| t != &name);
                            last_rejections.push((name.clone(), reason.clone()));
                            // The tool is named here, once, so every tool can describe *what* went
                            // wrong without each repeating *who* it was.
                            format!("REJECTED — the call to `{name}` did not succeed: {reason}")
                        }
                    };
                    messages.push(LlmMessage::Tool {
                        tool_call_id: id,
                        content,
                    });
                }
            }
        }
    }
    // Step cap hit. If a required output was declared and never produced, report *that* — it is the
    // actionable failure — rather than a generic step-cap message.
    if let Some(key) = required {
        if !produced.contains_key(key) {
            tracing::warn!(
                artifact = %key,
                rejections = ?last_rejections,
                "run_llm_loop: exhausted max steps without producing required output"
            );
            return Err(AgentError::MissingArtifact(key.clone()));
        }
        return Ok((String::new(), produced));
    }
    // No required output, but the stage did fetch something before running out of steps (a fetcher
    // working through a wide grant, say). Failing here would throw away real data and take the
    // whole pipeline down with it; the downstream stages degrade honestly on a partial map, so
    // return what was gathered and let the warning carry the anomaly.
    if !produced.is_empty() {
        tracing::warn!(
            steps = MAX_STEPS,
            produced_keys = ?produced.keys().map(|k| k.to_string()).collect::<Vec<_>>(),
            rejections = ?last_rejections,
            "run_llm_loop: exhausted max steps — returning the artifacts produced so far"
        );
        return Ok((String::new(), produced));
    }
    Err(AgentError::Capability(seal(
        FaultCode::UpstreamError,
        &format!("tool-use loop exceeded max steps ({MAX_STEPS}) without producing anything"),
    )))
}

/// Builds the corrective turn sent to a model that ended without its `required` artifact.
///
/// This is the whole recovery channel: the model cannot see the artifact map, the tool dispatch, or
/// why the stage is about to fail — it only sees this message. So it states four things the model
/// can act on: which artifact is missing, which tool produces it, **what was actually wrong with
/// its last attempt** (quoted verbatim from the rejection), and how many attempts remain.
///
/// # Arguments
///
/// - `key`: the artifact the stage must produce.
/// - `tools`: the stage's granted tools — the one whose `target` is `key` is named explicitly.
/// - `rejections`: the most recent rejection per tool, newest last.
/// - `attempt` / `max`: the nudge count, so the model knows how much rope is left.
fn retry_nudge(
    key: &ArtifactKey,
    tools: &[Box<dyn Tool>],
    rejections: &[(String, String)],
    attempt: usize,
    max: usize,
) -> String {
    // Name the tool that actually fills the slot, rather than making the model infer it.
    let required_tool = tools
        .iter()
        .find(|t| &t.target() == key)
        .map(|t| t.schema().name);
    let tool_clause = match &required_tool {
        Some(name) => format!("`{name}`"),
        None => "the required tool".to_string(),
    };

    let mut nudge = format!(
        "STOP. You replied with prose, but the `{key}` artifact does not exist yet: no successful \
         call to {tool_clause} has been recorded this turn, so nothing you wrote has been saved and \
         the report cannot be produced. A confirmation sentence is not a tool call."
    );

    // Quote the concrete failure back. Without this the model re-sends the same broken payload.
    if let Some((tool, reason)) = rejections.last() {
        nudge.push_str(&format!(
            "\n\nYour last call to `{tool}` was rejected for this reason:\n{reason}\n\nDo not repeat \
             that mistake."
        ));
    }

    nudge.push_str(&format!(
        "\n\nCall {tool_clause} NOW, in this turn, with a COMPLETE payload: every required field \
         present, nested values as real JSON objects/arrays (never JSON-encoded strings), numbers as \
         plain JSON numbers with no currency symbols, separators or percent signs. Build it from the \
         Material you were given — do not invent figures, and do not shorten the payload to save \
         effort. This is attempt {attempt} of {max}; after that the stage fails outright."
    ));
    nudge
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// An LLM whose responses are scripted, so the loop becomes a deterministic unit.
    struct ScriptedLlm {
        turns: Mutex<Vec<LlmResponse>>,
    }

    #[async_trait]
    impl LlmCapability for ScriptedLlm {
        async fn chat(
            &self,
            _messages: &[LlmMessage],
            _tools: &[ToolSchema],
        ) -> Result<LlmResponse, AgentError> {
            Ok(self.turns.lock().unwrap().remove(0))
        }
    }

    struct EchoTool;
    #[async_trait]
    impl Tool for EchoTool {
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: "echo".into(),
                description: "echo".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
            }
        }
        fn target(&self) -> ArtifactKey {
            ArtifactKey::fetcher_records()
        }
        async fn call(&self, _args: serde_json::Value) -> Result<ToolOutcome, AgentError> {
            Ok(ToolOutcome::Produced(ArtifactValue::Text("echoed".into())))
        }
    }

    #[test]
    fn artifact_key_round_trips_through_its_dotted_string() {
        assert_eq!(
            ArtifactKey::fetcher_records().to_string(),
            "fetcher.records"
        );
        assert_eq!(
            "fetcher.records".parse::<ArtifactKey>().unwrap(),
            ArtifactKey::fetcher_records()
        );
        // an arbitrary `agent.name` is valid now — the key space is open…
        assert_eq!(
            "custom.slot".parse::<ArtifactKey>().unwrap(),
            ArtifactKey::new("custom", "slot")
        );
        // …but a string with no namespace dot is not a key.
        assert!("nodot".parse::<ArtifactKey>().is_err());
    }

    #[tokio::test]
    async fn loop_dispatches_a_tool_then_returns_the_final_message() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
        let llm = ScriptedLlm {
            turns: Mutex::new(vec![
                LlmResponse::ToolCalls(vec![ToolCall {
                    id: "c1".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({}),
                }]),
                LlmResponse::Message("done".into()),
            ]),
        };
        let (text, produced) = run_llm_loop(&llm, "sys", "go", &tools, None).await.unwrap();
        assert_eq!(text, "done");
        assert_eq!(
            produced.get(&ArtifactKey::fetcher_records()),
            Some(&ArtifactValue::Text("echoed".into()))
        );
    }

    // The required-output guard: a model that ends with prose before producing its mandatory
    // artifact is nudged to retry, then succeeds on the retry — no downstream `missing artifact`.
    #[tokio::test]
    async fn required_output_nudges_a_premature_message_then_succeeds() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
        let llm = ScriptedLlm {
            turns: Mutex::new(vec![
                // 1st turn: the model gives up early with a bare "done" — no tool call.
                LlmResponse::Message("done, report submitted".into()),
                // 2nd turn (after the nudge): it actually calls the tool.
                LlmResponse::ToolCalls(vec![ToolCall {
                    id: "c1".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({}),
                }]),
                // 3rd turn: now it may finish.
                LlmResponse::Message("done for real".into()),
            ]),
        };
        let required = ArtifactKey::fetcher_records(); // EchoTool's target
        let (text, produced) = run_llm_loop(&llm, "sys", "go", &tools, Some(&required))
            .await
            .unwrap();
        assert_eq!(text, "done for real");
        assert!(produced.contains_key(&required));
    }

    // When the model NEVER produces the required output, the stage fails with `MissingArtifact`
    // after exhausting the retry budget — instead of returning a spurious success.
    #[tokio::test]
    async fn required_output_fails_after_exhausting_retries() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
        // The model stubbornly replies with prose every turn, never calling the tool.
        let turns = std::iter::repeat_with(|| LlmResponse::Message("all done!".into()))
            .take(8)
            .collect();
        let llm = ScriptedLlm {
            turns: Mutex::new(turns),
        };
        let required = ArtifactKey::report_data();
        let err = run_llm_loop(&llm, "sys", "go", &tools, Some(&required))
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::MissingArtifact(k) if k == required));
    }

    /// A tool that always rejects with a fixed reason — stands in for a schema failure.
    struct AlwaysRejects;
    #[async_trait]
    impl Tool for AlwaysRejects {
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: "emit_report".into(),
                description: "emit".into(),
                parameters: serde_json::json!({ "type": "object", "properties": {} }),
            }
        }
        fn target(&self) -> ArtifactKey {
            ArtifactKey::report_data()
        }
        async fn call(&self, _args: serde_json::Value) -> Result<ToolOutcome, AgentError> {
            Ok(ToolOutcome::Rejected {
                reason: "at `periods[3].kwh`: invalid type: string".into(),
            })
        }
    }

    /// An LLM that records every message it is handed, so the *content* of the recovery nudge —
    /// not just the fact that one happened — can be asserted on.
    struct RecordingLlm {
        turns: Mutex<Vec<LlmResponse>>,
        seen: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl LlmCapability for RecordingLlm {
        async fn chat(
            &self,
            messages: &[LlmMessage],
            _tools: &[ToolSchema],
        ) -> Result<LlmResponse, AgentError> {
            if let Some(LlmMessage::User(text)) = messages.last() {
                self.seen.lock().unwrap().push(text.clone());
            }
            Ok(self.turns.lock().unwrap().remove(0))
        }
    }

    // The recovery nudge is the model's only channel back: it must name the tool that fills the
    // slot and QUOTE the concrete rejection, or the model just re-sends the same broken payload.
    #[tokio::test]
    async fn the_recovery_nudge_names_the_tool_and_quotes_the_last_rejection() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(AlwaysRejects)];
        let seen = Arc::new(Mutex::new(Vec::new()));
        let llm = RecordingLlm {
            turns: Mutex::new(vec![
                // A rejected call…
                LlmResponse::ToolCalls(vec![ToolCall {
                    id: "c1".into(),
                    name: "emit_report".into(),
                    arguments: serde_json::json!({}),
                }]),
                // …then the model gives up and confirms in prose. That triggers the nudge.
                LlmResponse::Message("報告已成功提交。".into()),
                LlmResponse::Message("報告已成功提交。".into()),
                LlmResponse::Message("報告已成功提交。".into()),
                LlmResponse::Message("報告已成功提交。".into()),
            ]),
            seen: seen.clone(),
        };
        let key = ArtifactKey::report_data();
        let err = run_llm_loop(&llm, "sys", "go", &tools, Some(&key))
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::MissingArtifact(k) if k == key));

        let seen = seen.lock().unwrap();
        let nudge = seen
            .iter()
            .find(|m| m.starts_with("STOP."))
            .expect("the loop must have nudged the model");
        // Names the artifact and the tool that fills it…
        assert!(nudge.contains("report.data"), "nudge: {nudge}");
        assert!(nudge.contains("`emit_report`"), "nudge: {nudge}");
        // …quotes the actual failure rather than a generic "call the tool"…
        assert!(nudge.contains("periods[3].kwh"), "nudge: {nudge}");
        // …and says how much rope is left.
        assert!(nudge.contains("attempt 1 of 3"), "nudge: {nudge}");
    }

    // A stage with no required output that runs out of steps must hand back what it DID fetch. The
    // report fetcher holds six tools; failing the stage would throw away five good fetches and take
    // the whole report down with them.
    #[tokio::test]
    async fn a_step_capped_stage_with_no_required_output_returns_what_it_gathered() {
        struct AlwaysCalls;
        #[async_trait]
        impl LlmCapability for AlwaysCalls {
            async fn chat(
                &self,
                _messages: &[LlmMessage],
                _tools: &[ToolSchema],
            ) -> Result<LlmResponse, AgentError> {
                Ok(LlmResponse::ToolCalls(vec![ToolCall {
                    id: "c".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({}),
                }]))
            }
        }
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
        let (text, produced) = run_llm_loop(&AlwaysCalls, "sys", "go", &tools, None)
            .await
            .expect("a step-capped fetch must degrade, not fail");
        assert!(text.is_empty(), "there is no final message to report");
        assert_eq!(
            produced.get(&ArtifactKey::fetcher_records()),
            Some(&ArtifactValue::Text("echoed".into())),
            "the artifacts gathered before the cap must survive"
        );
    }

    #[tokio::test]
    async fn calling_a_tool_outside_the_set_is_rejected_at_dispatch() {
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(EchoTool)];
        let llm = ScriptedLlm {
            turns: Mutex::new(vec![LlmResponse::ToolCalls(vec![ToolCall {
                id: "c1".into(),
                name: "not_granted".into(),
                arguments: serde_json::json!({}),
            }])]),
        };
        let err = run_llm_loop(&llm, "sys", "go", &tools, None)
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::UnknownTool(name) if name == "not_granted"));
    }

    /// Each non-capability error leaves the agent sealed under the code its cause decides: a
    /// stage handed the wrong payload is our wiring (`server.internal`); a model that never
    /// produced its required output or called a tool it does not hold is the upstream model
    /// (`upstream.error`). A capability fault passes through untouched (no second seal).
    #[test]
    fn into_fault_seals_each_cause_under_its_code() {
        use crate::fault::FaultCode;
        let cases = [
            (
                AgentError::Mismatch {
                    expected: &[PayloadKind::Initial],
                    got: PayloadKind::Final,
                },
                FaultCode::ServerInternal,
            ),
            (
                AgentError::MissingArtifact(ArtifactKey::fetcher_records()),
                FaultCode::UpstreamError,
            ),
            (
                AgentError::UnknownTool("not_granted".into()),
                FaultCode::UpstreamError,
            ),
        ];
        for (err, code) in cases {
            let label = format!("{err:?}");
            let fault = err.into_fault();
            assert_eq!(fault.code(), code, "{label}");
            assert!(
                fault.ref_id().as_str().starts_with("err-"),
                "{label}: sealed here"
            );
        }
        let adopted = seal(FaultCode::UpstreamError, &"tool call failed");
        assert_eq!(
            AgentError::Capability(adopted.clone()).into_fault(),
            adopted
        );
    }

    /// A stage that spends every step and produces nothing (each call rejected) fails as
    /// `upstream.error` — the model never got a usable call through.
    #[tokio::test]
    async fn a_step_capped_stage_that_produced_nothing_is_upstream_error() {
        struct AlwaysCalls;
        #[async_trait]
        impl LlmCapability for AlwaysCalls {
            async fn chat(
                &self,
                _messages: &[LlmMessage],
                _tools: &[ToolSchema],
            ) -> Result<LlmResponse, AgentError> {
                Ok(LlmResponse::ToolCalls(vec![ToolCall {
                    id: "c".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({}),
                }]))
            }
        }
        struct RejectingTool;
        #[async_trait]
        impl Tool for RejectingTool {
            fn schema(&self) -> ToolSchema {
                EchoTool.schema()
            }
            fn target(&self) -> ArtifactKey {
                ArtifactKey::fetcher_records()
            }
            async fn call(&self, _args: serde_json::Value) -> Result<ToolOutcome, AgentError> {
                Ok(ToolOutcome::Rejected {
                    reason: "no".into(),
                })
            }
        }
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(RejectingTool)];
        let err = run_llm_loop(&AlwaysCalls, "sys", "go", &tools, None)
            .await
            .expect_err("nothing was produced");
        let AgentError::Capability(fault) = err else {
            panic!("a step cap with nothing produced is a sealed capability fault: {err:?}");
        };
        assert_eq!(fault.code(), crate::fault::FaultCode::UpstreamError);
    }
}
