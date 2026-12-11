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

//! Process-wide state shared by every handler.
//!
//! This module also process ENV variables for the LLM and MCP server.

use std::env::VarError;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::Client;
use tokio::sync::Mutex;

use crate::catalog_router::CatalogRouter;
use crate::config::{
    AppConfig, AuthzConfig, IdentityConfig, ReportGrants, ResolvedIdentityConfig, SsReportGrants,
};
use crate::runtime::audit::{AuditFailurePolicy, AuditSink};
use crate::runtime::config::RuntimeConfig;
use crate::runtime::guardrails::answer_policy::AnswerPolicy;
use crate::runtime::input::pipeline::InputPipeline;
use crate::runtime::llm_normalizer::LlmInputNormalizer;
use crate::runtime::memory::store::SessionMemoryStore;
use crate::runtime::registry::BuiltinRegistry;
use crate::server::falcon::{normalize_base_url, FalconHosts, PermissionsProvider};
use crate::tool_catalog::{CatalogReceiver, ToolCatalog};

/// Helper to parse optional env vars with a fallback.
fn get_env_with_default<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// Both rate-limit layers are prerequisites of the identity layer, not preferences (AC-021,
/// ERR-009).
///
/// The outer global bucket is the only thing bounding traffic whose identity never resolves —
/// `ERR-002`/`ERR-003`/`ERR-004`/`ERR-008` all finish before the inner layer is reached — so a
/// deployment with it switched off would let a caller cycling invalid tokens hammer Falcon
/// unthrottled. Refusing to boot is the same treatment a missing pepper gets: a misconfiguration
/// that silently removes a protection is worse than one that stops the service.
///
/// Extracted from the boot path so it can be tested without standing up MCP, the LLM client and
/// the runtime.
///
/// # Errors
///
/// Returns `Err` when the outer limiter is disabled, or when the inner per-actor policy is absent.
pub(crate) fn require_rate_limit_for_identity(
    rate_limit: &crate::config::RateLimitConfig,
) -> Result<()> {
    if !rate_limit.enabled {
        anyhow::bail!(
            "config_error: [server.rate_limit].enabled must be true when the identity layer is enabled (ERR-009)"
        );
    }
    if rate_limit.per_actor.is_none() {
        anyhow::bail!(
            "config_error: [server.rate_limit.per_actor] section is required when the identity layer is enabled"
        );
    }
    Ok(())
}

/// Resolve `[identity]` against the environment once, at boot: the default Falcon host and the
/// allowlist. The MCP variant plan ([`crate::boot::start_mcp_variants`]) and [`AppState::new`] both
/// take this one result, so they can never disagree on which hosts exist.
///
/// # Errors
///
/// No `[identity]` section, or any error of the host resolution (unset default host, malformed
/// entries, a set-but-blank allowlist override).
pub fn resolve_identity(app_config: &AppConfig) -> Result<ResolvedIdentityConfig> {
    let identity_config = app_config
        .identity
        .as_ref()
        .context("config_error: [identity] section is required")?;
    resolve_identity_config(identity_config)
}

/// Resolve the Falcon base URL: `FALCON_API_BASE_URL` env wins, else `[identity].base_url` from
/// config, else boot fails. There is no checked-in default host (finding #1) — a forgotten
/// override must stop the service, never silently point production tokens at the wrong Falcon.
fn resolve_identity_config(config: &IdentityConfig) -> Result<ResolvedIdentityConfig> {
    let env = read_env_utf8("FALCON_API_BASE_URL")?;
    let env_allowed = read_env_utf8("FALCON_API_ALLOWED_BASE_URLS")?;
    let base_url = resolve_identity_base_url(env.as_deref(), config.base_url.as_deref())?;
    let (base_url, allowed_base_urls) =
        resolve_identity_hosts(&base_url, env_allowed.as_deref(), &config.allowed_base_urls)?;
    Ok(ResolvedIdentityConfig {
        base_url,
        allowed_base_urls,
        positive_ttl_ms: config.positive_ttl_ms,
        negative_ttl_ms: config.negative_ttl_ms,
        request_timeout_ms: config.request_timeout_ms,
    })
}

fn read_env_utf8(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotUnicode(_)) => anyhow::bail!("env_error: {name} is not valid UTF-8"),
        Err(VarError::NotPresent) => Ok(None),
    }
}

/// Pure seam for the per-request Falcon host allowlist: normalize the default host, then the
/// list — `FALCON_API_ALLOWED_BASE_URLS` (comma-separated) replaces `[identity].allowed_base_urls`
/// when set, and a set-but-blank env value is a deliberate mistake (error). The default host is
/// always allowed and comes first; duplicates after normalization collapse. Every entry must be
/// a well-formed base URL, so a typo stops the boot instead of silently shrinking the allowlist.
fn resolve_identity_hosts(
    default_base_url: &str,
    env_allowed: Option<&str>,
    config_allowed: &[String],
) -> Result<(String, Vec<String>)> {
    let default = normalize_base_url(default_base_url).context(
        "config_error: Falcon base URL (FALCON_API_BASE_URL / [identity].base_url) is not a valid base URL",
    )?;
    let raw: Vec<String> = match env_allowed {
        Some(value) => {
            let entries: Vec<String> = value
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_string)
                .collect();
            if entries.is_empty() {
                anyhow::bail!(
                    "env_error: FALCON_API_ALLOWED_BASE_URLS is set but names no host (blank or only separators)"
                );
            }
            entries
        }
        None => config_allowed.to_vec(),
    };
    let mut allowed = vec![default.clone()];
    for entry in raw {
        let normalized = normalize_base_url(&entry).with_context(|| {
            format!("config_error: allowed Falcon base URL {entry:?} is not a valid base URL")
        })?;
        if !allowed.contains(&normalized) {
            allowed.push(normalized);
        }
    }
    Ok((default, allowed))
}

/// Pure resolution seam for the Falcon base URL, split out so the precedence can be unit-tested
/// without touching the process environment: the env override wins, else `[identity].base_url`,
/// else boot fails. A set-but-empty env override is a deliberate mistake (error), while an empty
/// config value is treated as absent (falls through). There is no checked-in default host — a
/// forgotten override must stop the service, never silently point production tokens at the wrong
/// Falcon.
fn resolve_identity_base_url(env: Option<&str>, config: Option<&str>) -> Result<String> {
    if let Some(value) = env {
        if value.trim().is_empty() {
            anyhow::bail!("env_error: FALCON_API_BASE_URL is empty");
        }
        return Ok(value.to_string());
    }
    match config {
        Some(value) if !value.trim().is_empty() => Ok(value.to_string()),
        _ => anyhow::bail!(
            "config_error: Falcon base URL is required — set FALCON_API_BASE_URL or [identity].base_url; there is no default host, so production tokens are never sent to an unintended Falcon"
        ),
    }
}

/// LLM defaults sourced from the environment at startup.
///
/// Every sub-agent pipeline resolves its LLM from these (see [`LlmDefaults::resolved`]).
#[derive(Debug, Clone)]
pub struct LlmDefaults {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub app_url: Option<String>,
    pub app_title: Option<String>,
    pub temperature: f32,
    pub top_p: f32,
    pub max_tokens: u32,
}

impl LlmDefaults {
    pub fn from_env() -> Result<Self> {
        let api_key = std::env::var("OPENROUTER_API_KEY").context(
            "env_error: OPENROUTER_API_KEY missing, copy .env.example to .env and fill it in",
        )?;
        let model =
            std::env::var("OPENROUTER_MODEL").context("env_error: OPENROUTER_MODEL missing")?;
        let base_url = std::env::var("OPENROUTER_BASE_URL")
            .unwrap_or_else(|_| "https://openrouter.ai/api/v1".into());

        Ok(Self {
            api_key,
            base_url,
            model,
            app_url: std::env::var("OPENROUTER_APP_URL").ok(),
            app_title: std::env::var("OPENROUTER_APP_TITLE").ok(),
            temperature: get_env_with_default("OPENROUTER_TEMPERATURE", 0.2_f32),
            top_p: 0.1,
            max_tokens: get_env_with_default("OPENROUTER_MAX_TOKENS", 8192_u32),
        })
    }

    /// Bridge these env-sourced defaults onto the sub-agent layer's fully-resolved LLM.
    ///
    /// The deployment runs a single OpenRouter provider today, so every sub-agent pipeline
    /// (`/insight`, the greeting) shares this one resolution.
    pub fn resolved(&self) -> crate::agent::config::ResolvedLlm {
        crate::agent::config::ResolvedLlm {
            provider: crate::agent::config::Provider::OpenRouter,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            temperature: self.temperature,
            top_p: self.top_p,
            max_tokens: self.max_tokens,
            api_key: Some(self.api_key.clone()),
            reasoning_effort: None, // provider default; mechanical stages are lowered in `wiring`
            // Carry the OpenRouter app attribution so sub-agent calls aren't shown as "Unknown".
            app_url: self.app_url.clone(),
            app_title: self.app_title.clone(),
        }
    }
}

/// Runtime-loaded prompts.
///
/// The actual prompt contents are read from the Markdown files declared
/// in `config.toml` under `[prompts.*]`. Every field here has a required `id`.
///
/// Stored in [`AppState`] behind an `Arc` so every handler clone shares
/// the same heap allocation rather than copying per request (each prompt can
/// cost up to kilobytes!).
#[derive(Debug)]
pub struct PromptBank {
    /// Greeting pipeline — the data-fetch stage's system prompt.
    pub greeting_fetcher_system: String,
    /// Greeting pipeline — the C-suite greeting writer (terminal stage) system prompt.
    pub greeting_analyst_system: String,
    /// Greeting pipeline — the boot-time request prompt (the `Initial` payload's prompt).
    pub greeting_user: String,
    /// `/insight` + `/report` pipelines — the shared data-fetch stage's system prompt.
    pub fetcher_system: String,
    /// `/insight` pipeline — the analyst stage's system prompt (writes the markdown report).
    pub analyst_system: String,
    /// Insight fetcher prompt for the optional engineering source.
    pub engineering_fetcher_system: Option<String>,
    /// Insight analyst prompt for the optional engineering source.
    pub engineering_analyst_system: Option<String>,
    /// `/insight` pipeline — the charter stage's system prompt (decides 0–2 charts).
    pub charter_system: String,
    /// `/report` pipeline — the analyst stage's system prompt (writes the insight narrative).
    pub report_analyst_system: String,
    /// `/report` pipeline — the composer stage's system prompt (maps data into `emit_report`).
    pub report_composer_system: String,
    /// `/ss-chat` pipeline — the 星星電力 data-fetch stage's system prompt (the six `ss_*` tools).
    pub ss_fetcher_system: String,
    /// `/ss-chat` pipeline — the analyst stage's system prompt (writes the management answer).
    pub ss_analyst_system: String,
    /// `/ss-chat` pipeline — the charter stage's system prompt (decides 0–2 charts).
    pub ss_charter_system: String,
    /// `/ss-report` pipeline — the analyst stage's system prompt (writes the insight narrative).
    pub ss_report_analyst_system: String,
    /// `/ss-report` pipeline — the composer stage's system prompt (maps data into
    /// `emit_ss_report`).
    pub ss_report_composer_system: String,
}

impl PromptBank {
    /// Pull the required prompts out of an [`AppConfig`].
    ///
    /// # Errors
    ///
    /// Returns `Err` if any required prompt id — the `greeting_*` ids, or the
    /// `/insight` + `/report` stage prompts (`fetcher_system`, `analyst_system`, `charter_system`,
    /// `report_analyst_system`, `report_composer_system`), or the `/ss-chat` stage prompts
    /// (`ss_fetcher_system`, `ss_analyst_system`, `ss_charter_system`) — is missing from the
    /// loaded config.
    pub fn from_app_config(cfg: &AppConfig) -> Result<Self> {
        Ok(Self {
            greeting_fetcher_system: cfg.get_prompt_by_id("greeting_fetcher_system")?.to_string(),
            greeting_analyst_system: cfg.get_prompt_by_id("greeting_analyst_system")?.to_string(),
            greeting_user: cfg.get_prompt_by_id("greeting_user")?.to_string(),
            fetcher_system: cfg.get_prompt_by_id("fetcher_system")?.to_string(),
            analyst_system: cfg.get_prompt_by_id("analyst_system")?.to_string(),
            engineering_fetcher_system: cfg
                .prompts
                .get(crate::starcharger_engineering::FETCHER_PROMPT)
                .cloned(),
            engineering_analyst_system: cfg
                .prompts
                .get(crate::starcharger_engineering::ANALYST_PROMPT)
                .cloned(),
            charter_system: cfg.get_prompt_by_id("charter_system")?.to_string(),
            report_analyst_system: cfg.get_prompt_by_id("report_analyst_system")?.to_string(),
            report_composer_system: cfg.get_prompt_by_id("report_composer_system")?.to_string(),
            ss_fetcher_system: cfg.get_prompt_by_id("ss_fetcher_system")?.to_string(),
            ss_analyst_system: cfg.get_prompt_by_id("ss_analyst_system")?.to_string(),
            ss_charter_system: cfg.get_prompt_by_id("ss_charter_system")?.to_string(),
            ss_report_analyst_system: cfg
                .get_prompt_by_id("ss_report_analyst_system")?
                .to_string(),
            ss_report_composer_system: cfg
                .get_prompt_by_id("ss_report_composer_system")?
                .to_string(),
        })
    }
}

#[derive(Clone)]
pub struct AppState {
    /// The published [`ToolCatalog`] of every Falcon-host variant: each declared MCP server's
    /// state, and the ready ones' admitted tools, conventions and call handle (each variant's
    /// supervisor publishes new ones). A request takes ONE snapshot
    /// ([`AppState::tool_catalog_for`]) at its start and hands it down, so its prompt, tool
    /// array, authorization and routing agree and come from its own environment.
    pub catalogs: Arc<CatalogRouter>,
    /// LLM defaults loaded from the environment.
    pub llm: LlmDefaults,
    /// Prompt bodies loaded from `config/prompt_guide/*.md` at startup.
    pub prompts: Arc<PromptBank>,
    /// HTTP client used by `/ready` to probe the LLM base URL.
    pub http: Client,
    /// Bearer token every request must present in `Authorization: Bearer <token>`.
    ///
    /// This is for simple "who calls us?" authentication to prevent weirdos from spamming
    /// our endpoint, or worse, stealing our API key.
    ///
    /// Loaded once from `GLOBAL_TOKEN` at startup, never logged, and should rotate periodically (e.g. weekly).
    pub auth_token: Arc<String>,
    /// HMAC pepper used to derive opaque actor keys from Falcon user ids.
    pub actor_key_pepper: Arc<Vec<u8>>,
    /// Falcon hosts this runtime may verify end-user tokens against, one permissions provider
    /// (and one bounded positive/negative cache) per host. The identity middleware picks the
    /// host from `X-Falcon-Api-Base-Url`, defaulting to the resolved `base_url`; tests replace
    /// the providers with in-process ones without changing the router seam.
    pub falcon_hosts: Arc<FalconHosts>,
    /// Pre-generated greeting strings populated by background tasks at boot, one pool per MCP
    /// variant (a greeting quotes its environment's data).
    ///
    /// `GET /greeting` picks one at random from the caller's variant's pool.
    pub greetings: Arc<Greetings>,
    /// Runtime wiring. Active by default (cutover). `RUNTIME_ENABLED=false` leaves only
    /// `/health`, `/ready` and `/greeting` serviceable — both prompt endpoints require the
    /// runtime and return `503` — so the flag no longer selects an alternative path.
    pub runtime: Option<Arc<AppRuntime>>,
    /// Resolved insight-pipeline tool grants (from `[insight.grants]`); a request checks the ones
    /// it needs against its catalog snapshot (`server::authz::decide`).
    pub insight_grants: crate::config::InsightGrants,
    /// Resolved `/ss-chat` pipeline tool grants (from `[ss_chat.grants]`), checked per request
    /// like every other grant.
    pub ss_chat_grants: crate::config::SsChatGrants,
    /// The `/report` HTML template body (from `[report].template`), shared read-only. Its
    /// `__REPORT_DATA_JSON__` placeholder is validated present at boot; the `renderer` fills it.
    pub report_template: Arc<String>,
    /// Resolved `[server.rate_limit]` policy. Disabled by default; when
    /// enabled, `build_router` attaches the global burst limiter to the
    /// expensive routes (S-RUNTIME-SEC-01 FR-005).
    pub rate_limit: crate::config::RateLimitConfig,
    /// Boot-validated permission-to-tool and intent-to-tool mappings.
    pub authz: AuthzConfig,
    /// Boot-validated report-specific data grant.
    pub report_grants: ReportGrants,
    /// The boot-loaded `/ss-report` HTML template, shared read-only. Contains the
    /// `__REPORT_DATA_JSON__` placeholder the SS renderer fills.
    pub ss_report_template: Arc<String>,
    /// The `/ss-report` pipeline's tool ceiling (`[ss_report.grants]`).
    pub ss_report_grants: SsReportGrants,
}

/// Runtime dependencies assembled at boot.
pub struct AppRuntime {
    /// Whether runtime route wiring is enabled.
    pub enabled: bool,
    /// Runtime configuration.
    pub config: Arc<RuntimeConfig>,
    /// Deterministic input pipeline.
    pub input_pipeline: InputPipeline,
    /// Answer policy.
    pub answer_policy: Arc<dyn AnswerPolicy>,
    /// Optional LLM-backed input normalizer.
    pub llm_normalizer: Option<Arc<dyn LlmInputNormalizer>>,
    /// Optional server-side session memory store.
    pub sessions: Option<Arc<dyn SessionMemoryStore>>,
    /// Audit sink.
    pub audit_sink: Arc<dyn AuditSink>,
    /// Audit failure policy.
    pub audit_failure_policy: AuditFailurePolicy,
}

/// Pre-generated greetings, one pool per MCP variant; a pool's index is the variant's index in
/// [`CatalogRouter::variants`].
#[derive(Debug, Default)]
pub struct Greetings {
    pools: Vec<Mutex<Vec<String>>>,
}

impl Greetings {
    /// `variants` empty pools.
    pub fn new(variants: usize) -> Self {
        Self {
            pools: (0..variants).map(|_| Mutex::new(Vec::new())).collect(),
        }
    }

    /// The pool of variant `index`, if there is one.
    pub fn pool(&self, index: usize) -> Option<&Mutex<Vec<String>>> {
        self.pools.get(index)
    }
}

/// The permissions provider of [`AppState::without_identity`]: no token resolves.
struct NoIdentityProvider;

/// The only Falcon host of [`AppState::without_identity`]: a reserved, never-resolvable name, so
/// no token can ever be sent to a real Falcon from that state.
const NO_IDENTITY_FALCON_HOST: &str = "https://no-identity.invalid";

#[async_trait::async_trait]
impl PermissionsProvider for NoIdentityProvider {
    async fn permissions(&self, _token: &str) -> crate::server::falcon::PermissionsResult {
        Err(crate::server::falcon::PermissionsFailure::Unavailable)
    }
}

impl AppState {
    /// The default Falcon host's current tool-catalog snapshot (probes and tests; a prompt turn
    /// uses [`tool_catalog_for`](Self::tool_catalog_for)).
    pub fn tool_catalog(&self) -> Arc<ToolCatalog> {
        self.catalogs.default_variant().catalog()
    }

    /// The current tool-catalog snapshot of `falcon_host`'s variant. Take it ONCE per request and
    /// hand it down. `None` means the host has no variant: fail closed, never fall back to the
    /// default host's catalog.
    pub fn tool_catalog_for(&self, falcon_host: &str) -> Option<Arc<ToolCatalog>> {
        self.catalogs.for_host(falcon_host)
    }

    /// Replace the catalogs with ONE variant serving every host (tests that swap the catalog
    /// after building the state).
    #[cfg(test)]
    pub(crate) fn set_single_catalog(&mut self, catalog: CatalogReceiver) {
        self.catalogs = Arc::new(CatalogRouter::single(catalog));
    }

    /// Every MCP tool any grant list names ([`crate::tool_catalog::granted_tools`]): what strict
    /// `/ready` requires.
    pub fn granted_tools(&self) -> std::collections::BTreeSet<String> {
        crate::tool_catalog::granted_tools_of(
            &self.insight_grants,
            &self.ss_chat_grants,
            &self.ss_report_grants,
            &self.report_grants,
            &self.authz,
        )
    }

    /// The server binary's state. `identity_config` is [`resolve_identity`]'s result, resolved
    /// once at boot.
    ///
    /// # Errors
    ///
    /// A missing actor-key pepper, a Falcon client that cannot be built, the rate-limit rules of
    /// the identity layer, and every boot validation of the shared assembly.
    pub fn new(
        app_config: &AppConfig,
        catalogs: CatalogRouter,
        identity_config: ResolvedIdentityConfig,
        llm: LlmDefaults,
        prompts: Arc<PromptBank>,
        auth_token: String,
    ) -> Result<Self> {
        let actor_key_pepper = crate::server::actor::load_actor_key_pepper()?;
        let falcon_hosts = Arc::new(
            FalconHosts::from_config(&identity_config)
                .context("build Falcon permissions providers")?,
        );
        tracing::info!(
            default_host = %falcon_hosts.default_host(),
            allowed_hosts = ?identity_config.allowed_base_urls,
            "identity: Falcon host allowlist"
        );
        require_rate_limit_for_identity(&app_config.rate_limit)?;
        Self::assemble(
            app_config,
            catalogs,
            llm,
            prompts,
            auth_token,
            actor_key_pepper,
            falcon_hosts,
        )
    }

    /// The state for a caller that runs turns inside the process and never serves HTTP — the eval
    /// CLI's live mode, which hands [`agent_stream_turn`](crate::server::handler::agent_stream_turn)
    /// an identity it built itself.
    ///
    /// The same runtime, grants, authorization mappings and boot validations as [`AppState::new`].
    /// What it leaves out is the HTTP identity layer, so it needs neither `GLOBAL_TOKEN`,
    /// `ACTOR_KEY_PEPPER` nor a Falcon base URL: the bearer token and the actor-key pepper are
    /// random per process, and the permissions provider refuses every token. Never pass it to
    /// [`build_router`](crate::server::build_router).
    ///
    /// # Errors
    ///
    /// The boot validations of [`AppState::new`] (grants, mappings, templates, runtime config).
    pub(crate) fn without_identity(
        app_config: &AppConfig,
        catalog: CatalogReceiver,
        llm: LlmDefaults,
        prompts: Arc<PromptBank>,
    ) -> Result<Self> {
        let random = || uuid::Uuid::new_v4().simple().to_string();
        Self::assemble(
            app_config,
            CatalogRouter::single(catalog),
            llm,
            prompts,
            random(),
            format!("{}{}", random(), random()).into_bytes(),
            Arc::new(FalconHosts::single(
                NO_IDENTITY_FALCON_HOST,
                Arc::new(NoIdentityProvider),
            )),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
        app_config: &AppConfig,
        catalogs: CatalogRouter,
        llm: LlmDefaults,
        prompts: Arc<PromptBank>,
        auth_token: String,
        actor_key_pepper: Vec<u8>,
        falcon_hosts: Arc<FalconHosts>,
    ) -> Result<Self> {
        // Every host a request can select must reach a variant: an uncovered host would otherwise
        // only fail at its first request.
        catalogs
            .check_covers(falcon_hosts.hosts())
            .context("route every allowed Falcon host to an MCP variant")?;
        let actor_key_pepper = Arc::new(actor_key_pepper);
        let http = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .context("build /ready probe http client")?;
        let runtime = build_runtime(app_config)?;

        let authz = app_config
            .authz
            .clone()
            .context("config_error: [authz] section is required")?;
        let report_grants = app_config.report_grants.clone();
        // Every grant was checked against the config (`check_grants`) in `boot::start_mcp`; what
        // the servers advertise is checked per request (`server::authz::decide`). What is left here
        // is the config's own consistency.
        authz
            .validate(
                runtime
                    .as_ref()
                    .map(|runtime| runtime.config.intent_allowlist.as_slice())
                    .unwrap_or(&[]),
            )
            .context("validate authorization mappings")?;

        // The insight ceiling and the intent table are two independent lists that must agree:
        // a strict intent requiring a tool the ceiling omits is a permanent, user-visible
        // "權限不足" for everyone, not a narrowing. Catch that drift at boot.
        authz
            .validate_intent_reachability(&app_config.insight_grants.fetcher)
            .context("validate intent reachability under the insight grant")?;

        // Fail fast at boot if either report template can never be filled — a template without the
        // data placeholder would render an empty report on every request.
        for (what, template) in [
            ("report", &app_config.report_template),
            ("ss report", &app_config.ss_report_template),
        ] {
            if !template.contains(crate::agent::pipeline::REPORT_DATA_PLACEHOLDER) {
                anyhow::bail!(
                    "{what} template is missing the `{}` placeholder — the renderer would have nothing to fill",
                    crate::agent::pipeline::REPORT_DATA_PLACEHOLDER
                );
            }
        }

        let greeting_pools = catalogs.variants().len();
        Ok(Self {
            catalogs: Arc::new(catalogs),
            llm,
            prompts,
            http,
            auth_token: Arc::new(auth_token),
            actor_key_pepper,
            falcon_hosts,
            greetings: Arc::new(Greetings::new(greeting_pools)),
            runtime,
            insight_grants: app_config.insight_grants.clone(),
            ss_chat_grants: app_config.ss_chat_grants.clone(),
            report_template: Arc::new(app_config.report_template.clone()),
            ss_report_template: Arc::new(app_config.ss_report_template.clone()),
            ss_report_grants: app_config.ss_report_grants.clone(),
            rate_limit: app_config.rate_limit.clone(),
            authz,
            report_grants,
        })
    }
}

fn build_runtime(app_config: &AppConfig) -> Result<Option<Arc<AppRuntime>>> {
    let runtime_flag = std::env::var("RUNTIME_ENABLED").ok();
    build_runtime_for_flag(app_config, runtime_flag.as_deref())
}

fn build_runtime_for_flag(
    app_config: &AppConfig,
    runtime_flag: Option<&str>,
) -> Result<Option<Arc<AppRuntime>>> {
    let enabled = runtime_enabled_from_env(runtime_flag);
    if !enabled {
        return Ok(None);
    }
    let refs = app_config
        .runtime
        .as_ref()
        .context("runtime enabled but [runtime] config missing")?;
    let registry = BuiltinRegistry::default();
    let config = RuntimeConfig::load(refs, &registry).context("load runtime config")?;
    let answer_policy = registry
        .build_answer_policy(&config)
        .context("build runtime answer policy")?;
    let llm_normalizer = registry
        .build_llm_normalizer(&config)
        .context("build runtime LLM normalizer")?;
    let sessions = registry
        .build_memory(&config)
        .context("build runtime session memory")?;
    let audit_sink = registry
        .build_audit(&config)
        .context("build runtime audit sink")?;
    Ok(Some(Arc::new(AppRuntime {
        enabled,
        audit_failure_policy: config.assembly.audit_failure_policy,
        config: Arc::new(config),
        input_pipeline: InputPipeline::default(),
        answer_policy,
        llm_normalizer,
        sessions,
        audit_sink,
    })))
}

/// Recognized rollback (falsey) spellings for `RUNTIME_ENABLED`, matched
/// case-insensitively after trimming.
const RUNTIME_DISABLED_VALUES: &[&str] = &["false", "0", "no", "off", "disabled"];

/// Resolve the runtime route flag with cutover semantics.
///
/// The Rust runtime is now the default streaming authority, so an unset (or
/// otherwise unrecognized) `RUNTIME_ENABLED` keeps it on. The flag is a
/// rollback escape hatch: only an explicit, recognized falsey spelling (see
/// [`RUNTIME_DISABLED_VALUES`]) reverts a request to the legacy direct path.
/// An unrecognized non-empty value is almost certainly an operator typo
/// during an incident, not an intentional value, so it is logged loudly
/// rather than silently treated as "enabled".
fn runtime_enabled_from_env(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => true,
        Some(v)
            if RUNTIME_DISABLED_VALUES
                .iter()
                .any(|d| v.eq_ignore_ascii_case(d)) =>
        {
            false
        }
        Some(v) => {
            tracing::warn!(
                value = v,
                "RUNTIME_ENABLED has an unrecognized value; treating as enabled (not a rollback). \
                 Expected one of {RUNTIME_DISABLED_VALUES:?} to roll back to the legacy path."
            );
            true
        }
    }
}

/// Read `GLOBAL_TOKEN` from the environment.
///
/// Errors out on missing or empty so misconfiguration never silently accepts traffic.
pub fn load_global_token() -> Result<String> {
    let token = std::env::var("GLOBAL_TOKEN")
        .context("env_error: GLOBAL_TOKEN missing — set it in your environment / compose file")?;
    if token.trim().is_empty() {
        anyhow::bail!("env_error: GLOBAL_TOKEN is empty");
    }
    Ok(token)
}

#[cfg(test)]
mod tests {

    /// AC-021: with the identity layer present, a disabled outer limiter must stop the boot
    /// rather than quietly ship a deployment where identity-failing traffic is unthrottled.
    #[test]
    /// S-RUNTIME-SEC-02 AC-021
    fn ac021_identity_layer_requires_both_rate_limit_layers() {
        use crate::config::{PerActorRateLimitConfig, RateLimitConfig};
        use std::num::{NonZeroU32, NonZeroU64};

        let per_actor = PerActorRateLimitConfig {
            burst_size: NonZeroU32::new(5).unwrap(),
            refill_period_ms: NonZeroU64::new(1000).unwrap(),
            max_tracked_actors: NonZeroU32::new(64).unwrap(),
        };

        // Both layers configured: boots.
        let ok = RateLimitConfig {
            enabled: true,
            burst_size: NonZeroU32::new(20).unwrap(),
            refill_period_ms: NonZeroU64::new(250).unwrap(),
            per_actor: Some(per_actor.clone()),
        };
        require_rate_limit_for_identity(&ok).expect("a fully configured policy must boot");

        // Outer disabled: refuses, and says which key is wrong.
        let outer_off = RateLimitConfig {
            enabled: false,
            ..ok.clone()
        };
        let err = require_rate_limit_for_identity(&outer_off)
            .expect_err("a disabled outer limiter must stop the boot");
        assert!(
            err.to_string().contains("[server.rate_limit].enabled"),
            "the error must name the offending key, got: {err}"
        );

        // Inner absent: refuses too. Present-but-empty is not a valid state for the inner layer,
        // because it has no opt-out.
        let inner_missing = RateLimitConfig {
            per_actor: None,
            ..ok
        };
        let err = require_rate_limit_for_identity(&inner_missing)
            .expect_err("a missing per-actor policy must stop the boot");
        assert!(
            err.to_string().contains("per_actor"),
            "the error must name the offending section, got: {err}"
        );
    }
    use super::*;

    #[test]
    fn resolve_identity_hosts_normalizes_and_always_includes_the_default_first() {
        let config_list = vec![
            "https://dev.hdre-eomc.com/".to_string(),
            "HTTPS://Stage.hdre-eomc.com".to_string(),
            "https://hdre-eomc.com".to_string(), // duplicate of the default
        ];
        let (default, allowed) =
            resolve_identity_hosts("https://HDRE-eomc.com/", None, &config_list)
                .expect("config list should resolve");
        assert_eq!(default, "https://hdre-eomc.com");
        assert_eq!(
            allowed,
            [
                "https://hdre-eomc.com",
                "https://dev.hdre-eomc.com",
                "https://stage.hdre-eomc.com",
            ]
        );

        // Env list replaces the config list entirely.
        let (_, allowed) = resolve_identity_hosts(
            "http://127.0.0.1:8787",
            Some(" https://dev.hdre-eomc.com , ,https://qa.example/ "),
            &config_list,
        )
        .expect("env list should resolve");
        assert_eq!(
            allowed,
            [
                "http://127.0.0.1:8787",
                "https://dev.hdre-eomc.com",
                "https://qa.example",
            ]
        );

        // No list at all: the default alone is the allowlist (pre-header consumers keep working).
        let (_, allowed) =
            resolve_identity_hosts("https://hdre-eomc.com", None, &[]).expect("default only");
        assert_eq!(allowed, ["https://hdre-eomc.com"]);

        // A set-but-blank env list (blank, or only separators) and a malformed entry all stop
        // the boot — an env override that names no host must not silently shrink the allowlist.
        for blank in ["  ", ",", " , , "] {
            assert!(
                resolve_identity_hosts("https://hdre-eomc.com", Some(blank), &[])
                    .expect_err("env list naming no host must fail")
                    .to_string()
                    .contains("FALCON_API_ALLOWED_BASE_URLS"),
                "{blank:?}"
            );
        }
        let err = resolve_identity_hosts(
            "https://hdre-eomc.com",
            None,
            &["dev.hdre-eomc.com".to_string()],
        )
        .expect_err("a schemeless entry must fail");
        assert!(err.to_string().contains("dev.hdre-eomc.com"), "{err}");
        assert!(resolve_identity_hosts("not a url", None, &[]).is_err());
    }

    #[test]
    fn resolve_identity_base_url_prefers_env_then_config_then_fails() {
        // Env override wins over config.
        assert_eq!(
            resolve_identity_base_url(Some("https://env.example"), Some("https://config.example"))
                .expect("env should resolve"),
            "https://env.example"
        );
        // Env absent: config is used.
        assert_eq!(
            resolve_identity_base_url(None, Some("https://config.example"))
                .expect("config should resolve"),
            "https://config.example"
        );
        // Both absent: boot fails, and the message points at both knobs.
        let err = resolve_identity_base_url(None, None)
            .expect_err("a missing base URL must stop the boot");
        assert!(
            err.to_string().contains("FALCON_API_BASE_URL")
                && err.to_string().contains("[identity].base_url"),
            "the error must name both override knobs, got: {err}"
        );
        // A set-but-empty env override is a deliberate mistake, not a fallback to config.
        let err = resolve_identity_base_url(Some("   "), Some("https://config.example"))
            .expect_err("an empty env override must stop the boot");
        assert!(
            err.to_string().contains("empty"),
            "the empty-env error must say so, got: {err}"
        );
        // An empty config value is treated as absent, so both-absent still fails (no default host).
        resolve_identity_base_url(None, Some("  "))
            .expect_err("an empty config value must not resolve to a host");
    }

    #[test]
    fn runtime_enabled_env_defaults_on_with_explicit_rollback() {
        // Cutover default: unset, empty, or any non-falsey value runs the runtime.
        for value in [
            None,
            Some(""),
            Some("true"),
            Some("TRUE"),
            Some("1"),
            Some("TRUE "),
        ] {
            assert!(runtime_enabled_from_env(value));
        }
        // Rollback escape hatch: recognized falsey spellings revert to the legacy path.
        for value in [
            Some("false"),
            Some("FALSE"),
            Some(" false "),
            Some("0"),
            Some("no"),
            Some("off"),
            Some("disabled"),
            Some("OFF"),
        ] {
            assert!(!runtime_enabled_from_env(value));
        }
    }

    #[test]
    fn runtime_enabled_env_treats_unrecognized_typo_as_enabled_not_rollback() {
        // An operator typo during an incident (e.g. "flase") must not be
        // mistaken for a successful rollback: it stays enabled (loudly
        // logged), rather than silently disabling the runtime OR silently
        // staying enabled with no signal that the rollback failed.
        for value in [Some("flase"), Some("nope"), Some("disable")] {
            assert!(runtime_enabled_from_env(value));
        }
    }

    #[test]
    fn explicit_rollback_skips_invalid_runtime_config() {
        let mut app_config = AppConfig::load("config/config.toml").expect("app config should load");
        app_config
            .runtime
            .as_mut()
            .expect("runtime refs should exist")
            .intents = app_config.root.join("runtime/missing-intents.toml");
        let result = build_runtime_for_flag(&app_config, Some("false"));

        assert!(matches!(result, Ok(None)));
    }

    #[test]
    fn default_cutover_requires_runtime_config() {
        let mut app_config = AppConfig::load("config/config.toml").expect("app config should load");
        app_config.runtime = None;

        let result = build_runtime_for_flag(&app_config, None);

        match result {
            Err(err) => assert!(err
                .to_string()
                .contains("runtime enabled but [runtime] config missing")),
            Ok(_) => panic!("default cutover must not silently fall back to legacy"),
        }
    }

    /// D-011: a router that does not cover every allowed Falcon host stops the boot instead of
    /// failing that host's first request.
    #[test]
    fn a_router_missing_an_allowed_host_fails_assembly() {
        let config = AppConfig::load("config/config.toml").expect("shipped config");
        let receiver = || crate::test_support::publish(&Arc::new(ToolCatalog::build(Vec::new())));
        let router = CatalogRouter::new(
            "https://dev.example",
            vec![
                crate::catalog_router::RoutedVariant::new(
                    "dev",
                    vec!["https://dev.example".into()],
                    receiver(),
                ),
                crate::catalog_router::RoutedVariant::new(
                    "rt",
                    vec!["https://rt.example".into()],
                    receiver(),
                ),
            ],
        )
        .expect("router");
        let err = AppState::assemble(
            &config,
            router,
            crate::test_support::llm_defaults(),
            Arc::new(PromptBank::from_app_config(&config).expect("prompts")),
            "token".into(),
            b"0123456789abcdef0123456789abcdef".to_vec(),
            Arc::new(FalconHosts::single(
                "https://prod.example",
                Arc::new(NoIdentityProvider),
            )),
        )
        .err()
        .expect("prod has no variant");
        assert!(
            format!("{err:#}").contains("https://prod.example"),
            "{err:#}"
        );
    }
}
