# 模組：`mcp_client`

> ← 回 [模組總覽](./index.md) ｜ [專案主體](../index.md)
>
> **Source**：[`src/mcp_client.rs`](../../../src/mcp_client.rs)（“The rmcp **client** side of the agent”）

## 職責
datacenter MCP server 的 rmcp **client**：以 HTTP transport 連線、執行 MCP `initialize` 握手、探索可用工具、轉發 tool call。

## 關鍵項
- `McpClient` —— 連線 + 握手。
- `McpHandle` —— 共享給 handler/orchestrator 的 peer handle（存於 `AppState`）。
- 握手期間 server 回傳 `instructions`（跨工具慣例），被附加到每個 system prompt（見 [appstate · generation_config](../index.md#4-啟動與組裝top-level-接線)）。

## 連線設定
- `DATACENTER_MCP_URL`（環境變數，指向 server 的 `/mcp` 端點）。
- `config/config.toml` 的 `[mcp].tool_call_timeout_ms`：單次 `tools/call` 的時限（毫秒，非零；table 或 key 缺席時為 `60000`）。時限到時該次呼叫以 `ToolFailureKind::Timeout` 失敗。時限是 `McpClient::connect_http(url, &McpConfig)` 的必要參數，預設值只存在 `McpConfig::default()`：`src/main.rs` 與 eval CLI（`src/runtime/eval/runner.rs`）傳 `&app_config.mcp`，`tests/`、`examples/` 傳 `&McpConfig::default()`；少傳就編譯不過；但傳錯值（例如在 `main.rs` 傳 `&McpConfig::default()`）照樣編譯、也沒有測試會發現，見「不保證的事」。握手與 `tools/list` 不在這個時限內。解析由 `config::tests::mcp_tool_call_timeout_defaults_overrides_and_rejects_zero`、`shipped_config_declares_the_mcp_tool_call_timeout`、`app_config_load_carries_a_non_default_mcp_timeout` 驗證；精度（一次掛住的呼叫在 `[時限, 3×時限)` 內失敗，測試用 1 秒時限）與 log 的 `detail` 記下時限的毫秒數，由 `mcp_error_taint::a_hung_upstream_times_out_as_timeout_and_leaks_nothing` 驗證。
- 這是**單次呼叫**的時限，不是整個 stage 或整輪的時限。上游一直掛住時，一個 report stage 最壞要 (授權的資料工具數 + 1) × 時限才失敗：每支工具各逾時一次被 `Rejected`，同一支工具第二次失敗才是致命的（六支工具、預設 60 秒時是 7 × 60 秒）。由 `mcp_error_taint::a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls` 釘住。在 rmcp 0.17 上，這七次裡只有第一次真的送到上游，後面六次卡在 client 的 worker 裡（見「不保證的事」的 wedge）；逾時時也不送 `notifications/cancelled`。legacy 迴圈（`llm_connector::agent`）沒有「第二次失敗致命」的規則，也沒有 stage 層級的失敗上限：最多 16 輪（`MAX_ITERATIONS`），每輪執行模型要求的所有工具呼叫，每次失敗最多耗一個時限。
- 外層的請求時限（`src/server/route.rs`）：非串流的 `/v1/chat/completions` 整個請求 600 秒；其他標準路由 120 秒。這兩個時限只管到回應 header：串流路由（`/agent/stream`、`/ss-chat/stream`、`stream: true` 的 `/v1/chat/completions`）立刻回 SSE handle，之後的串流沒有任何整體時限。
- rmcp 0.17，client-only、HTTP-only transport，版本與 server 對齊。
- `src/runtime/eval/runner.rs` 的 eval CLI 會**另外獨立建立一條 MCP 連線**（自己呼叫 `McpClient::connect_http` + `server_instructions()`），不透過 `AppState.mcp`；非本文件描述的主連線路徑，需注意兩者設定需保持一致。

## Tool result semantics

`call_tool_text` 只把 call failure（transport、JSON-RPC error、逾時）回 `Err(ToolCallError)`。若 MCP response `is_error == true`，它會記一筆 WARN（`MCP tool reported an error result`，`tool=` 一樣跳脫、限長）但仍回 `Ok(text)`，讓模型有機會用錯誤文字自我修正；這段文字是工具輸出，與一般結果同等信任，**原樣**交給模型（不遮 URL、不限長、不清控制字元）。由 `mcp_error_taint::an_is_error_result_is_ok_with_one_warning_and_no_forged_line` 驗證（回 `Ok` 且等於結果文字、恰好一筆 WARN、惡意工具名造不出假 log 行）。下游 `llm_connector` 對所有 `Ok(text)` emit `ToolResult { ok: true }`，因此目前 audit 的 tool success 可能不符合 MCP semantic status。

## 工具呼叫的錯誤邊界

`call_tool_text` 的失敗型別是 `ToolCallError`，不是 rmcp 或 `anyhow` 的錯誤。下列每一條都標了強制它的型別或測試；沒有標的就不是保證。

| 不變量 | 由什麼強制 |
|---|---|
| `ToolCallError` 沒有 `Display`、沒有 `std::error::Error`：`?` 轉不成 `anyhow::Error`，`anyhow::Error::from(err)`、`format!("{}", err)`、`format!("{:#}", err)` 都編譯不過 | `src/mcp_client.rs` 的 `compile_fail` doctest（各配一支只少違規那一行、能編譯的對照組）；`cargo test --doc mcp_client` |
| **crate 外**的程式無法建構 `ToolCallError` 與 `UpstreamMessage`、也讀不到私有欄位：struct literal、`ToolCallError::new`、`UpstreamMessage::from_protocol_error`、`err.upstream`、`msg.text` 都編譯不過；`UpstreamMessage` 也沒有 `Display`。**crate 內**（`mcp_client` 模組外的其他模組）靠的只是一般的 Rust 私有性：把欄位或建構子改成 `pub(crate)` 照樣編譯，**沒有測試會發現**（doctest 是以外部 crate 的身分編譯的） | 同上，各一對 `compile_fail` 與對照組（每支都轉成一般 doctest 確認過只在違規那一行失敗：E0451、E0624、E0616、E0277）——只證明 crate 外 |
| 錯誤值裡只有封閉的 `ToolFailureKind`、一個 `ErrorRef`、以及（只有 JSON-RPC error 才有的）`UpstreamMessage`；**型別沒有擋住 transport 文字**：`UpstreamMessage` 內部是 `String`，模組內的程式可以放任何字串進去；`classify` 只在 `ServiceError::McpError` 時建它，這一點由測試強制：`mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind`（每個 arm 斷言 `upstream.is_some()` 恰好等於「是 `McpError`」）、`a_reqwest_timeout_on_an_open_connection_is_timeout`、`a_refused_reqwest_connect_is_unreachable`（真的 reqwest 錯誤，`upstream.is_none()`）、`a_call_timeout_carries_no_upstream_message`（走 `fail` 的逾時路徑，真的 transport） | `mcp_error_taint` 各失敗模式測試（連線被拒、500、401、掛住、壞 JSON、JSON 本體的 500、session 失效、連線中斷：tool message 都不含 URL 識別字串、`reqwest`、`rmcp::`、`http`）；`mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind` |
| `{:?}` 不會印出上游 message：`ToolCallError` 的 `Debug` 是手寫的，印 kind 與 ref；`UpstreamMessage` 沒有 `Debug`，`format!("{:?}", &msg)` 編譯不過 | `mcp_client::tests::debug_never_shows_the_upstream_message`（含 kind、含 ref、不含 message）；`UpstreamMessage` 的 `compile_fail` doctest 與對照組 |
| rmcp 錯誤的分類只在 `mcp_client::classify` 一個函式裡做；分不出來的歸 `Unclassified`，原文不帶出去。reqwest 錯誤：`is_timeout` → `Timeout`、`is_connect` → `Unreachable`（兩者都是的錯誤——連線逾時——先判 timeout，這個順序**沒有**測試釘住：找不到離線、可重現的方法讓 reqwest 產生這種錯誤） | `mcp_client::tests::a_reqwest_timeout_on_an_open_connection_is_timeout`、`a_refused_reqwest_connect_is_unreachable`、`each_rmcp_error_arm_maps_to_its_kind`；`mcp_error_taint::*` |
| `model_text(tool)` 是每個 kind 一句固定句型，只內插工具名、ref、JSON-RPC code、截長的上游 message。只有 `-32602`（invalid params）會叫模型改參數、不要用同樣參數重試；其他 code 是中性的一句（可以再叫一次，只有 message 說是參數問題才改參數），同樣帶 code 與 ref。每個 kind 的句子不含別的 kind 的關鍵句 | `mcp_client::tests::every_kind_has_a_fixed_template_naming_the_tool_and_the_ref`、`only_invalid_params_tells_the_model_to_correct_its_arguments`、`exactly_invalid_params_gets_the_correct_the_arguments_sentence`（-32700、-32600、-32601、-32603、-32000 等都不給改參數那句）、`each_kind_says_only_its_own_thing`；措辭由 `the_model_text_of_every_kind_is_exactly_the_golden_sentence` 逐字釘住（Unreachable、Timeout、Unclassified、-32602 有／無 message、其他 code 有／無 message），改措辭必須同時改那份 golden；清洗後是空字串（或只剩空白）的上游 message 不產生 `The server's message: ""` 那一句（`an_empty_upstream_message_adds_no_clause`）；`mcp_error_taint::*`（每個失敗模式的 tool message 都不含 URL 的識別字串、`reqwest`、`rmcp::`、`http`） |
| 上游 JSON-RPC error 的 `message`：先在原文上把 `scheme://…` 片段換成 `[redacted-url]`（`://` 對上之後，片段只在 ASCII 空白處結束，所以 `://` **之後**的控制字元、bidi 字元、U+00A0 之類的 Unicode 空白切不斷它；`://` 之內或之前的字元見「不保證的事」），再把 `is_unsafe_char` 的字元換成空白（明列的範圍，就只有這些：C0/C1 控制字元（U+0000–U+001F、U+007F–U+009F）、U+061C、U+200B–U+200F、U+2028–U+202E、U+2060–U+2069、U+FEFF、U+E0000–U+E007F；範圍外的不可見字元如 U+00AD、U+034F、U+115F、U+180E、U+206A、U+3164、U+FFF9、U+E0100 照樣通過），再截到 `UPSTREAM_MESSAGE_MAX_CHARS`（500 字元，以字元計、切在字元邊界；剛好 500 個多位元組字元不算截斷），`data` 丟掉；它只能從 `model_text` 出去（`UpstreamMessage` 沒有任何 accessor、`Display`、`Debug`） | `mcp_client::tests::upstream_message_is_truncated_on_a_char_boundary_and_data_is_dropped`、`upstream_message_has_no_control_or_bidi_characters_and_no_urls`、`the_unsafe_set_is_exactly_the_documented_ranges_on_both_paths`（對全部 Unicode scalar value 比對 `is_unsafe_char` 與測試裡獨立寫的範圍清單；每個範圍的每個成員在 model 與 log 兩條路徑都被處理；範圍外的鄰居原樣通過）、`a_control_format_or_unicode_space_after_the_scheme_separator_does_not_split_a_url`、`upstream_message_cap_is_500_chars_counted_in_chars`、`mcp_error_taint::a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error` |
| `summary()` 回 `&'static str`，所以它帶不了執行期文字 | 型別本身 |
| `agent::tools::McpTool` 第二次失敗的 `AgentError::Capability` 恰好是 ``mcp tool `<MCP 上的工具名>` failed 2 times: <summary()> (error ref <ref>)``，不含別的；HTTP 回應與失敗 audit 帶的是同一句。**這一條是測試擋的，不是型別擋的**：`model_text()` 回 `String`，放進 `AgentError` 型別上是允許的 | `mcp_error_taint` 的 `tool_level`（每個失敗模式都以錨定的 regex 比對整句）、`the_rejection_names_the_advertised_tool_not_the_wire_name`（廣告名與 MCP 名不同時，致命句用 MCP 名）、`assert_handler_run_clean`（回應本體與 audit 帶同一句）；`mcp_error_taint::a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact`（SSE、OpenAI 錯誤物件、audit 都不含上游 message）、`an_unreachable_mcp_leaks_nothing_into_the_sse_error_frame_or_audit`、`..._openai_error_object_or_audit`、`..._streamed_openai_error_or_audit` |
| 完整錯誤鏈（含 reqwest 錯誤的 `source()` 鏈，例如 `Connection refused`；JSON-RPC error 時含 `data` 成員）在 `mcp_client` 內連同 `error_ref` 記**恰好一筆** WARN log（`MCP tools/call failed`，帶 `tool=`、`kind=`、`error_ref=`，`kind=` 的值就是回傳的 kind，`detail` 非空；逾時時 `detail` 記下時限的毫秒數；JSON-RPC error 時 `detail` 含 `data` 成員，而模型與所有 handler 產物都不含）。`tool` 也是外來輸入（legacy 迴圈傳的是模型給的名字），和 `detail` 一樣跳脫、限長（200 字元，超過時以 ` …[cut]` 結尾）。記之前把所有 `scheme://…` 片段（任何 scheme、文字裡每一個）整段換成 `[redacted-url]`（不拿 config 的 URL 做字串比對：reqwest 印的是正規化過的 URL），控制字元與 bidi 字元以 `\u{…}` 跳脫，長度上限 `LOG_DETAIL_MAX_CHARS`（2000 字元，超過時以 ` …[cut]` 結尾）；對外產物上的 ref 能在那一筆 log 找到 | `mcp_client::tests::redaction_replaces_normalized_and_raw_url_shapes_wholesale`、`redaction_covers_every_url_in_the_text_and_any_scheme`、`the_log_detail_is_one_bounded_line`；`mcp_error_taint` 各測試的 `assert_log_correlates`（每個 ref 恰好一行 detail）、`connection_refused_after_the_handshake_leaks_nothing`（detail 含 `refused`）、`a_hostile_json_rpc_message_cannot_forge_or_flood_a_log_line`、`a_hostile_tool_name_cannot_forge_a_log_line`、`a_hung_upstream_times_out_as_timeout_and_leaks_nothing`（`detail` 含時限）；`detail_line`（level 是 `WARN`、三個欄位都在）；`tool_level` 的 `assert_logged_kind`（`kind=` 等於回傳的 kind）；`a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error`（detail 含 `FAKE_MCP_ERROR_DATA`，`Rejected.reason` 與致命錯誤不含）、`a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact`（模型、回應本體、audit 都不含）；`mcp_client::tests::a_logged_tool_name_is_cut_at_200_chars`、`mcp_error_taint::a_long_tool_name_is_cut_in_the_log_line`（5000 字元的工具名在 `tool=` 只剩 200 字元加 ` …[cut]`） |
| `agent::tools` 自己的 warn log 只記 kind 與 ref，不記 `model_text`。**只有 `agent::tools` 是這樣**：`agent::payload` 在 stage 用完步數時以 WARN 記下 `rejections`，裡面就是 `Rejected.reason`，也就是 `model_text`（含清洗過的上游 message） | `mcp_error_taint` 的 `assert_log_correlates`（`agent::tools` 的行不含 `returned NO data`）；`agent::payload` 的行沒有測試約束 |
| `Rejected.reason` 用的是對模型廣告的工具名，不是 MCP 上的名字 | `mcp_error_taint::the_rejection_names_the_advertised_tool_not_the_wire_name` |
| 連線成功的 log 只記端點的 origin（`scheme://host:port`），不記路徑與 query | `mcp_error_taint` 的 `assert_log_correlates`（本 crate 的 log 行不含 URL 的識別字串） |

測試位置與指令：`cargo test --lib mcp_error_taint`（in-crate，因為 handler 層要用 `#[cfg(test)]` 的 `test_support`）。假 server 是 `test_support::FakeMcpHttp`，走真的 HTTP transport，URL 路徑與 `token` query 各放一個隨機識別字串，有 `…/mcp`、`…/mcp/`、`localhost` 三種形狀；「預設 port」那一種無法在 loopback 上握手，改由 `mcp_client::tests::a_real_reqwest_error_for_a_default_port_url_is_classified_and_redacted` 用真的 reqwest 錯誤驗；它斷言的是 `redact_urls(&error_chain(&err))`——依 `classify` 的做法重組出來的字串，不是實際寫出的 log 行——以及 `model_text`、`summary()`、`{:?}` 不含路徑、`reqwest`、`http`。

失敗模式 × 產物的覆蓋並不完整：連線被拒（SSE、OpenAI、串流 OpenAI）、JSON-RPC error（SSE、OpenAI）、HTTP 500（SSE）、掛住（OpenAI）一路驅動到真的 handler 與 audit；401、壞 JSON、session 失效（以及 JSON 本體的 500、讀完就斷線）只驅動到工具層（`call_tool_text`、`Rejected.reason`、`AgentError`）。handler 層對它們成立是**推論**：handler 只看得到 `AgentError`，而工具層已斷言 `AgentError` 的每種渲染都乾淨。

rmcp 0.17 上實際分類結果（由 `mcp_error_taint` 的測試斷言）：連線被拒 → `Unreachable`；HTTP 500、401、session 失效（404）而本體是 `text/plain` → `Unclassified`（0.17 不帶出 HTTP status，只看得到非預期的 content type）；HTTP 500 而本體是 `application/json` 的 `{"error": …}`，或 `application/json` 但內容壞掉 → `Timeout`（0.17 把任何 `application/json` 回應當成「已接受」，解析不出 JSON-RPC 訊息就一直等；`http_500_with_a_json_body_ends_at_the_timeout_and_leaks_nothing`、`a_malformed_json_body_ends_at_the_timeout_and_leaks_nothing`）；server 讀完請求就斷線 → `Unclassified`（`a_connection_closed_without_an_answer_leaks_nothing`）；掛住 → `Timeout`；JSON-RPC error → `Protocol { code }`。`ServiceError::Timeout`、`TransportClosed` 與 transport 的 `Io`、`TransportChannelClosed` 的對應由 `mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind` 驗證。

**不保證的事：**
- rmcp 自己的 log（target `rmcp::…`，含 WARN/ERROR 與 TRACE）會印出完整 URL，包含 query string。這不在本模組控制內。
- 握手失敗的 error context 與 `src/main.rs` 的 startup banner 仍包含 raw MCP URL（operator 端）。URL 若含 credential/query parameter 會出現在那裡。
- `ToolOutcome::Rejected { reason }` 仍是 `String`；MCP 錯誤進不去的是錯誤鏈，不是任意字串。
- 非 MCP 的錯誤（pipeline 建構、LLM）仍以 `{e:#}` 進 HTTP 回應與 audit（`refactor-plan.md` B6、B7，T3 處理）。
- `main.rs` 或 `runner.rs` 若傳 `&McpConfig::default()` 而不是載入的 `&app_config.mcp`，照樣編譯，也沒有任何測試會發現（`main.rs` 沒有測試模組）。T5 把開機流程搬進 library 後補上。
- 遮蔽只認 `scheme://…`：沒有 scheme 的 host/path、percent-encoded 的 URL 不會被遮。
- `://` 之內或之前若有任何字元（`http:\u{0}//…`、`http\u{200b}://…`、JSON 跳脫的 `http:\/\/`、全形的 scheme），整段根本不會被認成 URL，不會遮。URL 裡若有 ASCII 的 tab 或換行，片段在那裡結束，後半段（可能含 query）留在文字裡。
- 測試環境的依賴：設了 `HTTP_PROXY` 而沒有 `NO_PROXY` 時，`mcp_error_taint` 的測試會（很快地）失敗——rmcp 0.17 自己建 reqwest client，會走 proxy，連不到 loopback 上的假 server。跑這些測試時要清掉 proxy 變數或把 `127.0.0.1,localhost` 放進 `NO_PROXY`。
- **已知、既有的限制（T2 必須關掉）：一次卡住就整條 handle 卡死。** rmcp 0.17 的 streamable HTTP worker 一次只送一個 POST，要等到回應 header 才處理下一個（讀碼：worker 迴圈裡直接 `await` `post_message`，reqwest 也沒設時限）。我們的時限只丟掉我們自己的 future，不會中止 rmcp 的請求，也不送 `notifications/cancelled`。所以**任何**在回應 header 之前的停頓——上游程序停住、連線被黑洞、proxy 卡住——不論 server 是 JSON 還是 SSE 模式，都會讓 worker 卡在那個 POST 裡，直到那個 POST 自己死掉為止；這段期間同一個 handle 上的每一次呼叫都送不出 client，只會各自逾時，即使上游已經恢復。由 `mcp_error_taint::characterisation_one_hung_call_wedges_the_handle_after_the_upstream_recovers` 釘住（健康 → 掛住、逾時 → 上游恢復 → 再三次全是 `Timeout`，上游收到的 `tools/call` 次數不變）；T2 修好後這支測試要翻轉。
  - SSE 模式唯一避開的是「排在慢但會回答的呼叫後面」：header 立刻回，結果走 SSE，所以不會因為前一支呼叫慢而排隊。datacenter MCP 用 rmcp 0.17 `StreamableHttpService` 的預設（`stateful_mode: true`、`json_response: false`），屬於這一種。
  - JSON 模式的 server（回 `application/json`，header 要等結果算完才送）連慢但健康的呼叫都會排隊：時限從呼叫進佇列時就開始算，排在後面的呼叫可能還沒送出就逾時。由 `mcp_error_taint::characterisation_concurrent_calls_queue_behind_a_json_mode_server` 記錄（三支並行、各 1 秒、時限 1.5 秒：一支成功，另外兩支 `Timeout`；結果排序後比對，不斷言是哪一支）。
- 沒有整輪或整個 stage 的 MCP 時限（最壞情況與外層請求時限見「連線設定」）。

Target behavior見 [PRD FR-007/FR-009](../prd.md)。

在PRD FR-013的target architecture中，`McpHandle`只能由Capability Gateway/Tool Hub持有，不得注入Final LLM port或Evidence Pack；MCP結果先被Evidence Hub正規化、標provenance/freshness/classification後才進Prompt Builder。

## 相關
- 工具被誰呼叫 → [llm_connector · agent loop](./llm-connector.md)
- 工具集 / instructions 存放 → [appstate](../index.md#4-啟動與組裝top-level-接線)
