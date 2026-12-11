# MCP 依 Falcon 環境分流 PRD

> 快照（`to-prd` 綜整，team tier，2026-12-11）：需求來自 2026-12-10 的對話與實測，不是訪談。
> 行為以程式與 [`docs/reference/`](../../reference/index.md) 為準；本頁只記需求與驗收。
> 技術設計見 [`spec.md`](spec.md)。

| Field | Value |
|-------|-------|
| Story ID | S-MCP-ENV-01 |
| Version | v1.2.1 |
| Status | Ready |
| Sprint | N/A |
| has_ui | false |
| Tickets | N/A |

---

## 1. Follow-ups

無 Blocking FU。Non-blocking FU 如下。

### FU-001: 每個 Falcon 環境該接哪一份星舟工程資料

| Type | Background | Options | AI recommendation | Decision |
|------|------------|---------|-------------------|----------|
| Non-blocking | agentgateway 目前只有 `starcharger/qa`（上線）與 `starcharger/dev`（預留），名稱與 Falcon 的 dev／stage／rt／prod 對不上；rt 沒有路由 | A: 每個 Falcon 環境一條路由 / B: 多個環境共用同一條（例如 dev+stage→qa） / C: 還沒有路由的環境先標成停用 | 程式三者都支援，對照只寫在 config；在 rt 路由開好前，rt 用 C，不要指向 QA | Pending。Owner：DevOps＋星舟工程 MCP 擁有者；close-by：啟用 rt 對照之前 |

### FU-002: datacenter MCP 是否也要分環境

| Type | Background | Options | AI recommendation | Decision |
|------|------------|---------|-------------------|----------|
| Non-blocking | 2026-12-10 實測：資料中心 `10.2.67.182` 的 W49 數字與正式版 Falcon 一致；rt 版 Falcon 的站數、樁數、營收趨勢也與正式版一致；dev 版停在 W37 | A: 維持一條共用 / B: 分環境 | A：目前只有一份正式資料，沒有可接的 rt／dev 版 | Confirmed: B（使用者 2026-12-11）：兩個 MCP 都要能切環境；各環境位置之後補，本期全部指向現在的變數。Owner：使用者；close-by：補上各環境位置時 |

### FU-003: `/ready` 回應加欄位是否違反 guardrails

| Type | Background | Options | AI recommendation | Decision |
|------|------------|---------|-------------------|----------|
| Non-blocking | `.agent/guardrails.md` 要求不改 `/health`、`/ready` 的回應格式；分環境後 `/ready` 需要回報每個環境 | A: 只新增欄位，既有欄位語意不變 / B: 另開路由 | A：新增欄位對既有消費端相容 | Confirmed: A（使用者 2026-12-11） |

### FU-004: 漏設環境時的行為

| Type | Background | Options | AI recommendation | Decision |
|------|------------|---------|-------------------|----------|
| Non-blocking | 某台 server 用了環境對照，但 allowlist 裡某個環境沒寫 | A: 退回共用網址 / B: 開機失敗 | B：A 正是本次要修的問題（rt 悄悄拿到別的環境資料）；B 仍可讓多個環境明確指向同一個網址，或明確標成停用 | Confirmed: B（使用者 2026-12-11） |

---

## 2. Context

### Goal

dev、stage、rt、prod 四個 Falcon 前端共用同一個 agent runtime。agent 已依 BFF 送來的 `X-Falcon-Api-Base-Url` 選擇哪個 Falcon 驗證身分，但 MCP 連線在開機時固定成一組，所以 rt 使用者的星舟工程問題，拿到的是開機時設定的那份（目前是 gateway 的 QA）資料。目標：同一個 runtime 依「驗證這個請求的 Falcon 環境」選擇 MCP 連線，讓每個環境只拿得到該環境對應的資料。datacenter 與星舟工程兩台 server 都要能分環境；本期先把路由做好、全部指向現在的位置，各環境的實際位置之後只改 config 與環境變數。受益者是各環境的使用者（答案資料與畫面一致）與 operator（一套部署、設定即可切換）。

### Persona + Pain

| Persona | Context | Pain point |
|---------|---------|------------|
| rt／stage 驗收人員 | 在 rt 前端問星舟工程問題 | 答案來自 QA 資料，與 rt 畫面對不上，驗收無效 |
| operator | 部署 agent 到 .50 | 想讓各環境接各自的 MCP，只能多開幾套 agent |
| 開發者 | 新增環境或資料來源 | 不知道哪些 server 有分環境、漏設時不會被擋 |

### Success metrics

| Metric | Target | Measurement |
|--------|--------|-------------|
| 跨環境取數 | 0 次 | 隔離測試：環境 X 的請求只打到環境 X 的 stub；上線後抽查 log 的 `falcon_host` 與 upstream 對應 |
| 未宣告的環境 | 開機即失敗 | 設定測試：漏一個環境時 `Topology` 回錯並指名該環境 |
| 既有部署行為 | 不變 | 不加對照的 config 下，全部既有測試照常通過 |

### Risk and evidence

| Item | Trigger / Source | Mitigation / Decision |
|------|------------------|-----------------------|
| 資料漏到別的環境 | 選錯連線或退回預設 | 依已驗證身分的 host 選；沒有隱性預設；隔離整合測試 |
| 連線數變多 | 共用的 server 在每組連線各連一次 | 網址相同的環境共用一組；數量有上限（環境數 × server 數） |
| 歡迎詞混用環境 | 歡迎詞在開機時預先產生、含 datacenter 數字 | 每個環境組各自產生一批，`/greeting` 依請求的環境挑 |
| 改對照後仍出現舊環境的答案 | session 記憶保存了改對照前、用別的環境資料產生的回答 | 記憶已依 host 分開（`actor_key` v2）；上線時在發布說明提醒，必要時清除該 host 的 session |
| 本機開發被擋 | 本機的預設 host 是 stub（`http://127.0.0.1:8787`），用了對照的 config 沒列它 | 出貨 config 不使用對照；部署用的 config 必須對照自己的預設 host（文件寫明） |
| Evidence | 對話 2026-12-10：rt 接到 QA 的 MCP；`src/server/handler.rs` 每輪取一份 catalog；`src/server/identity.rs` 的 `IdentityContext.falcon_host`；資料中心 W49 比對 | 採 spec 的 per-environment variant 設計 |

---

## 3. Scope

### In scope

- `[mcp.servers.<name>]` 可宣告每個 Falcon 環境的端點（`by_falcon_host`）
- 出貨 config：datacenter 改用 `by_falcon_host`，所有環境指向現在的 `DATACENTER_MCP_URL`；星舟工程的註解範例同樣寫法
- 歡迎詞依環境組分開產生，`/greeting` 依請求的環境挑選
- 開機時為每組不同的端點各建一組 MCP 連線；請求依身分的 Falcon host 選擇
- 開機設定檢查：對照涵蓋 allowlist 每個環境、對照的環境必須在 allowlist、環境變數規則
- `/ready` 分環境回報；`strict` 要求所有環境就緒
- log 帶上 Falcon host，看得出每次 MCP 事件屬於哪個環境
- config、`.env.example`、CLAUDE.md、reference 文件更新

### Out of scope

- 各環境的實際 MCP 位置（使用者之後補）
- agentgateway 路由的開設（DevOps，FU-001）
- 由請求 header 直接指定 gateway 環境（`X-Env`）
- eval CLI 跑多個環境（維持預設環境）

---

## 4. Flow

```mermaid
flowchart TD
  A[BFF 請求帶 token 與 X-Falcon-Api-Base-Url] --> B{host 在 allowlist?}
  B -->|否| E[401 identity.falcon_host_unknown（既有）]
  B -->|是| C[該 host 的 Falcon 驗 token、查權限]
  C --> D[依 identity.falcon_host 取該環境的工具清單快照]
  D --> F[權限 ∩ intent ∩ 可用性]
  F --> G[只呼叫該環境的 MCP 端點]
  G --> H[回答]
  F -->|該環境的 server 不可用| I[upstream.source_unavailable（不改用別的環境）]
```

---

## 5. Functional Requirements (FR)

### FR-001: 依身分環境選擇 MCP 連線

**使用者價值**: 每個環境的使用者拿到的資料來自該環境，答案與畫面一致。

**Behavior**: 一輪問答開始時，依 `identity.falcon_host` 取得該環境的工具清單快照；本輪的授權、prompt、工具清單與工具呼叫都只用這份。

**Input**:

| Field | Required | Notes |
|-------|----------|-------|
| `identity.falcon_host` | Yes | 已正規化、已通過該 Falcon 驗證的 host |

**Output**:

| Field | Notes |
|-------|-------|
| 工具呼叫目的地 | 只會是該 host 對應的 MCP 端點 |

**Data source**: Existing identity layer（`src/server/identity.rs`）與 tool catalog（`src/tool_catalog.rs`）

**Permissions / Visibility**: 不變；權限仍由該 host 的 Falcon 決定

**Boundary conditions**:

- 沒帶 `X-Falcon-Api-Base-Url` 的請求使用預設 host 的對照（與身分驗證一致）
- 同一輪中途發布新的工具清單，本輪仍用開始時那份

### FR-002: 宣告式環境對照

**使用者價值**: operator 只改 config 與環境變數就能讓某台 server 分環境，不用多開 agent。

**Behavior**: `[mcp.servers.<name>]` 擇一宣告 `url_env`（所有環境共用）或 `by_falcon_host`（每個環境各自的 `url_env`／`token_env`，或 `disabled = true`）；多個環境可指向同一個變數。標成停用的環境沒有這台 server，需要它的請求回「來源不可用」。

**Input**:

| Field | Required | Notes |
|-------|----------|-------|
| `url_env` | 二擇一 | 共用端點 |
| `by_falcon_host.<host>.url_env` | 二擇一 | 該環境的端點變數，結尾 `_MCP_URL` |
| `by_falcon_host.<host>.token_env` | No | 結尾 `_MCP_TOKEN` |
| `by_falcon_host.<host>.disabled` | No | `true` 表示該環境不接這台 server；不可與 `url_env` 並存 |

**Output**:

| Field | Notes |
|-------|-------|
| 每個 host 的連線組 | 端點相同的 host 共用一組 |

**Data source**: New `config/config.toml` 欄位

**Permissions / Visibility**: operator

**Boundary conditions**:

- 不使用 `by_falcon_host` 的 config，行為與現在完全相同

### FR-003: 開機設定檢查（fail fast）

**使用者價值**: 設定錯誤在接流量之前就被擋下，不會悄悄給錯資料。

**Behavior**: 開機時檢查：同一台 server 不可同時有 `url_env` 與 `by_falcon_host`、也不可兩者皆無；`by_falcon_host` 必須涵蓋 allowlist 的每個 host（停用也算涵蓋）；正規化後重複的 host key 擋下；宣告的變數必須有值；同一個變數不可一處當 URL、一處當 token；沒被宣告的 `*_MCP_URL`／`*_MCP_TOKEN` 仍擋下；任何環境解析後不可沒有 server。對照裡多出 allowlist 以外的 host 只記警告（永遠不會被選到）。

**Data source**: Existing `src/mcp_topology.rs` 規則延伸

**Permissions / Visibility**: operator（錯誤訊息只寫 server 名、host、變數名，不寫值）

**Boundary conditions**:

- `FALCON_API_ALLOWED_BASE_URLS` 覆寫 allowlist 時，以覆寫後的清單檢查；預設 host 一定在 allowlist 內，所以也一定要有對照

### FR-004: `/ready` 分環境回報

**使用者價值**: 部署檢查看得出哪個環境的 MCP 沒接好。

**Behavior**: 既有欄位語意不變（代表預設環境）；新增每個環境組的 server 狀態；`?strict=true` 要求所有環境組都就緒（停用的 server 不列入）；非 strict 只看預設環境組，與現在相同。

**Data source**: Existing `/ready` handler

**Permissions / Visibility**: 服務 bearer（既有）

**Boundary conditions**:

- 沒有分環境時，新欄位只有一組，內容等於既有欄位

### FR-006: 歡迎詞依環境

**使用者價值**: 歡迎詞裡的數字來自使用者自己環境的資料。

**Behavior**: 每個環境組在背景各自產生歡迎詞；`/greeting` 依請求選到的 Falcon host 取該組的歡迎詞；沒帶 host 的請求用預設 host 的組。權限範圍判斷（完整／中性）不變。

**Data source**: Existing `src/server/greeting.rs`、`/greeting` handler

**Permissions / Visibility**: 不變

**Boundary conditions**:

- 某組歡迎詞尚未產生：沿用既有行為（503 或中性歡迎詞）

### FR-005: 可觀測性

**使用者價值**: 出問題時能從 log 看出是哪個環境、哪個 upstream。

**Behavior**: MCP 連線組的事件 log 帶環境組標籤；每輪問答的 log span 帶 `falcon_host`，並延伸到實際執行工具呼叫的背景 task；audit 的回應完成／失敗事件帶 `falcon_host`。

**Data source**: Existing tracing

**Permissions / Visibility**: operator（只記 host 與 server 名，不記 URL 或 token）

**Boundary conditions**:

- 不新增會洩漏內部 URL 的欄位

---

## 6. Non-functional Requirements (NFR)

| Category | Requirement |
|----------|-------------|
| Performance | 請求路徑不建立任何 MCP 連線，選擇為記憶體查表（測試以 stub 確認選擇過程不產生網路呼叫） |
| Security / Compliance | 環境之間不共用 MCP 連線、token、session；token 只送往自己的端點；沒有隱性退回預設 |
| Accessibility | N/A，無 UI |
| Compatibility | 不改 BFF 契約（沿用 `X-Falcon-Api-Base-Url`）；`/ready` 只新增欄位；不加對照的 config 行為不變 |

---

## 7. Error Scenarios (ERR)

### ERR-001: 對照沒涵蓋某個環境

**Trigger**: server 用了 `by_falcon_host`，allowlist 中有 host 沒列

**Expected behavior**: 開機失敗，錯誤指名 server 與缺的 host

**Recovery**: 補上該 host 的對照（可指向既有變數）後重啟

### ERR-002: 對照列了不在 allowlist 的環境

**Trigger**: `by_falcon_host` 有 allowlist 以外的 host（例如以環境變數縮小了 allowlist）

**Expected behavior**: 開機繼續，記一筆警告指名 server 與 host；該對照不會被使用

**Recovery**: 若是拼字錯誤，修正後重啟

### ERR-003: 某環境的 MCP 執行中不可用

**Trigger**: 該環境組的 server 斷線

**Expected behavior**: 該環境需要此 server 的請求回 `upstream.source_unavailable`；不改用其他環境；其他環境不受影響

**Recovery**: 連線組自動重連（既有機制）

### ERR-004: server 宣告不明確

**Trigger**: 同時有 `url_env` 與 `by_falcon_host`，或兩者皆無

**Expected behavior**: 開機失敗，錯誤指名 server

**Recovery**: 擇一保留

### ERR-005: 請求來自停用該 server 的環境

**Trigger**: rt 標成 `disabled`，rt 使用者問需要該 server 的問題

**Expected behavior**: 回 `upstream.source_unavailable`；不改用其他環境的端點

**Recovery**: 該環境的路由開好後改對照、重啟

---

## 8. Acceptance Criteria (AC)

### AC-001: rt 請求只打 rt 端點

```gherkin
Given starcharger_eng 宣告 rt→RT 端點、其他 host→QA 端點，兩個 stub 都提供工程工具
When 以 rt host 的身分送出需要工程工具的問題
Then 只有 RT stub 收到 tools/call，QA stub 沒有
```

### AC-002: 預設環境不受影響

```gherkin
Given 同 AC-001 的設定
When 以不帶 X-Falcon-Api-Base-Url 的身分送出同樣的問題
Then 只有預設 host 對應的 stub 收到 tools/call
```

### AC-003: 漏設環境開機失敗

```gherkin
Given allowlist 有 dev、rt 兩個 host，starcharger_eng 的 by_falcon_host 只列 dev
When 解析 MCP 拓樸
Then 回傳錯誤並指名 starcharger_eng 與 rt
```

### AC-004: 環境不可用時不改用別的環境

```gherkin
Given rt 的工程 stub 不可用、QA 的工程 stub 可用
When 以 rt host 的身分送出需要工程工具的問題
Then 回應為 upstream.source_unavailable，且 QA stub 沒有收到 tools/call
```

### AC-005: 全部指向同一位置時行為不變

```gherkin
Given 出貨的 config/config.toml（datacenter 的 by_falcon_host 全部指向 DATACENTER_MCP_URL）
When 開機並執行完整測試套件
Then 全部通過，且只建立一組 MCP 連線
```

### AC-006: `/ready` 分環境回報

```gherkin
Given 兩個環境組，其中 rt 組的工程 server 不可用
When 呼叫 /ready?strict=true
Then 回 503，且回應列出 rt 組的工程 server 為 unavailable
```

### AC-007: 停用的環境不會拿到別的環境資料

```gherkin
Given starcharger_eng 對 rt 設 disabled、其他 host 指向 QA stub
When 以 rt host 的身分送出需要工程工具的問題
Then 回應為 upstream.source_unavailable，QA stub 沒有收到 tools/call，且 /ready?strict=true 不因 rt 缺工程 server 而回 503
```

### AC-008: allowlist 由環境變數覆寫

```gherkin
Given FALCON_API_ALLOWED_BASE_URLS 只列 rt，預設 host 為 dev，對照列了 dev、rt、prod
When 解析 MCP 拓樸
Then 開機成功、只建立 dev 與 rt 的環境組，並對 prod 記一筆警告
```

### AC-009: log 看得出環境

```gherkin
Given 以 rt host 的身分送出問題，且 rt 組的工程 stub 回傳錯誤
When 讀取這一輪的 log
Then 工具呼叫的警告 log 帶有 falcon_host=rt.hdre-eomc.com
```

> v1.2.1：log 與 audit 只記 host、不含 scheme（`fault_taint`／`mcp_error_taint` 規定 log 與 audit 不得出現 URL）。

### AC-010: 歡迎詞依環境

```gherkin
Given dev 組與 rt 組各已產生一則不同的歡迎詞
When 分別以 dev 與 rt 的 X-Falcon-Api-Base-Url 呼叫 /greeting
Then 各自拿到自己那組的歡迎詞
```

### AC-011: 單組 API 接受全部相同的對照

```gherkin
Given 出貨的 config（對照存在但所有環境指向同一變數）
When 以既有的單組開機入口（start_mcp）啟動
Then 啟動成功，行為與改版前相同
```

---

## 9. UI / UX

UI: N/A (has_ui=false)

---

## 10. Dependencies & Constraints

- **Upstream**: agentgateway 開設各環境路由（FU-001）；Falcon allowlist（既有 `[identity].allowed_base_urls`）
- **Downstream**: falcon-client BFF（不需改）；.50 部署的 config 與環境變數；`/ready` 的部署檢查
- **Breaking change**: No（不使用新欄位時行為不變；`/ready` 只新增欄位）
- **Assumptions**: 每個 Falcon 環境的 token 只能由該環境的 Falcon 驗證通過（既有身分設計的前提）

---

## 11. Related Documents

| Document | Link |
|----------|------|
| Spec | `docs/work/mcp-per-env-routing/spec.md` |
| QA Plan | N/A |
| Design | [`spec.md`](spec.md) |
| Ticket | N/A |

---

## 12. Gate 1 Check

- [x] Every FR has user value, data source, permissions, and boundary conditions.
- [x] Every AC uses Given-When-Then and has an executable precondition.
- [x] ERR covers the main failure and recovery path.
- [x] Scope, dependencies, breaking change, and assumptions are explicit.
- [x] Blocking FU is closed; non-blocking FU has owner and close-by point.
- [x] NFR has measurable target or N/A + reason.
- [x] UI evidence matches `has_ui`.
- [x] `scripts/check-prd.py` result is PASS（skill-commons v0.10.0 的腳本）.
