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

//! `datacenter-agent` HTTP server.
//!
//! Loads the top-level `config.toml`, connects every declared MCP server and
//! discovers its tools per Falcon-host variant ([`datacenter_agent::boot::start_mcp_variants`]), builds the LLM defaults at
//! startup, hands all of it to the axum app, and serves until SIGINT / SIGTERM.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use mimalloc::MiMalloc;
use tokio::net::TcpListener;
use tracing::info;

use datacenter_agent::appstate::{
    load_global_token, resolve_identity, AppState, LlmDefaults, PromptBank,
};
use datacenter_agent::boot::start_mcp_variants;
use datacenter_agent::config::AppConfig;
use datacenter_agent::mcp_topology::{EnvView, ServerName};
use datacenter_agent::server::{build_router, greeting};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// CLI arguments. Every flag has an env fallback so the same binary
/// works for `cargo run` and for container deployments.
#[derive(Parser, Debug)]
#[command(name = env!("CARGO_PKG_NAME"), version)]
struct Cli {
    /// Bind address.
    #[arg(long, env = "HOST", default_value = "0.0.0.0")]
    host: String,

    /// Bind port.
    #[arg(long, env = "PORT", default_value_t = 8080)]
    port: u16,

    /// Top-level application config TOML. Every path inside it is
    /// resolved relative to this file's parent directory, so mounting
    /// the whole `config/` folder into a container "just works".
    #[arg(long = "config", default_value = "config/config.toml")]
    config: PathBuf,

    /// Enable verbose (debug-level) logging for this crate.
    #[arg(short = 'v', long = "debug")]
    debug: bool,
}

// ──── banner ───

/// Print a fancy startup banner to stdout.
fn print_banner(cli: &Cli, llm_setting: &LlmDefaults, mcp_servers: &[&ServerName]) {
    let name = env!("CARGO_PKG_NAME");
    let version = env!("CARGO_PKG_VERSION");
    let level = if cli.debug { "DEBUG" } else { "INFO" };

    println!("   __ _____  ___  ____  ___  _____  ___                __");
    println!("  / // / _ \\/ _ \\/ __/ / _ \\/ ___/ / _ |___ ____ ___  / /_");
    println!(" / _  / // / , _/ _/  / // / /__  / __ / _ `/ -_) _ \\/ __/");
    println!("/_//_/____/_/|_/___/ /____/\\___/ /_/ |_\\_, /\\__/_//_/\\__/ ");
    println!("                                      /___/ ── Analytic datacenter agent");

    println!("────────────────────────────────────────────────────────────────────────");
    println!("{name} v{version}");
    println!();

    let bind = format!("{}:{}", cli.host, cli.port);
    println!("•  Bind           {bind}");
    // Server names only: an endpoint URL may carry a credential in its path or query.
    let mcp = mcp_servers
        .iter()
        .map(|name| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    println!("•  MCP            {mcp}");
    println!("•  Model          {}", llm_setting.model);
    println!("•  Config file    {}", cli.config.display());
    println!("•  Log level      {level}");
    println!("────────────────────────────────────────────────────────────────────────");
}

#[tokio::main]
async fn main() -> Result<()> {
    // Parse command-line arguments.
    let cli = Cli::parse();

    // Initialize log tracing with optional debug-level verbosity.
    datacenter_agent::logging::init(cli.debug);

    // Load environment variables from a .env file if it exists.
    let _ = dotenvy::dotenv();

    // Load the main configuration TOML file.
    let app_config = AppConfig::load(&cli.config)
        .with_context(|| format!("load app config {}", cli.config.display()))?;

    // Build the prompt bank from the loaded configuration.
    let prompts = Arc::new(PromptBank::from_app_config(&app_config)?);

    // Load LLM defaults (e.g. model, temperature) from environment variables.
    let llm = LlmDefaults::from_env()?;

    // Load the global authorization token used to authenticate incoming requests.
    let token = load_global_token()?;

    // Resolve the Falcon default host and allowlist once: the MCP variants and the identity layer
    // both use this result.
    let identity = resolve_identity(&app_config)?;

    // ──── connect every declared MCP server and discover its tools ───
    // Only config errors stop here; a server not ready at the start deadline is served without
    // and retried by the fleet's supervisor.
    // One fleet per group of Falcon hosts that reach the same endpoints.
    let mcp = start_mcp_variants(
        &app_config,
        &EnvView::from_process(),
        &identity.allowed_base_urls,
    )
    .await?;
    for variant in mcp.variants() {
        let catalog = variant.fleet.catalog();
        info!(
            variant = %variant.label,
            hosts = ?variant.hosts,
            count = catalog.tool_names().len(),
            ready = catalog.servers().filter(|s| s.is_ready()).count(),
            declared = catalog.servers().count(),
            "tool catalog built"
        );
    }

    // Output the visual application startup banner to stdout.
    print_banner(&cli, &llm, &mcp.server_names());

    // Every request reads one snapshot of its own variant's catalog.
    let catalogs = mcp.router();

    // Construct the global shared application state with all dependencies.
    let state = AppState::new(&app_config, catalogs, identity, llm, prompts, token)?;

    // Spawn async background tasks to periodically run greeting sequences/checks.
    greeting::spawn_greeting_tasks(state.clone(), 3);

    // Build the Axum routing tree populated with middleware and routes.
    let app = build_router(state);

    // Parse the host and port into a socket address.
    let addr: SocketAddr = format!("{}:{}", cli.host, cli.port)
        .parse()
        .with_context(|| format!("parse bind address {}:{}", cli.host, cli.port))?;

    // Bind the TCP listener to the parsed address.
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {addr}"))?;
    info!(%addr, "HDRE DC agent listening");

    // Start the Axum HTTP server and run it with graceful shutdown enabled.
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server error");

    // Stop every variant's supervisor, then close its MCP sessions (concurrently, each close
    // bounded), regardless of how serving ended.
    mcp.shutdown().await;
    serve_result?;

    info!("HDRE DC agent stopped");
    Ok(())
}

/// Cross-platform graceful shutdown: SIGINT/SIGTERM on Unix, Ctrl+C on
/// Windows. Returns on the first signal.
async fn shutdown_signal() {
    // Future that resolves when Ctrl+C (SIGINT) is captured.
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl+C handler");
    };

    // Future that resolves when SIGTERM is captured (Unix only).
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };

    // Pending future fallback for non-Unix platforms.
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    // Wait for the first of the signals to arrive.
    tokio::select! {
        _ = ctrl_c => info!("SIGINT received, shutting down"),
        _ = terminate => info!("SIGTERM received, shutting down"),
    }
}
