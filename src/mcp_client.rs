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

//! The rmcp **client** side of the agent.
//!
//! ## Friendly note
//!
//! [`McpClient`] connects to the datacenter MCP server over HTTP
//!  and performs the MCP `initialize` handshake.
//!
//! During the initilization, the MCP server sends its instructions to the client,
//! which are then stored and sent to the LLM on every request.
//!
//! We store `mcp_handle` in the application state `AppState` and pass it
//! to every request handler.
//!
//! ## The tool-call error boundary
//!
//! [`McpHandle::call_tool_text`] fails with a [`ToolCallError`], never with an rmcp or `anyhow`
//! error. rmcp's error text carries the endpoint URL (reqwest appends ` for url (…)`) and Rust type
//! paths, and it is only ever seen inside this module: one private classification function reduces
//! it to a closed [`ToolFailureKind`] plus an [`ErrorRef`], logs the full chain once (`scheme://…`
//! text redacted, control characters escaped, length capped) together with that ref, and drops
//! it. The one piece of upstream text that survives is a JSON-RPC error's `message`, sanitised,
//! as an [`UpstreamMessage`] that only [`ToolCallError::model_text`] renders.

use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

use crate::config::McpConfig;
use anyhow::{Context, Result};
use async_openai::types::chat::{ChatCompletionTool, FunctionObjectArgs};
use rmcp::{
    model::CallToolRequestParams,
    service::RunningService,
    transport::{streamable_http_client::StreamableHttpError, StreamableHttpClientTransport},
    Peer, RoleClient, ServiceError, ServiceExt,
};

/// The most characters of an upstream JSON-RPC error `message` that reach the model.
pub const UPSTREAM_MESSAGE_MAX_CHARS: usize = 500;

/// Owns the running MCP connection.
pub struct McpClient {
    service: RunningService<RoleClient, ()>,
    tool_call_timeout: Duration,
}

/// Cloneable call handle, wrapping an rmcp [`Peer`].
#[derive(Clone)]
pub struct McpHandle {
    peer: Peer<RoleClient>,
    tool_call_timeout: Duration,
}

#[cfg(test)]
impl McpHandle {
    /// Wrap a peer that a test obtained from an in-memory transport.
    ///
    /// `peer` is private, and the only production path to one is
    /// [`McpClient::connect_http`], which needs a live MCP server. Router-level tests need an
    /// [`AppState`](crate::appstate::AppState) — that is the sole reason this exists. It is
    /// `#[cfg(test)]`, so it adds nothing to the crate's public surface.
    pub(crate) fn from_peer_for_tests(peer: Peer<RoleClient>) -> Self {
        Self {
            peer,
            tool_call_timeout: McpConfig::default().tool_call_timeout(),
        }
    }
}

impl McpClient {
    /// Connect to a MCP server over HTTP.
    ///
    /// `config` is the `[mcp]` policy; it is required so no caller can end up with the default
    /// timeout by forgetting to pass the configured one. Every `tools/call` through a
    /// [`handle`](Self::handle) fails as [`ToolFailureKind::Timeout`] after
    /// `config.tool_call_timeout_ms`.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the `initialize` handshake with `url` fails (e.g. the
    /// server is not running or the URL is wrong).
    pub async fn connect_http(url: &str, config: &McpConfig) -> Result<Self> {
        let transport = StreamableHttpClientTransport::from_uri(url);

        // `()` is the unit client handler (we don't service server-initiated
        // requests). `.serve()` runs the `initialize` handshake.
        let service = ()
            .serve(transport)
            .await
            .with_context(|| format!("MCP initialize handshake with {url} failed"))?;

        // Only logs a subset of fiends, avoid display full instruction.
        let (server, version) = service
            .peer()
            .peer_info()
            .map(|info| {
                (
                    info.server_info.name.clone(),
                    info.server_info.version.clone(),
                )
            })
            .unwrap_or_else(|| ("unknown".into(), "unknown".into()));
        // The origin only: the path and query of an MCP endpoint may carry a credential.
        let endpoint = endpoint_origin(url);
        tracing::info!(%endpoint, %server, %version, "registered as MCP client");
        Ok(Self {
            service,
            tool_call_timeout: config.tool_call_timeout(),
        })
    }

    /// Get a cloneable handle for issuing tool calls.
    pub fn handle(&self) -> McpHandle {
        McpHandle {
            peer: self.service.peer().clone(),
            tool_call_timeout: self.tool_call_timeout,
        }
    }

    /// The server's handshake `instructions` block, if any.
    ///
    /// These carry information that the LLM should see once up front,
    /// so LLM doesn't have to guess how to use the tools.
    pub fn server_instructions(&self) -> Option<String> {
        self.service
            .peer()
            .peer_info()
            .and_then(|info| info.instructions.clone())
    }

    /// Gracefully cancel the connection.
    ///
    /// # Errors
    ///
    /// Returns `Err` if cancelling the underlying rmcp service fails.
    pub async fn shutdown(self) -> Result<()> {
        self.service
            .cancel()
            .await
            .context("cancelling the MCP service")?;
        Ok(())
    }
}

impl McpHandle {
    /// List the server's tools and convert each into an async-openai
    /// [`ChatCompletionTool`].
    ///
    /// Serves as the bridge between protocols: an MCP `Tool` exposes a
    /// `name`, an optional `description`, and an `input_schema` (a JSON Schema
    /// object) which resembles `async-openai`'s `FunctionObject`.
    ///
    /// # Errors
    ///
    /// Returns `Err` if the `tools/list` request fails or a returned schema
    /// cannot be turned into a function object.
    pub async fn list_openrouter_tools(&self) -> Result<Vec<ChatCompletionTool>> {
        let tools = self
            .peer
            .list_all_tools()
            .await
            .context("listing tools from the MCP server")?;

        tools
            .into_iter()
            .map(|t| {
                let function = FunctionObjectArgs::default()
                    .name(t.name.to_string())
                    .description(t.description.map(|d| d.to_string()).unwrap_or_default())
                    // The MCP input schema is a JSON Schema object.
                    .parameters(serde_json::Value::Object((*t.input_schema).clone()))
                    .build()
                    .context("building a function object from an MCP tool")?;
                Ok(ChatCompletionTool { function })
            })
            .collect()
    }

    /// Call a tool by name and return its text content joined into a single
    /// string.
    ///
    /// # Errors
    ///
    /// Returns a [`ToolCallError`] if the `tools/call` request fails — at the transport, with a
    /// JSON-RPC error, or by not completing within the handle's tool-call timeout
    /// ([`ToolFailureKind::Timeout`]). The rmcp error itself is logged here, once, and dropped.
    ///
    /// A tool that *runs* but reports an error result is returned as `Ok` (with
    /// a warning logged) so the caller can feed the detail back to the model for
    /// self-correction.
    pub async fn call_tool_text(
        &self,
        name: &str,
        args: serde_json::Map<String, serde_json::Value>,
    ) -> Result<String, ToolCallError> {
        let params = CallToolRequestParams {
            meta: None,
            name: name.to_string().into(),
            arguments: Some(args),
            task: None,
        };
        let result =
            match tokio::time::timeout(self.tool_call_timeout, self.peer.call_tool(params)).await {
                Ok(Ok(result)) => result,
                Ok(Err(err)) => return Err(classify(name, &err)),
                Err(_elapsed) => {
                    let detail = format!(
                        "tools/call did not complete within {} ms",
                        self.tool_call_timeout.as_millis()
                    );
                    return Err(fail(name, ToolFailureKind::Timeout, None, &detail));
                }
            };

        // A tool result is a list of content blocks; collect the text ones.
        let text = result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("\n");

        if result.is_error == Some(true) {
            tracing::warn!(tool = %log_field(name), "MCP tool reported an error result");
        }
        Ok(text)
    }
}

// ──── the tool-call error boundary ────

/// Why a `tools/call` failed — a closed set, so nothing outside this module ever sees rmcp's own
/// error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolFailureKind {
    /// The request could not be delivered: the connection was refused, the transport reported an
    /// I/O error before a response, or the client's own transport was closed.
    ///
    /// Not every lost connection is this: on rmcp 0.17 a server that reads the request and then
    /// closes the socket without answering ends up [`Unclassified`](Self::Unclassified).
    Unreachable,
    /// The call did not complete within the tool-call timeout.
    Timeout,
    /// The server answered with a JSON-RPC error carrying this code.
    Protocol {
        /// The JSON-RPC error code.
        code: i32,
    },
    /// Anything this module cannot classify more precisely (e.g. an HTTP error status with a
    /// `text/plain` body, which rmcp 0.17 reports only as an unexpected content type; a forgotten
    /// session's `404` lands here too, because rmcp 0.17 does not expose the status). The conservative default: never more specific than the evidence.
    Unclassified,
}

/// A short opaque id for one failed call. Generated once, where the failure is classified, and
/// carried outward unchanged, so an id a user reports matches the one full log line about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorRef(String);

impl ErrorRef {
    fn generate() -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        Self(format!("mcp-{}", &id[..12]))
    }

    /// The id as text (`mcp-` followed by 12 hex digits).
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ErrorRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The `message` of an upstream JSON-RPC error — `scheme://…` fragments redacted, then every
/// character in the ranges listed in `docs/reference/modules/mcp-client.md` (C0/C1 controls,
/// U+061C, U+200B–U+200F, U+2028–U+202E, U+2060–U+2069, U+FEFF, U+E0000–U+E007F) replaced by a space — other invisible characters such as U+00AD or U+180E pass through — then
/// truncated to [`UPSTREAM_MESSAGE_MAX_CHARS`] characters; the error's `data` member is
/// dropped.
///
/// It is server-authored text with the same trust as a tool's normal result, so the model may see
/// it — that is how it learns which argument to correct. It can only be built inside this module,
/// from rmcp's protocol-error value, and it has no accessor, no `Display` and no `Debug`: the only
/// way out is [`ToolCallError::model_text`].
///
/// Building one outside this module does not compile:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn forge() {
///     let text = String::from("invented by a caller");
///     let truncated = false;
///     let _forged = UpstreamMessage { text: text.clone(), truncated };
///     let _ = (&text, &truncated);
/// }
/// ```
///
/// Control — the same code minus the forging line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn forge() {
///     let text = String::from("invented by a caller");
///     let truncated = false;
///     let _ = (&text, &truncated);
/// }
/// ```
///
/// Nor can it be printed with `{:?}`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn render(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     let _leak = format!("{:?}", message);
///     label
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn render(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     label
/// }
/// ```
///
/// Nor with `{}`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn render(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     let _leak = format!("{}", message);
///     label
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn render(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     label
/// }
/// ```
///
/// Its text cannot be read from outside this module:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn read(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     let _leak = message.text.clone();
///     label
/// }
/// ```
///
/// Control — the same code minus the field read, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn read(message: &UpstreamMessage) -> String {
///     let label = String::from("upstream");
///     label
/// }
/// ```
///
/// Nor can code outside this module build one from an rmcp error:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn build() {
///     let error = rmcp::ErrorData::new(rmcp::model::ErrorCode(-32602), "m".to_string(), None);
///     let _built = UpstreamMessage::from_protocol_error(&error);
///     let _ = &error;
/// }
/// ```
///
/// Control — the same code minus the constructor call, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::UpstreamMessage;
/// fn build() {
///     let error = rmcp::ErrorData::new(rmcp::model::ErrorCode(-32602), "m".to_string(), None);
///     let _ = &error;
/// }
/// ```
pub struct UpstreamMessage {
    text: String,
    truncated: bool,
}

impl UpstreamMessage {
    /// `scheme://…` fragments are redacted first, on the raw text (a server echoing its own
    /// endpoint must not hand it to the model; flattening first would let a control character
    /// after the `://` split a URL from its query); then every [`is_unsafe_char`] becomes a space, and the result
    /// is cut to [`UPSTREAM_MESSAGE_MAX_CHARS`] characters.
    fn from_protocol_error(error: &rmcp::ErrorData) -> Self {
        let clean: String = redact_urls(&error.message)
            .chars()
            .map(|c| if is_unsafe_char(c) { ' ' } else { c })
            .collect();
        let truncated = clean.chars().count() > UPSTREAM_MESSAGE_MAX_CHARS;
        let text = clean.chars().take(UPSTREAM_MESSAGE_MAX_CHARS).collect();
        Self { text, truncated }
    }
}

/// A failed `tools/call`.
///
/// It holds a [`ToolFailureKind`], an [`ErrorRef`], and — for a JSON-RPC error only — the
/// [`UpstreamMessage`]. No transport, connection or rmcp text is in it. It deliberately has no
/// `Display`, no `std::error::Error`, no conversion to or from `anyhow::Error`, and no public
/// constructor; the hand-written `Debug` prints the kind and ref only.
///
/// `?` cannot turn it into an `anyhow::Error`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn forward(result: Result<String, ToolCallError>) -> anyhow::Result<String> {
///     let text = String::from("placeholder");
///     let _text = result?;
///     Ok(text)
/// }
/// ```
///
/// Control — the same code minus the `?` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn forward(result: Result<String, ToolCallError>) -> anyhow::Result<String> {
///     let text = String::from("placeholder");
///     Ok(text)
/// }
/// ```
///
/// Nor can `anyhow::Error::from`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn sink(err: ToolCallError) -> String {
///     let text = err.model_text("bill_revenue");
///     let _chain = anyhow::Error::from(err);
///     text
/// }
/// ```
///
/// Control — the same code minus the conversion line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn sink(err: ToolCallError) -> String {
///     let text = err.model_text("bill_revenue");
///     text
/// }
/// ```
///
/// It cannot be formatted with `{}`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn render(err: &ToolCallError) -> String {
///     let ref_id = err.ref_id().to_string();
///     let _leak = format!("{}", err);
///     ref_id
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn render(err: &ToolCallError) -> String {
///     let ref_id = err.ref_id().to_string();
///     ref_id
/// }
/// ```
///
/// Nor with `{:#}`:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn render(err: &ToolCallError) -> String {
///     let summary = err.summary().to_string();
///     let _leak = format!("{:#}", err);
///     summary
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn render(err: &ToolCallError) -> String {
///     let summary = err.summary().to_string();
///     summary
/// }
/// ```
///
/// And code outside this module cannot build one:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::{ToolCallError, ToolFailureKind, UpstreamMessage};
/// fn forge(seen: &ToolCallError) {
///     let kind = ToolFailureKind::Unreachable;
///     let ref_id = seen.ref_id().clone();
///     let upstream: Option<UpstreamMessage> = None;
///     let _forged = ToolCallError { kind, ref_id, upstream };
/// }
/// ```
///
/// Control — the same code minus the forging line, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::{ToolCallError, ToolFailureKind, UpstreamMessage};
/// fn forge(seen: &ToolCallError) {
///     let kind = ToolFailureKind::Unreachable;
///     let ref_id = seen.ref_id().clone();
///     let upstream: Option<UpstreamMessage> = None;
/// }
/// ```
///
/// Not through its constructor either:
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::{ToolCallError, ToolFailureKind};
/// fn forge() {
///     let kind = ToolFailureKind::Unreachable;
///     let _forged = ToolCallError::new(kind, None);
///     let _ = kind;
/// }
/// ```
///
/// Control — the same code minus the constructor call, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::{ToolCallError, ToolFailureKind};
/// fn forge() {
///     let kind = ToolFailureKind::Unreachable;
///     let _ = kind;
/// }
/// ```
///
/// And its fields cannot be read from outside (only through the accessors):
///
/// ```compile_fail
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn read(err: &ToolCallError) -> bool {
///     let present = err.kind() == err.kind();
///     let _upstream = &err.upstream;
///     present
/// }
/// ```
///
/// Control — the same code minus the field read, which compiles:
///
/// ```
/// use datacenter_agent::mcp_client::ToolCallError;
/// fn read(err: &ToolCallError) -> bool {
///     let present = err.kind() == err.kind();
///     present
/// }
/// ```
pub struct ToolCallError {
    kind: ToolFailureKind,
    ref_id: ErrorRef,
    upstream: Option<UpstreamMessage>,
}

impl fmt::Debug for ToolCallError {
    /// Kind and ref only — the upstream message is model-facing and stays out of `{:?}`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCallError")
            .field("kind", &self.kind)
            .field("ref_id", &self.ref_id)
            .finish_non_exhaustive()
    }
}

/// JSON-RPC "invalid params": the only code that means the caller's arguments were wrong.
const JSONRPC_INVALID_PARAMS: i32 = -32602;

/// The instruction every failure ends with: the model must not paper over the gap.
const DO_NOT_INVENT: &str = "If it fails again, do NOT invent or estimate the missing figures — \
     call the other granted tools, then state plainly which data could not be retrieved.";

impl ToolCallError {
    /// The one constructor: a fresh [`ErrorRef`] per failure.
    fn new(kind: ToolFailureKind, upstream: Option<UpstreamMessage>) -> Self {
        Self {
            kind,
            ref_id: ErrorRef::generate(),
            upstream,
        }
    }

    /// Why the call failed.
    pub fn kind(&self) -> ToolFailureKind {
        self.kind
    }

    /// The id under which the full error was logged.
    pub fn ref_id(&self) -> &ErrorRef {
        &self.ref_id
    }

    /// A fixed, static description of the kind — for the client-facing and audit-facing paths,
    /// which must not carry runtime text.
    pub fn summary(&self) -> &'static str {
        match self.kind {
            ToolFailureKind::Unreachable => "the data server could not be reached",
            ToolFailureKind::Timeout => "the data server did not answer in time",
            ToolFailureKind::Protocol { .. } => "the data server reported an error",
            ToolFailureKind::Unclassified => "the data server returned an unusable response",
        }
    }

    /// The tool message for the model: a fixed sentence per kind. The only runtime text in it is
    /// `tool`, the ref id, and — for [`ToolFailureKind::Protocol`] — the JSON-RPC code and the
    /// sanitised, truncated [`UpstreamMessage`]. Only `-32602` (invalid params) tells the model
    /// its arguments were wrong; any other code gets a neutral sentence.
    pub fn model_text(&self, tool: &str) -> String {
        let ref_id = &self.ref_id;
        let retry_same = |what: &str| {
            format!(
                "{what}, so this call returned NO data and nothing was recorded (error ref \
                 {ref_id}). You may call `{tool}` once more with the same arguments. \
                 {DO_NOT_INVENT}"
            )
        };
        match self.kind {
            ToolFailureKind::Unreachable => retry_same("the data server could not be reached"),
            ToolFailureKind::Timeout => retry_same("the data server did not answer in time"),
            ToolFailureKind::Unclassified => {
                retry_same("the data server returned an unusable response")
            }
            ToolFailureKind::Protocol { code } => {
                // A message that is empty once sanitised (or only spaces) says nothing: no clause.
                let server_says = match &self.upstream {
                    Some(UpstreamMessage { text, truncated }) if !text.trim().is_empty() => {
                        format!(
                            " The server's message{}: \"{text}\".",
                            if *truncated { " (truncated)" } else { "" }
                        )
                    }
                    _ => String::new(),
                };
                if code == JSONRPC_INVALID_PARAMS {
                    format!(
                        "the data server rejected the arguments of this call to `{tool}` (error \
                         code {code}), so it returned NO data and nothing was recorded (error \
                         ref {ref_id}).{server_says} Correct the arguments according to that \
                         message and the tool's schema before calling `{tool}` again — do NOT \
                         repeat the same arguments. {DO_NOT_INVENT}"
                    )
                } else {
                    format!(
                        "the data server reported an error for this call to `{tool}` (error code \
                         {code}), so it returned NO data and nothing was recorded (error ref \
                         {ref_id}).{server_says} You may call `{tool}` once more, changing the \
                         arguments only if that message says they were the problem. \
                         {DO_NOT_INVENT}"
                    )
                }
            }
        }
    }
}

/// Reduce an rmcp error to a [`ToolCallError`], logging the original once.
///
/// This is the only place that looks inside rmcp's error types, so the rmcp upgrade changes this
/// function and nothing else. Anything not recognised is [`ToolFailureKind::Unclassified`].
fn classify(tool: &str, err: &ServiceError) -> ToolCallError {
    let mut detail = error_chain(err);
    let (kind, upstream) = match err {
        ServiceError::McpError(data) => (
            ToolFailureKind::Protocol { code: data.code.0 },
            Some(UpstreamMessage::from_protocol_error(data)),
        ),
        ServiceError::Timeout { .. } => (ToolFailureKind::Timeout, None),
        ServiceError::TransportClosed => (ToolFailureKind::Unreachable, None),
        ServiceError::TransportSend(transport) => {
            let http_error = transport
                .error
                .downcast_ref::<StreamableHttpError<reqwest::Error>>();
            // `TransportSend` and `StreamableHttpError::Client` declare no `source()`, so the
            // chain above stops at reqwest's own message; walk reqwest's chain for the root cause
            // (refused, DNS, TLS, reset), which is what the log line is for.
            if let Some(StreamableHttpError::Client(e)) = http_error {
                append_sources(&mut detail, e);
            }
            let kind = match http_error {
                // A timeout first: reqwest flags a timed-out connect as both.
                Some(StreamableHttpError::Client(e)) if e.is_timeout() => ToolFailureKind::Timeout,
                Some(StreamableHttpError::Client(e)) if e.is_connect() => {
                    ToolFailureKind::Unreachable
                }
                Some(StreamableHttpError::Io(_) | StreamableHttpError::TransportChannelClosed) => {
                    ToolFailureKind::Unreachable
                }
                _ => ToolFailureKind::Unclassified,
            };
            (kind, None)
        }
        _ => (ToolFailureKind::Unclassified, None),
    };
    fail(tool, kind, upstream, &detail)
}

/// Build the [`ToolCallError`] and write the one log line about it.
fn fail(
    tool: &str,
    kind: ToolFailureKind,
    upstream: Option<UpstreamMessage>,
    detail: &str,
) -> ToolCallError {
    let error = ToolCallError::new(kind, upstream);
    // Every non-constant string field goes through the same escaping and cap: a tool name is
    // third-party input (the model's, or a server's).
    tracing::warn!(
        tool = %log_field(tool),
        error_ref = %error.ref_id,
        kind = ?kind,
        detail = %log_detail(detail),
        "MCP tools/call failed"
    );
    error
}

/// An error and its `source()` chain as one line, skipping a source whose text the line
/// already contains (rmcp's `Display` impls often embed their inner error).
fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut line = err.to_string();
    if let Some(source) = err.source() {
        append_sources(&mut line, source);
    }
    line
}

/// Append `err` and every error under it to `line`, skipping text the line already contains.
fn append_sources(line: &mut String, err: &(dyn std::error::Error + 'static)) {
    let mut next = Some(err);
    while let Some(inner) = next {
        let text = inner.to_string();
        if !line.contains(&text) {
            line.push_str(": ");
            line.push_str(&text);
        }
        next = inner.source();
    }
}

/// The most characters of an error chain written to the log line.
const LOG_DETAIL_MAX_CHARS: usize = 2000;

/// The most characters of any other runtime string field (a tool name) written to a log line.
const LOG_FIELD_MAX_CHARS: usize = 200;

/// Characters that can break a log line, make text read differently from what it is, or hide
/// text — an explicit list of ranges, so what is covered is reviewable:
///
/// - U+0000–U+001F, U+007F–U+009F: C0 controls, DEL, C1 controls (incl. NEL U+0085);
/// - U+061C: ARABIC LETTER MARK (a bidi control);
/// - U+200B–U+200F: zero-width space/non-joiner/joiner, LRM, RLM;
/// - U+2028–U+202E: line and paragraph separators, bidi embeddings and overrides;
/// - U+2060–U+2069: word joiner, invisible operators, bidi isolates (and the unassigned
///   U+2065 between them);
/// - U+FEFF: zero-width no-break space / BOM;
/// - U+E0000–U+E007F: the tag block.
fn is_unsafe_char(c: char) -> bool {
    matches!(
        c,
        '\u{0}'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{61c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// The logged form of an error chain: see [`log_safe`], capped at [`LOG_DETAIL_MAX_CHARS`].
fn log_detail(raw: &str) -> String {
    log_safe(raw, LOG_DETAIL_MAX_CHARS)
}

/// The logged form of any other runtime string field: see [`log_safe`], capped at
/// [`LOG_FIELD_MAX_CHARS`].
fn log_field(raw: &str) -> String {
    log_safe(raw, LOG_FIELD_MAX_CHARS)
}

/// `scheme://…` fragments redacted, every [`is_unsafe_char`] escaped (`\u{a}`, `\u{1b}`, …) so the
/// text cannot start a forged log line, and cut so the escaped text is at most `max` characters,
/// followed by a ` …[cut]` marker when cut.
fn log_safe(raw: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for c in redact_urls(raw).chars() {
        let piece: String = if is_unsafe_char(c) {
            c.escape_unicode().collect()
        } else {
            c.to_string()
        };
        let len = piece.chars().count();
        if count + len > max {
            out.push_str(" …[cut]");
            break;
        }
        out.push_str(&piece);
        count += len;
    }
    out
}

/// `scheme://host:port` of `url`, for logging an endpoint without its path or query.
fn endpoint_origin(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|parsed| parsed.origin().ascii_serialization())
        .unwrap_or_else(|_| "[unparseable-url]".to_string())
}

/// What a `scheme://…` fragment becomes, in the log and in the model's copy.
const REDACTED_URL: &str = "[redacted-url]";

/// Replace every `scheme://…` fragment — from the scheme up to the next ASCII whitespace
/// character (space, tab, LF, VT, FF, CR) — with [`REDACTED_URL`]. A URL without a scheme is not
/// recognised.
///
/// It deliberately does not search for the configured endpoint: reqwest prints a normalized URL
/// (default port dropped, path possibly re-slashed), so a literal match would miss it. Once the
/// `://` has matched, only ASCII whitespace ends a fragment: a control, format or Unicode-space
/// character (NUL, ESC, LRM, U+00A0, U+2028, …) after it does not split the URL from its query.
/// Not covered: any such character inside or before the `://` (`http:\u{0}//…`, `http\u{200b}://…`,
/// a JSON-escaped `http:\/\/`, a full-width scheme) means no match at all, and an ASCII tab or
/// newline inside the URL ends the fragment and leaves the tail behind. Consuming that far also swallows a closing `)` or quote, or text glued to the URL — cosmetic,
/// and safer than stopping early.
fn redact_urls(text: &str) -> String {
    static URL: OnceLock<regex::Regex> = OnceLock::new();
    URL.get_or_init(|| {
        regex::Regex::new(r"(?i)[a-z][a-z0-9+.\-]*://[^ \t\n\x0B\x0C\r]*")
            .expect("URL pattern is valid")
    })
    .replace_all(text, REDACTED_URL)
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The most any async test here may take. Several of them talk to a listener that never
    /// answers; if the timeout under test stopped working they would hang, so a hang is turned
    /// into a failure and `cargo test` still exits.
    async fn bounded<F: std::future::Future>(test: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(30), test)
            .await
            .expect("the test hung past 30 s — did a timeout under test stop working?")
    }

    fn protocol_error(message: String) -> rmcp::ErrorData {
        rmcp::ErrorData::new(
            rmcp::model::ErrorCode::INVALID_PARAMS,
            message,
            Some(serde_json::json!({"detail": "data member"})),
        )
    }

    fn protocol_error_with_code(code: i32, message: &str) -> ServiceError {
        ServiceError::McpError(rmcp::ErrorData::new(
            rmcp::model::ErrorCode(code),
            message.to_string(),
            None,
        ))
    }

    type HttpTransport = StreamableHttpClientTransport<reqwest::Client>;

    fn transport_error(inner: StreamableHttpError<reqwest::Error>) -> ServiceError {
        ServiceError::TransportSend(rmcp::transport::DynamicTransportError::new::<
            HttpTransport,
            RoleClient,
        >(inner))
    }

    #[test]
    fn the_log_detail_is_one_bounded_line() {
        let raw = format!(
            "boom\nFORGED ERROR line\r\u{1b}[2J\u{202e}x {} http://h.example/p?token=t",
            "y".repeat(10_000)
        );
        let logged = log_detail(&raw);
        assert!(!logged.chars().any(is_unsafe_char), "{logged:?}");
        assert!(
            logged.starts_with("boom\\u{a}FORGED ERROR line\\u{d}\\u{1b}"),
            "{logged:?}"
        );
        assert!(
            logged.ends_with(" …[cut]"),
            "{}",
            &logged[logged.len() - 40..]
        );
        assert_eq!(logged.chars().count(), 2000 + " …[cut]".chars().count());
        // Below the cap nothing is cut and the URL is redacted.
        let short = log_detail("refused for url (http://h.example/p?token=t)");
        assert_eq!(short, "refused for url ([redacted-url]");
    }

    #[test]
    fn redaction_covers_every_url_in_the_text_and_any_scheme() {
        let text = "first http://a.example/one?token=t1 then ws://b.example:9/two and \
                    postgres://user:pw@db.example/three, done";
        let redacted = redact_urls(text);
        for secret in [
            "a.example",
            "t1",
            "b.example",
            "user:pw",
            "db.example",
            "three",
        ] {
            assert!(!redacted.contains(secret), "{secret} survives: {redacted}");
        }
        assert_eq!(redacted.matches(REDACTED_URL).count(), 3, "{redacted}");
        assert!(
            redacted.starts_with("first ") && redacted.ends_with("done"),
            "{redacted}"
        );
    }

    #[test]
    fn upstream_message_has_no_control_or_bidi_characters_and_no_urls() {
        let err = classify(
            "bill_revenue",
            &protocol_error_with_code(
                -32602,
                "bad arg\nFORGED\r\u{0}\u{1b}[31m\u{85}\u{202e}evil\u{2066} see \
                 https://internal.example:8443/mcp?token=leak",
            ),
        );
        let upstream = err
            .upstream
            .as_ref()
            .expect("a JSON-RPC error keeps its message");
        assert!(
            !upstream.text.chars().any(|c| c.is_control()
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c)),
            "{:?}",
            upstream.text
        );
        assert!(
            upstream.text.contains("bad arg FORGED"),
            "{:?}",
            upstream.text
        );
        assert!(
            !upstream.text.contains("internal.example"),
            "{:?}",
            upstream.text
        );
        assert!(!upstream.text.contains("leak"), "{:?}", upstream.text);
        assert!(upstream.text.contains(REDACTED_URL), "{:?}", upstream.text);
    }

    #[test]
    fn upstream_message_cap_is_500_chars_counted_in_chars() {
        // Pinned to the literal: changing the constant must fail a test.
        let over = "x".repeat(501);
        let err = classify("t", &protocol_error_with_code(-32602, &over));
        let upstream = err.upstream.as_ref().expect("kept");
        assert_eq!(upstream.text.chars().count(), 500);
        assert!(upstream.truncated);

        // Exactly 500 multi-byte chars (1500 bytes) is at the cap, not over it.
        let exact = "電".repeat(500);
        let err = classify("t", &protocol_error_with_code(-32602, &exact));
        let upstream = err.upstream.as_ref().expect("kept");
        assert_eq!(upstream.text, exact);
        assert!(
            !upstream.truncated,
            "`truncated` must count chars, not bytes"
        );
    }

    #[test]
    fn debug_never_shows_the_upstream_message() {
        let err = classify(
            "t",
            &protocol_error_with_code(-32602, "UPSTREAM-SECRET-WORDING"),
        );
        let debug = format!("{err:?}");
        assert!(!debug.contains("UPSTREAM-SECRET-WORDING"), "{debug}");
        assert!(debug.contains(err.ref_id().as_str()), "{debug}");
        assert!(debug.contains("Protocol { code: -32602 }"), "{debug}");
    }

    /// The documented unsafe ranges (inclusive) — a literal list, deliberately not derived from
    /// `is_unsafe_char`, so widening, narrowing or punching a hole in any range fails.
    const UNSAFE_RANGES: &[(u32, u32)] = &[
        (0x0000, 0x001f),   // C0
        (0x007f, 0x009f),   // DEL + C1
        (0x061c, 0x061c),   // ARABIC LETTER MARK
        (0x200b, 0x200f),   // zero-width space/non-joiner/joiner, LRM, RLM
        (0x2028, 0x202e),   // line/para separators, embeddings, overrides
        (0x2060, 0x2069),   // word joiner .. isolates
        (0xfeff, 0xfeff),   // BOM / ZWNBSP
        (0xe0000, 0xe007f), // tag block
    ];

    fn in_unsafe_ranges(c: char) -> bool {
        UNSAFE_RANGES
            .iter()
            .any(|&(lo, hi)| (lo..=hi).contains(&(c as u32)))
    }

    /// The neighbours just outside those ranges, which pass through untouched.
    const MUST_KEEP: &[char] = &[
        '!',
        '\u{7e}',
        '\u{a0}',
        '\u{a1}',
        '\u{61b}',
        '\u{61d}',
        '\u{200a}',
        '\u{2010}',
        '\u{2027}',
        '\u{202f}',
        '\u{205f}',
        '\u{206a}',
        '\u{fefe}',
        '\u{ff00}',
        '\u{dffff}',
        '\u{e0080}',
        '電',
    ];

    #[test]
    fn the_unsafe_set_is_exactly_the_documented_ranges_on_both_paths() {
        // Every scalar value: the predicate is exactly the literal ranges.
        for c in (0..=0x10_FFFF_u32).filter_map(char::from_u32) {
            assert_eq!(
                is_unsafe_char(c),
                in_unsafe_ranges(c),
                "is_unsafe_char disagrees with the documented ranges at U+{:04X}",
                c as u32
            );
        }
        // Every member of every range is neutralised on both paths.
        let members = UNSAFE_RANGES
            .iter()
            .flat_map(|&(lo, hi)| (lo..=hi).filter_map(char::from_u32));
        for c in members {
            let raw = format!("a{c}b");
            let model = UpstreamMessage::from_protocol_error(&rmcp::ErrorData::new(
                rmcp::model::ErrorCode(-32602),
                raw.clone(),
                None,
            ));
            assert_eq!(model.text, "a b", "model path keeps U+{:04X}", c as u32);
            let logged = log_detail(&raw);
            assert_eq!(
                logged,
                format!("a{}b", c.escape_unicode()),
                "log path keeps U+{:04X}",
                c as u32
            );
        }
        for &c in MUST_KEEP {
            let raw = format!("a{c}b");
            let model = classify("t", &protocol_error_with_code(-32602, &raw));
            let model = &model.upstream.as_ref().expect("kept").text;
            assert_eq!(model, &raw, "model path changes U+{:04X}", c as u32);
            assert_eq!(log_detail(&raw), raw, "log path changes U+{:04X}", c as u32);
        }
    }

    /// Redaction runs on the raw text, and once `://` has matched only ASCII whitespace ends the
    /// fragment: a control, format or Unicode-space character after it does not split the URL
    /// from its query. (Not covered, and documented as such: a character inside or before the
    /// `://`, which prevents the match, and an ASCII tab or newline inside the URL.)
    #[test]
    fn a_control_format_or_unicode_space_after_the_scheme_separator_does_not_split_a_url() {
        for c in [
            '\u{0}', '\u{1b}', '\u{85}', '\u{200e}', '\u{a0}', '\u{2028}', '\u{3000}', '\u{feff}',
        ] {
            let raw = format!("see http://h.example/x{c}?token=SECRET3 then more");
            let model = classify("t", &protocol_error_with_code(-32602, &raw));
            let model = model.upstream.as_ref().expect("kept").text.clone();
            let logged = log_detail(&raw);
            for (path, text) in [("model", &model), ("log", &logged)] {
                assert!(
                    !text.contains("SECRET3") && !text.contains("h.example"),
                    "{path} path, U+{:04X}: {text:?}",
                    c as u32
                );
                assert!(
                    text.starts_with("see [redacted-url]") && text.ends_with(" then more"),
                    "{path} path, U+{:04X}: {text:?}",
                    c as u32
                );
            }
        }
    }

    #[test]
    fn exactly_invalid_params_gets_the_correct_the_arguments_sentence() {
        for code in [-32700, -32600, -32601, -32602, -32603, -32000, -1, 0, 1] {
            let err = classify("t", &protocol_error_with_code(code, "m"));
            let text = err.model_text("t");
            let invalid_params = code == -32602;
            assert_eq!(
                text.contains("Correct the arguments"),
                invalid_params,
                "{code}: {text}"
            );
            assert_eq!(
                text.contains("do NOT repeat"),
                invalid_params,
                "{code}: {text}"
            );
            assert!(text.contains(err.ref_id().as_str()), "{code}: {text}");
            assert!(
                text.contains(&format!("(error code {code})")),
                "{code}: {text}"
            );
        }
    }

    #[test]
    fn each_kind_says_only_its_own_thing() {
        let phrases = [
            (ToolFailureKind::Unreachable, "could not be reached"),
            (ToolFailureKind::Timeout, "did not answer in time"),
            (ToolFailureKind::Unclassified, "unusable response"),
            (
                ToolFailureKind::Protocol { code: -32603 },
                "reported an error",
            ),
            (
                ToolFailureKind::Protocol { code: -32602 },
                "rejected the arguments",
            ),
        ];
        for (kind, own) in phrases {
            let text = ToolCallError::new(kind, None).model_text("t");
            assert!(text.contains(own), "{kind:?}: {text}");
            for (_, other) in phrases.iter().filter(|(_, p)| *p != own) {
                assert!(!text.contains(other), "{kind:?} says `{other}`: {text}");
            }
        }
    }

    #[test]
    fn an_error_ref_is_mcp_and_twelve_hex_digits_and_fresh_each_time() {
        let shape = regex::Regex::new(r"^mcp-[0-9a-f]{12}$").expect("valid");
        let refs: std::collections::HashSet<String> = (0..200)
            .map(|_| ErrorRef::generate().as_str().to_string())
            .collect();
        assert_eq!(refs.len(), 200, "refs repeat");
        for r in &refs {
            assert!(shape.is_match(r), "{r}");
        }
    }

    /// A reqwest timeout on an established connection (`is_timeout`, not `is_connect`) is
    /// `Timeout`. Deterministic and offline: the loopback listener accepts and never answers.
    ///
    /// The arm *order* (timeout before connect, for an error that is both — a timed-out connect)
    /// is not pinned here: no offline, deterministic way to make reqwest produce such an error was
    /// found.
    #[tokio::test]
    async fn a_reqwest_timeout_on_an_open_connection_is_timeout() {
        bounded(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let holder = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((socket, _)) = listener.accept().await {
                    held.push(socket);
                }
            });
            let reqwest_error = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("client")
                .post(format!("http://{addr}/pathsecret/mcp?token=tokensecret"))
                .timeout(Duration::from_millis(200))
                .send()
                .await
                .expect_err("the listener never answers");
            assert!(
                reqwest_error.is_timeout() && !reqwest_error.is_connect(),
                "precondition: {reqwest_error:?}"
            );
            let err = transport_error(StreamableHttpError::Client(reqwest_error));
            let classified = classify("t", &err);
            assert_eq!(classified.kind(), ToolFailureKind::Timeout);
            assert!(
                classified.upstream.is_none(),
                "only a JSON-RPC error carries an upstream message"
            );
            holder.abort();
        })
        .await
    }

    /// A refused connect (`is_connect`, not `is_timeout`) is `Unreachable`. Deterministic: the
    /// port was bound and released, so nothing listens on it.
    #[tokio::test]
    async fn a_refused_reqwest_connect_is_unreachable() {
        bounded(async {
            let addr = std::net::TcpListener::bind("127.0.0.1:0")
                .expect("bind")
                .local_addr()
                .expect("addr");
            let reqwest_error = reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("client")
                .post(format!("http://{addr}/mcp"))
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .expect_err("nothing listens");
            assert!(
                reqwest_error.is_connect() && !reqwest_error.is_timeout(),
                "precondition: {reqwest_error:?}"
            );
            let err = transport_error(StreamableHttpError::Client(reqwest_error));
            let classified = classify("t", &err);
            assert_eq!(classified.kind(), ToolFailureKind::Unreachable);
            assert!(
                classified.upstream.is_none(),
                "only a JSON-RPC error carries an upstream message"
            );
        })
        .await
    }

    /// The timeout path through `fail` (not `classify`), over the real transport: no upstream
    /// message either.
    #[tokio::test]
    async fn a_call_timeout_carries_no_upstream_message() {
        bounded(async {
            use crate::test_support::{FakeMcpHttp, FakeMcpMode, FakeMcpUrlShape};
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["bill_revenue"]).await;
            let config = McpConfig {
                tool_call_timeout_ms: std::num::NonZeroU64::new(300).expect("non-zero"),
            };
            let client = McpClient::connect_http(&fake.url, &config)
                .await
                .expect("handshake");
            fake.set_mode(FakeMcpMode::Hang);
            let err = client
                .handle()
                .call_tool_text("bill_revenue", serde_json::Map::new())
                .await
                .expect_err("a hung call times out");
            assert_eq!(err.kind(), ToolFailureKind::Timeout);
            assert!(err.upstream.is_none());
        })
        .await
    }

    #[test]
    fn only_invalid_params_tells_the_model_to_correct_its_arguments() {
        let invalid = classify("t", &protocol_error_with_code(-32602, "unknown field `x`"));
        let text = invalid.model_text("t");
        assert!(text.contains("do NOT repeat the same arguments"), "{text}");
        assert!(text.contains("unknown field `x`"), "{text}");

        for code in [-32603, -32601, -32000] {
            let other = classify("t", &protocol_error_with_code(code, "database is down"));
            assert_eq!(other.kind(), ToolFailureKind::Protocol { code });
            let text = other.model_text("t");
            assert!(!text.contains("Correct the arguments"), "{code}: {text}");
            assert!(!text.contains("do NOT repeat"), "{code}: {text}");
            assert!(text.contains(&code.to_string()), "{code}: {text}");
            assert!(text.contains("database is down"), "{code}: {text}");
            assert!(text.contains("NO data"), "{code}: {text}");
            assert!(text.contains("do NOT invent"), "{code}: {text}");
        }
    }

    /// rmcp 0.17's `ServiceError` declares no `source()`, so today the walk in `error_chain` only
    /// matters through `append_sources`; this pins it for an upgrade that adds `#[source]`.
    #[test]
    fn the_error_chain_walks_every_source_and_skips_repeated_text() {
        #[derive(Debug)]
        struct Layer(&'static str, Option<Box<Layer>>);
        impl fmt::Display for Layer {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for Layer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.1.as_deref().map(|e| e as _)
            }
        }
        let root = Layer("Connection refused (os error 61)", None);
        let middle = Layer("tcp connect error", Some(Box::new(root)));
        let top = Layer("send failed: tcp connect error", Some(Box::new(middle)));

        assert_eq!(
            error_chain(&top),
            "send failed: tcp connect error: Connection refused (os error 61)"
        );
    }

    #[test]
    fn each_rmcp_error_arm_maps_to_its_kind() {
        let cases: Vec<(ServiceError, ToolFailureKind)> = vec![
            (
                ServiceError::Timeout {
                    timeout: Duration::from_secs(1),
                },
                ToolFailureKind::Timeout,
            ),
            (ServiceError::TransportClosed, ToolFailureKind::Unreachable),
            (
                transport_error(StreamableHttpError::Io(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "reset by peer",
                ))),
                ToolFailureKind::Unreachable,
            ),
            (
                transport_error(StreamableHttpError::TransportChannelClosed),
                ToolFailureKind::Unreachable,
            ),
            (
                transport_error(StreamableHttpError::UnexpectedContentType(Some(
                    "text/plain".into(),
                ))),
                ToolFailureKind::Unclassified,
            ),
            (
                ServiceError::UnexpectedResponse,
                ToolFailureKind::Unclassified,
            ),
            (
                ServiceError::Cancelled { reason: None },
                ToolFailureKind::Unclassified,
            ),
            (
                protocol_error_with_code(-32603, "m"),
                ToolFailureKind::Protocol { code: -32603 },
            ),
        ];
        for (err, expected) in cases {
            let label = err.to_string();
            let classified = classify("t", &err);
            assert_eq!(classified.kind(), expected, "{label}");
            // An upstream message exists for a JSON-RPC error and for nothing else.
            assert_eq!(
                classified.upstream.is_some(),
                matches!(err, ServiceError::McpError(_)),
                "{label}"
            );
        }
    }

    #[test]
    fn redaction_replaces_normalized_and_raw_url_shapes_wholesale() {
        // What reqwest prints for a configured `http://127.0.0.1:80/secret/mcp/?token=t0k`: the
        // default port is gone, so a literal match against the configured string would miss it.
        for text in [
            "error sending request for url (http://127.0.0.1/secret/mcp/?token=t0k)",
            "error sending request for url (http://127.0.0.1:80/secret/mcp?token=t0k)",
            "error sending request for url (HTTPS://internal.example:8443/secret/mcp/)",
            "url: \"http://localhost:5555/secret/mcp?token=t0k\", source: hyper",
        ] {
            let redacted = redact_urls(text);
            assert!(!redacted.contains("secret"), "{redacted}");
            assert!(!redacted.contains("t0k"), "{redacted}");
            assert!(
                !redacted.to_ascii_lowercase().contains("http"),
                "{redacted}"
            );
            assert!(redacted.contains(REDACTED_URL), "{redacted}");
        }
    }

    #[tokio::test]
    async fn a_real_reqwest_error_for_a_default_port_url_is_classified_and_redacted() {
        bounded(async {
            // A genuine reqwest error for a URL with an explicit default port, wrapped exactly as
            // rmcp's streamable-HTTP worker wraps it, to check redaction of reqwest's normalized URL.
            // Offline, but its kind is NOT deterministic: the 1 ns timer races a connect to :80
            // (refused, or accepted if something listens), so only "classified, and redacted" is
            // asserted here. The kinds are pinned deterministically by
            // `a_reqwest_timeout_on_an_open_connection_is_timeout` and
            // `a_refused_reqwest_connect_is_unreachable`.
            let reqwest_error = reqwest::Client::new()
                .post("http://127.0.0.1:80/pathsecret/mcp/?token=tokensecret")
                .timeout(Duration::from_nanos(1))
                .send()
                .await
                .expect_err("a 1 ns timeout cannot succeed");
            let raw = format!("{reqwest_error:#}");
            assert!(
                raw.contains("pathsecret"),
                "precondition: reqwest prints the URL: {raw}"
            );
            assert!(
                !raw.contains(":80/"),
                "precondition: reqwest drops the default port: {raw}"
            );

            type Transport = StreamableHttpClientTransport<reqwest::Client>;
            let err = ServiceError::TransportSend(rmcp::transport::DynamicTransportError::new::<
                Transport,
                RoleClient,
            >(StreamableHttpError::Client(
                reqwest_error,
            )));
            let classified = classify("bill_revenue", &err);
            let log_line = redact_urls(&error_chain(&err));
            assert!(!log_line.contains("pathsecret"), "{log_line}");
            assert!(!log_line.contains("tokensecret"), "{log_line}");
            for rendered in [
                classified.model_text("bill_revenue"),
                classified.summary().to_string(),
                format!("{classified:?}"),
            ] {
                assert!(!rendered.contains("pathsecret"), "{rendered}");
                assert!(!rendered.contains("reqwest"), "{rendered}");
                assert!(
                    !rendered.to_ascii_lowercase().contains("http"),
                    "{rendered}"
                );
            }
        })
        .await
    }

    #[test]
    fn upstream_message_is_truncated_on_a_char_boundary_and_data_is_dropped() {
        // 499 ASCII chars then multi-byte chars straddling the limit.
        let long = format!(
            "{}{}",
            "a".repeat(UPSTREAM_MESSAGE_MAX_CHARS - 1),
            "電力".repeat(10)
        );
        let err = classify(
            "bill_revenue",
            &ServiceError::McpError(protocol_error(long.clone())),
        );
        assert_eq!(err.kind(), ToolFailureKind::Protocol { code: -32602 });
        let upstream = err
            .upstream
            .as_ref()
            .expect("a JSON-RPC error keeps its message");
        assert!(upstream.truncated);
        assert_eq!(upstream.text.chars().count(), UPSTREAM_MESSAGE_MAX_CHARS);
        assert!(upstream.text.ends_with('電'));
        assert!(!upstream.text.contains('力'));

        let text = err.model_text("bill_revenue");
        assert!(text.contains(&upstream.text), "{text}");
        assert!(text.contains("(truncated)"), "{text}");
        assert!(!text.contains("data member"), "{text}");
        assert!(text.contains("-32602"), "{text}");
        // The static summary never carries it.
        assert!(!err.summary().contains("aaaaa"));

        // A short message is passed whole and not marked truncated.
        let short = classify(
            "bill_revenue",
            &ServiceError::McpError(protocol_error("unknown parameter `metric`".into())),
        );
        let text = short.model_text("bill_revenue");
        assert!(text.contains("\"unknown parameter `metric`\""), "{text}");
        assert!(!text.contains("(truncated)"), "{text}");
    }

    #[test]
    fn every_kind_has_a_fixed_template_naming_the_tool_and_the_ref() {
        for kind in [
            ToolFailureKind::Unreachable,
            ToolFailureKind::Timeout,
            ToolFailureKind::Unclassified,
            ToolFailureKind::Protocol { code: -32602 },
        ] {
            let err = ToolCallError::new(kind, None);
            let text = err.model_text("bill_revenue");
            assert!(text.contains("`bill_revenue`"), "{text}");
            assert!(text.contains(err.ref_id().as_str()), "{text}");
            assert!(text.contains("NO data"), "{text}");
            assert!(text.contains("do NOT invent"), "{text}");
        }
        let ref_id = ErrorRef::generate();
        assert!(ref_id.as_str().starts_with("mcp-"));
        assert_eq!(ref_id.as_str().len(), 16);
        assert_ne!(ref_id, ErrorRef::generate());
    }

    #[test]
    fn a_logged_tool_name_is_cut_at_200_chars() {
        // Pinned to the literal: changing the cap must fail a test.
        let name = "n".repeat(5_000);
        assert_eq!(log_field(&name), format!("{} …[cut]", "n".repeat(200)));
        let exact = "n".repeat(200);
        assert_eq!(log_field(&exact), exact);
    }

    /// The model's sentences, verbatim. A wording change must be a deliberate edit of these
    /// strings — they are what the model is told to do (and not to do) after a failure.
    #[test]
    fn the_model_text_of_every_kind_is_exactly_the_golden_sentence() {
        const TAIL: &str = "If it fails again, do NOT invent or estimate the missing figures — \
                            call the other granted tools, then state plainly which data could \
                            not be retrieved.";
        let retry = |what: &str| {
            format!(
                "{what}, so this call returned NO data and nothing was recorded (error ref REF). \
                 You may call `bill_revenue` once more with the same arguments. {TAIL}"
            )
        };
        let invalid = |says: &str| {
            format!(
                "the data server rejected the arguments of this call to `bill_revenue` (error \
                 code -32602), so it returned NO data and nothing was recorded (error ref REF).\
                 {says} Correct the arguments according to that message and the tool's schema \
                 before calling `bill_revenue` again — do NOT repeat the same arguments. {TAIL}"
            )
        };
        let other = |says: &str| {
            format!(
                "the data server reported an error for this call to `bill_revenue` (error code \
                 -32603), so it returned NO data and nothing was recorded (error ref REF).\
                 {says} You may call `bill_revenue` once more, changing the arguments only if \
                 that message says they were the problem. {TAIL}"
            )
        };
        let cases: Vec<(ToolCallError, String)> = vec![
            (
                ToolCallError::new(ToolFailureKind::Unreachable, None),
                retry("the data server could not be reached"),
            ),
            (
                ToolCallError::new(ToolFailureKind::Timeout, None),
                retry("the data server did not answer in time"),
            ),
            (
                ToolCallError::new(ToolFailureKind::Unclassified, None),
                retry("the data server returned an unusable response"),
            ),
            (
                classify("t", &protocol_error_with_code(-32602, "unknown field `x`")),
                invalid(" The server's message: \"unknown field `x`\"."),
            ),
            (
                classify("t", &protocol_error_with_code(-32603, "database is down")),
                other(" The server's message: \"database is down\"."),
            ),
            (
                ToolCallError::new(ToolFailureKind::Protocol { code: -32602 }, None),
                invalid(""),
            ),
            (
                ToolCallError::new(ToolFailureKind::Protocol { code: -32603 }, None),
                other(""),
            ),
        ];
        for (err, golden) in cases {
            let golden = golden.replace("REF", err.ref_id().as_str());
            assert_eq!(err.model_text("bill_revenue"), golden, "{err:?}");
        }
    }

    #[test]
    fn an_empty_upstream_message_adds_no_clause() {
        for message in ["", "   ", "\n\t\u{200b}"] {
            for code in [-32602, -32603] {
                let err = classify("t", &protocol_error_with_code(code, message));
                assert!(err.upstream.is_some(), "a JSON-RPC error keeps its message");
                let bare = ToolCallError::new(ToolFailureKind::Protocol { code }, None);
                let text = err.model_text("t");
                assert!(
                    !text.contains("The server's message"),
                    "{code} {message:?}: {text}"
                );
                assert_eq!(
                    text,
                    bare.model_text("t")
                        .replace(bare.ref_id().as_str(), err.ref_id().as_str()),
                    "{code} {message:?}"
                );
            }
        }
    }
}
