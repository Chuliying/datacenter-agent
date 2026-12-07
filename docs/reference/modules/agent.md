# 模組：`agent`（sub-agent 層）

> ← 回 [模組總覽](./index.md) ｜ [專案主體](../index.md)
>
> **Source**：[`src/agent/mod.rs`](../../../src/agent/mod.rs)。
> **結構與型別**（子模組職責、`AgentPayload` 狀態機、`SubAgent`/`Tool`/`EventSink`/`Clock` 抽象、
> 三條 pipeline 的 stage 表、falcon-chart 與 report-data 協定）由各檔 `//!` doc comment 擁有，
> 本頁不複述——讀 [`payload.rs`](../../../src/agent/payload.rs)、[`engine.rs`](../../../src/agent/engine.rs)、
> [`tools.rs`](../../../src/agent/tools.rs)、[`events.rs`](../../../src/agent/events.rs)、
> [`clock.rs`](../../../src/agent/clock.rs)、[`pipeline.rs`](../../../src/agent/pipeline.rs)、
> [`chart.rs`](../../../src/agent/chart.rs)、[`report.rs`](../../../src/agent/report.rs)、
> [`wiring.rs`](../../../src/agent/wiring.rs)、[`toolset.rs`](../../../src/agent/toolset.rs) 的檔頭，或 `cargo doc`。

## 職責

把單一 prompt 的 monolith turn 拆成**可組合的 sub-agent pipeline**；每個 stage 是「payload 的
純 async function」。本層是三份 sibling contract（`agent_payload` / `tool` / `sub_agent`）的移植。

> **本層一律在 runtime prelude 與授權判斷之後執行。**
> 四個 prompt 入口（[`/agent/stream`](../endpoints/agent-stream.md)、
> [`/ss-chat/stream`](../endpoints/ss-chat-stream.md)、[`/ss-report`](../endpoints/ss-report.md)、
> [`/v1/chat/completions`](../endpoints/chat-completions.md)）都先跑 `plan_stream_turn`
> （guardrails / intent / answer policy / memory / audit）與 `server::authz::decide`，再驅動本層。曾繞過 prelude 的
> `/insight`、`/report` 系列端點已於
> [`retire-superseded-agent-endpoints`](../../work/retire-superseded-agent-endpoints/prd.md) 退役。

## 落差（程式不會自己承認的部分）

- **不在 trait seam 之後**：handler 直接呼叫 `agent::wiring`；runtime 沒有包住 pipeline 的 trait
  （舊的 `AgentPort` 已刪除）。
- **`ToolRegistry` dormant**：contract 定義的 backend-agnostic registry 已移植，但
  `ToolRegistry::new()` 全 crate 只出現在 `tools.rs` 的 `#[cfg(test)]` 內。production 的
  tool 解析走 `StageToolset::resolve`（`toolset.rs`）：每個 stage 的 grant 對這次 request 的工具目錄快照
  解析**一次**，工具陣列、prompt 裡的授權句、server 慣例區塊都從這一個值產生，所以 prompt 不會提到陣列裡沒有的工具
  （`agent::toolset::tests::every_name_the_prompt_shows_is_in_the_array_for_every_grant_subset`）。
  送給 LLM 的工具定義帶上游的 description 與參數 schema，原樣
  （`the_tool_array_carries_each_upstream_description_and_schema`）。
- **grant 檢查**：開機時只有靜態檢查（`tool_catalog::check_grants`：名字的形狀、MCP 工具一律 `{server}__{tool}` 且前綴是宣告過的
  server、不支援萬用字元、四段 grants 都要有、SS 的 fetcher 不得為空）；server 有沒有列出那支工具在 request 時判斷
  （見 [server · 授權](./server.md#授權權限然後可用性)）。
- **事件有損**：`ChannelSink` 用 `try_send`，buffer 滿了就丟；無損 channel 列為後續。
- **未外送事件**：`ToolStarted`、`ToolProduced`、`ReasoningDelta`、`StageProduced` 留在內部，
  不映射到外部 SSE。

## 決策與陷阱

- **async-openai 版本**：`llm.rs` 刻意鎖 **0.40**。contract 的參考 adapter 釘 0.41.1，
  但本 crate 與 production 迴圈都在 0.40，避免為此做 crate-wide bump。
- **tool grant 來自 config，不是 code**：`config/config.toml` 的 `[insight.grants]`（MCP 工具寫成
  `datacenter__bill_revenue` 這種帶前綴的名字）；
  report pipeline 有自己的上界 `[report.grants].fetcher`（兩者目前都是同樣六個 tool，
  但分開宣告：report 閘是部分授權例外，其餘 intent 是嚴格判定，兩邊必須能各自調整）；
  改 grant 不需重新編譯。
- **兩張表必須合得起來**：`[insight.grants].fetcher` 是上界，`[authz.intent_tools]` 是每個
  intent 的必要 tool。嚴格 intent 少一個 tool 不是收窄而是**對所有使用者的永久拒答**，且外顯成
  「權限不足」。`AuthzConfig::validate_intent_reachability`（AppState 組裝時）因此讓這種漂移
  開機即失敗，`report` 除外——它是部分授權例外，缺 tool 只會降級。
- **報告模板固定**：chart / big-number 標題寫死在模板，動態化見上游
  [issue #8](https://github.com/h-alice/datacenter-agent/issues/8)。

## Contract 出處

- Payload contract — `.spec/contract/agent_payload`
- Tool contract — `.spec/contract/tool`
- Sub-agent contract — `.spec/contract/sub_agent`
