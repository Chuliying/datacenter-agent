# `POST /agent/stream` — 現況契約

> ← [Endpoints](./index.md)  
> **Source**：[`src/server/handler.rs`](../../../src/server/handler.rs) `agent_stream` / `wants_report_pipeline` / `insight_frames` / `status_to_app_error`；[`src/runtime/turn.rs`](../../../src/runtime/turn.rs) `plan_stream_turn` / `append_memory_turn_if_enabled`；[`src/server/dto.rs`](../../../src/server/dto.rs) `StreamFrame`

**唯一的原生串流前門**：跑 runtime prelude（guardrails → intent → answer policy → memory
→ audit），再依 resolved intent 挑選 sub-agent pipeline 串流。

## Pipeline 選擇規則

`wants_report_pipeline`：只要 `report` intent **被提及**——是 resolved top intent，或出現在
candidate intents 之中——就走 **report pipeline**（`fetcher → analyst → composer → renderer`），
否則走 **insight pipeline**（`fetcher → analyst → charter → finalizer`）。

用「被提及」而非嚴格 top-1 的理由：像「營收報告」這種 topic + report 的 prompt 仍會路由到
report pipeline，同時它的 topic intent（`revenue`）繼續驅動 answer policy 與 memory。

兩條 pipeline 的階段組成見 [agent 模組](../modules/agent.md)。

> **曾經存在的強制 pipeline 端點已退役。** `/insight/stream` 與 `/report/stream` 各自固定驅動
> 一條 pipeline 且繞過 runtime；本端點以 intent 路由涵蓋兩者，功能為嚴格超集，因此那兩條
> 於 work item [`retire-superseded-agent-endpoints`](../../work/retire-superseded-agent-endpoints/prd.md)
> 移除。它們也是當時唯一沒有 guardrail 與 audit 的 prompt 入口。

### Runtime 必要

需要 runtime 啟用（`RUNTIME_ENABLED`，預設 on）。rollback 時回 `503`。

`RUNTIME_ENABLED=false` 下**沒有替代路徑**——只剩 `/health`、`/ready`、`/greeting` 可用。
該 flag 因此已不具備 rollback 意義，存廢見 work item 的 FU-003。


## Request / response

- Request body 為 `AgentRequest`（`{prompt, history?, session_id?, option_id?}`）。
- Required headers：`Authorization: Bearer <GLOBAL_TOKEN>` 與
  `X-Falcon-Authorization: Bearer <FALCON_ACCESS_TOKEN>`。前者失敗回 418；後者由 Falcon
  permissions endpoint 驗證。
- Optional header：`X-Falcon-Api-Base-Url: <發出該 token 的 Falcon base URL>`（BFF 送自己的
  `API_BASE_URL`）。值正規化後必須精準命中開機白名單 `[identity].allowed_base_urls`／
  `FALCON_API_ALLOWED_BASE_URLS`（dev / stage / rt / prod），否則在 token 送出前回
  `401 identity.falcon_host_unknown`。名單外的合法 URL 是告警級 `IdentityAlarm`（`host_unknown`），
  格式錯誤、非 ASCII（IDNA 請用 punycode）或 header 重複則是一般 `IdentityRefused`
  （`host_malformed`）。缺 header 走預設 host。
- 成功建立 stream 後為 `text/event-stream`，keep-alive interval 15 秒。
- prompt cap 為 runtime config `thresholds.input.max_prompt_chars`（目前 4 000），
  由 prelude 執行。這是全服務唯一的 prompt cap。

Identity layer 只套在這條 `POST` 路由；缺失或格式錯誤的 Falcon header 回
`401 identity.header_missing`，permissions endpoint 的 `401` 依其 body 的
`error_code` 分為兩種：`auth.token_invalid` 回 `401 identity.token_refreshable`（消費端可花掉
一次 silent-refresh 並重送一次），其餘任何 code、未知 code 或無 code 一律回
`401 identity.token_terminal`（**不得**進 refresh 路徑）。timeout／連線失敗／5xx／畸形 `200` 回
`503 identity.upstream_unavailable`。兩個**告警級**例外：`error_code` 為 `auth.invalid_platform`
時對呼叫端仍回 `401 identity.token_terminal`，但 runtime 另發 `IdentityAlarm`（platform 允許
名單金絲雀）；`400 auth.conflicting_credentials` 回 `500 identity.upstream_conflict` 並告警——
runtime 只送 Bearer，這代表 runtime 端請求建構出錯，且該結果**不**寫入負向 cache。
例行身份失敗記為一般 `IdentityRefused` 事件，不觸發告警。upstream 的 `error_code` 只作為 runtime 內部判定輸入，
不會轉送給消費端——消費端一律依本服務自己的 `code` 分流，因此上游改名不影響此契約。非 `POST` 仍交給 method router，維持原本的 `405` 行為。

## Prelude 的三種結果

`plan_stream_turn` 回傳的 `StreamPlan` 決定後續：

| Plan | 外部行為 |
|---|---|
| `Error{code,status}` | **在建立 stream 前**回 HTTP status（4xx → 400 系，其餘 → 503）。audit 已記錄 |
| `Refused{copy}` | 回 200 SSE，串出 refusal copy 當作整個答案，然後 `done`。audit + memory 已寫入 |
| `Proceed` | 進入 pipeline 串流 |

> **這是與舊文件不同之處。** pre-stream validation 錯誤現在回**正確的 HTTP status**，
> 不再是「先回 200 再送 error frame」。空／超長 prompt 的行為因此與 REST 路徑一致。

`Proceed` 之後、建立串流之前還有一次授權判斷（`server::authz::decide`）：先看權限，不足時回
`200` SSE（`token` 拒答 → `refusal` → `done`）；權限允許但需要的工具有任何一支不可用時，回
**JSON** 的 `503 upstream.source_unavailable`（不是 SSE），並寫一筆 `ResponseFailed` audit。
見 [端點總覽 · client 契約](./index.md#client-契約)。

## 全域與 per-actor burst limiter（429）

`config.toml` 的 `[server.rate_limit]` 是本服務身份層的必要啟動設定；本端點與
`/v1/chat/completions` 共用一個 process-local global token bucket，並各自有
identity 後的 per-actor bucket。bucket 耗盡時，
**在 bearer 驗證之後、JSON 解析與 handler 之前**回：

- `429` + 整數秒 `Retry-After` + `Cache-Control: no-store`
- global body `{"error":"rate limited: retry after <n>s","code":"rate_limit.global"}`
- actor body 同形但 code 為 `rate_limit.actor`
- 恰一筆 `audit.rate_limit_rejected` 結構化事件

無效 service bearer 仍回 `418` 且不消耗 bucket；identity 未解析成功也不會建立 actor bucket。
`/health`、`/ready`、`/greeting` 永不受限。狀態 process-local、重啟歸零；詳見
`docs/work/runtime-user-session-rate-limit/runbook.md`。

## SSE frame

每個 SSE `data:` 是一個 JSON object，discriminator 為 `event`。`StreamFrame` 共 **10 種** variant：

| Event | JSON payload | 意義 |
|---|---|---|
| `intent.resolved` | `{"event":"intent.resolved","data":{"intent":"revenue","candidateIntents":["revenue"]}}` | **僅 `Proceed` 路徑**：任何 token 之前，送一次 |
| `stage` | `{"event":"stage","data":{"agent":"fetcher","phase":"started"}}` | 某個 sub-agent 開始；完成時再送一筆 `success` / `failure` |
| `token` | `{"event":"token","data":"<片段>"}` | 目前 stage 輸出的片段 |
| `tool_call` | `{"event":"tool_call","data":{"id":"call_1","name":"datacenter__bill_revenue"}}` | 模型組完一次 tool call（帶 call id 與 tool 名；MCP 工具名一律是 `{server}__{tool}`，內建的 `emit_*` 沒有前綴） |
| `tool_args` | `{"event":"tool_args","data":{...}}` | tool call 的 JSON 參數片段（組裝中的即時進度） |
| `usage` | `{"event":"usage","data":{"prompt":N,"completion":N,"reasoning":N,"total":N}}` | 一次 LLM turn 的 token 用量；一個 stage 可能報多次 |
| `clear` | `{"event":"clear"}` | 清掉先前串流的預覽 |
| `done` | `{"event":"done"}` | 乾淨結束，關連線 |
| `error` | `{"event":"error","data":"<固定句子> (error ref <ref>)","code":"upstream.error"}` | 終止性錯誤，關連線。`code` 一定在（`upstream.error`：LLM／MCP 失敗；`server.internal`：pipeline 接線錯誤、task panic，或 pipeline 結束時沒有最終答案）；一次回應最多一個 `error` frame，且不會跟在 `done` 之後；`data` 是該 code 的固定句子加 error ref，**不含**內部錯誤文字。ref 可在 server log 找到完整錯誤（見 [server · 對外錯誤邊界](../modules/server.md#對外錯誤邊界fault)） |
| `refusal` | `{"event":"refusal","code":"authz.insufficient"}` | `200` 的終端授權拒答，不是 upstream error |

`phase` 值為 `started` / `success` / `failure`（`rename_all = "lowercase"`），足以驅動
「轉圈 → 變綠/變紅」的每階段指示燈。`usage` 的 `reasoning` 是 `completion` 的子集，
模型沒回報時整個欄位省略（`skip_serializing_if`）。`IntentResolvedData` 的 `candidate_intents`
透過 `rename_all = "camelCase"` 序列化為 `candidateIntents`，對齊前端事件形狀。

> Guardrail `Refused` 路徑**不送** `intent.resolved`——它直接 yield refusal copy 的 `token` 再
> `done`。授權不足則送 `token`（拒答內容）→ `refusal`（`authz.insufficient`）→ `done`。
> 消費端不可假設每次 200 回應都以 `intent.resolved` 開頭。

報告有部分主題權限時仍回 `200`，但 `clear` 後的完整終端 `token` 會以聲明開頭，列出被省略的
主題；同時寫入 `PermissionDegraded` audit event。報告的有效 data grant 是
`[report.grants].fetcher` 與本次 Falcon permissions 的交集。

### 終局協定：clear 後重送完整答案

結束時的順序固定是 **`clear` → `token`（完整答案）→ `done`**（`insight_frames` 對終局
`Finished` 事件的映射）。中間串流的是各 stage 的預覽片段，可能不是最終內容；`clear` 之後
重送的那一筆 `token` 才是完整答案（insight pipeline 的報告 + charts，或 report pipeline 的
`falcon-report` HTML）。消費端只要遵守這個協定，**永遠會以正確的完整答案收尾**。

### 未外送的事件

`ToolStarted`、`ToolProduced`、`ReasoningDelta`、`StageProduced` 目前留在內部，不映射成 SSE frame。

## Post-stream 副作用

串流結束後複製 runtime turn 的兩個副作用：

1. **Audit**：成功寫 `ResponseCompleted`、失敗寫 `ResponseFailed`（帶 `error_code`、`duration_ms`；`error_code` 是 stable code 字串，例如 `upstream.error`，不是錯誤訊息）。
2. **Session memory**：`append_memory_turn_if_enabled`，用保留了 `raw_input` 的 `agent_input`。

兩者失敗都只 `warn!` 記錄，不影響已送出的串流。

## Lifecycle 現況與限制

- event channel 為有界 buffer（`INSIGHT_STREAM_BUFFER = 8192`），`try_send` 投遞，**有損**。
- 120 秒 Router timeout 只限制 handler 建立 Response 之前；不限制之後的 SSE body/turn。
- client disconnect 會 drop response-side future；不代表 upstream pipeline 被取消，
  producer 可能繼續呼叫 LLM/MCP。
- provider natural EOF／token-limit truncation 由底層 connector 轉成 Error，不 emit Done。

PRD 的完成樣貌要求 bounded-and-lossless channel、disconnect cancellation、deadline 與單一
terminal outcome；見 [PRD FR-008](../prd.md) 與
[plan I01](../../../.agent/artifacts/plan/2026-06-29-runtime-correctness/implementation.md)。

## Example

```bash
curl -N http://localhost:8080/agent/stream \
  -H "Authorization: Bearer $GLOBAL_TOKEN" \
  -H "X-Falcon-Authorization: Bearer $FALCON_ACCESS_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"prompt":"列出本週充電量前五名","session_id":"abc"}'
```

## Test evidence

- DTO serialization：`tests/runtime_contract.rs`。
- event mapping、`wants_report_pipeline`、授權拒答與 report 降級：handler module tests。
- prelude ordering：`runtime::turn` 模組測試。
- 可用性（503 `upstream.source_unavailable`、權限先於可用性、一個請求一份快照）：`source_availability` 測試。
- route scope、identity 三種失敗、Falcon cache、per-actor LRU 與 OpenAI refusal code：
  crate 內 `#[cfg(test)]` tests。
- live LLM/MCP provider、slow consumer 丟事件、disconnect、JoinError 與 pipeline 實網端到端
  仍是非本地測試範圍。
