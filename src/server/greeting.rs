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

//! Greeting generating task.
//!
//! Spawns background tasks during server startup. Each runs the two-stage greeting pipeline
//! (fetcher → analyst) and appends the resulting short C-suite welcome paragraph to
//! [`AppState::greetings`].
//!
//! Each attempt takes ONE catalog snapshot. While that snapshot lacks a tool the greeting's grant
//! needs (an MCP server still starting, after a degraded boot), the task does not build: it waits
//! for the next published snapshot and tries again, until it has generated or the process ends.
//! A greeting that did build and then fails (LLM or tool error) is logged and dropped.
//!
//! `GET /greeting` then serves a random pick — unless the caller sends `X-Falcon-Authorization`
//! and their permissions do not unlock every tool in the greeting fetcher grant, in which case
//! the handler substitutes the neutral, figure-free greeting (see `handler::greeting`).

use anyhow::{bail, Context, Result};
use tracing::{error, info, warn, Instrument};

use super::AppState;
use crate::agent::clock::{Clock, SystemClock};
use crate::agent::payload::{AgentPayload, InitialPrompt};
use crate::agent::wiring::{build_greeting_pipeline, greeting_pipeline_id};
use crate::tool_catalog::ToolCatalog;

/// Build one greeting by running the two-stage greeting pipeline (fetcher → analyst).
///
/// The fetcher pulls a broad datacenter snapshot with its granted tools (the insight pipeline
/// fetcher's operational grant); the **terminal** analyst turns that material into one short executive greeting — its
/// model message is the `Final` answer. Buffered: greetings are collected at boot, not streamed.
/// Built over `catalog`, the attempt's one snapshot.
pub async fn build_one_greeting(state: &AppState, catalog: &ToolCatalog) -> Result<String> {
    let orchestrator = build_greeting_pipeline(
        catalog,
        &state.insight_grants.greeting_fetcher(),
        &state.prompts.greeting_fetcher_system,
        &state.prompts.greeting_analyst_system,
        &state.llm.resolved(),
    )
    .context("build greeting pipeline")?;

    let initial = AgentPayload::Initial(InitialPrompt {
        prompt: state.prompts.greeting_user.clone(),
        history: Vec::new(),
        now: SystemClock::default().now(),
    });

    match orchestrator
        .run(&greeting_pipeline_id(), initial)
        .await
        .context("greeting pipeline run failed")?
    {
        AgentPayload::Final(result) => Ok(result.assistant),
        other => bail!(
            "greeting pipeline did not produce a final result (got {:?})",
            other.kind()
        ),
    }
}

/// Spawn background tasks to generate greetings.
///
/// For every MCP variant, spawn `count` background tasks that each generate one greeting from that
/// variant's catalog and append it to the variant's pool in `state.greetings` on success — a
/// greeting quotes data, so each environment gets its own.
///
/// A task whose snapshot lacks a granted tool waits for the next snapshot (see the module docs);
/// a build or run failure is logged and dropped. The endpoint reports 503 until at least one
/// entry exists.
pub fn spawn_greeting_tasks(state: AppState, count: usize) {
    if count == 0 {
        warn!("spawn_greeting_tasks called with count=0; skipping");
        return;
    }
    info!(
        count,
        variants = state.catalogs.variants().len(),
        "greeting.spawn"
    );
    for (variant, routed) in state.catalogs.variants().iter().enumerate() {
        let label = routed.label().to_string();
        for i in 0..count {
            spawn_one(state.clone(), variant, label.clone(), routed.receiver(), i);
        }
    }
}

/// One greeting task for variant `variant` (pool index), reading `catalog_rx`.
fn spawn_one(
    s: AppState,
    variant: usize,
    label: String,
    mut catalog_rx: crate::tool_catalog::CatalogReceiver,
    i: usize,
) {
    {
        let span = tracing::info_span!("greeting", variant = %label);
        tokio::spawn(async move {
            let grant = s.insight_grants.greeting_fetcher();
            let mut deferred = false;
            loop {
                // ONE snapshot per attempt: checked, then built over.
                let catalog = catalog_rx.borrow_and_update().clone();
                let missing = catalog.missing(&grant);
                if !missing.is_empty() {
                    if !deferred {
                        let tools: Vec<&str> = missing.iter().map(|m| m.name.as_str()).collect();
                        info!(
                            idx = i,
                            ?tools,
                            "greeting.deferred: a granted MCP tool is unavailable; waiting for the next tool catalog"
                        );
                        deferred = true;
                    }
                    if catalog_rx.changed().await.is_err() {
                        return; // the fleet is gone: the process is ending
                    }
                    continue;
                }
                match build_one_greeting(&s, &catalog).await {
                    Ok(text) => {
                        let total = {
                            let Some(pool) = s.greetings.pool(variant) else {
                                return;
                            };
                            let mut v = pool.lock().await;
                            v.push(text);
                            v.len()
                        };
                        if deferred {
                            info!(idx = i, total, "greeting.ready after waiting for MCP tools");
                        } else {
                            info!(idx = i, total, "greeting.ready");
                        }
                    }
                    Err(e) => {
                        error!(
                            idx = i,
                            error = %crate::mcp_client::log_detail(&format!("{e:?}")),
                            "greeting.failed"
                        );
                    }
                }
                return;
            }
        }
        .instrument(span));
    }
}
