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

//! The MCP half of boot, shared by the server binary and the eval CLI: config → static grant
//! check → topology → fleet (its supervisor) → the first [`ToolCatalog`] snapshot.
//!
//! It takes the whole [`AppConfig`], not an `McpConfig`, so a caller cannot hand the fleet a
//! policy other than the loaded `[mcp]` table.
//!
//! Only config errors stop boot (Q3): a static grant error, an unusable topology. What the
//! upstreams do does not: [`start_mcp`] serves with the servers ready at the start deadline, and a
//! granted tool a ready server did not advertise is logged (server and tool) and answered
//! `upstream.source_unavailable` when a request needs it. [`start_mcp_all_ready`] keeps the
//! all-or-nothing start for the eval CLI's live mode.

use std::sync::Arc;

use crate::config::AppConfig;
use crate::mcp_fleet::{FleetError, McpFleet, StartMode};
use crate::mcp_topology::{EnvView, ServerName, Topology, TopologyError};
use crate::tool_catalog::{check_grants, granted_tools, GrantError, ToolCatalog};

/// The started fleet and the snapshot it published at the end of start.
pub struct BootedMcp {
    /// The supervisor of every declared server; subscribe to it for
    /// [`AppState`](crate::appstate::AppState) and shut it down when serving ends.
    pub fleet: McpFleet,
    /// The catalog at the end of start.
    pub catalog: Arc<ToolCatalog>,
}

impl BootedMcp {
    /// Every declared server's name, in name order.
    pub fn server_names(&self) -> Vec<&ServerName> {
        self.fleet.server_names().iter().collect()
    }
}

/// Why the MCP half of boot failed.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    /// A grant cannot work (the static check, before anything connects).
    #[error(transparent)]
    Grants(#[from] GrantError),
    /// The declared topology is unusable (config or environment).
    #[error(transparent)]
    Topology(#[from] TopologyError),
    /// [`start_mcp_all_ready`] only: a server failed to start, or not every server was ready by
    /// the deadline.
    #[error(transparent)]
    Fleet(#[from] FleetError),
}

/// Check `app_config`'s grants ([`check_grants`], no network), resolve its `[mcp.servers]`
/// against `env`, and start the fleet under its `[mcp]` policy in [`StartMode::Degraded`]: it
/// returns once every server's first attempt has ended, or at the start deadline, with whatever
/// is ready; the rest are retried in the background.
///
/// # Errors
///
/// [`BootError::Grants`] or [`BootError::Topology`] — config errors only.
pub async fn start_mcp(app_config: &AppConfig, env: &EnvView) -> Result<BootedMcp, BootError> {
    start(app_config, env, StartMode::Degraded).await
}

/// [`start_mcp`], all-or-nothing ([`StartMode::AllReady`]): the eval CLI's live mode, whose
/// numbers would silently describe a partial fleet otherwise.
///
/// # Errors
///
/// As [`start_mcp`], and [`BootError::Fleet`] when a server failed or was not ready by the
/// deadline; every session that opened is already closed.
pub async fn start_mcp_all_ready(
    app_config: &AppConfig,
    env: &EnvView,
) -> Result<BootedMcp, BootError> {
    start(app_config, env, StartMode::AllReady).await
}

async fn start(
    app_config: &AppConfig,
    env: &EnvView,
    mode: StartMode,
) -> Result<BootedMcp, BootError> {
    check_grants(app_config)?;
    let topology = Topology::resolve(&app_config.mcp, env)?;
    let fleet =
        McpFleet::start(&topology, &app_config.mcp, mode, granted_tools(app_config)).await?;
    let catalog = fleet.catalog();
    Ok(BootedMcp { fleet, catalog })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::config::McpServerConfig;
    use crate::mcp_client::ToolFailureKind;
    use crate::mcp_error_taint::guarded;
    use crate::test_support::{FakeMcpHttp, FakeMcpMode, FakeMcpUrlShape, SHIPPED_TOOLS};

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
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &SHIPPED_TOOLS).await;
            let env = EnvView::from_pairs([("DATACENTER_MCP_URL", fake.url.clone())]);
            let config = app_config(400, &[("datacenter", "DATACENTER_MCP_URL")]);

            let booted = tokio::time::timeout(Duration::from_secs(10), start_mcp(&config, &env))
                .await
                .expect("boot within the guard")
                .expect("boots");
            assert_eq!(booted.catalog.tool_names().len(), SHIPPED_TOOLS.len());
            fake.set_mode(FakeMcpMode::Hang);
            let (handle, wire) = booted
                .catalog
                .route("datacenter__bill_revenue")
                .expect("routed");
            let started = Instant::now();
            let failed = tokio::time::timeout(
                Duration::from_secs(10),
                handle.call_tool_text(wire, Default::default()),
            )
            .await
            .expect("the call ends within the guard")
            .expect_err("a hung call fails");
            assert_eq!(failed.kind(), ToolFailureKind::Timeout);
            assert!(started.elapsed() < timeout * 5, "{:?}", started.elapsed());
            booted.fleet.shutdown().await;

            fake.set_stall_tools_list(true);
            let started = Instant::now();
            let err = tokio::time::timeout(
                Duration::from_secs(10),
                start_mcp_all_ready(&config, &env),
            )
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

    /// Two declared servers boot into one catalog, and a model-facing name reaches its own server
    /// by the upstream's wire name: `eng__bill_revenue` and `eng__x__y` (the first `__` splits)
    /// are called on `eng` as `bill_revenue` and `x__y`; `datacenter` sees neither. Routing by
    /// the prefixed name, or to the wrong server, fails the `called_tools` assertions (and the
    /// fake's own check for a prefixed name on the wire).
    #[tokio::test]
    async fn two_servers_boot_into_one_catalog_and_each_name_reaches_its_own_server() {
        guarded(async {
            let datacenter = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &SHIPPED_TOOLS).await;
            let eng = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["bill_revenue", "x__y"]).await;
            let env = EnvView::from_pairs([
                ("DATACENTER_MCP_URL", datacenter.url.clone()),
                ("ENG_MCP_URL", eng.url.clone()),
            ]);
            let mut config = app_config(
                2_000,
                &[("datacenter", "DATACENTER_MCP_URL"), ("eng", "ENG_MCP_URL")],
            );
            // T09: an `eng__*` grant goes through boot's static check and is present in the
            // first snapshot (the route tests set `AppState`'s grants directly).
            config
                .insight_grants
                .fetcher
                .push("eng__bill_revenue".into());
            let booted = start_mcp(&config, &env).await.expect("boots");
            let names: Vec<&str> = booted.server_names().iter().map(|n| n.as_str()).collect();
            assert_eq!(names, ["datacenter", "eng"]);
            let granted = granted_tools(&config);
            assert!(granted.contains("eng__bill_revenue"));
            assert!(
                booted
                    .catalog
                    .missing(&granted)
                    .iter()
                    .all(|m| m.server != "eng"),
                "{:?}",
                booted.catalog.missing(&granted)
            );
            let names = booted.catalog.tool_names();
            for name in ["datacenter__bill_revenue", "eng__bill_revenue", "eng__x__y"] {
                assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
            }
            for name in ["eng__bill_revenue", "eng__x__y"] {
                let (handle, wire) = booted.catalog.route(name).expect("routed");
                handle
                    .call_tool_text(wire, Default::default())
                    .await
                    .expect("called");
            }
            assert_eq!(eng.called_tools(), vec!["bill_revenue", "x__y"]);
            assert!(datacenter.called_tools().is_empty());
            booted.fleet.shutdown().await;
        })
        .await;
    }

    /// A granted tool its server did not advertise no longer aborts boot: boot succeeds, the
    /// tool is not in the catalog, and the log names the server and the tool.
    #[tokio::test]
    async fn a_granted_tool_the_server_did_not_advertise_is_logged_not_fatal() {
        guarded(async {
            crate::test_support::install_tracing_capture();
            let advertised: Vec<&str> = SHIPPED_TOOLS
                .iter()
                .copied()
                .filter(|tool| *tool != "ss_ftm_projects")
                .collect();
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &advertised).await;
            let env = EnvView::from_pairs([("DATACENTER_MCP_URL", fake.url.clone())]);
            let config = app_config(2_000, &[("datacenter", "DATACENTER_MCP_URL")]);
            let booted = start_mcp(&config, &env).await.expect("boots");
            assert!(booted
                .catalog
                .lookup("datacenter__ss_ftm_projects")
                .is_none());
            assert!(booted.catalog.lookup("datacenter__bill_revenue").is_some());
            let log = crate::mcp_error_taint::captured_log();
            assert!(
                log.lines()
                    .any(|line| line.contains("granted MCP tool unavailable")
                        && line.contains("server=datacenter")
                        && line.contains("tool=datacenter__ss_ftm_projects")
                        && line.contains("not advertised")),
                "{log}"
            );
            booted.fleet.shutdown().await;
            assert_eq!(fake.deletes(), 1, "the session is closed at shutdown");
        })
        .await;
    }

    /// The static grant check runs before anything resolves or connects: a wildcard grant with no
    /// URL in the environment is a grant error, not an unset-URL topology error.
    #[tokio::test]
    async fn the_static_grant_check_runs_before_the_topology_or_any_connect() {
        let mut config = app_config(400, &[("datacenter", "DATACENTER_MCP_URL")]);
        config.insight_grants.fetcher.push("datacenter__*".into());
        let err = start_mcp(&config, &EnvView::default())
            .await
            .err()
            .expect("rejected");
        assert!(
            matches!(err, BootError::Grants(GrantError::Wildcard { .. })),
            "{err}"
        );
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
