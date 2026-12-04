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
