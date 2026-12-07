# MCP 錯誤邊界、rmcp 升版與多台 MCP server 重構 PRD

> 快照（`to-prd`，core tier，2026-12-07，T09 收尾時補）：不是開工前的需求訪談。來源是
> [`docs/reference/prd.md`](../../reference/prd.md) 的 FR-007（去敏的 audit）、FR-009（LLM/MCP terminal semantics）
> 與 [`refactor-plan.md`](refactor-plan.md)（缺陷、設計決定、工作序列）。這個 work item 的 execution mode 是
> `refactor`，registry 要求 `prd` stage，所以在收尾時補這份。行為以程式與
> [`docs/reference/`](../../reference/index.md) 為準；本頁只記需求與驗收。

---

## 1. Follow-ups

無 Blocking FU。Non-blocking FU 如下。

### FU-001: 出貨 config 是否授權第二台 server 的工具（X3）

| Type | Background | Options | AI recommendation | Decision |
|------|------------|---------|-------------------|----------|
| Non-blocking | 第二台 MCP server 連得上、列得出工具，但出貨的 `config/config.toml` 沒有任何 grant 用到它的工具，沒有 pipeline 叫得動（refactor-plan B17） | A: 由產品決定哪個權限碼解鎖哪些工具，另開 work item / B: 本 work item 先放一組 | A：權限對應是產品決定，不在本重構範圍 | Confirmed: A（refactor-plan 第 14 節，範圍外）。Owner：產品負責人；close-by：第二台上線前 |

### FU-002: 前綴改名後的模型行為驗收（Q7）

| Type | Background | Options | AI recommendation | Decision |
|------|------------|---------|-------------------|----------|
| Non-blocking | 工具名改成 `{server}__{tool}` 後，模型選工具、填參數的行為是否不變，單元測試證明不了 | A: 改名前後用 eval live 各錄一次工具呼叫序列比對 / B: 只靠上線後觀察 | A | Pending。Owner：使用者；close-by：合併進 `main` 前 |

### FU-003: MCP `is_error=true` 的語意（B10）

| Type | Background | Options | AI recommendation | Decision |
|------|------------|---------|-------------------|----------|
| Non-blocking | MCP 回 `is_error=true` 時工具結果仍當成功（FR-009 的一條） | A: 另開 work item / B: 併進本重構 | A：與多台無關 | Confirmed: A（範圍外）。Owner：runtime 負責人；close-by：FR-009 收尾時 |

---

## 2. Context

### Goal

agent 連 MCP 的那一段有三個問題：上游失敗時內部 URL 與錯誤全文流到模型、HTTP client 與 audit（FR-007、FR-009 的缺口）；上游 MCP 重啟後 agent 必須跟著重啟；只能連一台 server，且開機取決於上游當下是否可用。目標：對模型與對 client 各一道沒有自由字串的錯誤邊界；rmcp client 升版以自動恢復 session；宣告式的多台拓樸，加上會自己重連與更新的工具目錄，開機只因設定錯誤中止。受益者是 operator（部署與排錯）與 client（falcon、agentgateway：穩定的錯誤 code）。

### Risk and evidence

| Item | Trigger / Source | Mitigation / Decision |
|------|------------------|-----------------------|
| 前綴改名改變模型行為 | 31 處 prompt 改名、server 自己的說明文字用原名 | 每個 stage 的 prompt 只列本輪 toolset 的工具並標出 server；FU-002 |
| 降級開機掩蓋設定打錯的 grant | grant 打錯字不再擋開機 | 開機記 `granted MCP tool unavailable`；`/ready?strict=true` 給部署流程用 |
| `/ready` 語意改變 | 部署平台若拿它當流量開關 | 不加 `strict` 時至少一台 ready 就是 200；strict 給部署 |
| Evidence | `refactor-plan.md` 附錄 A（洩漏重現）、附錄 D（上游重啟實測）、附錄 B（mutation）；`implement-report.md` T01–T09 | 採用 refactor-plan 第 4、5 節的設計 |

---

## 3. Scope

### In scope

- MCP 工具呼叫的錯誤邊界（`ToolCallError`）與呼叫時限。
- rmcp client 升到 3.12（只升 client）。
- 對外錯誤邊界（`ClientFault`、stable code、`seal`），涵蓋 HTTP、SSE、OpenAI error 物件與 audit。
- 刪除 legacy `llm_connector` 迴圈；eval live 改跑正式 pipeline。
- `[mcp.servers.<name>]` 宣告式拓樸、`McpFleet` supervisor、`ToolCatalog`、`{server}__{tool}` 命名、`StageToolset`。
- 授權的第三種結果 `upstream.source_unavailable`、`/ready` 的 MCP 狀態與 strict 模式。
- 文件同步與錯誤格式化的 CI ratchet。

### Out of scope

- 第二台 server 的工具授權（FU-001，X3）。
- MCP `is_error=true` 的語意（FU-003，B10）。
- 整輪或整個 stage 的時限（B4 的另一半）。
- server 端（datacenter-mcp）的升版。

---

## 4. Flow

```mermaid
flowchart TD
  A[開機] --> B{設定與 grant 靜態檢查}
  B -->|錯誤| X[中止開機]
  B -->|通過| C[每台 server 一個 supervisor 連線與 tools/list]
  C --> D[到期限以已 ready 的 server 開始服務]
  D --> E[request 取一份工具目錄快照]
  E --> F{權限}
  F -->|不足| G[200 authz.insufficient 拒答]
  F -->|允許| H{需要的工具都可用}
  H -->|否| I[503 upstream.source_unavailable]
  H -->|是| J[跑 pipeline]
  J -->|上游失敗| K[sealed upstream.error 加 error ref]
  J -->|成功| L[回答]
```

---

## 5. Functional Requirements (FR)

### FR-001: 對外產物不帶內部錯誤文字

**使用者價值**: 內部端點、憑證與錯誤細節不外流到 LLM provider、client 或 audit（FR-007、FR-009）。

**Behavior**: 失敗時，模型只看到每種失敗一句固定句型（加工具名、ref，JSON-RPC error 才有清洗過、截到 500 字元的上游 message）；client 與 audit 只看到 stable code、該 code 的固定句子與 error ref；完整錯誤鏈去敏後只記一筆 log，帶同一個 ref。

**Data source**: Existing（`src/mcp_client.rs`、`src/fault.rs`）

**Permissions / Visibility**: 所有呼叫端；log 只給 operator。

**Boundary conditions**:

- 錯誤型別沒有 `Display`、沒有字串欄位；`compile_fail` doctest 為絆線。
- log 只認 `scheme://…` 的 URL 遮蔽；不保證的項目列在 `docs/reference/modules/server.md` 與 `mcp-client.md`。

### FR-002: 上游重啟後自動恢復

**使用者價值**: 上游 MCP 部署不再需要重啟 agent。

**Behavior**: session 失效時 client 重新握手並重送那一個請求；server 停機期間的呼叫失敗，回來後下一次成功。

**Data source**: Existing（rmcp 3.12.1 `reinit_on_expired_session`）

**Permissions / Visibility**: N/A（內部行為）

**Boundary conditions**:

- 重啟時在途的那一次呼叫不重送（server 可能已執行），以錯誤返回。

### FR-003: 多台 server 與降級開機

**使用者價值**: 一台資料來源掛掉不影響其他來源的請求，也不擋開機。

**Behavior**: 設定宣告多台 server；只有設定錯誤中止開機；到期限以已 ready 的 server 服務，其餘在背景重試；工具名一律 `{server}__{tool}`；需要不可用工具的請求回 `503 upstream.source_unavailable`。

**Data source**: Existing（`config/config.toml` 的 `[mcp.servers.<name>]`、環境變數）

**Permissions / Visibility**: 權限判斷先於可用性；無權限者看不到來源狀態。

**Boundary conditions**:

- 沒人用的非空 `*_MCP_URL`／`*_MCP_TOKEN` 變數讓開機中止。
- eval CLI 維持全有或全無。

### FR-004: readiness 回報 MCP 狀態

**使用者價值**: 健康檢查反映上游狀態；部署流程能要求全部就緒。

**Behavior**: `/ready` 列出每台 server 的狀態與缺少的授權工具；至少一台 ready 回 200；`?strict=true` 要求全部 ready、無缺工具。

**Data source**: Existing（工具目錄快照）

**Permissions / Visibility**: service bearer；body 只有 config 名稱。

**Boundary conditions**:

- `strict` 不是 `true`／`false` 時回 400。

---

## 7. Error Scenarios (ERR)

### ERR-001: MCP server 不可用

**Trigger**: 一台宣告的 server 連不上、`tools/list` 失敗，或探測失敗。

**Expected behavior**: 那台標成 unavailable；需要它的工具的請求回 `503 upstream.source_unavailable`；`/ready` 列出它。

**Recovery**: supervisor 以 backoff 重試；回來後不必重啟 agent 即恢復。

### ERR-002: 工具呼叫失敗

**Trigger**: `tools/call` 連不上、逾時、session 失效、HTTP 錯誤或 JSON-RPC error。

**Expected behavior**: 模型收到固定句型可改用其他工具；同一支工具第二次失敗是致命的，client 收到 `upstream.error` 加 ref。

**Recovery**: operator 以 ref 在 log 找到那一行完整（已去敏）的錯誤。

---

## 8. Acceptance Criteria (AC)

### AC-001: MCP 失敗不外洩 URL

```gherkin
Given 一台在 URL 路徑與 query 放了識別字串的假 MCP server，握手後停止回應或回錯誤
When 一個 request 的 stage 呼叫它的工具而失敗
Then 模型的工具訊息、SSE error frame、OpenAI error 物件與 audit 都不含識別字串，只帶 code 與 ref，log 有恰好一筆同 ref 的去敏紀錄
```

### AC-002: 上游重啟後恢復

```gherkin
Given 一個已握手的 client 與一台會忘記 session 的 server
When server 重啟後再呼叫一次工具
Then client 重新握手，呼叫成功
```

### AC-003: 一台掛掉時的請求

```gherkin
Given 兩台宣告的 server，其中一台不可用
When 一個有權限、需要那台工具的請求進來
Then 在任何 LLM 或 MCP 呼叫之前回 503 upstream.source_unavailable，只需要另一台的請求照常回答，那台回來後同類請求不必重啟就成功
```

### AC-004: readiness

```gherkin
Given 兩台宣告的 server，一台 ready、一台 unavailable
When 呼叫 GET /ready 與 GET /ready?strict=true
Then 前者 200、後者 503，兩者 body 都列出兩台的狀態與缺少的工具，不含 URL
```

---

## 9. UI / UX

UI: N/A (has_ui=false)

---

## 10. Dependencies & Constraints

- **Upstream**: datacenter-mcp（rmcp 0.17 server，不升）；`docs/reference/prd.md` FR-007、FR-009。
- **Downstream**: falcon-client（error frame 的 `data` 改成固定句子加 ref、`tool_call` 工具名帶前綴）、agentgateway（OpenAI error 物件的 `code`）、部署平台（`/ready` 語意）。
- **Breaking change**: Yes（grant 必須寫 `{server}__{tool}`、不支援萬用字元；錯誤文字改成固定句子；`/ready` body 與語意；`[mcp.servers.<name>]` 必填）
- **Assumptions**: 工具都是唯讀的，重新握手後重送安全；部署平台的 probe 設定未知（repo 沒有 manifest）。

---

## 12. Gate 1 Check

- [x] Every FR has user value, data source, permissions, and boundary conditions.
- [x] Every AC uses Given-When-Then and has an executable precondition.
- [x] ERR covers the main failure and recovery path.
- [x] Scope, dependencies, breaking change, and assumptions are explicit.
- [x] Blocking FU is closed; non-blocking FU has owner and close-by point.
- [x] UI evidence matches `has_ui`.
- [x] `scripts/check-prd.py` result is PASS.
