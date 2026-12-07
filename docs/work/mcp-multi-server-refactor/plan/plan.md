# Plan: mcp-multi-server-refactor

## Plan

- Format: canonical-v2
- Concurrency: 2
- Intent: 把 MCP 錯誤與所有對外錯誤換成不含 transport／內部文字的型別、把 rmcp client 升到 3.12、刪掉 legacy 迴圈，然後在這個基礎上從 `main` 重做「同時連多台 MCP server」（前綴命名、宣告式拓樸、工具目錄快照、catalog refresh）。
- Scope: `refactor-plan.md` 第 7 節的 T0–T9。T01–T04 與多台無關，各自獨立進 `main`；T05–T08 是多台本身；T09 收尾。
- Non-goals: `refactor-plan.md` 第 14 節全部，尤其是「哪個 Falcon 權限碼解鎖哪些工程工具」（X3、B17）、上游 server 升版、B10、`UnknownTool` 改可重試、`falcon-client` 的任何修改。

執行規則（編排 session 訂的，每個 task 都適用）：

- 設計與理由只寫在 [`../refactor-plan.md`](../refactor-plan.md)，這裡只引用章節，不複製內文。它的行號是 spike 工作區的，不是 `main` 的；每個 task 開工前對著實際基底重新定位。
- 測試先行。每個 task 的 DoD 是它在 `refactor-plan.md` 第 7 節的「驗證」全部成立，包含「對應的變異必須讓測試失敗」。
- 執行者回報完成不算數：編排者自己看 diff、自己跑下列檢查，並且每個 task 用一個沒看過執行過程的全新 reviewer 做對抗式審查。
- 每個 task 通過審核後才開下一個；每個 task 一個 commit（或一組小 commit），訊息標明對應的 T。
- 驗證證據寫進 [`../implement-report.md`](../implement-report.md)，`refactor-plan.md` 第 12 節對應的 bug 標記為已修並附測試名稱。
- 不 push、不開 PR、不 merge；不連線上的上游，不用真實憑證。
- 測試執行檔在沙箱裡可能 `Permission denied`：把 `CARGO_TARGET_DIR` 設到 repo 外；第一次執行新建的執行檔偶爾仍會被擋，重跑一次即可。

## Sources

- local: ../refactor-plan.md
- local: ../../../reference/prd.md#FR-009
- local: ../../../reference/prd.md#FR-007
- local: journal.md
- user: mcp-refactor-direction-decisions-2026-12-04
- user: mcp-refactor-q8-q4-q6-q10-answers-2026-12-04
- user: mcp-refactor-q5-q9a-answers-2026-12-04

## Tasks

### T00 | baseline-from-main

- Status: done
- Depends On: []

#### Intent

`refactor-plan.md` 第 7 節 T0。Q8 的回答是從 `main`（`7d6903c`）重做，spike 只當參考。

#### Expected Result

工作分支從 `main` 出發；work item 有 `meta.yml`、canonical plan、進版控的 `refactor-plan.md`；`config/config.spike.toml` 不在這個分支上。

#### Definition of Done

- 分支基底是 `7d6903c`，未變更的基底 `cargo test` 全綠。
- `meta.yml` 通過 `work-items.sh check`，本檔通過 `planctl.py check`。
- spike 工作區沒有被這個 work item 動過（它的 commit 與否是另一個 session 的事）。

#### Verification

- cargo test
- bash scripts/check-doc-links.sh
- bash .agent/skills/_shared/scripts/work-items.sh check
- python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan

#### Verification Evidence

- PASS | local:../implement-report.md#T00-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T00-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T00-EVIDENCE | bash .agent/skills/_shared/scripts/work-items.sh check
- PASS | local:../implement-report.md#T00-EVIDENCE | python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan

### T01 | mcp-tool-error-boundary-and-call-timeout

- Status: done
- Depends On: [T00]

#### Intent

`refactor-plan.md` 第 7 節 T1、5.1 的第一道邊界、4.1、4.2。修 B1、B2 的模型出口與 B4。Q6、Q10 的回答見 `journal.md`。

#### Expected Result

`McpHandle::call_tool_text` 回 `Result<String, ToolCallError>`。`ToolCallError` 沒有 `Display`、沒有 `std::error::Error`、沒有 `From<anyhow::Error>`、模組外無法建構；transport 與連線文字沒有任何路徑進得去。工具呼叫有逾時（`[mcp].tool_call_timeout_ms`，預設 `60000`）。上游 JSON-RPC 錯誤的 `message` 以截長的專用型別帶到模型，且到不了 `AgentError`。`src/agent/tools.rs` 與 `src/llm_connector/agent.rs` 的三個使用端都不再渲染錯誤鏈。

#### Definition of Done

- 編譯期「無法表示」：三支 `compile_fail` doctest（`anyhow::Error::from(err)`、`format!("{}", err)`、模組外建構），每一支都有一支拿掉那一行就能編譯的對照組。
- `McpHandle` 的公開方法簽名裡，`call_tool_text` 不再出現 `anyhow`。
- 汙點測試走真的 HTTP transport，涵蓋連線被拒、HTTP 500、401、掛住到逾時、壞 JSON、session 失效；URL 路徑與 token 都放隨機識別字串；檢查 tool message（第一次失敗）與 `AgentError`（第二次失敗，`{}`、`{:#}`、`{:?}` 三種渲染）以及由它產生的 SSE error frame、OpenAI 錯誤物件、audit 紀錄，都不含識別字串、`reqwest`、`rmcp::`、`http`。
- 上游 JSON-RPC 錯誤訊息：出現在 tool message、被截長、不出現在 `AgentError`。
- 逾時：掛住的上游在時限到時回 `Timeout` 類錯誤；config 值可覆寫預設。
- 變異：拿掉逾時包裝、把固定句型換回 `{e:#}`（在 `mcp_client` 內把原始錯誤文字塞進任何對外值）、把上游訊息塞進 `AgentError`，各自都必須讓至少一支測試失敗。
- 只有汙點測試不算完成。
- `refactor-plan.md` 第 12 節 B1、B2（模型出口與 MCP 來源的 HTTP／audit 出口）、B4 標記並附測試名稱；`docs/reference/modules/mcp-client.md` 只寫真的成立、且有測試或型別強制的不變量。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo test --doc mcp_client
- cargo test --lib mcp_error_taint
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- mutation T01-M1：拿掉 call_tool_text 的逾時包裝後，測試必須失敗
- mutation T01-M2：把原始 rmcp 錯誤文字放進給模型的句子後，測試必須失敗
- mutation T01-M3：把上游 JSON-RPC 訊息放進 AgentError 後，測試必須失敗
- mutation T01-M4：每一支 compile_fail doctest 拿掉違規那一行後必須能編譯（對照組存在且通過）
- 全新 reviewer 的對抗式審查沒有未解的 Critical 或 Important

#### Verification Evidence

- PASS | local:../implement-report.md#T01-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T01-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T01-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T01-EVIDENCE | cargo test --doc mcp_client
- PASS | local:../implement-report.md#T01-EVIDENCE | cargo test --lib mcp_error_taint
- PASS | local:../implement-report.md#T01-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T01-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T01-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T01-EVIDENCE | mutation T01-M1：拿掉 call_tool_text 的逾時包裝後，測試必須失敗
- PASS | local:../implement-report.md#T01-EVIDENCE | mutation T01-M2：把原始 rmcp 錯誤文字放進給模型的句子後，測試必須失敗
- PASS | local:../implement-report.md#T01-EVIDENCE | mutation T01-M3：把上游 JSON-RPC 訊息放進 AgentError 後，測試必須失敗
- PASS | local:../implement-report.md#T01-EVIDENCE | mutation T01-M4：每一支 compile_fail doctest 拿掉違規那一行後必須能編譯（對照組存在且通過）
- PASS | local:../implement-report.md#T01-EVIDENCE | 全新 reviewer 的對抗式審查沒有未解的 Critical 或 Important

### T02 | rmcp-client-upgrade

- Status: done
- Depends On: [T01]

#### Intent

`refactor-plan.md` 第 7 節 T2 與第 8 節。修 B3、B19。只升 client。

#### Expected Result

`Cargo.toml` 兩處 rmcp 是 3.12；連線用 `ClientLifecycleMode::Auto`；`reinit_on_expired_session` 維持開啟；T01 的分類補上 `SessionExpired`、`SessionRecoveryTimeout` → `SessionLost`。對外簽名不變。

#### Definition of Done

- 既有測試全綠，clippy 無 deprecation 警告。
- 有一支測試：stub HTTP server 在 client 連上後丟掉 session（回 404），下一次呼叫成功，而且 server 看到第二次握手。
- 變異：關掉 `reinit_on_expired_session` 後上面那支測試失敗。
- T01 的汙點測試在 3.x 的錯誤型別下仍然成立（3.12.1 的錯誤訊息一樣帶 URL）。
- 關掉「一次卡住整條 handle 卡死」：T01 的 `characterisation_one_hung_call_wedges_the_handle_after_the_upstream_recovers` 翻轉成「上游恢復後下一次呼叫成功」，並有對應的變異；JSON 模式排隊那支 characterisation 依 3.x 的實際行為更新。
- rmcp 自己的 log 會印完整 URL（含 query）：預設的 log filter 把 `rmcp` 壓到不印這些行，`RUST_LOG` 可以覆寫；有測試或文件說明實際範圍。
- 本機 `~/datacenter-mcp/target/debug/datacenter-mcp` 綁 loopback：握手、列工具、殺掉重起後呼叫恢復（重現 `refactor-plan.md` 附錄 D 的 client B）。
- 對真的工程那台（HTTPS + bearer）的人工驗證**不在這裡做**（不連線上上游、不用真實憑證）：列為使用者的後續項目。
- `refactor-plan.md` 第 12 節 B3、B19 標記並附測試名稱。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo test --lib mcp_session_recovery
- cargo test --lib mcp_error_taint
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- mutation T02-M1：關掉 reinit_on_expired_session 後，session 恢復測試必須失敗
- mutation T02-M2：拿掉讓卡住的請求結束的機制後，wedge 恢復測試必須失敗
- 本機 datacenter-mcp 執行檔綁 loopback：重啟後同一個 client 的呼叫恢復
- 全新 reviewer 的對抗式審查沒有未解的 Critical 或 Important

#### Verification Evidence

- PASS | local:../implement-report.md#T02-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T02-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T02-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T02-EVIDENCE | cargo test --lib mcp_session_recovery
- PASS | local:../implement-report.md#T02-EVIDENCE | cargo test --lib mcp_error_taint
- PASS | local:../implement-report.md#T02-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T02-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T02-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T02-EVIDENCE | mutation T02-M1：關掉 reinit_on_expired_session 後，session 恢復測試必須失敗
- PASS | local:../implement-report.md#T02-EVIDENCE | mutation T02-M2：拿掉讓卡住的請求結束的機制後，wedge 恢復測試必須失敗
- PASS | local:../implement-report.md#T02-EVIDENCE | 本機 datacenter-mcp 執行檔綁 loopback：重啟後同一個 client 的呼叫恢復
- PASS | local:../implement-report.md#T02-EVIDENCE | 全新 reviewer 的對抗式審查沒有未解的 Critical 或 Important

### T03 | client-fault-boundary

- Status: done
- Depends On: [T01]

#### Intent

`refactor-plan.md` 第 7 節 T3、5.1 的第二道邊界。修 B1、B2 的 HTTP 與 audit 出口、B6、B7（FR-007、FR-009）。Q9(a) 已回答：對外契約定案後，另派執行者在 `falcon-client` 的獨立分支上配合（見 `journal.md`）。

#### Expected Result

`ClientFault { code, ref_id }` 與 `seal()`；`AgentError::Capability`、`AgentEvent::Error`、`AppError::BadGateway` 都不再帶 `String`；SSE error frame、OpenAI 錯誤物件、audit `error_code` 都由 `ClientFault` 產生。

#### Definition of Done

- 開工前在 `main` 基底上重新數一次建構點（文件寫的 17 與 4 是 spike 工作區的數字，`handler.rs` 在 `main` 上不同）。
- 編譯期：`ClientFault` 沒有 `String` 欄位、沒有 `From<String>`、沒有 `From<anyhow::Error>`，成對 doctest 釘住。
- 汙點測試擴大：加「LLM 回錯誤」與「pipeline 建構失敗」兩種來源，同一組對外產物、同一組斷言。
- 每個**產生得出來的** stable code 至少一支 handler 測試斷言 HTTP 狀態與 `code`。`upstream.source_unavailable` 不在這一步加（沒有產生者，見 `journal.md` 2026-12-07），由 T08 連同產生者一起加。
- 對外產物裡的 ref 與 log 行裡的 ref 是同一個（MCP 來源沿用 T01 的 ref，不另外產生）；`seal` 的 log 行與 T01 共用同一套跳脫、`scheme://` 遮蔽與限長。
- audit 測試：`error_code` 的值屬於 `codes.rs` 的常數集合。
- 每一條都有對應的變異會失敗。
- `refactor-plan.md` 第 12 節 B1、B2、B6、B7 的標記與測試名稱：依 2026-12-07 的節奏改在 T09 對著最終程式碼一次寫（見 `journal.md`）。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo test --doc
- cargo test --lib mcp_error_taint
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- 全新 reviewer 的對抗式審查（兩輪）沒有未解的 Critical 或 Important；固定 mutation 清單 53 個沒有未解釋的存活

#### Verification Evidence

- PASS | local:../implement-report.md#T03-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T03-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T03-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T03-EVIDENCE | cargo test --doc
- PASS | local:../implement-report.md#T03-EVIDENCE | cargo test --lib mcp_error_taint
- PASS | local:../implement-report.md#T03-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T03-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T03-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T03-EVIDENCE | 全新 reviewer 的對抗式審查（兩輪）沒有未解的 Critical 或 Important；固定 mutation 清單 53 個沒有未解釋的存活

### T04 | delete-legacy-loop

- Status: done
- Depends On: [T01]
- Blocker Reason: Q5 未回答：eval live 的遷移由這個 work item 做，還是 `eval-evaluator-registry-fix` 做。
- Blocker Ref: local:../refactor-plan.md#Q5
- Unblocked Ref: user:mcp-refactor-q5-q9a-answers-2026-12-04

#### Intent

`refactor-plan.md` 第 7 節 T4。處理 X10 與 N3 的兩處。排在 T01 之後是因為兩者都動 `src/llm_connector/agent.rs`。

#### Expected Result

`LlmAgentPort`、`AppState::generation_config`、`llm_connector::agent_stream` 與 `generate`、`live_eval_system_prompt` 不存在；eval 的 live 模式建正式 pipeline 來跑。

#### Definition of Done

- `grep` 確認 `LlmAgentPort`、`generation_config`、`live_eval_system_prompt`、`llm_connector::agent_stream`、`llm_connector::generate` 在 `src`、`tests`、`examples` 為零（路由 handler `server::handler::agent_stream` 是另一個東西，保留）。
- 一支測試用 stub 上游驅動 `run_response_live`，斷言跑的是正式 pipeline 的 stage 序列、給模型的工具就是合成權限集合放行的那些。
- `run_agent_turn` 若沒有正式呼叫點就一併刪除，釘住 prelude 行為的測試改掛到 `plan_stream_turn` 或 handler，不直接丟掉。
- CI 的兩個 eval 模式照過。
- live 模式的人工驗證需要真的上游與 LLM key：列為使用者的後續項目，不在這裡做。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

#### Verification Evidence

- PASS | local:../implement-report.md#T04-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T04-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T04-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T04-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T04-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T04-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T04-EVIDENCE | 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

### T05 | declarative-topology-and-fleet

- Status: done
- Depends On: [T02]

#### Intent

`refactor-plan.md` 第 7 節 T5、5.2、5.4。處理 D2、D3、D8、X1、X6。開工前需要 Q2 的回答（某個環境沒有其中一台時怎麼辦），並確認 identity commit `3d13a3c` 是否已進 `main`（兩邊都改 `appstate.rs`、`config.rs`、`handler.rs`）。

#### Expected Result

`[mcp.servers.*]` 宣告式拓樸；lib 內唯一的 `McpFleet` 連線與收尾實作，`main.rs` 與 eval runner 共用；並行連線加總時限。這一步仍然是任何一台沒就緒就中止開機。

#### Definition of Done

- `refactor-plan.md` 第 7 節 T5 的「驗證」四條全部成立，各有對應的變異。
- T01 留下的缺口：開機流程搬進 lib 後，有測試證明 `[mcp]` 的設定值（工具呼叫時限）真的傳到每一條連線；把它換成預設值的變異必須讓測試失敗。
- T02 留下的缺口：log 初始化跟著搬進 lib，有測試證明執行檔用的是 `logging::default_log_directives`；換回字面值 filter 的變異必須讓測試失敗。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

#### Verification Evidence

- PASS | local:../implement-report.md#T05-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T05-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T05-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T05-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T05-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T05-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T05-EVIDENCE | 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

### T06 | tool-catalog-prefix-naming-fixtures

- Status: done
- Depends On: [T05]

#### Intent

`refactor-plan.md` 第 7 節 T6、5.3、5.4。處理 D5、D6、D9、D10、N4、N8、X5。開工前需要 Q1（萬用字元與 server 短名）與 Q7（前綴改名後的模型行為怎麼驗收）的回答；Q9(b) 回報給使用者。

#### Expected Result

工具目錄快照、`server__tool` 命名、沒有路由表與單台特例、沒有萬用字元；`test_support` 預設兩台並斷言線上收到的是不帶前綴的名字。

#### Definition of Done

- `refactor-plan.md` 第 7 節 T6 的「驗證」全部成立，各有對應的變異。
- T01 留下的兩項：`tools/list` 的失敗改成型別化的錯誤，`McpHandle` 的公開簽名不再有 `anyhow`；載入工具目錄時用字元集驗證上游廣告的工具名，不合的拒收並記 log（跳脫後），各有測試與變異。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

#### Verification Evidence

- PASS | local:../implement-report.md#T06-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T06-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T06-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T06-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T06-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T06-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T06-EVIDENCE | 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

### T07 | stage-toolset-single-render

- Status: done
- Depends On: [T06, T04]

#### Intent

`refactor-plan.md` 第 7 節 T7。處理 D4、N3。T04 要先完成，prompt 渲染才只剩一個使用端。

#### Expected Result

`StageToolset::resolve(catalog, grant)` 一次產出 tool array、grant 句、conventions；header 只有一個定義；沒有單台特例。

#### Definition of Done

- `refactor-plan.md` 第 7 節 T7 的「驗證」三條全部成立（性質測試、缺席 server 的 conventions 不出現、header snapshot），各有對應的變異。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

#### Verification Evidence

- PASS | local:../implement-report.md#T07-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T07-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T07-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T07-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T07-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T07-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T07-EVIDENCE | 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

### T08 | catalog-refresh-availability-ready

- Status: done
- Depends On: [T07, T03]

#### Intent

`refactor-plan.md` 第 7 節 T8、4.6、5.5、5.6。處理 X8 的剩餘部分、X9、B5、B9。開工前需要 Q3（開機與 `/ready`）與 Q11（greeting）的回答。

#### Expected Result

supervisor 的重試、nudge、更新；降級開機；授權第三種結果 `upstream.source_unavailable`；`/ready` 回報每台狀態與嚴格模式。

#### Definition of Done

- `refactor-plan.md` 第 7 節 T8 的「驗證」全部成立，各有對應的變異。
- 開工前用 plan-sync `refresh` 把本 task 的 Verification 換成實際的測試指令。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

#### Verification Evidence

- PASS | local:../implement-report.md#T08-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T08-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T08-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T08-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T08-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T08-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T08-EVIDENCE | 兩位全新 reviewer（行為與洩漏路徑／測試是否擋得住）的審查沒有未解的 Critical 或 Important

### T09 | docs-and-ratchet

- Status: done
- Depends On: [T08]

#### Intent

`refactor-plan.md` 第 7 節 T9。另外補 refactor 模式在收尾時要求的 PRD 快照（見 `journal.md`）。

#### Expected Result

參考文件同步；每條不變量指向強制它的測試或型別；CI 棘輪的允許清單是空的；`refactor-plan.md` 附錄 B 的 mutation 清單重跑並記錄。

#### Definition of Done

- `refactor-plan.md` 附錄 B 前八列全部變成「被抓到」或「那段程式已不存在」。
- `meta.yml` 有 `prd` stage，`work-items.sh check` 在 `work_status: completed` 下通過。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo run --bin eval -- --pipeline-only
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-doc-links.sh
- bash .agent/skills/_shared/scripts/work-items.sh check

#### Verification Evidence

- PASS | local:../implement-report.md#T09-EVIDENCE | cargo fmt -- --check
- PASS | local:../implement-report.md#T09-EVIDENCE | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md#T09-EVIDENCE | cargo test
- PASS | local:../implement-report.md#T09-EVIDENCE | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md#T09-EVIDENCE | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md#T09-EVIDENCE | bash scripts/check-doc-links.sh
- PASS | local:../implement-report.md#T09-EVIDENCE | bash .agent/skills/_shared/scripts/work-items.sh check

## Change Log

- 2026-12-04: Created the canonical plan from `refactor-plan.md` 第 7 節；T00 完成（基底 `7d6903c`）；T04 因 Q5 blocked。T04 的相依從文件的 T0 改成 T01（兩者都動 `src/llm_connector/agent.rs`）。
- 2026-12-04: Q5 回答後 T04 解除 blocked；Q9(a) 把 `falcon-client` 的配合納入 T03 之後的工作（另一個 repo，不宣告成 `repo:` participant：它的相對路徑在 worktree 與 CI 上都不成立）。
- 2026-12-04: T01 三輪審查後 refresh：汙點測試在 crate 內（`cargo test --lib mcp_error_taint`）；審查留下而不在 T01 修的項目寫進 T02、T05、T06 的 DoD（見 `journal.md`）。
- 2026-12-04: T01 完成（五輪修正、四位獨立 reviewer，都沒有找到洩漏）；證據在 `implement-report.md` 的 `T01-EVIDENCE`。
- 2026-12-07: T08 完成（`cfe1831`；兩位 reviewer 的審查之後一輪修正 `4cdf5f8`）；T09 完成（`152efd6`）。合併後整棵樹的 gate 通過，最終版做過本機端到端實測；證據在 `implement-report.md` 的 `T08-EVIDENCE`、`T09-EVIDENCE` 與其後的編排者複驗。
