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

//! The outward error boundary: what a client, an OpenAI-compatible caller and the audit trail
//! may learn about a failure.
//!
//! The inner boundary ([`crate::mcp_client::ToolCallError`]) keeps transport text out of the
//! agent. This one keeps **every** internal error text — an `anyhow` chain, a provider's error
//! body, a URL, a Rust type name — out of HTTP response bodies, SSE `error` frames, the OpenAI
//! error object and the audit `error_code`. A failure that leaves the agent is a [`ClientFault`]:
//! a [`FaultCode`] and an [`ErrorRef`], nothing else. The text a client sees is the code's fixed
//! [sentence](FaultCode::sentence) plus the ref ([`ClientFault::client_message`]); the internal
//! detail is logged **once**, together with that ref, and dropped.
//!
//! [`FaultCode`] is the closed set of codes a **sealed** failure may carry — exactly the ones some
//! path seals today (`upstream.error`, `upstream.source_unavailable`, `server.unavailable`,
//! `server.internal`). [`StableCode`] is the whole wire set of [`crate::server::codes`] (the
//! audit's typed `error_code`); every `FaultCode` converts to it losslessly. The other ten codes
//! (`auth.*`, `identity.*`, `authz.insufficient`, `rate_limit.*`, `request.invalid`) are answered
//! with authored constant text by their own middleware and can never be sealed.
//!
//! There are exactly two ways to get a `ClientFault`:
//!
//! - [`seal`] — logs the detail (through the same escaping, `scheme://` redaction and length cap
//!   as the MCP tool-call log line: [`crate::mcp_client::log_detail`]) under a fresh `err-…` ref;
//! - [`ClientFault::from_tool_call`] — adopts the ref a [`ToolCallError`] was born with, so the
//!   ref a user reports for an MCP failure is the one on the `MCP tools/call failed` log line
//!   (which already holds the detail; nothing is logged again).
//!
//! # Where this lives, and why
//!
//! `StableCode`'s strings are the constants in [`crate::server::codes`] — that file stays the one
//! place the wire strings are written. The type itself lives here, at the crate root, because
//! `agent` (which builds faults: `AgentError::Capability`, `AgentEvent::Error`) must not depend on
//! the HTTP layer. The only edge from here into `server` is to `server::codes`, a leaf module of
//! `&str` constants with no imports of its own; `agent` depends on `fault` and `mcp_client`, never
//! on `server`'s handlers, DTOs or error types.

use std::fmt;

use crate::mcp_client::{log_detail, ErrorRef, ToolCallError};
use crate::server::codes;

/// A stable, machine-readable error code: the closed set of strings in [`crate::server::codes`].
///
/// Each variant's [`as_str`](Self::as_str) is the corresponding constant; the set is pinned by
/// `fault::tests::the_wire_strings_are_exactly_the_documented_ones`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StableCode {
    /// [`codes::AUTH_SERVICE_TOKEN_INVALID`].
    AuthServiceTokenInvalid,
    /// [`codes::IDENTITY_HEADER_MISSING`].
    IdentityHeaderMissing,
    /// [`codes::IDENTITY_TOKEN_REFRESHABLE`].
    IdentityTokenRefreshable,
    /// [`codes::IDENTITY_TOKEN_TERMINAL`].
    IdentityTokenTerminal,
    /// [`codes::IDENTITY_UPSTREAM_UNAVAILABLE`].
    IdentityUpstreamUnavailable,
    /// [`codes::IDENTITY_UPSTREAM_CONFLICT`].
    IdentityUpstreamConflict,
    /// [`codes::AUTHZ_INSUFFICIENT`].
    AuthzInsufficient,
    /// [`codes::RATE_LIMIT_GLOBAL`].
    RateLimitGlobal,
    /// [`codes::RATE_LIMIT_ACTOR`].
    RateLimitActor,
    /// [`codes::REQUEST_INVALID`].
    RequestInvalid,
    /// [`codes::UPSTREAM_ERROR`]: the LLM provider, the MCP data server or the model failed.
    UpstreamError,
    /// [`codes::UPSTREAM_SOURCE_UNAVAILABLE`]: a data source the request needs is unavailable.
    UpstreamSourceUnavailable,
    /// [`codes::SERVER_UNAVAILABLE`]: this service cannot serve the request right now.
    ServerUnavailable,
    /// [`codes::SERVER_INTERNAL`]: this service failed (configuration, wiring, a panic).
    ServerInternal,
}

impl StableCode {
    /// Every code, in the order of [`crate::server::codes`].
    pub const ALL: [StableCode; 14] = [
        StableCode::AuthServiceTokenInvalid,
        StableCode::IdentityHeaderMissing,
        StableCode::IdentityTokenRefreshable,
        StableCode::IdentityTokenTerminal,
        StableCode::IdentityUpstreamUnavailable,
        StableCode::IdentityUpstreamConflict,
        StableCode::AuthzInsufficient,
        StableCode::RateLimitGlobal,
        StableCode::RateLimitActor,
        StableCode::RequestInvalid,
        StableCode::UpstreamError,
        StableCode::UpstreamSourceUnavailable,
        StableCode::ServerUnavailable,
        StableCode::ServerInternal,
    ];

    /// The wire string: the matching constant of [`crate::server::codes`].
    pub const fn as_str(self) -> &'static str {
        match self {
            StableCode::AuthServiceTokenInvalid => codes::AUTH_SERVICE_TOKEN_INVALID,
            StableCode::IdentityHeaderMissing => codes::IDENTITY_HEADER_MISSING,
            StableCode::IdentityTokenRefreshable => codes::IDENTITY_TOKEN_REFRESHABLE,
            StableCode::IdentityTokenTerminal => codes::IDENTITY_TOKEN_TERMINAL,
            StableCode::IdentityUpstreamUnavailable => codes::IDENTITY_UPSTREAM_UNAVAILABLE,
            StableCode::IdentityUpstreamConflict => codes::IDENTITY_UPSTREAM_CONFLICT,
            StableCode::AuthzInsufficient => codes::AUTHZ_INSUFFICIENT,
            StableCode::RateLimitGlobal => codes::RATE_LIMIT_GLOBAL,
            StableCode::RateLimitActor => codes::RATE_LIMIT_ACTOR,
            StableCode::RequestInvalid => codes::REQUEST_INVALID,
            StableCode::UpstreamError => codes::UPSTREAM_ERROR,
            StableCode::UpstreamSourceUnavailable => codes::UPSTREAM_SOURCE_UNAVAILABLE,
            StableCode::ServerUnavailable => codes::SERVER_UNAVAILABLE,
            StableCode::ServerInternal => codes::SERVER_INTERNAL,
        }
    }
}

impl fmt::Display for StableCode {
    /// The wire string — a constant, never runtime text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl serde::Serialize for StableCode {
    /// Serialized as its wire string (e.g. the audit record's `error_code`).
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The code a sealed failure carries: the closed set of [`StableCode`]s some path seals.
///
/// Adding a variant means adding its producer (a `seal` site), its [sentence](Self::sentence) and
/// its HTTP status (`server::error::fault_status`, a total match) — nothing here exists that no
/// path sends. Sealing a failure under any other code does not compile:
///
/// ```compile_fail
/// use datacenter_agent::fault::{seal, StableCode};
/// fn refuse(detail: String) -> usize {
///     let len = detail.len();
///     let _fault = seal(StableCode::AuthzInsufficient, &detail);
///     len
/// }
/// ```
///
/// Control — the same code sealing as a [`FaultCode`], which compiles:
///
/// ```
/// use datacenter_agent::fault::{seal, FaultCode};
/// fn refuse(detail: String) -> usize {
///     let len = detail.len();
///     let _fault = seal(FaultCode::ServerInternal, &detail);
///     len
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FaultCode {
    /// [`codes::UPSTREAM_ERROR`]: the LLM provider, the MCP data server or the model failed.
    UpstreamError,
    /// [`codes::UPSTREAM_SOURCE_UNAVAILABLE`]: a tool the caller IS permitted is not in the
    /// request's catalog snapshot (its server is unavailable, or no longer advertises it). Sealed
    /// only by the pre-run availability check (`server::authz::decide`), after the permission
    /// check, so a caller without permission never sees it.
    SourceUnavailable,
    /// [`codes::SERVER_UNAVAILABLE`]: this service cannot serve the request right now (the
    /// runtime prelude or the authorization audit failed).
    ServerUnavailable,
    /// [`codes::SERVER_INTERNAL`]: this service failed (configuration, wiring, a panic).
    ServerInternal,
}

impl FaultCode {
    /// Every fault code.
    pub const ALL: [FaultCode; 4] = [
        FaultCode::UpstreamError,
        FaultCode::SourceUnavailable,
        FaultCode::ServerUnavailable,
        FaultCode::ServerInternal,
    ];

    /// The wire string: the matching constant of [`crate::server::codes`].
    pub const fn as_str(self) -> &'static str {
        self.stable().as_str()
    }

    /// The same code in the full wire set.
    pub const fn stable(self) -> StableCode {
        match self {
            FaultCode::UpstreamError => StableCode::UpstreamError,
            FaultCode::SourceUnavailable => StableCode::UpstreamSourceUnavailable,
            FaultCode::ServerUnavailable => StableCode::ServerUnavailable,
            FaultCode::ServerInternal => StableCode::ServerInternal,
        }
    }

    /// The one fixed sentence a client is shown for a fault with this code. Pinned word for word
    /// by `fault::tests::every_fault_code_has_its_own_golden_sentence`.
    pub const fn sentence(self) -> &'static str {
        match self {
            FaultCode::UpstreamError => "An upstream service failed while handling this request.",
            FaultCode::SourceUnavailable => {
                "A data source this request needs is temporarily unavailable."
            }
            FaultCode::ServerUnavailable => "The service is temporarily unavailable.",
            FaultCode::ServerInternal => "The server failed while handling this request.",
        }
    }
}

impl From<FaultCode> for StableCode {
    fn from(code: FaultCode) -> Self {
        code.stable()
    }
}

impl fmt::Display for FaultCode {
    /// The wire string — a constant, never runtime text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A failure, as anyone outside the agent may see it: a [`FaultCode`] and an [`ErrorRef`].
///
/// It holds no text. It has no `Display` and no `std::error::Error` (so `?` cannot turn it into an
/// `anyhow::Error`, and `{}` / `{:#}` do not compile), no `From<String>`, no `From<anyhow::Error>`,
/// and no constructor but [`seal`] and [`ClientFault::from_tool_call`]. Its derived `Debug` prints
/// the code and the ref, which is all there is.
///
/// Code outside this module cannot build one from its parts:
///
/// ```compile_fail
/// use datacenter_agent::fault::{ClientFault, FaultCode};
/// fn forge(seen: &ClientFault) {
///     let code = FaultCode::UpstreamError;
///     let ref_id = seen.ref_id().clone();
///     let _forged = ClientFault { code, ref_id };
/// }
/// ```
///
/// Control — the same code minus the forging line, which compiles:
///
/// ```
/// use datacenter_agent::fault::{ClientFault, FaultCode};
/// fn forge(seen: &ClientFault) {
///     let code = FaultCode::UpstreamError;
///     let ref_id = seen.ref_id().clone();
/// }
/// ```
///
/// Nor through a constructor that takes text:
///
/// ```compile_fail
/// use datacenter_agent::fault::{ClientFault, FaultCode};
/// fn forge(text: String) -> usize {
///     let len = text.len();
///     let _forged = ClientFault::new(FaultCode::UpstreamError, text);
///     len
/// }
/// ```
///
/// Control — the same code minus the constructor call, which compiles:
///
/// ```
/// use datacenter_agent::fault::{ClientFault, FaultCode};
/// fn forge(text: String) -> usize {
///     let len = text.len();
///     len
/// }
/// ```
///
/// Nor as a default value:
///
/// ```compile_fail
/// use datacenter_agent::fault::ClientFault;
/// fn forge() -> usize {
///     let len = 0;
///     let _forged = ClientFault::default();
///     len
/// }
/// ```
///
/// Control — the same code minus the `default()` call, which compiles:
///
/// ```
/// use datacenter_agent::fault::ClientFault;
/// fn forge() -> usize {
///     let len = 0;
///     len
/// }
/// ```
///
/// There is no `From<String>`:
///
/// ```compile_fail
/// use datacenter_agent::fault::ClientFault;
/// fn wrap(text: String) -> usize {
///     let len = text.len();
///     let _fault: ClientFault = text.into();
///     len
/// }
/// ```
///
/// Control — the same code minus the conversion line, which compiles:
///
/// ```
/// use datacenter_agent::fault::ClientFault;
/// fn wrap(text: String) -> usize {
///     let len = text.len();
///     len
/// }
/// ```
///
/// There is no `From<anyhow::Error>`, so `?` cannot carry an `anyhow` chain into one:
///
/// ```compile_fail
/// use datacenter_agent::fault::ClientFault;
/// fn forward(result: anyhow::Result<String>) -> Result<String, ClientFault> {
///     let text = String::from("placeholder");
///     let _text = result?;
///     Ok(text)
/// }
/// ```
///
/// Control — the same code minus the `?` line, which compiles:
///
/// ```
/// use datacenter_agent::fault::ClientFault;
/// fn forward(result: anyhow::Result<String>) -> Result<String, ClientFault> {
///     let text = String::from("placeholder");
///     Ok(text)
/// }
/// ```
///
/// It is not a `std::error::Error`, so it cannot become an `anyhow::Error` either:
///
/// ```compile_fail
/// use datacenter_agent::fault::ClientFault;
/// fn chain(fault: ClientFault) -> String {
///     let message = fault.client_message();
///     let _chain = anyhow::Error::from(fault);
///     message
/// }
/// ```
///
/// Control — the same code minus the conversion line, which compiles:
///
/// ```
/// use datacenter_agent::fault::ClientFault;
/// fn chain(fault: ClientFault) -> String {
///     let message = fault.client_message();
///     message
/// }
/// ```
///
/// And it cannot be formatted with `{}`:
///
/// ```compile_fail
/// use datacenter_agent::fault::ClientFault;
/// fn render(fault: &ClientFault) -> String {
///     let message = fault.client_message();
///     let _leak = format!("{}", fault);
///     message
/// }
/// ```
///
/// Control — the same code minus the `format!` line, which compiles:
///
/// ```
/// use datacenter_agent::fault::ClientFault;
/// fn render(fault: &ClientFault) -> String {
///     let message = fault.client_message();
///     message
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientFault {
    code: FaultCode,
    ref_id: ErrorRef,
}

impl ClientFault {
    /// Adopt a failed MCP tool call: [`FaultCode::UpstreamError`] under the **same** ref the
    /// `MCP tools/call failed` log line carries. Logs nothing — that line already holds the
    /// detail.
    pub fn from_tool_call(err: &ToolCallError) -> Self {
        Self {
            code: FaultCode::UpstreamError,
            ref_id: err.ref_id().clone(),
        }
    }

    /// The stable code.
    pub fn code(&self) -> FaultCode {
        self.code
    }

    /// The ref under which the detail was logged.
    pub fn ref_id(&self) -> &ErrorRef {
        &self.ref_id
    }

    /// What a client is shown: the code's fixed [sentence](FaultCode::sentence) and the ref —
    /// `"<sentence> (error ref <ref>)"`. The SSE `error` frame's `data`, the OpenAI error object's
    /// `message` and the standard envelope's `error` are exactly this.
    pub fn client_message(&self) -> String {
        format!("{} (error ref {})", self.code.sentence(), self.ref_id)
    }
}

/// Turn an internal failure into a [`ClientFault`]: write **one** WARN log line
/// (`client fault sealed`, target `datacenter_agent::fault`) carrying `code`, a fresh `err-…`
/// `error_ref` and `detail` — `{detail:#}` (an `anyhow` error's whole chain), with `scheme://…`
/// fragments redacted, control and bidi characters escaped and the length capped, by the same
/// [`log_detail`] the MCP tool-call line uses — then keep only the code and the ref.
pub fn seal(code: FaultCode, detail: &dyn fmt::Display) -> ClientFault {
    let ref_id = ErrorRef::generate_sealed();
    tracing::warn!(
        code = code.as_str(),
        error_ref = %ref_id,
        detail = %log_detail(&format!("{detail:#}")),
        "client fault sealed"
    );
    ClientFault { code, ref_id }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire strings, written out literally: a changed constant in `server::codes` fails here
    /// (the handler tests compare against the constants, so they would not notice).
    #[test]
    fn the_wire_strings_are_exactly_the_documented_ones() {
        let golden = [
            "auth.service_token_invalid",
            "identity.header_missing",
            "identity.token_refreshable",
            "identity.token_terminal",
            "identity.upstream_unavailable",
            "identity.upstream_conflict",
            "authz.insufficient",
            "rate_limit.global",
            "rate_limit.actor",
            "request.invalid",
            "upstream.error",
            "upstream.source_unavailable",
            "server.unavailable",
            "server.internal",
        ];
        let actual: Vec<&str> = StableCode::ALL.iter().map(|c| c.as_str()).collect();
        assert_eq!(actual, golden);
        // `as_str` and `Display` and `Serialize` agree.
        for code in StableCode::ALL {
            assert_eq!(code.to_string(), code.as_str());
            assert_eq!(
                serde_json::to_value(code).unwrap(),
                serde_json::Value::String(code.as_str().to_string())
            );
        }
    }

    /// Every fault code converts to the full set without loss: same wire string.
    #[test]
    fn every_fault_code_is_a_stable_code_with_the_same_wire_string() {
        let golden = [
            "upstream.error",
            "upstream.source_unavailable",
            "server.unavailable",
            "server.internal",
        ];
        let actual: Vec<&str> = FaultCode::ALL.iter().map(|c| c.as_str()).collect();
        assert_eq!(actual, golden);
        for code in FaultCode::ALL {
            let stable: StableCode = code.into();
            assert_eq!(stable.as_str(), code.as_str());
            assert_eq!(code.to_string(), code.as_str());
            assert!(StableCode::ALL.contains(&stable));
        }
    }

    /// Every sentence, word for word; no two codes share one.
    #[test]
    fn every_fault_code_has_its_own_golden_sentence() {
        let golden = [
            (
                FaultCode::UpstreamError,
                "An upstream service failed while handling this request.",
            ),
            (
                FaultCode::SourceUnavailable,
                "A data source this request needs is temporarily unavailable.",
            ),
            (
                FaultCode::ServerUnavailable,
                "The service is temporarily unavailable.",
            ),
            (
                FaultCode::ServerInternal,
                "The server failed while handling this request.",
            ),
        ];
        assert_eq!(golden.len(), FaultCode::ALL.len());
        for (code, sentence) in golden {
            assert_eq!(code.sentence(), sentence, "{code}");
        }
        let distinct: std::collections::HashSet<&str> =
            FaultCode::ALL.iter().map(|c| c.sentence()).collect();
        assert_eq!(distinct.len(), FaultCode::ALL.len());
    }

    /// `seal` keeps nothing of the detail: the fault is its code and a fresh `err-` ref, the
    /// client message is the sentence and that ref, and `{:?}` shows only those.
    #[test]
    fn a_sealed_fault_keeps_only_its_code_and_a_fresh_ref() {
        let detail = "chat completion: http error: error sending request for url \
                      (http://10.0.0.1/secret-path?token=secret-token): Connection refused";
        let fault = seal(FaultCode::UpstreamError, &detail);
        let other = seal(FaultCode::UpstreamError, &detail);
        assert_ne!(
            fault.ref_id(),
            other.ref_id(),
            "every seal mints its own ref"
        );
        assert_eq!(fault.code(), FaultCode::UpstreamError);
        let ref_pattern = regex::Regex::new(r"^err-[0-9a-f]{12}$").unwrap();
        assert!(ref_pattern.is_match(fault.ref_id().as_str()), "{fault:?}");
        assert_eq!(
            fault.client_message(),
            format!(
                "An upstream service failed while handling this request. (error ref {})",
                fault.ref_id()
            )
        );
        for text in [fault.client_message(), format!("{fault:?}")] {
            for needle in ["secret", "10.0.0.1", "refused", "chat completion"] {
                assert!(!text.contains(needle), "{needle} in {text}");
            }
        }
    }
}
