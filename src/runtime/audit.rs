//! Runtime audit events and sinks.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tracing::{error, info};

use super::error::RuntimeResult;
use crate::fault::StableCode;

/// Audit sink failure behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditFailurePolicy {
    /// Log audit failures but continue request processing.
    FailOpen,
    /// Abort request processing when audit write fails.
    FailClosed,
}

/// Runtime audit event.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuditEvent {
    /// Request was received.
    RequestReceived {
        /// Hash of the raw input.
        input_hash: String,
        /// Raw input length.
        input_chars: usize,
        /// Optional frontend option id.
        option_id: Option<String>,
    },
    /// Input was normalized.
    InputNormalized {
        /// Selected intent.
        intent: String,
        /// Intent confidence.
        confidence: f32,
        /// Intent source.
        intent_source: Option<String>,
        /// Warnings.
        warnings: Vec<String>,
    },
    /// Input was rejected.
    InputRejected {
        /// Rejection code.
        code: String,
        /// Rejection reason.
        reason: String,
    },
    /// Semantic refusal.
    Refused {
        /// Refusal reason.
        reason: String,
    },
    /// Memory context decision.
    MemoryContext {
        /// Used memory turn count.
        used_turn_count: usize,
        /// Number of stored turns omitted before context assembly.
        dropped_turn_count: usize,
        /// Optional dropped reason.
        dropped_reason: Option<String>,
    },
    /// Tool call metadata.
    ToolCalled {
        /// Tool name.
        tool: String,
        /// Hash of arguments.
        args_hash: String,
    },
    /// Tool result metadata.
    ToolResult {
        /// Tool name.
        tool: String,
        /// Result byte length.
        bytes: usize,
        /// Whether the tool returned successfully.
        ok: bool,
    },
    /// Clear frame observed.
    AnswerCleared,
    /// Response completed.
    ResponseCompleted {
        /// Hash of response text.
        response_hash: String,
        /// Response length.
        response_chars: usize,
        /// Duration in milliseconds.
        duration_ms: u64,
        /// Completion status.
        status: String,
    },
    /// Response failed.
    ResponseFailed {
        /// The stable code of the failure — a closed set ([`StableCode`]), so free text (an
        /// error chain, a sentence) cannot be recorded here.
        error_code: StableCode,
        /// Duration in milliseconds.
        duration_ms: u64,
    },
    /// A request was rejected by the global burst limiter (S-RUNTIME-SEC-01
    /// FR-005). Field set is pinned by spec D-007: `request_id` and `route`
    /// ride on the [`AuditCtx`]; no IP, session, actor, token, prompt, or
    /// response data is ever attached.
    RateLimitRejected {
        /// Which limiter rejected the request (`global` or `actor`).
        layer: String,
        /// Decision label (always `rejected` for this event).
        decision: String,
        /// Advised retry delay in whole seconds.
        retry_after_secs: u64,
        /// Active limiter policy, e.g. `burst=5;refill_ms=1000`.
        policy_version: String,
    },
    /// A report was produced with one or more topic grants omitted.
    PermissionDegraded {
        /// Topic/tool labels omitted from the response.
        omitted_topics: Vec<String>,
    },
    /// An identity failure that requires operational attention.
    /// A routine identity failure (missing header, expired token, terminal token,
    /// unavailable upstream). Ordinary evidence, not an alarm: paging on every 401 would
    /// bury the two events that genuinely need eyes.
    IdentityRefused {
        /// Failure kind, e.g. `header_missing`, `token_refreshable`.
        kind: String,
        /// Normalized Falcon host the request was resolved against, once known.
        falcon_host: Option<String>,
    },
    /// Identity events that must page someone: `invalid_platform` (the browser-token allowlist
    /// canary), `upstream_conflict` (a runtime request-construction bug), `host_unknown` (a
    /// consumer deployed against a Falcon this runtime is not configured for) and
    /// `actor_key_derivation_failed` (a broken boot invariant). Malformed input is never an alarm.
    IdentityAlarm {
        /// Stable alarm kind, without credentials or request content.
        kind: String,
        /// Normalized Falcon host the request was resolved against, once known. For
        /// `host_unknown` this is the *requested* (rejected) host, so operators can see which
        /// consumer is misconfigured.
        falcon_host: Option<String>,
    },
}

/// Actor metadata attached to audit records.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditActor {
    /// Remote IP address.
    pub ip: Option<String>,
    /// User-Agent header.
    pub user_agent: Option<String>,
}

/// Request-scoped audit context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditCtx {
    /// Request id.
    pub request_id: String,
    /// Optional session id.
    pub session_id: Option<String>,
    /// Route name/path.
    pub route: String,
    /// Opaque actor key, independent from network metadata in [`AuditActor`].
    pub actor_key: Option<String>,
    /// The Falcon host that verified the caller, without scheme
    /// ([`host_label`](crate::server::falcon::host_label)) — which environment's MCP variant the
    /// turn used. Never a URL (audit carries none). `None` outside the identity-protected routes.
    pub falcon_host: Option<String>,
    /// Actor metadata.
    pub actor: Option<AuditActor>,
}

/// Serializable audit record emitted by sinks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditRecord {
    /// Request id.
    pub request_id: String,
    /// Optional session id.
    pub session_id: Option<String>,
    /// Route name/path.
    pub route: String,
    /// Per-request monotonic sequence number.
    pub seq: u64,
    /// Opaque actor key copied without hashing or joining network metadata.
    pub actor_key: Option<String>,
    /// The Falcon host of the request's environment (left out when unknown).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub falcon_host: Option<String>,
    /// Hashed actor IP.
    pub actor_ip: Option<String>,
    /// Hashed actor user agent.
    pub actor_user_agent: Option<String>,
    /// Event payload.
    pub event: AuditEvent,
}

impl AuditRecord {
    /// Build an audit record from request context and event payload.
    pub fn from_event(ctx: &AuditCtx, seq: u64, event: AuditEvent) -> Self {
        Self {
            request_id: ctx.request_id.clone(),
            session_id: ctx.session_id.clone(),
            route: ctx.route.clone(),
            seq,
            actor_key: ctx.actor_key.clone(),
            falcon_host: ctx.falcon_host.clone(),
            actor_ip: ctx
                .actor
                .as_ref()
                .and_then(|actor| actor.ip.as_ref())
                .map(|value| hash_identifier(value)),
            actor_user_agent: ctx
                .actor
                .as_ref()
                .and_then(|actor| actor.user_agent.as_ref())
                .map(|value| hash_identifier(value)),
            event,
        }
    }
}

/// Audit sink contract.
#[async_trait]
pub trait AuditSink: Send + Sync {
    /// Write one audit event.
    async fn write(&self, ctx: &AuditCtx, seq: u64, event: AuditEvent) -> RuntimeResult<()>;
}

/// No-op audit sink for disabled or placeholder wiring.
#[derive(Debug, Default)]
pub struct NoopAuditSink;

#[async_trait]
impl AuditSink for NoopAuditSink {
    async fn write(&self, _ctx: &AuditCtx, _seq: u64, _event: AuditEvent) -> RuntimeResult<()> {
        Ok(())
    }
}

/// Audit sink that emits each record as a structured [`mod@tracing`] event
/// (`audit.*`, INFO level, decomposed into `key=value` fields) rather than a JSON
/// blob on stdout — so the audit trail flows through the same tracing stack
/// (stderr) as every other operational log, honouring the stream-split logging
/// convention. The per-request context (`request_id`, `route`, `seq`,
/// `session_id`) rides on every event for correlation; hashes stay hashed.
#[derive(Debug, Default)]
pub struct TracingAuditSink;

#[async_trait]
impl AuditSink for TracingAuditSink {
    async fn write(&self, ctx: &AuditCtx, seq: u64, event: AuditEvent) -> RuntimeResult<()> {
        let request_id = ctx.request_id.as_str();
        let route = ctx.route.as_str();
        let session_id = ctx.session_id.as_deref().unwrap_or("-");
        let actor_key = ctx.actor_key.as_deref().unwrap_or("-");
        let falcon_host = ctx.falcon_host.as_deref().unwrap_or("-");
        match event {
            AuditEvent::RequestReceived {
                input_hash,
                input_chars,
                option_id,
            } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                input_hash = %input_hash,
                input_chars,
                option_id = option_id.as_deref().unwrap_or("-"),
                "audit.request_received"
            ),
            AuditEvent::InputNormalized {
                intent,
                confidence,
                intent_source,
                warnings,
            } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                intent = %intent,
                confidence = confidence as f64,
                intent_source = intent_source.as_deref().unwrap_or("-"),
                warnings = warnings.len(),
                "audit.input_normalized"
            ),
            AuditEvent::InputRejected { code, reason } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                code = %code,
                reason = %reason,
                "audit.input_rejected"
            ),
            AuditEvent::Refused { reason } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                reason = %reason,
                "audit.refused"
            ),
            AuditEvent::MemoryContext {
                used_turn_count,
                dropped_turn_count,
                dropped_reason,
            } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                used_turn_count,
                dropped_turn_count,
                dropped_reason = dropped_reason.as_deref().unwrap_or("-"),
                "audit.memory_context"
            ),
            AuditEvent::ToolCalled { tool, args_hash } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                tool = %tool,
                args_hash = %args_hash,
                "audit.tool_called"
            ),
            AuditEvent::ToolResult { tool, bytes, ok } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                tool = %tool,
                bytes,
                ok,
                "audit.tool_result"
            ),
            AuditEvent::AnswerCleared => {
                info!(
                    request_id,
                    route, seq, session_id, actor_key, "audit.answer_cleared"
                )
            }
            AuditEvent::ResponseCompleted {
                response_hash,
                response_chars,
                duration_ms,
                status,
            } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                falcon_host,
                response_hash = %response_hash,
                response_chars,
                duration_ms,
                status = %status,
                "audit.response_completed"
            ),
            AuditEvent::ResponseFailed {
                error_code,
                duration_ms,
            } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                falcon_host,
                error_code = error_code.as_str(),
                duration_ms,
                "audit.response_failed"
            ),
            AuditEvent::RateLimitRejected {
                layer,
                decision,
                retry_after_secs,
                policy_version,
            } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                layer = %layer,
                decision = %decision,
                retry_after_secs,
                policy_version = %policy_version,
                "audit.rate_limit_rejected"
            ),
            AuditEvent::PermissionDegraded { omitted_topics } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                omitted_topics = omitted_topics.len(),
                "audit.permission_degraded"
            ),
            AuditEvent::IdentityRefused { kind, falcon_host } => info!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                kind = %kind,
                falcon_host = falcon_host.as_deref().unwrap_or("-"),
                "audit.identity_refused"
            ),
            AuditEvent::IdentityAlarm { kind, falcon_host } => tracing::error!(
                request_id,
                route,
                seq,
                session_id,
                actor_key,
                kind = %kind,
                falcon_host = falcon_host.as_deref().unwrap_or("-"),
                "audit.identity_alarm"
            ),
        }
        Ok(())
    }
}

/// Request-scoped audit writer that assigns monotonic sequence numbers and
/// applies the configured failure policy.
pub struct AuditWriter {
    sink: Arc<dyn AuditSink>,
    policy: AuditFailurePolicy,
    seq: AtomicU64,
}

impl AuditWriter {
    /// Create a writer for one request.
    pub fn new(sink: Arc<dyn AuditSink>, policy: AuditFailurePolicy) -> Self {
        Self {
            sink,
            policy,
            seq: AtomicU64::new(0),
        }
    }

    /// Write an event using the next sequence number.
    pub async fn write(&self, ctx: &AuditCtx, event: AuditEvent) -> RuntimeResult<()> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        match self.sink.write(ctx, seq, event).await {
            Ok(()) => Ok(()),
            Err(err) if self.policy == AuditFailurePolicy::FailOpen => {
                error!(error = %err, "runtime audit write failed; continuing because fail-open");
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
}

/// Stable SHA-256 hex hash helper for redacted identifiers.
pub fn hash_identifier(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

/// Redact known secret patterns from audit-safe strings.
pub fn redact_secrets(input: &str) -> String {
    let redacted = match regex::Regex::new(r"(?i)bearer\s+[A-Za-z0-9._~+/=-]+") {
        Ok(bearer) => bearer.replace_all(input, "Bearer [REDACTED]").into_owned(),
        Err(_) => input.to_string(),
    };
    match regex::Regex::new(r"(?i)\b(GLOBAL_TOKEN|OPENROUTER_API_KEY|api[_-]?key)\s*=\s*\S+") {
        Ok(env_secret) => env_secret
            .replace_all(&redacted, "$1=[REDACTED]")
            .into_owned(),
        Err(_) => redacted,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::Mutex;

    use super::*;
    use crate::runtime::error::RuntimeError;

    #[derive(Debug, Default)]
    struct CapturingSink {
        records: Mutex<Vec<AuditRecord>>,
    }

    #[async_trait]
    impl AuditSink for CapturingSink {
        async fn write(&self, ctx: &AuditCtx, seq: u64, event: AuditEvent) -> RuntimeResult<()> {
            self.records
                .lock()
                .await
                .push(AuditRecord::from_event(ctx, seq, event));
            Ok(())
        }
    }

    /// The tracing sink logs a failure's `error_code` as the stable code's wire string — not its
    /// `Debug` name, not a sentence.
    #[tokio::test]
    async fn the_tracing_sink_logs_error_code_as_the_code_string() {
        crate::test_support::install_tracing_capture();
        let request_id = format!("req-{}", uuid::Uuid::new_v4().simple());
        let ctx = AuditCtx {
            request_id: request_id.clone(),
            session_id: None,
            route: "/agent/stream".into(),
            actor_key: None,
            falcon_host: None,
            actor: None,
        };
        TracingAuditSink
            .write(
                &ctx,
                1,
                AuditEvent::ResponseFailed {
                    error_code: StableCode::UpstreamError,
                    duration_ms: 7,
                },
            )
            .await
            .expect("the tracing sink never fails");
        let log = crate::mcp_error_taint::captured_log();
        let line = log
            .lines()
            .find(|line| line.contains(&request_id))
            .unwrap_or_else(|| panic!("no audit line for {request_id}"));
        assert!(line.contains("audit.response_failed"), "{line}");
        assert!(line.contains(r#"error_code="upstream.error""#), "{line}");
    }

    #[derive(Debug, Default)]
    struct FailingSink;

    #[async_trait]
    impl AuditSink for FailingSink {
        async fn write(&self, _ctx: &AuditCtx, _seq: u64, _event: AuditEvent) -> RuntimeResult<()> {
            Err(RuntimeError::AuditSink("disk full".into()))
        }
    }

    fn ctx() -> AuditCtx {
        AuditCtx {
            request_id: "req-1".into(),
            session_id: Some("session-1".into()),
            route: "/agent".into(),
            actor_key: Some("v1:opaque-actor".into()),
            falcon_host: None,
            actor: Some(AuditActor {
                ip: Some("203.0.113.9".into()),
                user_agent: Some("Bearer secret-user-agent".into()),
            }),
        }
    }

    #[test]
    fn audit_record_carries_actor_key_as_an_independent_opaque_field() {
        let record = AuditRecord::from_event(
            &ctx(),
            1,
            AuditEvent::PermissionDegraded {
                omitted_topics: vec!["member".into()],
            },
        );

        assert_eq!(record.actor_key.as_deref(), Some("v1:opaque-actor"));
        let serialized = serde_json::to_string(&record).expect("audit record should serialize");
        assert!(serialized.contains("v1:opaque-actor"));
        assert!(!serialized.contains("203.0.113.9"));
        assert!(!serialized.contains("Bearer secret-user-agent"));
    }

    #[tokio::test]
    async fn audit_writer_assigns_monotonic_seq_and_redacts_actor() {
        let sink = Arc::new(CapturingSink::default());
        let writer = AuditWriter::new(sink.clone(), AuditFailurePolicy::FailClosed);

        writer
            .write(
                &ctx(),
                AuditEvent::RequestReceived {
                    input_hash: hash_identifier("prompt"),
                    input_chars: 6,
                    option_id: None,
                },
            )
            .await
            .expect("audit should write");
        writer
            .write(
                &ctx(),
                AuditEvent::ResponseCompleted {
                    response_hash: hash_identifier("answer"),
                    response_chars: 6,
                    duration_ms: 10,
                    status: "completed".into(),
                },
            )
            .await
            .expect("audit should write");

        let records = sink.records.lock().await;
        assert_eq!(records[0].seq, 1);
        assert_eq!(records[1].seq, 2);
        assert_eq!(records[0].request_id, "req-1");
        assert_eq!(
            records[0].actor_ip.as_deref(),
            Some(hash_identifier("203.0.113.9").as_str())
        );
        assert_eq!(
            records[0].actor_user_agent.as_deref(),
            Some(hash_identifier("Bearer secret-user-agent").as_str())
        );
    }

    #[tokio::test]
    async fn audit_failure_policy_fail_open_continues() {
        let writer = AuditWriter::new(Arc::new(FailingSink), AuditFailurePolicy::FailOpen);

        let result = writer.write(&ctx(), AuditEvent::AnswerCleared).await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn audit_failure_policy_fail_closed_returns_error() {
        let writer = AuditWriter::new(Arc::new(FailingSink), AuditFailurePolicy::FailClosed);

        let result = writer.write(&ctx(), AuditEvent::AnswerCleared).await;

        assert!(matches!(result, Err(RuntimeError::AuditSink(_))));
    }

    #[test]
    fn redact_secrets_masks_known_tokens() {
        let input = "Bearer abc OPENROUTER_API_KEY=sk-live GLOBAL_TOKEN=secret api_key=test";

        let redacted = redact_secrets(input);

        assert!(!redacted.contains("sk-live"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("abc"));
        assert!(redacted.contains("[REDACTED]"));
    }
}
