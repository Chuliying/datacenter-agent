# 模組：`runtime::turn`

> ← 回 [模組總覽](./index.md) ｜ [專案主體](../index.md)
>
> **Source**：[`src/runtime/turn.rs`](../../../src/runtime/turn.rs)

## 職責
每個 prompt turn 的 runtime 前段 `plan_stream_turn`：audit → 輸入驗證 → normalize → intent →
answer policy → session memory，回一個 `StreamPlan`，在送出任何 token 之前決定這一輪是錯誤、拒答
還是放行。**只依賴 trait**，不綁具體實作。

呼叫端是四個 prompt 路由的 handler（[`/agent/stream`](../endpoints/agent-stream.md)、
[`/ss-chat/stream`](../endpoints/ss-chat-stream.md)、[`/ss-report`](../endpoints/ss-report.md)、
[`/v1/chat/completions`](../endpoints/chat-completions.md)），以及經由 `/agent/stream` 那一段的
eval CLI live 模式。handler 拿到 `StreamPlan::Proceed` 後**自己**驅動
[sub-agent pipeline](./agent.md)，並自己寫 post-stream 的兩個副作用（`ResponseCompleted`／
`ResponseFailed` audit 與 `append_memory_turn_if_enabled`）。

## 關鍵型別

| 項目 | 說明 |
|---|---|
| `plan_stream_turn(input, audit_ctx, deps)` | 前段入口 |
| `AgentTurnDeps` | 注入依賴：`runtime_config`／`input_pipeline`／`answer_policy`／`llm_normalizer`／`sessions`／`audit`／`authz`，加上三份 boot grant 上界與 `ss_route` |
| `StreamPlan` | `Error { code: &'static str, status }`（code 是 runtime 自己寫的常數，裝不進執行期文字）／`Refused { reason, copy }`／`Proceed { started, prefix, agent_input, normalized }` |

## 流程
1. 結構防護 `validate_prompt`（空／超長 → `StreamPlan::Error`）。這一步在 input pipeline 之前，**不在** pipeline 內。
2. [input pipeline](./runtime-input.md) `run_with_config`：實際跑 `normalize → injection guard → intent → slots`（`injection` 偵測命中時附加 `prompt_injection_detected` warning，見 [guardrails](./runtime-guardrails.md)）。config 的 `input_stages` 是**宣告性 metadata**，pipeline 沒有依它動態分派順序。
3. 可選 [llm_normalizer](./runtime-llm-normalizer.md) 補強低信心。
4. [answer policy](./runtime-guardrails.md) 決策：拒絕／提示／放行。injection warning 會被轉成 `Refuse("prompt_injection")`，在呼叫 LLM 前攔截；這類拒絕不寫入 session memory。
5. [session memory](./runtime-memory.md) 注入 context。

## 已知缺口
- SSE host 的 client 斷線不會取消 producer task（見 [`/agent/stream`](../endpoints/agent-stream.md#lifecycle-現況與限制)）。

## 相關
- 組裝來源 → [registry](./runtime-registry.md)
- 型別定義 → [schema](./runtime-schema.md)
- Target lifecycle → [PRD FR-008/FR-009](../prd.md) · [code change plan](../../../.agent/artifacts/plan/2026-06-29-runtime-correctness/implementation.md)
