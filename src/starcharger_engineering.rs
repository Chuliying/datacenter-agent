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
                r"(?x)
                [0-9]{4}(?:[-/]|\s*年) |
                [0-9]{1,2}\s*月 |
                [本上下]\s*(?:個\s*)?[週周月季年] |
                今年|去年|明年 |
                第\s*[0-9一二兩三四五六七八九十]+\s*[週周季] |
                (?:最近|近|過去|未來|前)\s*[0-9一二兩三四五六七八九十半最後]+\s*(?:個\s*)?[天日週周月季年]",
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
                    "month",
                    "quarter",
                    "week",
                    "week_start",
                    "week_end",
                    "start_date",
                    "end_date",
                    "from_date",
                    "to_date",
                ]
            };
        let weekly_window = (self == Self::Default && tool == "starcharger_search_weekly_reports")
            .then_some("recent_weeks");
        for key in keys.iter().copied().chain(weekly_window) {
            let required = schema["required"]
                .as_array()
                .is_some_and(|required| required.iter().any(|field| field.as_str() == Some(key)));
            if !required {
                args.remove(key);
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
    source_date(result, "data_as_of").or_else(|| source_date(result, "snapshot_data_cutoff_date"))
}

fn source_date(result: &Value, field: &str) -> Option<NaiveDate> {
    date(&result["source"][field]).or_else(|| date(&result[field]))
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

const FORECAST_REASON_FIELD: &str = "forecast_unavailable_reason";

fn chinese_forecast_reason(reason: &str) -> Option<&str> {
    match reason.trim() {
        "" => None,
        "no_same_cutoff_data" => Some("無同截止日資料"),
        "no_mergeable_forecast" => Some("無可合併的預計資料"),
        text if text.chars().any(|ch| matches!(ch, '\u{3400}'..='\u{9fff}')) => Some(text),
        _ => Some("資料來源未提供中文原因"),
    }
}

fn localize_forecast_field(container: &mut Value) {
    if let Some(field) = container.get_mut(FORECAST_REASON_FIELD) {
        if let Some(reason) = field.as_str().and_then(chinese_forecast_reason) {
            *field = Value::String(reason.to_owned());
        }
    }
}

/// Replace upstream reason codes before they can be echoed in model-generated prose.
pub(crate) fn localize_forecast_reasons(text: String) -> String {
    if !text.contains(FORECAST_REASON_FIELD) {
        return text;
    }
    let Ok(mut result) = serde_json::from_str::<Value>(&text) else {
        return text;
    };
    localize_forecast_field(&mut result);
    if let Some(source) = result.get_mut("source") {
        localize_forecast_field(source);
    }
    if let Some(blocks) = result.get_mut("blocks").and_then(Value::as_object_mut) {
        for block in blocks.values_mut() {
            localize_forecast_field(block);
        }
    }
    if let Some(note) = result
        .get_mut("field_notes")
        .and_then(|notes| notes.get_mut(FORECAST_REASON_FIELD))
    {
        *note = Value::String("預估未提供時的中文原因。空值代表沒有這項提醒。".into());
    }
    result.to_string()
}

fn named_cutoff_fields(tool: &str) -> &'static [(&'static str, &'static str)] {
    match tool {
        "starcharger_get_engineering_dashboard" => &[
            ("data_as_of", "實績資料截止日"),
            ("snapshot_data_cutoff_date", "本期快照資料截止日"),
            ("year_snapshot_data_cutoff_date", "年度指標資料截止日"),
            ("previous_snapshot_data_cutoff_date", "上期快照資料截止日"),
        ],
        "starcharger_compare_snapshots" => &[
            ("from_data_as_of", "起點快照資料截止日"),
            ("to_data_as_of", "迄點快照資料截止日"),
            ("data_as_of", "實際上線資料截止日"),
        ],
        _ => &[],
    }
}

pub(crate) const SOURCE_HISTORY_AGENT: &str = "engineering_source_history";

/// Keep source metadata when a later engineering call replaces an earlier fetch result.
pub(crate) fn archive_source(
    artifacts: &mut HashMap<ArtifactKey, ArtifactValue>,
    target: &ArtifactKey,
    previous: ArtifactValue,
) {
    let Some((SERVER, tool)) = split_prefixed(target.name()) else {
        return;
    };
    if target.agent() != "fetcher" || !WIRE_TOOLS.contains(&tool) {
        return;
    }
    let ArtifactValue::Text(text) = previous else {
        return;
    };
    let Ok(mut result) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    let shown = returned_count(&result);
    let Some(fields) = result.as_object_mut() else {
        return;
    };
    fields.retain(|key, _| {
        matches!(
            key.as_str(),
            "source"
                | "data_as_of"
                | "snapshot_data_cutoff_date"
                | "previous_snapshot_data_cutoff_date"
                | "year_snapshot_data_cutoff_date"
                | "from_data_as_of"
                | "to_data_as_of"
                | "total"
                | "truncated"
                | "blocks"
                | FORECAST_REASON_FIELD
        )
    });
    if let Some(shown) = shown {
        fields.insert("returned_count".into(), Value::from(shown));
    }
    if let Some(blocks) = fields.get_mut("blocks").and_then(Value::as_object_mut) {
        blocks.retain(|_, block| {
            let Some(reason) = block.get(FORECAST_REASON_FIELD).cloned() else {
                return false;
            };
            *block = Value::Object(Map::from_iter([(FORECAST_REASON_FIELD.into(), reason)]));
            true
        });
    }
    let history = artifacts
        .entry(ArtifactKey::new(SOURCE_HISTORY_AGENT, tool))
        .or_insert_with(|| ArtifactValue::Json(Value::Array(Vec::new())));
    if let ArtifactValue::Json(Value::Array(history)) = history {
        history.push(result);
    }
}

/// Append source metadata directly from this turn's engineering artifacts.
pub(crate) fn with_source_notes(
    report: &str,
    artifacts: &HashMap<ArtifactKey, ArtifactValue>,
) -> String {
    let mut dates = BTreeSet::new();
    let mut period_dates = BTreeSet::new();
    let mut cutoffs = Vec::new();
    let mut notes = BTreeSet::new();
    let mut has_data_result = false;
    for tool in WIRE_TOOLS {
        let key = ArtifactKey::new("fetcher", format!("{SERVER}__{tool}"));
        let latest = match artifacts.get(&key) {
            Some(ArtifactValue::Text(text)) => serde_json::from_str::<Value>(text).ok(),
            _ => None,
        };
        let history_key = ArtifactKey::new(SOURCE_HISTORY_AGENT, tool);
        let earlier = match artifacts.get(&history_key) {
            Some(ArtifactValue::Json(Value::Array(results))) => results.as_slice(),
            _ => &[],
        };
        for result in earlier.iter().chain(latest.as_ref()) {
            let source = &result["source"];
            let named_fields = named_cutoff_fields(tool);
            if tool == "starcharger_get_dashboard_periods" {
                period_dates.extend(snapshot_cutoff(result));
            } else {
                has_data_result = true;
                if named_fields.is_empty() {
                    dates.extend(snapshot_cutoff(result));
                }
            }
            for (field, label) in named_fields {
                if let Some(date) = source_date(result, field) {
                    let line = format!("**{label}：** {date}");
                    if !cutoffs.contains(&line) {
                        cutoffs.push(line);
                    }
                }
            }
            for warning in source["warnings"].as_array().into_iter().flatten() {
                if let Some(text) = warning.as_str().or_else(|| warning["message"].as_str()) {
                    notes.insert(format!("資料提醒：{}", plain_note(text)));
                }
            }
            let blocks = result["blocks"]
                .as_object()
                .into_iter()
                .flat_map(Map::values);
            for reason in [result, source]
                .into_iter()
                .chain(blocks)
                .filter_map(|container| container[FORECAST_REASON_FIELD].as_str())
                .filter_map(chinese_forecast_reason)
            {
                notes.insert(format!("預估未提供：{}", plain_note(reason)));
            }
            if result["truncated"].as_bool() == Some(true) {
                notes.insert(truncation_note(result));
            }
        }
    }
    if !has_data_result {
        dates = period_dates;
    }
    if !dates.is_empty() || cutoffs.is_empty() {
        let cutoff = if dates.is_empty() {
            "來源未提供".to_string()
        } else {
            dates
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("、")
        };
        cutoffs.push(format!("**資料截止日：** {cutoff}"));
    }
    let mut answer = report.to_owned();
    for note in cutoffs.into_iter().chain(notes) {
        answer.push_str("\n\n");
        answer.push_str(&note);
    }
    answer
}

fn truncation_note(result: &Value) -> String {
    let Some(total) = result["total"].as_u64() else {
        return "清單已截斷，資料來源未提供總筆數。".into();
    };
    match returned_count(result).and_then(|shown| total.checked_sub(shown)) {
        Some(remaining) => format!("清單已截斷，共 {total} 筆，尚有 {remaining} 筆未列。"),
        None => format!("清單已截斷，共 {total} 筆，未列筆數無法從來源確認。"),
    }
}

fn returned_count(result: &Value) -> Option<u64> {
    result["returned_count"].as_u64().or_else(|| {
        // Group counts and total matching records can have different units.
        result["group_by"].is_null().then_some(())?;
        result["returned"]
            .as_u64()
            .or_else(|| result["items"].as_array().map(|items| items.len() as u64))
    })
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

#[cfg(test)]
mod review_regressions {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_periods_keep_spaced_and_ordinal_week_parameters() {
        for question in [
            "星舟工程上個月的績效",
            "星舟工程近 3 週的週報",
            "星舟工程第 49 週",
        ] {
            assert_eq!(
                Timing::from_question(question),
                Timing::Specified,
                "{question}"
            );
        }
    }

    #[test]
    fn optional_weekly_window_follows_the_question() {
        let mut params = Map::from_iter([
            ("recent_weeks".into(), json!(1)),
            ("has_help".into(), json!(true)),
        ]);
        let weekly = "starcharger_search_weekly_reports";
        Timing::Latest.prepare(weekly, &json!({}), &mut params);
        assert_eq!(params["recent_weeks"], 1);
        Timing::Default.prepare(weekly, &json!({}), &mut params);
        assert_eq!(Value::Object(params), json!({"has_help":true}));
    }
}
