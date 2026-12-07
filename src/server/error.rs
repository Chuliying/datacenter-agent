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

//! Error types

use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use super::codes;
use crate::fault::{ClientFault, FaultCode};

/// Uniform error envelope returned by every non-2xx response.
///
/// The fields are private and every constructor takes authored text only: a `&'static str`
/// sentence, a sealed [`ClientFault`], or a retry-after integer. A failure's own text therefore
/// cannot be put in an envelope:
///
/// ```compile_fail
/// use datacenter_agent::server::error::ErrorBody;
/// fn leak(err: anyhow::Error) -> ErrorBody {
///     ErrorBody::with_code("server.internal", &format!("{err:#}"))
/// }
/// # fn main() {}
/// ```
///
/// Control — an authored sentence compiles:
///
/// ```
/// use datacenter_agent::server::error::ErrorBody;
/// let _ = ErrorBody::with_code("server.internal", "a fixed sentence");
/// ```
///
/// Nor can code outside the crate build one from its fields:
///
/// ```compile_fail
/// use datacenter_agent::server::error::ErrorBody;
/// fn forge(text: String) -> usize {
///     let len = text.len();
///     let _forged = ErrorBody { error: text, code: "server.internal" };
///     len
/// }
/// # fn main() {}
/// ```
///
/// Control — the same code minus the forging line, which compiles:
///
/// ```
/// use datacenter_agent::server::error::ErrorBody;
/// fn forge(text: String) -> usize {
///     let len = text.len();
///     len
/// }
/// # fn main() {}
/// ```
///
/// Or rewrite the text of one it was given:
///
/// ```compile_fail
/// use datacenter_agent::server::error::ErrorBody;
/// fn rewrite(mut body: ErrorBody, text: String) -> ErrorBody {
///     let len = text.len();
///     body.error = text;
///     let _ = len;
///     body
/// }
/// # fn main() {}
/// ```
///
/// Control — the same code minus the assignment, which compiles:
///
/// ```
/// use datacenter_agent::server::error::ErrorBody;
/// fn rewrite(mut body: ErrorBody, text: String) -> ErrorBody {
///     let len = text.len();
///     let _ = len;
///     body
/// }
/// # fn main() {}
/// ```
#[derive(Debug, Clone, Serialize)]
pub struct ErrorBody {
    error: String,
    code: &'static str,
}

impl ErrorBody {
    pub fn new(msg: &'static str) -> Self {
        Self::with_code(codes::SERVER_INTERNAL, msg)
    }

    pub fn with_code(code: &'static str, msg: &'static str) -> Self {
        Self {
            error: msg.to_string(),
            code,
        }
    }

    /// The envelope of a sealed fault: its stable code, and its fixed sentence plus error ref.
    pub fn from_fault(fault: &ClientFault) -> Self {
        Self {
            error: fault.client_message(),
            code: fault.code().as_str(),
        }
    }

    /// The envelope of a rate-limit rejection: the only variable part is an integer.
    pub(crate) fn rate_limited(code: &'static str, retry_after_secs: u64) -> Self {
        Self {
            error: super::rate_limit::rate_limit_message(retry_after_secs),
            code,
        }
    }
}

/// The HTTP status a sealed fault is answered with. The code decides it, so a fault cannot be
/// served under a status that contradicts its code.
pub fn fault_status(code: FaultCode) -> StatusCode {
    match code {
        FaultCode::UpstreamError => StatusCode::BAD_GATEWAY,
        FaultCode::SourceUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        FaultCode::ServerUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        FaultCode::ServerInternal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

// ──── HTTP errors ────

/// An HTTP error from a host route.
///
/// `BadRequest` / `ServiceUnavailable` carry **authored** text only: a `&'static str` (a fixed
/// sentence or a runtime code constant), so no run-time string fits. Anything that comes from a
/// failure — an `anyhow` chain, a provider body, a URL — goes through [`crate::fault::seal`] and
/// rides here as [`AppError::Fault`], which holds no text at all:
///
/// ```compile_fail
/// use datacenter_agent::server::error::AppError;
/// fn leak(err: anyhow::Error) -> AppError {
///     AppError::Fault(format!("{err:#}"))
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail
/// use datacenter_agent::server::error::AppError;
/// fn leak(err: anyhow::Error) -> AppError {
///     AppError::BadRequest(format!("{err:#}"))
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail
/// use datacenter_agent::server::error::AppError;
/// fn leak(dir: std::path::PathBuf) -> AppError {
///     AppError::ServiceUnavailable(&format!("cwd {}", dir.display()))
/// }
/// # fn main() {}
/// ```
///
/// Control — the sealed form compiles:
///
/// ```
/// use datacenter_agent::fault::{seal, FaultCode};
/// use datacenter_agent::server::error::AppError;
/// fn seal_it(err: anyhow::Error) -> AppError {
///     AppError::Fault(seal(FaultCode::ServerInternal, &format!("{err:#}")))
/// }
/// # fn main() { let _ = seal_it(anyhow::anyhow!("x")); }
/// let _ = AppError::BadRequest("a fixed sentence");
/// ```
#[derive(Debug)]
pub enum AppError {
    /// Client-side problem: malformed JSON, missing field, validation failure. Authored text only.
    BadRequest(&'static str),
    /// Service is not ready (e.g. greeting not generated yet). Authored text only.
    ServiceUnavailable(&'static str),
    /// A sealed failure: its code decides the status ([`fault_status`]); the body is the code's
    /// fixed sentence plus the error ref.
    Fault(ClientFault),
}

impl AppError {
    fn status(&self) -> StatusCode {
        match self {
            AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
            AppError::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            AppError::Fault(fault) => fault_status(fault.code()),
        }
    }

    fn body(&self) -> ErrorBody {
        match self {
            AppError::BadRequest(m) => ErrorBody::with_code(codes::REQUEST_INVALID, m),
            AppError::ServiceUnavailable(m) => ErrorBody::with_code(codes::SERVER_UNAVAILABLE, m),
            AppError::Fault(fault) => ErrorBody::from_fault(fault),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.status(), Json(self.body())).into_response()
    }
}

/// A fixed sentence per JSON-extraction rejection kind.
///
/// axum's rejection text quotes serde, and serde names the target type (`expected struct
/// AgentRequest`) and echoes fragments of the body — internal text the client must not see. The
/// kind is enough for a caller to fix its request.
pub fn json_rejection_message(rej: &JsonRejection) -> &'static str {
    match rej {
        JsonRejection::JsonDataError(_) => {
            "invalid json: the body does not match the expected request shape"
        }
        JsonRejection::JsonSyntaxError(_) => "invalid json: the body is not valid JSON",
        JsonRejection::MissingJsonContentType(_) => {
            "invalid json: expected `Content-Type: application/json`"
        }
        _ => "invalid json: the body could not be read",
    }
}

impl From<JsonRejection> for AppError {
    fn from(rej: JsonRejection) -> Self {
        AppError::BadRequest(json_rejection_message(&rej))
    }
}
