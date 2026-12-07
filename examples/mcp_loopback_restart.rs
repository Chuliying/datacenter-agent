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

//! Session recovery against the **real** datacenter-mcp server (`refactor-plan.md` B3/B19), on
//! loopback, with one MCP session throughout — opened by `boot::start_mcp`, the server's own
//! boot path (the shipped `config/config.toml`, `DATACENTER_MCP_URL` pointed at the loopback
//! server), and reached through the tool catalog's route for `datacenter__bill_revenue`:
//!
//! 1. it lists the tools and calls one; the server is killed and started again on the same port
//!    (a fresh process with no memory of the session); it lists and calls again;
//! 2. a call is left in flight (the server holds it: its own upstream does not answer), the server
//!    is killed and started again, and the cut call's failure kind is printed; then the client
//!    lists and calls once more.
//!
//! The server is started as `BIND_ADDR=127.0.0.1 BIND_PORT=<free port>
//! DATACENTER_API_BASE=http://127.0.0.1:<upstream> "$DATACENTER_MCP_BIN" --serve`, bound to
//! loopback, in `DATACENTER_MCP_DIR` (default: the checkout the binary sits in,
//! `<repo>/target/debug/datacenter-mcp`), whose `config.toml` it reads. `<upstream>` is a loopback
//! listener in this program that closes every connection at once — so a tool call reaches the
//! server and the server answers it with its own error, which is the point: the call made it
//! through a live session — or, for step 2, holds them unanswered. Every server process started
//! here is killed before exit, also on failure.
//!
//! It is an `example`, not a test: it needs a built datacenter-mcp binary.
//!
//! ```sh
//! DATACENTER_MCP_BIN=~/datacenter-mcp/target/debug/datacenter-mcp \
//!     cargo run --offline --example mcp_loopback_restart
//! ```

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use datacenter_agent::boot::start_mcp;
use datacenter_agent::config::AppConfig;
use datacenter_agent::mcp_client::{McpHandle, ToolFailureKind};
use datacenter_agent::mcp_topology::EnvView;

/// A server process that is killed when dropped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The server's own upstream (`DATACENTER_API_BASE`), on loopback: it accepts and at once closes
/// every connection (so a tool call is answered quickly with the server's own error), or, while
/// `hold` is set, keeps the connections open unanswered (so a tool call stays in flight).
struct Upstream {
    port: u16,
    hold: Arc<AtomicBool>,
    held: Arc<AtomicUsize>,
}

fn spawn_upstream() -> Result<Upstream> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let hold = Arc::new(AtomicBool::new(false));
    let held = Arc::new(AtomicUsize::new(0));
    let (h, n) = (hold.clone(), held.clone());
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        for stream in listener.incoming().flatten() {
            if h.load(Ordering::SeqCst) {
                kept.push(stream);
                n.store(kept.len(), Ordering::SeqCst);
            }
        }
    });
    Ok(Upstream { port, hold, held })
}

fn start(bin: &str, dir: &Path, port: u16, upstream: u16) -> Result<Server> {
    let child = Command::new(bin)
        .arg("--serve")
        .current_dir(dir)
        .env("BIND_ADDR", "127.0.0.1")
        .env("BIND_PORT", port.to_string())
        .env(
            "DATACENTER_API_BASE",
            format!("http://127.0.0.1:{upstream}"),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("starting {bin}"))?;
    let server = Server(child);
    let started = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        if started.elapsed() > Duration::from_secs(20) {
            bail!("the server did not listen on 127.0.0.1:{port} within 20 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!("server pid {} listening on 127.0.0.1:{port}", server.0.id());
    Ok(server)
}

fn stop(mut server: Server, port: u16) -> Result<()> {
    let pid = server.0.id();
    server.0.kill().context("killing the server")?;
    let status = server.0.wait()?;
    let started = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_ok() {
        if started.elapsed() > Duration::from_secs(5) {
            bail!("the port is still open after the kill");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    println!("server pid {pid} killed ({status}); port closed");
    Ok(())
}

async fn exercise(handle: &McpHandle, label: &str) -> Result<()> {
    let tools = tokio::time::timeout(Duration::from_secs(60), handle.list_tools_unbounded())
        .await
        .with_context(|| format!("{label}: tools/list did not finish within 60 s"))?
        .with_context(|| format!("{label}: tools/list"))?;
    let names: Vec<String> = tools.iter().map(|t| t.name.clone()).collect();
    println!("{label}: tools/list -> {} tools {names:?}", names.len());
    match handle
        .call_tool_text("bill_revenue", serde_json::Map::new())
        .await
    {
        Ok(text) => println!(
            "{label}: tools/call bill_revenue -> Ok ({} chars of tool text)",
            text.len()
        ),
        // The server ran the tool and answered with its own JSON-RPC error: the session is live.
        Err(err) if matches!(err.kind(), ToolFailureKind::Protocol { .. }) => {
            println!(
                "{label}: tools/call bill_revenue -> answered by the server with a JSON-RPC error \
                 (kind {:?}: its own upstream is unreachable, as configured)",
                err.kind()
            )
        }
        Err(err) => bail!(
            "{label}: tools/call failed at the transport: {:?}",
            err.kind()
        ),
    }
    Ok(())
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let bin = std::env::var("DATACENTER_MCP_BIN")
        .context("set DATACENTER_MCP_BIN to a built datacenter-mcp binary")?;
    // The server reads `config.toml` from its working directory: by default the checkout the
    // binary was built in (`<repo>/target/debug/datacenter-mcp`).
    let dir = match std::env::var_os("DATACENTER_MCP_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(&bin)
            .ancestors()
            .nth(3)
            .context("set DATACENTER_MCP_DIR to the directory holding its config.toml")?
            .to_path_buf(),
    };
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let url = format!("http://127.0.0.1:{port}/mcp");

    let upstream = spawn_upstream()?;

    let first = start(&bin, &dir, port, upstream.port)?;
    let app_config = AppConfig::load("config/config.toml").context("load config/config.toml")?;
    let booted = start_mcp(
        &app_config,
        &EnvView::from_pairs([("DATACENTER_MCP_URL", url.clone())]),
    )
    .await
    .context("start MCP")?;
    let (handle, _) = booted
        .catalog
        .route("datacenter__bill_revenue")
        .context("datacenter__bill_revenue is not in the catalog")?;
    exercise(&handle, "before restart").await?;

    stop(first, port)?;
    let second = start(&bin, &dir, port, upstream.port)?;
    exercise(&handle, "after restart, same client").await?;
    println!("OK: the same MCP session kept working across a server restart");

    // A restart while a call is in flight: the server holds the call (its upstream never
    // answers), and is killed and started again on the same port.
    upstream.hold.store(true, Ordering::SeqCst);
    let in_flight = tokio::spawn({
        let handle = handle.clone();
        async move {
            let started = Instant::now();
            let result = handle
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await;
            (result, started.elapsed())
        }
    });
    let waiting = Instant::now();
    while upstream.held.load(Ordering::SeqCst) == 0 {
        if waiting.elapsed() > Duration::from_secs(20) {
            bail!("the in-flight call never reached the server's upstream");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("in flight: the server is holding a tools/call (its upstream does not answer)");
    upstream.hold.store(false, Ordering::SeqCst);
    stop(second, port)?;
    let _third = start(&bin, &dir, port, upstream.port)?;
    let (result, elapsed) = in_flight.await?;
    match result {
        Ok(_) => bail!("the call cut by the restart succeeded"),
        Err(err) => println!(
            "in flight: the call cut by the restart failed as {:?} after {elapsed:.1?}",
            err.kind()
        ),
    }
    exercise(&handle, "after the in-flight restart, same client").await?;
    println!("OK: the same MCP session recovered after a restart with a call in flight");
    booted.fleet.shutdown().await;
    Ok(())
}
