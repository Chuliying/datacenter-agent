//! Per-request authorization: grant narrowing, then availability.
//!
//! A request has three outcomes ([`AuthzOutcome`], plan 5.5), decided in this order:
//!
//! 1. **permission** — Falcon permission codes and config only ([`authorize_pipeline`],
//!    [`authorize_ss_chat`]); nothing about any upstream's state goes in. Refused →
//!    `authz.insufficient`.
//! 2. **availability** — the permitted tools against the request's ONE catalog snapshot
//!    ([`decide`]). A tool the snapshot lacks (its server unavailable, or no longer advertising
//!    it) → `upstream.source_unavailable`, HTTP 503.
//! 3. otherwise allowed.
//!
//! The order is the point: availability is looked at only for a caller already permitted, so a
//! caller without permission never learns that a source is down.

use std::collections::HashSet;

use crate::agent::toolset::dedup_grant;
use crate::config::AuthzConfig;
use crate::starcharger_engineering as engineering;
use crate::tool_catalog::{BuiltinTool, MissingTool, ToolCatalog};

/// The result of intersecting boot, permission, and intent grants.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthorizationDecision {
    /// Whether the request may enter the selected pipeline.
    pub allowed: bool,
    /// Data tools safe to expose to the selected fetcher.
    pub effective_data_grant: Vec<String>,
    /// Tools required by the selected intent or report pipeline.
    pub required_tools: Vec<String>,
    /// Required tools omitted by the effective grant.
    pub omitted_tools: Vec<String>,
    /// User-facing topic labels omitted from a degraded report.
    pub omitted_topics: Vec<String>,
    /// Tools safe to hand the selected charter, empty when no charter runs.
    pub charter_grant: Vec<String>,
    /// Code-backed output grant for the selected report composer.
    pub composer_grant: Vec<String>,
    /// Whether the report-pipeline predicate selected report semantics.
    pub report_pipeline: bool,
    /// Engineering period behavior, derived from validated request input after classification.
    pub(crate) engineering_timing: Option<engineering::Timing>,
}

/// Whether a caller may see the **data-aware** greeting.
///
/// Greetings are pre-generated at boot from everything the greeting fetcher may call
/// (`[insight.grants].fetcher`), so a single greeting can quote revenue, member and station
/// figures. A caller therefore only qualifies when their Falcon permissions unlock *every* tool
/// in that grant; anyone narrower gets the neutral greeting instead. Conservative on purpose: a
/// finance-only role loses the data greeting rather than risk seeing a member figure it may not
/// query. An empty grant never qualifies.
pub fn greeting_scope_allows(
    config: &AuthzConfig,
    permission_codes: &HashSet<String>,
    greeting_fetcher_grant: &[String],
) -> bool {
    let required = dedup_grant(greeting_fetcher_grant);
    if required.is_empty() {
        return false;
    }
    let granted = permission_codes
        .iter()
        .filter_map(|code| config.permission_tools.get(code))
        .flatten()
        .cloned()
        .collect::<HashSet<_>>();
    required.iter().all(|tool| granted.contains(tool))
}

/// The `ss-chat` capability id advertised by `/greeting`.
pub const SS_CHAT_CAPABILITY: &str = "ss-chat";

/// Intents whose meta-role makes them meaningless as a user-facing capability.
const NON_CAPABILITY_INTENTS: [&str; 2] = ["unknown", "report"];

/// The analysis topics a caller can actually run, for `/greeting`'s `capabilities`.
///
/// An intent qualifies when every tool it requires is unlocked by the caller's permission
/// grant (an intent that requires no tools always qualifies); `unknown` and `report` are
/// never listed. `ss-chat` is appended when any `[authz].ss_chat_permissions` code is held.
/// Pass `None` for an unauthenticated caller to get the full list (legacy behaviour).
pub fn greeting_capabilities(
    config: &AuthzConfig,
    permission_codes: Option<&HashSet<String>>,
) -> Vec<String> {
    let granted = permission_codes.map(|codes| {
        codes
            .iter()
            .filter_map(|code| config.permission_tools.get(code))
            .flatten()
            .cloned()
            .collect::<HashSet<_>>()
    });
    let mut capabilities = config
        .intent_tools
        .iter()
        .filter(|(intent, _)| !NON_CAPABILITY_INTENTS.contains(&intent.as_str()))
        .filter(|(intent, required)| {
            intent.as_str() != engineering::INTENT
                || (!required.is_empty()
                    && permission_codes
                        .is_some_and(|codes| codes.contains(engineering::PERMISSION)))
        })
        .filter(|(_, required)| match &granted {
            None => true,
            Some(granted) => required.iter().all(|tool| granted.contains(tool)),
        })
        .map(|(intent, _)| intent.clone())
        .collect::<Vec<_>>();
    let ss_chat = match permission_codes {
        None => !config.ss_chat_permissions.is_empty(),
        Some(codes) => config
            .ss_chat_permissions
            .iter()
            .any(|code| codes.contains(code)),
    };
    if ss_chat {
        capabilities.push(SS_CHAT_CAPABILITY.to_string());
    }
    capabilities
}

/// Intersect boot data grants, Falcon permission grants, and required intent tools.
#[allow(clippy::too_many_arguments)]
pub fn authorize_pipeline(
    config: &AuthzConfig,
    boot_data_grant: &[String],
    permission_codes: &HashSet<String>,
    intent: &str,
    wants_report_pipeline: bool,
    charter_grant: &[String],
    composer_grant: &[String],
) -> AuthorizationDecision {
    let boot_grant = dedup_grant(boot_data_grant);
    let required_tools = if wants_report_pipeline {
        config
            .intent_tools
            .get("report")
            .map(|grant| dedup_grant(grant))
            .unwrap_or_default()
    } else {
        config
            .intent_tools
            .get(intent)
            .map(|grant| dedup_grant(grant))
            .unwrap_or_default()
    };

    let permission_set: HashSet<String> = permission_codes
        .iter()
        .filter_map(|code| config.permission_tools.get(code))
        .flatten()
        .cloned()
        .collect();
    let required_set: HashSet<String> = required_tools.iter().cloned().collect();
    let effective_data_grant = boot_grant
        .into_iter()
        .filter(|tool| permission_set.contains(tool) && required_set.contains(tool))
        .filter(|tool| {
            engineering::is_tool(tool) == (intent == engineering::INTENT && !wants_report_pipeline)
        })
        .collect::<Vec<_>>();
    let effective_set: HashSet<String> = effective_data_grant.iter().cloned().collect();
    let omitted_tools = required_tools
        .iter()
        .filter(|tool| !effective_set.contains(*tool))
        .cloned()
        .collect::<Vec<_>>();
    let omitted_topics = if intent == engineering::INTENT
        && !wants_report_pipeline
        && (required_tools.is_empty()
            || !omitted_tools.is_empty()
            || !permission_codes.contains(engineering::PERMISSION))
    {
        vec!["星舟工程專案".into()]
    } else if wants_report_pipeline {
        ["revenue", "charging", "member"]
            .into_iter()
            .filter(|topic| {
                config
                    .intent_tools
                    .get(*topic)
                    .map(|tools| {
                        tools
                            .iter()
                            .any(|tool| !effective_data_grant.iter().any(|grant| grant == tool))
                    })
                    .unwrap_or(false)
            })
            .map(str::to_string)
            .collect()
    } else if !omitted_tools.is_empty() {
        vec![intent.to_string()]
    } else {
        Vec::new()
    };
    let allowed = if required_tools.is_empty()
        || (intent == engineering::INTENT
            && !wants_report_pipeline
            && !permission_codes.contains(engineering::PERMISSION))
    {
        false
    } else if wants_report_pipeline {
        !effective_data_grant.is_empty()
    } else {
        omitted_tools.is_empty()
    };

    let charter_grant = if allowed && !wants_report_pipeline {
        narrow_charter(charter_grant, &effective_data_grant)
    } else {
        Vec::new()
    };
    AuthorizationDecision {
        allowed,
        effective_data_grant,
        required_tools,
        omitted_tools,
        omitted_topics,
        charter_grant,
        composer_grant: if allowed && wants_report_pipeline {
            composer_grant.to_vec()
        } else {
            Vec::new()
        },
        report_pipeline: wants_report_pipeline,
        engineering_timing: None,
    }
}

/// `/ss-chat/stream`'s authorization: permission-set membership instead of intent requirements.
///
/// Holding **any** code in `[authz].ss_chat_permissions` unlocks the full SS grant; holding
/// none — including holding only the `startrade-power` *parent* page, if the config lists only
/// sub-pages — refuses. Permission only: whether the grant's tools are available right now is
/// [`decide`]'s question, asked after this one. `omitted_topics` stays empty: SS has no degraded
/// mode today, the answer is all-or-nothing.
pub fn authorize_ss_chat(
    config: &AuthzConfig,
    ss_grant: &[String],
    permission_codes: &std::collections::HashSet<String>,
    charter_grant: &[String],
) -> AuthorizationDecision {
    let allowed = config
        .ss_chat_permissions
        .iter()
        .any(|code| permission_codes.contains(code));
    let effective_data_grant = if allowed {
        ss_grant
            .iter()
            .filter(|tool| !engineering::is_tool(tool))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let charter_grant = if allowed {
        narrow_charter(charter_grant, &effective_data_grant)
    } else {
        Vec::new()
    };
    AuthorizationDecision {
        allowed,
        required_tools: ss_grant.to_vec(),
        omitted_tools: Vec::new(),
        omitted_topics: Vec::new(),
        effective_data_grant,
        charter_grant,
        composer_grant: Vec::new(),
        report_pipeline: false,
        engineering_timing: None,
    }
}

/// A charter may emit charts and reuse the data tools granted to this turn.
fn narrow_charter(configured: &[String], data_grant: &[String]) -> Vec<String> {
    dedup_grant(configured)
        .into_iter()
        .filter(|tool| tool == BuiltinTool::EmitChart.name() || data_grant.contains(tool))
        .collect()
}

/// A request's authorization outcome (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthzOutcome {
    /// Permitted, and every permitted tool is in the snapshot.
    Allowed(AuthorizationDecision),
    /// Not permitted (`authz.insufficient`). Decided without looking at the snapshot.
    Insufficient(AuthorizationDecision),
    /// Permitted, but these permitted tools are not in the snapshot
    /// (`upstream.source_unavailable`).
    SourceUnavailable(Vec<MissingTool>),
}

/// The availability half: a permission `decision` against the request's `catalog` snapshot.
/// A refused decision is returned as [`AuthzOutcome::Insufficient`] before the snapshot is read;
/// a permitted one is [`AuthzOutcome::SourceUnavailable`] when any tool it would hand a stage —
/// data grant, charter grant, composer grant — is missing from the snapshot.
pub fn decide(decision: AuthorizationDecision, catalog: &ToolCatalog) -> AuthzOutcome {
    if !decision.allowed {
        return AuthzOutcome::Insufficient(decision);
    }
    let missing = catalog.missing(
        decision
            .effective_data_grant
            .iter()
            .chain(&decision.charter_grant)
            .chain(&decision.composer_grant),
    );
    if missing.is_empty() {
        AuthzOutcome::Allowed(decision)
    } else {
        AuthzOutcome::SourceUnavailable(missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FINANCE: &str = "hdrenewables:elecsvc:starcharger:finance";
    const OPPERF: &str = "hdrenewables:elecsvc:starcharger:opperf";
    const BIZDEV: &str = "hdrenewables:elecsvc:starcharger:bizdev";

    fn config() -> AuthzConfig {
        crate::config::AppConfig::load("config/config.toml")
            .expect("shipped config should load")
            .authz
            .expect("shipped config declares authz")
    }

    /// The real `[insight.grants].fetcher` ceiling.
    fn shipped_insight_fetcher_grant() -> Vec<String> {
        crate::config::AppConfig::load("config/config.toml")
            .expect("shipped config should load")
            .insight_grants
            .fetcher
    }

    /// Every starcharger data tool, as a boot grant that does not narrow (there is no wildcard).
    fn all_data_tools() -> Vec<String> {
        [
            "datacenter__bill_revenue",
            "datacenter__station_revenue_ranking",
            "datacenter__bill_charge",
            "datacenter__business_metrics",
            "datacenter__member_analysis",
            "datacenter__bill_member_analysis",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }

    fn permissions(code: &str) -> HashSet<String> {
        [code.to_string()].into_iter().collect()
    }

    const ENGPROJ: &str = "hdrenewables:elecsvc:starcharger:engproj";

    /// The data-aware greeting requires every greeting-fetcher tool to be unlocked.
    #[test]
    fn greeting_scope_requires_the_whole_greeting_grant() {
        let config = config();
        let grant = shipped_insight_fetcher_grant();
        let all = [FINANCE, OPPERF, BIZDEV]
            .into_iter()
            .map(str::to_string)
            .collect::<HashSet<_>>();
        assert!(greeting_scope_allows(&config, &all, &grant));
    }

    /// A page-only role (engproj maps to no tools) and a partial role both get the neutral greeting.
    #[test]
    fn greeting_scope_is_neutral_for_page_only_and_partial_roles() {
        let config = config();
        let grant = shipped_insight_fetcher_grant();
        assert!(!greeting_scope_allows(
            &config,
            &permissions(ENGPROJ),
            &grant
        ));
        assert!(!greeting_scope_allows(
            &config,
            &permissions(FINANCE),
            &grant
        ));
        assert!(!greeting_scope_allows(&config, &HashSet::new(), &grant));
    }

    /// Capabilities list exactly the intents a caller can run; page-only roles get none.
    #[test]
    fn greeting_capabilities_follow_the_permission_grant() {
        let config = config();
        let all = [FINANCE, OPPERF, BIZDEV]
            .into_iter()
            .map(str::to_string)
            .collect::<HashSet<_>>();
        let full = greeting_capabilities(&config, Some(&all));
        for intent in ["revenue", "charging", "member", "site-build"] {
            assert!(
                full.contains(&intent.to_string()),
                "{intent} missing from {full:?}"
            );
        }
        assert!(!full.contains(&"unknown".to_string()));
        assert!(!full.contains(&"report".to_string()));
        assert!(!full.contains(&SS_CHAT_CAPABILITY.to_string()));

        let finance_only = greeting_capabilities(&config, Some(&permissions(FINANCE)));
        assert!(finance_only.contains(&"revenue".to_string()));
        assert!(!finance_only.contains(&"charging".to_string()));
        assert!(!finance_only.contains(&"member".to_string()));

        // engproj maps to no tools, and `site-build` now requires `business_metrics`: a page-only
        // role has no capability at all (the greeting no longer advertises a topic it will refuse).
        let page_only = greeting_capabilities(&config, Some(&permissions(ENGPROJ)));
        assert!(page_only.is_empty(), "{page_only:?}");

        let none = greeting_capabilities(&config, Some(&HashSet::new()));
        assert!(none.is_empty(), "{none:?}");

        // opperf unlocks `business_metrics`, so it carries both `charging` and `site-build`.
        let opperf_only = greeting_capabilities(&config, Some(&permissions(OPPERF)));
        assert!(opperf_only.contains(&"charging".to_string()));
        assert!(opperf_only.contains(&"site-build".to_string()));

        let ss = greeting_capabilities(
            &config,
            Some(&permissions("hdrenewables:elecsvc:startrade-power:finance")),
        );
        assert!(ss.contains(&SS_CHAT_CAPABILITY.to_string()));

        let legacy = greeting_capabilities(&config, None);
        assert!(
            legacy.contains(&"revenue".to_string())
                && legacy.contains(&SS_CHAT_CAPABILITY.to_string())
        );
    }

    /// An empty greeting grant can never qualify, whatever the caller holds.
    #[test]
    fn greeting_scope_denies_on_empty_grant() {
        let config = config();
        let all = [FINANCE, OPPERF, BIZDEV]
            .into_iter()
            .map(str::to_string)
            .collect::<HashSet<_>>();
        assert!(!greeting_scope_allows(&config, &all, &[]));
    }

    /// The SS gate: any configured startrade-power sub-page unlocks the full SS grant.
    #[test]
    fn ss_chat_any_configured_permission_unlocks_the_grant() {
        let ss_grant: Vec<String> = [
            "datacenter__ss_sunshine_hours",
            "datacenter__ss_energy_storage",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let decision = authorize_ss_chat(
            &config(),
            &ss_grant,
            &permissions("hdrenewables:elecsvc:startrade-power:finance"),
            &["emit_chart".into()],
        );
        assert!(decision.allowed);
        assert_eq!(decision.effective_data_grant, ss_grant);
        assert!(!decision.report_pipeline);
    }

    /// The SS gate refuses without a configured permission — including the startrade-power
    /// *parent* page (AC-008's rule carries over) and a starcharger-only permission set.
    #[test]
    fn ss_chat_refuses_parent_only_and_other_unit_permissions() {
        let ss_grant: Vec<String> = vec!["datacenter__ss_sunshine_hours".to_string()];
        for code in [
            "hdrenewables:elecsvc:startrade-power",
            "hdrenewables:elecsvc:starcharger:finance",
        ] {
            let decision = authorize_ss_chat(
                &config(),
                &ss_grant,
                &permissions(code),
                &["emit_chart".into()],
            );
            assert!(!decision.allowed, "`{code}` must not unlock the SS grant");
            assert!(decision.effective_data_grant.is_empty());
        }
    }

    /// AC-008: holding only the business-unit parent page grants nothing.
    ///
    /// Falcon issues page-level permissions, so a user can hold the starcharger overview page
    /// without any of its four sub-pages. The parent is not a wildcard over its children, and
    /// treating it as one would silently hand every topic to someone Falcon only let into the
    /// landing page. The expected outcome is an empty grant and a refusal, not a partial answer.
    #[test]
    /// S-RUNTIME-SEC-02 AC-008
    fn ac008_business_unit_parent_permission_grants_no_tools() {
        for intent in ["revenue", "charging", "member", "report"] {
            let decision = authorize_pipeline(
                &config(),
                &all_data_tools(),
                &permissions("hdrenewables:elecsvc:starcharger"),
                intent,
                intent == "report",
                &["emit_chart".into()],
                &["emit_report".into()],
            );

            assert!(
                !decision.allowed,
                "parent-only permission must not authorize `{intent}`"
            );
            assert!(
                decision.effective_data_grant.is_empty(),
                "parent-only permission must yield no data tools for `{intent}`"
            );
        }
    }

    /// AC-022 companion: a permission for a different business unit is equally empty here,
    /// because every MCP endpoint this runtime knows about serves starcharger.
    #[test]
    fn ac008_another_business_unit_permission_grants_no_tools() {
        let decision = authorize_pipeline(
            &config(),
            &all_data_tools(),
            &permissions("hdrenewables:elecsvc:startrade-power:finance"),
            "revenue",
            false,
            &["emit_chart".into()],
            &["emit_report".into()],
        );

        assert!(!decision.allowed);
        assert!(decision.effective_data_grant.is_empty());
    }

    /// AC-022: the gate keys off the tools the intent *requires*, not merely whether the
    /// narrowed set is non-empty — a finance-only user still holds finance tools.
    #[test]
    /// S-RUNTIME-SEC-02 AC-022
    fn finance_permission_cannot_authorize_a_member_intent() {
        let decision = authorize_pipeline(
            &config(),
            &all_data_tools(),
            &permissions(FINANCE),
            "member",
            false,
            &["emit_chart".into()],
            &["emit_report".into()],
        );

        assert!(!decision.allowed);
        assert!(decision.effective_data_grant.is_empty());
    }

    #[test]
    fn strict_intent_requires_all_required_tools_not_just_one() {
        let decision = authorize_pipeline(
            &config(),
            &["datacenter__bill_revenue".into()],
            &permissions(FINANCE),
            "revenue",
            false,
            &["emit_chart".into()],
            &["emit_report".into()],
        );

        assert_eq!(
            decision.effective_data_grant,
            vec!["datacenter__bill_revenue".to_string()]
        );
        assert!(
            !decision.allowed,
            "partial strict intent access must default-deny"
        );
        assert_eq!(
            decision.omitted_tools,
            vec!["datacenter__station_revenue_ranking".to_string()]
        );
    }

    #[test]
    /// S-RUNTIME-SEC-02 AC-007
    fn the_boot_grant_is_intersected_and_only_the_selected_output_grant_is_used() {
        let decision = authorize_pipeline(
            &config(),
            &all_data_tools(),
            &permissions(BIZDEV),
            "member",
            false,
            &["emit_chart".into()],
            &["emit_report".into()],
        );

        assert_eq!(
            decision.effective_data_grant,
            vec![
                "datacenter__member_analysis".to_string(),
                "datacenter__bill_member_analysis".to_string()
            ]
        );
        assert!(decision.allowed);
        assert_eq!(decision.charter_grant, ["emit_chart"]);
        assert!(decision.composer_grant.is_empty());
    }

    #[test]
    fn report_predicate_allows_partial_access_for_a_mixed_prompt() {
        let decision = authorize_pipeline(
            &config(),
            &all_data_tools(),
            &permissions(FINANCE),
            "revenue",
            true,
            &["emit_chart".into()],
            &["emit_report".into()],
        );

        assert!(decision.report_pipeline);
        assert!(
            decision.allowed,
            "report uses the non-empty partial-grant exception"
        );
        assert_eq!(
            decision.effective_data_grant,
            vec![
                "datacenter__bill_revenue".to_string(),
                "datacenter__station_revenue_ranking".to_string()
            ]
        );
        assert_eq!(decision.omitted_tools.len(), 4);
        assert!(decision.charter_grant.is_empty(), "reports have no charter");
        assert_eq!(decision.composer_grant, ["emit_report"]);
    }

    #[test]
    fn insight_charter_uses_the_effective_data_grant_and_keeps_its_builtin() {
        let decision = authorize_pipeline(
            &config(),
            &all_data_tools(),
            &permissions(FINANCE),
            "revenue",
            false,
            &[
                "emit_chart".into(),
                "datacenter__member_analysis".into(),
                "datacenter__bill_revenue".into(),
            ],
            &["emit_report".into()],
        );
        assert!(decision.allowed);
        assert_eq!(
            decision.charter_grant,
            ["emit_chart", "datacenter__bill_revenue"]
        );
    }

    #[test]
    fn ss_charter_uses_its_route_data_grant_and_keeps_its_builtin() {
        let decision = authorize_ss_chat(
            &config(),
            &["datacenter__ss_sunshine_hours".into()],
            &permissions("hdrenewables:elecsvc:startrade-power:finance"),
            &[
                "emit_chart".into(),
                "datacenter__ss_sunshine_hours".into(),
                "datacenter__member_analysis".into(),
            ],
        );
        assert!(decision.allowed);
        assert_eq!(
            decision.charter_grant,
            ["emit_chart", "datacenter__ss_sunshine_hours"]
        );
    }

    #[test]
    fn unknown_or_empty_required_intent_is_default_deny() {
        let decision = authorize_pipeline(
            &config(),
            &all_data_tools(),
            &permissions(OPPERF),
            "unknown",
            false,
            &[],
            &[],
        );

        assert!(!decision.allowed);
        assert!(decision.effective_data_grant.is_empty());
    }
    #[test]
    /// S-RUNTIME-SEC-02 AC-007 / FR-004, under the shipped boot ceiling.
    ///
    /// PRD 表列 `member` -> {member_analysis, bill_member_analysis}，權限碼 bizdev 同樣解到
    /// 兩個。非 report 路徑是嚴格規則（`omitted_tools` 必須為空），所以只要
    /// `[insight.grants].fetcher` 少一個，持有正確權限的 bizdev 使用者就會被永久拒絕。
    fn member_intent_is_allowed_for_bizdev_under_the_shipped_insight_ceiling() {
        let decision = authorize_pipeline(
            &config(),
            &shipped_insight_fetcher_grant(),
            &permissions(BIZDEV),
            "member",
            false,
            &["emit_chart".into()],
            &["emit_report".into()],
        );

        assert!(
            decision.omitted_tools.is_empty(),
            "the shipped insight ceiling must cover every tool the `member` intent requires, \
             otherwise a correctly-permissioned bizdev user is denied forever; omitted: {:?}",
            decision.omitted_tools
        );
        assert!(decision.allowed);
        assert_eq!(
            decision.effective_data_grant,
            vec![
                "datacenter__member_analysis".to_string(),
                "datacenter__bill_member_analysis".to_string()
            ]
        );
    }
}
