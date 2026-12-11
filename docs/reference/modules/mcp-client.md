# 模組：`mcp_client`

> ← 回 [模組總覽](./index.md) ｜ [專案主體](../index.md)
>
> **Source**：[`src/mcp_client.rs`](../../../src/mcp_client.rs)（單一 session 的 rmcp client）、[`src/mcp_topology.rs`](../../../src/mcp_topology.rs)（宣告與環境變數）、[`src/mcp_fleet.rs`](../../../src/mcp_fleet.rs)（supervisor）、[`src/catalog_router.rs`](../../../src/catalog_router.rs)（依 Falcon host 選組）、[`src/tool_catalog.rs`](../../../src/tool_catalog.rs)（工具目錄與 grant 檢查）、[`src/boot.rs`](../../../src/boot.rs)（開機順序）、[`src/logging.rs`](../../../src/logging.rs)

## 職責
本頁涵蓋 MCP 的整條路：設定宣告哪些 server（`mcp_topology`），每台一個 supervisor 維持連線與工具清單（`mcp_fleet`），
把各台的工具合成一份 `{server}__{tool}` 目錄、以快照發給 request（`tool_catalog`），以及單一 session 的 rmcp
**client**（`mcp_client`：HTTP transport、`initialize` 握手、`tools/list`、`tools/call`、錯誤分類）。

## 設定與環境變數契約

operator 要設的東西只在這一處說明。

`config/config.toml`：

```toml
[mcp]
tool_call_timeout_ms = 60000      # 選填，非零；預設 60000
retry_backoff_max_ms = 30000      # 選填，非零；預設 30000
refresh_interval_ms  = 300000     # 選填，非零；預設 300000（5 分鐘）

[mcp.servers.datacenter]          # 每台 server 一個 table；至少一台
url_env   = "DATACENTER_MCP_URL"  # 必填：放 URL 的環境變數「名字」
token_env = "DATACENTER_MCP_TOKEN" # 選填：放 bearer token 的環境變數「名字」
```

規則（每一條違反都讓開機以一行 `config_error:`／`env_error:` 中止，訊息只帶 config 裡的名字，不帶 URL 或 token 的值）：

- **server 名稱**：1–16 個小寫 ASCII 字母、數字與單一底線；字母開頭、不以 `_` 結尾、不含 `__`（工具名
  `{server}__{tool}` 才能在第一個 `__` 切開）。
- **`url_env`** 是大寫字母、數字、`_` 組成、字母開頭、以 `_MCP_URL` 結尾的變數名；**`token_env`** 同樣規則、以
  `_MCP_TOKEN` 結尾。兩台 server 不能共用同一個變數。寫的是變數的**名字**，不是值（貼了 URL 進來會被拒，訊息不回顯寫了什麼）。
- **URL 值**：`http://` 或 `https://` 的絕對 URL，**不得**帶 `user:password@`（credential 放 `token_env`）。
- **token 值**：可列印 ASCII，不含空白、`"`、`\`；只放 token 本身，不要加 `Bearer ` 前綴。它以
  `Authorization: Bearer <token>` 送出，只送往那台 server 的 origin（只跟隨同源的 `307`／`308`）。
- 空字串或只有空白 = 沒設。宣告了卻沒設 → `env_error: … is unset or blank`；值不是 UTF-8 也是錯誤。
- **沒人用的 MCP 變數讓開機中止**：環境裡任何名字以 `_MCP_URL` 或 `_MCP_TOKEN` 結尾（**不分大小寫**）、值不是空白、
  卻沒有任何宣告使用它的變數，都是錯誤。這是為了讓「server 從 config 拿掉了、URL 還留在環境裡」或
  「變數名打錯」在開機時就被看到，而不是被靜靜忽略。只剩空白值的不算。
- 環境變數在 `main` 載入 `.env` **之後**整份讀一次（`EnvView::from_process`）。**eval CLI 不載入 `.env`**：跑 live eval
  前要在 shell 裡 export（見 [eval](./runtime-eval.md)）。
- grants（`[insight.grants]`、`[report.grants]`、`[ss_chat.grants]`、`[ss_report.grants]` 四段都必須存在）裡的 MCP 工具
  一律寫 `{server}__{tool}`，前綴必須是宣告過的 server；不支援萬用字元；內建的 `emit_chart`、`emit_report`、
  `emit_ss_report` 不加前綴。開機只做這些**靜態**檢查，不比對 server 實際列出的工具（見下方「開機順序」）。
- `[mcp].tool_call_timeout_ms`：一次 `tools/call` 的時限，也是開機等 MCP 的期限、每次 `tools/list` 的時限、關閉每個 session 的時限；
  HTTP client 的 read timeout 是它加 5 秒。
- **開機最久多久**：server binary 等 MCP 最多一個 `tool_call_timeout_ms`（到期就以已 ready 的 server 開始服務）。
  eval CLI 要每台都 ready；有一台失敗就立刻結束（沒有失敗則在期限結束），再關掉已開的 session（每個也以同一時限為界），最壞約 2 × `tool_call_timeout_ms`。
- `RUST_LOG` 見下方「log」。

## 依 Falcon 環境分組

一台 server 可以不寫 `url_env`，改成每個 Falcon host 各寫一個端點：

```toml
[mcp.servers.datacenter.by_falcon_host]
"https://dev.hdre-eomc.com"   = { url_env = "DATACENTER_DEV_MCP_URL" }
"https://stage.hdre-eomc.com" = { url_env = "DATACENTER_DEV_MCP_URL" }
"https://rt.hdre-eomc.com"    = { url_env = "DATACENTER_MCP_URL" }
"https://hdre-eomc.com"       = { url_env = "DATACENTER_MCP_URL", token_env = "DATACENTER_MCP_TOKEN" }

[mcp.servers.starcharger_eng.by_falcon_host]
"https://dev.hdre-eomc.com"   = { url_env = "STARCHARGER_ENGINEERING_MCP_URL" }
"https://stage.hdre-eomc.com" = { url_env = "STARCHARGER_ENGINEERING_MCP_URL" }
"https://rt.hdre-eomc.com"    = { disabled = true }   # 這個環境沒有這台 server
"https://hdre-eomc.com"       = { disabled = true }
```

- **二擇一**：同一台 server 寫了 `url_env` 又寫 `by_falcon_host`，或兩個都沒寫 → `AmbiguousEndpoint`／`NoEndpoint`，開不起來。
  `disabled = true` 的 entry 不能再帶 `url_env`／`token_env`。
- **要涵蓋每個允許的 host**：`by_falcon_host` 必須列出 `[identity].allowed_base_urls`（或 `FALCON_API_ALLOWED_BASE_URLS`）的每個 host，
  預設 host（`FALCON_API_BASE_URL`）也算；少一個 → `MissingHostMapping { server, host }`，開不起來。列了但不在允許清單的 host 只記警告
  （出貨設定的本機 stub `http://127.0.0.1:8787` 在部署時就是這種）。host 的寫法照 `normalize_base_url` 正規化，重複的 host → `DuplicateHost`。
- **分組**：每個 host 解析後得到一組 `(server, URL, token)`；集合相同的 host 共用一組連線（一個 `McpFleet`），叫做一個 variant。
  出貨設定所有環境都指向 `DATACENTER_MCP_URL`，只有一組，行為跟只寫 `url_env` 一樣。某個 host 所有 server 都 `disabled` → `EmptyVariant`。
- **選組**：問答路由用身分層驗過的 Falcon host 選組（`AppState::tool_catalog_for`），一個 turn 只取一份快照。找不到組就 fail closed
  （`server.internal`），**絕不**退回預設組；組裡沒有需要的工具 → `503 upstream.source_unavailable`。
- **歡迎詞**：每組各自在背景產生；`/greeting` 依選到的 host 取那組的歡迎詞。
- **觀察**：`/ready` 的 `mcp_variants` 列出每組（見 [`/ready`](../endpoints/ready.md)）；fleet 的 log 帶 `mcp_variant=<label>`，
  問答 pipeline 的 log 與 audit record 帶 `falcon_host`（去掉 scheme 的 host，例如 `rt.hdre-eomc.com`，不寫 URL）。
- **eval**：`boot::start_mcp_all_ready` 只接受一組；設定分成多組時，live eval 改用 `boot::start_mcp_default_variant`，只連
  `FALCON_API_BASE_URL` 那組。

測試：`mcp_topology::tests`（分組、涵蓋、二擇一、`disabled`、出貨設定只有一組）、`catalog_router::tests`、
`boot::tests::each_variant_routes_to_its_own_upstream`、`env_routing::*`（rt 請求只打 rt 組、不退回預設組、SSE 路由、log／audit 的 host、
`/ready`、歡迎詞）。

規則與錯誤字句由 `mcp_topology::tests` 釘住（每一種 `TopologyError`、大小寫不分的未使用變數、空白即未設、userinfo URL、token 字元集、
兩種角色的 `InvalidVariableName` 全文、`EnvView::from_process` 讀到整份行程環境）；grant 檢查由 `tool_catalog::tests`（`check_grants`）與
`boot::tests` 釘住。

## 開機順序（boot）

`boot::start_mcp_variants`（server binary，每組一個 fleet、並行啟動）／`boot::start_mcp_all_ready`（eval CLI live 模式，單組），同一條路：

1. `check_grants`：上面的靜態 grant 規則。
2. `Topology::resolve_variants`（server binary）／`Topology::resolve`（單組入口）：上面的宣告與環境變數規則，以及依 Falcon host 分組。
3. `McpFleet::start`：每台 server 並行連線並 `tools/list`，全部共用**一個**期限（`tool_call_timeout_ms`），最壞是一台的時間，不是加總。

只有 1、2 的設定錯誤會中止 server binary 的開機。上游的狀態不會：`StartMode::Degraded` 在每台的第一次嘗試都結束、或到期限時返回，
沒好的那幾台記一筆 `MCP server not ready at start; serving without it and retrying`，由 supervisor 繼續重試；每個被授權卻不在目錄裡的工具記一筆
`granted MCP tool unavailable; a request that needs it is answered upstream.source_unavailable`（帶 `server`、`tool`、`cause`）。
`StartMode::AllReady`（eval）維持全有或全無：第一台失敗、或到期限，fleet 關閉後回 `FleetError`
（`mcp_error: MCP server `<name>` failed at connect|tools/list (detail in the log under <ref>)`，或
`mcp_error: MCP server `<a>`, `<b>` not ready (handshake and tools/list) within <ms> ms`；全文由
`mcp_fleet::tests::a_fleet_errors_text_names_the_stage_the_servers_and_the_ref_exactly` 釘住）。

啟動失敗的 log 是一行 `MCP server failed to start`（`server`、`stage`、`error_ref`、`detail`）；`detail` 先走與 `tools/call` 失敗相同的允許清單，
再把 URL 遮掉、把 token 的原文與 percent-encoded 形式換掉（`failure_detail`）。

## 星舟工程試接

使用既有 `--config` 指定試接用設定檔，在保留 `[mcp.servers.datacenter]` 的同時加上 `[mcp.servers.starcharger_eng]`，其 `url_env` 使用 `STARCHARGER_ENGINEERING_MCP_URL`。只有端點需要 bearer 時才宣告 `token_env = "STARCHARGER_ENGINEERING_MCP_TOKEN"`。兩個變數如有宣告，一律在 Agent 執行期注入。

啟用後，Agent 將固定七支唯讀工具加到 Insight，並只授權星舟工程 `hdrenewables:elecsvc:starcharger:engproj`。營運 HTML、SS 與共用 greeting 都不取得工程工具。第一階段驗收範圍是以 `SC` 加四位數查單站、同一 session 的指稱式追問，以及無工程權限時的零工具、零模型呼叫。曖昧追問只重用同一使用者最近一輪經授權的站點編號，每輪都重新驗權。

未指定期間時，工程工具沿用 MCP 的預設期間，Agent 會移除模型填入的選填期間。年份與「年」之間有空格時，仍視為指定期間。明確要求最新資料時，站點明細、站點搜尋及工程初勘若收到來源宣告的較新快照日，Agent 在同一工具逾時預算內重查一次並驗證實際日期。最新看板由模型先查可用期間，再將最新週次傳給看板工具。

Agent 依來源欄位標示看板實績、各期快照與年度指標的資料截止日。比較題會分別標示起點、迄點快照與實際上線資料的截止日。預估未提供的原因在交給模型前轉為中文，也會列在回答的資料提醒。題組與線上參數見 [星舟工程驗收](../../work/starcharger-engineering-pilot/implement-report.md#第二階段驗收)。

## Fleet：每台 server 一個 supervisor

`McpFleet` 為每台宣告的 server 跑一個 task，在 `ready` 與 `unavailable` 之間切換；每次變化（以及每次成功的重列）都發布一份新的
`ToolCatalog` 快照，並記下變了什麼（`MCP server ready`／`MCP server unavailable`；工具增減是 `MCP tool catalog changed`，帶 `added=`、`removed=`）。

| 觸發 | 動作 |
|---|---|
| 開機 | 連線並 `tools/list`，各台並行 |
| 連線或 `tools/list` 失敗 | unavailable；等 backoff 後重試（從 `min(500 ms, retry_backoff_max_ms)` 起，每次失敗加倍，上限 `retry_backoff_max_ms`） |
| `tools/call` 以 `Unreachable`／`SessionLost` 失敗 | 探測（重列一次）；同時的多次失敗合併成一次探測 |
| `notifications/tools/list_changed`，或 `refresh_interval_ms` 到了 | 探測 |
| 探測失敗 | unavailable；**先等目前的 backoff** 再重新連線 |

backoff 只在一個 session 連續 ready 至少 `retry_backoff_max_ms` 之後才回到初始值 `min(500 ms, retry_backoff_max_ms)`。Session 關閉時間不算在 ready 期間。
同一台 server 要等前次列舉結束至少 `min(500 ms, retry_backoff_max_ms)`，才會開始下一次探測。

- **握手不放棄。** rmcp 3.12.1 丟掉握手 future 時不會結束 worker inline 等待的握手請求（見下方「連線設定」），所以每次連線嘗試以自己的 task
  跑到結束，同一台一次只有一個嘗試，下一次在上一次結束後才開始：重試再多次，每台最多留一條握手連線
  （`retries_never_stack_handshakes_on_a_server_that_never_answers`）。晚到的回答不會丟掉：server 變成 ready
  （`a_handshake_answered_after_the_deadline_is_adopted_not_abandoned`）。代價：一台以 keep-alive 撐著握手不回答的 server，
  會維持 unavailable 直到那次握手結束。
- **關閉**（`McpFleet::shutdown`，`main` 在 HTTP server 結束後呼叫）：先停 supervisor（每個 task 離開迴圈、進行中的嘗試被中止、交回 session），
  再並行關閉各 session，每個以 `tool_call_timeout_ms` 為界；超過記 `MCP session close did not finish in time; abandoned`。
- rmcp 的 `tools/list` 回應快取是關掉的，每次重列都真的問 server。
- 測試：`mcp_fleet::tests`（開機各模式、期限只算一次、降級開機後恢復、backoff 加倍到上限、十次並行失敗只觸發一次探測、
  list_changed 與定期重列、探測失敗後 unavailable、握手不疊加、關閉順序與時限、token 只送往自己的 server、各種 log 不帶 token 與 URL）；
  `source_availability`（經真的 router：一台掛了、需要它的請求 503、server 回來後不必重啟就恢復）。

## 工具目錄（`tool_catalog`）

- 名稱：MCP 工具一律 `{server}__{tool}`（`prefixed_name`），在第一個 `__` 切開（`split_prefixed`）。內建工具
  （`emit_chart`、`emit_report`、`emit_ss_report`）永遠是 Rust 的 sink，即使某台 server 也列出同名工具；那支上游工具只能用前綴名叫到。
- 單台 server 一次完整的列舉最多 1,024 筆，跨分頁合計，包含不合法與重複的項目。超過上限時整份列舉失敗，
  server 進入 unavailable，依原本的退避規則重試。
- 收錄：工具名只能是 `[A-Za-z0-9_-]`、加上前綴後不超過 64 字元、同名只收第一筆。每次列舉最多記八筆
  `MCP tool not admitted to the tool catalog`（工具名經跳脫），剩餘拒收項目合記一筆數量摘要。
- 送給 LLM 的工具定義帶的是上游自己的 description 與參數 schema，原樣（`agent::toolset::tests::the_tool_array_carries_each_upstream_description_and_schema`）。
- 每個 request 開始時取**一份**快照（`AppState::tool_catalog()`），授權判斷、pipeline 建構都用同一份；中途發布的新快照不影響進行中的 request
  （`source_availability::a_snapshot_published_mid_request_does_not_change_that_request`）。
- `missing(granted)`：被授權卻拿不到的工具，原因是 `ServerUnavailable` 或 `NotAdvertised`；`/ready` 與 `upstream.source_unavailable` 都用它。
- `ToolCatalog::mcp_tool` 沒有 production 呼叫端（只有 `tool_catalog` 自己的測試用它）。

## 連線設定（單一 session）
- 時限：`[mcp].tool_call_timeout_ms`（見上）。單次 `tools/call` 時限到時以 `ToolFailureKind::Timeout` 失敗；fleet 的每次 `tools/list`（所有分頁）
  包在同一個時限裡，逾時的 log `detail` 是 `tools/list did not complete within <ms> ms`。它切的是總時間，不分健康與否：分頁很多而總共超過時限的健康
  `tools/list` 一樣被切掉。解析由 `config::tests::mcp_tool_call_timeout_defaults_overrides_and_rejects_zero`、`shipped_config_declares_the_mcp_tool_call_timeout`、
  `app_config_load_carries_a_non_default_mcp_timeout` 驗證，設定值真的到達 fleet 由 `boot::tests` 驗證；精度（一次掛住的呼叫在 `[時限, 時限 + 300 ms)` 內失敗）
  與 log 的 `detail` 記下時限的毫秒數，由 `mcp_error_taint::a_hung_upstream_times_out_as_timeout_and_leaks_nothing` 驗證。
- 握手：fleet 不給握手設時限（見上「握手不放棄」）；只有開機期限決定**開機**等多久。測試用的 `McpClient::connect_http`（`#[cfg(test)]`）
  把握手包在呼叫時限裡，逾時的錯誤是 `MCP initialize handshake did not finish within <ms> ms`（不含 URL）。沒有時限時，對真的 server 握手**可能永遠等下去**：
  rmcp 0.17 的 server 在每條 POST 請求串流上先送 priming event、之後每 15 秒一個 keep-alive，HTTP client 的 read timeout 因此永遠不會觸發
  （`a_handshake_the_server_never_answers_ends_at_the_call_timeout`、`tools_list_the_server_never_answers_ends_at_the_callers_bound`）。被放棄的請求：
  - `tools/list`：丟掉 future 就是丟掉 rmcp 的 `list_tools` 請求，它的 `AbandonedRequestGuard` 送出 `notifications/cancelled`，之後那條連線的處理和被放棄的
    `tools/call` 一樣（見「卡住的呼叫」）。
  - 握手：放棄**不會**結束 worker inline 等待的兩個握手請求（discover 沒回答；discover 被拒後 `initialize` 沒回答）。機制與 rmcp 3.12.1 原始碼行號只寫在一處：
    `src/mcp_client.rs` `McpClient::open` 的註解。所以 fleet 不放棄握手。**已知限制**（只由原始碼確認，沒有測試）：被放棄的 fallback `initialize`
    若之後才收到回答，worker 跳過刪除 session 的 DELETE，server 端留下一個 session；fleet 不放棄握手，所以只有測試用的 `connect_http` 會走到這裡。
- session 關閉（`McpClient::shutdown`）：rmcp 的 `RunningService::cancel`，等 worker 結束；worker 離開時先取消在途的 POST、關掉串流，再送刪除 session 的 `DELETE`，
  那一步由 rmcp 包在 5 秒時限裡。fleet 再以 `tool_call_timeout_ms` 為每個關閉設上限。
- 這是**單次呼叫**的時限，不是整個 stage 或整輪的時限。上游一直掛住時，一個 report stage 最壞要 (授權的資料工具數 + 1) × 時限才失敗：每支工具各逾時一次被
  `Rejected`，同一支工具第二次失敗才是致命的（六支工具、預設 60 秒時是 7 × 60 秒）。由 `mcp_error_taint::a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls` 釘住。
- 外層的請求時限（`src/server/route.rs`）：非串流的 `/v1/chat/completions` 整個請求 600 秒；其他標準路由 120 秒。這兩個時限只管到回應 header：串流路由立刻回 SSE handle，
  之後的串流沒有任何整體時限。
- rmcp 3.12（lock 為 3.12.1），client-only、HTTP-only transport。client 版本**不必**與 server 對齊：datacenter-mcp 是 rmcp 0.17 的 server，3.12.1 的 client 對它實測過握手、
  `tools/list`、`tools/call` 與 server 重啟後恢復（`examples/mcp_loopback_restart.rs`）。
- 握手：`ClientLifecycleMode::Auto { preferred_versions: [2026-07-28], legacy_version: Some(2025-11-25) }`。先送 `server/discover`；server 以 4xx 拒絕時，退回 `initialize`。
  server **不回答** discover 時**不會**退回（`a_server_discover_never_answered_ends_the_handshake_at_the_call_timeout_without_fallback`）。
  由 `mcp_client::tests::connect_probes_server_discover_then_falls_back_to_the_initialize_handshake` 釘住。新協定那一條路（server 接受 discover）**沒有驗過**。
- transport 設定在 `mcp_client::transport_config`：`reinit_on_expired_session(true)` 明寫；其餘用 rmcp 3.12.1 的預設——同時在途的 POST 上限 16；控制請求一次只送一個、
  每個最多 5 秒；session 恢復最多等 5 秒；SSE 串流斷了以指數退避重連、沒有次數上限。
- HTTP client 是我們自己建的 reqwest client（`mcp_client::http_client`）：
  - 沒有 `connect_timeout`：read timeout 的計時從 `send()` 開始，所以涵蓋 connect（`a_connect_that_never_completes_ends_at_the_call_timeout`；
    不完成的 connect 由 `test_support::ConnectBlackHole` 產生，macOS 與 Linux 的 backlog 行為不同）。
  - `read_timeout` = 呼叫時限 + 5 秒：比呼叫時限長，所以結束不了任何還在等的請求；它管的是呼叫端已經放棄、server 卻一個 byte 都不送的連線，
    與什麼都不送的 standalone GET 串流（`a_standalone_stream_with_keep_alives_is_kept_and_a_silent_one_is_reopened`、
    `a_slow_sse_call_is_not_cut_by_the_read_timeout_with_or_without_keep_alives`）。
  - 沒有整體 `timeout`：它會切斷健康的長串流。
  - 不留閒置連線（`pool_max_idle_per_host(0)`）、只跟隨同源的 `307`／`308`、最多 10 次（`same_origin_redirect_policy`）。redirect policy 由 transport 測試釘住
    （`a_cross_origin_redirect_is_not_followed_and_leaks_nothing`、`a_redirect_that_drops_the_body_is_not_followed`、
    `a_same_origin_redirect_that_keeps_the_body_is_followed`、`a_same_origin_redirect_loop_ends_after_ten_redirects_and_leaks_nothing`；帶 token 時另有
    `mcp_fleet::tests::a_cross_origin_redirect_does_not_carry_the_token`）。`pool_max_idle_per_host(0)` **沒有測試釘住**。
- eval CLI 的 live 模式從 `boot::start_mcp_all_ready` 進入，server binary 從可降級啟動的 `boot::start_mcp` 進入，兩者共用同一套 fleet。

## Tool result semantics

`call_tool_text` 只把 call failure（transport、JSON-RPC error、逾時）回 `Err(ToolCallError)`。若 MCP response `is_error == true`，它會記一筆 WARN（`MCP tool reported an error result`，`tool=` 一樣跳脫、限長）但仍回 `Ok(text)`，讓模型有機會用錯誤文字自我修正；這段文字是工具輸出，與一般結果同等信任，**原樣**交給模型（不遮 URL、不限長、不清控制字元）。由 `mcp_error_taint::an_is_error_result_is_ok_with_one_warning_and_no_forged_line` 驗證（回 `Ok` 且等於結果文字、恰好一筆 WARN、惡意工具名造不出假 log 行）。下游 `agent::tools::McpTool` 把所有 `Ok(text)` 當成成功的工具結果，因此 tool success 可能不符合 MCP semantic status。

## 工具呼叫的錯誤邊界

`call_tool_text` 的失敗型別是 `ToolCallError`，不是 rmcp 或 `anyhow` 的錯誤。下列每一條都標了強制它的型別或測試；沒有標的就不是保證。

| 不變量 | 由什麼強制 |
|---|---|
| `ToolCallError` 沒有 `Display`、沒有 `std::error::Error`：`?` 轉不成 `anyhow::Error`，`anyhow::Error::from(err)`、`format!("{}", err)`、`format!("{:#}", err)` 都編譯不過 | `src/mcp_client.rs` 的 `compile_fail` doctest（各配一支只少違規那一行、能編譯的對照組）；`cargo test --doc mcp_client` |
| **crate 外**的程式無法建構 `ToolCallError` 與 `UpstreamMessage`、也讀不到私有欄位：struct literal、`ToolCallError::new`、`UpstreamMessage::from_protocol_error`、`err.upstream`、`msg.text` 都編譯不過；`UpstreamMessage` 也沒有 `Display`。**crate 內**（`mcp_client` 模組外的其他模組）靠的只是一般的 Rust 私有性：把欄位或建構子改成 `pub(crate)` 照樣編譯，**沒有測試會發現**（doctest 是以外部 crate 的身分編譯的） | 同上，各一對 `compile_fail` 與對照組（每支都轉成一般 doctest 確認過只在違規那一行失敗：E0451、E0624、E0616、E0277）——只證明 crate 外 |
| 錯誤值裡只有封閉的 `ToolFailureKind`、一個 `ErrorRef`、以及（只有 JSON-RPC error 才有的）`UpstreamMessage`；**型別沒有擋住 transport 文字**：`UpstreamMessage` 內部是 `String`，模組內的程式可以放任何字串進去；`classify` 只在 `ServiceError::McpError` 時建它，這一點由測試強制：`mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind`（每個 arm 斷言 `upstream.is_some()` 恰好等於「是 `McpError`」）、`a_reqwest_timeout_on_an_open_connection_is_timeout`、`a_refused_reqwest_connect_is_unreachable`（真的 reqwest 錯誤，`upstream.is_none()`）、`a_call_timeout_carries_no_upstream_message`（走 `fail` 的逾時路徑，真的 transport） | `mcp_error_taint` 各失敗模式測試（連線被拒、500、401、掛住、壞 JSON、JSON 本體的 500、session 失效、連線中斷）與 `mcp_session_recovery` 各測試（server 不在、重啟打斷在途呼叫、重新握手掛住或失敗：tool message 都不含 URL 識別字串、`reqwest`、`rmcp::`、`http`）；`mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind` |
| `{:?}` 不會印出上游 message：`ToolCallError` 的 `Debug` 是手寫的，印 kind 與 ref；`UpstreamMessage` 沒有 `Debug`，`format!("{:?}", &msg)` 編譯不過 | `mcp_client::tests::debug_never_shows_the_upstream_message`（含 kind、含 ref、不含 message）；`UpstreamMessage` 的 `compile_fail` doctest 與對照組 |
| rmcp 錯誤的分類只在 `mcp_client::classify` 一個函式裡做（`log_detail_of` 也看 rmcp 錯誤，但只決定 log 寫什麼，不決定 kind）；分不出來的歸 `Unclassified`，原文不帶出去。rmcp 3.12 的對應：`SessionExpired`、`SessionRecoveryTimeout`、`ReinitializationFailed` → `SessionLost`；`AuthRequired`、`InsufficientScope`（401／403 帶 `WWW-Authenticate`）→ `Unauthorized`；`HttpStatus`（429 或 5xx）→ `ServerStatus { status }`，只帶狀態碼；rmcp 自己合成的兩個 `-32603` JSON-RPC error（"Session expired (HTTP 404)"、"…re-initialized before the response arrived"，逐字比對、`data` 必須為空）→ `SessionLost`、不帶 `UpstreamMessage`。reqwest 錯誤：`is_timeout` → `Timeout`、`is_connect` → `Unreachable`（兩者都是的錯誤——連線逾時——先判 timeout） | `mcp_client::tests::a_reqwest_connect_timeout_is_timeout`（真的 reqwest connect 逾時，前置條件斷言它 `is_connect` 也 `is_timeout`；不完成的 connect 由 `test_support::ConnectBlackHole` 產生，只在 macOS 上跑過，Linux 由第一次 CI 驗證）、`a_reqwest_timeout_on_an_open_connection_is_timeout`、`a_refused_reqwest_connect_is_unreachable`、`each_rmcp_error_arm_maps_to_its_kind`；`mcp_error_taint::*` |
| `model_text(tool)` 是每個 kind 一句固定句型，只內插工具名、ref、JSON-RPC code、截長的上游 message。只有 `-32602`（invalid params）會叫模型改參數、不要用同樣參數重試；其他 code 是中性的一句（可以再叫一次，只有 message 說是參數問題才改參數），同樣帶 code 與 ref。`Unauthorized` 的句子說再叫一次沒用、這份資料目前拿不到、不要自己估數字，改叫其他授權的工具並明說哪些資料取不到（`agent::tools` 的「同一支工具第二次失敗致命」計數不變）。每個 kind 的句子不含別的 kind 的關鍵句 | `mcp_client::tests::every_kind_has_a_fixed_template_naming_the_tool_and_the_ref`、`only_invalid_params_tells_the_model_to_correct_its_arguments`、`exactly_invalid_params_gets_the_correct_the_arguments_sentence`（-32700、-32600、-32601、-32603、-32000 等都不給改參數那句）、`each_kind_says_only_its_own_thing`；措辭由 `the_model_text_of_every_kind_is_exactly_the_golden_sentence` 逐字釘住（Unreachable、Timeout、Unclassified、SessionLost、Unauthorized、ServerStatus（句中帶狀態碼）、-32602 有／無 message、其他 code 有／無 message）；`summary()` 每個 kind 一句不同的固定句（`every_kind_has_its_own_static_summary`），改措辭必須同時改那份 golden；清洗後是空字串（或只剩空白）的上游 message 不產生 `The server's message: ""` 那一句（`an_empty_upstream_message_adds_no_clause`）；`mcp_error_taint::*`（每個失敗模式的 tool message 都不含 URL 的識別字串、`reqwest`、`rmcp::`、`http`） |
| 上游 JSON-RPC error 的 `message`：先在原文上把 `scheme://…` 片段換成 `[redacted-url]`（`://` 對上之後，片段只在 ASCII 空白處結束，所以 `://` **之後**的控制字元、bidi 字元、U+00A0 之類的 Unicode 空白切不斷它；`://` 之內或之前的字元見「不保證的事」），再把 `is_unsafe_char` 的字元換成空白（明列的範圍，就只有這些：C0/C1 控制字元（U+0000–U+001F、U+007F–U+009F）、U+061C、U+200B–U+200F、U+2028–U+202E、U+2060–U+2069、U+FEFF、U+E0000–U+E007F；範圍外的不可見字元如 U+00AD、U+034F、U+115F、U+180E、U+206A、U+3164、U+FFF9、U+E0100 照樣通過），再截到 `UPSTREAM_MESSAGE_MAX_CHARS`（500 字元，以字元計、切在字元邊界；剛好 500 個多位元組字元不算截斷），`data` 丟掉；它只能從 `model_text` 出去（`UpstreamMessage` 沒有任何 accessor、`Display`、`Debug`） | `mcp_client::tests::upstream_message_is_truncated_on_a_char_boundary_and_data_is_dropped`、`upstream_message_has_no_control_or_bidi_characters_and_no_urls`、`the_unsafe_set_is_exactly_the_documented_ranges_on_both_paths`（對全部 Unicode scalar value 比對 `is_unsafe_char` 與測試裡獨立寫的範圍清單；每個範圍的每個成員在 model 與 log 兩條路徑都被處理；範圍外的鄰居原樣通過）、`a_control_format_or_unicode_space_after_the_scheme_separator_does_not_split_a_url`、`upstream_message_cap_is_500_chars_counted_in_chars`、`mcp_error_taint::a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error` |
| `summary()` 回 `&'static str`，所以它帶不了執行期文字 | 型別本身 |
| `agent::tools::McpTool` 第二次失敗的 `AgentError::Capability` 裝的是 `ClientFault::from_tool_call(&err)`：code `upstream.error`、**沿用**這次失敗的 `mcp-` ref（不再記 log、不產生新 ref）；HTTP 回應、SSE frame、OpenAI 錯誤物件只帶該 code 的固定句子加這個 ref，失敗 audit 的 `error_code` 只是 `upstream.error`。**這一條是型別擋的**：`ClientFault` 沒有字串欄位（見 [server · 對外錯誤邊界](./server.md#對外錯誤邊界fault)）。（T03 之前是一句 ``mcp tool `<名>` failed 2 times: <summary()> (error ref <ref>)``，且同一句進了回應本體與 audit。） | `mcp_error_taint` 的 `tool_level` 與 `the_rejection_names_the_advertised_tool_not_the_wire_name`（`assert_fatal_fault`：code、`mcp-` ref、`Display` 恰好是 `capability error: upstream.error (error ref <ref>)`；ref 的 log 行用 MCP 名）；`assert_handler_run_clean`（對外的 ref 是 `mcp-`，就是那一筆 `MCP tools/call failed` 的 ref，kind 對）；`a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact`（SSE、OpenAI 錯誤物件、audit 都不含上游 message）、`an_unreachable_mcp_leaks_nothing_into_the_sse_error_frame_or_audit`、`..._openai_error_object_or_audit`、`..._streamed_openai_error_or_audit`、`an_http_500_leaks_nothing_into_the_sse_error_frame_or_audit`、`a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls` |
| 完整錯誤鏈（含 reqwest 錯誤的 `source()` 鏈，例如 `Connection refused`；JSON-RPC error 時含 `data` 成員）在 `mcp_client` 內連同 `error_ref` 記**恰好一筆** WARN log（`MCP tools/call failed`，帶 `tool=`、`kind=`、`error_ref=`，`kind=` 的值就是回傳的 kind，`detail` 非空；逾時時 `detail` 記下時限的毫秒數；JSON-RPC error 時 `detail` 含 `data` 成員，而模型與所有 handler 產物都不含）。`tool` 也是外來輸入（server 列出的名字），和 `detail` 一樣跳脫、限長（200 字元，超過時以 ` …[cut]` 結尾）。**HTTP 層由 server 寫的文字**（回應本體、header、challenge）不進 log：`log_detail_of` 是允許清單，只有逐一讀過、確定不帶 server 文字的 rmcp 錯誤值才記它的錯誤鏈；其餘一律換成固定描述，數字（HTTP 狀態碼、JSON-RPC code）保留。具體：非 JSON-RPC 的回應本體（`UnexpectedServerResponse`，只留開頭的 `HTTP <status>`）、`Content-Type` header（`UnexpectedContentType`）、`WWW-Authenticate` challenge（`AuthRequired`、`InsufficientScope`）、重新握手失敗的 JSON-RPC message（`ReinitializationFailed`，只留 code）都換成固定描述加 `(server text withheld)`／`(challenge withheld)`；沒列入允許清單的（`Deserialize`、`TokioJoinError`、`Auth`（rmcp 的 `auth` feature，本 crate 沒開，建構不出來）、非 HTTP 的 transport、rmcp 以後新增的變體、`ServiceError::Cancelled` 等）記成 `… not audited as free of server text (text withheld)`。理由：server 若在那些地方回顯請求的路徑或 query，遮蔽只認 `scheme://…`，擋不住。**刻意保留**的 server 文字：JSON-RPC error 的 `message` 與 `data`（`ServiceError::McpError`）照記，經過 `scheme://` 遮蔽、跳脫與長度上限。由 `mcp_client::tests::no_rmcp_error_value_puts_server_text_into_the_log_detail`（每個建構得出來的 rmcp 錯誤值，server 控制的每個欄位都放了路徑與 token 識別字串：真的被拒 reqwest 錯誤、panic 出來的 `JoinError`、serde 錯誤、非 HTTP transport 錯誤；被換掉的每一個，前置條件斷言 rmcp 自己的 `error_chain` 確實含識別字串；`McpError` 斷言照記）、`mcp_error_taint::a_hostile_content_type_leaks_nothing`（真的 transport，`Content-Type` 帶識別字串）與 `http_401_leaks_nothing`（challenge 帶 token 識別字串）強制。記之前把所有 `scheme://…` 片段（任何 scheme、文字裡每一個）整段換成 `[redacted-url]`（不拿 config 的 URL 做字串比對：reqwest 印的是正規化過的 URL），控制字元與 bidi 字元以 `\u{…}` 跳脫，長度上限 `LOG_DETAIL_MAX_CHARS`（2000 字元，超過時以 ` …[cut]` 結尾）；對外產物上的 ref 能在那一筆 log 找到 | `mcp_client::tests::redaction_replaces_normalized_and_raw_url_shapes_wholesale`、`redaction_covers_every_url_in_the_text_and_any_scheme`、`the_log_detail_is_one_bounded_line`；`mcp_error_taint` 各測試的 `assert_log_correlates`（每個 ref 恰好一行 detail）、`connection_refused_after_the_handshake_leaks_nothing`（detail 含 `refused`）、`a_hostile_json_rpc_message_cannot_forge_or_flood_a_log_line`、`a_hostile_tool_name_cannot_forge_a_log_line`、`a_hung_upstream_times_out_as_timeout_and_leaks_nothing`（`detail` 含時限）；`detail_line`（level 是 `WARN`、三個欄位都在）；`tool_level` 的 `assert_logged_kind`（`kind=` 等於回傳的 kind）；`a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error`（detail 含 `FAKE_MCP_ERROR_DATA`，`Rejected.reason` 與致命錯誤不含）、`a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact`（模型、回應本體、audit 都不含）；`mcp_client::tests::a_logged_tool_name_is_cut_at_200_chars`、`mcp_error_taint::a_long_tool_name_is_cut_in_the_log_line`（5000 字元的工具名在 `tool=` 只剩 200 字元加 ` …[cut]`） |
| `agent::tools` 自己的 warn log 只記 kind 與 ref，不記 `model_text`。**只有 `agent::tools` 是這樣**：`agent::payload` 在 stage 用完步數時以 WARN 記下 `rejections`，裡面就是 `Rejected.reason`，也就是 `model_text`（含清洗過的上游 message） | `mcp_error_taint` 的 `assert_log_correlates`（`agent::tools` 的行不含 `returned NO data`）；`agent::payload` 的行沒有測試約束 |
| `Rejected.reason` 用的是對模型廣告的工具名，不是 MCP 上的名字 | `mcp_error_taint::the_rejection_names_the_advertised_tool_not_the_wire_name` |
| 連線成功的 log 只記端點的 origin（`scheme://host:port`），不記路徑與 query | `mcp_error_taint` 的 `assert_log_correlates`（本 crate 的 log 行不含 URL 的識別字串） |

測試位置與指令：`cargo test --lib mcp_error_taint`（in-crate，因為 handler 層要用 `#[cfg(test)]` 的 `test_support`）。假 server 是 `test_support::FakeMcpHttp`，走真的 HTTP transport，URL 路徑與 `token` query 各放一個隨機識別字串，有 `…/mcp`、`…/mcp/`、`localhost` 三種形狀；「預設 port」那一種無法在 loopback 上握手，改由 `mcp_client::tests::a_real_reqwest_error_for_a_default_port_url_is_classified_and_redacted` 用真的 reqwest 錯誤驗；它斷言的是 `log_detail(&log_detail_of(&err))`——寫 log 時用的同一條函式路徑，含 `[redacted-url]`、不含路徑——以及 `model_text`、`summary()`、`{:?}` 不含路徑、`reqwest`、`http`。

失敗模式 × 產物的覆蓋並不完整：連線被拒（SSE、OpenAI、串流 OpenAI）、JSON-RPC error（SSE、OpenAI）、HTTP 500（SSE）、掛住（OpenAI）一路驅動到真的 handler 與 audit；401、壞 JSON、session 失效（以及 JSON 本體的 500、讀完就斷線）只驅動到工具層（`call_tool_text`、`Rejected.reason`、`AgentError`）。handler 層對它們成立是**推論**：handler 只看得到 `AgentError`，而工具層已斷言 `AgentError` 的每種渲染都乾淨。

rmcp 3.12.1 上實際分類結果（真的 HTTP transport 對 `FakeMcpHttp`，由 `mcp_error_taint` 與 `mcp_session_recovery` 的測試斷言；括號裡是 rmcp 0.17 時的結果）：

| 失敗模式 | kind | 0.17 時 | 測試 |
|---|---|---|---|
| 握手後 server 不在（連線被拒） | `Unreachable` | 同 | `connection_refused_after_the_handshake_leaks_nothing`、`a_server_that_went_away_and_came_back_on_the_same_port_is_used_again` |
| HTTP 500，`text/plain` | `ServerStatus { 500 }` | `Unclassified` | `http_500_leaks_nothing` |
| HTTP 500，`application/json` 但不是 JSON-RPC | `ServerStatus { 500 }`，立刻失敗 | `Timeout`（等到時限） | `http_500_with_a_json_body_is_a_server_status_and_leaks_nothing` |
| HTTP 401 帶 `WWW-Authenticate` | `Unauthorized` | `Unclassified` | `http_401_leaks_nothing` |
| server 忘了 session（每個 session 都回 404，重新握手也一樣） | `SessionLost`（rmcp 先重新握手、重送一次） | `Unclassified`，之後永久失敗 | `a_lost_session_leaks_nothing` |
| server 忘了 session 一次（重啟） | 成功（重新握手、重送） | 永久失敗 | `mcp_session_recovery::*` |
| 掛住 | `Timeout` | 同 | `a_hung_upstream_times_out_as_timeout_and_leaks_nothing` |
| `application/json` 但內容壞掉 | `Unclassified`，立刻失敗 | `Timeout` | `a_malformed_json_body_is_unclassified_and_leaks_nothing` |
| server 讀完請求就斷線 | `Unclassified` | 同 | `a_connection_closed_without_an_answer_leaks_nothing` |
| 在途呼叫時 server 重啟：還沒回 header | `Unclassified`，立刻失敗 | — | `a_restart_during_a_call_fails_that_call_and_the_next_call_succeeds`（`Hang`） |
| 在途呼叫時 server 重啟：SSE header 已回、沒有任何 event（沒有 event id 可續傳；真的 server 不會這樣送） | `Unreachable`，立刻失敗 | — | 同上（`HangAfterSseHeaders`） |
| 在途呼叫時 server 重啟：SSE header 加 priming event（`id: 0`、`retry`，datacenter-mcp 的形狀） | `SessionLost`：rmcp 依 `retry` 等待後以 GET 續傳，新 server 回 `404`，rmcp 合成 "Session expired (HTTP 404)" | — | 同上（`HangAfterPriming`，斷言 server 收到續傳的 GET）；真的 datacenter-mcp 上也是 `SessionLost`（`examples/mcp_loopback_restart.rs`，約 3 秒） |
| 另一支呼叫先發現 session 不見、重新握手成功時，舊 session 上還在串流的呼叫 | `SessionLost`：rmcp 合成 "…re-initialized before the response arrived" | — | `mcp_session_recovery::a_call_streaming_when_another_call_re_establishes_the_session_fails_as_session_lost` |
| 同上，但那支呼叫在舊 session 上還沒回 header（慢的 JSON 回答） | `SessionLost`，在 rmcp 的 5 秒恢復時限（不是呼叫時限） | — | `a_slow_call_on_the_old_session_fails_as_session_lost_when_another_call_re_establishes_it` |
| 回應的 `Content-Type` 既非 JSON 也非 SSE | `Unclassified`，log 只記 "unexpected content type (server text withheld)" | — | `a_hostile_content_type_leaks_nothing` |
| 重新握手掛住 | `SessionLost`（rmcp 的 5 秒恢復時限） | — | `a_re_handshake_that_never_answers_fails_as_session_lost` |
| 重新握手回 500 | `ServerStatus { 500 }` | — | `a_re_handshake_that_fails_reports_its_status_and_a_later_call_recovers` |
| JSON-RPC error | `Protocol { code }` | 同 | `a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error` |

每個 rmcp 錯誤值到 kind 的對應（含上表驅動不到的 `InsufficientScope`、`ReinitializationFailed`、`SessionExpired`、`SessionRecoveryTimeout`、rmcp 合成的兩個 JSON-RPC error、`ServiceError::Timeout`、`TransportClosed`、`Io`、`TransportChannelClosed`）由 `mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind` 驗證：測試自己建出各錯誤值（rmcp 的公開建構子；兩個合成 JSON-RPC error 的文字是從 rmcp 3.12.1 原始碼抄進測試的字串），所以它證明的是「`classify` 對這些值的對應」，不是「rmcp 實際會送出這些值」。兩個合成 notice 實際由 rmcp 送出、`classify` 認得，另由上表的 transport 測試驅動（`HangAfterPriming` 重啟那一列與「另一支呼叫重新握手」那一列；把 `is_rmcp_session_notice` 改成永遠 false 時它們失敗）。401 **不帶** `WWW-Authenticate` 時，rmcp 3.12 把它當成一般的非預期回應，是 `Unclassified`。

## Session 恢復

上游重啟或讓 session 過期後，server 對舊 session id 回 `404`。rmcp 3.12 的 transport（`reinit_on_expired_session`）會重跑一次 `initialize` 握手，再把那一個請求在新 session 上重送一次；同一個 `McpClient` 繼續可用，不必重啟 agent（`refactor-plan.md` B3）。測試：`cargo test --lib mcp_session_recovery`。

- 一次性的遺忘：下一次 `call_tool_text`、`list_tools_unbounded` 成功，server 看到第二次握手（`a_forgotten_session_is_re_established_and_the_next_call_succeeds`、`tools_list_recovers_after_a_forgotten_session_too`）。把 `reinit_on_expired_session` 關掉（mutation T02-M1）時 `mcp_session_recovery` 的八支全失敗（另有 `mcp_error_taint` 的 `a_lost_session_leaks_nothing`、`the_default_log_filter_…`，共 10 支）。
- server 停機期間的呼叫是 `Unreachable`；server 在同一個 port 回來後，下一次呼叫重新握手並成功（`a_server_that_went_away_and_came_back_on_the_same_port_is_used_again`）。
- 重啟時正在途中的那一次呼叫**不會**被重送（server 可能已經執行過它）而失敗，kind 依它卡在哪裡（見上表三列；對真的 server 是 `SessionLost`，在 server 的 `retry` 3 秒之後）；下一次成功（`a_restart_during_a_call_fails_that_call_and_the_next_call_succeeds`）。model 看到的句子不含 `http`、`session expired`、`re-initialized`、`rmcp`、`streamable`。
- 一支呼叫發現 session 不見（M1）：它觸發重新握手；rmcp 先等舊 session 上在途的 POST 結束，最多 5 秒（恢復時限）。所以舊 session 上**健康但還沒回 header** 的呼叫在 5 秒時以 `SessionLost` 失敗（不是它自己的呼叫時限），觸發恢復的那支與恢復期間新來的呼叫要等最多 5 秒加一次握手（`a_slow_call_on_the_old_session_fails_as_session_lost_when_another_call_re_establishes_it`：8 秒的慢呼叫在 [5, 8) 秒失敗，另一支 ≥ 5 秒後成功）。已經在串流的則在重新握手成功時立刻失敗（`a_call_streaming_when_another_call_re_establishes_the_session_fails_as_session_lost`）。
- 恢復本身失敗：重新握手 5 秒內沒回答 → `SessionLost`；重新握手回錯誤狀態 → 那個狀態（例如 `ServerStatus { 500 }`）。之後 server 正常了，下一次呼叫恢復（`a_re_handshake_that_never_answers_fails_as_session_lost`、`a_re_handshake_that_fails_reports_its_status_and_a_later_call_recovers`）。
- 對真的 datacenter-mcp（rmcp 0.17）：`examples/mcp_loopback_restart.rs` 在 loopback 上啟動它、以正式的 `boot::start_mcp`（shipped config，`DATACENTER_MCP_URL` 指向 loopback）連上、經工具目錄的 `datacenter__bill_revenue` 路由列工具、呼叫一次，殺掉 server、在同一個 port 重新啟動，再用**同一個** client 列工具、呼叫一次；接著讓一支呼叫停在 server 裡（server 的上游是程式內一個不回答的 loopback listener）時殺掉、重啟 server，印出那支呼叫的 kind（實測 `SessionLost`，約 3 秒），再列工具、呼叫一次。需要建好的 datacenter-mcp 執行檔，不是自動測試：`DATACENTER_MCP_BIN=… cargo run --example mcp_loopback_restart`。

## 卡住的呼叫

`call_tool_text` 用 `Peer::call_tool`。逾時時我們丟掉它的 future；rmcp 的 `call_tool` 對被丟掉的請求送 `notifications/cancelled`（`AbandonedRequestGuard`）。之後那條連線何時被放掉，看呼叫卡在哪裡（rmcp 3.12.1 `streamable_http_client.rs`，legacy 協定）：

- **還沒回 header 的 POST**：worker 看到取消就在 process 內中止那個 POST、關掉連線，不靠 server 回答任何東西。`stalled_posts_are_closed_by_the_client_even_when_the_server_stalls_cancellations`：server 連 `notifications/cancelled` 都不回答時，18 支掛住的 POST 1 秒內全部被 client 關掉，留著的只有 rmcp 當下在送的那一個取消 POST；上游恢復後下一次成功。
- **SSE 請求串流已開**（header 已回，datacenter-mcp 的正常形狀）：rmcp 不再讀它，但要等它的 `notifications/cancelled` POST 結束（server 回答，或 rmcp 5 秒後放棄）才放掉。取消 POST 屬於控制請求，**一次只送一個**、每個最多 5 秒。server 立刻回答取消時，串流在逾時後 5 秒內關掉；server 不回答時（M2），取消排隊，每 ≤ 5 秒送出一個、放掉一條串流，server 恢復後排著的取消一口氣送完、全部串流關掉。HTTP client 的 read timeout **關不了**這些串流：它只在有人讀 body 時觸發，而 rmcp 不再讀了。`stalled_sse_streams_wait_for_their_cancellation_and_drain_when_the_server_recovers`：6 支、server 不回答取消：每 5 秒放掉一條（量到的是呼叫返回後 5013–5015 ms 與 10019–10021 ms，8 次並行），測試在 7.5 秒（兩次放掉的正中間）斷言恰好 5 條開著；恢復後下一次呼叫成功，5 秒加 5 秒寬限內全部關掉，server 收到 6 個取消。這段時間裡 handle 照樣能用（開著的 SSE 串流不算在途上限）。
- `one_hung_call_does_not_wedge_the_handle_after_the_upstream_recovers`：三種卡法（`Hang`、`HangAfterSseHeaders`、`HangAfterPriming`）各跑一次：健康 → 掛住、逾時 → 上游恢復 → 下一次成功；server 收到一次 `notifications/cancelled`（假 server 立刻回答），掛住的連線在逾時後 5 秒內結束。
- `more_hung_calls_than_the_in_flight_limit_do_not_wedge_the_handle`：同樣三種卡法，18 支同時掛住、全部逾時 → 上游恢復 → 下一次成功，掛住的連線全部結束。`Hang` 只有 16 支到得了 server（在途上限），SSE 兩種 18 支都到。
- JSON 模式的 server 也不再讓慢但健康的呼叫排隊：三支並行、各 1 秒、時限 1.5 秒，三支都成功（`concurrent_slow_calls_on_one_handle_all_succeed_against_a_json_mode_server`）。
- 恢復期間的等待（M1）見「Session 恢復」：一支呼叫發現 session 不見時，舊 session 上健康但還沒回 header 的呼叫在 rmcp 的 5 秒恢復時限以 `SessionLost` 失敗，新呼叫最多等 5 秒加一次握手。

`Peer::send_request` 沒有送取消的那層保護，不要改用它（mutation T02-M2）。沒有採用的做法：把 rmcp 的 `control_request_timeout`（5 秒）調低，可以讓 server 不回答時串流放得更快，但也會讓正常但慢的取消被提早放棄；目前沒有證據需要。

## rmcp 的 log

rmcp 自己的 log 行會印出完整的 MCP URL（含 query string）：`rmcp::transport::streamable_http_client`、`rmcp::transport::worker` 的 WARN/ERROR，`rmcp::service` 的 TRACE 與幾行格式化 transport 錯誤的 ERROR；帶 URL 的 reqwest 錯誤文字以 ` for url (…)` 結尾。所以預設 filter 把 `rmcp` 整個關掉（`async_openai` 也是，理由相同：它的錯誤文字帶 provider 的內容）。

## log

- 兩個 binary 都呼叫 `logging::init`：`RUST_LOG` 有設且解析得了就**整個取代**預設 filter；沒設時用 `default_log_directives`：
  `info,hyper=warn,h2=warn,rustls=warn,rmcp=off,async_openai=off`（`--debug` 時前面再加 `datacenter_agent=debug,tower_http=debug,axum=debug`）。
  `RUST_LOG` 解析不了時退回預設 filter，並記一筆警告；`RUST_LOG` 與 `--debug` 同時給時以 `RUST_LOG` 為準並記一筆警告。
- **`RUST_LOG=""`（設了但是空字串）讓每一行 log 都消失**，不是退回預設（`logging::tests::an_empty_rust_log_silences_every_line`）。
- server binary 在載入 `.env` **之前**初始化 log，所以寫在 `.env` 裡的 `RUST_LOG` **不生效**；要在行程環境裡設。
- eval CLI 只在 live 模式初始化 log（同一個 `logging::init`，寫到 stderr）。
- 失去的：rmcp 的所有 log，包括 "Service initialized as client" 之類的 INFO。工具呼叫失敗仍由 `mcp_client` 自己記一筆 `MCP tools/call failed`（錯誤鏈、URL 已遮、帶 ref），
  啟動失敗是 `MCP server failed to start`，server 狀態變化見上方「fleet」。
- 為什麼不是更寬的 `rmcp=warn`、`rmcp=error`：兩者在測試驅動的失敗模式下就會印出帶 URL 的行；`rmcp::service` 的 ERROR 會格式化含 reqwest URL 的 transport 錯誤，測試驅動不到——所以選 `rmcp=off`。
- 由 `mcp_error_taint::the_default_log_filter_keeps_the_endpoint_out_of_every_log_line`（MCP 失敗模式）與
  `fault_taint::the_default_log_filter_keeps_provider_text_out_of_the_log`（LLM 失敗模式）強制：用**同一個函式**的 directive 驅動各失敗模式，每一行 log 都不含 URL 的識別字串；
  前置條件是舊的預設 filter 在同樣的驅動下確實會印出帶識別字串的 rmcp 行。

**不保證的事：**
- 設了 `RUST_LOG` 時，預設 filter 整個被取代；`RUST_LOG` 若打開 `rmcp`，它的 log 行會印出完整 URL（含 query string）。
- `main`、`print_banner`、`logging::init` 本身沒有測試（`main` 是 binary 的進入點；`init` 裝的是行程全域的 subscriber）：
  測試驗的是 `env_filter`／`default_log_directives` 與 `boot::start_mcp`，不是 binary 真的這樣呼叫它們。banner 只印 server 名稱，這一點只由讀碼確認。
- `ToolOutcome::Rejected { reason }` 仍是 `String`；MCP 錯誤進不去的是錯誤鏈，不是任意字串。
- 遮蔽只認 `scheme://…`：沒有 scheme 的 host/path、percent-encoded 的 URL 不會被遮。
- `://` 之內或之前若有任何字元（`http:\u{0}//…`、`http\u{200b}://…`、JSON 跳脫的 `http:\/\/`、全形的 scheme），整段根本不會被認成 URL，不會遮。URL 裡若有 ASCII 的 tab 或換行，片段在那裡結束，後半段（可能含 query）留在文字裡。
- 啟動失敗 log 的 token 替換認得 token 原文與 percent-encoded 形式，但 percent-encoding 用的是大寫十六進位；**小寫十六進位**的 percent-encoding（`%2f` 而不是 `%2F`）找不到。
  真正擋住的是前面那層允許清單（不在清單裡的 rmcp 錯誤值不記原文）。
- 一行 `MCP tool catalog changed` 的 `added=`／`removed=` 列出的工具名數量沒有上限（每個名字已經過收錄規則：字元集與 64 字元）。
- supervisor task 若 panic，沒有人會發現：那台 server 的狀態停在 panic 前的樣子，不會再重試或探測。讀碼沒有找到會 panic 的路徑，也沒有測試。
- 在舊 session 的 handle 上失敗的呼叫（`Unreachable`／`SessionLost`）仍會觸發探測，即使那台 server 已經換上新的健康 session；
  多出的探測次數以那個 request 的呼叫次數為上限（探測會合併）。
- 測試環境的依賴：設了 `HTTP_PROXY` 而沒有 `NO_PROXY` 時，`mcp_error_taint` 的測試會（很快地）失敗——我們自建的 reqwest client 沒有關掉 proxy，會走 proxy，連不到 loopback 上的假 server。
  跑這些測試時要清掉 proxy 變數或把 `127.0.0.1,localhost` 放進 `NO_PROXY`。
- 沒有整輪或整個 stage 的 MCP 時限（最壞情況與外層請求時限見「連線設定」）。
- 上游 JSON-RPC error 的 `message` 是**刻意**放行的上游文字：清洗後記進 log，截到 500 字元後給模型看（見上表）。它擋的是 URL、控制字元與長度，不是內容。
- server 在握手時給的 `instructions`（跨工具慣例）**原樣**進 system prompt（`# MCP server conventions` 底下、每台一段 ``## Server `<name>` ``）：
  我們只標出是哪台 server 說的，不清洗、不限長。server 能藉此影響模型。
- 握手被放棄時留在背景的東西（worker、連線，以及 fallback `initialize` 晚到時留在 server 端的 session）見「連線設定」；fleet 不放棄握手，只有測試用的 `connect_http` 會這樣。
- 工具名加上 `{server}__` 前綴後，模型的行為（選哪支工具、怎麼填參數）是否不變，**沒有任何證據**：測試只證明名字、路由與 prompt 文字一致，沒有對真的模型做過比較。

Target behavior見 [PRD FR-007/FR-009](../prd.md)。

在PRD FR-013的target architecture中，`McpHandle`只能由Capability Gateway/Tool Hub持有，不得注入Final LLM port或Evidence Pack；MCP結果先被Evidence Hub正規化、標provenance/freshness/classification後才進Prompt Builder。

## 相關
- 工具被誰呼叫 → [agent · StageToolset](./agent.md)
- 對外錯誤 → [server · 對外錯誤邊界](./server.md#對外錯誤邊界fault)
- `/ready` 的 MCP 欄位 → [ready](../endpoints/ready.md)
- 工具目錄快照的存放 → [appstate](../index.md#4-啟動與組裝top-level-接線)
