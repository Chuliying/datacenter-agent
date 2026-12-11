# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- **MCP tool-call failures no longer leak the MCP URL or the internal error chain.** When a
  `tools/call` failed (server gone, HTTP 500/401, lost session, unusable body), the full
  `anyhow` chain — the MCP URL with its path and query string, plus rmcp / reqwest type paths —
  went into the tool message sent to the model, into the HTTP error response / SSE error frame,
  and into the audit record. `McpHandle::call_tool_text` now returns a `ToolCallError` that has no
  `Display`, no `std::error::Error` and no `anyhow` conversion; it carries only a closed failure
  kind, an error ref and (for JSON-RPC errors only) the upstream message — `scheme://…` URLs
  redacted, the characters listed in `docs/reference/modules/mcp-client.md` (C0/C1 controls,
  U+061C, U+200B–U+200F, U+2028–U+202E, U+2060–U+2069, U+FEFF, U+E0000–U+E007F; nothing else)
  replaced by spaces, capped at 500 chars. The full chain, URLs redacted and the same characters
  escaped, is logged once in `mcp_client` under the same ref.
- **No internal error text reaches a client or the audit record, whatever failed.** Beyond MCP,
  an LLM failure (the provider's HTTP error body, an undecodable stream frame, a refused
  connection with the provider URL and its query), a pipeline-construction failure (`anyhow`
  chains naming headers and tools), a runtime-prelude or authorization-audit failure (the audit
  sink's error, e.g. a DSN) and a malformed request body (serde's `expected struct
  AgentRequest` and body fragments) used to be sent as text in the HTTP body, the SSE `error`
  frame or the OpenAI error object, and the error text was written into the audit record's
  `error_code`. Every such failure is now sealed (`fault::seal`): logged once — URLs redacted,
  control characters escaped, length capped — under an error ref, and only a stable code, that
  code's fixed sentence and the ref go out. `ResponseFailed.error_code` holds the stable code
  only (`upstream.error`, `upstream.source_unavailable`, `server.internal`,
  `authz.insufficient`).
- **Client-visible change: error text is now a fixed sentence per code plus an error ref.** The
  SSE `error` frame is `{"event":"error","data":"<sentence> (error ref <ref>)","code":"<code>"}`
  and `code` is always present; the OpenAI `message` and the standard envelope's `error` are the
  same sentence plus ref. An MCP failure keeps the ref minted by the MCP client (`mcp-…`); other
  failures get an `err-…` ref. Anything matching on the old message text must match on `code`
  instead. The model still gets the per-kind MCP sentence (`… could not be reached …`).
- **Client-visible change: wiring failures are `500 server.internal`, not `502`.** On
  `/v1/chat/completions` a pipeline-construction failure, an unknown pipeline, a stage handed a
  payload it does not accept, a run that ends without a final result and a pipeline task panic
  were `502 upstream_error`; they are now `500 server_error` / `server.internal`. On the SSE
  routes a construction failure is `500 server.internal` (was `502 upstream.error`). LLM and MCP
  failures stay `502 upstream.error`. A middleware error on the OpenAI sub-router other than the
  request timeout is now `500 server.internal` (was `server.unavailable`); the timeout stays
  `504`.
- **The binary's default log filter turns off async-openai's own logs** (`async_openai=off`):
  it logged a provider's 5xx body raw at WARN and an undecodable body at ERROR, so a provider
  could forge log lines or flood the log. The failure is still logged once, sealed.
- **An `/agent/stream` stage failure whose `error` event the bounded channel dropped is still
  delivered** — the run's own result is now checked after the channel closes — and a
  pipeline-construction failure on the SSE routes is now audited as `ResponseFailed`, like on
  `/v1`. On the SSE routes a pipeline task panic and a run that ends without a final result now
  end the stream with one `error` frame (`server.internal`) and one `ResponseFailed` audit; before,
  a run without a final result ended the stream with neither.
- **Client-visible change: the `503` for `RUNTIME_ENABLED=false` on the SSE routes no longer names
  the route** (`… ; this route requires the runtime`).
- **The `greeting.failed` and `greeting: identity unavailable` log lines go through the log
  sanitiser** (`log_detail`: URLs redacted, control characters escaped, length capped) instead of
  printing the error's `Debug` form raw.
- **The MCP connect log field `url=` is now `endpoint=` and carries the origin only**
  (`scheme://host:port`), not the path or query.
- **The agent recovers when the MCP server restarts.** With rmcp 0.17, the first `404` for the
  agent's session (server restarted or expired the session) made every later tool call fail
  until the agent was restarted. The client now re-runs the handshake once and retries the request
  on the new session; a call that was in flight when the server restarted fails once (it is not
  replayed), and the next one succeeds.
- **A hung MCP call no longer wedges the connection.** With rmcp 0.17, one `tools/call` stalled
  before its response header blocked every later call on the same connection, even after the
  server recovered, and the per-call timeout did not cancel the request. A timed-out call now
  sends `notifications/cancelled`, and the next call succeeds once the server answers again —
  also after more stalled calls than the client's in-flight limit (16). A call stalled before
  its response headers has its connection closed by the client at once; a call whose SSE stream
  is open keeps that connection until its cancellation has been answered (or given up after
  5 s; cancellations are sent one at a time, so with a server that ignores them the streams are
  released one per ≤ 5 s, and the rest when it recovers). Slow but healthy calls against a
  JSON-mode server no longer queue.
- **The binary's default log filter turns off rmcp's own logs** (`rmcp=off`), whose lines printed
  the full MCP URL including its query string. Set `RUST_LOG` to get them back; it replaces the
  whole default. Failed tool calls are still logged by `mcp_client` (URLs redacted).
- **The log line of a failed MCP call no longer carries HTTP-layer text the server wrote**
  (response bodies, headers such as `Content-Type`, `WWW-Authenticate` challenges, a failed
  re-handshake's message): only rmcp error values audited as free of server text are logged as
  they are; every other one is replaced by a fixed description that keeps the HTTP status or
  JSON-RPC code. A JSON-RPC error's `message` and `data` are still logged, with `scheme://` URLs
  redacted, control characters escaped and the length capped.

### Added

- **MCP endpoints per Falcon environment.** A server may declare
  `[mcp.servers.<name>.by_falcon_host]` instead of `url_env`: one endpoint (or `disabled = true`)
  per allowed Falcon host. Hosts with identical resolved endpoints share one MCP fleet (a
  "variant"); a request uses the variant of the Falcon host its identity was verified against and
  never falls back to another environment's. Boot fails when an allowed host has no mapping.
  `/ready` adds `mcp_variants` (the existing `mcp` field stays the default host's variant;
  `strict` requires every variant); greetings are generated per variant; pipeline logs and audit
  records carry `falcon_host` (host only, no scheme). The shipped config maps every environment to
  `DATACENTER_MCP_URL`, so behavior is unchanged until an environment gets its own variable.

- **Per-request Falcon environment selection (`X-Falcon-Api-Base-Url`).** One runtime now serves
  the dev / stage / prod front-ends at once: the BFF names the Falcon that issued the forwarded
  token by sending its own `API_BASE_URL`, and the identity layer verifies the token against that
  host. The value is normalized and must match the boot-time allowlist exactly —
  `[identity].allowed_base_urls` in `config/config.toml` (shipped with
  `https://dev.hdre-eomc.com`, `https://stage.hdre-eomc.com`, `https://hdre-eomc.com`) or the
  `FALCON_API_ALLOWED_BASE_URLS` env override — otherwise `401 identity.falcon_host_unknown` is
  returned **before** the token goes anywhere — an `IdentityAlarm` for a well-formed but unlisted
  host (`host_unknown`), an ordinary `IdentityRefused` for a malformed, non-ASCII or duplicated
  header (`host_malformed`). Requests without the header keep using the default host, so consumers that
  predate the header are unaffected. `/greeting` uses the same table and falls back to the
  neutral greeting on an unlisted host. One `FalconPermissionsClient` (and cache) is built per
  host; boot logs the allowlist. Audit `identity_refused` / `identity_alarm` events carry a
  `falcon_host` field.
- **CI ratchet against error formatting outside the sanitiser** (`scripts/check-error-format.sh`,
  job `error-format-ratchet` in `.github/workflows/runtime.yml`). In the non-test code of
  `src/server/`, `src/agent/` and the MCP / fault modules, a format placeholder with `#`
  (`{e:#}`), a `?` placeholder of an error-named value (`{err:?}`) or tracing's `?err` shorthand
  fails the job unless it is an argument of `seal()`, `log_detail()` or `log_field()`. The
  allow-list is empty. It is a name-based backstop, not a proof (`%e` is not covered).

- **`[mcp].retry_backoff_max_ms` (default `30000`) and `[mcp].refresh_interval_ms` (default
  `300000`)**: the cap on the wait between connect attempts to an unavailable MCP server, and how
  often a ready server's tool list is re-read.
- **`[mcp].tool_call_timeout_ms` (default `60000`).** One `tools/call` (fails as a timeout
  instead of hanging the request) and the whole `tools/list` (all pages) are given up after it —
  a slow but healthy listing too. It is also the start deadline: boot waits that long for every
  server's handshake and first listing. A handshake itself is never given up: only the wait ends,
  the attempt runs on and a late answer is adopted (the server becomes ready then); a server that
  holds a handshake open with keep-alives holds that one attempt open and stays unavailable until
  it ends it. MCP shutdown closes each session bounded by it, after waiting for a close already in
  flight (a session given up after a failed probe, bounded the same way), so shutdown can take up
  to about twice the timeout. It bounds one call, not a turn: with the upstream hung, a report
  stage fails after at most (granted data tools + 1) × the timeout.
- **Time bounds on MCP startup and the MCP HTTP client.** A handshake or `tools/list` the server
  never answers used to hang startup for ever (also against the real server, which keeps every
  request stream alive with keep-alives). Startup now waits for them at most the call timeout,
  and a `tools/list` is given up after it; a handshake is not — it runs on and a late answer is
  adopted (see `[mcp].tool_call_timeout_ms` above). The HTTP client is now built by the agent
  instead of rmcp (rmcp's had no time bound): read timeout =
  the call timeout + 5 s (from sending a request to its response headers, connect included, then
  each wait for more body bytes), no connect or total timeout. The read timeout matters only
  where no call timeout applies: a notification stream on which the server sends nothing, or
  whose reconnect is stuck in a connect, is cut and reopened at each read timeout. rmcp's
  settings (no idle pooled connections; only same-origin `307`/`308` redirects followed, at most
  10) are kept, and the redirect policy is pinned by tests.
- **MCP failure kinds `SessionLost`, `Unauthorized` and `ServerStatus { status }`.** A session the
  server lost and the client could not re-establish, a `401`/`403` with an authentication
  challenge, and an HTTP `429`/`5xx` are now told apart (each with its own fixed sentence; the
  status code is the only server detail carried). Before, they were all "unusable response", and
  a `500` with a JSON body or a malformed JSON body waited for the call timeout; both now fail at
  once. The `Unauthorized` sentence tells the model that calling the tool again will not help and
  the data is unavailable, so it must not estimate the missing figures. A call cut by a server
  restart fails as `SessionLost` against the real server (after its 3 s `retry`).

### Changed

- **`actor_key` is now host-qualified (`v2:`).** The HMAC message includes the normalized Falcon
  base URL, so the same `user_id` on two Falcon environments derives two different keys and never
  shares session memory or a per-actor rate-limit bucket. `v1:` keys are no longer produced; a
  persistent memory store keyed by `v1:` keys (the shipped config uses the in-memory backend)
  starts fresh after this upgrade.
- **Boot no longer waits for every MCP server** (breaking for deploy checks). Static config errors
  still abort boot. At the deadline (`[mcp].tool_call_timeout_ms`) serving starts with the servers
  that are ready; the others are `unavailable` and retried in the background (exponential backoff
  from `min(500 ms, retry_backoff_max_ms)` up to `[mcp].retry_backoff_max_ms`, one attempt per server at a time). A ready
  server's tool list is re-read on `notifications/tools/list_changed`, after a call fails on its
  connection or session (concurrent failures trigger one re-read), and every
  `[mcp].refresh_interval_ms`. A re-read starts at least `min(500 ms, retry_backoff_max_ms)`
  after the previous listing ended. A failed re-read
  makes it unavailable and it is retried with the same backoff (reset only after a session stayed
  ready for `[mcp].retry_backoff_max_ms`, excluding time spent closing). A
  granted tool no server advertises no longer fails boot; it is logged (`granted MCP tool
  unavailable`, server and tool). The `eval` binary still requires every server at start.
- **MCP tool listings over 1,024 entries are rejected.** The count includes invalid or
  duplicate entries and covers all pages of one server listing. The supervisor treats an
  oversized listing as unavailable and retries normally. For an accepted listing, admission logs
  at most eight individual name rejections and one summary.
- **New stable code `upstream.source_unavailable` (HTTP 503).** Authorization now has three
  outcomes, in order: no permission → `authz.insufficient` (unchanged); permitted but a tool the
  request needs is on an unavailable server or not advertised → `503 upstream.source_unavailable`,
  before any LLM or MCP call, audited as `ResponseFailed { error_code: "upstream.source_unavailable" }`;
  else the request runs. On `/agent/stream`, `/ss-chat/stream`, `/ss-report` it is the JSON
  envelope `{"error":"A data source this request needs is temporarily unavailable. (error ref
  err-…)","code":"upstream.source_unavailable"}` (no stream is opened); on `/v1/chat/completions`
  the OpenAI error object with `"type":"server_error"` and the same `code`. The missing tool and
  server are logged under the ref, never sent.
- **`/ready` reports each MCP server, and has a strict mode.** The body gains `strict` and `mcp`:
  `[{"name","state":"ready"|"unavailable","missing_tools":[…]}]` (config names only). `200` when
  the LLM settings are complete and at least one server is ready; with `?strict=true`, `503` while
  any server is unavailable or any granted tool is missing. A malformed `strict` is `400`.
- **MCP servers are declared in the config: `[mcp.servers.<name>]`** with `url_env` (a variable
  ending in `_MCP_URL`) and an optional `token_env` (ending in `_MCP_TOKEN`, sent as
  `Authorization: Bearer …` to that server only). The shipped config declares `datacenter` on
  `DATACENTER_MCP_URL`, so existing environments keep working. Boot now fails, naming only the
  variable or server at fault, when a declared variable is unset or blank, or when a non-blank
  `*_MCP_URL` / `*_MCP_TOKEN` variable is set that no declaration uses. Every declared server is
  connected and listed concurrently under one deadline (`[mcp].tool_call_timeout_ms`). The startup
  banner and boot errors name servers, never URLs. A URL with a `user:password@` part is rejected.
- **Tool names are `<server>__<tool>` everywhere inside the agent** (breaking for config and
  clients). Grants, prompts, artifact keys, logs, the audit record and the SSE `tool_call` frame
  use the prefixed name (`datacenter__bill_revenue`); only the request to the MCP server carries
  the server's own name. Every grant must be written with the prefix: there is **no wildcard**
  (`"*"` or `"<server>__*"` fails boot) and **no default grant** — `[insight.grants]`,
  `[report.grants]`, `[ss_chat.grants]` and `[ss_report.grants]` are all required. Boot fails when
  a grant names an undeclared server (a granted tool the server does not advertise is logged, not
  fatal — see below). A listed tool whose
  prefixed name is over 64 characters or has a character outside `[A-Za-z0-9_-]` is left out
  (logged).
- **Prompt change: MCP server conventions are per stage and attributed to their server.** The
  heading `# MCP server conventions (apply to all tools)` followed by every server's instructions
  is replaced by `# MCP server conventions` followed, for each server holding at least one tool of
  that stage (server-name order), by `## Server \`<name>\``, one line saying the text comes from
  that server, that its tools carry the `<name>__` prefix while the text names them without it,
  and which of its tools the stage holds, then a blank line and the server's instructions
  unchanged. A one-server deployment gets the same heading. A stage holding no tool of a server
  is not shown that server's instructions (the fetcher with an empty grant now gets none); a
  charter granted an MCP tool gets that server's block. Insight and SS chat charters receive
  `emit_chart` when configured, plus only MCP tools in that turn's effective data grant.
  Reports never check the insight charter grant.
- **Boot fails when `[ss_report.grants].fetcher` is empty**, as it already did for
  `[ss_chat.grants].fetcher` (an empty grant built a report with no data tools).
- **An MCP bearer token (`token_env`) must be printable ASCII other than `"` and `\`**: no space,
  tab, control or non-ASCII character (`id|secret`, `a:b`, JWTs and base64 with `+/=` are
  accepted). Anything else fails boot as before with `InvalidToken`, naming only the variable and
  server.
- **Prompt change: the `emit_ss_report` parameter schema names the data tools by their prefixed
  names** (`datacenter__ss_sunshine_hours`, …; 13 mentions), matching the composer prompt and the
  material keys.
- The "registered as MCP client" log line escapes and quotes the server's self-reported name and
  version.
- Live eval (`eval --response` without `--replay`) scores refusals and fallbacks from the SSE
  frame structure instead of the answer text, fails a case on any refusal it does not expect, and
  fails a turn that ends without a `done` or `error` frame.

- **`McpClient::connect_http` and `McpHandle::list_openrouter_tools` are gone from the public
  API**: every caller boots through `boot::start_mcp` (the eval CLI through
  `boot::start_mcp_all_ready`) and reads tools from the `ToolCatalog`.
  `McpHandle::list_tools_unbounded` returns a typed `ListToolsError` (no `anyhow`).
- **rmcp 0.17 → 3.12 (client only).** The datacenter-mcp server stays on rmcp 0.17; the client
  connects with `ClientLifecycleMode::Auto` — it probes `server/discover` and falls back to the
  `initialize` handshake (protocol `2025-11-25`) when the server is older. The `Cargo.toml`
  comment claiming client and server versions must match is gone (measured against the real
  server, `examples/mcp_loopback_restart.rs`). `Cargo.lock` (against the previous release):
  new crates `const-oid` 0.10.3, `hybrid-array` 0.4.15, `jiff` 1.1.0, `jiff-core` 1.1.0,
  `jiff-static` 1.1.0, `portable-atomic-util` 0.2.8, `unicode-general-category` 1.1.0; a second
  version next to the one already in the tree for `base64` 0.23.1 (0.22.1), `block-buffer` 0.12.1
  (0.10.4), `cpufeatures` 0.3.1 (0.2.17), `crypto-common` 0.2.2 (0.1.7), `digest` 0.11.3
  (0.10.7), `sha2` 0.11.3 (0.10.9) and `syn` 3.0.10 (2.0.118); upgraded in place `rmcp` 0.17.0 →
  3.12.1, `sse-stream` 0.2.3 → 0.2.6, `rustversion` 1.0.22 → 1.0.23, `bumpalo` 3.20.3 → 3.20.4,
  `js-sys`/`web-sys` 0.3.103 → 0.3.107, `wasm-bindgen` (and `-macro`, `-macro-support`,
  `-shared`) 0.2.126 → 0.2.130, `wasm-bindgen-futures` 0.4.76 → 0.4.80. `reqwest` and `hyper` are
  unchanged (one version each).
- **`eval --response --live` runs the production pipeline.** Each case now goes through the
  `/agent/stream` turn — runtime prelude, authorization narrowing, sub-agent pipeline — as a
  synthetic operator holding the three `starcharger` topic permission codes, instead of the legacy
  single-loop tool caller. A failed turn (LLM or MCP error) fails its case with a `regression:`
  line carrying only the stable code and the error ref, and the run goes on; the detail is logged,
  sanitised, to stderr under that ref (the server's default log filter; `RUST_LOG` overrides).
  It used to abort the whole run and print the raw error. Live mode prints one `stages:` line per
  case, and `tokens` is now the sum of the pipeline's LLM usage, not a word count of the answer.

### Removed

- **The legacy tool-calling loop**: `llm_connector` (`agent_stream`, `generate`, `LlmEvent`),
  `model::GenerationConfig`, `AppState::generation_config`, `PromptBank::agent_system`, and the
  runtime turn's unused streaming half — `run_agent_turn`, `AgentPort`, `LlmAgentPort`,
  `TurnEvent`, `AgentTurnOutcome`, `schema::AgentTurnFrame` and the `agent` / `emit` fields of
  `AgentTurnDeps`. Production never ran any of it; `plan_stream_turn` is unchanged.
  `config/prompt_guide/agent_system.md` and its `[prompts.agent_system]` entry stay (no code reads
  them any more).

## [0.6.1] - 2026-09-15

### Fixed

- **Intent lexicon: 客單價 / 折扣率 / 用戶 questions no longer fall off-scope.** `intents.toml` only knew
  `營收 / 收入 / 賺多少` for revenue, so 「8 月的平均客單價與折扣率是多少？」 scored zero keywords and
  hit the rule-layer refusal (observed 2026-09-14: 4 of 30 acceptance questions refused this way).
  `revenue` gains 客單價 / 帳單 / 單價 / 折扣 / 折扣率, `charging` gains 充電次數 / 充電時數 / 使用率,
  `member` gains 用戶 / 充電用戶 / 新用戶.
- **`site-build` intent now requires `business_metrics` instead of nothing.** With an empty
  required-tool row the authz gate (`boot ∩ permission ∩ intent`) was always empty, so every
  站點建置 question — even from an admin — answered `authz.insufficient`, while `/greeting`
  advertised `site-build` as a capability to everyone (a tool-free intent "survived" the
  intersection). `business_metrics` carries the station / pile build-out series, so the intent
  now works for any role holding the opperf permission, and a page-only role is offered no topic
  it would then be refused. Marked CONFIRM? in `config.toml` for the domain owner.
- **Prompts: growth-rate labels and member counts.** `analyst` / `report_composer` /
  `greeting_analyst` gain a second figure-semantics section: `wow_growth` on monthly data is MoM
  (never 「WoW」 / 「YoY」), and the three member counts (cumulative, new, unique charging members)
  must not be conflated — a July report had printed 27,436 member-type orders as 活躍會員 while the
  August report used the 9,568 unique count.

## [0.6.0] - 2026-09-14

### Fixed

- **streaming LLM: an empty, finish-less stream is now a stage failure, not a blank answer.**
  `StreamingOpenAiLlm::chat` returned `LlmResponse::Message("")` when the provider closed the
  stream with no content, no tool call and no `finish_reason` (how an upstream failure looks when
  the gateway keeps the HTTP 200 — keep-alive comments then close, a provider error never turned
  into a choice, an aborted relay). Every stage then "succeeded" on the blank and the browser got
  `token ""` + `done`; observed on dev 2026-09-14 as 0/10 data questions answered while all stage
  dots were green. `ensure_stream_completed` now rejects that shape with
  `AgentError::Capability("chat stream ended without a completion …")`, so the stage closes with
  `failure` and an `error` frame the UI can act on. A finish-less turn that did stream content or
  a tool call still passes (partial relay); an explicit `stop` on an empty turn is left alone.
- **Prompts no longer let the model present cumulative build-out counts as the size of the
  running network.** The greeting, insight analyst and report composer prompts now spell out the
  `business_metrics` field semantics: only `total_running_stations` may be described as
  「充電網絡」/「全網站點」; `total_stations` (all-time created, `status IN (0, 1)`) and
  `total_piles` must be worded as 「累計建置」. Found in the 2026-09-11 acceptance cross-check:
  the greeting said 「充電網絡已擴展至 269 座站點」 while the dashboard's running count was
  212 (950 vs 720 piles). Prompt-only change; needs a live greeting regeneration to confirm.
- **Greeting scope tests now use the colon-form permission codes.** `0.5.1` changed the
  `[authz.permission_tools]` keys to Falcon's actual colon form
  (`hdrenewables:elecsvc:starcharger:opperf`); the greeting scope / capabilities tests rebuilt onto
  `main` still carried the slash form, so their permission lookups silently missed and the tests no
  longer exercised the gate they were written for.
- **`config.rs`'s module doc example compiles again.** It used `?` inside a non-`Result` function,
  so `cargo test --doc -- --ignored` failed to build it; the example is now wrapped in a hidden
  `fn main() -> anyhow::Result<()>`.
### Changed
- **`/greeting` is scoped by Falcon permissions when `X-Falcon-Authorization` is sent.** The
  pre-generated welcome line quotes revenue, member and station figures; a role whose permissions
  do not unlock every greeting-fetcher tool (`[insight.grants].fetcher`) — e.g. a page-only
  `engproj` role — now receives a neutral, figure-free greeting instead, with `"scope": "neutral"`
  in the response (`"full"` otherwise). Callers that send no header keep the legacy global
  greeting. Found during the 2026-09-11 acceptance walk-through: a restricted account was refused
  `revenue` data on its first question but had already been told the month's revenue by the
  greeting. Decision helper `authz::greeting_scope_allows`; falcon-client forwards the user's
  access token on its greeting route from the same change set. The response also carries
  `capabilities` — the intents the caller can actually run (`authz::greeting_capabilities`) plus
  `ss-chat` when held — so the client can hide topics that would only be refused.
- **Report template no longer renders missing data as `0`.** When a report's periods carry no
  member (`newMembers` / `totalMembers` / `activeMembers`), infrastructure (`stations` /
  `chargers`) or charge (`kwh` / `sessions`) figures at all — the composer received no material
  for them — the KPI card shows `—` with `本期資料未提供` and the corresponding chart frame shows
  a text note instead of a flat zero line. Previously `累積會員數 0 人` and `0 站 / 0 樁` read as
  real figures next to a narrative that said the data was not provided.
  - `examples/render_report.rs` is now `examples/render_report_st.rs` (its output files are
  `report-st-N.*`), pairing with the new `render_report_ss`.
- `Renderer` takes the artifact key it injects, so both report pipelines share one pure-logic
  terminal stage. The distinct keys (`report.data` / `ss_report.data`) are the isolation guarantee:
  the two payload schemas are incompatible, so a mis-wired pipeline fails as a missing artifact
  rather than handing one template the other's data.

### Added
- **`POST /ss-report` — the 星星電力 HTML report agent.** The SS counterpart to `/agent/stream`'s
  report branch: the same four-stage `fetcher → analyst → composer → renderer` pipeline, over the
  six `ss_*` investor-platform tools, terminating in a `falcon-report` HTML block. It carries the
  identical identity layer, Falcon permission gate (`[authz].ss_chat_permissions`), rate limiters
  and answer-policy override as `/ss-chat/stream` — both routes reach the same data — and shares its
  memory-replay family, so multi-turn context crosses between the two. New `[ss_report]` config
  section (template + its own `[ss_report.grants]` ceiling, separate from `[ss_chat.grants]` so a
  report can widen without widening chat).
- **A section-shaped report protocol** (`agent::ss_report`) and its template
  (`config/report_template/ss_report.html`, eight charts, sharing the starcharger design tokens
  verbatim). Deliberately *not* a generalization of `ReportData`: four of the six SS tools return a
  current-stage snapshot with no time axis, so a `periods[]` spine would have meant inventing a
  month axis they do not have. Instead there is one section per tool, each with its own period
  label, and `report.periodLabel` / `report.snapshotLabel` are separate fields because the six tools
  do not share one window.
  - **An unfetched tool yields an empty section, which the template hides** — applying the lesson
    from the 0.5.2 chart fix directly. The SS grant is narrowed per caller by their Falcon
    permissions, so a partial report is the normal case; the composer is forbidden from zero-filling
    an absent topic and must name it in `report.dataNote`, which is the reader's only signal that a
    section is missing. Verified live: a narrow ask ("只要日照資料") fetches one tool, renders one
    section, hides five, and discloses all five by name.
  - **FTM construction progress is three flat vectors joined by project name**, not a nested
    `projects[].stages[]` tree — a minimal-reasoning composer fills flat tables reliably and
    truncates nested ones. The template re-groups them, and lists an orphaned row under its own
    heading rather than dropping it.
  - `wheeling.sites` is the one capped section (`ss_power_wheeling` returns 100+ rows); the cap is
    disclosed by `wheeling.totalRows`, and the wheeling KPI labels itself as covering only the shown
    rows rather than claiming a platform-wide total it derived from a subset.
- `examples/render_report_ss.rs` — writes a real `/ss-report` run to an HTML file for inspection,
  reporting per section whether the tool was called *and* whether the section got rows (a tool
  called but a section left empty being the interesting failure). `tests/ss_report_render.rs` pins
  the render contract offline: every field the template reads is emitted, every id it addresses
  exists, and an empty section survives to the page as an empty section.

## [0.5.2] - 2026-09-09

### Fixed
- **Report sections rendered empty because the fetcher skipped tools.** The `/report` fetcher was
  told to "fetch only what the question needs", with a report caveat it had to infer from the
  user's wording — so it routinely stopped after four or five of its six granted tools. The topics
  it skipped had no data for the composer to transcribe, landed as `0`, and rendered as flat
  charts and an empty station-ranking table. The report pipeline now tells the fetcher outright
  that this is a report turn and that every granted tool must be called, and names the coverage the
  fixed template needs (revenue; kWh + sessions; new/total/active members; stations + chargers; the
  station ranking) rather than tool names, so a permission-narrowed grant still binds. Verified
  live: the previous behaviour skipped `station_revenue_ranking` in 2 of 3 runs; 8 of 8 runs are
  now complete. A new `#[ignore]`d harness, `tests/report_pipeline_coverage.rs`, asserts this
  end to end.
- **The tool-use loop's step cap could discard a nearly-complete fetch.** `MAX_STEPS` was 8, but a
  model calling six tools one per step needs seven before any retry — so a single rejected call
  cost the report a whole topic. The cap is now 16, and hitting it no longer fails a stage that
  produced what it was asked for: the artifacts gathered so far are returned (logged at `warn`)
  instead of taking the pipeline down with them.

### Changed
- **Tool rejections now tell the model what to fix.** A schema failure reported only
  ``schema: missing field `kwh` ``, with a line/column offset into a buffer the model never saw.
  Rejections now carry the JSON path (`periods[3].kwh`), echo the value actually sent there, state
  that nothing was recorded, and say what to do next. The required-output nudge — sent when a stage
  ends in prose without calling its sink — likewise names the tool that fills the slot, quotes the
  last rejection verbatim, and says how many attempts remain.
- **A datacenter transport failure is recoverable once.** An MCP call that failed at the transport
  used to abort the whole pipeline; the first failure of a given tool is now fed back to the model
  as a rejection explaining that the call returned no data and that the missing figures must not be
  invented. A second failure of the same tool is still fatal, so a genuinely unreachable server can
  never yield a report quietly composed from partial data.
- The composer is now told that a zeroed field is not the same as missing data: an absent topic must
  be named in `partialPeriodNote` rather than silently rendering as an empty chart.

## [0.5.1] - 2026-09-07

### Fixed
- `[authz.permission_tools]` and `[authz].ss_chat_permissions` now use Falcon's actual
  permission `code` form (`hdrenewables:elecsvc:starcharger:opperf`, colon-separated).
  The shipped config carried slash-separated keys copied from the local stub, so
  `authorize_pipeline` never matched a real user's codes and every request was refused
  with `authz.insufficient`. A config test pins the colon form; the dev stub and test
  fixtures follow the same shape.

## [0.5.0] - 2026-09-07

### Added

- **BREAKING — Falcon end-user identity and RBAC on the prompt routes.** `/agent/stream`,
  `/ss-chat/stream` and `/v1/chat/completions` now require `X-Falcon-Authorization: Bearer
  <FALCON_ACCESS_TOKEN>` in addition to the service bearer; the runtime verifies it against
  Falcon's permissions endpoint (positive/negative TTL cache, whitelist 401 classification:
  only `auth.token_invalid` is refreshable), derives a pseudonymous `actor_key`
  (HMAC-SHA256 over a boot-required pepper), narrows every pipeline's tool grant to
  `boot ∩ permission ∩ intent-required` before any LLM/MCP call, filters session-memory
  replay by the caller's *current* permissions, and adds an inner per-actor rate-limit
  layer inside the (now mandatory) global one. Stable machine-readable `code` fields on
  all three error envelopes. Client-supplied `history` is ignored on identity-protected
  routes; `/v1/chat/completions` is single-turn.
  - **Client migration**: every caller of the three prompt routes must now send a second header
    alongside the service bearer. A request with only `Authorization` is refused `401`
    (`identity.header_missing`) before the pipeline is built. Callers that relied on sending
    `history` for multi-turn context must move to `session_id`; on `/v1/chat/completions` there is
    no multi-turn path in this release.
  - **Operator migration**: two new boot requirements, both fail-fast. `ACTOR_KEY_PEPPER` must be
    set and at least 32 bytes. The Falcon host must come from `FALCON_API_BASE_URL` or
    `[identity].base_url` — there is deliberately no checked-in default, so a deployment that
    forgets it cannot silently verify production tokens against whatever host the repo shipped.
    The global burst limiter is no longer opt-in. See `scripts/dev-falcon-stub.md` for a
    loopback permissions stub to test against.
- **`POST /ss-chat/stream`** — a streaming front door for the 星星電力 (SS) investor platform. It
  runs the same four-stage chat pipeline as `/agent/stream`'s insight path
  (`fetcher → analyst → charter → finalizer`) over the six `ss_*` MCP tools, with its own stage
  prompts (`ss_fetcher_system` / `ss_analyst_system` / `ss_charter_system`) and its own tool grant
  (`[ss_chat.grants]`). Same `AgentRequest` body, same SSE frame contract, same bearer gate and
  burst limiter as `/agent/stream`. The SS report pipeline is a later step.
  - **No intent filtering.** The runtime intent pack is the EV-charging one, so SS questions
    resolve to `unknown` and the configured `RuleAnswerPolicy` would refuse them as `off_scope`
    before the pipeline ran. This route substitutes the new `AlwaysAnswerPolicy`, which keeps the
    prompt-injection refusal but drops the scope gate. Intent still resolves, still emits
    `intent.resolved`, and is still audited — it just no longer gates the answer. Prompt-length
    validation, injection detection and audit are unchanged. Session memory flows through the
    same store, with SS turns tagged `ss_pipeline` so the identity slice's replay filter can
    authorize them via the SS permission gate instead of dropping their always-`unknown` intent;
    replay is route-family-scoped (SS turns replay only on this route, EV turns never do).
  - The SS fetcher grant is an **explicit list, never `"*"`**: one MCP server advertises both the
    EV-charging tools and the `ss_*` ones, so a wildcard would let the SS pipeline reach EV data
    under 星星電力 branding. Pinned by a unit test over both the shipped config and the in-code
    default, and by a tool assertion in the live test.
- `tests/ss_chat_pipeline.rs` — live integration test driving the production
  `build_ss_chat_pipeline` with the real config, over the seven manager-level questions from
  `eomc-mcp/docs/ss_chatbot_agent_test.md`. `#[ignore]`d; selectable with `SS_CHAT_QUESTION`.

### Changed

- `build_insight_pipeline` and the new `build_ss_chat_pipeline` now share one private
  `build_chat_pipeline` assembly, so a change to one chat pipeline's shape cannot silently skip the
  other. `agent_stream` and `ss_chat_stream` likewise share one `run_chat_stream` streaming body;
  each route supplies only its audit label, answer policy, and pipeline selector.

### Known limitations

- **`/ss-chat/stream` answer arithmetic depends on the configured model.** Verified against the
  live investor-platform API on 2026-08-27 over the seven manager questions in
  `eomc-mcp/docs/ss_chatbot_agent_test.md`. With `google/gemini-3.1-flash-lite` five of seven are
  correct — including both adversarial checks in Q7 (it refuses to add kWh to kW, and corrects
  「星火50」to「星展50計畫」unprompted) — but two show summation errors: Q3 totalled 73 cumulative
  rows to 185,555,555 against a tool-verified 259,159,762, and Q5 mis-added three correctly listed
  payments. The same prompts on `anthropic/claude-opus-5` reproduce the reference transcript
  exactly (259,159,762; top-5 85.4%; 大福+茂泓 56.6%), so this is a model-capability ceiling, not a
  pipeline or prompt defect. Point this endpoint at a stronger model if managers will quote its
  figures.
- `ss_analyst_system` carries hard rules for both failure classes (one aggregation basis per
  answer, a stated total that equals the rows shown, a single share denominator, and a per-row
  overdue procedure). These fixed a worse Q5 error — `gemini-3.1-flash-lite` had reported
  「無逾期項目」while 匯聚_柳營1.5MW was 27 days overdue — but cannot supply arithmetic the model
  lacks.
- An out-of-grant tool name aborts a stage outright rather than being fed back for correction
  (`run_llm_loop`, `src/agent/payload.rs`). Pre-existing and shared by both chat routes: one
  `/ss-chat/stream` run lost a complete analyst report because the *optional* charter stage
  invented a `default_chart` tool. Intermittent, and unchanged by this release.

## [0.4.0] - 2026-08-19

### Fixed

- Unmatched paths no longer reveal whether a bearer token is valid. `Router::merge` carries a
  sub-router's fallback with it, so the merged fallback was the OpenAI group's — wrapped in that
  group's auth layer. Any unmatched path therefore answered `401` without a token and `404` with a
  valid one, which made every path an oracle for token validity and made the retired paths' response
  depend on the `Authorization` header. An explicit outer `fallback` now answers a uniform `404`.
  Found by the first router-level test to reach the assembled router (see below).

### Added

- `src/test_support.rs`: test-only fixtures that stand a stub MCP server up over
  `tokio::io::duplex`, so tests can build a real `AppState` and serve `build_router` without a live
  MCP server. Behind `[dev-dependencies]`; the shipped binary still depends on rmcp as an HTTP
  client only.

### Removed

- **BREAKING**: Retired `POST /insight`, `POST /insight/stream`, `POST /report` and
  `POST /report/stream`. `/agent/stream` already reaches both sub-agent pipelines through
  intent routing, so the forced-pipeline variants were redundant; they were also the only
  prompt entry points that bypassed the runtime prelude (no guardrails, no injection
  detection, no audit trail). Migration: use `/agent/stream` for streaming or
  `/v1/chat/completions` for non-streaming. Retired paths now return `404`.
- **BREAKING**: Removed the `AgentResponse` DTO (`{user_prompt, model_response, intent}`) —
  it served only the retired non-streaming endpoints.
- Removed the handler-level 2 000-character prompt cap (`USER_PROMPT_LENGTH_CAP`). The prompt
  cap is now solely the runtime prelude's `thresholds.input.max_prompt_chars` (4 000).

### Changed

- `RUNTIME_ENABLED=false` no longer selects an alternative serving path: both prompt endpoints
  require the runtime and return `503`, leaving only `/health`, `/ready` and `/greeting`.
- Fixed the `/agent/stream` `503` body, which pointed callers at the now-retired endpoints.

## [0.3.0] - 2026-07-24

### Changed

- Add OpenAI-compatible endpoint in order to be wrapped inside unified agent platform.


## [0.2.2] - 2026-07-22

### Changed

- Prompt guides are now loaded at boot instead of being hard-coded at compile time.

## [0.2.1] - 2026-07-22

### Fixed

- Nested tool arguments no longer crash the argument parser, which previously
  broke the report pipeline.

## [0.2.0] - 2026-07-16

### Changed

- Separated the agent into dedicated subagents.

## [0.1.2] - 2026-06-06

### Added

- Modularize all system prompt templates.
- Add tool using capability, now the agent can fetch real data.
- Big refactoring, now the code has better quality.
- Set LICENSE.

## [0.1.1] - 2026-06-02

### Added

- Streaming mode.

## [0.1.0] - 2026-06-02

### Added

- First working example.
