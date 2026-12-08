//! Opt-in engineering data source and the shared policy for its tools.

use anyhow::{ensure, Context, Result};
use chrono::NaiveDate;
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use crate::agent::payload::{ArtifactKey, ArtifactValue};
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

/// How the user asked the engineering tools to choose their source period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Timing {
    Default,
    Latest,
    Specified,
}

impl Timing {
    pub(crate) fn from_question(question: &str) -> Self {
        static PERIOD: OnceLock<regex::Regex> = OnceLock::new();
        let period = PERIOD.get_or_init(|| {
            regex::Regex::new(
                r"[0-9]{4}[-/年]|[0-9]{1,2}月|本[週周月季年]|上[週周月季年]|下[週周月季年]|今年|去年|明年|(?:最近|近|過去|未來|前)[0-9一二兩三四五六七八九十半最後]+(?:個)?[天日週周月季年]",
            ).expect("static engineering period pattern")
        });
        if period.is_match(question) {
            Self::Specified
        } else if ["最新", "latest"]
            .iter()
            .any(|word| question.contains(word))
        {
            Self::Latest
        } else {
            Self::Default
        }
    }

    /// Leave the MCP's optional period parameters unset unless the request selected a period.
    /// Comparison dates and required schema fields are left alone.
    pub(crate) fn prepare(self, tool: &str, schema: &Value, args: &mut Map<String, Value>) {
        if self == Self::Specified || tool == "starcharger_compare_snapshots" {
            return;
        }
        let keys: &[&str] =
            if self == Self::Latest && tool == "starcharger_get_engineering_dashboard" {
                &["as_of_date"]
            } else {
                &[
                    "as_of_date",
                    "period",
                    "period_type",
                    "year",
                    "week",
                    "week_start",
                    "week_end",
                    "start_date",
                    "end_date",
                    "from_date",
                    "to_date",
                ]
            };
        for key in keys {
            let required = schema["required"]
                .as_array()
                .is_some_and(|required| required.iter().any(|field| field.as_str() == Some(*key)));
            if !required {
                args.remove(*key);
            }
        }
    }
}

pub(crate) fn supports_snapshot(tool: &str) -> bool {
    matches!(
        tool,
        "starcharger_get_site_detail"
            | "starcharger_search_sites"
            | "starcharger_search_survey_cases"
    )
}

fn date(value: &Value) -> Option<NaiveDate> {
    let text = value.as_str()?;
    (text.len() == 10)
        .then(|| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok())
        .flatten()
}

fn snapshot_cutoff(result: &Value) -> Option<NaiveDate> {
    date(&result["source"]["data_as_of"])
        .or_else(|| date(&result["data_as_of"]))
        .or_else(|| date(&result["source"]["snapshot_data_cutoff_date"]))
        .or_else(|| date(&result["snapshot_data_cutoff_date"]))
}

/// Trust only an explicitly advertised later calendar date from the returned source metadata.
pub(crate) fn newer_snapshot(text: &str) -> Option<NaiveDate> {
    let result: Value = serde_json::from_str(text).ok()?;
    let newer = date(&result["source"]["newer_data_as_of"])
        .or_else(|| date(&result["newer_data_as_of"]))?;
    snapshot_cutoff(&result)
        .is_none_or(|current| newer > current)
        .then_some(newer)
}

pub(crate) fn reports_snapshot(text: &str, requested: NaiveDate) -> bool {
    serde_json::from_str(text)
        .ok()
        .and_then(|result| snapshot_cutoff(&result))
        == Some(requested)
}

/// Append source metadata directly from this turn's engineering artifacts.
pub(crate) fn with_source_notes(
    report: &str,
    artifacts: &HashMap<ArtifactKey, ArtifactValue>,
) -> String {
    let mut dates = BTreeSet::new();
    let mut period_dates = BTreeSet::new();
    let mut notes = BTreeSet::new();
    let mut has_data_result = false;
    for tool in WIRE_TOOLS {
        let key = ArtifactKey::new("fetcher", format!("{SERVER}__{tool}"));
        let Some(ArtifactValue::Text(text)) = artifacts.get(&key) else {
            continue;
        };
        let Ok(result) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let source = &result["source"];
        let destination = if tool == "starcharger_get_dashboard_periods" {
            &mut period_dates
        } else {
            has_data_result = true;
            &mut dates
        };
        for field in [
            "data_as_of",
            "snapshot_data_cutoff_date",
            "from_data_as_of",
            "to_data_as_of",
        ] {
            destination.extend(
                [date(&result[field]), date(&source[field])]
                    .into_iter()
                    .flatten(),
            );
        }
        for warning in source["warnings"].as_array().into_iter().flatten() {
            if let Some(text) = warning.as_str().or_else(|| warning["message"].as_str()) {
                notes.insert(format!("資料提醒：{}", plain_note(text)));
            }
        }
        if let Some(text) = result["forecast_unavailable_reason"]
            .as_str()
            .or_else(|| source["forecast_unavailable_reason"].as_str())
            .filter(|s| !s.trim().is_empty())
        {
            notes.insert(format!("預估未提供：{}", plain_note(text)));
        }
        if result["truncated"].as_bool() == Some(true) {
            notes.insert(truncation_note(&result));
        }
    }
    if !has_data_result {
        dates = period_dates;
    }
    let cutoff = if dates.is_empty() {
        "來源未提供".to_string()
    } else {
        dates
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("、")
    };
    let mut answer = format!("{report}\n\n**資料截止日：** {cutoff}");
    for note in notes {
        answer.push_str("\n\n");
        answer.push_str(&note);
    }
    answer
}

fn truncation_note(result: &Value) -> String {
    let Some(total) = result["total"].as_u64() else {
        return "清單已截斷，資料來源未提供總筆數。".into();
    };
    let shown = result["returned_count"].as_u64().or_else(|| {
        result["group_by"].is_null().then_some(())?;
        result["items"].as_array().map(|items| items.len() as u64)
    });
    match shown.and_then(|shown| total.checked_sub(shown)) {
        Some(remaining) => format!("清單已截斷，共 {total} 筆，尚有 {remaining} 筆未列。"),
        None => format!("清單已截斷，共 {total} 筆，未列筆數無法從來源確認。"),
    }
}

/// Render a bounded source string as text rather than as Markdown or HTML.
fn plain_note(text: &str) -> String {
    let mut note = String::new();
    for ch in text.chars().take(300) {
        match ch {
            '<' => note.push_str("&lt;"),
            '>' => note.push_str("&gt;"),
            '&' => note.push_str("&amp;"),
            '\\' | '\x60' | '*' | '_' | '[' | ']' | '(' | ')' | '!' | '~' => {
                note.push('\\');
                note.push(ch);
            }
            ch if ch.is_control() => note.push(' '),
            ch => note.push(ch),
        }
    }
    note
}
