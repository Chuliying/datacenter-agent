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
//! `MCP tools/call failed` with the error chain (URLs redacted) and the error ref; a server that
//! fails to start is logged once by `mcp_fleet` as `MCP server failed to start` (by server name,
//! URLs and its token redacted, under the ref its boot error names).
//!
//! async-openai logs provider text itself: a 5xx is logged at WARN as `Server error: {status} -
//! {body}` (the raw response body, client.rs), and an undecodable body at ERROR as `failed
//! deserialization of: {body}` (error.rs). A hostile or misbehaving provider can put anything in
//! that body — a forged log line, a multi-megabyte page. So the default filter turns
//! `async_openai` off too. A failed LLM call is still logged once, sanitized and capped, by
//! [`crate::fault::seal`] (`client fault sealed`, with the error ref the client was given).

/// The `EnvFilter` directives the binaries use ([`init`]) when `RUST_LOG` is not set: `debug` is the
/// binary's `--debug` flag.
///
/// Enforced by `mcp_error_taint::the_default_log_filter_keeps_the_endpoint_out_of_every_log_line`,
/// which drives the MCP failure modes under exactly these directives, and by
/// `fault_taint::the_default_log_filter_keeps_provider_text_out_of_the_log`, which drives the LLM
/// failure modes under them.
pub fn default_log_directives(debug: bool) -> &'static str {
    if debug {
        "datacenter_agent=debug,tower_http=debug,axum=debug,info,hyper=warn,h2=warn,rustls=warn,rmcp=off,async_openai=off"
    } else {
        "info,hyper=warn,h2=warn,rustls=warn,rmcp=off,async_openai=off"
    }
}

/// The filter the binaries install: `rust_log` (the `RUST_LOG` value) when it is set and parses,
/// else [`default_log_directives`]`(debug)`. The second value is a warning to log once the
/// subscriber is up, if any.
pub fn env_filter(
    rust_log: Option<&str>,
    debug: bool,
) -> (tracing_subscriber::EnvFilter, Option<&'static str>) {
    use tracing_subscriber::EnvFilter;
    let default = || EnvFilter::new(default_log_directives(debug));
    match rust_log.map(EnvFilter::try_new) {
        None => (default(), None),
        Some(Ok(filter)) if debug => (
            filter,
            Some("RUST_LOG is set; --debug flag is ignored in favour of RUST_LOG"),
        ),
        Some(Ok(filter)) => (filter, None),
        Some(Err(_)) => (
            default(),
            Some("RUST_LOG does not parse; using the default log filter"),
        ),
    }
}

/// Initialise `tracing` for a binary: [`env_filter`] over `RUST_LOG`, written to stderr. Both
/// binaries call this, so neither can install a filter of its own.
pub fn init(debug: bool) {
    use tracing_subscriber::{fmt, prelude::*};
    let rust_log = std::env::var("RUST_LOG").ok();
    let (filter, warning) = env_filter(rust_log.as_deref(), debug);
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_writer(std::io::stderr))
        .init();
    if let Some(warning) = warning {
        tracing::warn!("{warning}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::prelude::*;

    /// A `MakeWriter` into a shared buffer.
    #[derive(Clone)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("buffer lock").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Which of a fixed set of events pass `filter`.
    fn passing(filter: tracing_subscriber::EnvFilter) -> Vec<&'static str> {
        let buffer = Buffer(Arc::new(Mutex::new(Vec::new())));
        let writer = buffer.clone();
        let collector = tracing_subscriber::registry().with(filter).with(
            tracing_subscriber::fmt::layer()
                .with_writer(move || writer.clone())
                .with_ansi(false),
        );
        tracing::subscriber::with_default(collector, || {
            tracing::error!(target: "rmcp::transport::worker", "rmcp-error-line");
            tracing::warn!(target: "async_openai::client", "async-openai-warn-line");
            tracing::info!(target: "datacenter_agent::boot", "agent-info-line");
            tracing::debug!(target: "datacenter_agent::boot", "agent-debug-line");
        });
        let text =
            String::from_utf8(buffer.0.lock().expect("buffer lock").clone()).expect("utf-8 log");
        [
            "rmcp-error-line",
            "async-openai-warn-line",
            "agent-info-line",
            "agent-debug-line",
        ]
        .into_iter()
        .filter(|line| text.contains(line))
        .collect()
    }

    /// Item 4(b): with `RUST_LOG` unset the binaries' filter is exactly `default_log_directives`
    /// — rmcp and async-openai off, the crate at info (debug with `--debug`). The old literal
    /// filter (`info,hyper=warn,…` without `rmcp=off`) lets the rmcp line through and fails here.
    #[test]
    fn the_binaries_filter_is_the_default_directives_when_rust_log_is_unset() {
        for debug in [false, true] {
            let (filter, warning) = env_filter(None, debug);
            assert_eq!(
                filter.to_string(),
                tracing_subscriber::EnvFilter::new(default_log_directives(debug)).to_string()
            );
            assert!(warning.is_none());
        }
        assert_eq!(passing(env_filter(None, false).0), ["agent-info-line"]);
        assert_eq!(
            passing(env_filter(None, true).0),
            ["agent-info-line", "agent-debug-line"]
        );
    }

    #[test]
    fn rust_log_replaces_the_default_and_a_bad_one_falls_back_to_it() {
        let (filter, warning) = env_filter(Some("trace"), false);
        assert_eq!(passing(filter).len(), 4);
        assert!(warning.is_none());
        assert!(env_filter(Some("trace"), true).1.is_some());
        let (filter, warning) = env_filter(Some("=[bad"), false);
        assert_eq!(passing(filter), ["agent-info-line"]);
        assert!(warning.is_some());
    }

    /// T09: `RUST_LOG=""` parses (to a filter with no directives) and replaces the default, so it
    /// silences every line — the crate's own included — instead of falling back.
    #[test]
    fn an_empty_rust_log_silences_every_line() {
        let (filter, warning) = env_filter(Some(""), false);
        assert!(warning.is_none());
        assert!(passing(filter).is_empty());
    }
}
