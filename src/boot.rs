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

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::catalog_router::{CatalogRouter, RoutedVariant};
use crate::config::AppConfig;
use crate::mcp_fleet::{FleetError, McpFleet, StartMode};
use crate::mcp_topology::{EnvView, ServerName, Topology, TopologyError};
use crate::tool_catalog::{check_grants, granted_tools, split_prefixed, GrantError, ToolCatalog};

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

/// One started Falcon-host variant: its label, its hosts and the supervisor of its servers.
pub struct BootedVariant {
    /// The variant's URL-free label.
    pub label: String,
    /// The normalized Falcon hosts it serves.
    pub hosts: Vec<String>,
    /// The supervisor of its servers.
    pub fleet: McpFleet,
}

/// Every started variant ([`start_mcp_variants`]).
pub struct BootedVariants {
    default_host: String,
    variants: Vec<BootedVariant>,
}

impl BootedVariants {
    /// The variants, the default host's first.
    pub fn variants(&self) -> &[BootedVariant] {
        &self.variants
    }

    /// The router [`AppState`](crate::appstate::AppState) reads catalogs through.
    ///
    /// # Panics
    ///
    /// Never for a plan from [`Topology::resolve_variants`], whose variants partition the hosts.
    pub fn router(&self) -> CatalogRouter {
        CatalogRouter::new(
            &self.default_host,
            self.variants
                .iter()
                .map(|v| RoutedVariant::new(v.label.clone(), v.hosts.clone(), v.fleet.subscribe()))
                .collect(),
        )
        .expect("a variant plan partitions the allowed hosts and contains the default host")
    }

    /// Every declared server's name across the variants, deduplicated, in name order.
    pub fn server_names(&self) -> Vec<&ServerName> {
        let names: BTreeSet<&ServerName> = self
            .variants
            .iter()
            .flat_map(|v| v.fleet.server_names())
            .collect();
        names.into_iter().collect()
    }

    /// Shut every variant's fleet down concurrently: the whole shutdown is bounded by one fleet's
    /// close bound, not their sum.
    pub async fn shutdown(self) {
        futures::future::join_all(self.variants.into_iter().map(|v| v.fleet.shutdown())).await;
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

/// The server binary's boot: check the grants, resolve one topology per group of Falcon hosts
/// ([`Topology::resolve_variants`] against `allowed_hosts`, the resolved allowlist with the default
/// host first), log the config warnings, and start every variant's fleet concurrently in
/// [`StartMode::Degraded`]. Each fleet logs as `variant = <label>` and only watches the granted
/// tools of its own servers.
///
/// # Errors
///
/// [`BootError::Grants`] or [`BootError::Topology`] — config errors only.
pub async fn start_mcp_variants(
    app_config: &AppConfig,
    env: &EnvView,
    allowed_hosts: &[String],
) -> Result<BootedVariants, BootError> {
    check_grants(app_config)?;
    let plan = Topology::resolve_variants(&app_config.mcp, env, allowed_hosts)?;
    for warning in plan.warnings() {
        tracing::warn!("{warning}");
    }
    let granted = granted_tools(app_config);
    let variants = futures::future::try_join_all(plan.variants().iter().map(|variant| {
        let granted = granted_of(&granted, variant.topology());
        async move {
            let fleet = McpFleet::start_labeled(
                variant.topology(),
                &app_config.mcp,
                StartMode::Degraded,
                granted,
                variant.label(),
            )
            .await?;
            Ok::<_, BootError>(BootedVariant {
                label: variant.label().to_string(),
                hosts: variant.hosts().to_vec(),
                fleet,
            })
        }
    }))
    .await?;
    Ok(BootedVariants {
        default_host: plan.default_host().to_string(),
        variants,
    })
}

/// The eval CLI's live boot when the config gives Falcon hosts different endpoints: only the
/// default host's variant, all-or-nothing ([`StartMode::AllReady`]).
///
/// # Errors
///
/// As [`start_mcp_all_ready`].
pub async fn start_mcp_default_variant(
    app_config: &AppConfig,
    env: &EnvView,
    allowed_hosts: &[String],
) -> Result<BootedMcp, BootError> {
    check_grants(app_config)?;
    let variant =
        Topology::resolve_variants(&app_config.mcp, env, allowed_hosts)?.into_default_variant();
    let granted = granted_of(&granted_tools(app_config), variant.topology());
    let fleet = McpFleet::start_labeled(
        variant.topology(),
        &app_config.mcp,
        StartMode::AllReady,
        granted,
        variant.label(),
    )
    .await?;
    let catalog = fleet.catalog();
    Ok(BootedMcp { fleet, catalog })
}

/// The granted MCP tools whose server `topology` connects: a variant without a server (a
/// `disabled` host) must not log that server's tools as missing on every publish.
fn granted_of(granted: &BTreeSet<String>, topology: &Topology) -> BTreeSet<String> {
    let servers: BTreeSet<&str> = topology
        .servers()
        .iter()
        .map(|spec| spec.name().as_str())
        .collect();
    granted
        .iter()
        .filter(|tool| split_prefixed(tool).is_some_and(|(server, _)| servers.contains(server)))
        .cloned()
        .collect()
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
            .map(|(name, url_env)| ((*name).to_string(), McpServerConfig::shared(*url_env, None)))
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

    /// Per-host datacenter: dev on `DC_DEV_MCP_URL`, rt on `DC_RT_MCP_URL`.
    fn split_datacenter(timeout_ms: u64) -> AppConfig {
        let mut config = app_config(timeout_ms, &[("datacenter", "DC_DEV_MCP_URL")]);
        let entry = |url_env: &str| crate::config::McpEndpointConfig {
            url_env: Some(url_env.to_string()),
            ..Default::default()
        };
        config.mcp.servers.insert(
            "datacenter".into(),
            McpServerConfig {
                by_falcon_host: [
                    ("https://dev.example".to_string(), entry("DC_DEV_MCP_URL")),
                    ("https://rt.example".to_string(), entry("DC_RT_MCP_URL")),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            },
        );
        config
    }

    /// AC-001 at the boot seam: each variant's catalog routes to its own upstream, and the
    /// router picks the variant by host.
    #[tokio::test]
    async fn each_variant_routes_to_its_own_upstream() {
        guarded(async {
            let dev = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &SHIPPED_TOOLS).await;
            let rt = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &SHIPPED_TOOLS).await;
            let env = EnvView::from_pairs([
                ("DC_DEV_MCP_URL", dev.url.clone()),
                ("DC_RT_MCP_URL", rt.url.clone()),
            ]);
            let allowed = vec![
                "https://dev.example".to_string(),
                "https://rt.example".to_string(),
            ];
            let booted = tokio::time::timeout(
                Duration::from_secs(10),
                start_mcp_variants(&split_datacenter(2000), &env, &allowed),
            )
            .await
            .expect("boot within the guard")
            .expect("boots");
            assert_eq!(booted.variants().len(), 2);
            let router = booted.router();

            let catalog = router.for_host("https://rt.example").expect("rt variant");
            let (handle, wire) = catalog.route("datacenter__bill_revenue").expect("routed");
            handle
                .call_tool_text(wire, Default::default())
                .await
                .expect("rt call succeeds");
            assert_eq!((dev.tool_calls(), rt.tool_calls()), (0, 1));

            let catalog = router.for_host("https://dev.example").expect("dev variant");
            let (handle, wire) = catalog.route("datacenter__bill_revenue").expect("routed");
            handle
                .call_tool_text(wire, Default::default())
                .await
                .expect("dev call succeeds");
            assert_eq!((dev.tool_calls(), rt.tool_calls()), (1, 1));

            assert!(router.for_host("https://prod.example").is_none());
            booted.shutdown().await;
        })
        .await;
    }

    /// The eval CLI's entry point starts only the default host's variant.
    #[tokio::test]
    async fn the_default_variant_entry_point_connects_only_the_default_host() {
        guarded(async {
            let dev = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &SHIPPED_TOOLS).await;
            let env = EnvView::from_pairs([
                ("DC_DEV_MCP_URL", dev.url.clone()),
                ("DC_RT_MCP_URL", "http://127.0.0.1:9/mcp".to_string()),
            ]);
            let allowed = vec![
                "https://dev.example".to_string(),
                "https://rt.example".to_string(),
            ];
            let booted = tokio::time::timeout(
                Duration::from_secs(10),
                start_mcp_default_variant(&split_datacenter(2000), &env, &allowed),
            )
            .await
            .expect("boot within the guard")
            .expect("the default variant is all-ready");
            assert_eq!(booted.catalog.tool_names().len(), SHIPPED_TOOLS.len());
            booted.fleet.shutdown().await;
        })
        .await;
    }
}
