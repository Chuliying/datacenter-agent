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
//! check → topology → fleet → [`ToolCatalog`] → the advertised-grant check.
//!
//! It takes the whole [`AppConfig`], not an `McpConfig`, so a caller cannot hand the fleet a
//! policy other than the loaded `[mcp]` table.

use crate::config::AppConfig;
use crate::mcp_fleet::{FleetError, McpFleet};
use crate::mcp_topology::{EnvView, ServerName, Topology, TopologyError};
use crate::tool_catalog::{check_grants, check_grants_advertised, GrantError, ToolCatalog};

/// The started fleet and the catalog built from it.
pub struct BootedMcp {
    /// Every connected server; shut it down when serving ends.
    pub fleet: McpFleet,
    /// The tool catalog of every connected server; publish it
    /// ([`ToolCatalog::publish`]) for [`AppState`](crate::appstate::AppState).
    pub catalog: ToolCatalog,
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
    /// A grant cannot work: the static check, before anything connects, or a granted tool its
    /// server did not advertise.
    #[error(transparent)]
    Grants(#[from] GrantError),
    /// The declared topology is unusable (config or environment).
    #[error(transparent)]
    Topology(#[from] TopologyError),
    /// A server failed to start, or not every server was ready by the deadline.
    #[error(transparent)]
    Fleet(#[from] FleetError),
}

/// Check `app_config`'s grants ([`check_grants`], no network), resolve its `[mcp.servers]`
/// against `env`, start the fleet under its `[mcp]` policy, build the [`ToolCatalog`], and check
/// that every granted tool was advertised ([`check_grants_advertised`]).
///
/// # Errors
///
/// [`BootError`]; when the fleet failed or a granted tool was not advertised, every session that
/// opened is already closed.
pub async fn start_mcp(app_config: &AppConfig, env: &EnvView) -> Result<BootedMcp, BootError> {
    check_grants(app_config)?;
    let topology = Topology::resolve(&app_config.mcp, env)?;
    let fleet = McpFleet::start(&topology, &app_config.mcp).await?;
    let catalog = ToolCatalog::from_fleet(&fleet);
    // Until T08 a granted tool its server did not advertise aborts boot; this is the one place.
    if let Err(err) = check_grants_advertised(app_config, &catalog) {
        fleet.shutdown().await;
        return Err(err.into());
    }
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
            let config = app_config(
                2_000,
                &[("datacenter", "DATACENTER_MCP_URL"), ("eng", "ENG_MCP_URL")],
            );
            let booted = start_mcp(&config, &env).await.expect("boots");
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

    /// A granted tool its server did not advertise aborts boot, naming the server and the tool,
    /// and the session that opened is closed (the server saw its `DELETE`).
    #[tokio::test]
    async fn a_granted_tool_the_server_did_not_advertise_aborts_boot() {
        guarded(async {
            let advertised: Vec<&str> = SHIPPED_TOOLS
                .iter()
                .copied()
                .filter(|tool| *tool != "ss_ftm_projects")
                .collect();
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &advertised).await;
            let env = EnvView::from_pairs([("DATACENTER_MCP_URL", fake.url.clone())]);
            let config = app_config(2_000, &[("datacenter", "DATACENTER_MCP_URL")]);
            let err = start_mcp(&config, &env).await.err().expect("boot aborts");
            assert!(
                matches!(&err, BootError::Grants(GrantError::NotAdvertised { server, name, .. })
                    if server == "datacenter" && name == "datacenter__ss_ftm_projects"),
                "{err}"
            );
            let text = err.to_string();
            assert!(
                text.contains("datacenter") && text.contains("ss_ftm_projects"),
                "{text}"
            );
            assert_eq!(fake.deletes(), 1, "the opened session is closed");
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
