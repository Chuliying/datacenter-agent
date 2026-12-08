# Implement Report: mcp-multi-server-refactor

每個 task 一節。只記「跑了什麼、結果是什麼、誰審的」；設計在 [`refactor-plan.md`](refactor-plan.md)，
決定與偏離在 [`plan/journal.md`](plan/journal.md)。

測試在沙箱裡以 `CARGO_TARGET_DIR` 指到 repo 外的資料夾執行（repo 內 `target/` 的測試執行檔會
`Permission denied`）。新建的執行檔第一次執行偶爾仍被擋，重跑即過；下面記的都是重跑後的結果。

## T00-EVIDENCE

基底：`main` `7d6903c`（`Patch -> 0.6.1`），2026-12-04。

| 指令 | 結果 |
|---|---|
| `cargo test` | exit 0。lib 331 passed / 0 failed；`src/bin/eval.rs` 4 passed；整合測試 `deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 4、`runtime_store_sqlite` 23、`ss_report_render` 4 passed；七個 live 測試與一支 doctest 為 ignored |
| `bash scripts/check-doc-links.sh` | `doc link gate: PASS（92 檔）` |
| `bash .agent/skills/_shared/scripts/work-items.sh check` | `work-item check passed: 7 valid` |
| `python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan` | `"pass": true`，10 個 task、9 筆 journal 事件 |

與 `refactor-plan.md` 的出入：文件的基線是 spike 工作區的「lib 366 passed」；`main` 是 331。差的 35 支是
spike 未 commit 改動與 identity commit 帶來的，不在這個分支上。

基底核對（唯讀）：`main` 的 `src/mcp_client.rs` 是 198 行的單台版本，沒有路由表、沒有 `fan_out`、
沒有握手或列工具的逾時。洩漏點在 `main` 上的位置記在 [`plan/journal.md`](plan/journal.md)。

## T01-EVIDENCE

基底：`e2fa343`（`main` `7d6903c` 加 T0 文件 commit），2026-12-04。執行者回報；編排者複跑與 reviewer 審查另記。

> 本節與「第二輪」的數字、測試名與斷言訊息是**當輪**的紀錄；之後幾輪改過測試，現況以[第四輪](#t01-round-4)為準。已不存在的引用在原處標了「已取代」。

**RED（修之前，在這個分支上重現）。** 暫時的測試 `red_probe_tool_level_server_gone`：`McpClient::connect_http` 連 `FakeMcpHttp`、握手後關掉 server，`McpTool::call` 第一次的 `Rejected.reason` 是（識別字串以角括號代替）：

```text
… Transport error: calling MCP tool `bill_revenue`: Transport send error: Transport [rmcp::transport::worker::WorkerTransport<…StreamableHttpClientWorker<reqwest::async_impl::client::Client>>] error: Client error: error sending request for url (http://127.0.0.1:<port>/<路徑識別字串>/mcp?token=<token 識別字串>). …
```

路徑與 query token 兩個識別字串都在。這支探針之後改寫成 `connection_refused_after_the_handshake_leaks_nothing`。其餘行為（逾時、config、上游 message）沒有各自留下修前的 RED 紀錄，靠下面的 mutation 證明測試會抓。

| DoD | 測試 | 指令 | 結果 |
|---|---|---|---|
| A 編譯期無法表示 | （第一輪數字，已取代：現為 12 支 `compile_fail` + 12 支對照組，24 passed，見第四輪）`src/mcp_client.rs` 的 6 支 `compile_fail`（`?` 轉 anyhow、`anyhow::Error::from`、`{}`、`{:#}`、模組外建構 `ToolCallError`、模組外建構 `UpstreamMessage`），各配一支只少違規那一行的對照組 | `cargo test --doc mcp_client` | 12 passed |
| B 簽名 | `call_tool_text(&self, &str, Map) -> Result<String, ToolCallError>`，無 `anyhow` | 讀碼 | 符合 |
| C 汙點（工具層與 legacy） | `mcp_error_taint::connection_refused_after_the_handshake_leaks_nothing`、`http_500_leaks_nothing`、`http_401_leaks_nothing`、`a_hung_upstream_times_out_as_timeout_and_leaks_nothing`、`a_malformed_json_body_ends_at_the_timeout_and_leaks_nothing`、`a_lost_session_leaks_nothing`（各跑 `…/mcp`、`…/mcp/`、`localhost` 三種 URL），`the_legacy_loop_tool_message_leaks_nothing`；預設 port 形狀：`mcp_client::tests::a_real_reqwest_error_for_a_default_port_url_is_classified_and_redacted`、`redaction_replaces_normalized_and_raw_url_shapes_wholesale` | `cargo test --lib mcp_error_taint` | 13 passed（第一輪；第四輪為 24） |
| C 汙點（handler 層） | `an_unreachable_mcp_leaks_nothing_into_the_sse_error_frame_or_audit`（`/agent/stream`）、`…_openai_error_object_or_audit`（`/v1/chat/completions`）、`…_streamed_openai_error_or_audit`（同上 `stream: true`）；檢查回應本體、`ResponseFailed` audit、送給模型的 tool message、log 有同一個 ref | 同上 | 含在上列 |
| D 上游 message | `a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error`、`a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact`、`the_legacy_loop_shows_the_model_a_json_rpc_error_message`、`mcp_client::tests::upstream_message_is_truncated_on_a_char_boundary_and_data_is_dropped` | `cargo test --lib -- mcp_error_taint mcp_client::` | 32 passed（第二輪後；原本寫的指令把第二個 filter 放在 `--` 前，cargo 不接受，第二輪更正） |
| E 逾時 | `a_hung_upstream_times_out_as_timeout_and_leaks_nothing`；`config::tests::mcp_tool_call_timeout_defaults_overrides_and_rejects_zero`、`shipped_config_declares_the_mcp_tool_call_timeout` | `cargo test --lib -- mcp_tool_call_timeout shipped_config_declares_the_mcp app_config_load_carries` | 3 passed（第二輪後，含新增的 `app_config_load_carries_a_non_default_mcp_timeout`；原指令同上更正） |
| G | — | `cargo fmt -- --check` | exit 0 |
| G | — | `cargo clippy --all-targets --all-features -- -D warnings` | exit 0 |
| G | — | `cargo test` | exit 0。lib 350 passed（T00 為 331，+19）；`src/bin/eval.rs` 4；`deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 4、`runtime_store_sqlite` 23、`ss_report_render` 4；doctest 12 passed / 1 ignored；七個 live 測試 ignored |
| G | — | `cargo run --bin eval -- --pipeline-only` | `passed=3, failed=0` |
| G | — | `cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| G | — | `bash scripts/check-doc-links.sh` | `doc link gate: PASS（92 檔）` |

rmcp 0.17 上觀察到的分類：連線被拒 → `Unreachable`；HTTP 500、401、session 失效（404）→ `Unclassified`；掛住、`application/json` 壞內容 → `Timeout`；JSON-RPC error → `Protocol`。`SessionLost` 在 0.17 不會產生（拿不到 HTTP status）。

| 變異 | 改法 | 抓到的測試 |
|---|---|---|
| T01-M1 | `call_tool_text` 拿掉 `tokio::time::timeout`，直接 `await` `call_tool` | `a_hung_upstream_times_out_as_timeout_and_leaks_nothing`、`a_malformed_json_body_ends_at_the_timeout_and_leaks_nothing`（訊息 `the tool-call timeout did not end the calls`——**已取代**：這個斷言已不存在；現在由 `guarded` 的 `TEST_GUARD` 與精度斷言抓，見第三輪 mutant 表的「拿掉 `tokio::time::timeout`」） |
| T01-M2 | `fail()` 把 redact 前的錯誤鏈塞進 `upstream`，`model_text` 每個 kind 都附上它 | 9 支：`a_real_reqwest_error_…`、`connection_refused_…`、`http_500_…`、`http_401_…`、`a_lost_session_…`、`the_legacy_loop_tool_message_…`，以及三支 handler 層 `an_unreachable_mcp_…`（訊息：`leaks reqwest` / 識別字串） |
| T01-M3 | `McpTool` 致命錯誤用 `e.model_text(..)` 取代 `e.summary()` | `a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact`（`/agent/stream body carries the upstream message`）；另有 7 支因 `AgentError` 出現第二個 ref 而失敗（`assert_eq!(ref_ids(..).len(), 1)`——**已取代**：這個斷言已不存在；致命句現在由 `tool_level` 的錨定 regex 整句比對，見第三輪 mutant 表的「致命句附上 `{:?}`」） |
| T01-M4 | 把 6 支 `compile_fail` 改成一般 doctest 再跑 | 每支都只在違規那一行失敗：`?` → `E0277 ToolCallError: std::error::Error is not satisfied`；`anyhow::Error::from` → `E0277 … std::error::Error is not satisfied`；`{}`、`{:#}` → `E0277 ToolCallError doesn't implement std::fmt::Display`；建構 → `E0451 fields … are private`（兩支）。6 支對照組通過 |

變異都在原地套用、跑 `cargo test --lib`、再用備份還原，還原後 `src/mcp_client.rs`、`src/agent/tools.rs` 的 sha1 與變異前相同。

<a id="t01-round-2"></a>

### T01 第二輪（回應獨立 reviewer，2026-12-04）

Reviewer 沒有找到洩漏，但留下 17 個存活的 mutant 與幾處說過頭的文字。這一輪先寫測試、看它對現行程式或指定的 mutant 失敗，再修。修之前失敗的紀錄（RED）：`upstream_message_has_no_control_or_bidi_characters_and_no_urls`、`only_invalid_params_tells_the_model_to_correct_its_arguments`、`connection_refused_after_the_handshake_leaks_nothing`（detail 不含 `refused`）、`a_hostile_json_rpc_message_cannot_forge_or_flood_a_log_line`。其餘是釘住既有行為的測試，靠下表的 mutation 證明它們會抓。

程式面的變更：

- log 的 `detail` 帶出 reqwest 錯誤的 `source()` 鏈，每個 ref 恰好一行，上限 2000 字元，控制與 bidi 字元以 `\u{…}` 跳脫。
- 上游 message 的控制、C1、bidi 字元換成空白，並且遮 URL。
- 時限改成 `connect_http(url, &McpConfig)` 的必要參數；`with_tool_call_timeout`、`DEFAULT_TOOL_CALL_TIMEOUT` 移除；`config` 不再依賴 `mcp_client`。
- 移除 `SessionLost`（0.17 不會產生）與 `is_retryable`（沒有呼叫者）。
- 只有 `-32602` 叫模型改參數。

文件面的更正：

- 「兩次逾時、120 秒」不成立，最壞是 (授權資料工具數 + 1) × 時限。
- 「transport 文字沒有欄位可放」是測試擋的，不是型別擋的。
- JSON 本體的 500 會走到 `Timeout`。
- rmcp worker 的排隊限制。

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | exit 0 |
| `cargo test` | exit 0。lib 366 passed（第一輪 350，+16）；`src/bin/eval.rs` 4；`deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 4、`runtime_store_sqlite` 23、`ss_report_render` 4；doctest 14 passed / 1 ignored；七個 live 測試 ignored |
| `cargo test --doc mcp_client` | 14 passed（7 支 `compile_fail` + 7 支對照組；新增 `UpstreamMessage` 的 `{:?}` 一對） |
| `cargo test --lib mcp_error_taint` | 20 passed |
| `cargo test --lib -- mcp_error_taint mcp_client::` | 32 passed |
| `cargo test --lib -- mcp_tool_call_timeout shipped_config_declares_the_mcp app_config_load_carries` | 3 passed |
| `cargo run --bin eval -- --pipeline-only` | `passed=3, failed=0` |
| `cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh` | `doc link gate: PASS（92 檔）` |
| `cargo doc --no-deps` | 14 個 warning，與 HEAD 基線相同，沒有一個在 `mcp_client` |

Reviewer 點名的 mutant，第二輪後由誰殺掉（原地套用、跑 `cargo test --lib`，必要時加 `--doc mcp_client` 或 `cargo build --bins`，再還原並核對 sha1）：

| Mutant | 殺掉它的測試 |
|---|---|
| 兩個型別都 `derive(Debug)`（拿掉手寫的 `Debug`） | `mcp_client::tests::debug_never_shows_the_upstream_message`；doctest `UpstreamMessage`（`{:?}` 那支 `compile_fail`） |
| log 的 `detail` 為空字串 | 15 支 `mcp_error_taint`（`assert_log_correlates` → `detail_line`：detail 非空），例如 `connection_refused_after_the_handshake_leaks_nothing` |
| log 行記兩次 | 同上 15 支（每個 ref 恰好一行 detail） |
| `error_chain` 不走 `source()` | `mcp_client::tests::the_error_chain_walks_every_source_and_skips_repeated_text`（見下方說明） |
| 上限 500 → 5000 | `mcp_client::tests::upstream_message_cap_is_500_chars_counted_in_chars` |
| `truncated` 以位元組計 | 同上 |
| 只遮第一個 URL | `mcp_client::tests::redaction_covers_every_url_in_the_text_and_any_scheme` |
| 只遮 http(s) | 同上 |
| `AppConfig::load` 忽略 `[mcp]` | `config::tests::app_config_load_carries_a_non_default_mcp_timeout` |
| 時限 × 4 | `mcp_error_taint::a_hung_upstream_times_out_as_timeout_and_leaks_nothing`（耗時 < 3 × 時限）、`characterisation_concurrent_calls_queue_behind_a_json_mode_server` |
| `model_text(&self.mcp_name)` | `mcp_error_taint::the_rejection_names_the_advertised_tool_not_the_wire_name` |
| `agent::tools` 的 warn log 帶 `model_text` | 14 支 `mcp_error_taint`（`assert_log_correlates`：`agent::tools` 的行不含 `returned NO data`） |
| `ServiceError::Timeout` → `Unclassified` | `mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind` |
| `Io` / `TransportChannelClosed` → `Unclassified` | 同上 |
| W1：`src/main.rs` 不傳時限 | 編譯失敗：`error[E0061]: this function takes 2 arguments but 1 argument was supplied` |
| W2：`src/runtime/eval/runner.rs` 不傳時限 | 同上 |

說明：

- **`error_chain` 不走 `source()`。** 第一次跑時這個 mutant 存活。原因是 rmcp 0.17 的 `ServiceError` 沒有任何 `#[source]`，`source()` 永遠是 `None`；refused 這類根因是 `classify` 對 `StreamableHttpError::Client` 另外呼叫 `append_sources` 帶出來的。對 0.17 來說這個 mutant 等價，所以補了直接呼叫 `error_chain` 的單元測試，讓升 rmcp、加上 `#[source]` 之後仍有保護；補上後它就被殺掉。
- **還原與建置。** mutation runner 用 `copy2` 還原，保留了舊的 mtime，cargo 因此把最後一個 mutant 的建置當成最新的，沒有重建，導致一次假失敗。已改成還原後更新 mtime，並重建重跑。上表每個 mutant 都會改動原始檔、觸發整個 crate 重建，所以結果不受影響。
- **工作樹。** 還原後 `git status` 與變異前相同。

第一輪 DoD 表裡兩條指令（第 44、45 行）的 filter 放在 `--` 前，cargo 不接受，已更正並以第二輪的數字重跑。

<a id="t01-round-3"></a>

### T01 第三輪（2026-12-04）

主要變更：先遮 URL 再清字元（原本反過來，控制字元能把 URL 與 query 切開）；`isError` 那筆 warn 的工具名改走 `log_field`；工具名在 log 裡跳脫並限長；不安全字元改成明列的範圍；逾時分成 `GENEROUS_TIMEOUT`、`SHORT_TIMEOUT`、`PRECISION_TIMEOUT` 與 `TEST_GUARD`；`compile_fail` 補到 12 對；文件的保證逐條標上由什麼強制。

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check`、`cargo clippy --all-targets --all-features -- -D warnings` | 都是 exit 0 |
| `cargo test` | exit 0。lib 375 passed；`src/bin/eval.rs` 4；`deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 4、`runtime_store_sqlite` 23、`ss_report_render` 4；doctest 24 passed / 1 ignored；七個 live 測試 ignored |
| `cargo run --bin eval -- --pipeline-only` / `--response --replay config/runtime/evals/replay-smoke.json` | `passed=3, failed=0` / `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh` | `doc link gate: PASS（92 檔）` |
| 穩定度：`cargo test --lib mcp_error_taint` 重複 30 次 | 30/30 exit 0，每次 22 passed |
| 穩定度：`cargo test --lib` 重複 12 次 | 12/12 exit 0，每次 375 passed |

23 個 mutant 全被殺掉（原地套用 → `cargo test --lib`，doctest 類加跑 `--doc mcp_client` → 還原、更新 mtime、核對 sha1；每個都確認 log 裡有 `Compiling datacenter-agent`）。最後一個 mutant 還原時磁碟滿了，`src/mcp_client.rs` 停在 mutant 狀態；已手動還原，用 `cmp` 確認與備份相同，最後三個 mutant 重跑。表中的「殺掉它的測試」是完整清單（runner 原本的 regex 漏掉名字帶數字的測試，如 `http_500_leaks_nothing`；這裡已從 log 重抓）：

| Mutant | 殺掉它的測試 |
|---|---|
| 致命句附上 `{:?}` | `mcp_error_taint`：`connection_refused_…`、`http_500_…`、`http_401_…`、`a_hung_upstream_times_out_…`、`a_malformed_json_body_…`、`http_500_with_a_json_body_…`、`a_lost_session_…`、`a_connection_closed_…`、`a_json_rpc_error_message_reaches_the_model_truncated_…`、`the_rejection_names_the_advertised_tool_not_the_wire_name` |
| 致命句用廣告名 | `the_rejection_names_the_advertised_tool_not_the_wire_name` |
| log 降到 DEBUG／拿掉 `tool=`／拿掉 `kind=` | 各 16 支 `mcp_error_taint`（`detail_line`：level 是 `WARN`、欄位都在），含兩支惡意輸入測試與四支 handler 測試 |
| 逾時的 detail 不記毫秒數 | `a_hung_upstream_times_out_as_timeout_and_leaks_nothing` |
| 不安全字元集拿掉 LRM/RLM、只留 U+202D–202E、拿掉 U+061C | `mcp_client::tests::the_unsafe_set_is_exactly_the_documented_ranges_on_both_paths` |
| 先清字元再遮 URL | 當時的 `nothing_inside_a_url_can_split_it_from_its_query`（第四輪改名，見下） |
| `tool=` 不跳脫 | `a_hostile_tool_name_cannot_forge_a_log_line` |
| 拿掉 reqwest `is_timeout` 那個 arm／改判 `Unreachable` | `mcp_client::tests::a_reqwest_timeout_on_an_open_connection_is_timeout` |
| 非 -32602 的句子不帶 ref／-32600 當成 invalid params | `mcp_client::tests::exactly_invalid_params_gets_the_correct_the_arguments_sentence` |
| `Unclassified` 的句子改成 `Unreachable` 的 | `mcp_client::tests::each_kind_says_only_its_own_thing` |
| `ToolCallError::new` 改 `pub`；兩個型別的欄位改 `pub`；`from_protocol_error` 改 `pub`；`UpstreamMessage` 加 `Display` | 只有 doctest 抓到（`compile_fail` 變成能編譯），lib 測試全過——這些是 crate 外的可見性，本來就該由 doctest 擋 |
| `Debug` 不印 kind | `mcp_client::tests::debug_never_shows_the_upstream_message` |
| ref 只有 4 個十六進位字 | `an_error_ref_is_mcp_and_twelve_hex_digits_and_fresh_each_time`、`every_kind_has_a_fixed_template_naming_the_tool_and_the_ref`，以及 15 支 `mcp_error_taint`（ref 的 regex 對不上） |
| 拿掉 `tokio::time::timeout` | `a_hung_upstream_times_out_as_timeout_and_leaks_nothing`、`a_malformed_json_body_ends_at_the_timeout_and_leaks_nothing`、`http_500_with_a_json_body_ends_at_the_timeout_and_leaks_nothing`、`a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls`、兩支 characterisation；靠 `TEST_GUARD` 讓 `cargo test` 照樣結束 |

<a id="t01-round-4"></a>

### T01 第四輪（2026-12-04）

第三位獨立 reviewer 沒有找到洩漏，120 次跑沒有 flake，拿掉逾時後測試套件照樣會結束；但文件裡幾條說法仍有存活的 mutant。這一輪每支新測試都先對指定的 mutant 跑過、確認失敗。

程式與測試：

- **R4-1** `UpstreamMessage` 只給 JSON-RPC error：`each_rmcp_error_arm_maps_to_its_kind` 加了 `McpError` 一列，並對每個 arm 斷言 `upstream.is_some() == 是 McpError`；兩支 reqwest 測試斷言 `is_none()`；新增 `a_call_timeout_carries_no_upstream_message`（走 `fail` 的逾時路徑，真的 transport）。
- **R4-2** 假 server 新增 `FakeMcpMode::ToolErrorResult`；新增 `an_is_error_result_is_ok_with_one_warning_and_no_forged_line`。
- **R4-3** `a_logged_tool_name_is_cut_at_200_chars`（單元）、`a_long_tool_name_is_cut_in_the_log_line`（taint，解析 log 行的 `tool=`）。
- **R4-4** `a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error` 斷言 detail 行含 `FAKE_MCP_ERROR_DATA`，致命錯誤的每種渲染不含；handler 測試斷言回應本體、audit、模型的 tool message 都不含。
- **R4-5** `the_model_text_of_every_kind_is_exactly_the_golden_sentence`：七種情況的整句，逐字比對。
- **R4-6** `tool_level` 對每個 ref 斷言 `kind=` 的值等於回傳的 kind（`assert_logged_kind`）；精度逾時與惡意 JSON-RPC 測試也加了。
- **R4-7** 不安全字元集測試改成對全部 Unicode scalar value 比對獨立的範圍清單，並對每個範圍的每個成員跑 model 與 log 兩條路徑。
- **R4-8** `a_connection_closed_without_an_answer_leaks_nothing` 改用 `GENEROUS_TIMEOUT`（它預期的是 `Unclassified`，不能跟 300 ms 的時限賽跑）。其餘 `SHORT_TIMEOUT` 的使用者——`a_hung_upstream_times_out_…`、`a_malformed_json_body_…`、`http_500_with_a_json_body_…`、`a_hung_upstream_fails_a_six_tool_stage_…`——都只預期 `Timeout`。
- **R4-9** 清洗後是空字串（或只剩空白）的上游 message 不再產生 `The server's message: "".`；`an_empty_upstream_message_adds_no_clause`。
- **R4-10** `a_hostile_tool_name_cannot_forge_a_log_line` 那行過長的字串抽成 `FORGED_LOG_PREFIX`，rustfmt 現在會格式化它的本體；`src/agent/tools.rs` 的 `MCP_TRANSPORT_RETRIES` 說明改成：任何 `ToolCallError`（含 JSON-RPC error 與逾時）都算，成功會歸零。

文件：`mcp-client.md` 依 D1–D7 更正（crate 內的私有性沒有測試擋；`UpstreamMessage` 只給 JSON-RPC 由哪些測試強制；URL 遮蔽只保證 `://` 之後；`isError` 的文字原樣給模型；handler 矩陣哪些是推論；`HTTP_PROXY` 依賴——已實測：設 `HTTP_PROXY` 不設 `NO_PROXY` 時 `connection_refused_…` 0.01 秒內在握手失敗，加上 `NO_PROXY=127.0.0.1,localhost` 就通過）；`CHANGELOG.md` 與 `UpstreamMessage` 的 doc comment 改成明列範圍（D4）。

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | exit 0 |
| `cargo test` | exit 0。lib 381 passed（第三輪 375，+6）；`src/bin/eval.rs` 4；`deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 4、`runtime_store_sqlite` 23、`ss_report_render` 4；doctest 24 passed / 1 ignored；七個 live 測試 ignored |
| `cargo test --doc mcp_client` | 24 passed（12 支 `compile_fail` + 12 支對照組） |
| `cargo test --lib mcp_error_taint` | 24 passed |
| `cargo test --lib -- mcp_error_taint mcp_client::` | 47 passed |
| `cargo test --lib -- mcp_tool_call_timeout shipped_config_declares_the_mcp app_config_load_carries` | 3 passed |
| `cargo run --bin eval -- --pipeline-only` | `passed=3, failed=0` |
| `cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh` | `doc link gate: PASS（92 檔）` |
| 穩定度：`mcp_error_taint` 測試 binary 重複 20 次、6 個並行 | 20/20 exit 0，每次 24 passed |

這一輪的 17 個 mutant 全被殺掉（作法同第三輪；每個都有 `Compiling datacenter-agent`，還原後 `src/mcp_client.rs` 的 sha1 與變異前相同）：

| Mutant | 殺掉它的測試 |
|---|---|
| `TransportSend` arm 建一個 `UpstreamMessage` | `mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind`、`a_refused_reqwest_connect_is_unreachable`、`a_reqwest_timeout_on_an_open_connection_is_timeout` |
| 刪掉整個 `isError` 區塊 | `mcp_error_taint::an_is_error_result_is_ok_with_one_warning_and_no_forged_line` |
| `isError` → `Err(Unclassified)` | 同上 |
| `isError` 的 warn 用原始工具名 | 同上 |
| `LOG_FIELD_MAX_CHARS` 200 → 200_000 | `mcp_client::tests::a_logged_tool_name_is_cut_at_200_chars`、`mcp_error_taint::a_long_tool_name_is_cut_in_the_log_line` |
| `log_field` 用 `log_safe(raw, usize::MAX)` | 同上兩支 |
| `tool = %log_detail(tool)` | `mcp_error_taint::a_long_tool_name_is_cut_in_the_log_line` |
| log 的 detail 拿掉 `data`（`format!("Mcp error: {}: {}", code, message)`） | `mcp_error_taint::a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error` |
| `retry_same` 改成 “Keep calling `{tool}` until it works.” | `mcp_client::tests::the_model_text_of_every_kind_is_exactly_the_golden_sentence` |
| 中性句改成 “Never call `{tool}` again” | 同上 |
| `DO_NOT_INVENT` 縮短 | 同上 |
| `fail()` 記固定的 `kind = ?ToolFailureKind::Unclassified` | 6 支 `mcp_error_taint`：`connection_refused_…`、`a_hung_upstream_times_out_…`、`a_malformed_json_body_…`、`http_500_with_a_json_body_…`、`a_json_rpc_error_message_reaches_the_model_truncated_…`、`a_hostile_json_rpc_message_cannot_forge_or_flood_a_log_line` |
| 不安全字元集挖掉 U+200C–200D／U+202B–202C／U+2067–2068 | `mcp_client::tests::the_unsafe_set_is_exactly_the_documented_ranges_on_both_paths` |
| 不安全字元集拿掉 TAB | 同上 |
| 拿掉空 message 的判斷（R4-9） | `mcp_client::tests::an_empty_upstream_message_adds_no_clause` |

第四輪**沒有**處理、交給後續任務的（編排者記錄）：工具名裡的空白可以在同一行 log 裡偽造欄位（`x error_ref=… detail=…`）；legacy 迴圈自己用原始 `tool = %tc.name` 記的 log；`tool_call_timeout_ms = 1`。

<a id="t01-round-5"></a>

### T01 第五輪（2026-12-04）

**N1（第四輪引入的回歸）。** 第四輪新增的 `mcp_client::tests::a_call_timeout_carries_no_upstream_message` 對 `FakeMcpMode::Hang` 直接 `await` `call_tool_text`，沒有外層上限。拿掉 `call_tool_text` 的 `tokio::time::timeout` 後，它會永遠掛住，`cargo test --lib` 不會結束；所以第四輪「拿掉逾時後測試套件照樣會結束」在第四輪的樹上不成立。修法：`mcp_client::tests` 新增 `bounded`（30 秒外層 `tokio::time::timeout`，逾時就 panic，與 `mcp_error_taint` 的 `guarded` 相同），並把這個模組的四支 async 測試都包進去：`a_call_timeout_carries_no_upstream_message`、`a_reqwest_timeout_on_an_open_connection_is_timeout`（listener 只收不回）、`a_refused_reqwest_connect_is_unreachable`、`a_real_reqwest_error_for_a_default_port_url_is_classified_and_redacted`。盤點：crate 裡其他對上游 `await` 的測試只有 `mcp_error_taint` 的 24 支，全部已經包在 `guarded` 裡；`tests/` 底下沒有用 `FakeMcpHttp` 或掛住模式的測試。

驗證：把 `call_tool_text` 的時限拿掉（`match Ok::<_, Elapsed>(self.peer.call_tool(params).await)`，與直接 `await` 等價），在 300 秒的外部 watchdog 下跑 `cargo test --offline --lib`：**自己結束**，exit 101，牆鐘 36 秒（測試本身 30.31 秒），374 passed / 7 failed：`mcp_client::tests::a_call_timeout_carries_no_upstream_message`、`mcp_error_taint::a_hung_upstream_times_out_as_timeout_and_leaks_nothing`、`a_malformed_json_body_ends_at_the_timeout_and_leaks_nothing`、`http_500_with_a_json_body_ends_at_the_timeout_and_leaks_nothing`、`a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls`、`characterisation_concurrent_calls_queue_behind_a_json_mode_server`、`characterisation_one_hung_call_wedges_the_handle_after_the_upstream_recovers`。

**M1。** `isError` 那筆 WARN 的工具名上限原本沒有測試釘住。`an_is_error_result_is_ok_with_one_warning_and_no_forged_line` 加了一個 5,000 字元的工具名，斷言 `tool=` 的值恰好是前 200 字元加 ` …[cut]`。

| Mutant | 殺掉它的測試 |
|---|---|
| `isError` 的 warn 用 `log_detail(name)` | `mcp_error_taint::an_is_error_result_is_ok_with_one_warning_and_no_forged_line` |
| `isError` 的 warn 用 `log_safe(name, usize::MAX)` | 同上 |
| 拿掉 `call_tool_text` 的 `tokio::time::timeout`（N1） | 上列 7 支，且 `cargo test` 自己結束 |

每個 mutant 都有 `Compiling datacenter-agent`，還原後 `src/mcp_client.rs` 的 sha1 與變異前相同。runner 的失敗清單 regex 已改成允許數字。

**M2。** 第一輪表裡兩處引用改成第三輪 mutant 表上實際的列名（「拿掉 `tokio::time::timeout`」、「致命句附上 `{:?}`」）。

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check`、`cargo clippy --all-targets --all-features -- -D warnings` | 都是 exit 0 |
| `cargo test` | exit 0。lib 381 passed；`src/bin/eval.rs` 4；`deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 4、`runtime_store_sqlite` 23、`ss_report_render` 4；doctest 24 passed / 1 ignored；七個 live 測試 ignored |
| 穩定度：`mcp_error_taint` 測試 binary 重複 12 次、6 個並行 | 12/12 exit 0，每次 24 passed |

<a id="t01-orchestrator"></a>

### T01 編排者複驗與獨立審查（2026-12-04）

上面各輪是執行者的回報。這一段是編排者自己跑的結果，以及四位各自沒看過執行過程的 reviewer 的結論。

**編排者在最終的樹上自己跑的（`--offline`，`CARGO_TARGET_DIR` 在 repo 外）：**

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | exit 0 |
| `cargo test` | exit 0。lib 381 passed；doctest 24 passed / 1 ignored；其餘各 binary 的數字與第五輪表相同 |
| `cargo run --bin eval -- --pipeline-only` | `passed=3, failed=0` |
| `cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh` | `doc link gate: PASS（92 檔）` |
| `bash .agent/skills/_shared/scripts/work-items.sh check` | exit 0 |
| `python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan` | `pass: true` |
| 拿掉 `call_tool_text` 的 `tokio::time::timeout`，在 300 秒 watchdog 下跑 `cargo test --lib`（repo 外的複本） | 自己結束，牆鐘 41 秒，exit 101，374 passed / 7 failed（與第五輪列的 7 支相同） |

**編排者自己設計的變異**（與執行者、reviewer 的清單分開挑；在 repo 外的複本上套用、跑 `cargo test --lib`，每個都重建）：

| 輪次 | 變異數 | 結果 |
|---|---|---|
| 第一輪 | 9 | 全部被抓到 |
| 第二輪 | 10 | 全部被抓到 |
| 第三輪 | 12 | 10 個被抓到；2 個存活（`isError` 那行 warn 用原始工具名、`log_field` 不限長），列入第四輪 |
| 第四輪 | 6（含上面 2 個） | 全部被抓到：`an_is_error_result_is_ok_with_one_warning_and_no_forged_line`、`a_logged_tool_name_is_cut_at_200_chars`、`a_long_tool_name_is_cut_in_the_log_line`、`an_empty_upstream_message_adds_no_clause`、`a_call_timeout_carries_no_upstream_message`，以及 `summary()` 改字被 4 支逾時類汙點測試抓到 |

**獨立審查（每一位都是全新的、只拿到工作樹與驗收條件）：**

| Reviewer | 審的範圍 | 洩漏 | 結論 | 處理 |
|---|---|---|---|---|
| 1 | 第一輪的完整變更 | 沒有找到 | PASS WITH FIXES：17 個存活的 mutant、log 缺根因、`{:?}` 沒有保護、「兩次逾時 120 秒」不成立 | 第二輪 |
| 2 | 第二輪的完整變更 | 沒有找到 | PASS WITH FIXES：一支會在高負載下失敗的測試、拿掉逾時後測試套件卡死、log 的 `tool` 欄位可偽造新行、清洗順序錯誤、29 個存活的 mutant | 第三輪 |
| 3 | 第三輪的完整變更 | 沒有找到（另試 17 種失敗模式） | PASS WITH FIXES：120 次跑零失敗；6 項 Important 都是「文件說有測試擋、實際沒有」或證據過期 | 第四輪；I1 以 `plan/journal.md` 的 deviation 處理 |
| 4 | 第四輪的差異 | 沒有找到 | PASS WITH FIXES：前 10 項全部關閉；新的一項 Important（N1：新測試沒有上限）與兩項 Minor | 第五輪；N1 由編排者照 reviewer 的步驟重現確認已修 |

第五輪只動測試與文件（`bounded` 包住 `mcp_client::tests` 的四支 async 測試、`isError` 的長工具名斷言、報告的兩處引用），沒有再派第五位 reviewer；N1 是可以直接重現的問題，重現結果在上表。

**審查留下、不在 T01 處理的項目**（各自寫進後面 task 的 DoD，見 `plan/plan.md` 與 `plan/journal.md`）：

- rmcp 0.17 一次卡住整條 handle 卡死 → T02。
- `main.rs`／`runner.rs` 可以傳 `McpConfig::default()` 而沒有測試發現 → T05。
- `list_openrouter_tools` 仍回 `anyhow::Result`；上游廣告的工具名沒有字元集驗證（工具名帶空白時可在同一行 log 裡偽造欄位）→ T06。
- legacy 迴圈自己的 `tool = %tc.name` 原樣記 log → T04 刪除 legacy 迴圈。
- 既有、與本變更無關：`server::rate_limit::tests::per_actor_rejection_audits_the_actor_without_leaking_network_metadata` 偶發失敗（reviewer 2 量到約 2%；失敗的斷言是序列化結果不含 `"123"`，推測是隨機產生的欄位剛好含這三個數字，沒有再查證），列為後續項目。

<a id="t02-evidence"></a>

## T02-EVIDENCE

基底：`010c1ac`（T01），2026-12-07。執行者回報；編排者複跑與 reviewer 審查另記。以下到「偏離與留下的事」為**第一輪**的數字與敘述；第二輪的更正（自建 HTTP client、log 允許清單、在途重啟的真實 kind 等）與新數字見 [T02 第二輪](#t02-第二輪)，兩者衝突時以第二輪為準。rmcp client 0.17.0 → 3.12.1（`Cargo.toml` 兩處 `3.12`，`cargo update --offline -p rmcp`）。

**RED（改之前／改法套上之前就失敗的紀錄）。**

- `mcp_client::tests::each_rmcp_error_arm_maps_to_its_kind`（新的 3.12 arm）在 `classify` 改寫前失敗：`left: Unclassified, right: SessionLost`；`server_authored_text_in_a_transport_error_is_withheld_from_the_log_detail` 失敗（detail 含 server 寫的識別字串）。
- T1 的 characterisation 在升到 3.12.1、什麼都還沒改時就失敗——也就是 rmcp 已經改掉那些行為：`characterisation_one_hung_call_wedges_the_handle_after_the_upstream_recovers` 觀察到 `[Ok, Ok, Ok]`（預期三次 `Timeout`）；`characterisation_concurrent_calls_queue_behind_a_json_mode_server` 觀察到三支都成功；壞 JSON 與 JSON 本體的 500 不再等到時限。`http_401_leaks_nothing` 失敗：本 crate 的 log 行含 token 識別字串（`WWW-Authenticate` challenge 經 `AuthRequired` 的 `#[source]` 進了 `error_chain`）——這是升版帶來的真洩漏，由 `log_detail_of` 修掉。
- `mcp_session_recovery` 的六支：在 T02-M1（`reinit_on_expired_session(false)`，等同 0.17 的行為）下 6/6 失敗，例如 `a_forgotten_session_is_re_established_and_the_next_call_succeeds`：`ToolCallError { kind: SessionLost, .. }`。
- `the_default_log_filter_keeps_the_endpoint_out_of_every_log_line` 在沒有 `rmcp=off` 的舊預設下失敗：4 行帶識別字串的 rmcp log（`rmcp::transport::worker` "worker quit with fatal … url: …"；`rmcp::transport::streamable_http_client` "fail to get common stream … for url (…)"、"sse client event stream terminated with error"、"fail to delete session"）。這個前置條件留在測試裡。

**分類，前後對照**（真的 HTTP transport 對 `FakeMcpHttp`；完整表與測試名見 [`mcp-client.md`](../../reference/modules/mcp-client.md#工具呼叫的錯誤邊界)）：

| 失敗模式 | rmcp 0.17 | rmcp 3.12.1 |
|---|---|---|
| 連線被拒 | `Unreachable` | `Unreachable` |
| HTTP 500 `text/plain` | `Unclassified` | `ServerStatus { 500 }` |
| HTTP 500 JSON 本體 | `Timeout`（等到時限） | `ServerStatus { 500 }`（立刻） |
| 401 帶 challenge | `Unclassified` | `Unauthorized` |
| session 一直失效（404） | `Unclassified`，之後永久失敗 | `SessionLost`（先重新握手、重送一次） |
| session 失效一次（重啟） | 永久失敗 | 成功 |
| 掛住 | `Timeout` | `Timeout` |
| 壞 JSON | `Timeout` | `Unclassified`（立刻） |
| 讀完就斷線 | `Unclassified` | `Unclassified` |
| JSON-RPC error | `Protocol` | `Protocol` |
| `is_error` 結果 | `Ok` | `Ok` |
| 在途時重啟（header 前／SSE 已開） | — | `Unclassified`／`Unreachable`，下一次成功 |
| 重新握手掛住／回 500 | — | `SessionLost`（5 秒）／`ServerStatus { 500 }`，之後恢復 |

**依賴圖。** `cargo tree -d` 新增的重複版本全部來自 rmcp 3.12.1：`base64` 0.23.1（另有 0.22.1）、`sha2` 0.11.3（另有 0.10.9）與它帶的 `digest` 0.11.3、`block-buffer` 0.12.1、`crypto-common` 0.2.2、`cpufeatures` 0.3.1；新 crate 還有 `hybrid-array`、`const-oid`、`jiff` 1.1、`syn` 3.0.10（proc-macro）、`unicode-general-category`、`portable-atomic-util`。`sse-stream` 0.2.3 → 0.2.6。`reqwest`（0.13.4）與 `hyper`（1.10.1）都仍只有一個版本，與升版前相同。`schemars` 0.8／1.2 兩版在升版前就並存。

**真的 server，loopback。** `examples/mcp_loopback_restart.rs`（同一個 `McpClient`；server 以 `BIND_ADDR=127.0.0.1 BIND_PORT=<空 port> DATACENTER_API_BASE=http://127.0.0.1:9 "$BIN" --serve` 啟動，工作目錄是 datacenter-mcp checkout，因為它讀 `config.toml`）：

```text
$ DATACENTER_MCP_BIN=$HOME/datacenter-mcp/target/debug/datacenter-mcp target/debug/examples/mcp_loopback_restart
server pid 98695 listening on 127.0.0.1:61387
before restart: tools/list -> 6 tools ["bill_charge", "bill_member_analysis", "bill_revenue", "business_metrics", "member_analysis", "station_revenue_ranking"]
before restart: tools/call bill_revenue -> answered by the server with a JSON-RPC error (kind Protocol { code: -32603 }: its own upstream is unreachable, as configured)
server pid 98695 killed (signal: 9 (SIGKILL)); port closed
server pid 98696 listening on 127.0.0.1:61387
after restart, same client: tools/list -> 6 tools ["bill_charge", "bill_member_analysis", "bill_revenue", "business_metrics", "member_analysis", "station_revenue_ranking"]
after restart, same client: tools/call bill_revenue -> answered by the server with a JSON-RPC error (kind Protocol { code: -32603 }: its own upstream is unreachable, as configured)
OK: the same McpClient kept working across a server restart
exit 0
```

結束後 `pgrep -x datacenter-mcp` 沒有任何程序。同一支 example 在 T02-M1 下失敗：`after restart, same client: tools/list … Session expired (HTTP 404)`，exit 1。

**Gates**（`CARGO_TARGET_DIR` 在 repo 外）：

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --offline --all-targets --all-features -- -D warnings` | exit 0 |
| `cargo test --offline` | exit 0。lib 392 passed；`src/bin/eval.rs` 4；`deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 4、`runtime_store_sqlite` 23、`ss_report_render` 4；doctest 24 passed / 1 ignored；七個 live 測試 ignored |
| `cargo test --offline --doc mcp_client` | 24 passed（12 `compile_fail` + 12 對照組） |
| `cargo test --offline --lib mcp_error_taint` | 26 passed |
| `cargo test --offline --lib mcp_session_recovery` | 6 passed |
| `cargo run --offline --bin eval -- --pipeline-only` | `passed=3, failed=0` |
| `cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh` | `doc link gate: PASS（92 檔）` |

**穩定性。** lib 測試執行檔 12 次、6 個並行：12/12 exit 0，每次 392 passed（23 秒）。`mcp_error_taint` + `mcp_session_recovery` 20 次、6 個並行：20/20 exit 0，每次 32 passed（44 秒）。已知偶發的 `server::rate_limit::tests::per_actor_rejection_audits_the_actor_without_leaking_network_metadata` 在這 12 次裡沒有失敗（0/12；它的失敗率約 2%，12 次不足以說明什麼）。拿掉每次呼叫的時限（`timeout(…)` 換成直接 `await`）時，`cargo test --offline --lib` 在 5 分鐘 watchdog 下自己結束：33 秒、exit 101、6 支失敗（`a_call_timeout_carries_no_upstream_message`、`a_hung_upstream_times_out_as_timeout_and_leaks_nothing`、`a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls`、`one_hung_call_does_not_wedge_…`、`more_hung_calls_than_the_in_flight_limit_…`、`the_default_log_filter_…`，除第一支外都由 `guarded` 的 30 秒 `TEST_GUARD` 結束），watchdog 沒有觸發。

**變異**（原地套用、`touch`、確認重新編譯、跑 `cargo test --offline --lib <filter>`、從備份還原再 `touch`；runner 在 repo 外）：

| 變異 | 改法 | 結果 / 抓到的測試 |
|---|---|---|
| T02-M1 | `reinit_on_expired_session(false)` | KILLED：`mcp_session_recovery` 六支、`a_lost_session_leaks_nothing`、`the_default_log_filter_…` |
| T02-M2 | `call_tool` 換成 `Peer::send_request`（沒有 `AbandonedRequestGuard`） | KILLED：`one_hung_call_does_not_wedge_…`、`more_hung_calls_than_the_in_flight_limit_…`（"Hang: 16 stalled request(s) still open on the server 5s after their callers timed out"）。另外拿掉 (c) 的檢查再跑：(b) 單獨也抓到（"the call after recovery: Timeout"） |
| Auto → `Initialize` | `ClientLifecycleMode::Initialize` | KILLED：`connect_probes_server_discover_then_falls_back_to_the_initialize_handshake` |
| `SessionExpired` → `Unclassified` | 拆出獨立 arm | KILLED：`each_rmcp_error_arm_maps_to_its_kind`、`a_lost_session_leaks_nothing` |
| `SessionRecoveryTimeout` → `Timeout` | 拆出獨立 arm | KILLED：`each_rmcp_error_arm_maps_to_its_kind`、`a_re_handshake_that_never_answers_fails_as_session_lost` |
| SessionLost 的句子換成 Timeout 的 | `model_text` | KILLED：`each_kind_says_only_its_own_thing`、`the_model_text_of_every_kind_is_exactly_the_golden_sentence` 等 3 支 |
| 0.17 值：`HttpStatus` arm 拿掉 | → `Unclassified` | KILLED：5 支 |
| 0.17 值：Auth arm 拿掉 | → `Unclassified` | KILLED：2 支 |
| 0.17 值：session 錯誤 arm 拿掉 | → `Unclassified` | KILLED：3 支 |
| 0.17 值：rmcp 合成 notice arm 拿掉 | → `Protocol` | KILLED：`each_rmcp_error_arm_maps_to_its_kind` |
| 0.17 值：log detail 不再扣 server 文字 | `log_detail_of` 回完整錯誤鏈 | KILLED：4 支（含 `http_401_leaks_nothing`） |
| log filter 放寬 | `rmcp=off` → `rmcp=warn`（非 debug／debug 各一次） | KILLED：`the_default_log_filter_…`（兩次） |
| 拿掉每次呼叫的時限 | 見「穩定性」 | KILLED：6 支，套件 33 秒內自己結束 |
| 自訂：`legacy_version: None` | | KILLED：`connect_probes_…` |
| 自訂：notice 不檢查 `data` | | KILLED：`each_rmcp_error_arm_maps_to_its_kind` |
| 自訂：notice 不檢查 code | | KILLED：同上 |
| 自訂：狀態碼 regex 壞掉 | `^HTTPS \d{3}` | KILLED：`server_authored_text_…` |
| 自訂：`ServerStatus` 狀態碼寫死 500 | | KILLED：`each_rmcp_error_arm_maps_to_its_kind` |
| 自訂：不用 `transport_config` | 改傳 reinit 關掉的設定 | KILLED：`mcp_session_recovery` 六支 |
| 自訂：401 challenge 不扣 | 拿掉 `AuthRequired` 的 withheld arm | KILLED：3 支 |
| 自訂：`Unauthorized` summary 換成 Unreachable 的 | | KILLED：`every_kind_has_its_own_static_summary` |
| 自訂：`is_timeout` 與 `is_connect` 對調 | | **SURVIVED**（`mcp_client` 26 passed）。預期中：這個順序本來就標明「沒有測試釘住」（找不到離線可重現的 reqwest 連線逾時） |

還原後 `src/mcp_client.rs`、`src/logging.rs` 內容與變異前相同（`reinit_on_expired_session(true)`、`timeout(self.tool_call_timeout, …)` 各恰一處；之後的全套 gate 是在還原後的檔案上跑的）。

**偏離與留下的事。**

- 仍用 rmcp 預設的 reqwest client：wedge 已由 rmcp 自己的取消機制關掉，不需要自建 client；所以 `HTTP_PROXY` 沒有 `NO_PROXY` 時汙點測試會失敗的依賴仍在（journal 說「T02 改用自建 client 時一併評估」——沒有自建，未處理）。
- 401 沒有 `WWW-Authenticate` 時是 `Unclassified`（rmcp 3.12 不把它當 auth 錯誤）。
- SSE 模式下 rmcp 合成的兩個 `-32603` notice 只由單元測試（rmcp 的錯誤值）覆蓋，沒有從真的 transport 驅動出來。
- `ClientLifecycleMode::Auto` 新協定（2026-07-28）那條路沒有驗證過：手邊沒有這種 server。
- eval CLI 不初始化 tracing，log filter 只影響 `src/main.rs`。
- `rmcp=off` 比測試能證明的更嚴：`rmcp::transport=off` 在測試驅動的模式下也過，但 `rmcp::service` 的 ERROR 讀碼上會印 URL、測試驅動不到，所以不採用。

### T02 第二輪

2026-12-07，回應獨立 reviewer 的 C1、I1、I2 與 minor。基底仍是 `010c1ac`，第一輪的變更未 commit、在其上繼續。

**C1：server 文字進了本 crate 的 log 行。** `log_detail_of` 改成允許清單（`ServiceError` 與 `StreamableHttpError` 各一層）：逐一讀過 rmcp 3.12.1 原始碼、確定不帶 server 文字的變體才記錯誤鏈；`UnexpectedContentType` 新增為 withheld；預設 arm 是固定描述（"… not audited as free of server text (text withheld)"），數字保留。`McpError`（JSON-RPC message／data）照記，經遮蔽、跳脫、限長。

- RED：`no_rmcp_error_value_puts_server_text_into_the_log_detail` 對第一輪程式失敗（detail 含 `Unexpected content type: Some("text/html; p=SRVMARK…")`）；`a_hostile_content_type_leaks_nothing`（真的 transport，`Content-Type` 帶路徑與 token 識別字串）對第一輪程式失敗（"a non-rmcp log line leaks a marker … Unexpected content type …"）。
- 單元測試涵蓋每個建構得出來的值：真的被拒 reqwest 錯誤、panic 產生的 `JoinError`、serde unknown-variant 錯誤、非 HTTP transport（`SinkStreamTransport`）的錯誤、`Cancelled { reason }`，每個 server 控制的欄位都放識別字串；withheld 的九個先斷言 rmcp 自己的 `error_chain` 確實含識別字串。`Auth`（rmcp 的 `auth` feature）本 crate 沒開，建構不出來。

**I1：卡住的 SSE 串流靠 server 回答取消。** 加了 client 端的保底：自建 reqwest client（`mcp_client::http_client`）：`connect_timeout` = 呼叫時限、`read_timeout` = 呼叫時限 + 5 秒、沒有整體 `timeout`，保留 rmcp 的 `pool_max_idle_per_host(0)` 與同源 307/308 redirect policy。

讀碼結論（reqwest 0.13.4、rmcp 3.12.1）：
- `read_timeout` 涵蓋到回應 header 的等待（`PendingRequest::poll` 一個計時，含 connect），之後每次讀 body 各自計時、讀到就重來；**只在 body 被 poll 時觸發**。
- standalone GET 串流：被 read timeout 切斷 → `SseAutoReconnectStream` 立刻重連（錯誤時不等 `retry`），呼叫端看不到錯誤。server 每 15 秒的 keep-alive 讓它不被切（預設 read timeout 65 秒）。
- **不同意 reviewer 的前提之一（有證據）**：read timeout 關不了逾時後的 SSE **請求**串流。legacy 協定下 rmcp 對被取消的請求停止讀它的串流（`run_response_stream` ~994），但留著直到取消 POST 結束；沒人 poll body，計時器不會跑。probe（自建 client、server 不回答任何通知、18 支呼叫）：`Hang` 的 POST 2 秒內全部關閉，只剩一個取消 POST；兩種 SSE 模式每約 5 秒放掉一條，78 秒時 18 → 4；恢復後的呼叫約 3 ms 成功。所以照 brief「方法不對就拿證據釘住實際行為」：`stalled_sse_streams_wait_for_their_cancellation_and_drain_when_the_server_recovers` 釘住 rmcp 的行為（6 秒後 4–6 條開著；恢復後下一次呼叫成功，5 + 5 秒內全部關掉，6 個取消）。自建 client 保留，因為它確實收尾了握手、`tools/list`、connect 與 standalone 串流。
- 一個副作用（watchdog 觀察到）：拿掉呼叫時限時，header 前就卡住的呼叫仍會在 read timeout 失敗（`stalled_posts_…` 在 watchdog 下沒有失敗）。

測試（RED 都是對 rmcp 預設 client 跑的）：
| 要求 | 測試 | RED |
|---|---|---|
| (1) 恢復後 handle 可用；(2) 每條卡住的連線在界內關閉、> 16 支 | `stalled_posts_are_closed_by_the_client_even_when_the_server_stalls_cancellations`（`Hang`，18 支，1 秒內 `hung_open` 歸零、最多留一條取消 POST）、`stalled_sse_streams_…`（SSE，見上） | 兩支在預設 client 下也過：它們釘的是 rmcp 的行為，不是 read timeout |
| (3) 有 keep-alive 的呼叫不被切；沒有時 | `a_slow_sse_call_is_not_cut_by_the_read_timeout_with_or_without_keep_alives`（時限 2 秒、1.5 秒的 SSE 呼叫，有／無 keep-alive 都成功：read timeout 比呼叫時限長，對請求串流永遠先由呼叫時限結束）；standalone 串流：`a_standalone_stream_with_keep_alives_is_kept_and_a_silent_one_is_reopened`（keep-alive 時 1 個 GET；沉默時每個 read timeout 重開一次，≥ 3） | standalone：預設 client 下沉默串流 GET = 1；slow SSE：變異 `read_timeout(call / 2)` 下失敗 |
| (4) 握手、`tools/list` 對掛住的 server 會結束 | `a_handshake_the_server_never_answers_ends_at_the_read_timeout`、`tools_list_the_server_never_answers_ends_at_the_read_timeout`（都在 [5.2, 7.3) 秒） | 預設 client 下兩支都掛到 30 秒 `TEST_GUARD` |
| connect | `a_connect_that_never_completes_ends_at_the_connect_timeout`、`mcp_client::tests::a_reqwest_connect_timeout_is_timeout` | 預設 client：7.85 秒才結束（OS 的 connect 逾時）；第一輪標成「沒有測試釘住」的 is_timeout／is_connect 順序現在被釘住 |

M1、M2 寫進 `mcp-client.md`（Session 恢復、卡住的呼叫）並有測試：`a_slow_call_on_the_old_session_fails_as_session_lost_when_another_call_re_establishes_it`（M1：8 秒的慢呼叫在 [5, 8) 秒 `SessionLost`，另一支 ≥ 5 秒後成功）；M2 由 `stalled_sse_streams_…` 釘住。四處說法已改：`mcp-client.md`「卡住的呼叫」、`mcp_error_taint` 的 `STALLED_REQUEST_GRACE`／`one_hung_call_…` doc（"cancellation is immediate"）、`mcp_client.rs` 的 `call_tool_text` 註解、CHANGELOG 的 wedge 條目。

**I2：在途重啟靠一個沒被 transport 測試驅動的手打字串。** 假 server 補上真的 server 會做的事（讀 `~/datacenter-mcp` 依賴的 rmcp 0.17 原始碼）：每條 SSE 串流先送 priming event（`data:`／`id: 0`／`retry`）；GET 不帶 session → 400，未知 session → 404 "Not Found: Session not found"。新模式 `HangAfterPriming { retry_ms }`；`HangSse` 改名 `HangAfterSseHeaders`（它是 rmcp 無法續傳、真的 server 不會送的形狀）。

- notice #1 "Session expired (HTTP 404)"：`a_restart_during_a_call_fails_that_call_and_the_next_call_succeeds` 的 `HangAfterPriming` 列 → `SessionLost`，斷言 server 收到續傳的 GET。
- notice #2 "…re-initialized before the response arrived"：`a_call_streaming_when_another_call_re_establishes_the_session_fails_as_session_lost`。
- 兩支都斷言 model 文字不含 `http`、`session expired`、`re-initialized`、`rmcp`、`streamable`，且下一次呼叫恢復。RED：`is_rmcp_session_notice` 強制 false 時兩支都得到 `Protocol { code: -32603 }`。
- 說法已改：`mcp-client.md` 的「以 rmcp 自己的錯誤值」（測試值是自己建的，notice 文字是抄進測試的）、表格「SSE 串流已開 → Unreachable」拆成三列、`test_support` 的 HangSse 命名。

**Minor。** `transport_config` 的 doc 列出實際預設（16、控制請求一次一個 ≤ 5 秒、恢復 ≤ 5 秒、SSE 退避，原始碼行號）；`Unauthorized` 的句子改成「再叫一次沒用、資料目前拿不到、不要估」，golden 測試同步，`agent::tools` 的計數未動；`mcp-client.md` 不保證的事加上 `main.rs` 呼叫 `default_log_directives` 沒有測試。

**真的 server，loopback（第二輪）。** example 延伸成「server 在途時重啟」。偏離 brief：server 的 `DATACENTER_API_BASE` 改指向 example 內的 loopback listener（平常立刻關連線，等同第一輪的 `:9`；第二步時不回答，讓呼叫停在 server 裡），因為 `:9` 無法讓呼叫停在途中。

```text
server pid 15355 listening on 127.0.0.1:58629
before restart: tools/list -> 6 tools [...]
before restart: tools/call bill_revenue -> answered by the server with a JSON-RPC error (kind Protocol { code: -32603 }: ...)
server pid 15355 killed (signal: 9 (SIGKILL)); port closed
server pid 15356 listening on 127.0.0.1:58629
after restart, same client: tools/list -> 6 tools [...]
after restart, same client: tools/call bill_revenue -> answered by the server with a JSON-RPC error (...)
OK: the same McpClient kept working across a server restart
in flight: the server is holding a tools/call (its upstream does not answer)
server pid 15356 killed (signal: 9 (SIGKILL)); port closed
server pid 15357 listening on 127.0.0.1:58629
in flight: the call cut by the restart failed as SessionLost after 3.0s
after the in-flight restart, same client: tools/list -> 6 tools [...]
after the in-flight restart, same client: tools/call bill_revenue -> answered by the server with a JSON-RPC error (...)
OK: the same McpClient recovered after a restart with a call in flight
exit 0
```

結束後沒有 datacenter-mcp 程序。3.0 秒 = server priming event 的 `retry: 3000`，與 `HangAfterPriming` 列的分類一致。

**Gates（第二輪）。**

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --offline --all-targets --all-features -- -D warnings` | exit 0 |
| `cargo test --offline` | exit 0。lib 403 passed；其他 test target 同第一輪；doctest 24 passed / 1 ignored |
| `cargo test --offline --doc mcp_client` | 24 passed |
| `cargo test --offline --lib mcp_error_taint` | 34 passed |
| `cargo test --offline --lib mcp_session_recovery` | 8 passed |
| eval `--pipeline-only` | `passed=3, failed=0` |
| eval `--response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh` | PASS（92 檔） |

**穩定性（第二輪）。** lib 執行檔 12 次、6 並行：12/12 exit 0，每次 403 passed（33 秒）。`mcp_error_taint` + `mcp_session_recovery` 20 次、6 並行：20/20 exit 0，每次 42 passed（62 秒）。拿掉每次呼叫的時限：`cargo test --offline --lib` 自己結束，33 秒、exit 101、6 支失敗（`a_hung_upstream_times_out_…`、`a_hung_upstream_fails_a_six_tool_stage_…`、`one_hung_call_…`、`more_hung_calls_…`、`stalled_sse_streams_…`、`the_default_log_filter_…`），watchdog 沒有觸發。

**變異（第二輪；同一套 runner：套用、`touch`、確認重新編譯、跑 filter、還原、`touch`）。**

| 變異 | filter | 結果 / 抓到的測試 |
|---|---|---|
| C1：`UnexpectedContentType` 進允許清單 | `mcp_` | KILLED：`no_rmcp_error_value_…`、`a_hostile_content_type_leaks_nothing`、`the_default_log_filter_…` |
| 同上，只跑 transport 測試 | `mcp_error_taint` | KILLED：`a_hostile_content_type_leaks_nothing`、`the_default_log_filter_…` |
| C1：`ServiceError` 預設 arm 改回錯誤鏈 | `mcp_` | KILLED：`no_rmcp_error_value_…` |
| C1：transport 預設 arm 改回錯誤鏈 | `mcp_` | KILLED：`no_rmcp_error_value_…` |
| C1：非 HTTP transport 改回 `Display` | `mcp_` | KILLED：`no_rmcp_error_value_…` |
| I1：拿掉 `read_timeout` | `mcp_` | KILLED：握手、`tools_list`、standalone 串流三支 |
| I1：拿掉 `connect_timeout` | `mcp_` | KILLED：`a_connect_that_never_completes_…` |
| I1：加整體 `timeout(call + 5 s)` | `mcp_` | KILLED：`a_standalone_stream_with_keep_alives_…` |
| I1：`read_timeout(call / 2)` | `mcp_` | KILLED：12 支（含 `a_slow_sse_call_…`） |
| I1：改回 rmcp 預設 client | `mcp_` | KILLED：connect、握手、`tools_list`、standalone 四支 |
| I1：拿掉 `pool_max_idle_per_host(0)` | `mcp_` | **SURVIVED**（74 passed）。沒有測試釘住；已寫進 `mcp-client.md` |
| I1：拿掉 redirect policy | `mcp_` | **SURVIVED**（74 passed）。同上；假 server 不發 redirect |
| I2：`is_rmcp_session_notice` 永遠 false | `mcp_session_recovery`（只有 transport 測試） | KILLED：`a_restart_during_a_call_…`、`a_call_streaming_when_another_call_…` |
| I2：notice #1 字串改一字 | `mcp_session_recovery` | KILLED：`a_restart_during_a_call_…` |
| I2：notice #2 字串改一字 | `mcp_session_recovery` | KILLED：`a_call_streaming_when_another_call_…` |
| Minor：`Unauthorized` 改回 `retry_same` | `mcp_` | KILLED：`the_model_text_of_every_kind_is_exactly_the_golden_sentence` |
| `is_timeout`／`is_connect` 對調（第一輪 SURVIVED） | `mcp_client` | KILLED：`a_reqwest_connect_timeout_is_timeout` |
| T02-M1 重跑 | `mcp_` | KILLED：10 支（`mcp_session_recovery` 八支、`a_lost_session_leaks_nothing`、`the_default_log_filter_…`） |
| T02-M2 重跑 | `mcp_` | KILLED：`one_hung_call_…`、`more_hung_calls_…`、`stalled_posts_…`、`stalled_sse_streams_…` |

還原後沒有殘留備份檔；之後的 gates 與穩定性是在還原後的檔案上跑的。

**偏離與留下的事（第二輪）。**

- read timeout 收不了逾時後的 SSE 請求串流（見 I1）；改為釘住 rmcp 的行為。沒有採用的做法：調低 rmcp 的 `control_request_timeout`（5 秒）可以讓串流放得更快，但正常但慢的取消也會被提早放棄。
- connect 逾時的兩支測試靠 macOS 上塞滿 backlog 的 listener 讓 connect 不回應，換平台可能要換做法。
- loopback example 的上游是 example 內的 listener，不是 brief 寫的 `:9`（理由見上）。
- `pool_max_idle_per_host(0)` 與 redirect policy 沒有測試釘住。
- 第一輪「仍用 rmcp 預設的 reqwest client」那條作廢。`HTTP_PROXY` 的依賴仍在：自建 client 照 reqwest 預設讀 proxy 環境變數。

### T02 第三輪

2026-12-07，回應第二位獨立 reviewer 的 N1、N2、N3 與小修正。基底仍是 `010c1ac`，前兩輪的變更未 commit、在其上繼續。第二輪的說法凡與本節衝突（握手與 `tools/list` 由 read timeout 收尾、redirect policy 沒有測試釘住、connect 測試靠 macOS 的 `listen(1)`），以本節為準。

**N3：對真的 server，握手與 `tools/list` 沒有界限。** reviewer 的前提成立：rmcp 0.17 在每條 POST 請求串流上送 priming event 與 15 秒一次的 keep-alive，read timeout 因此不會觸發。照編排者的決定加上整段的時限，值就是 `[mcp].tool_call_timeout_ms`（沒有新 key；`config.rs` 欄位 doc 與 `config/config.toml` 註解都寫明它也管握手與 `tools/list`）：

- `connect_http`：`tokio::time::timeout(呼叫時限, serve_with_lifecycle(…))`，逾時錯誤 `MCP initialize handshake with <url> did not finish within <ms> ms`（握手錯誤原本就帶 URL，operator 端）。
- `list_openrouter_tools`：`tokio::time::timeout(呼叫時限, list_all_tools())`（所有分頁），逾時錯誤是固定字句 `listing tools from the MCP server did not finish within <ms> ms`，仍是 `anyhow::Result`。
- 機制的選擇（讀 rmcp 3.12.1 原始碼）：`PeerRequestOptions::timeout` 是 per-request 的時限，逾時時 rmcp 自己送取消，但 `list_tools`／`list_all_tools` 不接受 options，改用 `send_request_with_option` 會繞過分頁與快取；`list_tools` 走 `send_request_cancel_on_drop`，丟掉 future 時 `AbandonedRequestGuard` 同樣送 `notifications/cancelled`。兩者對被放棄請求的處理相同，所以用 `tokio::time::timeout`。握手沒有 per-request 時限可用，`serve_client_with_ct` 的取消與丟掉 future 走同一條路。
- 被放棄的請求（原始碼 + probe）：
  - `tools/list`：送出一次取消；假 server 立刻回答取消時連線在 5 秒寬限內關掉（測試斷言 `cancellations == 1`、`hung_open → 0`）。server 不回答取消時與被放棄的 `tools/call` 相同（每 ≤ 5 秒放掉一條）。
  - 握手：丟掉 transport 會取消 worker 的 token，但 worker 的 startup 階段（`streamable_http_client.rs` ~1266–1290）等 `initialize` 回應時不看 token（**第四輪更正**：機制寫錯了。startup 階段等的是 `server/discover`；這裡的 `initialize` 是 discover 被拒後 main loop fallback 分支送的，見 T02 第四輪 I2）。probe：時限 1 秒／3 秒，沉默的 server 在 6.0／8.0 秒（read timeout）才關掉連線；送 keep-alive 的 server 25 秒後仍開著（`hung_open = 1`）。測試照實釘住。兩個呼叫端（`main.rs`、eval CLI）握手失敗就結束行程，所以實際上不會累積。
- **小修正：沉默的 `server/discover` 不會退回 `initialize`。** reviewer 的觀察對。probe（`t2/probe-discover.txt`，假 server 不回答 discover、`initialize` 正常）：時限 0.5 秒／6 秒／12 秒時，握手分別在 0.50／6.00／12.00 秒以握手時限失敗，三者都是 `discovers=1, initializes=0`。即使過了 rmcp 的 10 秒 discover 探測時限也沒有送出 `initialize`：worker 的 startup 階段只等第一個請求的回應、不收別的訊息。沒有握手時限時它要等 discover 那個 POST 被 read timeout 切斷（reviewer 量到的 11.0 秒 "Transport channel closed"）。`lifecycle()` 註解與 `mcp-client.md` 已改，並由 `a_server_discover_never_answered_ends_the_handshake_at_the_call_timeout_without_fallback` 釘住（1 秒與 10.5 秒兩種時限）。
- 測試（真的 transport；假 server 的兩種停法：完全沉默，以及 priming event 加每 200 ms 一個 keep-alive）：
  - `a_handshake_the_server_never_answers_ends_at_the_call_timeout`：都在 `[時限 − 50 ms, 時限 + 1.5 s)` 內結束，時限 1 秒。
  - `tools_list_the_server_never_answers_ends_at_the_call_timeout`：同一時間界；錯誤是那句固定字句、不含識別字串與 `http`；一次取消；連線關掉；之後同一個 handle `tools/call` 成功、再列一次成功。
  - `a_connect_that_never_completes_ends_at_the_call_timeout`。
  - 原本兩支「沉默 server」的測試併入上面兩支：沉默時也是呼叫時限先到（它永遠比 read timeout 短 5 秒）。
- RED：新的兩支在加時限前都失敗。沉默的情形 6.0 秒才結束："None: ended at the call timeout (1s), not the read timeout (6s): 6.009452375s"（握手）、"…6.003411125s"（`tools/list`）；送 keep-alive 的情形見下面兩個 mutation，會一直掛到 30 秒的 `TEST_GUARD`。
- 改過的說法：`http_client` 註解（read timeout 現在是做什麼的：沉默的 standalone 串流會被切斷重開；呼叫端已放棄、server 卻一個 byte 都不送的連線）、`mcp-client.md` 連線設定、CHANGELOG 的 `tool_call_timeout_ms` 與 "Time bounds" 兩條、`refactor-plan.md` 的 T02 那句。

**N2：redirect policy 沒有測試釘住。** 假 server 加上 `FakeMcpMode::Redirect { status, target }`：目標可以是同源的 `/<path>/moved`、跨源（同一個 server 換另一個 loopback host 名稱，`127.0.0.1` ↔ `localhost`），或端點本身（無限迴圈）。打到 `/moved` 的請求會被記錄（method、`Mcp-Session-Id`、body）。

- `a_cross_origin_redirect_is_not_followed_and_leaks_nothing`：`307`、`308`，兩種 URL 形狀；另一個 origin 收到 0 個請求，呼叫以 `Unclassified` 失敗，`tool_level` 的完整洩漏檢查通過。
- `a_redirect_that_drops_the_body_is_not_followed`：同源的 `301`、`302`、`303`，目標收到 0 個請求，呼叫以 `Unclassified` 失敗。
- `a_same_origin_redirect_that_keeps_the_body_is_followed`：同源的 `307`、`308`，目標收到恰好一個 POST，帶 `Mcp-Session-Id` 與 `tools/call bill_revenue` 的 body，呼叫成功。
- `a_same_origin_redirect_loop_ends_after_ten_redirects_and_leaks_nothing`：以 `Unclassified` 結束，每次呼叫 server 收到 11 個請求。
- RED 就是下面的 mutation：拿掉 policy 後，跨源與 `301`–`303` 兩支都失敗。`mcp-client.md` 裡「redirect policy 沒有測試釘住」的說法已刪；`pool_max_idle_per_host(0)` 仍沒有測試釘住，照實寫明。

**N1：connect 逾時測試靠 macOS 的 backlog 行為。** 新的 `test_support::ConnectBlackHole`：

- 以 backlog 1 listen、永遠不 accept，一直開新連線並持有，直到有一個 connect 在 300 ms 內沒有完成；
- 最多持有 64 個連線，超過或遇到 connect 被拒都會帶清楚的訊息 panic，不會默默通過，也沒有用 `cfg` 把測試拿掉；
- 兩支 connect 測試都改用它。
- RED：mutation「一個都不塞」讓 `a_reqwest_connect_timeout_is_timeout` 失敗。
- **沒有在 Linux 上跑過**：手邊沒有不用網路、Docker 或 VM 就能跑 Linux 的方法。第一次 CI（`ubuntu-latest`）才是驗證。依讀到的 Linux 行為（accept queue 收 backlog + 1 個；滿了之後在 `tcp_abort_on_overflow=0` 時丟掉 SYN），這個 helper 在 Linux 上應該持有 2 個連線後找到會卡住的 connect——這是推論，不是量測。

**小修正：**
- `卡住的呼叫` 的 4–6 與斷言不一致：probe（8 次並行）量到放掉的時間點是呼叫返回後 5013–5015 ms、10019–10021 ms、15025–15027 ms，也就是每個 5 秒的控制請求時限放掉一條。斷言改成在 7.5 秒（兩次放掉的正中間）恰好 5 條開著，兩邊各有 2.5 秒餘裕。原本在 6 秒取樣，離第一次放掉只有約 1 秒，餘裕確實太小。文件同步。
- 「這六支全失敗」改成：模組的八支，加上另外兩支，共 10 支（`mcp-client.md`、`refactor-plan.md`；`refactor-plan.md` 也補上兩支新測試名）。
- CHANGELOG 的 transitive crates 改成從 `git diff HEAD -- Cargo.lock` 逐一列出：新 crate 7 個、與既有版本並存的第二個版本 7 個、原地升級 11 個。
- `src/logging.rs`：只有帶 URL 的 reqwest 錯誤（送出、redirect、builder）才以 ` for url (…)` 結尾，body／decode 錯誤不帶 URL（reqwest 0.13.4 `error.rs`）。`mcp-client.md` 同步。

**Mutation（第三輪；同一套 runner，filter 都是 `mcp_`，跑完沒有殘留備份檔）。**

| 變異 | 結果 / 抓到的測試 |
|---|---|
| N3：拿掉握手時限 | KILLED：`a_handshake_the_server_never_answers_…`、`a_server_discover_never_answered_…`（21 秒跑完，沒有卡住） |
| N3：拿掉 `tools/list` 時限 | KILLED：`tools_list_the_server_never_answers_…` |
| N2：拿掉 `.redirect(…)` 那一行 | KILLED：`a_cross_origin_redirect_…`、`a_redirect_that_drops_the_body_…` |
| N2：`if false { attempt.stop() }` | KILLED：同上兩支 |
| N2：只拿掉同源檢查 | KILLED：`a_cross_origin_redirect_…` |
| N2：只拿掉狀態碼檢查 | KILLED：`a_redirect_that_drops_the_body_…` |
| N2：拿掉 10 次上限 | KILLED：`a_same_origin_redirect_loop_…` |
| N1：`ConnectBlackHole` 一個都不塞 | KILLED：`a_reqwest_connect_timeout_is_timeout` |
| 重跑：拿掉 read timeout | KILLED：`a_handshake_…`（被放棄的沉默 `initialize` 不再在 read timeout 關掉）、standalone 串流那支 |
| 重跑：拿掉 connect timeout | **SURVIVED**：它能結束的等待，呼叫時限與 read timeout 也都會結束；已寫進 `mcp-client.md` |
| 重跑：加整體 timeout | KILLED：standalone 串流那支 |
| 重跑：改回 rmcp 預設 client | KILLED：`a_handshake_…`、standalone 串流那支 |
| 重跑：拿掉 `pool_max_idle_per_host(0)` | SURVIVED（照實寫明） |
| 重跑：`is_timeout`／`is_connect` 對調 | KILLED：`a_reqwest_connect_timeout_is_timeout` |
| 重跑：T02-M1 | KILLED：10 支 |
| 重跑：T02-M2 | KILLED：4 支 |

**Gates（第三輪）。**

| 指令 | 結果 |
|---|---|
| fmt `--check` | exit 0 |
| clippy `--all-targets --all-features -D warnings` | exit 0 |
| `cargo test --offline` | exit 0：lib 408；其他 test target 與 doctest（24 + 1 ignored）同前 |
| `--doc mcp_client` | 24 passed |
| `--lib mcp_error_taint` | 39 passed |
| `--lib mcp_session_recovery` | 8 passed |
| eval `--pipeline-only` | `passed=3, failed=0` |
| eval replay-smoke | `passed=2, failed=0` |
| `check-doc-links.sh` | PASS（92 檔） |

**穩定性（第三輪）。**
- lib 執行檔 10 次、6 個並行：10/10 exit 0，每次 408 passed，共 33 秒。
- `mcp_error_taint` + `mcp_session_recovery` 20 次、6 個並行：20/20 exit 0，每次 47 passed，共 64 秒。
- 拿掉每次呼叫的時限：套件自己結束，37 秒、exit 101，6 支失敗（與第二輪同一組），watchdog 沒有觸發。

**真的 server，loopback（第三輪重跑）。** exit 0，行為與第二輪相同：重啟後同一個 client 列出 6 支工具並完成呼叫；在途呼叫在 3.0 秒以 `SessionLost` 失敗，下一次就恢復；結束後沒有殘留的 datacenter-mcp 程序。

**第三輪補充（3b）：拿掉 connect timeout。** 編排者決定：拿掉 `http_client` 的 `.connect_timeout(call)`。拿掉之前先確認兩件事，兩件都成立。

- reqwest 0.13.4（lock 裡的版本）`src/async_impl/client.rs`：
  - 2661–2665：`execute_request`（`send()` 走這裡）建立 `read_timeout_fut = self.inner.read_timeout.map(tokio::time::sleep)`。它是 `tokio::time::sleep`，所以從建立的那一刻，也就是 `send()`，開始計時。
  - 3082–3088：`PendingRequest::poll` 先檢查這個計時器，再 poll hyper 的 in-flight future，而連線是在那個 future 裡建立的。所以等 header 的計時涵蓋 connect。
  - 這個逾時產生的錯誤是 `error::request(TimedOut)`：`is_timeout()` 為真、`is_connect()` 為假，分類成 `Timeout`。
- Probe（`t2/probe-reconnect.txt`）：standalone GET 串流的背景重連卡在一個永遠不完成的 connect。做法：假 server 在 standalone 串流開著、送 keep-alive 時停機，同一個 port 立刻換成 `ConnectBlackHole`；以 rmcp 的 DEBUG 行 "retry sse stream error … 127.0.0.1:<port>" 計時，從 black hole 開好起算。
  - 沒有 connect timeout、read timeout 5.3 秒（呼叫時限 300 ms）：重連在 7.95 秒、16.26 秒、25.57 秒以錯誤結束。也就是 server 的 `retry` 約 2.6 秒，加上 5.3 秒的 read timeout，之後每次約 3 秒退避加 5.3 秒。
  - 對照：read timeout 推到 +1 小時，看 OS 自己的行為：10.54 秒、21.38 秒，也就是 macOS 自己約 7.9 秒放棄（第二輪用 rmcp 預設 client 量到的 7.85 秒是同一個現象）。
  - 結論：read timeout 確實結束卡住的重連，不必等 OS。在 Linux 上 OS 的 connect 逾時預設約 127 秒（`tcp_syn_retries=6`），read timeout 在那裡的作用更大（推論，沒有在 Linux 上量）。
  - 這個 probe 沒有留成測試：兩種情形只差約 2.6 秒，而且 OS 那一側依平台而異。
- 留下的東西：
  - `ConnectBlackHole` 留著。`a_connect_that_never_completes_ends_at_the_call_timeout` 仍成立，現在由握手時限結束。
  - `mcp_client::tests::a_reqwest_connect_timeout_is_timeout` 仍自己建 reqwest client（設了 300 ms 的 `connect_timeout`），仍斷言錯誤同時 `is_connect` 與 `is_timeout`。
  - 「unpinned」那句說明已刪。
  - 註解與文件已改：`http_client` 的註解（加上 reqwest 行號，以及為什麼沒有 connect timeout）、`mcp-client.md`、`config.rs`、CHANGELOG。`config.toml` 與 `refactor-plan.md` 沒有提到 connect timeout。
- 重跑：fmt、clippy（`--all-targets --all-features -D warnings`）皆 exit 0。`cargo test --offline` exit 0：lib 408、doctest 24（1 ignored），其他 target 同前。兩個 eval 為 3/0、2/0，doc links PASS。`mcp_error_taint` + `mcp_session_recovery` 20 次、6 個並行：20/20 exit 0，每次 47 passed，共 65 秒。
- 重跑的 mutation：
  - 拿掉 read timeout：KILLED（`a_handshake_…`：被放棄的沉默 `initialize` 不再在 read timeout 關掉；standalone 串流那支）。
  - `is_timeout`／`is_connect` 對調：KILLED（`a_reqwest_connect_timeout_is_timeout`）。
  - 拿掉握手時限：KILLED（`a_connect_that_never_completes_…`、`a_handshake_…`、`a_server_discover_never_answered_…`）。

### T02 第四輪

第三位獨立 reviewer 指出兩句錯誤陳述（I1、I2）與幾項小問題。逐點對照 rmcp 3.12.1 原始碼（`~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/rmcp-3.12.1/src/transport/`）確認後修正；reviewer 每一點都對。

- I1（`connect_http` 握手時限的註解寫錯）：確認。`worker.rs` 229 `tokio::spawn` 了 worker，262 把 `JoinHandle` 存進 `WorkerTransport`，264 是 `_drop_guard`；這個型別沒有會 abort task 的 `Drop`（`close`（402–410）才會等 task 結束）。丟掉 transport 只取消 token，task 照跑。改寫：註解只說真的事，機制與行號**只寫在那一處**；`mcp-client.md`、`mcp_error_taint` 兩支測試的說明、`lifecycle()` 的說明都改成指向它。
- I2（被放棄的 `initialize` 走哪條路寫錯）：確認。`streamable_http_client.rs`：
  - 1245–1249：`run` 收到第一個請求；`Auto` 模式下它是 `server/discover`（`is_legacy_startup` 為 false）。1267–1290：startup 階段 inline 等它的回應，不看 token。discover 沒回答時是這條路，原來的寫法對。
  - discover 被拒、`initialize` 沒回答時：fallback `initialize` 在 main loop 的 `Event::StartPost` 處理裡送出並 inline 等待（1647–1718，`is_fallback_initialize`）。那段 await 期間 `tokio::select!` 不會再被 poll，它的 `transport_task_ct.cancelled()` arm（1529）也就不會被 poll。
  - 假 server 拒絕 discover，所以 `a_handshake_the_server_never_answers_…` 走的是第二種（計數 `discovers=1 initializes=1`）。
  - 兩種情形都寫進 `connect_http` 的註解；`mcp_error_taint` 1088 附近、`mcp-client.md` 握手段、第三輪證據（上面那一行加了「第四輪更正」）都已修正。
- m4（只記錄、不修）：原始碼確認。fallback 分支收到回答後，先在 1710–1717 設好 `session_cleanup_info`，再 `context.send_to_handler(initialize_response).await?`（1718）。handler 已不在時，`send_to_handler`（`worker.rs` 323–331）回 `HandlerTerminated`，`?` 直接從 `run` 返回，跳過 1987–2005 的 session `DELETE`。已寫進 `mcp-client.md` 的「已知限制」與 `connect_http` 的註解，給之後做背景重試的工作看。沒有測試。
- m1（時限窗口太寬）：先量。暫時印出 `elapsed − call`，兩個 MCP module 跑 20 次、6 個並行，原始資料在 `/private/tmp/claude-502/s/018652824837/scratchpad/t2/m1-dist-before.txt`。所有用到 `assert_ends_at_the_call_timeout` 的地方，都在時限後 0–6 ms 結束：
  - 握手與 `tools/list` 的沉默和 keep-alive 兩種：各 40 次，0–6 ms；
  - connect：20 次，0–3 ms；
  - discover 1 秒與 10.5 秒：各 20 次，1–2 ms。

  窗口從 `[call − 50 ms, call + 1.5 s)` 收緊到 `[call − 50 ms, call + 300 ms)`，仍有 50 倍的餘裕。這樣在 1 秒時限下，時限加倍（+1 s）或晚 1 秒都超出窗口。
- m6（black hole 測試在 connect 完成時也會過）：確認。`ConnectBlackHole` 加了 `completed_connects()`：收下 listener 佇列裡的全部連線，回傳不是 hole 自己持有的那些 peer 位址。
  - 測試在握手放棄後等到 read timeout + 500 ms。被放棄的 discover POST 那時一定已經結束，因為 read timeout 從 `send()` 起算、涵蓋 connect，見第三輪 3b。之後斷言佇列裡沒有別的連線。
  - 這是從 listener 端檢查，所以與平台無關。測試名稱不變，因為它現在真的證明 connect 沒完成。
  - RED：把 hole 換成 backlog 128、不 accept 的普通 listener，失敗訊息是 "the client's connect completed … [127.0.0.1:57222]"。
  - 代價：這支測試從約 1 秒變成約 6.9 秒。
- m2：CHANGELOG 不再說「每一個請求」，改成列出哪些受呼叫時限約束，並說 shutdown 是 rmcp 的 5 秒 session `DELETE` 時限（`streamable_http_client.rs` 43 `SESSION_CLEANUP_TIMEOUT`，1997–2005）。
  - `mcp-client.md` 加了 `shutdown` 一條，`config.rs` 欄位說明、`http_client` 註解同改。
  - 走的路：`RunningService::cancel`（`service.rs` 1236–1240）→ `close` → `WorkerTransport::close` 等 task → worker 離開 main loop 後送 `DELETE`。
  - reviewer 量到的 5.0 秒與 7.0 秒照錄、註明本輪沒重量。7.0 秒多出的 2 秒沒有查明來源。
- m3：`config/config.toml`、`config.rs` 欄位說明、`mcp-client.md` 各加一句：健康但慢的握手、或分頁很多而總時間超過時限的健康 `tools/list`，一樣會被切掉。
- m5：`CHANGELOG.md` 那一行已折行（100 字元內）。
- 重跑：
  - fmt、clippy（`--all-targets --all-features -D warnings`）皆 exit 0。
  - `cargo test --offline` exit 0：lib 408、doctest 24（1 ignored），其他 target 同前。
  - 兩個 eval 為 3/0、2/0，doc links PASS（92 檔）。
  - `mcp_error_taint` + `mcp_session_recovery` 20 次、6 個並行（收緊後的窗口）：20/20 exit 0，每次 47 passed，共 68 秒。
- Mutation（`/private/tmp/claude-502/s/018652824837/scratchpad/t2/mut4.txt`）全部 KILLED：
  - 拿掉握手時限、時限 ×2、時限 +1 s：各自 KILLED，失敗的都是 `a_connect_that_never_completes_…`、`a_handshake_…`、`a_server_discover_never_answered_…` 三支；
  - 拿掉 `tools/list` 時限、×2、+1 s：各自 KILLED（`tools_list_the_server_never_answers_…`）；
  - black hole 換成普通 listener：KILLED（`a_connect_that_never_completes_…`、`a_reqwest_connect_timeout_is_timeout`）。
- 仍然只在 macOS 上跑過。

### T02 第五輪

第四位 reviewer 沒有 Critical／Important，剩四個小項：

- 措辭（`connect_http` 註解、`mcp-client.md` 握手段）：「放棄不會結束在途的請求」說得太寬，已限縮。
  - 只有 worker inline 等待的兩個握手請求不會結束：startup 階段的 discover、fallback 的 `initialize`。
  - main loop 追蹤的請求（`posts`／`control_posts`，例如 `notifications/initialized`）會結束：每個 POST 監看那個 token 的 child（`streamable_http_client.rs` 787–793），main loop 也監看它（1529）。loop 結束後走 session cleanup（1987–2005），這與 reviewer 的 probe 吻合（1.11 秒關掉、1 次 DELETE）。
- `mcp-client.md`：「沒有握手時限時，沒回答的 discover 在 read timeout 結束」只對沉默的 server 成立；送 keep-alive 時永遠不結束。已補上。
- `refactor-plan.md` 8.6 與風險表：原文不改，旁邊加了 2026-12-07 的更正（不會退回；由握手時限結束；附測試名）。
- `tools/call` 時限沒有釘緊：`a_hung_upstream_times_out_as_timeout_and_leaks_nothing` 原本的上限是 `< 3×時限`，現在保留 `≥ 時限`，並改用 `assert_ends_at_the_call_timeout`（`< 時限 + 300 ms`）。
  - Mutation（`/private/tmp/claude-502/s/018652824837/scratchpad/t2/mut5.txt`）：時限 +500 ms 與 ×2 都 KILLED。
  - 兩個 MCP module 20 次、6 個並行：20/20，每次 47 passed。
- 重跑：fmt、clippy exit 0；`cargo test --offline` exit 0（lib 408、doctest 24／1 ignored）；doc links PASS。

### T02 編排者複驗與獨立審查（2026-12-07）

上面各輪是執行者的回報。這一段是編排者自己跑的結果，以及四位各自沒看過執行過程的 reviewer（都是 `opus`、effort `high`）的結論。

**編排者在最終的樹上自己跑的（`--offline`，`CARGO_TARGET_DIR` 在 repo 外）：**

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | exit 0 |
| `cargo test` | exit 0。lib 408 passed；doctest 24 passed / 1 ignored；其餘各 binary 全過 |
| `cargo run --bin eval -- --pipeline-only` | `passed=3, failed=0` |
| `cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh` | exit 0 |
| `bash .agent/skills/_shared/scripts/work-items.sh check` | exit 0 |
| `python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan` | exit 0 |
| `DATACENTER_MCP_BIN=~/datacenter-mcp/target/debug/datacenter-mcp cargo run --example mcp_loopback_restart`（本機既有執行檔，綁 loopback，沒有重建） | exit 0。重啟前後同一個 client 都列出 6 支工具並完成呼叫；呼叫進行中重啟時，那一次呼叫在 3.0 秒後以 `SessionLost` 失敗，之後同一個 client 恢復；沒有留下 server 行程 |

T01 的 `characterisation_one_hung_call_wedges_the_handle_after_the_upstream_recovers` 已不存在，取代它的是 `mcp_error_taint::one_hung_call_does_not_wedge_the_handle_after_the_upstream_recovers`（上游恢復後下一次呼叫成功）。

**編排者自己設計的變異**（與執行者、reviewer 的清單分開挑；在 repo 外的複本上套用、跑 `cargo test --lib`，每個都確認重建；跑到卡住的以 900 秒為限，實際沒有任何一個卡住）：

| 輪次 | 變異數 | 結果 |
|---|---|---|
| 第一輪 | 10 | 9 個被抓到；1 個沒套用成功（要換的字串出現兩次），不算結果 |
| 第二輪 | 21 | 18 個被抓到；1 個沒套用成功；2 個存活：拿掉 redirect policy、拿掉 `pool_max_idle_per_host(0)`。前者列入第三輪 |
| 第三輪（含 3b） | 13 | 11 個被抓到（握手、`tools/list`、`tools/call` 三個時限各自拿掉；redirect policy 整個拿掉與每個條件分別拿掉；read timeout 拿掉或不加餘裕；`tools/list` 逾時字句）；2 個存活：把 connect timeout 加回去（它是多餘的，行為相同）、拿掉 `pool_max_idle_per_host(0)`（文件已註明沒有測試釘住） |
| 第四輪 | 7 | 6 個被抓到（握手與 `tools/list` 時限加倍、各多 500 ms）；1 個存活：`tools/call` 時限多 500 ms，列入第五輪 |
| 第五輪 | 3 | 全部被抓到：`tools/call` 時限多 500 ms、加倍（`a_hung_upstream_times_out_as_timeout_and_leaks_nothing`）、拿掉（6 支） |

**獨立審查（每一位都是全新的、只拿到工作樹與驗收條件）：**

| Reviewer | 審的範圍 | 洩漏 | 結論 | 處理 |
|---|---|---|---|---|
| 1 | 第一輪的完整變更 | 一項：server 回的 `Content-Type` 文字會進到本 crate 的 log 行 | PASS WITH FIXES：log 的排除清單不完整；卡住的 SSE 串流要靠 server 回應取消才釋放、文件寫錯、握手與 `tools/list` 沒有時限；呼叫中重啟的分類只靠一句手抄的 rmcp 字串、沒有 transport 測試 | 第二輪 |
| 2 | 第二輪的完整變更 | 沒有找到（44 種惡意上游經真實 transport） | PASS WITH FIXES：connect 測試依賴 macOS 的 backlog 行為；redirect policy 沒有測試（拿掉後跨來源 307 會收到 session id 與完整請求）；「握手與 `tools/list` 由 read timeout 收尾」對送 keep-alive 的真實上游不成立 | 第三輪；刪掉多餘的 connect timeout（3b） |
| 3 | 第三輪的完整變更 | 沒有找到（12 種惡意上游；redirect 的 13 種繞過嘗試都沒有請求到達別的 origin） | PASS WITH FIXES：行為全部成立；兩處敘述錯誤（握手逾時後連線其實不會關；被放棄的 `initialize` 走的是主迴圈的 fallback 分支，不是 startup 階段）；`tools/list` 時限的測試視窗太寬；一支 connect 測試在 connect 完成時也會過 | 第四輪 |
| 4 | 第四輪的差異 | 沒有找到 | PASS WITH FIXES，沒有 Critical、沒有 Important：引用的 rmcp 行號全部正確；穩定性 30/30、10/10；一句敘述講得太廣，另兩句舊敘述要更正 | 第五輪 |

第五輪只動註解、文件與一支測試的上限（`tools/call` 時限的視窗），沒有再派第五位 reviewer：編排者逐行讀過這一輪的差異、對照 rmcp 3.12.1 原始碼核對新引用的行號（`worker.rs` 229／262／264，`streamable_http_client.rs` 787–793、1267–1290、1529、1647–1718、1987–2005），並重跑上表的 gate 與第五輪的變異。

**沒有驗證的事：**

- 這裡沒有 Linux。`test_support::ConnectBlackHole`（用它的兩支測試）只在 macOS 跑過；CI 是 `ubuntu-latest`，第一次 CI 才是檢查。reviewer 3、4 從 Linux 的 TCP 行為推論找不到會失敗的具體理由，但那是推論。
- 沒有連真的上游：HTTPS + bearer 的工程那台、以及 `server/discover` 成功的新協定路徑，都是使用者的人工後續項目。

**審查留下、不在 T02 處理的項目**（寫在 `plan/journal.md` 與後面 task 的 DoD）：

- 握手逾時後，rmcp worker inline 等待的那個請求不會結束：上游一直送 keep-alive 時連線一直開著；之後才收到 `initialize` 回答的話，上游的 session 不會被刪。現在握手失敗就結束行程；T05／T08 改成背景重試握手時必須處理。
- 上游同時卡住 SSE 回應串流又不回 `notifications/cancelled` 時，被放棄的串流每 5 秒釋放一條，期間開著的數量沒有上限（handle 不會卡死）。T08 的 supervisor 設計時一併評估。
- `src/main.rs` 是否真的使用 `logging::default_log_directives`、是否把 config 的時限傳進 `connect_http`，沒有測試：歸 T05。
- `McpHandle::list_openrouter_tools` 仍回 `anyhow::Result`：歸 T06。

## T03-EVIDENCE

基底：`d97f20e`（T02），2026-12-07。執行者回報；編排者複跑與 reviewer 審查另記。設計與它和草圖的出入見 [`refactor-plan.md` §5.1 的 T3 註記](refactor-plan.md#51-兩道錯誤邊界)；不變量表在 [`server.md`](../../reference/modules/server.md#對外錯誤邊界fault)。

**RED（改之前就失敗的紀錄）。** 先只加 `src/fault.rs`（未接線）與 `src/fault_taint.rs`，在 T02 的行為上跑 `cargo test --offline --lib fault_taint`：**6/6 失敗**。

- `a_failing_audit_sink_fails_the_prelude_as_server_unavailable_and_leaks_nothing`：`/agent/stream` 回 `{"error":"runtime prelude: audit sink failed: postgres://audit:<識別字串>@…","code":"server.unavailable"}`——DSN 連同密碼進了回應本體。
- `every_pipeline_construction_site_fails_as_server_internal_and_leaks_nothing`：回 `502` 與 `{"error":"build report LLM: build streaming stage LLM: invalid OPENROUTER_APP_TITLE header value: …","code":"upstream.error"}`。
- `a_broken_llm_stream_frame_leaks_nothing`、`an_llm_http_400_error_object_leaks_nothing`、`a_refused_llm_connection_leaks_nothing`、`an_llm_http_500_with_a_hostile_body_leaks_nothing_and_cannot_forge_or_flood_the_log`：SSE `error` frame 的 `data` 是 `"capability error: open chat stream: …"`，帶著 provider URL（路徑與 `token` query 的識別字串）、provider 回應本體，500 那支連同本體裡換行後偽造的 log 行。
- 後加的三支在「把那一處改回去」時失敗（等同 RED，記在變異表）：`a_malformed_request_body_is_request_invalid_without_type_names_or_body_echo`（M11）、`the_default_log_filter_keeps_provider_text_out_of_the_log`（M12）、`a_failing_authorization_audit_is_server_unavailable_and_leaks_nothing`（M13）、`route::tests::an_openai_middleware_internal_error_is_sealed_as_server_internal`（M14）。

原始輸出：`/private/tmp/claude-502/s/018652824837/scratchpad/t3/red-fault-taint.txt`（沙箱 scratch，不版控）。

**建構點表**（非測試程式碼裡建構 `ClientFault` 的每一處；`seal` 記一筆 log 並產生 `err-` ref，`from_tool_call` 沿用 MCP 的 `mcp-` ref）：

| 檔案 | 建構點 | code | 數量 |
|---|---|---|---|
| `src/agent/llm.rs` | async-openai message builder、request builder | `server.internal` | 2 |
| `src/agent/llm.rs` | `chat completion`、沒有 choice、`open chat stream`、`chat stream frame`、截斷、內容過濾、串流無結束 | `upstream.error` | 7 |
| `src/agent/engine.rs` | 未知 pipeline（`run`、`run_emitting`） | `server.internal` | 2 |
| `src/agent/payload.rs` | `into_fault`：`Mismatch` | `server.internal` | 1 |
| `src/agent/payload.rs` | `into_fault`：`MissingArtifact`／`UnknownTool`；stage 步數用完 | `upstream.error` | 2 |
| `src/agent/tools.rs` | `McpTool` 第二次失敗（`ClientFault::from_tool_call`，不記 log、不產生新 ref） | `upstream.error` | 1 |
| `src/server/handler.rs` | 四個 pipeline selector（`select_agent_pipeline` 兩處、`select_ss_chat_pipeline`、`select_ss_report_pipeline`）、`/v1` 建構兩處（buffered、stream） | `server.internal` | 6 |
| `src/server/handler.rs` | `resolve_outcome`（結束時不是 `Final`）、pipeline task panic（SSE、`/v1` buffered、`/v1` stream） | `server.internal` | 4 |
| `src/server/handler.rs` | runtime prelude 失敗（SSE 群、`/v1`）、`PermissionDegraded` audit 寫入失敗（SSE 群、`/v1`） | `server.unavailable` | 4 |
| `src/server/route.rs` | OpenAI sub-router 的非逾時 middleware 錯誤 | `server.internal` | 1 |
| `src/runtime/turn.rs` | `run_agent_turn` 收到 port 的 `Error` frame（`TurnEvent::Error` 的 `data`） | `upstream.error` | 1 |

各 code 合計：`server.internal` 16、`upstream.error` 11（其中 1 個是 `from_tool_call`）、`server.unavailable` 4；共 31。其餘 10 個 stable code（`auth.*`、`identity.*`、`authz.insufficient`、`rate_limit.*`、`request.invalid`）的文字是我們自己寫的常數，不經 `seal`。

**對外產物表**：

| 產物 | T03 之前 | 現在 | 型別擋還是測試擋 |
|---|---|---|---|
| HTTP 回應本體（標準 envelope `{"error","code"}`） | `AppError::BadGateway(format!("{e:#}"))`、`ServiceUnavailable(format!("runtime prelude: {e}"))`、`BadRequest(format!("invalid json: {rej}"))` | `AppError::Fault(ClientFault)` → `ErrorBody::from_fault`；`BadRequest`／`ServiceUnavailable` 只剩自寫文字 | `Fault` 型別擋（doctest）；`BadRequest`／`ServiceUnavailable` 還是 `String`，由測試擋（M1、M11、M13 被殺） |
| SSE `error` frame | `StreamFrame::Error { data: String, code: String }`，`data` 是 `AgentError` 的 `Display` | `StreamFrame::Error(ClientFault)`，序列化成 `data`（句子 + ref）與 `code` | 型別擋（M2 編譯失敗 E0308） |
| OpenAI error 物件（非串流與串流） | `openai_error(…, format!(…))`、`OpenAiErrorBody::new(ERR_UPSTREAM, message)` | `openai_fault(&fault)`／`OpenAiErrorBody::from_fault` | `OpenAiErrorBody::new` 仍收 `String`，由測試擋（M3、M14、M15 被殺） |
| audit `ResponseFailed.error_code` | `String`，裝的是訊息全文 | `StableCode` | 型別擋（M4 編譯失敗 E0308）；序列化的值由測試擋（M9 被殺） |
| `TurnEvent::Error.data`（`run_agent_turn`，目前沒有線上呼叫者） | port 的錯誤文字 | `fault.client_message()` | 呼叫點擋（`TurnEvent` 仍是 `String`），沒有測試，見「沒有涵蓋」 |

**編譯期 doctest**（每個 `compile_fail` 都暫時改成一般 doctest 跑過一次，確認在那一行失敗；runner 在 repo 外，跑完從備份還原並 `touch`）：

| 位置 | 擋住的寫法 | 改成一般 doctest 時的錯誤 |
|---|---|---|
| `src/fault.rs:173` | `ClientFault { code, ref_id }` | E0451（欄位私有） |
| `src/fault.rs:194` | `ClientFault::new(code, text)` | E0599 |
| `src/fault.rs:215` | `ClientFault::default()` | E0599 |
| `src/fault.rs:236` | `text.into()`（`From<String>`） | E0277 |
| `src/fault.rs:257` | 從 `anyhow::Result` 用 `?` | E0277（`?` couldn't convert the error to `ClientFault`） |
| `src/fault.rs:278` | `anyhow::Error::from(fault)` | E0277（沒有 `std::error::Error`） |
| `src/fault.rs:299` | `format!("{}", fault)` | E0277（沒有 `Display`） |
| `src/agent/payload.rs:295` | `AgentError::Capability(detail)`，`detail: String` | E0308 |
| `src/agent/events.rs:160` | `AgentEvent::Error { message: detail }` | E0559 |
| `src/server/error.rs:71` | `AppError::Fault(format!("{err:#}"))` | E0308 |

每個都有一個會編譯的對照組（同一位置的下一個 doctest）。輸出：`/private/tmp/claude-502/s/018652824837/scratchpad/t3/doctest-flips.txt`。

**每個會產生的 stable code 的 handler 測試**（斷言 HTTP 狀態與 `code`，串流斷言 frame）：

| code | 測試 |
|---|---|
| `auth.service_token_invalid` | `fault_taint::every_authored_code_keeps_its_status_through_the_router`（`/agent/stream` 418、`/v1` 401）；`auth::tests::openai_unauthorized_is_401_with_openai_envelope` |
| `identity.header_missing`、`identity.token_refreshable`、`identity.token_terminal`、`identity.upstream_unavailable`、`identity.upstream_conflict` | `identity::tests::identity_middleware_distinguishes_missing_unauthorized_and_unavailable`（六種，狀態 + code）；`identity_uses_openai_error_envelope_for_v1_paths`、`v1_upstream_unavailable_uses_server_error_type`；`route::tests::identity_layer_only_covers_prompt_routes_and_returns_distinct_codes`（header 缺失，兩群） |
| `authz.insufficient` | `fault_taint::every_authored_code_keeps_its_status_through_the_router`（`/ss-chat/stream` 200 + `{"event":"refusal","code":"authz.insufficient"}`、`/v1` 200 + `x_refusal_code`，audit `error_code` 屬於 stable code 集合） |
| `rate_limit.global` | `rate_limit::tests::ac015_429_body_is_pinned_per_route_family`（兩群，本 task 補上 `code` 斷言） |
| `rate_limit.actor` | `rate_limit::tests::per_actor_limiter_runs_after_identity_on_the_real_router` |
| `request.invalid` | `fault_taint::a_malformed_request_body_is_request_invalid_without_type_names_or_body_echo`（六種，400／415）、`every_authored_code_keeps_its_status_through_the_router`（prelude 拒空 prompt，400） |
| `upstream.error` | `fault_taint` 的四支 LLM 測試（各三個面：SSE 200、`/v1` 502、`/v1` 串流 200）；`mcp_error_taint` 的六支 handler 測試 |
| `server.unavailable` | `fault_taint::a_failing_audit_sink_…`、`a_failing_authorization_audit_…`（503）、`every_authored_code_…`（runtime 關閉，503）；`route::tests::openai_timeout_returns_openai_error_envelope`（504，本 task 補上 `code` 斷言） |
| `server.internal` | `fault_taint::every_pipeline_construction_site_fails_as_server_internal_and_leaks_nothing`（六個建構點，500）；`route::tests::an_openai_middleware_internal_error_is_sealed_as_server_internal`（500）；`rate_limit::tests::the_per_actor_limiter_without_an_identity_answers_server_internal`（503，自寫文字，見偏離） |

audit 的 `error_code` 在每支汙點測試由 `assert_fault_outward` 對 `StableCode::ALL`（即 `codes.rs` 的集合）比對，不是逐測試寫死字面值；字面值只在 `fault::tests::the_wire_strings_are_exactly_the_documented_ones` 寫一次。

**變異**（原地套用、跑 `cargo test --offline --lib`（全部 lib 測試）、從備份還原並 `touch`；runner `/private/tmp/claude-502/s/018652824837/scratchpad/t3/mutate.py`，輸出 `mutations.txt` 同目錄）。M1–M10 是 DoD 要求的；M11–M16 是本 task 另加的（M11–M14 同時是後加測試的 RED）：

| 變異 | 改法 | 結果 / 抓到的測試 |
|---|---|---|
| M1 HTTP 本體 | `/agent/stream` prelude 失敗改回 `AppError::ServiceUnavailable(format!("runtime prelude: {e:#}"))` | KILLED：`fault_taint::a_failing_audit_sink_fails_the_prelude_as_server_unavailable_and_leaks_nothing` |
| M2 SSE frame | `insight_frames` 改成 `StreamFrame::Error(format!("{fault:#?}"))` | KILLED：編譯失敗 E0308（`StreamFrame::Error` 只收 `ClientFault`）。header 送出後沒有任何文字能到 frame，所以沒有能編譯的「改回原樣」 |
| M3 OpenAI 物件 | `/v1` prelude 失敗改回 `openai_error(503, ERR_SERVER, format!("runtime prelude: {e:#}"))` | KILLED：`a_failing_audit_sink_fails_the_prelude_…` |
| M4 audit | SSE 結尾的 `ResponseFailed { error_code: format!("{fault:#?}") }` | KILLED：編譯失敗 E0308（`error_code: StableCode`） |
| M5 `seal` 不記 log | 拿掉 `tracing::warn!` | KILLED：9 支（`fault_taint` 八支、`route::tests::an_openai_middleware_…`） |
| M6 `seal` 記原文 | `detail = %format!("{detail:#}")`（不經 `log_detail`） | KILLED：7 支，含 `an_llm_http_500_with_a_hostile_body_…`（偽造的行）、`a_refused_llm_connection_…`（URL 沒遮）、`a_failing_audit_sink_…`（DSN 沒遮）、`the_default_log_filter_…`、`route::tests::an_openai_middleware_…`（URL 沒遮）。偽造的行進了共用的 log 擷取，連帶讓檢查「沒有偽造的行」的 `mcp_error_taint::an_is_error_result_is_ok_with_one_warning_and_no_forged_line` 與已知偶發的 `per_actor_rejection_…` 也失敗 |
| M7 MCP 路徑產生第二個 ref | `McpTool` 改成 `seal(UpstreamError, &format!("{:?}", e))` | KILLED：21 支（`agent::tools::…::an_mcp_transport_failure_is_retryable_once_then_fatal`、`mcp_error_taint` 的 `tool_level` 全部、六支 handler 測試、`the_rejection_names_…`） |
| M8 句子對調 | `upstream.error` 與 `server.internal` 的句子互換 | KILLED：14 支（`fault::tests::every_code_has_its_own_golden_sentence`、`a_sealed_fault_…`、`fault_taint` 與 `mcp_error_taint` 的 handler 測試） |
| M9 audit 給句子 | `StableCode` 的 `Serialize` 寫 `sentence()` | KILLED：13 支（`the_wire_strings_are_exactly_the_documented_ones`、每支汙點測試的 audit 斷言、`every_authored_code_…`） |
| M10 改 code 字串 | `codes.rs` 的 `UPSTREAM_ERROR` 改成 `"upstream.failed"` | KILLED：26 支（含 `the_wire_strings_are_exactly_the_documented_ones`） |
| M11 | JSON 拒絕改回 `format!("invalid json: {rej}")` | KILLED：`a_malformed_request_body_is_request_invalid_without_type_names_or_body_echo` |
| M12 | 預設 log filter 拿掉 `async_openai=off`（兩處） | KILLED：`the_default_log_filter_keeps_provider_text_out_of_the_log` |
| M13 | 授權 audit 失敗改回 `ServiceUnavailable(format!("audit authorization: {err}"))` | KILLED：`a_failing_authorization_audit_is_server_unavailable_and_leaks_nothing` |
| M14 | OpenAI middleware 錯誤改回 `OpenAiErrorBody::new(ERR_SERVER, format!("internal error: {err}"))` | KILLED：`route::tests::an_openai_middleware_internal_error_is_sealed_as_server_internal` |
| M15 | `/v1` buffered 建構失敗改回 `openai_error(502, ERR_UPSTREAM, format!("{e:#}"))` | KILLED：`every_pipeline_construction_site_fails_as_server_internal_and_leaks_nothing` |
| M16 | `open chat stream` 錯誤封成 `server.internal` | KILLED：4 支（`an_llm_http_400_…`、`a_refused_llm_connection_…`、`an_llm_http_500_…`、`the_default_log_filter_…`） |

沒有存活的變異。還原後 `src/agent/tools.rs` 的 `from_tool_call(&e)`、`codes.rs` 的 `"upstream.error"` 各恰一處；之後的全套 gate 是在還原後的檔案上跑的。

**Gates**（`CARGO_TARGET_DIR=/private/tmp/claude-502/s/018652824837/scratchpad/t3/target`，在全部變異還原之後跑）：

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --offline --all-targets --all-features -- -D warnings` | exit 0 |
| `cargo test --offline` | exit 0。lib **423** passed（HEAD `d97f20e` 的 lib 是 408，本 task +15；`fault_taint` 10、`fault::tests` 3、`mcp_error_taint` 39、`mcp_session_recovery` 8）；`src/bin/eval.rs` 4；`deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 5、`runtime_store_sqlite` 23、`ss_report_render` 4；doctest **44** passed / 1 ignored（22 個 `compile_fail`，其中 10 個是本 task 的）；七個 live 測試 ignored |
| `cargo run --offline --bin eval -- --pipeline-only` | `passed=3, failed=0` |
| `cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh` | 直接跑：`FAIL（2 條）`，兩條都是「`src/fault.rs` 未版控」（新檔，依指示不 commit）。用暫時的 index（`GIT_INDEX_FILE` 指到 scratch 的複本、`git add -N src/fault.rs src/fault_taint.rs`，真正的 index 沒動）再跑：`doc link gate: PASS（92 檔）` |

**穩定性。** lib 測試執行檔 10 次、6 個並行（bash 3.2，以 `jobs` 計數限流）：10/10 exit 0，每次 423 passed，共 33 秒。已知偶發的 `server::rate_limit::tests::per_actor_rejection_audits_the_actor_without_leaking_network_metadata` 在這 10 次裡沒有失敗（它只在 M6 下失敗：偽造的行進了共用的 log 擷取）。新測試都包在 `guarded`（30 秒 `TEST_GUARD`）裡；`route::tests::an_openai_middleware_…` 與 `rate_limit::tests::the_per_actor_limiter_without_an_identity_…` 沒有包，它們只讀記憶體裡的回應本體。

**偏離（與 brief／草圖不同的地方，含依據）。**

- `AppError::BadGateway(String)` 換成 `AppError::Fault(ClientFault)`，不是草圖的 `Upstream(ClientFault)`：status 由 code 決定（`fault_status`），同一個變體也裝 `server.internal`／`server.unavailable`。依據：`server::error` 的 doctest 與 `fault_taint` 的 status 斷言。
- **對外 status 的改變**（code 改了，status 跟著改；不是「既有 code 的 status」改變）：pipeline 建構失敗在 SSE 群從 `502 upstream.error` 變成 `500 server.internal`；`/v1` 的建構失敗、未知 pipeline、`Mismatch`、結束時不是 `Final`、task panic 從 `502 upstream_error` 變成 `500 server_error`／`server.internal`。LLM 與 MCP 失敗仍是 `502 upstream.error`。依據：`every_pipeline_construction_site_fails_as_server_internal_and_leaks_nothing`。
- 新的行為（brief 沒要求、修的是同一條路徑上的洞）：SSE 群在 channel 關閉後檢查 run 的回傳值——有損 channel 丟掉 `Error` 事件時仍送出 frame（同一個 fault、同一個 ref）；SSE 群的 pipeline 建構失敗也寫 `ResponseFailed`（之前只有 `/v1` 寫）；`run_emitting` 遇到未知 pipeline 也發 `Error` 事件。前兩項沒有直接的測試（見「沒有涵蓋」）。
- 新增 `async_openai=off`：設計沒寫到，實作時讀 async-openai 0.40.3 原始碼發現它自己記 provider 回應本體（client.rs 的 `Server error: {status} - {message}`、error.rs 的 `failed deserialization of: {}`），測試的前置條件也確認了偽造的行。
- JSON 拒絕的文字改成每種一句固定文字：serde 的訊息帶 `AgentRequest`／`ChatCompletionRequest` 與 body 片段。status 不變（`/agent/stream` 400；`/v1` 413／415／400）。
- `seal` 的 LLM detail 用 `mcp_client::error_chain`（改成 `pub(crate)`）：async-openai 的 `Display` 不含 source，沒有它 log 裡看不到 `Connection refused`。
- 沒有改的、仍帶 `String` 的出口：`AppError::BadRequest`／`ServiceUnavailable`、`OpenAiErrorBody::new`／`with_code`、`ErrorBody::with_code`、`TurnEvent::Error`。它們目前只收自寫文字，型別擋不住，由 M1、M3、M11、M13–M15 的測試擋。
- 兩個保留原樣、和 `fault_status` 不一致的既有組合：per-actor limiter 找不到 identity 時是 `503` + `server.internal`（自寫文字，接線錯誤的防呆，真的 router 走不到）；OpenAI 逾時是 `504` + `server.unavailable`（`OpenAiErrorBody::new` 的預設 code）。brief 要求既有 code 的 status 不變，所以沒動。

**沒有涵蓋**（第一輪的清單；第二輪更新後的清單見 [T03 第二輪](#t03-第二輪)）。

- SSE 群「channel 丟掉 `Error` 事件時由 run 的回傳值補送 frame」與 task panic 的 `server.internal`：沒有測試能可靠地讓 8192 格的 channel 滿、或讓 pipeline task panic。
- SSE 群建構失敗的 `ResponseFailed` audit：`every_pipeline_construction_site_…` 對 SSE 的四個點斷言了 audit（`audited=true`），但沒有獨立的「拿掉這筆 audit」變異。
- `run_agent_turn` 的 `TurnEvent::Error`（`runtime/turn.rs`）：目前沒有線上呼叫者（handler 自己驅動 pipeline），只改了呼叫點，沒有測試。
- `chat response had no choices`、截斷、內容過濾、async-openai builder 拒絕這幾個 `seal` 點：只有 code 由型別決定，沒有逐一驅動的汙點測試（它們的 detail 是固定字串或 builder 的錯誤）；`ensure_stream_completed` 的 code 由 `llm::tests::empty_finish_less_stream_is_a_capability_error_not_a_blank_message` 釘住。
- `AppError::BadRequest(code)` 帶的 runtime error code（例如 `input_required`）是 `error` 欄位的值，不是固定句子；這是既有行為，`code` 欄位是 `request.invalid`。
- `ToolCallError::summary()` 已沒有正式呼叫者（只剩測試與 doctest）。
- `/greeting` 的失敗在背景 task 裡只記 log，不對外，不在本 task 範圍。
- 多台 MCP（T5 之後）時 `from_tool_call` 的 ref 仍只有一種前綴 `mcp-`。

**falcon-client 要調整的地方**（唯讀查過 `/Users/liying.chu/falcon-client`）：

- `src/components/chief-of-staff/useChiefOfStaffStream.ts` 的 `errorMessageForCode`：error frame 的 `code` 現在一定在，值是 `upstream.error`（LLM／MCP 失敗）或 `server.internal`（接線錯誤、task panic）。兩者目前都落到 `default` 的泛用文案。建議 `upstream.error` 對到 `COS_COPY.error.upstreamError`，`server.internal`／`server.unavailable` 對到泛用文案或另一句。（`streamError = event.code ?? event.data` 不用改：`code` 一定在。）
- error frame 的 `data` 與非串流 envelope 的 `error`（`agent-client.ts` 的 `upstreamError` 把它放進 `AgentClientError.message`）現在是「固定英文句子 (error ref err-…/mcp-…)」。若要讓使用者回報時附上編號，可從字串尾端解析 `error ref` 並顯示或寫進 BFF 的 audit；目前只用 code，不顯示 message，所以不改也不會壞。
- `agentErrorInfo` 以 status 分流：`/agent/stream` 的建構失敗從 502 變成 500，仍落在 `error.upstream && status >= 500` → `AGENT_UPSTREAM_ERROR`，行為不變。
- `report.data_unavailable` 的對應：這個 branch 的 runtime 不會產生這個 code（`codes.rs` 沒有）。

### T03 第二輪

2026-12-07，回應協調者第二輪的 I1–I4 與其他項目。工作仍未 commit。編排者的檔案 `plan.md`、`journal.md` 沒有動。

**各項改了什麼。**

- **I4：新增 `FaultCode`。** `src/fault.rs` 加了 `FaultCode`，只有三個值：`upstream.error`、`server.unavailable`、`server.internal`。它有：
  - `as_str()`、`sentence()`、`stable()`；
  - `From<FaultCode> for StableCode`，轉換不會丟資訊。

  `seal`、`ClientFault::code()`、`fault_status` 都改用 `FaultCode`。`fault_status` 對三個值逐一列出，沒有萬用分支，`request.invalid` 那一支已刪。`StableCode::sentence()` 刪了，因為沒有路徑會送出其他 code 的句子。`StableCode` 只留給 audit 的 `error_code`，audit 寫入時用 `fault.code().into()`。
  - 新增成對 doctest：`seal(StableCode::AuthzInsufficient, …)` 編譯不過，對照組 `seal(FaultCode::ServerInternal, …)` 可以編譯。
  - 新增測試 `fault::tests::every_fault_code_is_a_stable_code_with_the_same_wire_string`。原本的句子測試改名為 `every_fault_code_has_its_own_golden_sentence`，只涵蓋三個 fault code。
  - `fault_taint` 的 golden 句子表刪掉了 `request.invalid`，因為沒有路徑送出它。
- **I3：作者寫的對外文字從頭到尾都是 `&'static str`。**
  - `AppError::BadRequest(&'static str)`、`ServiceUnavailable(&'static str)`。
  - `ErrorBody` 與 `OpenAiErrorBody`/`OpenAiError` 的欄位改成私有。建構子 `new`、`with_code` 只收 `&'static str`；`from_fault` 收 sealed fault；`rate_limited(code, u64)` 只收整數。
  - `openai_error(status, &'static str, &'static str)`、`identity_error(…, &'static str, &'static str)`、`status_to_app_error(u16, &'static str)`、`MapError::to_openai() -> (u16, &'static str, &'static str)`。
  - `StreamPlan::Error.code` 與 `AgentTurnOutcome::Error.code` 改成 `&'static str`。
  - rate-limit 的 body 改由 `rate_limit_message(u64)` 產生。文件記載的句子是 `rate limited: retry after <n>s`（`agent-stream.md`），唯一的變數是整數，所以保留。
  - `/v1` 逾時的句子是 `OPENAI_TIMEOUT_MESSAGE`。它和 `OPENAI_REQUEST_TIMEOUT` 都從同一個 `openai_request_timeout_secs!()` 在編譯期組出來（`concat!` / `Duration::from_secs`），執行期不再格式化。
  - SSE 路由在 runtime 關閉時的 503 句子不再帶 route。原本是 `format!` 出來的，現在改成固定句子 `this route requires the runtime`，CHANGELOG 有記。
  - `TurnEvent::Error(ClientFault)` 裝的是 fault。prelude 的拒絕改用新變體 `TurnEvent::Rejected { code: &'static str }`。
  - 新增成對 doctest：
    - `AppError::BadRequest(format!(…))`；
    - `AppError::ServiceUnavailable(&format!(…))`；
    - `ErrorBody::with_code(…, &format!(…))`；
    - `OpenAiErrorBody::new(…, &format!(…))`；
    - `TurnEvent::Error(String::from(…))`。
  - `run_agent_turn` **沒有線上呼叫者**。它只在 `runtime/turn.rs` 的測試裡被呼叫；`LlmAgentPort` 從來沒被建構過（見 `llm_connector/mod.rs` 的模組註解）。依指示沒有刪它。
- **I1：每個 seal 點都有測試釘住 code。** 見下面的「seal 點 → 測試」表。新增的 seam 有兩個：
  - `/v1` 的 `chat_completions` 改成只呼叫 `run_chat_completions(state, identity, req, build_openai_pipeline)`，pipeline builder 是參數（型別 `OpenAiPipelineBuilder`）。測試因此能用真的 handler 本體去跑一個會 panic 或結束時不是 `Final` 的 pipeline。
  - `llm.rs` 的兩個 request builder 錯誤收進同一個 `request_build_error`。

  `FailingChatCompletions` 新增兩種模式：`NoChoices`、`StreamStoppedBy(reason)`。
- **I2：SSE 路由上結束時不是 `Final` 的 run。** channel 關閉後，若 run 回 `Ok` 但 payload 不是 `Final`，而且還沒送出過 `done` 或 `error` frame（`terminal_sent = failure.is_some() || completed`），就送一個 sealed `server.internal` frame，寫一筆 `ResponseFailed`。
  - 被丟掉的 `Error` 與 task panic 兩支也加上同樣的 `!terminal_sent` 條件。
  - 已送出終結 frame 之後才 panic 的情況，只記一行 warn。
  - `Final` 的 `Finished` event 被 channel 丟掉的情況沒有處理，列為後續工作。
- **`assert_sealed_once` 改成計數的 `SealLedger`。** 一支測試裡用的識別字串只屬於這支測試，所以同一個 process 的其他測試不會干擾計數。每個 client 收到的 ref 必須在 log 裡恰好有一行。本 crate 每一行帶識別字串的 log，都必須是某個 client 收到的 ref 的那一行，否則測試失敗。同一個失敗被 seal 兩次時，會多出一行 client 沒收到的 ref，測試因此失敗（R6）。
  - MCP 的 handler 測試裡，模型在 tool message 看到的 ref 用 `also_logged` 登記。
- **其他。**
  - `AgentEvent::Error` 的 compile_fail doctest 改成 `AgentEvent::Error(detail)`，其中 `detail: String`，錯誤碼 E0308。
  - 新增 `runtime::audit::tests::the_tracing_sink_logs_error_code_as_the_code_string`，斷言 log 寫的是 `error_code="upstream.error"`。
  - `FailingChatCompletions` 讀 request 時設了 5 秒的 read timeout。
  - 文件：
    - `server.md`：一一對應只對 sealed fault 成立；列出其他出口帶什麼、由什麼強制；寫明 channel 丟事件時的補送規則與已知缺口。
    - `spec.md` §7：修正 `AppError::Fault` 的 status，以及「runtime `Upstream` | 502」那一列。`RuntimeError::Upstream` 只有 eval runner 會產生；prelude 的 runtime error 一律是 sealed `server.unavailable`。
    - `agent-stream.md`、`refactor-plan.md` 的 §5.1 註記。
    - CHANGELOG：
      - `ResponseFailed.error_code` 的值刪掉了 `server.unavailable`。prelude 與授權 audit 失敗都不寫 `ResponseFailed`，沒有路徑會寫這個值。
      - 補上 `/v1` 非逾時 middleware 錯誤的 code 改變：`server.unavailable` → `server.internal`。
      - 補上 SSE 的 panic 與非 `Final` 補送。
      - 補上 503 句子的改變。
  - T03-EVIDENCE 裡的前次 lib 數更正為 408（HEAD `d97f20e`）。

**seal 點 → 釘住它的測試**（「router」＝經 `build_router` 的真請求；「handler 本體」＝直接呼叫 `run_chat_stream`／`run_chat_completions`，略過 router 與 identity middleware；「單元」＝直接呼叫該函式）：

| seal 點 | code | 測試 | 層級 |
|---|---|---|---|
| `llm.rs` `request_build_error`（message builder、request builder 共用） | `server.internal` | `agent::llm::tests::a_rejected_request_build_is_server_internal` | 單元。兩個 builder 在本模組永遠設好的欄位下不會失敗，執行期走不到；共用函式是 code 唯一所在，繞過它直接在某個 builder 寫 seal 的改法不會被抓 |
| `llm.rs` buffered `chat completion`、沒有 choice | `upstream.error` | `agent::llm::tests::the_buffered_client_seals_provider_failures_as_upstream_error`（本機 HTTP stub：400、`NoChoices`；並以 log 行的 context 確認打到的是該點） | 單元。`OpenAiLlm` 在 handler 路徑上沒有使用者（`/v1` buffered 也走串流 client） |
| `llm.rs` `open chat stream` | `upstream.error` | `fault_taint` 的四支 LLM 測試（router，三個面）；`the_streaming_client_seals_provider_failures_as_upstream_error` | router + 單元 |
| `llm.rs` `chat stream frame` | `upstream.error` | `fault_taint::a_broken_llm_stream_frame_leaks_nothing`（router）；同上單元 | router + 單元 |
| `llm.rs` 截斷、內容過濾 | `upstream.error` | `the_streaming_client_seals_provider_failures_as_upstream_error`（`StreamStoppedBy("length")`、`("content_filter")`） | 單元 |
| `llm.rs` 串流無結束 | `upstream.error` | `llm::tests::empty_finish_less_stream_is_a_capability_error_not_a_blank_message` | 單元 |
| `payload.rs` `into_fault`：`MissingArtifact`／`UnknownTool`；`Mismatch` | `upstream.error`；`server.internal` | `agent::payload::tests::into_fault_seals_each_cause_under_its_code`；`Mismatch` 另有 `engine::tests::run_emitting_marks_a_failed_stage_then_emits_a_terminal_error` | 單元 |
| `payload.rs` 步數用完且沒有產物 | `upstream.error` | `agent::payload::tests::a_step_capped_stage_that_produced_nothing_is_upstream_error` | 單元 |
| `engine.rs` `Orchestrator::run` 未知 pipeline | `server.internal` | `agent::engine::tests::an_unknown_pipeline_is_server_internal_on_both_run_paths` | 單元（`run` 在 handler 上沒有呼叫者） |
| `engine.rs` `run_emitting` 未知 pipeline（含 `Error` event） | `server.internal` | 同上；`server::handler::tests::sealed_exits::an_unknown_pipeline_is_one_sealed_server_internal_frame` | 單元 + handler 本體 |
| `tools.rs` `from_tool_call` | `upstream.error`（`mcp-` ref） | `mcp_error_taint` 的 handler 測試、`agent::tools::…::an_mcp_transport_failure_is_retryable_once_then_fatal` | router + 單元 |
| `turn.rs` `run_agent_turn` 的 `Error` frame | `upstream.error` | `runtime::turn::tests::an_upstream_error_frame_emits_the_sealed_fault_and_a_rejection_its_code` | 單元（沒有線上呼叫者） |
| `route.rs` 非逾時 middleware 錯誤 | `server.internal` | `server::route::tests::an_openai_middleware_internal_error_is_sealed_as_server_internal` | 單元（handler 函式本身） |
| `handler.rs` 四個 selector、`/v1` 建構兩處 | `server.internal` | `fault_taint::every_pipeline_construction_site_fails_as_server_internal_and_leaks_nothing` | router |
| `handler.rs` prelude 失敗（SSE、`/v1`）；授權 audit 失敗（SSE、`/v1`） | `server.unavailable` | `fault_taint::a_failing_audit_sink_…`、`a_failing_authorization_audit_…` | router |
| `handler.rs` SSE task panic | `server.internal` | `sealed_exits::a_panicking_pipeline_task_is_one_sealed_server_internal_frame` | handler 本體 |
| `handler.rs` SSE 非 `Final`（I2） | `server.internal` | `sealed_exits::a_run_without_a_final_payload_is_one_sealed_server_internal_frame`；對照組 `a_final_run_ends_with_done_and_no_error` | handler 本體 |
| `handler.rs` SSE 被丟掉的 `Error`（沿用 run 的 fault） | `upstream.error` | `sealed_exits::a_dropped_error_event_still_ends_the_stream_with_one_sealed_frame`（9000 個 delta，500 ms 後才讀 body；斷言 token frame 少於 9000，證明確實溢出）、`a_failed_stage_yields_exactly_one_error_frame` | handler 本體 |
| `handler.rs` `resolve_outcome`（`/v1` 非 `Final`）、`/v1` buffered 與 stream 的 task panic | `server.internal` | `sealed_exits::v1_task_panic_and_non_final_run_are_sealed_server_internal`（buffered 500、stream 200 in-band）；`resolve_outcome_reads_answer_and_failures_from_the_run_result` | handler 本體 + 單元 |
| `/v1` 串流 in-band error 物件的 `type` | 依 code | `fault_taint` 的 LLM 測試（`upstream_error`）、上一列（`server_error`） | router + handler 本體 |

**仍是 `String` 的出口與原因**：

| 欄位 | 原因 | 釘住的測試 |
|---|---|---|
| `ErrorBody.error`、`OpenAiError.message`（私有） | 要裝 `client_message()`（句子 + 執行期產生的 ref）與 rate-limit 句子；外部只能經 `&'static str`／fault／`u64` 的建構子寫入 | 成對 doctest；`assert_fault_outward`；`rate_limit::tests::ac015_429_body_is_pinned_per_route_family` |
| `rate_limit_message(u64) -> String` | 文件記載的句子帶秒數，唯一變數是整數 | `ac015_429_body_is_pinned_per_route_family`；R7（改成收文字 → E0308） |
| `StreamFrame::Refusal { code: String }` | 值是 `codes::AUTHZ_INSUFFICIENT.to_string()`，不是錯誤文字；沒改型別以免動到 dto | `fault_taint::every_authored_code_keeps_its_status_through_the_router` |
| `StreamFrame::Token`／`TurnEvent::Token`／`insufficient_permission_copy`／`permission_degradation_prefix`／refusal copy | 回答本體與自寫文案（主題標籤來自設定），不是錯誤出口 | 既有的授權與 refusal 測試 |
| audit `InputRejected { code, reason }` 的 `reason` | `RuntimeError` 的 `Display`，只會是 `InputRequired`／`InputTooLong(n)` 的自寫句子；不是 `error_code` | `runtime::turn::tests::rejected_request_is_audited`（只斷言事件存在）；沒有逐字測試，列為後續 |

**RED。** 新測試在「把那一處改回第二輪之前／拿掉」時失敗，記在變異表：
- R4（還原 I2）→ `a_run_without_a_final_payload_…` 失敗；
- R1（拿掉補送）→ `a_dropped_error_event_…` 失敗；
- R3 → panic 測試失敗；
- R6（seal 兩次）→ 兩支 LLM 汙點測試失敗。舊的 `assert_sealed_once` 用 `is_sealed_line` 排除所有 sealed 行，這個改法在舊 helper 下會存活（reviewer 的觀察）；
- A1 → tracing sink 測試失敗。

依賴 `LlmFailure::NoChoices`／`StreamStoppedBy` 的 llm 測試，在 L1–L4 下各自失敗。

**變異**（runner `/private/tmp/claude-502/s/018652824837/scratchpad/t3/mutate2.py`，輸出同目錄的 `mutations2.txt`；每次跑全部 lib 測試，跑完從備份還原並 `touch`）：

| 變異 | 結果 |
|---|---|
| R1 SSE 補送拿掉 | KILLED：`sealed_exits::a_dropped_error_event_…` |
| R2 SSE 補送變成無條件 | KILLED：9 支（四支 LLM 汙點測試、`mcp_error_taint` 的 SSE handler 測試、`a_failed_stage_yields_exactly_one_error_frame` 等） |
| R3 SSE panic 改成 `upstream.error` | KILLED：`a_panicking_pipeline_task_…` |
| R4 I2 還原 | KILLED：`a_run_without_a_final_payload_…` |
| R5 I2 不加條件（`Final` 也觸發） | KILLED：`a_final_run_ends_with_done_and_no_error`、`ss_chat_two_turn_memory_survives_the_replay_filter` |
| R6 `llm.rs` stream-open seal 兩次 | KILLED：`an_llm_http_400_…`、`an_llm_http_500_…`（`SealLedger` 改成預先編譯 regex 之後重跑，仍 KILLED） |
| S6 runtime 關閉的句子加 `current_dir`（`format!`） | KILLED：編譯失敗 E0308 |
| S6b 同上，用 `&format!` | KILLED：E0716 |
| S6c 同上，用 `format!(…).leak()` | 測試存活；`clippy.toml` 的 `disallowed-methods`（`String::leak`、`Box::leak`）讓 clippy gate 失敗（「use of a disallowed method `alloc::string::String::leak`」） |
| S7 wiring guard 加 `{:?}` headers（`&format!`）／S7b（`format!`） | KILLED：E0716／E0308 |
| T1 `TurnEvent::Error { data: data.clone() }`／T2 `TurnEvent::Error(data.clone())` | KILLED：E0559／E0308 |
| A1 tracing sink 以 `?error_code` 記錄 | KILLED：`the_tracing_sink_logs_error_code_as_the_code_string` |
| P1／P2／P3 `into_fault` 兩種 code 互換、步數用完改 code | KILLED |
| E1／E2／E3 未知 pipeline 改 code（兩條路）、不發 `Error` event | KILLED |
| H1／H2／H3 `/v1` buffered panic、stream panic、`resolve_outcome` 改 code | KILLED |
| H4 in-band error 物件不走 `from_fault` | KILLED：6 支 |
| H5 OpenAI `type` 不由 status 決定 | KILLED：5 支 |
| L1–L7 llm 各 seal 點改 code | KILLED |
| F1 `fault_status` 讓 `upstream.error` 回 500 | KILLED：9 支 |
| F2 `FaultCode`→`StableCode` 不保真 | KILLED：3 支 |
| R7 rate-limit body 改回收文字 | KILLED：E0308 |
| R8 `/v1` 逾時句子在執行期格式化 | KILLED：E0716 |

**compile_fail doctest**（`/private/tmp/claude-502/s/018652824837/scratchpad/t3/flip_doctests2.py`，輸出 `doctest-flips2.txt`；每個都暫時改成一般 doctest，確認會在那一行失敗）：

| 位置 | 擋住的寫法 | 錯誤碼 |
|---|---|---|
| `fault.rs:147` | 用 `StableCode::AuthzInsufficient` 去 `seal` | E0308 |
| `fault.rs` 第一輪那 7 個 | — | 與第一輪相同 |
| `payload.rs:295` | — | E0308 |
| `events.rs:160` | `AgentEvent::Error(detail)`，`detail` 是 `String` | E0308 |
| `error.rs:32` | `ErrorBody::with_code(…, &format!)` | E0716 |
| `error.rs:100` | `AppError::Fault(format!)` | E0308 |
| `error.rs:108` | `AppError::BadRequest(format!)` | E0308 |
| `error.rs:116` | `AppError::ServiceUnavailable(&format!)` | E0716 |
| `openai.rs:389` | `OpenAiErrorBody::new(…, &format!)` | E0716 |
| `turn.rs:132` | `TurnEvent::Error(String::from(…))` | E0308 |

**Gates**（全部變異還原、`SealLedger` 修正之後）：

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | exit 0 |
| `cargo clippy --offline --all-targets --all-features -- -D warnings` | exit 0（含新的 `clippy.toml`） |
| `cargo test --offline` | exit 0。lib **439**（第一輪 423，+16）；`eval` 4；`deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 5、`runtime_store_sqlite` 23、`ss_report_render` 4；doctest **54** passed、1 ignored；七個 live 測試 ignored |
| `cargo run --offline --bin eval -- --pipeline-only` | `passed=3, failed=0` |
| `cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | `passed=2, failed=0` |
| `bash scripts/check-doc-links.sh`（暫時 index，`add -N src/fault.rs src/fault_taint.rs clippy.toml`） | `PASS（92 檔）` |

**穩定性。** lib 執行檔跑 10 次、6 個並行，共跑了三輪：

1. 第一輪：10/10 失敗，但這是**我自己引入的問題**。`sealed_ref` 每一行 log 都重新編譯一次 regex，`SealLedger` 又要掃整個 process 的 log，所以在 6 個並行下，`v1_task_panic_…`（10/10）和 `every_pipeline_construction_site_…`（7/10）都超過 30 秒的 `TEST_GUARD`；單獨循序跑時，整個 lib 也從 14 秒拖慢到 24–27 秒。修法：regex 用 `OnceLock` 只編譯一次，並先用 `contains(ref_id)` 篩選。
2. 修正後第二輪：9/10 exit 0，每次 439 passed，共 34 秒。失敗的那 1 次是 T02 的計時測試 `mcp_error_taint::a_handshake_the_server_never_answers_ends_at_the_call_timeout`，它在 1 秒時限下 1.487 秒才結束，屬於並行負載下的精度問題，不是本輪改到的路徑。
3. 第三輪：10/10 exit 0，每次 439 passed，共 34 秒。

**偏離（附依據）。**
- rate-limit 句子保留秒數。`agent-stream.md` 記載了 `rate limited: retry after <n>s`，所以沒有改成純 `&'static str`。它的唯一入口是 `rate_limit_message(u64)`。
- `/v1` 加了 `OpenAiPipelineBuilder` 參數，`chat_completions` 改成一層薄包裝。這是讓 `/v1` 的 panic 與非 `Final` 路徑能用 handler 本體測試的最小 seam。
- `&'static str` 擋不住 `String::leak`（S6c 在測試下存活）。我新增了 repo 根目錄的 `clippy.toml`（`disallowed-methods`），由 clippy gate 擋住；這一項不在協調者的指示裡。
- 已經送出終結 frame 之後才發生的 task panic，只記一行 warn，不 seal、不送 frame，因為「一個回應最多一個終結 frame」。
- `AgentTurnOutcome::Error.code` 也改成 `&'static str`。`run_agent_turn` 的 prelude 拒絕改發 `TurnEvent::Rejected { code }`；原本這條路發的是 `TurnEvent::Error { data: code }`。

**沒有涵蓋（更新後）。**
- `Final` 的 `Finished` event 被有損 channel 丟掉：client 收不到 `done` 與答案，也沒有 audit。依指示不修，列為後續工作。
- `request_build_error` 的兩個呼叫點只在型別層面共用同一個函式。如果有人在某個 builder 裡直接 seal、繞過這個函式，測試抓不到，因為 builder 本身不會失敗。
- `OpenAiLlm`（buffered）與 `Orchestrator::run` 在 handler 上沒有呼叫者，只有單元測試。
- `run_agent_turn` 沒有線上呼叫者，只有單元測試，沒有刪。
- 非 fault 出口的固定句子（identity、auth、JSON 拒絕、runtime 關閉、greeting、逾時）型別已經擋住執行期文字，但句子本身沒有逐字的 golden 測試。
- audit `InputRejected.reason` 仍是 `String`（`RuntimeError` 的 `Display`，目前只有兩個自寫句子）。
- `/greeting` 的背景失敗只記 log，不在範圍內。多台 MCP 時 `from_tool_call` 的 ref 前綴仍只有 `mcp-`。

### T03 編排者複驗（2026-12-07，第二輪之後）

依 2026-12-07 的新節奏（`plan/journal.md`）：gate 綠就 commit，審查與 mutation 的結果以後續 commit 疊上去。

- 第一輪：一位全新 reviewer（opus／high）完整審查。沒有洩漏、沒有偽造的 log 行；四項 Important（各 seal 出口的 code 沒被測試釘住、SSE 非 `Final` 結果不送任何 frame、`String` 型別的對外出口沒有守衛、文件敘述不實）全部進第二輪。編排者自己的 48 個 mutation 在第一輪的樹上存活 18 個，全屬同樣幾類。
- 第二輪後的共用 gate（`gate.sh`，含 lib 套件 10 次、6 個平行）：

```text
### exit=0 :: cargo fmt -- --check
### exit=0 :: cargo clippy --offline --all-targets --all-features -- -D warnings
test result: ok. 439 passed; 0 failed; 0 ignored（lib）
test result: ok. 54 passed; 0 failed; 1 ignored（doctest）
### exit=0 :: cargo test --offline
### exit=0 :: cargo run --offline --bin eval -- --pipeline-only
### exit=0 :: cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
### exit=0 :: bash scripts/check-doc-links.sh
### stability :: 10/10 green
### GATE PASS
```

- 編排者逐行讀過第二輪相對第一輪的差異（`src` 約 1,570 行）。對外型別上還留著 `String` 的只有 `ErrorBody.error` 與 `OpenAiError.message`（私有欄位，建構子只收 `&'static str`、sealed fault 或一個整數）。
- 接受的偏離：rate-limit 句子保留秒數（文件化的契約，變數只有一個整數）；`/v1` 多一個只供測試換 pipeline 的 builder 參數；repo 根目錄的 `clippy.toml` 禁用 `String::leak`／`Box::leak`（這是把執行期文字變成 `&'static str` 最省事的路）。
- 尚未完成、結果會另外補上：第二輪樹上的固定 mutation 清單（53 個）；只審第二輪行為差異的 reviewer。

#### T09 待辦（文件、註解與測試健康度，不擋後續步驟）

- `mcp_session_recovery` 的 `a_handshake_the_server_never_answers_ends_at_the_call_timeout` 在 6 個平行的負載下偶爾超過上界（執行者的穩定性重跑 1/20）；`server::rate_limit::tests::per_actor_rejection_audits_the_actor_without_leaking_network_metadata` 約 2%。
- T03 的 `docs/reference` 敘述與第 12 節標記要對著最終程式再核一次。
- `ErrorBody` 與 `OpenAiError` 欄位私有這件事沒有 `compile_fail` doctest；`clippy.toml` 的禁用清單被刪掉時沒有測試會失敗（lint 設定本來就只能靠 gate 的 clippy）。
- `&'static str` 的型別守衛擋的是「順手把錯誤文字接上去」，不是蓄意繞過：`static OnceLock<String>` 加 `.as_str()` 仍然做得出 `&'static str`，參考文件要把它列在「不保證」。
- `handler.rs` 已知缺口的註解可以補上「terminal frame 之後才 panic 或被取消」這個由 warn 分支處理的情況。

#### T03 第二輪行為差異審查（一位全新 reviewer，opus／high，2026-12-07）

沒有 Critical 或 Important。結論：任何事件順序下都不會出現 0 個或 2 個 terminal frame、也不會在 `done` 之後再送 `error`；找不到執行期失敗文字進到回應、frame、OpenAI 錯誤物件或 audit 的路徑；除 CHANGELOG 列出的項目外沒有其他對外行為差異。

| 發現 | 處理 |
|---|---|
| terminal frame 之後 task 才 panic 時，那一行 `warn!` 直接印出 panic 訊息（reviewer 用 probe 讓一段含 token 的 URL 原樣進了 log） | 併入 T04 的工作樹修正：改走 `log_detail`，並加一支「`Final` 之後才 panic」的測試，同時釘住 `terminal_sent` 的兩個守衛 |
| `clippy.toml` 沒擋 `Vec::leak` | 同上，加一條 |
| rate-limit 與 `/v1` 逾時的句子沒有測試釘住確切文字 | 同上，在既有測試補斷言 |
| client 斷線後 hyper 丟掉 body，stream 尾端的 audit 與 memory 寫入就不會執行（第一輪之前就是這個結構，reviewer 只靠讀碼判斷） | 範圍外，列為後續項目 |


## T04-EVIDENCE

### 呼叫端量測（第 3 項）

| 名稱 | 正式程式的呼叫端 | 處置 |
|---|---|---|
| `run_agent_turn` | 0（只有 `runtime/turn.rs` 自己的測試） | 刪除 |
| `AgentPort` | 2，都是 dummy：`server/handler.rs` 的 `UnusedAgentPort`（`run_chat_stream`、`run_chat_completions` 各一），只為了填 `AgentTurnDeps.agent`；`plan_stream_turn` 從不讀它。`LlmAgentPort` 從未被建構 | 刪除，連同 `AgentTurnDeps.agent` 與 `UnusedAgentPort` |
| `TurnEvent` | 2，都是 no-op：上面兩處的 `emit_noop` 閉包，填 `AgentTurnDeps.emit`；`plan_stream_turn` 從不呼叫它 | 刪除，連同 `TurnEmit`、`AgentTurnDeps.emit` |
| 只被它們用到的 | `AgentTurnOutcome`、`stream_agent_response`、`llm_event_to_turn_frame`、`schema::AgentTurnFrame` | 刪除 |

`runtime/turn.rs` 測試 23 支：刪 8（7 支只釘被刪的迴圈：`maps_llm_events_to_runtime_frames`、`clear_frame_clears_buffer`、`tool_frames_are_audited`、`upstream_error_always_fails_truncation_aborts`、`streams_intent_resolved_then_tokens_then_done`、`an_upstream_error_frame_emits_the_sealed_fault_and_a_rejection_its_code`、`rest_consumes_same_turn_with_noop_emit`；1 支與既有 `plan_refuses_off_topic_input` 重複：`refusal_does_not_call_upstream`）／改接 10（9 支改接 `plan_stream_turn`：`prompt_injection_is_refused_and_audited`（原 `…_without_calling_upstream`）、`prompt_injection_refusal_is_not_persisted_to_memory`、兩支 `llm_normalizer_*`、`rejected_request_is_audited`、`memory_disabled_uses_client_history`、`memory_enabled_injects_context_and_clears_upstream_history`、`authorized_memory_context_drops_revoked_topics_and_audits_the_count`、`memory_scope_uses_actor_key_so_same_session_cannot_cross_users`；1 支改接 handler：`disclaimer_is_prepended_before_agent_tokens` → `server::handler::tests::agent_stream_streams_the_disclaimer_before_the_pipeline`）／保留 5（兩支 memory replay、三支 `plan_*`）。新增 1：`an_off_scope_refusal_is_persisted_to_memory`。`memory_enabled_…` 原本最後一段「回答後寫入記憶」是迴圈的行為；正式路徑由 `server::handler::tests::ss_chat_two_turn_memory_survives_the_replay_filter` 釘住。

### legacy 洩漏測試 → 正式路徑的對應（第 4 項）

| 刪除的測試 | 同一性質在正式路徑由誰釘住 |
|---|---|
| `mcp_error_taint::the_legacy_loop_tool_message_leaks_nothing`（Gone／500／SessionLost） | 模型看到的 tool message 就是 `McpTool` 的 `Rejected.reason`：`connection_refused_after_the_handshake_leaks_nothing`、`http_500_leaks_nothing`、`a_lost_session_leaks_nothing`（`tool_level` 檢查 reason 與 log 對應）；經過 handler：`an_unreachable_mcp_leaks_nothing_into_the_sse_error_frame_or_audit`、`an_http_500_leaks_nothing_into_the_sse_error_frame_or_audit`（`assert_handler_run_clean` 檢查 model tool messages） |
| `mcp_error_taint::the_legacy_loop_shows_the_model_a_json_rpc_error_message` | `a_json_rpc_error_message_reaches_the_model_truncated_and_never_the_agent_error`、`a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact` |
| `tests/llm_connector.rs::live_generates_markdown_via_mcp`（`#[ignore]`，需真上游） | 沒有離線對應；live 模式改由 `runtime::eval::runner::tests::live_mode_runs_the_production_pipeline_with_the_operators_tools` 在 stub 上釘住，真上游的人工驗證仍是使用者的後續項目 |
| `llm_connector::agent` 單元測試 12 支（tool-call 組裝、參數解析、finish reason） | 只釘被刪的迴圈，沒有對應；正式路徑的 LLM adapter 有 `agent::llm` 自己的測試 |
| eval live 失敗（新增） | `runtime::eval::runner::tests::a_failing_mcp_tool_fails_the_case_with_only_the_code_and_ref`、`a_failing_llm_fails_the_case_with_only_the_code_and_ref` |

### Gate

```
### exit=0 :: cargo fmt -- --check
### exit=0 :: cargo clippy --offline --all-targets --all-features -- -D warnings
test result: ok. 423 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
### exit=0 :: cargo test --offline
### exit=0 :: cargo run --offline --bin eval -- --pipeline-only
### exit=0 :: cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
### exit=0 :: bash scripts/check-doc-links.sh
### exit=0 :: bash .agent/skills/_shared/scripts/work-items.sh check
### exit=0 :: python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan
### stability :: 10/10 green
### GATE PASS
```

### T04 編排者複驗（2026-12-07）

- 共用 gate（`gate.sh`，含 lib 套件 10 次、6 個平行）在 T04 的樹上：fmt、clippy、`cargo test --offline`（lib 423、doctest 52）、兩支 eval、文件連結、work-item 與 plan 檢查全部 exit 0，穩定性 10/10，`### GATE PASS`。
- 編排者逐行讀過正式程式的差異（`appstate.rs`、`handler.rs`、`runtime/eval/runner.rs`、`bin/eval.rs`、`turn.rs` 的非測試部分）。淨變動 −1,416 行。
- 接受的偏離：整個 `llm_connector` 模組刪除（`build_client` 只有被刪的迴圈在用）；`run_agent_turn`、`AgentPort`、`TurnEvent` 沒有正式呼叫點，一併刪除，釘住 prelude 行為的 10 支測試改掛到 `plan_stream_turn` 或 handler；新增 `AppState::without_identity`（給不服務 HTTP 的 eval 用，權限 provider 拒絕所有 token）與 `pub(crate) handler::agent_stream_turn`；live eval 的合成身分是固定常數 `LIVE_EVAL_PERMISSION_CODES`。
- 這個 commit 同時帶 T03 的三項收尾修正（見上一節的表）。
- 審查（兩位全新 reviewer，一輪）與 mutation 的結果記在 `plan/journal.md`，修正以後續 commit 疊上。


## T05-EVIDENCE

### 規則 → 測試

| 規則 | 測試 |
|---|---|
| 至少宣告一台 | `mcp_topology::tests::no_declared_server_is_an_error` |
| server 名：小寫英數與單底線、字母開頭、不以 `_` 結尾、不含 `__`、≤ 16 | `server_names_follow_the_rule`、`an_invalid_server_name_names_only_that_declaration` |
| `url_env` 以 `_MCP_URL`、`token_env` 以 `_MCP_TOKEN` 結尾、大寫 | `variable_names_must_carry_their_suffix` |
| 兩個宣告不得共用變數 | `two_declarations_may_not_share_a_variable` |
| 宣告了、URL 沒設（或空白、非 UTF-8、非 http(s)） | `declared_with_its_url_unset_names_that_server_and_variable_only`、`a_blank_url_is_unset`、`a_non_unicode_url_names_its_server_and_variable`、`a_url_that_is_not_http_names_its_server_and_variable_and_not_its_value` |
| 宣告了 `token_env` 就必須有值、可印 ASCII 無空白 | `a_declared_token_env_must_be_set`、`a_token_with_a_space_or_a_non_ascii_character_is_rejected_without_echoing_it` |
| token 有設、沒有宣告用到（D2） | `a_token_no_declaration_uses_is_an_error_naming_only_it` |
| URL 有設、沒有宣告用到（D2、D3） | `a_url_no_declaration_uses_is_an_error_naming_only_it`、`unused_mcp_variables_are_recognised_by_suffix_in_any_case_unless_blank` |
| 訊息只點名出錯的 server／變數、不帶值（D3） | 以上每支的 `assert_names_only` |
| 出貨 config 只宣告 `datacenter`／`DATACENTER_MCP_URL` | `the_shipped_config_declares_only_datacenter_on_its_existing_variable` |
| `Endpoint`、`BearerToken`、`EnvView` 的 `Debug` 不帶值 | `debug_output_carries_no_url_or_token` |
| D8：`tools/list` 不回應 → 時限到時 `NotReady`（記憶體 stub、暫停時間） | `mcp_fleet::tests::a_tools_list_that_never_answers_fails_start_at_the_deadline` |
| X6：兩台都掛 → 一個時限；兩台各 60 % → 並行才過 | `two_hung_servers_fail_start_after_one_deadline_not_two`、`servers_start_concurrently_so_two_slow_ones_fit_one_deadline` |
| 部分失敗：第二台握手失敗，第一台的 session 被 `DELETE`；錯誤只點名第二台 | `a_failed_handshake_closes_the_sessions_that_opened_and_names_only_its_server` |
| 關閉有界（失敗路徑與 `shutdown`，各自並行） | `closing_after_a_failure_is_bounded_when_a_server_hangs_on_close`、`shutdown_closes_every_server_concurrently_each_bounded` |
| token 只送到自己那台；沒有 `token_env` 的那台收不到 `Authorization` | `the_token_goes_to_its_own_server_only` |
| 跨 origin redirect 不帶 token（同 origin 的對照組帶） | `a_cross_origin_redirect_does_not_carry_the_token` |
| token 不在任何 log、錯誤、`Debug` | `the_token_is_in_no_log_line_error_or_debug_output`；既有汙點測試（`mcp_error_taint`、handler 三個出口、audit）改用帶 bearer marker 的連線並檢查它 |
| 4(a)：`[mcp].tool_call_timeout_ms` 到達 fleet 時限與每個 handle | `boot::tests::the_configured_call_timeout_reaches_the_fleet_deadline_and_every_handle` |
| 4(b)：binary 的 filter 就是 `default_log_directives` | `logging::tests::the_binaries_filter_is_the_default_directives_when_rust_log_is_unset`、`rust_log_replaces_the_default_and_a_bad_one_falls_back_to_it` |
| 暫時的單台檢查（T06 刪） | `boot::tests::boot_rejects_more_than_one_server_until_multi_server_routing_exists` |

### `--config`（Q2）

`src/main.rs` 的 `Cli` 有 `--config <path>`（預設 `config/config.toml`，沒有 env fallback），`AppConfig::load(&cli.config)` 讀它，所有相對路徑以該檔所在目錄解析；`Dockerfile` 的 `CMD` 也明寫 `--config config/config.toml`。所以「沒有其中一台的環境換一份 config」不需要新機制。eval CLI 沒有對應的旗標：`runner.rs` 寫死 `config/config.toml`（live 模式也是）。

### identity commit `3d13a3c` 的衝突

把 `3d13a3c` 對 `appstate.rs`、`config.rs`、`server/handler.rs` 的 patch 套到 HEAD 與 T05 的樹：`git apply --check` 在兩邊同樣於 `appstate.rs:355`、`config.rs:1084`、`handler.rs:35` 失敗（T01–T04 造成），`patch --dry-run` 在兩邊全部 hunk 都套得上。T05 在這三個檔的改動（`McpConfig.servers` 與 `McpServerConfig`、刪 `load_mcp_url`、`without_identity` 改 `pub(crate)`、`handler.rs` 測試區兩支測試）沒有新增衝突 hunk。

### Gate

```
### exit=0 :: cargo fmt -- --check
### exit=0 :: cargo clippy --offline --all-targets --all-features -- -D warnings
### exit=0 :: cargo test --offline
### exit=0 :: cargo run --offline --bin eval -- --pipeline-only
### exit=0 :: cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
### exit=0 :: bash scripts/check-doc-links.sh
### exit=0 :: bash .agent/skills/_shared/scripts/work-items.sh check
### exit=0 :: python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan
### stability :: 10/10 green
### GATE PASS
```

### T05 編排者複驗（2026-12-07）

- 共用 gate（`gate.sh <worktree> <target> 10`）在未 commit 的 T05 樹上：fmt、clippy、`cargo test --offline`、兩個 eval、doc link、work-items、planctl 全部 `exit=0`，lib 穩定性 10/10，`### GATE PASS`。
- 逐行讀過的 production 差異：`mcp_topology.rs`、`mcp_fleet.rs`、`boot.rs`、`mcp_client.rs`（`open`／token header／`list_tools_unbounded`）、`main.rs`、`logging.rs`、`runner.rs` 的 live 路徑與 `read_sse_turn`。設計照 brief：一個啟動期限、失敗時關掉已開的 session、錯誤只帶 server 名稱與 error ref、token 先替換再進 `log_detail`。
- 找到一項要在修正輪處理：`src/bin/eval.rs` 的 `init_live_logging` 仍是自己的一份 filter，沒有改用 `logging::init`，`logging.rs` 上「兩個 binary 都呼叫這個」的註解因此不成立（T04 的 cargo-mutants 也顯示把這個函式換成 `()` 沒有測試會失敗）。
- T04 diff 的 cargo-mutants（52 個）在寫這段時還沒跑完（已跑 33 個）：目前存活的都在 eval 報表（`init_live_logging`、`provenance` 欄位、延遲與 token 加總、舊的 `refused || infer_refusal`）。其中 `||` 那一行已被 T04 收尾改寫；其餘併入 T05 修正輪的測試補強。最終數字記在 journal。

## T06-EVIDENCE

### 刪除名稱的 grep（`src tests examples config scripts Cargo.toml`）

| 名稱 | 命中 |
|---|---|
| `list_openrouter_tools` | 0 |
| `from_peer_for_tests` | 0 |
| `MultipleServers` | 0 |
| `ALL_MCP_TOOLS` | 0 |
| `TEMPORARY(T06)` | 0 |
| `validate_insight_grants`、`validate_ss_chat_grants` | 0 |
| `reject_unadvertised`、`default_fetcher_grant`、`SS_FETCHER_TOOLS` | 0 |
| `expand_grant` | 0 |
| `list_failure` | 0 |
| `BootedMcp` 的 `mcp`／`tools`／`instructions` 欄位 | 0 |

`docs/`（非本任務可改的敘述文件）仍有：`list_openrouter_tools` 10、`expand_grant` 10、`from_peer_for_tests` 3、`validate_ss_chat_grants` 2、`default_fetcher_grant` 2、`validate_insight_grants` 1。

### 每檔改名數（`\bTOOL\b` → `datacenter__TOOL`，內建 `emit_*` 不動）

| 檔案 | 改名 |
|---|---|
| `config/config.toml`（非註解行） | 43 |
| `config/prompt_guide/ss_fetcher_system.md` | 24（另把「prefixed `ss_`」改成「named `datacenter__ss_*`」） |
| `config/prompt_guide/ss_report_composer_system.md` | 8 |
| `config/prompt_guide/greeting_fetcher_system.md` | 5 |
| `config/prompt_guide/ss_analyst_system.md` | 2 |
| `config/prompt_guide/analyst_system.md` | 1 |
| `config/prompt_guide/greeting_analyst_system.md` | 1 |
| `config/prompt_guide/report_composer_system.md` | 1 |
| 其餘 7 個 prompt（`agent_system`、`charter_system`、`fetcher_system`、`greeting_user`、`report_analyst_system`、`ss_charter_system`、`ss_report_analyst_system`） | 0 |
| `config/report_template/ss_report.html` | 0：19 處都是註解與畫面上的 section 標籤，不給模型看，也不是 artifact key |
| `config/mcp-config.toml` | 0：上游 datacenter-mcp 的 endpoint 對照，是 wire name |
| `config/runtime/*`、`config/runtime/evals/*` | 0（沒有工具名） |

### 規則 → 測試

| 規則 | 測試 |
|---|---|
| 內建名稱不含 `__` | `tool_catalog::tests::builtin_names_never_contain_the_prefix_separator` |
| 第一個 `__` 切開；wire name 可含 `__` | `a_prefixed_name_splits_at_its_first_separator`、`a_wire_name_containing_the_separator_routes_by_the_first_one`、`boot::tests::two_servers_boot_into_one_catalog_and_each_name_reaches_its_own_server` |
| 前綴名 > 64 字元不收、記 log | `a_prefixed_name_longer_than_64_characters_is_not_admitted` |
| 字元集外不收、log 經 sanitiser 轉義 | `a_name_outside_the_function_name_charset_is_rejected_and_logged_escaped` |
| 同一台列兩次只收一次 | `a_name_listed_twice_by_one_server_is_admitted_once` |
| D10：上游的 `emit_chart` 是 `x__emit_chart`，內建永遠是內建 | `an_upstream_emit_chart_is_prefixed_and_never_the_builtin`、`agent::wiring::tests::a_builtin_name_is_always_the_builtin_even_when_a_server_advertises_it` |
| 碰撞：兩台同名各自收到自己的呼叫 | `two_servers_with_the_same_tool_name_each_get_their_own_calls`、`an_mcp_grant_is_named_and_keyed_by_its_prefixed_name_and_routes_to_its_server` |
| wire 上只有 server 自己的名字（stub 收到前綴名就讓測試失敗） | `a_stub_sent_a_prefixed_name_fails_the_test`、`the_sse_tool_call_frame_is_prefixed_and_the_wire_name_is_bare` |
| SSE `tool_call` frame 帶前綴名 | `the_sse_tool_call_frame_is_prefixed_and_the_wire_name_is_bare` |
| 一個請求一份 snapshot；換版不影響已取的 | `a_taken_snapshot_survives_a_newer_publication` |
| conventions 依 server 名排序串接 | `conventions_are_each_servers_instructions_joined_in_name_order` |
| 靜態檢查：server 名 | `an_invalid_server_name_fails_the_static_check` |
| 靜態檢查：沒有萬用字元（`*`、`server__*`、`server__x*`） | `a_wildcard_of_any_kind_fails_the_static_check` |
| 靜態檢查：非內建必須帶前綴 | `an_unprefixed_name_fails_the_static_check` |
| 靜態檢查：前綴必須是宣告的 server | `a_prefix_that_is_no_declared_server_fails_the_static_check` |
| 靜態檢查：`[ss_chat.grants].fetcher` 不可空 | `an_empty_ss_chat_fetcher_grant_fails_the_static_check` |
| 靜態檢查：內建不需前綴；每張清單都檢查且以 config 名點名 | `a_builtin_needs_no_prefix`、`every_grant_list_is_checked_and_named` |
| 出貨 grants 通過 | `the_shipped_grants_pass_the_static_check`、`config::tests::the_shipped_ss_fetcher_grants_name_only_ss_tools` |
| 靜態檢查在 topology 與連線之前 | `boot::tests::the_static_grant_check_runs_before_the_topology_or_any_connect` |
| 沒有預設 grant：四個 grants 段都必填 | `config::tests::every_grant_section_is_required` |
| granted 但未 advertise → boot 中止，點名 server 與 tool，已開的 session 關閉 | `boot::tests::a_granted_tool_the_server_did_not_advertise_aborts_boot`、`a_granted_tool_the_server_did_not_advertise_is_reported_by_config_names` |
| grant 不在 catalog → pipeline 建不起來 | `agent::wiring::tests::a_grant_missing_from_the_catalog_fails_to_build` |
| eval live 與 main 同一條 boot 路徑、工具依權限收窄 | `runtime::eval::runner::tests::live_mode_runs_the_production_pipeline_with_the_operators_tools`、`live_mode_narrows_the_tools_to_the_permission_set` |
| tools/list 錯誤有型別（不是 anyhow） | `ListToolsError`；`mcp_error_taint::tools_list_the_server_never_answers_ends_at_the_callers_bound` |

### T05 收尾 → 測試

| 項目 | 測試 |
|---|---|
| A(1) 啟動時 `tools/list` 回 `400 text/plain` 回聲 | `mcp_fleet::tests::a_failed_tools_list_echoing_secrets_logs_none_of_them` |
| A(2) discover／initialize 回 `200 application/json` 非 JSON-RPC 回聲 | `a_failed_handshake_echoing_secrets_logs_none_of_them` |
| B `InvalidVariableName` 不帶值 | `mcp_topology::tests::an_invalid_variable_name_does_not_echo_what_was_written` |
| C URL 帶 userinfo → `InvalidUrl` | `a_url_with_userinfo_is_rejected` |
| D listing 中的 session 在期限時被關 | `mcp_fleet::tests::a_session_listing_at_the_deadline_is_closed` |
| D 握手掛住 → 一個期限 `NotReady` | `a_hung_handshake_is_not_ready_at_the_deadline` |
| D token 替換（原文與 percent-encoded） | `failure_detail_replaces_the_token_raw_and_percent_encoded` |
| D `SharedVariable`（token 對 token；URL 對 token 由字尾規則先擋）、`role`、`NotUnicode`（token） | `a_variable_shared_as_url_and_token_or_as_two_tokens_is_rejected`、`variable_names_must_carry_their_suffix`、`a_non_unicode_token_names_its_server_and_variable` |
| D `read_sse_turn`：空 body、`intent.resolved` 前的 `error` 不算拒答 | `a_stream_without_a_terminal_frame_is_a_failure`、`an_error_before_the_intent_is_a_failure_not_a_refusal` |

A、B、C 與 `an_error_before_the_intent_…` 沒有修正會失敗；D 其餘是護欄（修正前就成立）。A 的兩支在把 `connect_log_detail` 換回 `format!("{err:#}")`、`log_detail_of` 換回 `format!("{err}")` 時都失敗（`rmcp::` 出現在 log 行）。

### Gate

```
### exit=0 :: cargo fmt -- --check
### exit=0 :: cargo clippy --offline --all-targets --all-features -- -D warnings
### exit=0 :: cargo test --offline
### exit=0 :: cargo run --offline --bin eval -- --pipeline-only
### exit=0 :: cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
### exit=0 :: bash scripts/check-doc-links.sh
### exit=0 :: bash .agent/skills/_shared/scripts/work-items.sh check
### exit=0 :: python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan
### stability :: 10/10 green
### GATE PASS
```

### T06 編排者複驗（2026-12-07）

- 共用 gate（`gate.sh <worktree> <target> 10`）在未 commit 的 T06 樹上：fmt、clippy、`cargo test --offline`（lib 496）、兩個 eval、doc link、work-items、planctl 全部 `exit=0`，lib 穩定性 10/10，`### GATE PASS`。
- 逐段讀過的 production 差異：`tool_catalog.rs` 全檔、`boot.rs`、`main.rs`、`agent/tools.rs`、`agent/wiring.rs` 的 `build_chat_pipeline`／`compose_fetcher_instruction`／`build_stage_tools`／`build_tool`、`server/authz.rs`、`config/config.toml`、`mcp_fleet.rs` 與 `mcp_client.rs::connect_log_detail`（T05 修正輪）。
- 觀察：授權不再需要上游廣告的清單（`expand_grant` 的 `advertised` 參數拿掉），符合 5.5「權限只看 Falcon 權限與 config」；出廠設定原本就是明列清單，這次只是加前綴；啟動失敗的 log 改走白名單，沒審過的錯誤種類一律「text withheld」。
- 與 brief 不同而接受的三處：SS 的預設 grant 是刪掉而不是改名（Q1：沒有預設 grant，四個 grants 區段都變必填）；`ss_report.html` 與 `mcp-config.toml` 不改名（模型看不到／是上游自己的線上名稱）；audit 沒有任何欄位帶工具名（`ToolCalled`／`ToolResult` 從未被發出）。

## T07-EVIDENCE

### grep（非測試程式碼，`src/`）

| 字串／名稱 | 次數 | 位置 |
|---|---|---|
| `"# MCP server conventions"` | 1 | `agent/toolset.rs` `CONVENTIONS_HEADER` |
| `"## Per-turn tool grant"` | 1 | `agent/toolset.rs` `GRANT_HEADER` |
| ``"## Server `…`"`` 歸屬標題 | 1 | `agent/toolset.rs` `server_heading` |
| `granted data tools: ` | 1 | `StageToolset::grant_sentence` |
| `build_stage_tools`／`build_tool`／`code_tool`（wiring）／`compose_fetcher_instruction`／`compose_with_mcp`／`ToolCatalog::conventions_text` | 0 | 已刪 |
| `StageToolset::resolve` | 7 | `wiring.rs`：每個帶工具的 stage 一次（chat 2、report 2、ss_report 2、greeting 1） |
| `dedup_grant` | 1 定義 + 1（`resolve` 內）+ 4（`server/authz.rs`，授權收窄，不產生 prompt 或 tool array） | |

### 出貨單台 config 的 fetcher prompt 尾段（前／後）

前（T06）：

```
## Per-turn tool grant
For this turn you may call only these granted data tools: `datacenter__bill_revenue`, …. Fetch only what the question needs; never call a tool that is not listed.

# MCP server conventions (apply to all tools)
<datacenter 的 instructions 原文>
```

後（T07）：

```
## Per-turn tool grant
For this turn you may call only these granted data tools: `datacenter__bill_revenue`, …. Fetch only what the question needs; never call a tool that is not listed.

# MCP server conventions
## Server `datacenter`
The conventions below come from MCP server `datacenter`. Its tools carry the `datacenter__` prefix here; the text below names them without it. Its tools you hold this turn: `datacenter__bill_revenue`, ….

<datacenter 的 instructions 原文>
```

### 規則 → 測試

| 規則 | 測試（變異） |
|---|---|
| 任意 grant 子集：prompt 出現的工具名都在 tool array；array 的每支都在 grant 句；server 標題與原文只在它有工具在場時出現，標題只列它在場的工具 | `agent::toolset::tests::every_name_the_prompt_shows_is_in_the_array_for_every_grant_subset`（窮舉 4 種 conventions 組合 × 32 子集 × 3 種排列 × 2 種 task；拿掉 `conventions_block` 的 `held` 過濾即失敗） |
| 真的 `build_insight_pipeline` stage：沒有工具在場的 server，標題與 conventions 不出現；charter 只拿內建時沒有 conventions | `agent::wiring::tests::a_built_stage_shows_only_the_conventions_of_servers_it_holds_tools_of`（同上變異失敗） |
| header／歸屬標題的確切字串（兩台、一個 stage） | `agent::toolset::tests::the_rendering_for_one_stage_over_two_servers_is_exact`（改任一 header 字串即失敗） |
| 單台也有歸屬標題，原文不改 | `agent::toolset::tests::a_single_server_gets_the_attribution_heading` |
| 沒送 conventions 的 server、只有內建的 stage：沒有區塊、instruction 不變 | `agent::toolset::tests::servers_without_conventions_and_builtin_only_stages_get_no_block` |
| grant 句只列本輪工具、空 grant 的句子、報表 sweep（重複只算一次） | `the_grant_sentence_lists_only_the_effective_grant`、`a_report_turn_orders_the_fetcher_to_sweep_every_granted_tool` |
| 內建名永遠是內建；MCP 工具以前綴名命名、key、路由到自己的 server；目錄沒有的名字解析失敗 | `a_builtin_name_is_always_the_builtin_even_when_a_server_advertises_it`、`an_mcp_grant_is_named_and_keyed_by_its_prefixed_name_and_routes_to_its_server`、`a_grant_missing_from_the_catalog_fails_to_resolve` |

### T06 收尾（同一棵樹）

| 項目 | 修正 | 測試（拿掉修正即失敗，已逐條實跑） |
|---|---|---|
| A 空的 `[ss_report.grants].fetcher` | `GrantError::EmptySsChatFetcher` → `EmptyFetcher { list }`，同一條規則套兩個 fetcher | `tool_catalog::tests::an_empty_ss_report_fetcher_grant_fails_the_static_check` |
| B `emit_ss_report` schema 用原名 | `ss_report.rs` doc comment 13 處改成 `datacenter__ss_*` | `tool_catalog::tests::builtin_schemas_name_data_tools_only_by_their_prefixed_names`（修正前失敗於 `ss_sunshine_hours`） |
| C token 字元集 | RFC 6750 `b64token`（`is_b64token`） | `mcp_topology::tests::a_token_with_a_space_or_a_non_ascii_character_is_rejected_without_echoing_it`（加 `"`、`\`、空白、`tok=en`）、`a_jwt_or_base64_token_is_accepted` |
| D `registered as MCP client` | `server`／`version` 走 `?log_field` | `mcp_error_taint::the_registered_line_escapes_the_upstreams_name_and_version` |
| E `/ss-report` 真的叫 MCP | 只加測試 | `tool_catalog::tests::ss_report_calls_every_granted_tool_by_wire_name_and_frames_it_prefixed`（advertised 換成 `&[]` 即失敗） |
| F authz 清單打錯字 | 只加測試 | `tool_catalog::tests::a_typo_in_an_authz_list_is_reported_naming_that_list` |
| G 收錄字元集／重複的 log／只有密碼的 userinfo | 只加測試 | `a_non_ascii_alphanumeric_name_is_not_admitted`、`a_name_listed_twice_by_one_server_is_admitted_once`（斷言 log）、`a_url_with_userinfo_is_rejected`（加 `https://:pw@…`） |
| H 啟動失敗 log、關閉失敗 log、單一期限 | 關閉失敗的 warn 抽成 `log_close_failure` | `mcp_fleet::tests::a_start_failure_message_is_logged_as_one_escaped_line_with_urls_redacted`、`a_close_failure_is_logged_as_one_escaped_line_with_urls_redacted`、`the_start_deadline_is_not_restarted_when_a_server_finishes` |

### Gate（T07 + T06 收尾，lib 509）

```
### exit=0 :: cargo fmt -- --check
### exit=0 :: cargo clippy --offline --all-targets --all-features -- -D warnings
### exit=0 :: cargo test --offline
### exit=0 :: cargo run --offline --bin eval -- --pipeline-only
### exit=0 :: cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
### exit=0 :: bash scripts/check-doc-links.sh
### exit=0 :: bash .agent/skills/_shared/scripts/work-items.sh check
### exit=0 :: python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan
### stability :: 10/10 green
### GATE PASS
```

### T07 編排者複驗（2026-12-07）

- 共用 gate（`gate.sh <worktree> <target> 10`）在未 commit 的 T07 樹上：fmt、clippy、`cargo test --offline`（lib 509）、兩個 eval、doc link、work-items、planctl 全部 `exit=0`，lib 穩定性 10/10，`### GATE PASS`。
- 逐行讀過：`agent/toolset.rs` 全檔、`wiring.rs` 的七個 `StageToolset::resolve` 呼叫點、T06 修正輪的 `is_b64token`、`EmptyFetcher`。
- 觀察：conventions 區塊在渲染時才由這個 toolset 持有的工具決定，沒有工具的 server 不會出現；charter 與 composer 只持有內建工具，prompt 與改動前相同；fetcher 的 conventions 標題多了一段 server 歸屬說明（模型看到的文字有變，列入請使用者確認的項目）。

## T08-EVIDENCE

規則 → 測試（每條都以手改 mutation 確認會失敗，見最後一欄）

| 規則 | 測試 | 怎麼確認會抓到 |
|---|---|---|
| 降級開機：到時限即服務、已就緒的可用 | `mcp_fleet::tests::degraded_start_serves_the_ready_server_at_the_deadline_and_recovers_the_other`、`source_availability::a_request_needing_a_down_server_is_source_unavailable_and_recovers_without_restart` | 斷言 elapsed 在 [deadline, 3×deadline) 與 datacenter 被呼叫 |
| 需要未就緒 server → 503 `upstream.source_unavailable`（兩條路由、audit、log 有 ref/server/tool） | 同上、`a_granted_tool_that_disappears_on_refresh_is_source_unavailable_and_logged` | 斷言 status、body 形狀、audit code ∈ `StableCode::ALL` |
| 權限先於可用性 | 同上（無 opperf 時 eng 仍 down → `authz.insufficient`） | mutant「先查 intent 工具可用性」→ 503，測試失敗 |
| 恢復不需重啟 | 同上（eng 改回應後下一個請求成功、eng 被呼叫） | — |
| 一個請求一份快照 | `source_availability::a_snapshot_published_mid_request_does_not_change_that_request` | mutant：`authorize_agent_route` 或 `select_pipeline` 改讀 `state.tool_catalog()` → 503，失敗 |
| nudge 合併：十個並發失敗 → 一次 probe | `mcp_fleet::tests::ten_concurrent_failing_calls_trigger_exactly_one_probe` | 拿掉 `ProbeSignal::nudge` 的 generation 檢查 → 10 次 list |
| backoff 指數到上限 | `retries_back_off_exponentially_up_to_the_configured_cap`（paused time） | 逐點斷言 connects 次數 |
| list_changed / 定期刷新 / probe 失敗 | `a_list_changed_notification_publishes_the_new_tool_list_and_logs_the_difference`、`the_periodic_refresh_picks_up_a_silent_tool_change`、`a_failed_probe_makes_the_server_unavailable_until_it_lists_again` | — |
| 重試不堆積握手（item 3，真 socket） | `retries_never_stack_handshakes_on_a_server_that_never_answers`、`a_handshake_answered_after_the_deadline_is_adopted_not_abandoned` | mutant「每次 attempt 在 call timeout 放棄」→ initializes 10，失敗 |
| 關機順序：先停 supervisor，再逐一有界關 session | `shutdown_stops_the_supervisor_then_closes_each_session_bounded` | 斷言 DELETE==1、關閉有界、之後無重試 |
| `/ready` 預設與 strict、只用 config 名稱、壞參數 400 | `source_availability::ready_reports_each_server_and_strict_requires_every_granted_tool` | — |
| 授權拒答不讀快照前即決定；未廣告的 grant 不再中止開機 | `boot::tests::a_granted_tool_the_server_did_not_advertise_is_logged_not_fatal`、`tool_catalog::tests::a_granted_tool_the_snapshot_lacks_is_reported_with_its_server_and_cause` | — |
| taint：新 code 的固定句子 | `fault_taint` golden sentence、`every_pipeline_construction_site_fails_sealed_and_leaks_nothing` | — |

新 config key：`[mcp].retry_backoff_max_ms`（預設 30000）、`[mcp].refresh_interval_ms`（預設 300000）。開機時限仍是 `tool_call_timeout_ms`。

### Gate（T08 + T07 收尾，lib 528）

```
### exit=0 :: cargo fmt -- --check
### exit=0 :: cargo clippy --offline --all-targets --all-features -- -D warnings
### exit=0 :: cargo test --offline
### exit=0 :: cargo run --offline --bin eval -- --pipeline-only
### exit=0 :: cargo run --offline --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
### exit=0 :: bash scripts/check-doc-links.sh
### exit=0 :: bash .agent/skills/_shared/scripts/work-items.sh check
### exit=0 :: python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan
### stability :: 10/10 green
### GATE PASS
```

### T08 編排者複驗（2026-12-07）

- 共用 gate（`gate.sh <worktree> <target> 10`）在未 commit 的 T08 樹上（含 T07 審查收尾）：fmt、clippy、`cargo test --offline`、兩個 eval、doc link、work-items、planctl 全部 `exit=0`，lib 穩定性 10/10，`### GATE PASS`。
- 逐行讀過正式程式的差異：`mcp_fleet.rs` 全檔（supervisor）、`mcp_client.rs` 的 `ProbeSignal` 與 `ClientEvents`、`server/authz.rs` 的 `decide`、`server/handler.rs` 的三個授權入口與 `/ready`、`tool_catalog.rs` 的 `missing`／`assemble`／`log_changes`、`boot.rs`、`main.rs`、`fault.rs`、`mcp_topology.rs` 的 token 字元集。`agent/wiring.rs` 只有測試變動。
- 觀察：
  - 權限判斷（`authorize_pipeline`、`authorize_ss_chat`）不再接觸目錄；可用性只在 `decide` 裡、而且只對已經允許的請求查。SS 路由原本「缺工具就悄悄把 grant 變窄」的行為消失，改成 503。
  - 新代碼 `upstream.source_unavailable` 是 `FaultCode` 的第四個值，句子是 `&'static str`；缺的工具與 server 只進 log（`seal` 的 detail，都是 config 名稱）。
  - supervisor 不放棄握手：每次 connect 是獨立 task、同一台同時只有一個；代價是用 keep-alive 撐住握手的 server 會一直是 unavailable，直到那次嘗試結束（已寫在模組文件與 CHANGELOG）。
  - 交給 reviewer 特別確認的兩點：probe 失敗後「立刻重連並把 backoff 重設」，加上 `list_changed` 不合併，壞掉或惡意的上游能不能讓 supervisor 連續重連或連續重列（每一輪至少一次網路往返，但沒有下限間隔）；`log_changes` 把新增與移除的工具名整批放進一行（名字已過字元集與 64 字上限，數量沒有上限）。
  - 本機既有的 `datacenter-mcp` 執行檔只廣告六個 starcharger 工具、沒有 `ss_*`：T08 之前這會讓開機中止，現在開機成功、`/ready?strict=true` 回 503、SS 路由回 `upstream.source_unavailable`。本機端到端驗證會用到這個行為。

### T08 修正輪與 T09 合併後的編排者複驗（2026-12-07）

T08 的修正輪由 T08 的執行者在獨立 worktree 做（分支 `refactor/mcp-t8-review-fixes`，避免與 T09 互相覆蓋），T09 commit 之後 cherry-pick 到本分支。

- 修正輪的內容（兩項 reviewer A 的 Important 與 reviewer B 的八項未守住的行為）：
  - 探測（re-list）失敗與其他失敗一樣：先等目前的 backoff 再重連，backoff 加倍；只有就緒狀態維持滿 `retry_backoff_max_ms` 的 session 失敗時，backoff 才回到起點 `min(500 ms, 上限)`。
  - 同一台 server 的兩次探測至少相隔一個起始 backoff；這段時間內的探測請求不會遺失。
  - greeting 產生前先看 `insight_grants.fetcher` 的工具在這份目錄快照裡是否齊備；不齊就等目錄變更再試，每次嘗試只取一份快照（降級開機後 greeting 不再永遠缺席）。
  - 新測試：SS 兩條路由的可用性判斷與權限優先、SS 路由單一快照、探測中的 `list_changed`、探測失敗會關閉 session、只有連線或 session 類的失敗才 nudge、嚴格 `/ready` 對「沒有任何授權工具的不可用 server」、重連時機、關閉順序。
- 執行者回報的三個偏離，讀過後接受：關閉順序用真實 socket 的「DELETE 卡住」測試（drop 也是非同步關閉，in-process 分不出來）；`Drop` 的測試要同時拿掉「channel 關閉即停止」才會失敗；「每次 greeting 嘗試只取一份快照」由函式簽章（`build_one_greeting(state, &ToolCatalog)`）保證，沒有測試。
- 我自己讀過正式程式的差異（`mcp_fleet.rs` 的 `run`／`serve`、`server/greeting.rs` 的等待迴圈、`config.rs` 與 `config/config.toml` 的說明），沒有發現問題。
- 修正輪單獨的 gate（修正 worktree，沒有 `_shared` submodule，所以 work-items 與 planctl 兩步在那裡無法執行）：fmt、clippy、`cargo test --offline`（lib 539）、兩個 eval、doc link 都 `exit=0`，lib 穩定性 10/10。
- 合併：兩處文字衝突（`mcp_fleet/tests.rs` 兩邊各加測試，都保留；`server/greeting.rs` 的 `greeting.failed` 保留 T09 的 `log_detail` 寫法、放進修正輪的迴圈），一處語意衝突（T09 的 `the_greeting_the_pipeline_writes_is_the_one_served` 呼叫的 `build_one_greeting` 多了目錄參數，改成傳 `state.tool_catalog()`）。
- 合併後整棵樹的共用 gate（`gate.sh <worktree> <target> 10`，這次起多一步 `scripts/check-error-format.sh`）：fmt、clippy、`cargo test --offline`（lib 546）、兩個 eval、doc link、`check-error-format.sh`（0 筆）、work-items、planctl 全部 `exit=0`，lib 穩定性 10/10，`### GATE PASS`。（第一次跑在 clippy 就失敗——上面那處語意衝突；修掉後重跑。兩次執行有一段重疊、寫進同一份 log，通過的是修掉之後完整的那一次。）
- T09 的差異我讀過正式程式側（兩行 log 欄位改走 `log_detail`、CI job、`check-error-format.sh` 的範圍與自我測試、設定檔註解）與新增的測試；`docs/reference` 裡依修正輪規則預先寫的三段（`modules/mcp-client.md` 的探測失敗與 backoff、`endpoints/greeting.md` 的等待）對著合併後的程式核對過，一致。
- T07+T08 的 cargo-mutants（對 `cfe1831`）在第 46／187 個時因磁碟寫滿中斷：23 擋下、18 無法編譯、3 逾時（`ProbeSignal::requested`、`ProbeSignal::finish`、`Policy::initial_backoff`，測試卡住也算被發現）、2 漏（`BootedMcp::server_names`，T09 已補斷言；`ProbeSignal::begin` 換成空函式）。對最終樹重跑的範圍與結果另記在 `plan/journal.md`。

### 最終版的本機端到端實測（2026-12-07）

對合併後的 build（`4cdf5f8`），全部在 loopback、假資料：`datacenter-mcp` 執行檔（上游換成本機 stub）、假的 Falcon 後端、本機 `falcon-client`（另一個 worktree）、真的 LLM（OpenRouter 設定只餵給本機行程）。

- API 層：
  - 執行中把 MCP server 停掉：進行中的那個請求在串流裡以 `upstream.error` 結束（工具呼叫連續失敗）；之後 `/ready` 回 503、該 server `unavailable`；下一個請求在串流開始前回 `503 upstream.source_unavailable`。
  - 把 MCP server 開回來：supervisor 依 backoff 重連（log 上的重試間隔 0.5、1、2、4、8、16、30 秒），第一次 21 秒、第二次 10 秒後 `/ready` 回 200，同一個 agent 行程不重啟、下一個請求四個 stage 跑完。
  - MCP server 沒開就啟動 agent：2 秒內開始服務（連線被拒立刻失敗，不等開機期限），`/ready` 503、`/greeting` 503，log 三行 `greeting.deferred`；MCP server 開起來 16 秒後三行 `greeting.ready after waiting for MCP tools`，`/greeting` 回 200。
- 前端（內建瀏覽器操作 `falcon-client`）：營收問題跑完四個 stage、兩次工具呼叫，表格與圖都出來；MCP server 停掉後提問顯示「AI 助理服務暫時發生錯誤，請稍後再試。」與 Retry；開回來後按 Retry，同一題成功。
- 實測中的一次操作失誤：重啟本機 MCP server 時少帶了 `BIND_ADDR`／`BIND_PORT`，它用預設值綁在 `0.0.0.0:8000` 約一分鐘（只有 stub 的假資料、沒有憑證），發現後立刻停掉、改回 `127.0.0.1:8088`。
- 做完後五個本機行程都已停止，`falcon-client` worktree 裡被 `next dev` 改動的 `AGENTS.md` 已還原。

## T09-EVIDENCE

文件同步、不保證清單、第 12 節與附錄 B 的去向、錯誤格式化 ratchet、補的測試。只動測試、註解、文件與兩行 log 欄位的格式化（`greeting.failed`、`greeting: identity unavailable` 改走 `log_detail`；兩者輸出的只是 log 文字）。

### 新增的測試與殺掉的 mutant

每個 mutant 在工作樹的複本上套用、用獨立的 target 目錄並先 `cargo clean -p datacenter-agent`（共用 target 時 cargo 不重新編譯，第一次重跑因此無效，已重做）。

| 測試 | 釘住什麼 | mutant（全部被抓到） |
|---|---|---|
| `runtime::eval::runner::tests::a_frame_before_the_intent_does_not_start_the_pipeline` | `read_sse_turn` 的 `resolved` guard | guard → `true` |
| `mcp_topology::tests::the_process_view_holds_every_process_variable` | `EnvView::from_process` 讀到整份行程環境 | `from_process` → `Default::default()` |
| `mcp_topology::tests::an_invalid_variable_names_text_is_exact_for_both_roles` | `VarRole::key`／`suffix` 在錯誤字句裡 | `VarRole::key` 的 Token → `""` |
| `mcp_fleet::tests::a_fleet_errors_text_names_the_stage_the_servers_and_the_ref_exactly` | `FleetStage::as_str` 與 `FleetError` 全文 | `ListTools` → `""` |
| `boot::tests::two_servers_boot_into_one_catalog_and_each_name_reaches_its_own_server`（加斷言） | `BootedMcp::server_names`；第二台的授權工具不在 `missing` | `server_names` → 空 |
| `logging::tests::an_empty_rust_log_silences_every_line` | `RUST_LOG=""` 讓每一行消失、不退回預設 | 空字串 → 預設 filter |
| `agent::toolset::tests::the_tool_array_carries_each_upstream_description_and_schema` | 送給 LLM 的工具定義帶上游的 description 與 schema | `McpToolEntry::description` → `"xyzzy"`、→ `""`；`parameters` → `Null` |
| `server::route::tests::the_greeting_the_pipeline_writes_is_the_one_served` | greeting pipeline 寫的那句就是 `/greeting` 回的那句（本地 buffered `chat/completions` stub；`ScriptedChatCompletions` 只會串流，greeting 是 buffered） | `build_one_greeting` → `Ok(String::new())`、→ `Ok("xyzzy")` |
| `server::error` 兩對、`server::openai` 三對 `compile_fail` doctest | `ErrorBody`、`OpenAiError`、`OpenAiErrorBody` 外部不能 struct literal、不能改欄位 | 每支改成一般 doctest 確認只因私有性失敗：E0451（三支）、E0616（兩支） |

T08 留下的 shutdown 順序 lead：`sdA`（交換停止與關閉的順序）在 backoff 內是等價的，存活；`sdB` 被兩支 shutdown 測試抓到（`the ready session is closed`），不加測試。真正的順序反轉在 in-process 測試裡表達不出來。

`ToolCatalog::mcp_tool` 沒有 production 呼叫端（只有 `tool_catalog/tests.rs`），沒刪，列在不保證清單。

### 錯誤格式化 ratchet

- 腳本：`scripts/check-error-format.sh`（`--self-test` 15/15）。CI：`.github/workflows/runtime.yml` 的 `error-format-ratchet` job（先 self-test 再掃）。允許清單是空的。
- 第一次掃樹 2 筆，都以機械式修改移到 `log_detail` 後面（只改 log 文字）：`src/server/greeting.rs` 的 `error = ?e`（`greeting.failed`）、`src/server/handler.rs` 的 `error = ?err`（`PermissionsFailure` 是 unit-variant enum，輸出相同）。修後 0 筆。
- 種下的違規（附加到複本的 `src/agent/tools.rs` 與 `src/mcp_client.rs`）：

```
src/agent/tools.rs:1336: error formatted outside seal()/log_detail()/log_field(): {e:#}
src/mcp_client.rs:2708: error formatted outside seal()/log_detail()/log_field(): {err:?}
error-format ratchet: 2 hit(s); the allow-list is empty — move each into seal() or the log sanitiser
rc=1
```

- 範圍外、刻意不算的：`{s:?}`、`{expected:?}` 之類非錯誤名的 Debug；`%e`（Display）不在掃描範圍（例如 `ready()` 的 `warn!(error = %e, base_url = …)`）。

### 附錄 B 重跑

前八列全部變成「被抓到」或「已消失」，表在 `refactor-plan.md` 附錄 B 的新欄。D8（套在 `mcp_fleet.rs:615`）被 3 支抓到；N3 wiring（套在 `agent/toolset.rs:47` 的 `CONVENTIONS_HEADER`）被 2 支抓到；其餘六列的程式已刪除。

### 文件

刪掉的名字在 `docs/reference`、README、`.agent/knowledge`、`config/`、`.env.example` 的剩餘出現（全部是「已刪除」的標記、版本歷史列或仍存在的 `#[cfg(test)] connect_http`）：`llm_connector` 14、`run_agent_turn` 15、`AgentPort` 13、`TurnEvent` 2、`LlmEvent` 1、`connect_http` 3；`LlmAgentPort`、`list_openrouter_tools`、`load_mcp_url`、`expand_grant`、`from_peer_for_tests`、`validate_ss_chat_grants`、`validate_insight_grants`、`default_fetcher_grant`、`generation_config`、`GenerationConfig`、`UnusedAgentPort`、`build_stage_tools`、`AgentTurnOutcome` 為 0。`bash scripts/check-doc-links.sh`：PASS（92 檔）。

依修正輪（T08 fix round）的新規則寫的段落：`docs/reference/modules/mcp-client.md:87`（探測失敗後先等目前的 backoff）、`:89`（backoff 只在 session 連續 ready 至少 `retry_backoff_max_ms` 後歸零；同一台兩次探測至少間隔初始 backoff）、`docs/reference/endpoints/greeting.md:50–52`（工具還不在時等下一份目錄快照）。這三處依協調者對修正輪的描述寫，本工作樹的程式還是舊規則。

### PRD 快照與 work-item

`prd.md`（to-prd，core tier）：`check-prd.py --tier core` PASS。在 `git init` 過的複本上把 `meta.yml` 改成下列樣子，`work-items.sh --work-root … check` 7/7 PASS：

```yaml
work_status: completed
stages:
  prd: { skill: to-prd, file: prd.md, status: done }
  plan: { skill: plan-sync, file: plan/plan.md, status: done }
  implement: { skill: implement, file: implement-report.md, status: done }
```

### T09 編排者複驗（2026-12-07）

- 執行者的 gate：各步 `exit=0`（lib 535）；穩定性第一輪 9/10，失敗的那一次是 macOS 對新建執行檔的第一次執行回 126（`Permission denied`），沒有任何測試跑到；重跑 10/10。共用 gate 的穩定性迴圈因此加了一次暖機。
- 我自己的驗證是在 T09 加上 T08 修正輪合併後的整棵樹上跑的（見上方「T08 修正輪與 T09 合併後的編排者複驗」）：`GATE PASS`，lib 546，穩定性 10/10，ratchet 自我測試 15/15、掃描 0 筆。
- 上面「依修正輪的新規則寫的段落」一項寫的是 T09 當時的狀態（程式還是舊規則）；合併後程式已是新規則，三段都對得上。
- `meta.yml` 依 T09 提的樣子改成 `work_status: completed`、加上 `prd` stage；`work-items.sh check` 與 `planctl.py check` 通過後才 commit。

### 整體驗收審查與修正輪（2026-12-07）

- 審查者：全新 context、沒看過過程的一位（opus／high），審 `069d7ed` 的匯出樹。結論「可驗收、附後續項目」：Critical 0、Important 2、Minor 6。
- 審查者自己跑的完整檢查（未改動的匯出樹）：fmt、clippy、`cargo test --offline`（lib 546）、兩個 eval、ratchet 自我測試 15/15 與掃描 0 筆都通過；doc link 在 worktree 唯讀執行通過（匯出樹沒有 git，腳本需要 `git ls-files`）。
- 審查者做了 19 個錯誤修改，18 個被測試擋下（權限先於可用性、SS 路由可用性、探測合併、探測中的 list change、逾時不探測、探測間隔、backoff 重設、降級開機、探測失敗關閉 session、嚴格 `/ready`、greeting 等待、conventions 過濾、名稱收錄、token 遮蔽、content-type 允許清單、單一快照、上線前去掉前綴）；存活的一個是 rmcp 快取開關。
- 修正輪（`fix(mcp): 整體驗收審查的修正` 這個 commit）：
  - `mcp_fleet::tests::a_probe_failing_on_the_transport_is_not_answered_from_a_cached_list`：server 以 `ttlMs=1` 回清單後關掉，定期探測必須在 3 秒內把它標成 unavailable；拿掉 `ClientCacheConfig::disabled()` 時以 `Elapsed` 失敗。
  - `ProbeSignal::finish` 改成先清 `pending`、遞增 generation、再重看 `relist`；`mcp_client::tests::a_list_change_during_a_probe_requests_another_after_it` 與 `a_probe_without_a_list_change_requests_none_after_it`。競態窗口本身無法在測試裡決定性地重現，靠的是 `finish` 註解裡逐一列出的交錯順序。
  - `tools_list_the_server_never_answers_ends_at_the_callers_bound` 等取消計數到位（有上限）再斷言恰好一次，並在後續呼叫後再斷言一次。
  - CHANGELOG 與文件的改正，逐項對著程式核對。
- 我的驗證：讀過 `src/` 的全部差異與 CHANGELOG 的改寫；核對 gate log：各步 `exit=0`、lib 549、穩定性 10/10、`### GATE PASS`。
- 沒有處理、列為後續的項目在 `plan/journal.md` 同日的 `scope_change`。

### 第二次獨立複審修正（2026-12-08）

- 修前本機快照 `bd3b57b` 已提交，worktree 無未提交變更。複審以此 SHA 為基線，提出 4 項 Important、3 項 Minor。
- 授權與選路：報表只檢查該 pipeline 的工具。Insight／SS chat 的 charter 只取本次有效資料 grant 內的 MCP 工具及已設定的 `emit_chart`。Agent SSE、OpenAI 與 SS chat 構建 pipeline 時均使用授權產物。驗證涵蓋兩種 report 入口的自訂 charter 工具離線，及兩種 chat charter 的 grant 收窄。
- Fleet 與目錄：測量就緒時間後才等待關閉。列舉總數上限 1,024 筆（含重複與錯誤名稱），超限時整台 server 進入 unavailable 並可重試；名稱以集合去重，每次列舉最多八筆個別拒收警告及一筆摘要。
- 次要項目：測試同時驗證原始 TOML 明載 60000 和載入後的值。CHANGELOG、設定註解及 reference 同步實際探測間隔與兩種啟動入口。JSON-RPC 日誌註解說明可保留 message/data；日誌的資料契約維持原樣。

```text
Skill: systematic-debugging / implement
Executed At: 2026-12-08 10:32 Asia/Taipei

Steps:
PASS Phase 0: 查詢除錯履歷
  Evidence: 既有 Falcon SSE routing 記錄與本次授權及 fleet 根因無關
PASS Phase 1: 追蹤授權 grant、session 關閉順序、名稱收錄及 TOML 預設值
  Graph Context: source=search state=missing coverage=unknown fallback=rg
  Evidence: src/server/{authz,handler}.rs、src/{mcp_fleet,mcp_client,tool_catalog,config}.rs
PASS Step 2: RED／GREEN
  Evidence: 六個定向案例在修前均因各自的目標斷言失敗；修正後同六個案例與明列逾時設定測試全部通過
  Evidence: 真實 router 的 unused_charter_tools_cannot_block_agent_or_openai_requests 通過
PASS Step 3: 受影響的建構錯誤測試繼續驗證六個入口／pipeline 組合的 sealed 500
  Evidence: every_pipeline_construction_site_fails_sealed_and_leaks_nothing 改用真正的無效 LLM header；
  已授權工具缺席的 sealed 503 與 audit 仍由 source_availability 測試驗證

Result: PASS
Notes: 授權邊界由本輪在 bd3b57b 的 diff 中人工查核；身份 middleware、Falcon 權限對照和依賴未變更。
```

- 完整驗證：`cargo fmt -- --check`、`cargo clippy --offline --all-targets --all-features -- -D warnings`、`cargo test --offline --quiet` 皆通過（657 通過，含 555 個 lib 測試，7 個略過）。
- 離線 eval：pipeline-only 3/3，response replay 2/2。錯誤格式自測 15/15，掃描 0 命中，文件連結 92 份通過。Secret preflight 命中的既有 URL 是測試 fixture，改為保留網域 `example.invalid` 與明確標示的假 token 後通過。
- 使用本機 fixtures 與 replay，未使用線上 LLM 或 MCP，未執行真實高負載測試。
