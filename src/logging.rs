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

//! The binary's default log filter.
//!
//! rmcp's own log lines print the MCP endpoint URL, query string included, at ERROR, WARN and
//! TRACE: `rmcp::transport::streamable_http_client` ("fail to get common stream", "fail to delete
//! session", "sse client event stream terminated with error", "session recovery failed"),
//! `rmcp::transport::worker` ("worker quit with fatal"), `rmcp::service` (the TRACE event dump,
//! and ERROR lines such as "fail to response message" that format a transport error). A reqwest
//! error that carries the URL (a send, redirect or builder error) ends its text in ` for url (…)`
//! and carries it in its `Debug` too; body and decode errors carry none. So the default
//! filter turns `rmcp` off entirely; `RUST_LOG`, when set, replaces the whole default (including
//! this directive).
//!
//! What that drops: every rmcp line — the warnings above, and INFO lines such as "Service
//! initialized as client". A failed tool call is still logged by `mcp_client` itself, once, as
//! `MCP tools/call failed` with the error chain (URLs redacted) and the error ref; a failed
//! handshake is the `connect_http` error.

/// The `EnvFilter` directives `src/main.rs` uses when `RUST_LOG` is not set: `debug` is the
/// binary's `--debug` flag.
///
/// Enforced by `mcp_error_taint::the_default_log_filter_keeps_the_endpoint_out_of_every_log_line`,
/// which drives the MCP failure modes under exactly these directives.
pub fn default_log_directives(debug: bool) -> &'static str {
    if debug {
        "datacenter_agent=debug,tower_http=debug,axum=debug,info,hyper=warn,h2=warn,rustls=warn,rmcp=off"
    } else {
        "info,hyper=warn,h2=warn,rustls=warn,rmcp=off"
    }
}
