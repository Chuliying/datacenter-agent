# 模組：`runtime::eval` — partial

> ← [Modules](./index.md)  
> **Source**：[`src/runtime/eval/`](../../../src/runtime/eval/mod.rs)、[`src/bin/eval.rs`](../../../src/bin/eval.rs)、[`.github/workflows/runtime.yml`](../../../.github/workflows/runtime.yml)

## 現有 modes

| Mode | Current implementation |
|---|---|
| pipeline-only | 讀 default fixtures，直接跑 `InputPipeline::run_with_config`，目前 3 cases，只比較 intent/slots。不連 MCP、不需要網路（CI 跑這個） |
| response replay | 讀 recorded artifact，執行 deterministic response checks。不連 MCP（CI 跑這個） |
| response live | 跑正式路徑：見下 |

`Evaluator` trait 與 `NoopEvaluator` 存在；registry 對每個 evaluator ID 都建立 noop，runner 沒有執行一套 config-selected grounding/insight/hallucination/LLM-judge pipeline。

## live 模式

`eval --response --live [--baseline <path>]`（預設 baseline `config/runtime/evals/response-baseline.json`；它目前是 `pending`，live 模式因此直接以 `Config` 錯誤結束，要先錄好 baseline）。`runner::run_response_live_with`：

- 讀**寫死的** `config/config.toml`（eval CLI 沒有 `--config` 旗標），以 `boot::start_mcp_all_ready` 開 MCP fleet：與 server binary 同一條 boot 路徑（靜態 grant 檢查 → topology → fleet），差別是**全有或全無**——任何一台啟動失敗或到期限沒就緒，整個 run 以 `RuntimeError::Upstream`（sealed）結束；有一台失敗就立刻結束、沒有失敗則在期限結束，再加上關閉已開 session 的時間，最壞約 2 × `[mcp].tool_call_timeout_ms`。
- MCP 的 URL 與 token 從**行程環境**讀（`EnvView::from_process`）。eval CLI **不載入 `.env`**（`src/bin/eval.rs` 沒有呼叫 `dotenvy`），所以要先在 shell 裡 export；`OPENROUTER_API_KEY` 與 `OPENROUTER_MODEL` 也一樣。
- 建正式的 `AppState`（`AppState::without_identity`，不掛 HTTP 身份層），每個 case 以合成的操作者（`LIVE_EVAL_PERMISSION_CODES`，三個 `starcharger` 主題權限碼）走 `/agent/stream` 那一段 turn：prelude、授權收窄、sub-agent pipeline。
- 一個 case 的 turn 失敗（LLM 或 MCP 錯誤、`upstream.source_unavailable`）只讓那個 case 失敗：regression 行帶的是 client 會看到的 code 與 error ref，細節在 log 裡同一個 ref 那一行；run 繼續。拒答與 fallback 從 SSE frame 的結構判斷（`read_sse_turn`），不看答案文字。
- log：只有 live 模式初始化 tracing，用與 server binary 同一個 `logging::init`（預設 filter，`RUST_LOG` 覆寫），寫到 stderr。

測試：`runtime::eval::runner::tests::live_mode_runs_the_production_pipeline_with_the_operators_tools`、`live_mode_narrows_the_tools_to_the_permission_set`、`a_failing_mcp_tool_fails_the_case_with_only_the_code_and_ref`、`a_failing_llm_fails_the_case_with_only_the_code_and_ref`；`read_sse_turn` 由同一模組的字面 body 測試釘住（含 `a_frame_before_the_intent_does_not_start_the_pipeline`）。

## CLI exit contract

`run(mode)` 回 Err 或 `EvalReport.failed > 0` 時 CLI exit 1。integration test 以 synthetic failing replay 固定 process nonzero，workflow 的 eval steps 可阻擋 reported regression。

目前可宣稱 fixtures/replay mechanics 存在；不可宣稱已實作 LLM judge、grounding 或 hallucination evaluation。Target 見 [PRD FR-010](../prd.md)；工作見 [plan I06](../../../.agent/artifacts/plan/2026-06-29-runtime-correctness/implementation.md)。
