# HTTP Endpoints — 現況契約

> ← [Reference root](../index.md)  
> **Source**：[`src/server/route.rs`](../../../src/server/route.rs)、[`src/server/auth.rs`](../../../src/server/auth.rs)、[`src/server/handler.rs`](../../../src/server/handler.rs)、[`src/server/dto.rs`](../../../src/server/dto.rs)、[`src/server/openai.rs`](../../../src/server/openai.rs)

## 路由表

Router 由兩個 sub-router `merge` 而成，各自帶自己的 timeout 與 auth layer。**共 6 條。**

### Standard group（6 條，120 s timeout，`require_bearer` → 418）

| Method | Path | Handler | Runtime prelude | Detail |
|---|---|---|---|---|
| GET | `/health` | `health` | — | [health](./health.md) |
| GET | `/ready` | `ready` | — | [ready](./ready.md) |
| GET | `/greeting` | `greeting` | — | [greeting](./greeting.md) |
| POST | `/agent/stream` | `agent_stream` | ✅ | [agent-stream](./agent-stream.md) |
| POST | `/ss-chat/stream` | `ss_chat_stream` | ✅（answer policy 覆寫） | [ss-chat-stream](./ss-chat-stream.md) |
| POST | `/ss-report` | `ss_report_stream` | ✅（answer policy 覆寫） | [ss-report](./ss-report.md) |

### OpenAI group（1 條，600 s timeout，`require_bearer_openai` → 401）

| Method | Path | Handler | Runtime prelude | Detail |
|---|---|---|---|---|
| POST | `/v1/chat/completions` | `chat_completions` | ✅ | [chat-completions](./chat-completions.md) |

> **已退役的端點**：`POST /agent`（`ea2bcef`）、`POST /insight`、`POST /insight/stream`、
> `POST /report`、`POST /report/stream`（work item
> [`retire-superseded-agent-endpoints`](../../work/retire-superseded-agent-endpoints/prd.md)）。
> 這些路徑現在回 `404`，且不因 `Authorization` 正確與否而不同，不洩漏 token 有效性。
>
> **這由外層的顯式 fallback（`route.rs` 的 `unmatched_path`）保證，2026-08-19 才補上。** 在那之前
> 這句敘述是錯的：`Router::merge` 會把 sub-router 的 fallback 一併帶過來，於是未命中路徑落在
> OpenAI group 的 `require_bearer_openai` **之後**——不帶 token 回 `401`、帶正確 token 回 `404`，
> 任何路徑都成了「這個 token 有效嗎」的探測器。現由
> `route.rs` 的 `retired_paths_return_404_regardless_of_authorization` 與
> `unmatched_paths_do_not_leak_token_validity` 兩個 Router 層測試釘住。
>
> 遷移路徑：串流用 `/agent/stream`（依 intent 自動路由 insight / report pipeline）；
> 非串流用 `/v1/chat/completions`。

兩個 group 的 auth layer 都套在各自 sub-router 上，因此 scope 是明確的。在 `merge` 之後、
於外層新增 route 會**同時繞過兩個 auth layer**；新增端點時必須有 Router-level auth test。
（外層的 `fallback` 是刻意的例外——它必須在 auth 之外，未命中路徑才不會先被認證擋下而洩漏
token 有效性；它不服務任何真實端點。）

## 認證

兩條 auth path，行為刻意不同：

| Group | Middleware | 失敗 status | 失敗 body |
|---|---|---|---|
| Standard（6 條） | `require_bearer` | `418 I'm a teapot` | 專案 JSON error body |
| `/v1/chat/completions` | `require_bearer_openai` | `401 Unauthorized` | OpenAI error envelope `{"error":{"message","type"}}` |

`/v1` 走 401 是為了讓 agentgateway 這類 OpenAI-compatible client 能正確辨識認證失敗；
standard group 維持既有的 418 契約（見 agentgateway spec D6）。

共通行為：

- Header：`Authorization: Bearer <GLOBAL_TOKEN>`。
- scheme 名稱接受 case-insensitive `Bearer`。
- token 以 `constant_time_eq` 比對。
- 沒有 `WWW-Authenticate` response header。

## Middleware 現況

### 共用 stack（`shared`，套在兩個 group 外）

| Layer | Current behavior | Scope caveat |
|---|---|---|
| `TraceLayer` | HTTP tracing | 全 routes |
| `CorsLayer::very_permissive()` | mirror request origin/method/headers 並允許 credentials | 沒有 origin allowlist |
| `CompressionLayer` | response compression | SSE 是否實際壓縮依 body/header semantics |
| `SetResponseHeaderLayer` | `nosniff`、`no-referrer` | 全 responses through layer |
| `DefaultBodyLimit` | max 64 KiB | oversized JSON 的最終 status 沒有 Router test |

### 分組 timeout

| Group | Layer | 逾時行為 |
|---|---|---|
| Standard | `tower_http` `TimeoutLayer::with_status_code` | 120 s → `504`，空 body |
| OpenAI | `tower` `TimeoutLayer` + `HandleErrorLayer` | 600 s → `504` + OpenAI error envelope（非空 body） |

`/v1/chat/completions` 的 600 s 是必要的：非串流路徑要等**整條** sub-agent pipeline 跑完才能回
`chat.completion`，經常超過 120 s。串流路徑很快就交出 SSE handle，因此兩者都不會被 request
timeout 砍掉。

兩個 group 各自帶 timeout 而非共用，是因為 `merge` 會保留各 sub-router 自己的 layer；
`route.rs` 有 `per_group_timeout_layers_survive_a_merge` test 固定這個行為。

## 四條 agent 執行路徑

四者都經過 runtime prelude（`plan_stream_turn`：guardrails → intent → answer policy → memory
→ audit），差別在對外形狀、pipeline 選擇方式，以及 answer policy：

| 路徑 | 端點 | Pipeline 選擇 | 對外形狀 |
|---|---|---|---|
| 原生串流（EOMC） | `/agent/stream` | 依 resolved intent 路由（`wants_report_pipeline`） | 專案 SSE frame（含 `stage` / `usage` / `intent.resolved`） |
| 原生串流（星星電力） | `/ss-chat/stream` | 固定 SS chat pipeline，不做 intent routing | 同上（同一段 `run_chat_stream`） |
| 報表串流（星星電力） | `/ss-report` | 固定 SS report pipeline；只有 fetcher 的 sweep 由關鍵字決定 | 同上，terminal frame 為 ```` ```falcon-report ```` HTML |
| OpenAI 相容 | `/v1/chat/completions` | 同 `/agent/stream` | `chat.completion` 或偽串流 `chat.completion.chunk` |

`/ss-chat/stream` 與 `/ss-report` 是覆寫 answer policy 的兩個端點：它們用 `AlwaysAnswerPolicy` 取代配置的
`RuleAnswerPolicy`，因為 runtime 的 intent pack 是 EV 充電領域的，SS 問題會被當成 `off_scope`
拒答。prompt injection 拒答仍然保留，prelude 其餘部分不變。詳見
[ss-chat-stream](./ss-chat-stream.md#與-agentstream-的兩點差異)。

> 過去存在第三類「直接驅動 pipeline、繞過 runtime」的端點（`/insight`、`/report` 系列），
> 已於本次退役。**現在所有接受 user prompt 的端點都經過 prelude**，不存在無防護入口。

四者都需要 runtime 啟用（`RUNTIME_ENABLED`，預設 on）；rollback 時回 `503`。
`RUNTIME_ENABLED=false` 下只有 `/health`、`/ready`、`/greeting` 可用——該 flag 已不具備
「切換到無 runtime 的替代路徑」的意義，存廢見 work item 的 FU-003。

## Client 契約

消費端（falcon、agentgateway）可以依賴的錯誤形狀。`code` 是穩定字串，消費端依它分流，不要解析句子。

### 錯誤 code 與 HTTP status

| code | status | 何時 |
|---|---|---|
| `request.invalid` | `400` | 請求本身有問題（JSON、欄位、空／超長 prompt、`/ready?strict=` 不是 `true`／`false`） |
| `auth.service_token_invalid` | `418`（standard）／`401`（`/v1`） | service bearer 錯誤 |
| `identity.*` | `401`／`503`／`500` | Falcon 身份層，見 [agent-stream](./agent-stream.md#request--response) |
| `rate_limit.global`／`rate_limit.actor` | `429` | burst limiter |
| `authz.insufficient` | `200`（SSE `refusal` frame；`/v1` 是 OpenAI 回應裡的拒答） | 權限不足：這是一個成功的、政策形狀的回答，不是錯誤 |
| `upstream.source_unavailable` | `503` | 權限允許，但這次需要的工具所在的 MCP server 現在不可用、或那支工具不在目前的目錄裡。**在建立串流之前**回，所以串流路由拿到的是 JSON 錯誤，不是 SSE |
| `upstream.error` | `502`（非串流）／SSE `error` frame | LLM 或 MCP 在處理途中失敗 |
| `server.unavailable` | `503` | 服務還沒準備好（runtime 關閉、greeting 還沒產生、prelude 失敗） |
| `server.internal` | `500`／SSE `error` frame | 本服務自己的錯誤 |

句子：`upstream.source_unavailable` 是 "A data source this request needs is temporarily unavailable."，
`upstream.error` 是 "An upstream service failed while handling this request."，`server.unavailable` 是
"The service is temporarily unavailable."，`server.internal` 是 "The server failed while handling this request."；
這四個 code 的句子後面都接 ` (error ref <ref>)`，ref 可在 server log 找到對應的那一行（見
[server · 對外錯誤邊界](../modules/server.md#對外錯誤邊界fault)）。回應裡**不會**有內部錯誤文字、URL 或上游的 message。

形狀：

- standard group 的 JSON 錯誤：`{"error":"<句子>","code":"<code>"}`。
- `/v1/chat/completions`：OpenAI error 物件 `{"error":{"message":"<句子>","type":"…","code":"<code>"}}`；
  `upstream.source_unavailable` 的 `type` 是 `server_error`（見 [chat-completions](./chat-completions.md)）。
- SSE（`/agent/stream`、`/ss-chat/stream`、`/ss-report`）：串流開始後的失敗是一個終止的
  `{"event":"error","data":"<句子> (error ref <ref>)","code":"<code>"}`，一次回應最多一個，不會跟在 `done` 之後。
  權限不足是 `{"event":"refusal","code":"authz.insufficient"}`，接著 `done`。

### 判斷順序

每個 prompt 路由在 prelude 之後、任何 LLM／MCP 呼叫之前做一次授權判斷（`server::authz::decide`）：
先看**權限**（不足 → `authz.insufficient`，不看 MCP 狀態），再看**可用性**（權限允許的工具有任何一支不可用 →
`503 upstream.source_unavailable`），都過了才跑 pipeline。一個請求從頭到尾只用它開始時拿到的那一份工具目錄快照。

### Tool 名稱

`tool_call` frame 的 `data.name` 與 `/v1` 回應裡的工具名，MCP 工具一律是 `{server}__{tool}`（例如
`datacenter__bill_revenue`）；內建的 `emit_chart`、`emit_report`、`emit_ss_report` 沒有前綴。

## Prompt cap 現況

單一來源：runtime config `thresholds.input.max_prompt_chars`，目前 **4 000** chars，
由 prelude 的 `runtime::guardrails::input_guard::validate_prompt` 執行。
handler 層過去的 2 000-char cap（`USER_PROMPT_LENGTH_CAP`）已隨退役端點一併移除。

`/v1/chat/completions` 只取 `messages` 尾端最後一個 `user` 的文字，再送入 prelude；更早的
transcript 不會折入，因此只選中的文字受 4 000 cap 約束（見
[chat-completions](./chat-completions.md)）。

## Probe 現況

`/health`、`/ready` 目前都要 bearer。Kubernetes HTTP probes 可設定 headers，因此不能單憑
「有認證」判斷部署不相容；repo 沒有 deployment manifest，實際 probe header 設定未知。
Target policy 與決策狀態見 [PRD FR-011](../prd.md)。

## Coverage gaps

2026-08-19 起 `src/test_support.rs` 提供 Router 層 fixture（記憶體內 stub MCP server，`AppState`
不再需要 live 連線），已用它固定「未命中路徑一律 404 且不因 Authorization 而異」。仍未固定：

- 6 條 standard route 的 auth scope、418 body/header，以及 `/v1` 的 401 envelope。
- malformed/missing JSON 與 >64 KiB status。
- timeout 與 SSE body lifetime（120 s / 600 s 兩組）。
- CORS allowlist/credential behavior。

測試計劃見 [QA](../tests/qa-plan.md#8-required-next-tests)。
