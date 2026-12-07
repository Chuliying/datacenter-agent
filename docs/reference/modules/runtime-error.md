# 模組：`runtime::error`

> ← 回 [模組總覽](./index.md) ｜ [專案主體](../index.md)
>
> **Source**：[`src/runtime/error.rs`](../../../src/runtime/error.rs)（“Runtime error model”）

## 職責
runtime 的錯誤模型：用 `thiserror` 列舉，分流 config 載入錯誤與 per-request 錯誤。

## 關鍵型別
- `RuntimeError`（`thiserror`），`RuntimeResult<T>` 別名。
- 變體：`Config`、`UnknownModule`、`IntentNotAllowed`、`Request`、`InputRequired`、`InputTooLong`、`PipelineContract`、`AuditSink`、`Upstream`、`Internal`。

## 錯誤策略
- request path 一律 `?` 傳遞；`runtime/` request path **禁用 `unwrap`/`expect`**。
- config 載入失敗 → 中止開機。
- 輸入驗證失敗不是 `Err`：`plan_stream_turn` 回 `StreamPlan::Error { code, status }`（code 是 runtime 自己的常數），handler 以 `status_to_app_error` 對應成 `400 request.invalid` 形態（4xx）或 `503 server.unavailable` 形態（其他），句子就是那個 code 常數。
- `plan_stream_turn` 本身回 `Err(RuntimeError)`（audit sink 失敗等）時，handler 把它 `seal` 成 `server.unavailable`（503），`RuntimeError` 的文字只進那一筆 `client fault sealed` log，不進回應（見 [server · 對外錯誤邊界](./server.md#對外錯誤邊界fault)）。
- eval CLI 的 live 模式：MCP fleet 沒能全部就緒（`BootError::Fleet`）時整個 run 回 `RuntimeError::Upstream`，裡面裝的是 sealed fault 的 `client_message()`（固定句子加 ref），不是錯誤原文；設定錯誤是 `RuntimeError::Config`。單一 case 的 turn 失敗不是 `Err`，只讓那個 case 失敗（見 [eval](./runtime-eval.md)）。

## 相關
- HTTP 對外錯誤 → [server · 錯誤映射](./server.md#錯誤映射)
