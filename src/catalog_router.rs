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

//! Which tool catalog a request uses: one [`CatalogReceiver`] per Falcon-host variant
//! ([`crate::mcp_topology::Variant`]), looked up by the request's verified Falcon host.
//!
//! **The one selection point.** A turn takes ONE catalog at its start
//! ([`AppState::tool_catalog_for`](crate::appstate::AppState::tool_catalog_for)) and every
//! authorization, prompt, tool array and route of that turn comes from it, so a turn can never
//! mix two environments.
//!
//! **No implicit default.** With several variants, a host the router does not know gets `None`;
//! the caller fails closed instead of using the default variant. Boot checks that the router
//! covers every allowed Falcon host
//! ([`CatalogRouter::check_covers`]), so `None` only happens when a test changes the hosts after
//! building the state. With ONE variant every host maps to it: there is nothing to choose, and the
//! eval CLI's synthetic host (which is in no allowlist) keeps working.

use std::collections::HashMap;
use std::sync::Arc;

use crate::tool_catalog::{CatalogReceiver, ToolCatalog};

/// One variant as the router sees it: a URL-free label, its hosts, and its live catalog.
#[derive(Clone)]
pub struct RoutedVariant {
    label: String,
    hosts: Vec<String>,
    catalog: CatalogReceiver,
}

impl RoutedVariant {
    /// A variant for `hosts` (normalized Falcon base URLs) served by `catalog`.
    pub fn new(label: impl Into<String>, hosts: Vec<String>, catalog: CatalogReceiver) -> Self {
        Self {
            label: label.into(),
            hosts,
            catalog,
        }
    }

    /// The variant's label (`all`, or its hosts without scheme joined by `+`).
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The Falcon hosts it serves (empty for [`CatalogRouter::single`], which serves any host).
    pub fn hosts(&self) -> &[String] {
        &self.hosts
    }

    /// The variant's current catalog snapshot.
    pub fn catalog(&self) -> Arc<ToolCatalog> {
        self.catalog.borrow().clone()
    }

    /// A receiver for the variant's future catalogs (the greeting task waits on it).
    pub fn receiver(&self) -> CatalogReceiver {
        self.catalog.clone()
    }
}

/// Falcon host → variant. Built once at boot; immutable afterwards.
#[derive(Clone)]
pub struct CatalogRouter {
    variants: Vec<RoutedVariant>,
    by_host: HashMap<String, usize>,
    default_index: usize,
}

impl std::fmt::Debug for CatalogRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogRouter")
            .field(
                "variants",
                &self
                    .variants
                    .iter()
                    .map(|v| (&v.label, &v.hosts))
                    .collect::<Vec<_>>(),
            )
            .field("default_index", &self.default_index)
            .finish()
    }
}

/// Why a router cannot be built: the variants do not partition the hosts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouterError {
    /// No variant at all.
    #[error("internal: a catalog router needs at least one variant")]
    Empty,
    /// One host in two variants.
    #[error("internal: Falcon host {0} is in two MCP variants")]
    DuplicateHost(String),
    /// The default host is in no variant.
    #[error("internal: the default Falcon host {0} is in no MCP variant")]
    NoDefault(String),
    /// An allowed Falcon host has no variant.
    #[error("config_error: the allowed Falcon host {0} has no MCP variant")]
    Uncovered(String),
}

impl CatalogRouter {
    /// One variant for every host.
    pub fn single(catalog: CatalogReceiver) -> Self {
        Self {
            variants: vec![RoutedVariant::new("all", Vec::new(), catalog)],
            by_host: HashMap::new(),
            default_index: 0,
        }
    }

    /// Several variants; `default_host` must be in one of them and no host in two.
    ///
    /// # Errors
    ///
    /// [`RouterError`] when the variants do not partition the hosts.
    pub fn new(default_host: &str, variants: Vec<RoutedVariant>) -> Result<Self, RouterError> {
        if variants.is_empty() {
            return Err(RouterError::Empty);
        }
        if variants.len() == 1 {
            let mut router = Self::single(variants[0].catalog.clone());
            router.variants = variants;
            return Ok(router);
        }
        let mut by_host = HashMap::new();
        for (index, variant) in variants.iter().enumerate() {
            for host in &variant.hosts {
                if by_host.insert(host.clone(), index).is_some() {
                    return Err(RouterError::DuplicateHost(host.clone()));
                }
            }
        }
        let default_index = *by_host
            .get(default_host)
            .ok_or_else(|| RouterError::NoDefault(default_host.to_string()))?;
        Ok(Self {
            variants,
            by_host,
            default_index,
        })
    }

    /// The variant serving `host`: the only one when there is one, else the one listing it.
    pub fn index_for(&self, host: &str) -> Option<usize> {
        if self.variants.len() == 1 {
            Some(0)
        } else {
            self.by_host.get(host).copied()
        }
    }

    /// The current catalog of `host`'s variant, or `None` (fail closed — never the default).
    pub fn for_host(&self, host: &str) -> Option<Arc<ToolCatalog>> {
        self.index_for(host)
            .map(|index| self.variants[index].catalog())
    }

    /// The default host's variant.
    pub fn default_variant(&self) -> &RoutedVariant {
        &self.variants[self.default_index]
    }

    /// Its index (for state kept per variant, such as greetings).
    pub fn default_index(&self) -> usize {
        self.default_index
    }

    /// Every variant, in boot order (the default host's first).
    pub fn variants(&self) -> &[RoutedVariant] {
        &self.variants
    }

    /// Every one of `hosts` maps to a variant.
    ///
    /// # Errors
    ///
    /// [`RouterError::Uncovered`] for the first host that does not.
    pub fn check_covers<'a>(
        &self,
        hosts: impl IntoIterator<Item = &'a str>,
    ) -> Result<(), RouterError> {
        for host in hosts {
            if self.index_for(host).is_none() {
                return Err(RouterError::Uncovered(host.to_string()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_catalog::ToolCatalog;

    fn receiver() -> CatalogReceiver {
        crate::test_support::publish(&Arc::new(ToolCatalog::build(Vec::new())))
    }

    fn variant(label: &str, hosts: &[&str]) -> RoutedVariant {
        RoutedVariant::new(
            label,
            hosts.iter().map(|h| (*h).to_string()).collect(),
            receiver(),
        )
    }

    /// TC-B06: one variant serves every host, including one in no allowlist.
    #[test]
    fn a_single_variant_serves_any_host() {
        let router = CatalogRouter::single(receiver());
        assert_eq!(router.index_for("https://no-identity.invalid"), Some(0));
        assert!(router.for_host("https://anything.example").is_some());
        router
            .check_covers(["https://a.example", "https://b.example"])
            .expect("covers everything");
    }

    /// TC-B05: with several variants an unknown host gets nothing, never the default.
    #[test]
    fn an_unknown_host_gets_no_catalog_when_there_are_several_variants() {
        let router = CatalogRouter::new(
            "https://dev.example",
            vec![
                variant("dev", &["https://dev.example"]),
                variant("rt", &["https://rt.example"]),
            ],
        )
        .expect("valid");
        assert_eq!(router.index_for("https://dev.example"), Some(0));
        assert_eq!(router.index_for("https://rt.example"), Some(1));
        assert_eq!(router.index_for("https://prod.example"), None);
        assert!(router.for_host("https://prod.example").is_none());
        assert_eq!(router.default_variant().label(), "dev");
        assert_eq!(
            router.check_covers(["https://dev.example", "https://prod.example"]),
            Err(RouterError::Uncovered("https://prod.example".into()))
        );
    }

    /// The variants must partition the hosts and contain the default host.
    #[test]
    fn variants_that_do_not_partition_the_hosts_are_rejected() {
        assert_eq!(
            CatalogRouter::new("https://dev.example", Vec::new()).err(),
            Some(RouterError::Empty)
        );
        assert_eq!(
            CatalogRouter::new(
                "https://dev.example",
                vec![
                    variant("a", &["https://dev.example"]),
                    variant("b", &["https://dev.example"]),
                ],
            )
            .err(),
            Some(RouterError::DuplicateHost("https://dev.example".into()))
        );
        assert_eq!(
            CatalogRouter::new(
                "https://dev.example",
                vec![
                    variant("a", &["https://rt.example"]),
                    variant("b", &["https://prod.example"]),
                ],
            )
            .err(),
            Some(RouterError::NoDefault("https://dev.example".into()))
        );
    }

    /// The default index points at the default host's variant even when it is not first.
    #[test]
    fn the_default_variant_follows_the_default_host() {
        let router = CatalogRouter::new(
            "https://rt.example",
            vec![
                variant("dev", &["https://dev.example"]),
                variant("rt", &["https://rt.example"]),
            ],
        )
        .expect("valid");
        assert_eq!(router.default_index(), 1);
        assert_eq!(router.default_variant().label(), "rt");
    }
}
