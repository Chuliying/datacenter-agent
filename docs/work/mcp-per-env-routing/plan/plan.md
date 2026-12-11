# Plan: mcp-per-env-routing

## Plan

- Format: canonical-v2
- Concurrency: 1
- Intent: 同一個 runtime 依身分的 Falcon host 選擇 MCP 連線組；datacenter 與星舟工程都可分環境，本期出貨 config 全部指向現在的位置。
- Scope: spec v1.3.0 的 Steps S1–S13（含 S6b）。設計與理由只寫在 spec，這裡只引用。
- Non-goals: 各環境實際 MCP 位置、agentgateway 路由開設、`X-Env` header、eval 跑多組、push／PR／merge。

執行規則：

- 測試先行；每個任務一個 commit，訊息標明 Txx。
- 驗證證據寫進 [`../implement-report.md`](../implement-report.md)。
- 不連真實上游、不用真實憑證。

## Sources

- local: ../prd.md
- local: ../spec.md
- local: ../qa-plan.md
- user: mcp-per-env-routing-approval-2026-12-11

## Tasks

### T01 | config-and-topology

- Status: done
- Depends On: []

#### Intent

spec S1、S2：設定欄位與 `Topology::resolve_variants`，含全部開機規則。

#### Expected Result

`McpServerConfig` 支援 `by_falcon_host`；`resolve_variants` 依 allowlist 分組並回警告；舊 `resolve` 接受全部相同的對照。

#### Definition of Done

- TC-003、TC-008、TC-011、TC-ERR01、TC-ERR04、TC-B01～B04 通過。
- 既有 `mcp_topology` 測試不變且通過。

#### Verification

- cargo test --lib mcp_topology

#### Verification Evidence

- PASS | local:../implement-report.md | cargo test --lib mcp_topology

### T02 | identity-once-and-fleet-label

- Status: done
- Depends On: [T01]

#### Intent

spec S3、S4：身分設定在 main 解析一次；`McpFleet` 收 `label` 並掛 span，`granted` 依組過濾。

#### Expected Result

`AppState::new` 收已解析的身分設定；fleet 的 log 帶組名。

#### Definition of Done

- 既有 identity 與 fleet 測試通過。

#### Verification

- cargo test --lib -- appstate mcp_fleet

#### Verification Evidence

- PASS | local:../implement-report.md | cargo test --lib -- appstate mcp_fleet

### T03 | boot-variants-and-router

- Status: done
- Depends On: [T02]

#### Intent

spec S5、S6：`start_mcp_variants`、`start_mcp_default_variant`、平行啟動與關機、`CatalogRouter`、`AppState.catalogs`、`tool_catalog_for`、路由涵蓋檢查。

#### Expected Result

`AppState` 只有 `catalogs` 一個 catalog 來源；單組時任何 host 回該組；多組時查不到回 `None`。

#### Definition of Done

- TC-005、TC-B05、TC-B06 通過；既有全套測試通過。

#### Verification

- cargo test

#### Verification Evidence

- PASS | local:../implement-report.md | cargo test

### T04 | handler-routing-log-audit

- Status: done
- Depends On: [T03]

#### Intent

spec S8、S9：問答兩處依 host 取 catalog、span 帶 `falcon_host`、背景 pipeline 掛 span、`AuditCtx.falcon_host`。

#### Expected Result

rt 請求只打 rt 組；log 與 audit 看得出環境。

#### Definition of Done

- TC-001、TC-002、TC-004、TC-007（問答部分）、TC-009 通過。

#### Verification

- cargo test --lib env_routing

#### Verification Evidence

- PASS | local:../implement-report.md | cargo test --lib env_routing

### T05 | ready-and-greeting

- Status: done
- Depends On: [T04]

#### Intent

spec S6b、S10：`/ready` 新增 `mcp_variants`；歡迎詞每組一份、`/greeting` 依 host 取。

#### Expected Result

strict `/ready` 涵蓋所有組並跳過停用的 server；各環境拿到自己的歡迎詞。

#### Definition of Done

- TC-006、TC-007（`/ready` 部分）、TC-010 通過；既有 `/ready`、`/greeting` 測試不變且通過。

#### Verification

- cargo test --lib env_routing

#### Verification Evidence

- PASS | local:../implement-report.md | cargo test --lib env_routing

### T06 | eval-main-docs

- Status: done
- Depends On: [T05]

#### Intent

spec S11、S12：eval 用預設組入口；main banner 與關機；出貨 config、`.env.example`、CLAUDE.md、reference、CHANGELOG。

#### Expected Result

出貨 config 對照全部指向 `DATACENTER_MCP_URL`，開機只有一組；文件說明新寫法。

#### Definition of Done

- 兩支 eval 與 doc link 檢查通過。

#### Verification

- cargo run --bin eval -- --pipeline-only
- bash scripts/check-doc-links.sh

#### Verification Evidence

- PASS | local:../implement-report.md | cargo run --bin eval -- --pipeline-only
- PASS | local:../implement-report.md | bash scripts/check-doc-links.sh

### T07 | full-ci

- Status: done
- Depends On: [T06]

#### Intent

spec S13：CI 全套。

#### Expected Result

所有 CI 步驟通過。

#### Definition of Done

- fmt、clippy、test、兩支 eval、doc links、error-format 全部通過。

#### Verification

- cargo fmt -- --check
- cargo clippy --all-targets --all-features -- -D warnings
- cargo test
- cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- bash scripts/check-error-format.sh

#### Verification Evidence

- PASS | local:../implement-report.md | cargo fmt -- --check
- PASS | local:../implement-report.md | cargo clippy --all-targets --all-features -- -D warnings
- PASS | local:../implement-report.md | cargo test
- PASS | local:../implement-report.md | cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json
- PASS | local:../implement-report.md | bash scripts/check-error-format.sh

## Change Log

- 2026-12-11: Created the canonical plan from spec v1.3.0.
- 2026-12-11: T01–T07 done（commits 83e7de9、91f8fd2、a1c9c49、ea848ee、f78a172、89b832b、0ae4589）；多個測試篩選改成 `cargo test --lib -- a b`；T05 測試名改為 `env_routing_*`。證據見 implement-report。
