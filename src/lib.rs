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

//! Core agent library

pub mod agent;
pub mod appstate;
pub mod boot;
pub mod catalog_router;
pub mod config;
pub mod fault;
pub mod logging;
pub mod mcp_client;
pub mod mcp_fleet;
pub mod mcp_topology;
pub mod model;
pub mod runtime;
pub mod server;
mod starcharger_engineering;
pub mod tool_catalog;

/// Fixtures for tests that need a served router. Test-only; see the module docs.
#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod engineering_acceptance;
/// Per-Falcon-host MCP routing through the real router (SEAM-001). Test-only.
#[cfg(test)]
mod env_routing;
/// Taint tests for the outward error boundary (`fault`): LLM, pipeline-construction and prelude
/// failures through the real handlers. Test-only.
#[cfg(test)]
mod fault_taint;
/// Taint tests for the MCP tool-call error boundary, over real loopback HTTP. Test-only.
#[cfg(test)]
mod mcp_error_taint;
/// Session recovery of the MCP client after the server forgets the session (B3). Test-only.
#[cfg(test)]
mod mcp_session_recovery;
/// The availability half of authorization through the real router: degraded fleet, the
/// `upstream.source_unavailable` code, `/ready`, one snapshot per request. Test-only.
#[cfg(test)]
mod source_availability;
