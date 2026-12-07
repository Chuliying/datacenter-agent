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

//! The MCP half of boot, shared by the server binary and the eval CLI: config → topology →
//! fleet → the pieces [`AppState`](crate::appstate::AppState) takes.
//!
//! It takes the whole [`AppConfig`], not an `McpConfig`, so a caller cannot hand the fleet a
//! policy other than the loaded `[mcp]` table.

use std::sync::Arc;

use async_openai::types::chat::ChatCompletionTool;

use crate::config::AppConfig;
use crate::mcp_client::McpHandle;
use crate::mcp_fleet::{FleetError, McpFleet};
use crate::mcp_topology::{EnvView, ServerName, Topology, TopologyError};

/// The started fleet, plus the one server's pieces `AppState` takes until T06.
pub struct BootedMcp {
    /// Every connected server; shut it down when serving ends.
    pub fleet: McpFleet,
    /// The one server's call handle.
    pub mcp: McpHandle,
    /// The one server's tools.
    pub tools: Arc<Vec<ChatCompletionTool>>,
    /// The one server's handshake instructions.
    pub instructions: Arc<Option<String>>,
}

impl BootedMcp {
    /// The connected servers' names, in name order.
    pub fn server_names(&self) -> Vec<&ServerName> {
        self.fleet.servers().iter().map(|s| s.name()).collect()
    }
}

/// Why the MCP half of boot failed.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    /// The declared topology is unusable (config or environment).
    #[error(transparent)]
    Topology(#[from] TopologyError),
    /// TEMPORARY(T06): more than one server is declared.
    #[error(
        "config_error: [mcp.servers] declares {0} servers, but multi-server routing is not available yet — declare exactly one"
    )]
    MultipleServers(usize),
    /// A server failed to start, or not every server was ready by the deadline.
    #[error(transparent)]
    Fleet(#[from] FleetError),
}

/// Resolve `app_config`'s `[mcp.servers]` against `env` and start the fleet under its `[mcp]`
/// policy.
///
/// # Errors
///
/// [`BootError`]; on a fleet failure every session that opened is already closed.
pub async fn start_mcp(app_config: &AppConfig, env: &EnvView) -> Result<BootedMcp, BootError> {
    let topology = Topology::resolve(&app_config.mcp, env)?;
    // TEMPORARY(T06): the rest of the app consumes one server (one handle, one tool list, one
    // instructions string) until the tool catalog routes by server. T06 deletes this check.
    if topology.servers().len() > 1 {
        return Err(BootError::MultipleServers(topology.servers().len()));
    }
    let fleet = McpFleet::start(&topology, &app_config.mcp).await?;
    let server = &fleet.servers()[0];
    let (mcp, tools, instructions) = (
        server.handle(),
        server.tools().clone(),
        server.instructions().clone(),
    );
    Ok(BootedMcp {
        fleet,
        mcp,
        tools,
        instructions,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::config::McpServerConfig;
    use crate::mcp_client::ToolFailureKind;
    use crate::mcp_error_taint::{guarded, DATA_TOOLS};
    use crate::test_support::{FakeMcpHttp, FakeMcpMode, FakeMcpUrlShape};

    /// The shipped config with a short `[mcp].tool_call_timeout_ms` and `servers` declared.
    fn app_config(timeout_ms: u64, servers: &[(&str, &str)]) -> AppConfig {
        let mut config = AppConfig::load("config/config.toml").expect("shipped config loads");
        config.mcp.tool_call_timeout_ms = std::num::NonZeroU64::new(timeout_ms).expect("non-zero");
        config.mcp.servers = servers
            .iter()
            .map(|(name, url_env)| {
                (
                    (*name).to_string(),
                    McpServerConfig {
                        url_env: (*url_env).to_string(),
                        token_env: None,
                    },
                )
            })
            .collect();
        config
    }

    /// Item 4(a): the loaded `[mcp].tool_call_timeout_ms` reaches the connection boot opens —
    /// both the start deadline (a stalled `tools/list` fails boot at 400 ms, not the default 60 s)
    /// and the handle's call timeout (a hung `tools/call` times out at 400 ms). Substituting
    /// `McpConfig::default()` anywhere on that path makes the guard (10 s) or the elapsed-time
    /// assertions fail.
    #[tokio::test]
    async fn the_configured_call_timeout_reaches_the_fleet_deadline_and_every_handle() {
        guarded(async {
            let timeout = Duration::from_millis(400);
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            let env = EnvView::from_pairs([("DATACENTER_MCP_URL", fake.url.clone())]);
            let config = app_config(400, &[("datacenter", "DATACENTER_MCP_URL")]);

            let booted = tokio::time::timeout(Duration::from_secs(10), start_mcp(&config, &env))
                .await
                .expect("boot within the guard")
                .expect("boots");
            assert_eq!(booted.tools.len(), DATA_TOOLS.len());
            fake.set_mode(FakeMcpMode::Hang);
            let started = Instant::now();
            let failed = tokio::time::timeout(
                Duration::from_secs(10),
                booted.mcp.call_tool_text("bill_revenue", Default::default()),
            )
            .await
            .expect("the call ends within the guard")
            .expect_err("a hung call fails");
            assert_eq!(failed.kind(), ToolFailureKind::Timeout);
            assert!(started.elapsed() < timeout * 5, "{:?}", started.elapsed());
            booted.fleet.shutdown().await;

            fake.set_stall_tools_list(true);
            let started = Instant::now();
            let err = tokio::time::timeout(Duration::from_secs(10), start_mcp(&config, &env))
                .await
                .expect("boot ends within the guard")
                .err()
                .expect("a stalled tools/list fails boot");
            let elapsed = started.elapsed();
            assert!(
                matches!(&err, BootError::Fleet(FleetError::NotReady { deadline, .. }) if *deadline == timeout),
                "{err}"
            );
            assert!(elapsed >= timeout && elapsed < timeout * 5, "{elapsed:?}");
        })
        .await;
    }

    /// Item 5: boot rejects two declared servers with a config error, before connecting anything.
    #[tokio::test]
    async fn boot_rejects_more_than_one_server_until_multi_server_routing_exists() {
        let config = app_config(
            400,
            &[("datacenter", "DATACENTER_MCP_URL"), ("eng", "ENG_MCP_URL")],
        );
        // Unroutable addresses: nothing may be dialled.
        let env = EnvView::from_pairs([
            ("DATACENTER_MCP_URL", "http://192.0.2.1:9/mcp"),
            ("ENG_MCP_URL", "http://192.0.2.2:9/mcp"),
        ]);
        let err = tokio::time::timeout(Duration::from_secs(1), start_mcp(&config, &env))
            .await
            .expect("rejected without connecting")
            .err()
            .expect("two servers are rejected");
        assert!(matches!(err, BootError::MultipleServers(2)), "{err}");
        assert!(err
            .to_string()
            .contains("multi-server routing is not available yet"));
    }

    /// A topology error reaches the caller as such (D2 through the boot path).
    #[tokio::test]
    async fn boot_reports_an_unset_url_as_a_topology_error() {
        let config = app_config(400, &[("datacenter", "DATACENTER_MCP_URL")]);
        let err = start_mcp(&config, &EnvView::default())
            .await
            .err()
            .expect("unset URL");
        assert!(
            matches!(err, BootError::Topology(TopologyError::Unset { .. })),
            "{err}"
        );
    }
}
