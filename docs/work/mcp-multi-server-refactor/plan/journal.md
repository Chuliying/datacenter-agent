# Journal: mcp-multi-server-refactor

## Events

- 2026-12-04 | decision | 規劃 v2 的方向（來源 `user:mcp-refactor-direction-decisions-2026-12-04`，細節在 `../refactor-plan.md` 開頭的 v1/v2 對照表）：工具名加 `server__tool` 前綴且不支援萬用字元；重連、工具清單更新、降級開機、「資料來源不可用」合成一個 catalog refresh 機制；刪 legacy 迴圈並把 eval live 改跑正式 pipeline；對 client 與 audit 的所有錯誤改成不含自由字串的型別；rmcp client 0.17 升到 3.12.1。
- 2026-12-04 | decision | Q8（來源 `user:mcp-refactor-q8-q4-q6-q10-answers-2026-12-04`）：從 `main`（`7d6903c`）重做，spike 只留作參考。T00 的基底與 T01–T04 的出發點都是 `main`。
- 2026-12-04 | decision | Q4（同上來源）：T1、T2、T3 各自獨立進 `main`。做法是每個 T 通過審核後打一個分支指標，疊成一串 PR；push 與開 PR 由使用者執行。
- 2026-12-04 | decision | Q6（同上來源）：工具呼叫逾時做成 config 值 `[mcp].tool_call_timeout_ms`，預設 `60000`。已知邊界：工具失敗會重試 1 次，兩次都逾時是 120 秒，等於標準端點的請求時限（`src/server/route.rs` 的 `REQUEST_TIMEOUT`）；使用者看過這一點後仍選 60 秒。
- 2026-12-04 | decision | Q10（同上來源）：上游 JSON-RPC 錯誤裡的訊息讓模型看到，包成只能在 `mcp_client` 內由上游回應建構的型別並截長。
- 2026-12-04 | deviation | Q10 讓 `ToolCallError` 不再是 `../refactor-plan.md` 5.1 寫的「完全沒有字串」。改寫後的不變量：`ToolCallError` 裡唯一的文字是上游 JSON-RPC 錯誤的 `message`，裝在只能在 `mcp_client` 模組內由 rmcp 的協定錯誤值建構的型別裡並截長，信任等級等同工具的正常回傳；transport、連線、逾時、session 這幾類錯誤的文字（URL 與 Rust 型別路徑都在這裡）仍然沒有任何路徑進得去；那段上游訊息只能出現在給模型的 tool message，不能進 `AgentError`，也就是到不了 HTTP 回應與 audit。
- 2026-12-04 | decision | 基底行號要重新對：`../refactor-plan.md` 的行號是「`3d13a3c` 加 spike 未 commit 改動」的工作區行號。`main` 的 `src/mcp_client.rs` 只有 198 行（單台、沒有路由表），洩漏點實際在 `call_tool_text` 的 `.with_context(...)`、`src/agent/tools.rs` 的 `McpTool::call`（`Rejected { reason }` 與 `AgentError::Capability`）、`src/llm_connector/agent.rs` 的 `"ERROR: tool call failed: {e:#}"`。每個 task 開工前對著實際基底重新定位。
- 2026-12-04 | decision | `protocol-registry.json` 的 `refactor` 模式在 `work_status: completed` 時要求 `prd` stage。這個 work item 的需求來源是 `docs/reference/prd.md` 的 FR-007、FR-009 加上 `../refactor-plan.md`；收尾（T09）時用 `to-prd` 補一份快照，不在開工前補造。
- 2026-12-04 | deviation | T04 的相依從 `../refactor-plan.md` 第 7 節的 T0 改成 T01：兩者都動 `src/llm_connector/agent.rs`，同一組檔案同時只能有一個執行者在寫。
