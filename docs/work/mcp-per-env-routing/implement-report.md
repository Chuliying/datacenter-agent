# Implement Report：MCP 依 Falcon 環境分流

Execution Mode: `team-feature`
Executed At: 2026-12-11 16:30 +08:00
Branch: `docs/mcp-per-env-routing`（base `c365416`）

## 結果

- 同一個 runtime 依身分驗過的 Falcon host 選 MCP 連線組（variant）。datacenter 與星舟工程都可分環境。
- 出貨 config 每個環境都指向 `DATACENTER_MCP_URL`，解析後只有一組，行為跟改版前相同。
- 之後補環境位置只改 config 與環境變數，不用改程式。

## 任務與 commit

| Task | Commit | 內容 |
|---|---|---|
| T01 | `83e7de9` | `by_falcon_host` 設定、`Topology::resolve_variants`、開機規則與錯誤 |
| T02 | `91f8fd2` | 身分設定開機解析一次；fleet 帶 `mcp_variant` 標籤 |
| T03 | `a1c9c49` | 每組一個 `McpFleet`、`CatalogRouter`、`AppState.catalogs`、涵蓋檢查 |
| T04 | `ea848ee` | 問答兩處依 host 取 catalog（查不到 fail closed）；pipeline span 與 audit 帶 `falcon_host` |
| T05 | `f78a172` | `/ready` 新增 `mcp_variants`；歡迎詞每組一池、`/greeting` 依 host 取 |
| T06 | `89b832b` | 出貨 config、live eval 退回預設組、reference 文件、CLAUDE.md、`.env.example`、CHANGELOG |
| T07 | `0ae4589` | `cargo fmt`；CI 全套 |

## RED → GREEN

- T01：先寫程式再補測試（偏離測試先行）。補救：拿掉涵蓋檢查、拿掉空組檢查各做一次 mutation，對應測試都會失敗。
- T03：`a_router_missing_an_allowed_host_fails_assembly`、`each_variant_routes_to_its_own_upstream` 先 RED。
- T04：3 支 `env_routing` 測試先 RED（rt 請求打到預設組、log 與 audit 沒有 host）。把 `run_chat_stream` 改回 `tool_catalog()` 做 mutation，SSE 測試會失敗。
- T05：`env_routing_strict_ready_reports_every_variant` RED（舊版只看預設組，strict 回 200）；歡迎詞測試先因 `Greetings::pool` 不存在而編譯失敗。

## 實作時的修正

- **log 與 audit 不可含 URL。** T04 第一版寫入 `https://…`，`fault_taint`／`mcp_error_taint` 有 10 支測試失敗。
  - 改用 `host_label()` 去掉 scheme，log、audit、`/ready` 都只記 `rt.hdre-eomc.com`。
  - PRD AC-009 升 v1.2.1，spec 升 v1.3.1，都補了這點。
- **`VariableRoleConflict` 拿掉。** URL 與 token 的變數後綴不同，這個錯誤走不到。
- **`/greeting` 沒帶 token 時：** header 的 host 在允許清單內就用那組，否則用預設組（寫進 spec v1.3.1）。
- **非預設組的 strict `/ready`：** 只檢查那組有宣告的 server。被 `disabled` 的 server 不在組裡，也不要求它的工具。

## 沒做的事

- live eval 多組時退回預設組的那段 match 沒有專屬測試。`start_mcp_default_variant` 本身有 boot 測試；這個分支要真的 Falcon 設定才走得到。
- 各環境實際的 MCP 位置、agentgateway 路由：等 DevOps（見 [DevOps 配合說明](devops-guide.md)）。

## Execution Checklist

```text
Skill: implement
Executed At: 2026-12-11 16:30 +08:00
Files: 35 files（src 17、docs 12、config／env／CHANGELOG／CLAUDE.md）
Report: docs/work/mcp-per-env-routing/implement-report.md

Step 1: 環境與邊界 - PASS
  Evidence: team-feature；spec v1.3.0 已核可；guardrails 已讀（secret 只從 env、/health 不動、/ready 只加欄位、version = 1 不動）
Step 2: RED-GREEN-REFACTOR - PASS（T01 例外，見上）
  Evidence: T03–T05 RED 後 GREEN；3 個 mutation check
Step 3: 專案模式與完整驗證 - PASS
  Evidence: CI 七步全過

Gate:
  type-check: PASS（cargo build --all-targets）
  lint: PASS（fmt --check + clippy -D warnings）
  test: PASS（lib 613/613，全部 test binary 715 passed，0 failed）
  UI mockup: N/A
```

## 驗證證據（2026-12-11）

| 指令 | 結果 |
|---|---|
| `cargo fmt -- --check` | PASS |
| `cargo clippy --all-targets --all-features -- -D warnings` | PASS |
| `cargo test` | PASS（715 passed，0 failed） |
| `cargo test --lib mcp_topology` | PASS |
| `cargo test --lib -- appstate mcp_fleet` | PASS |
| `cargo test --lib env_routing` | PASS（9/9） |
| `cargo run --bin eval -- --pipeline-only` | PASS（passed=3） |
| `cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` | PASS（passed=2） |
| `bash scripts/check-doc-links.sh` | PASS |
| `bash scripts/check-error-format.sh` | PASS（0 hits） |

## Security Preflight

- secret scan：diff 沒有 key、token、密碼。config 只寫變數名，不寫值。
- 不退回別的環境：找不到組就回 `server.internal`，不用預設組，避免 rt 使用者讀到 dev 資料。
- log／audit／`/ready` 不帶 URL：由既有 taint 測試把關。
- dependency audit：N/A（沒改 Cargo.toml／Cargo.lock）。

## Documentation Impact

- `docs/reference/modules/mcp-client.md`：新增「依 Falcon 環境分組」。
- `docs/reference/endpoints/ready.md`、`greeting.md`：`mcp_variants` 與分池。
- `CLAUDE.md`、`.env.example`、`config/config.toml` 註解、`CHANGELOG.md`。
