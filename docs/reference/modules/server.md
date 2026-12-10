# 模組：`server`（HTTP 層）

> ← 回 [模組總覽](./index.md) ｜ [專案主體](../index.md)
>
> **Source**：[`src/server/mod.rs`](../../../src/server/mod.rs)

## 職責
封裝整個 HTTP 介面：路由組裝、middleware、認證、handler、DTO、錯誤映射、OpenAI 相容層、
greeting 背景任務。是 runtime 核心與 sub-agent 層對外的唯一接觸面。

## 結構

子檔案分工見 [`src/server/mod.rs`](../../../src/server/mod.rs) 的 `//!`（route／handler／openai／dto／auth／error／greeting，加上身份、授權與限流的 actor／authz／codes／falcon／identity／rate_limit，共十三個子模組）。本頁只記 doc comment 沒說的部分：

- `dto.rs` 的 `AgentResponse` 隨非串流端點退役一併**移除**（0.4.0 breaking）。
- <a id="auth"></a><a id="greeting"></a>greeting 由開機背景 task 跑兩階段 pipeline（fetcher → analyst）填 `AppState::greetings`。
- <a id="identity"></a>身份與授權的四個新模組：`falcon.rs`（permissions client 與正/負向 cache；`FalconHosts` 依 `X-Falcon-Api-Base-Url` 在多個 Falcon host 間選 client）、`identity.rs`（middleware）、`actor.rs`（pepper HMAC 假名）、`authz.rs`（權限的三方交集判定，加上可用性判斷 `decide`）；`codes.rs` 是三種信封共用的穩定 `code` 常數。

## Agent 執行路徑

| 路徑 | Handler | 編排 |
|---|---|---|
| 原生串流 | `agent_stream` | `plan_stream_turn` prelude → 授權判斷 → 依 resolved intent 選 pipeline → SSE |
| SS 串流／SS 報表 | `ss_chat_stream`／`ss_report_stream` | 同 prelude → 授權判斷 → 固定 pipeline → SSE |
| OpenAI 相容 | `chat_completions` | 同 prelude → 授權判斷 → buffered / 偽串流封裝 |

**四者都經過 prelude**，因此本模組不再有繞過 guardrails / audit 的 prompt 入口。
過去的第三類「直接驅動 pipeline」handler（`insight` / `insight_stream` / `report` /
`report_stream`）已於 work item
[`retire-superseded-agent-endpoints`](../../work/retire-superseded-agent-endpoints/prd.md) 移除，
連帶移除 `insight_initial`、`final_answer`、`insight_error_to_app_error`、
handler 層的 `validate_prompt` 與 `USER_PROMPT_LENGTH_CAP`。

共用 helper：`insight_frames`（`AgentEvent` → `StreamFrame`）、`wants_report_pipeline`、
`status_to_app_error`、`with_prefix`、`source_unavailable`、
`INSIGHT_STREAM_BUFFER`。

> 命名註記：`insight_frames` 與 `INSIGHT_STREAM_BUFFER` 保留了 `insight` 字樣，
> 但它們服務的是兩條 pipeline 共用的事件映射與 channel，與已退役的端點無關（work item FU-002）。

## 授權：權限，然後可用性

`server::authz::decide` 在 prelude 放行之後、任何 pipeline／LLM／MCP 工作之前跑一次，三種結果（`AuthzOutcome`）：

| 結果 | 條件 | 對外 |
|---|---|---|
| `Insufficient` | 權限不足；**不讀**工具目錄快照 | `200`，`authz.insufficient` 拒答 |
| `SourceUnavailable` | 權限允許，但它會交給 stage 的任何一支工具（資料、charter、composer grant）不在這次 request 的快照裡 | `503 upstream.source_unavailable`（sealed；log 行列出每支缺的工具、它的 server 與原因，只用 config 名稱）＋一筆 `ResponseFailed` audit |
| `Allowed` | 其餘 | 跑 pipeline |

可用性是全有或全無：一支缺就整個 503，不會縮成部分答案；只有權限會讓報表降級成允許的主題。
Insight 與 SS chat 的 charter 取得已設定的 `emit_chart`，以及與本次有效資料 grant 取交集後的 MCP 工具。
授權、可用性檢查、工具陣列與伺服器慣例共用收窄後的 grant。報表沒有 charter 階段，因此不檢查 insight 的 charter grant。
測試：`source_availability`（經真的 router：一台 server 掛了、需要它的請求 503、其他請求照常、server 回來後恢復；
refresh 時消失的工具；中途發布的快照不影響進行中的 request）。

## 認證細節

**兩條 auth path**，行為刻意不同：

| Middleware | 套用範圍 | 失敗 status | 失敗 body |
|---|---|---|---|
| `require_bearer` | standard sub-router（6 條，含 `/health`、`/ready`） | `418 I'm a teapot` | 茶壺訊息 + `auth.service_token_invalid` |
| `require_bearer_openai` | `/v1/chat/completions` | `401 Unauthorized` | OpenAI envelope `{"error":{"message","type","code"}}` |

`/v1` 走 401 是為了讓 agentgateway 這類 OpenAI-compatible client 正確辨識認證失敗；
其餘 standard routes 維持既有 418 契約。

共通：scheme 名稱大小寫不敏感（RFC 6750）、token 用 `constant_time_eq` 比對（防 timing attack）。
prompt route 另需 `X-Falcon-Authorization: Bearer <FALCON_ACCESS_TOKEN>`；身份 middleware
位於 service bearer／global limiter 之後、per-actor limiter 之前，並回傳
`identity.header_missing`、`identity.token_refreshable` / `identity.token_terminal`、
`identity.upstream_unavailable`（503）或 `identity.upstream_conflict`（500，上游回 400
`auth.conflicting_credentials`：這是 runtime 自己的請求建構錯誤，會告警且不進負向 cache）。
permissions endpoint 未承諾的 upstream `error_code` 只作為 runtime 內部判定輸入，不轉送給消費端；非 `POST` 直通 method
router，以保留既有 405。

**多 Falcon 環境**（`X-Falcon-Api-Base-Url`，選用）：同一個 runtime 服務 dev / stage / rt / prod
前端，而使用者 token 只能在發它的 Falcon 驗證。BFF 因此每次轉送 token 時另帶自己的
`API_BASE_URL`；middleware 在呼叫 Falcon **之前**把它正規化（scheme／host 小寫、去尾斜線、拒絕
query／fragment／userinfo）並精準比對開機白名單 `[identity].allowed_base_urls`（或
`FALCON_API_ALLOWED_BASE_URLS`），不在名單回 `401 identity.falcon_host_unknown`：合法但名單外的
host 發 `IdentityAlarm`（`kind = host_unknown`，帶截斷至 256 字的被拒 host）；格式錯誤、非 ASCII 或
header 重複則是一般 `IdentityRefused`（`kind = host_malformed`）。缺 header 走預設
host（`FALCON_API_BASE_URL`／`[identity].base_url`，永遠在白名單內）。每個 host 一個
`FalconPermissionsClient` 與獨立 cache（`FalconHosts`）；`actor_key` 亦以 host 參與 HMAC
（`v2:` 前綴），dev 與 prod 的同一 `user_id` 不會共用 session memory 或 per-actor bucket。
`/greeting` 用同一張表：host 不在名單時退回中性問候。

對 Falcon 的外呼固定 `redirect::Policy::none()`：reqwest 預設會跟隨轉址，而同 origin 的跳轉會保留
`Authorization`，等於把使用者 token 送到未經審查的 URL。3xx 因此歸為 `identity.upstream_unavailable`。

auth layer 套在**各自的 sub-router** 上，scope 明確。但在 `merge` 之後於外層新增 route 會
**同時繞過兩個 auth layer**——新增端點必須有 Router-level auth test。

Kubernetes probe 可配置 headers；實際相容性取決於 deployment profile，repo 無部署檔可判定。

## 錯誤映射

`AppError` 是 host 路由的 HTTP 對外錯誤：`BadRequest`（400，`request.invalid`）與
`ServiceUnavailable`（503，`server.unavailable`）只裝 `&'static str`——**我們自己寫的**固定句子或
runtime error code 常數，執行期組出來的字串放不進去；任何來自失敗的東西都走
`AppError::Fault(ClientFault)`，status 由 code 決定（`fault_status`，對四個 fault code 窮舉：
`upstream.error` 502、`upstream.source_unavailable` 503、`server.unavailable` 503、`server.internal` 500）。
sub-agent 層的失敗在 `/agent/stream` 是 SSE `error` frame，在 `/v1/chat/completions` 是 OpenAI
error 物件，兩者都從同一個 `ClientFault` 產生。

`JsonRejection` 的 status **兩端點群不同**（文字則相同，見下表）：

- `/agent/stream`：經 `impl From<JsonRejection> for AppError` 一律轉 **400**，
  因此 >64 KiB body 也是 400 而非 413（掩蓋了 extractor 的原始 status）。
- `/v1/chat/completions`：經 `json_rejection_status` 依 extractor 自己的 status
  分流成 413 / 415 / 400。

## 對外錯誤邊界（`fault`）

[`src/fault.rs`](../../../src/fault.rs) 是第二道錯誤邊界（第一道是
[`mcp_client` 的 `ToolCallError`](./mcp-client.md#工具呼叫的錯誤邊界)）。對外產物——HTTP 回應本體、
SSE `error` frame、OpenAI error 物件、audit 的 `error_code`——只能帶 stable code、該 code 的固定句子、
error ref。內部文字（`anyhow` 鏈、provider 回應本體、URL、型別名）只在失敗被 `seal` 的那一刻連同
ref 記一筆 log。

| 不變量 | 由什麼強制 |
|---|---|
| `ClientFault` 只有 `code: FaultCode`（`upstream.error`、`upstream.source_unavailable`、`server.unavailable`、`server.internal` 四個值的封閉 enum；其他 stable code 不可能被 seal，`seal(StableCode::AuthzInsufficient, …)` 編譯不過）與 `ref_id: ErrorRef` 兩個私有欄位；沒有 `Display`、沒有 `std::error::Error`、沒有 `From<String>`、沒有 `From<anyhow::Error>`、沒有 `Default`、沒有 `new`：struct literal、`ClientFault::new`、`ClientFault::default()`、`text.into()`、從 `anyhow::Result` 用 `?`、`anyhow::Error::from(fault)`、`format!("{}", fault)` 都編譯不過 | `src/fault.rs` 的成對 doctest（`compile_fail` + 會編譯的對照組），`cargo test --doc fault` |
| 建構 `ClientFault` 只有兩條路：`seal(code, &detail)`（新的 `err-` ref），與 `ClientFault::from_tool_call(&ToolCallError)`（**沿用** MCP client 已記 log 的 `mcp-` ref，不再記一次、不產生第二個 ref） | 型別本身（欄位私有）；`mcp_error_taint` 的 `assert_handler_run_clean`（MCP 來源時對外的 ref 是 `mcp-` 開頭，且就是那一筆 `MCP tools/call failed` 的 ref）、`agent::tools::tests::an_mcp_transport_failure_is_retryable_once_then_fatal` 與 `mcp_error_taint` 的 `tool_level`（致命錯誤的 ref 是 `mcp-`，不是新的） |
| `AgentError::Capability`、`AgentEvent::Error`、`StreamFrame::Error`、`AppError::Fault` 都裝 `ClientFault`，不裝 `String`：`AgentError::Capability(format!(…))`、`AgentEvent::Error(String::from(…))`、`AppError::Fault(format!(…))` 編譯不過 | `agent::payload`、`agent::events`、`server::error` 的成對 doctest |
| 不是 fault 的對外錯誤文字都是 `&'static str`：`AppError::BadRequest`／`ServiceUnavailable`、`ErrorBody::new`／`with_code`、`OpenAiErrorBody::new`／`with_code`（兩個 body 的欄位都私有）、`openai_error`、`identity_error`、`status_to_app_error`、`StreamPlan::Error.code`、`MapError::to_openai`；`/v1` 逾時句子是編譯期 `concat!` 出來的常數（與 `Duration` 同源）；rate-limit 句子唯一的變數是 `u64` 秒數（`rate_limit_message`）。`AppError::BadRequest(format!(…))`、`ErrorBody::with_code(…, &format!(…))`、`OpenAiErrorBody::new(…, &format!(…))` 編譯不過；兩個 body 也不能從外面用 struct literal 建、不能改欄位（`ErrorBody { error: text, … }`、`body.error = text`、`OpenAiError { message: text, … }`、`OpenAiErrorBody { error }`、`body.error.message = text` 都編譯不過） | `server::error`、`server::openai` 的成對 doctest；型別本身。**這是絆線，不是保證**：見下方「不保證的事」 |
| `seal` 記**恰好一筆** WARN log（`client fault sealed`，target `datacenter_agent::fault`，帶 `code=`、`error_ref=`、`detail=`）；`detail` 走與 MCP 同一個 `log_detail`：`scheme://…` 整段換成 `[redacted-url]`、控制與 bidi 字元跳脫成 `\u{…}`、上限 2000 字元（` …[cut]`）。LLM 錯誤記的是 `error_chain`（含 reqwest 的 source，例如 `Connection refused`） | `fault_taint::SealLedger`（每個 client 收到的 ref 恰好一行、level `WARN`、`code=` 對；而且本 crate 每一行帶識別字串的 log 都必須是某個 client 收到的 ref 的那一行——同一個失敗 seal 兩次會多出一行沒人收到的 ref，因此失敗）；`fault_taint::an_llm_http_500_with_a_hostile_body_leaks_nothing_and_cannot_forge_or_flood_the_log`（換行被跳脫、沒有偽造的行、300 KB 被截在 2600 字元內）、`a_refused_llm_connection_leaks_nothing`（URL 被遮、`refused` 在）、`a_failing_audit_sink_fails_the_prelude_as_server_unavailable_and_leaks_nothing`（DSN 被遮） |
| **sealed fault**（`AppError::Fault`、SSE `error` frame、OpenAI error 物件的 fault 形態）的句子與 code 一一對應：SSE frame 的 `data`、OpenAI 的 `message`、標準 envelope 的 `error` 都恰好是 `"<固定句子> (error ref <ref>)"`；frame 的 key 恰好是 `event`、`data`、`code`；OpenAI 物件恰好是 `message`、`type`、`code`。其他出口（`request.invalid` 的 JSON 拒絕與 `MapError`、`identity.*`、`auth.*`、`rate_limit.*`、runtime disabled／greeting 未就緒的 503、`/v1` 逾時 504、`StreamPlan::Error` 的 runtime code、`authz.insufficient` 的 `refusal` frame）**沒有 ref**，帶的是各自的固定句子或 code 常數——由上一列的 `&'static str` 型別強制，句子本身沒有逐字的 golden 測試 | `fault::tests::every_fault_code_has_its_own_golden_sentence`（句子逐字寫在測試裡）、`fault_taint::assert_fault_outward`（逐字比對句子、key 集合、code、`type`）、`tests/runtime_contract.rs` 的 `an_error_frame_carries_the_fixed_sentence_with_its_ref_and_the_stable_code` |
| audit `ResponseFailed.error_code` 是 `StableCode`，不是 `String`：裝不進訊息全文 | 型別本身；`fault_taint::assert_fault_outward`（值屬於 `StableCode::ALL`，且等於預期 code）、`every_authored_code_keeps_its_status_through_the_router`（`authz.insufficient`） |
| code 字串逐字固定 | `fault::tests::the_wire_strings_are_exactly_the_documented_ones` |
| 對外產物上的 ref 就是 log 那一行的 ref（MCP 與非 MCP 來源都是） | `fault_taint::SealLedger`（以對外的 ref 找 log 行）；MCP 來源見 `mcp_error_taint::assert_handler_run_clean` |
| async-openai 自己會把 provider 回應本體原樣記 log（5xx 在 WARN：`Server error: … - <body>`；解不開的 frame 在 ERROR），binary 的預設 log filter 因此加了 `async_openai=off` | `fault_taint::the_default_log_filter_keeps_provider_text_out_of_the_log`（前置條件：沒有這條 directive 時確實有偽造的行；有時只有 sealed 行帶識別字串） |
| JSON extractor 的拒絕文字（serde 會寫出 `expected struct AgentRequest` 並回顯 body）換成每種拒絕一句固定文字（`json_rejection_message`），兩端點群相同 | `fault_taint::a_malformed_request_body_is_request_invalid_without_type_names_or_body_echo` |

**code 怎麼選**（`seal` 呼叫點的決定）：

| 失敗 | code | HTTP（非串流）|
|---|---|---|
| LLM 呼叫失敗：HTTP 錯誤、frame 解不開、連不上、沒有 choice、被截斷、被內容過濾、串流無結束；MCP 工具連續失敗；stage 缺必要產物（`MissingArtifact`）、模型叫了沒授權的工具（`UnknownTool`）、stage 步數用完 | `upstream.error` | 502 |
| 權限允許，但需要的工具不在這次 request 的快照裡（`authz::decide`） | `upstream.source_unavailable` | 503 |
| pipeline 建構失敗（三個 selector 共四處、`/v1` 兩處）、未知 pipeline、stage 收到不接受的 payload（`Mismatch`）、pipeline 結束時不是 `Final`（`/v1` 與 SSE 路由都是）、pipeline task panic、async-openai 的 request／message builder 拒絕、OpenAI sub-router 的非逾時 middleware 錯誤 | `server.internal` | 500 |
| runtime prelude 失敗（audit sink 等）、`PermissionDegraded` audit 寫入失敗 | `server.unavailable` | 503 |

串流端點（`/agent/stream`、`/ss-chat/stream`、`/ss-report`、`/v1` 的 `stream=true`）在 header 送出後失敗時一律是 `200` + 帶 code 的 frame／error 物件；在 header 之前（建構、prelude、授權 audit）失敗時與非串流相同。

SSE 路由的 event channel 是有損的（`try_send`），所以 stage 的 `Error` event 可能被丟掉。channel 關閉後
handler 讀 pipeline task 自己的結果補上**唯一**的終結 frame：被丟掉的 `Error`（同一個 fault、同一個
ref）、task panic、不是 `Final` 的結束，各補一個 sealed `error` frame 與一筆 `ResponseFailed`；已經送出
`done` 或 `error` frame 就不補。已知缺口：`Final` 的 `Finished` event 被丟掉時，client 收不到 `done` 也
沒有 audit（未處理）。由 `server::handler::tests::sealed_exits` 經真的 handler 本體固定。

詳見 [runtime error](./runtime-error.md)。

### 錯誤格式化 ratchet

`scripts/check-error-format.sh`（CI：`.github/workflows/runtime.yml` 的 `error-format-ratchet` job，先跑 `--self-test` 再掃）掃
`src/server/`、`src/agent/`、`src/mcp_client.rs`、`src/mcp_fleet.rs`、`src/tool_catalog.rs`、`src/boot.rs`、`src/fault.rs` 的非測試程式碼
（略過註解、`#[cfg(test)]` 項目與 `tests.rs`），找出把錯誤格式化成文字的地方：格式字串裡任何帶 `#` 的 placeholder（`{e:#}`、`{:#?}`）、
引數名像錯誤（`e`、`err`、`error`、`source`、`cause`、`rejection`、`panic`、`join`，或以 `_err`／`_error` 等結尾）的 `?` placeholder（`{err:?}`），
以及 tracing 的 `?err` 簡寫。這些只准出現在 `seal(…)`、`log_detail(…)`、`log_field(…)` 的引數裡。**允許清單是空的**：命中一律失敗。
它是後備的絆線，不是證明：見「不保證的事」。

### 不保證的事

下列各項沒有型別或測試強制；寫在這裡，免得被當成保證。

- `&'static str` 擋得住的是「直接把執行期字串放進去」：一個 `OnceLock<String>`（或 `Box::leak`）就能把執行期文字變成 `&'static str` 塞進
  `AppError::BadRequest` 之類的位置，編譯照過。那些 `compile_fail` doctest 是絆線。
- `compile_fail` doctest 以**外部 crate** 的身分編譯：crate 內把欄位或建構子改成 `pub(crate)`，沒有測試會發現。
- 錯誤格式化 ratchet 是以名字判斷的啟發式：把錯誤綁到不像錯誤的名字（`let x = err;`）、或用 `%e`（Display）而不是 `{e:#}`／`?e`，它都看不到；
  `#` 在註解或字串字面值裡的寫法若騙過它的簡單 tokenizer 也一樣。真正的保證是上面那些型別。
- `clippy.toml` 若被刪掉，只有 gate 的 clippy 那一步會發現。
- `ToolCatalog::mcp_tool` 沒有 production 呼叫端（只有自己的測試用它），它的行為沒有被任何 production 路徑依賴。
- MCP 這一側的不保證項目（上游 message 刻意放行給模型、server 慣例原樣進 prompt、前綴名對模型行為的影響、log 相關、supervisor panic 等）見
  [mcp_client · 不保證的事](./mcp-client.md#log)。

## Timeout

分兩組，因為 `merge` 會保留各 sub-router 自己的 layer（`route.rs` 有
`per_group_timeout_layers_survive_a_merge` test 固定此行為）：

| Group | 值 | 逾時 body |
|---|---|---|
| standard | 120 s | 空 |
| OpenAI | 600 s | OpenAI envelope（經 `HandleErrorLayer`） |

兩者都只限制 handler 建立 Response 之前，**不限制**已回傳 Response 的 SSE body。
SSE channel 為有界但有損（`try_send`），cancellation gaps 見
[`/agent/stream`](../endpoints/agent-stream.md)。

## 相關
- 每個端點細節 → [端點總覽](../endpoints/index.md)
- sub-agent pipeline → [agent](./agent.md)
- runtime 編排 → [turn](./runtime-turn.md)
- 共享狀態 `AppState` / `AppRuntime` → [專案主體 · 啟動與組裝](../index.md#4-啟動與組裝top-level-接線)
