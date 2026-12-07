# 模組功能（Modules）總覽

> ← 回 [專案主體](../index.md)
>
> **Source**：[`src/lib.rs`](../../../src/lib.rs)（crate 根）、[`src/runtime/mod.rs`](../../../src/runtime/mod.rs)（runtime 樹）、[`src/agent/mod.rs`](../../../src/agent/mod.rs)（sub-agent 樹）

## Crate 結構

```
src/
├── main.rs            # 進入點（見 專案主體）
├── lib.rs             # crate 根
├── appstate.rs        # 程序級共享狀態（見 專案主體）
├── config.rs          # 頂層 config.toml 載入（含 [mcp]、[mcp.servers.*] 與四段 grants）
├── boot.rs            # 開機：靜態 grant 檢查 → topology → MCP fleet
├── logging.rs         # tracing filter（預設 directives、RUST_LOG 覆寫）
├── fault.rs           # 對外錯誤邊界：ClientFault、穩定 code、seal()
├── model.rs           # 根層資料模型
├── bin/
│   └── eval.rs        # 第二個 binary target：eval CLI（見 eval）
├── server/            # → server 模組（含 openai.rs）
├── agent/             # → agent 模組（sub-agent 層：pipeline 編排、StageToolset）
├── runtime/           # → runtime 各子模組（領域無關核心）
├── mcp_topology.rs    # → mcp_client 頁：[mcp.servers.<name>] 與環境變數解析
├── mcp_fleet.rs       # → mcp_client 頁：每台 server 一個 supervisor
├── tool_catalog.rs    # → mcp_client 頁：`{server}__{tool}` 目錄與快照
└── mcp_client.rs      # → mcp_client 頁：單一 MCP session 的 rmcp client
```

## 模組索引（每模組一頁）

### HTTP 層
| 模組 | 職責 | 子頁 |
|---|---|---|
| `server` | axum 路由、middleware、雙 auth、handler、DTO、錯誤、OpenAI 相容層、greeting 任務 | [server](./server.md) |

### Sub-agent 層（[`src/agent/`](../../../src/agent/mod.rs)）
| 模組 | 職責 | 子頁 |
|---|---|---|
| `agent` | payload / tool / sub-agent 三份 contract 的移植；insight、ss-chat、report、ss-report、greeting 五條 pipeline 的組裝與 production wiring | [agent](./agent.md) |

### Runtime 核心（[`src/runtime/`](../../../src/runtime/mod.rs)，與 HTTP 解耦）
| 模組 | 職責 | 子頁 |
|---|---|---|
| `turn` | `plan_stream_turn`（同步 prelude）：四個 prompt 路由與 eval live 模式的共同前段 | [turn](./runtime-turn.md) |
| `input` | 決定性輸入 pipeline（normalize/intent/slots） | [input](./runtime-input.md) |
| `llm_normalizer` | 可選 LLM-backed 輸入正規化 seam | [llm_normalizer](./runtime-llm-normalizer.md) |
| `guardrails` | input guard + injection detector + config-driven answer policy | [guardrails](./runtime-guardrails.md) |
| `memory` | partial：in-memory session store + context；actor 未接線 | [memory](./runtime-memory.md) |
| `audit` | partial：事件/sink；production redaction/actor 未接線 | [audit](./runtime-audit.md) |
| `registry` | partial：部分 config ID → trait object；多組 ID 只驗證 | [registry](./runtime-registry.md) |
| `config` | 能力包 config 載入 + validate | [config](./runtime-config.md) |
| `schema` | 共享 runtime 型別 | [schema](./runtime-schema.md) |
| `error` | runtime 錯誤模型 | [error](./runtime-error.md) |
| `eval` | partial：pipeline/replay/live runner；process gate 已接線，evaluator semantics 仍有缺口 | [eval](./runtime-eval.md) |

### 開機與外部連接
| 模組 | 職責 | 子頁 |
|---|---|---|
| `boot` | 開機順序：`check_grants`（靜態 grant 檢查）→ `Topology::resolve` → `McpFleet::start`；只有設定錯誤會中止開機 | [mcp_client](./mcp-client.md#開機順序boot) |
| `mcp_topology` | `[mcp.servers.<name>]` 與 `*_MCP_URL`／`*_MCP_TOKEN` 環境變數的解析與驗證 | [mcp_client](./mcp-client.md#設定與環境變數契約) |
| `mcp_fleet` | 每台 server 一個 supervisor task：連線、`tools/list`、重試、探測、關閉 | [mcp_client](./mcp-client.md#fleet每台-server-一個-supervisor) |
| `tool_catalog` | 把各台 server 的工具合成 `{server}__{tool}` 目錄，以快照發給 request | [mcp_client](./mcp-client.md#工具目錄tool_catalog) |
| `mcp_client` | 單一 MCP session 的 rmcp client 與錯誤分類（`ToolCallError`） | [mcp_client](./mcp-client.md) |
| `fault` | 對外錯誤邊界：`ClientFault`、穩定 code、`seal()` | [server](./server.md#對外錯誤邊界fault) |
| `logging` | tracing filter 與 `RUST_LOG` | [mcp_client](./mcp-client.md#log) |

## 依賴流向（高層）

**單一 request 路徑**：四個 prompt 路由都先過 prelude，再進 sub-agent 層。

```
/agent/stream ────────┐
/ss-chat/stream ──────┤
/ss-report ───────────┼─▶ runtime::turn::plan_stream_turn ──┬─▶ input ─▶ llm_normalizer(可選)
/v1/chat/completions ─┘     （guardrails/intent/policy）     ├─▶ guardrails
                                    │                        ├─▶ memory
                                    │                        └─▶ audit
                                    │
                  server::authz::decide（權限 → 工具可用性）
                                    │
                     依 resolved intent 選 pipeline
                                    │
                                    ▼
                              agent::wiring
                                    ├─▶ agent::engine (Orchestrator)
                                    ├─▶ agent::pipeline (stages)
                                    ├─▶ agent::toolset (StageToolset) ─▶ tool_catalog 快照 ─▶ mcp_client
                                    └─▶ agent::llm ─▶ OpenRouter

server::greeting（啟動背景 task）──▶ agent::wiring::build_greeting_pipeline（2 stages）

runtime::eval::runner（live 模式）──▶ boot::start_mcp_all_ready ──▶ 與 /agent/stream 同一段 turn

開機（main）：config ─▶ boot::check_grants ─▶ mcp_topology ─▶ mcp_fleet（supervisor）
             ─▶ AppState（catalog 快照接收端、LLM defaults、PromptBank、grants、
                report templates、optional AppRuntime）
```

重點：

1. **不再有繞過 runtime 的 prompt 入口。** `/insight`、`/report` 系列（直接驅動 pipeline、
   無 guardrails / audit）已於 work item
   [`retire-superseded-agent-endpoints`](../../work/retire-superseded-agent-endpoints/prd.md) 移除。
2. 四個 prompt 路由用 prelude 做前處理，經授權判斷後**再**進 sub-agent 層。
3. MCP 只有一條路：`mcp_fleet` 維持 session，`tool_catalog` 發快照，每個 request 取一份快照，
   `agent::toolset` 從它解析出每個 stage 的工具。舊的 `llm_connector` 迴圈與
   `run_agent_turn` 已刪除。

> runtime 核心**不依賴** axum / server DTO。trait seams 已存在，但「有 trait」不代表所有
> config module 已可拔插；成熟度以各 module page 的 production wiring 為準。
