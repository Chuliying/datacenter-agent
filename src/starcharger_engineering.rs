//! Opt-in engineering data source and the shared policy for its tools.

use anyhow::{ensure, Context, Result};

use crate::config::AppConfig;
use crate::tool_catalog::split_prefixed;

pub(crate) const INTENT: &str = "engineering";
pub(crate) const PERMISSION: &str = "hdrenewables:elecsvc:starcharger:engproj";
pub(crate) const SERVER: &str = "starcharger_eng";
pub(crate) const FETCHER_PROMPT: &str = "engineering_fetcher_system";
pub(crate) const ANALYST_PROMPT: &str = "engineering_analyst_system";
pub(crate) const WIRE_TOOLS: [&str; 7] = [
    "starcharger_get_site_detail",
    "starcharger_get_dashboard_periods",
    "starcharger_get_engineering_dashboard",
    "starcharger_search_sites",
    "starcharger_search_weekly_reports",
    "starcharger_search_survey_cases",
    "starcharger_compare_snapshots",
];

pub(crate) fn is_tool(name: &str) -> bool {
    split_prefixed(name).is_some_and(|(server, _)| server == SERVER)
}

/// Apply the pilot profile when its MCP server is explicitly declared in the manifest.
pub(crate) fn configure(config: &mut AppConfig) -> Result<()> {
    if !config.mcp.servers.contains_key(SERVER) {
        return Ok(());
    }
    config.get_prompt_by_id(FETCHER_PROMPT)?;
    config.get_prompt_by_id(ANALYST_PROMPT)?;
    let authz = config
        .authz
        .as_mut()
        .context("engineering pilot requires [authz]")?;
    let tools: Vec<String> = WIRE_TOOLS
        .iter()
        .map(|tool| format!("{SERVER}__{tool}"))
        .collect();
    ensure!(
        !authz.permission_tools.iter().any(|(permission, grant)| {
            permission != PERMISSION && grant.iter().any(|tool| is_tool(tool))
        }) && !authz
            .intent_tools
            .iter()
            .any(|(intent, grant)| { intent != INTENT && grant.iter().any(|tool| is_tool(tool)) })
            && !config
                .report_grants
                .fetcher
                .iter()
                .chain(&config.ss_report_grants.fetcher)
                .chain(&config.ss_chat_grants.fetcher)
                .chain(&config.ss_chat_grants.charter)
                .chain(&config.insight_grants.charter)
                .any(|tool| is_tool(tool)),
        "engineering MCP tools may only be granted to engineering insight"
    );
    authz
        .permission_tools
        .insert(PERMISSION.into(), tools.clone());
    authz.intent_tools.insert(INTENT.into(), tools.clone());
    config.insight_grants.fetcher.retain(|tool| !is_tool(tool));
    config.insight_grants.fetcher.extend(tools);
    Ok(())
}

/// Normalize an explicit SC station number without taking an ID from generated text.
pub(crate) fn station_code(input: &str) -> Option<String> {
    input
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .find_map(|word| {
            let bytes = word.as_bytes();
            (bytes.len() == 6
                && bytes[..2].eq_ignore_ascii_case(b"SC")
                && bytes[2..].iter().all(u8::is_ascii_digit))
            .then(|| word.to_ascii_uppercase())
        })
}

/// Only strong StarCharge markers override another business unit's normal routing.
pub(crate) fn names_starcharger(input: &str) -> bool {
    input.contains("星舟工程") || station_code(input).is_some()
}
