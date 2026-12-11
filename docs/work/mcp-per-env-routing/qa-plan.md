# MCP 依 Falcon 環境分流 QA 方案

**PRD**: `docs/work/mcp-per-env-routing/prd.md` v1.2.0
**Spec**: `docs/work/mcp-per-env-routing/spec.md` v1.3.0
**Capabilities**: `has_ui=false` · `has_api=true` · `typed_contracts=true` · `has_e2e=false`

---

## Selected Seam

| Field | Decision |
|---|---|
| Spec seam ID | SEAM-001 |
| Spec reference | spec.md#selected-seam |

---

## 1. Traceability

| Source | Behavior / Risk | Test ID | Level | Evidence |
|--------|-----------------|---------|-------|----------|
| AC-001 | rt 請求只打 rt 組的 stub | TC-001 | L4 | `cargo test --lib env_routing` |
| AC-002 | 沒帶 host header 用預設組 | TC-002 | L4 | `cargo test --lib env_routing` |
| AC-003 / ERR-001 | 漏設 host 開機失敗並指名 | TC-003 | L2 | `cargo test --lib mcp_topology` |
| AC-004 / ERR-003 | 該組斷線回 source_unavailable，不改用別組 | TC-004 | L4 | `cargo test --lib env_routing` |
| AC-005 | 出貨 config 只建一組、全套測試通過 | TC-005 | L4 | `cargo test`（全套）＋ `shipped_config_resolves_to_one_variant` |
| AC-006 | strict `/ready` 回報各組、任一組不可用回 503 | TC-006 | L4 | `cargo test --lib env_routing_strict_ready` |
| AC-007 / ERR-005 | 停用環境不打別組；strict `/ready` 不因停用而 503 | TC-007 | L4 | `cargo test --lib env_routing` |
| AC-008 / ERR-002 | allowlist 覆寫：只建清單內的組，多餘 host 警告 | TC-008 | L2 | `cargo test --lib mcp_topology` |
| AC-009 | 工具呼叫 log 帶 falcon_host | TC-009 | L4 | `cargo test --lib env_routing`（`install_tracing_capture`） |
| AC-010 | `/greeting` 依 host 取該組歡迎詞 | TC-010 | L4 | `cargo test --lib env_routing_greetings` |
| AC-011 | 單組入口接受全部相同的對照 | TC-011 | L2 | `cargo test --lib -- mcp_topology boot` |
| ERR-004 | 宣告不明確（同時有／皆無／disabled 又有 url_env） | TC-ERR04 | L2 | `cargo test --lib mcp_topology` |
| ERR-001 | 漏設 host 的錯誤訊息只含 server、host，不含值 | TC-ERR01 | L2 | `cargo test --lib mcp_topology` |

---

## 2. Test Cases

### TC-001: rt 請求只打 rt 組

**Source**: AC-001 / spec: `CatalogRouter`、handler 選擇點
**Level**: L4
**Applicability**: always
**Precondition**: 兩組 stub（rt、預設），兩組都提供工程工具；身分 host 為 rt
**Steps**:

```text
Given AppState 掛 rt 組與預設組，各自一個記錄 tools/call 的 stub
When 以 rt host 的身分送出需要該工具的問題
Then rt stub 收到 tools/call，預設組 stub 沒有
```

**Implementation notes**: `src/server/handler.rs` 測試模組，以 `test_support` 新 helper 建兩組

### TC-002: 預設 host

**Source**: AC-002
**Level**: L4
**Precondition**: 同 TC-001；請求不帶 `X-Falcon-Api-Base-Url`
**Steps**:

```text
Given 同 TC-001
When 以預設 host 的身分送出同一題
Then 只有預設組 stub 收到 tools/call
```

### TC-003: 漏設 host

**Source**: AC-003、ERR-001
**Level**: L2
**Precondition**: allowlist = dev、rt；對照只列 dev
**Steps**:

```text
Given 上述 config 與 EnvView
When Topology::resolve_variants
Then Err(MissingHostMapping { server, host = rt })
```

### TC-004: 該組斷線

**Source**: AC-004、ERR-003
**Level**: L4
**Precondition**: rt 組的 stub 不提供工具（不可用）、預設組可用
**Steps**:

```text
Given rt 組 catalog 缺該工具
When 以 rt 身分送出需要該工具的問題
Then SSE 回 upstream.source_unavailable，預設組 stub 沒有收到 tools/call
```

### TC-005: 出貨 config

**Source**: AC-005
**Level**: L4
**Precondition**: 出貨 `config/config.toml`
**Steps**:

```text
Given 出貨 config 與四個環境的 allowlist
When resolve_variants
Then 只有 1 組；且 cargo test 全套通過
```

### TC-006: /ready 分組

**Source**: AC-006
**Level**: L4
**Precondition**: 兩組，rt 組有一台 server unavailable
**Steps**:

```text
Given 上述 AppState
When GET /ready?strict=true
Then 503，mcp_variants 列出 rt 組該 server 為 unavailable；mcp 欄位仍只代表預設組
```

### TC-007: 停用環境

**Source**: AC-007、ERR-005
**Level**: L4
**Precondition**: rt 組沒有工程 server（disabled）
**Steps**:

```text
Given rt 組 topology 不含該 server
When 以 rt 身分問需要它的問題；並呼叫 /ready?strict=true
Then 問答回 upstream.source_unavailable 且沒有任何 stub 收到該工具呼叫；/ready 不因該 server 回 503
```

### TC-008: allowlist 覆寫

**Source**: AC-008、ERR-002
**Level**: L2
**Precondition**: allowlist 只有 dev、rt（預設 dev），對照列 dev、rt、prod
**Steps**:

```text
Given 上述 config
When resolve_variants
Then Ok；組的 hosts 聯集 = {dev, rt}；warnings 含 prod
```

### TC-009: log 帶 host

**Source**: AC-009
**Level**: L4
**Precondition**: `install_tracing_capture`；rt 組 stub 回錯
**Steps**:

```text
Given 以 rt 身分送出問題
When 讀取 capture 的 log
Then 工具呼叫相關 log 行含 falcon_host=https://rt…
```

### TC-010: 歡迎詞依環境

**Source**: AC-010
**Level**: L4
**Precondition**: 兩組各放一則不同歡迎詞
**Steps**:

```text
Given AppState 兩組歡迎詞分別為 A、B
When /greeting 分別帶兩個 host
Then 拿到各自那組的歡迎詞
```

### TC-011: 單組入口

**Source**: AC-011
**Level**: L2
**Precondition**: 出貨 config（對照全部相同）
**Steps**:

```text
Given 出貨 config
When Topology::resolve
Then Ok 且只有 datacenter 一台；對照解析出多組時回 MultipleVariants 錯誤
```

### TC-ERR04: 宣告不明確

**Source**: ERR-004
**Level**: L2
**Precondition**: 三種錯誤 config
**Steps**:

```text
Given url_env 與 by_falcon_host 並存／皆無／entry 同時 disabled 又有 url_env
When resolve_variants
Then 分別回 AmbiguousEndpoint／NoEndpoint／AmbiguousEndpoint
```

### TC-ERR01: 錯誤訊息不含值

**Source**: ERR-001
**Level**: L2
**Precondition**: 漏設 host，環境變數含 URL 與 token 值
**Steps**:

```text
Given 上述
When resolve_variants 失敗
Then 錯誤 Display 只含 server、host、變數名，不含 URL 或 token 值
```

---

## 3. Boundary Tests

| Test ID | Boundary | Expected behavior | Source |
|---------|----------|-------------------|--------|
| TC-B01 | 兩個 key 正規化後相同 | DuplicateHost | FR-003 |
| TC-B02 | 同一變數一處當 URL、一處當 token | 開機失敗 | FR-003 |
| TC-B03 | 某 host 所有 server 都停用 | EmptyVariant | FR-003 |
| TC-B04 | 兩 host 解析出相同端點集合 | 合為一組 | FR-002 |
| TC-B05 | `tool_catalog_for` 查不到 host（多組） | internal error，不退回預設 | FR-001 |
| TC-B06 | 單組時任何 host（含 eval 合成 host） | 回該組 | FR-001 |

---

## 4. Capability-specific Tests

| Capability | Required tests | Evidence |
|------------|----------------|----------|
| `has_ui` | N/A | N/A (has_ui=false) |
| `has_api` | L4：TC-001、002、004、006、007、009、010 | `cargo test` |
| `typed_contracts` | `cargo check`、clippy | `cargo clippy --all-targets --all-features -- -D warnings` |
| `has_e2e` | N/A | N/A (has_e2e=false) |

---

## 5. Test Matrix

| Level | Scope | Count | Command / Evidence |
|-------|-------|------:|--------------------|
| L2 Unit | topology、router | 9 | `cargo test --lib -- mcp_topology catalog_router` |
| L3 Component | N/A | 0 | N/A |
| L4 Integration | handler／/ready／greeting／boot | 8 | `cargo test` |
| L5 E2E | N/A | 0 | N/A |

---

## 6. Mock / Fixture Plan

| Dependency | Strategy | Contract source |
|------------|----------|-----------------|
| MCP server | `test_support` in-memory stub（`stub_mcp_with_tools`），每組一個 | spec Contracts |
| Falcon 權限 | `ScriptedPermissionsProvider` | 既有 |
| 環境變數 | `EnvView::from_pairs` | 既有 |

---

## Machine traceability gate

- [x] Every PRD AC maps to at least one test.
- [x] Every PRD ERR maps to at least one error or recovery test.
- [x] Every test has a source ID and level.
- [x] Capability-disabled sections are marked N/A rather than filled with fake assets.
- [x] Mock or fixture data follows the Spec/API contract.
- [x] Representative test evidence is executable or has a concrete command.

---

## Related Documents

| Document | Link |
|----------|------|
| PRD | `docs/work/mcp-per-env-routing/prd.md` |
| Spec | `docs/work/mcp-per-env-routing/spec.md` |
