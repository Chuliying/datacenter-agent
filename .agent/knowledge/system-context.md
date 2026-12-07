# datacenter-agent — System Context

> This file is an agent-facing orientation layer, not an independent architecture source.  
> **Canonical documentation**：[`docs/reference/index.md`](../../docs/reference/index.md)  
> **Target product + build status**：[`docs/reference/prd.md`](../../docs/reference/prd.md)  
> **Current implementation contract**：[`docs/reference/spec/spec.md`](../../docs/reference/spec/spec.md)  
> **Current test evidence/gaps**：[`docs/reference/tests/qa-plan.md`](../../docs/reference/tests/qa-plan.md)

## Project

`datacenter-agent` is a Rust HTTP analytics API. It connects to one or more MCP servers (declared under `[mcp.servers.<name>]`, tools named `<server>__<tool>`) with rmcp and runs sub-agent pipelines over an OpenRouter/OpenAI-compatible LLM to answer natural-language questions.

## Current architecture

```text
main / AppState
  ├─ boot::start_mcp: static grant check → MCP topology → McpFleet (one supervisor per
  │    server; degraded start); AppState holds the tool-catalog snapshot receiver
  ├─ LLM defaults + immutable PromptBank
  ├─ bearer token + greeting cache
  └─ optional AppRuntime (built only when runtime routing is active)

axum Router
  ├─ all seven routes require bearer; standard family fails 418, /v1 family fails 401
  ├─ trace + very-permissive CORS + compression
  ├─ 120s handler-future timeout + security headers + 64KiB body limit
  ├─ identity layer on the prompt routes: X-Falcon-Authorization -> Falcon permissions ->
  │    actor_key; unconditional (no flag). Global burst limiter is boot-mandatory when it is on.
  │    Inner per-actor limiter keyed by actor_key sits after identity.
  ├─ /health, /ready, /greeting
  ├─ /agent/stream (SSE) — runtime-routed
  │    ├─ plan_stream_turn prelude (audit/guardrails/intent/answer-policy/memory),
  │    │    then authz::decide (permission, then tool availability → 503
  │    │    upstream.source_unavailable), then the handler drives the sub-agent pipeline
  │    └─ requires runtime; 503 when RUNTIME_ENABLED=false
  ├─ /ss-chat/stream (SSE) — 星星電力 (SS) front door, same pipeline over ss_* tools, intent
  │    filtering off; shares the identity layer + per-actor limiter with /agent/stream
  ├─ /ss-report (SSE) — SS HTML report pipeline, same gates as /ss-chat/stream
  └─ /v1/chat/completions (buffered, OpenAI-compatible) — also runtime-routed
       └─ maps OpenAI messages onto AgentRequest, single-turn (prior turns discarded, no
            fold) under the identity layer, then drives the same pipeline
```

The runtime is partial, not a completed config-only platform. Current wiring and maturity are maintained in the [reference root](../../docs/reference/index.md#8-runtime-成熟度總覽).

## Stack

| Area | Current dependency |
|---|---|
| Language | Rust 2021 |
| HTTP / async | axum 0.8.9 / tokio 1.52.3 |
| MCP | rmcp 3.12.1 HTTP client |
| LLM | async-openai 0.40.3 / OpenRouter |
| HTTP client | reqwest 0.13.4 |
| Middleware | tower / tower-http: trace, CORS, compression, timeout, headers, body limit; an **identity layer** (Falcon token → permissions → actor_key) on the prompt routes; a **two-layer `governor` limiter** (global + per-actor), boot-mandatory when the identity layer is on |
| Config | TOML + dotenvy |
| Logging | tracing / tracing-subscriber |

## Important current facts

- All seven routes (`/health`, `/ready`, `/greeting`, `/agent/stream`, `/ss-chat/stream`, `/ss-report`, `/v1/chat/completions`) require a bearer token; no path exemption. The standard family uses `require_bearer` (418 on failure); `/v1/chat/completions` uses `require_bearer_openai` (401 + OpenAI error envelope). The `/insight` and `/report` families were retired in 0.4.0.
- Every prompt entrypoint runs the `plan_stream_turn` prelude, then the authorization decision, then drives the sub-agent pipeline itself. There is no un-guardrailed prompt entrypoint; the legacy `llm_connector` loop and `run_agent_turn` are deleted.
- The only prompt cap is the runtime's 4000 chars.
- Prompt validation runs before the SSE response is created, so structural errors are a real HTTP status.
- Client-facing errors carry only a stable code, a fixed sentence and an error ref (`src/fault.rs`); `scripts/check-error-format.sh` is the CI backstop for error formatting.
- `InputPipeline` hard-codes normalize→injection→intent→slots and does not dispatch `input_stages`.
- `InjectionDetector` runs on requests and memory context; injection refusals are not persisted.
- Rule answer thresholds come from the runtime confidence config.
- Runtime SSE uses a bounded, lossy (`try_send`) channel and has no explicit disconnect cancellation.
- Memory production scope has `actor_id=None`; audit redaction helper is not applied by stdout sink.
- Eval exits nonzero when a report contains failures.

Do not copy these facts into new planning documents. Link the canonical pages, and update those pages when code changes.

## Environment names

See [`.env.example`](../../.env.example) and `src/appstate.rs`/`src/main.rs` for defaults. Relevant names include `OPENROUTER_*`, `GLOBAL_TOKEN`, each declared server's `*_MCP_URL` / `*_MCP_TOKEN` (the shipped config declares `DATACENTER_MCP_URL`; rules in `docs/reference/modules/mcp-client.md`), `RUNTIME_ENABLED`, `HOST`, `PORT`, and `RUST_LOG`. Never record secret values in documentation or logs.

## Development boundaries

Read [`.agent/guardrails.md`](../guardrails.md) and [`.agent/project-manifest.md`](../project-manifest.md). Future code work must be derived from the [plan-sync implementation](../artifacts/plan/2026-06-29-runtime-correctness/implementation.md), not inferred from historical migration docs.
