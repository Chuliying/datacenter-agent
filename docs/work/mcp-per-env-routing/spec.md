# MCP 依 Falcon 環境分流 技術規格

**Story ID**: S-MCP-ENV-01
**Spec 版本**: v1.0.0
**對應 PRD**: `docs/work/mcp-per-env-routing/prd.md` @ v1.0.0
**Stage**: awaiting-approval

## Capability Snapshot

| Capability | Value | Evidence |
|---|---|---|
| `has_ui` | false | `.agent/project-manifest.md` Stack：`has_ui: false` |
| `has_api` | true | manifest `has_api: true`；本案影響 `/ready` 回應與 MCP 上游呼叫，契約來源 `docs/reference/index.md`、`docs/reference/endpoints/ready.md` |
| `typed_contracts` | true | manifest `types_entry: src/model.rs`；本案契約為 Rust 型別（`src/config.rs`、`src/mcp_topology.rs`、`src/server/dto.rs`），以 `cargo check` 驗證 |
| `has_e2e` | false | manifest `has_e2e: false` |

## Version History / 版本歷史

| Version | Updated at | Change | Impact | PRD version | Author |
|---|---|---|---|---|---|
| v1.0.0 | 2026-12-11 10:30 | 初版 | MCP 拓樸、開機、AppState、handler、`/ready` | PRD v1.0.0 | Claude（與 Liying 對話整理） |

## 現況（基準 `c365416`）

```text
開機：AppConfig → check_grants → Topology::resolve(config, env) → McpFleet::start → 一個 CatalogReceiver
請求：bearer → identity（X-Falcon-Api-Base-Url 選 Falcon、驗 token）→ handler 取 state.tool_catalog()
      → authz（boot ∩ 權限 ∩ intent）→ 可用性判斷 → LLM／MCP（catalog.route 找 server handle）
```

- 每輪只取一份 catalog（`src/server/handler.rs` 兩處註明「ONE catalog snapshot for the whole turn」），後續授權、prompt、工具陣列、路由都用它。
- `IdentityContext.falcon_host`（`src/server/identity.rs`）在 handler 之前已確定，且只會是 allowlist 內、已正規化的 host。
- MCP 連線由 `McpFleet`（`src/mcp_fleet.rs`）管理：每台 server 一個 task、重連、重讀清單，透過 `watch` 發布新的 `ToolCatalog`。
- 歡迎詞在背景用 `state.catalog` 產生，取資料只用 `InsightGrants::greeting_fetcher()`，已排除星舟工程工具（`src/config.rs`）。
- session 記憶以 `actor_key` 分隔，`v2:` 格式已含 host（`src/server/actor.rs`），不會跨環境混用。

## 最佳實踐對照

| 來源 | 要點 | 本設計怎麼用 |
|---|---|---|
| AWS「Tenant routing strategies for SaaS」 | 租戶從已驗證的身分（token）取得；silo 模式下路由到租戶專屬資源；對照表放低延遲查表 | 以 `identity.falcon_host`（該 Falcon 已驗過 token）當路由鍵；環境→連線組是記憶體查表 |
| OWASP「Fail securely／Deny by default」 | 失敗時回到安全狀態；未明確允許就拒絕；明確設定優於隱性預設 | 對照必須涵蓋每個環境，沒有隱性退回；某環境不可用時回錯，不改用別的環境 |
| Microsoft「Bulkhead pattern」 | 每個下游一個獨立連線池，故障不擴散 | 每組不同端點一個獨立 `McpFleet`；rt 斷線不影響其他環境 |
| Twelve-Factor（III Config、IV Backing services、X Dev/prod parity） | 端點與憑證放環境變數；後端服務是可替換的附加資源；各環境盡量一致 | 對照寫在 config，URL／token 只在環境變數；各環境同一份程式、不同附加資源 |
| 啟動時驗證設定（fail fast） | 設定錯誤在開機時就失敗，不等到第一個請求 | 對照涵蓋、allowlist、變數規則全部在 `Topology` 解析時檢查 |
| MCP 閘道實務（Gravitee、agentgateway） | 依環境／租戶把請求對應到專屬 MCP server 池；記錄使用者、upstream | 環境組對應 gateway 的 `/mcp/<專案>/<環境>`；log 帶 host 與 server 名 |
| MCP 2026-07-28 規格（stateless） | 協定去掉 session，請求各自獨立 | 目前不依賴；日後 client 支援每請求 header 時，可評估改成單一連線帶環境 header（見 D-007） |

## 設計推導（第一性原則）

**要保證的事**：使用者拿到的資料，必須來自「驗證這個使用者的那個環境」所對應的資料來源。

**已知事實**

1. 請求屬於哪個環境，在進入 handler 前就已確定且經過驗證：token 只能被發出它的 Falcon 驗過。
2. MCP 連線是長連線，開機時建立，有握手成本與重連監控（`McpFleet`）。
3. 一輪問答需要一份一致的工具清單，中途換清單會讓授權與路由對不上。
4. 資料來源分兩種：會隨環境不同的（星舟工程）與所有環境共用一份的（datacenter）。
5. agentgateway 以網址路徑區分環境；agent 目前無法逐請求加自訂 header。

**推導**

| 由 | 推出 | 對應決策 |
|---|---|---|
| 1 | 路由鍵用已驗證的 `falcon_host`，不是原始 header、不是 prompt、不是模型判斷 | D-001 |
| 3 | 選擇點只能有一個：每輪取 catalog 快照的那一刻 | D-002 |
| 2 | 連線要事先建好，請求只查表；不在請求時臨時連 | D-003 |
| 4 | 「分不分環境」是每台 server 各自的屬性，不是全域開關 | D-004 |
| 要保證的事 | 沒有對照就不能有隱性預設；設定錯在開機擋下 | D-004、D-005 |
| 5 | 每個環境一個網址，以連線組對應，不靠 header | D-003、D-007 |

## Files

| Path | Operation | Purpose |
|---|---|---|
| `src/config.rs` | MODIFY | `McpServerConfig`：`url_env` 改為 `Option`，新增 `by_falcon_host: BTreeMap<String, McpEndpointConfig>`；新增 `McpEndpointConfig { url_env, token_env }`（`deny_unknown_fields`） |
| `src/mcp_topology.rs` | MODIFY | 新增 `Topology::resolve_variants`、`VariantPlan`、`Variant`；新規則與 `TopologyError` 變體；共用變數規則改為「跨 server 不可共用，同一 server 的多個 host 可共用」 |
| `src/boot.rs` | MODIFY | 依 `VariantPlan` 同時啟動多組 `McpFleet`；`BootedMcp` 改為多組；歡迎詞 server 不可分環境的檢查 |
| `src/mcp_fleet.rs` | MODIFY | `start` 多收一個 `label`（環境組名），spawn 的 task 掛上 tracing span；不改監控邏輯 |
| `src/catalog_router.rs` | NEW | `CatalogRouter`：host → `CatalogReceiver`，`for_host` 查不到時回 `None`（呼叫端 fail closed） |
| `src/appstate.rs` | MODIFY | 新增 `catalogs: Arc<CatalogRouter>` 與 `tool_catalog_for(host)`；`catalog` 欄位保留為預設環境；拆出可在開機前呼叫的 `resolve_identity_hosts_from_env` |
| `src/lib.rs` | MODIFY | 掛上 `catalog_router` 模組 |
| `src/server/handler.rs` | MODIFY | 兩處每輪取 catalog 改為 `tool_catalog_for(&identity.falcon_host)`；turn span 加 `falcon_host`；`/ready` 彙整各環境組 |
| `src/server/dto.rs` | MODIFY | `ReadyBody` 新增 `mcp_variants: Vec<ReadyVariant>`（既有 `mcp` 不變） |
| `src/main.rs` | MODIFY | 開機前先解析 allowlist，傳給 boot；`AppState` 接多組；關機逐組 `shutdown` |
| `src/runtime/eval/runner.rs` | MODIFY | live 模式只啟動預設 host 的環境組（`start_mcp_all_ready`）；有分環境卻無法決定預設 host 時回錯 |
| `src/test_support.rs` | MODIFY | 新增建立多環境組 `AppState` 的 helper（兩組 stub） |
| `config/config.toml` | MODIFY | 註解說明 `by_falcon_host`，附範例（保持註解，出貨行為不變） |
| `.env.example` | MODIFY | 範例變數 `STARCHARGER_ENGINEERING_*_MCP_URL` |
| `CLAUDE.md` | MODIFY | 「接上新的 MCP server」補分環境寫法與開機檢查 |
| `docs/reference/modules/mcp-client.md` | MODIFY | 環境組、選擇點、陷阱 |
| `docs/reference/endpoints/ready.md` | MODIFY | `mcp_variants` 欄位與 strict 語意 |
| `CHANGELOG.md` | MODIFY | `[Unreleased]` Added |

## Contracts

### Data Contracts (`typed_contracts` conditional)

| Contract | Source | Shape / fields | Evidence |
|---|---|---|---|
| `McpServerConfig` | `src/config.rs` | `url_env: Option<String>`、`token_env: Option<String>`、`by_falcon_host: BTreeMap<String, McpEndpointConfig>`；`#[serde(default)]` | `cargo check`（實作時） |
| `McpEndpointConfig` | `src/config.rs` NEW | `url_env: String`、`token_env: Option<String>`；`deny_unknown_fields` | 同上 |
| `VariantPlan` | `src/mcp_topology.rs` NEW | `variants: Vec<Variant>`、`default_host: String`；`Variant { hosts: Vec<String>, topology: Topology }`；`hosts` 依 allowlist 順序、互斥且聯集等於 allowlist | 同上 |
| `CatalogRouter` | `src/catalog_router.rs` NEW | `by_host: HashMap<String, CatalogReceiver>`、`variants: Vec<(Vec<String>, CatalogReceiver)>`、`default_host`；`for_host(&str) -> Option<Arc<ToolCatalog>>` | 同上 |
| `ReadyVariant` | `src/server/dto.rs` NEW | `falcon_hosts: Vec<String>`、`mcp: Vec<ReadyServer>` | 同上 |

設定範例（`config/config.toml`）：

```toml
[mcp.servers.datacenter]
url_env = "DATACENTER_MCP_URL"            # 不分環境：所有 host 共用

[mcp.servers.starcharger_eng.by_falcon_host]
"https://dev.hdre-eomc.com"   = { url_env = "STARCHARGER_ENGINEERING_TEST_MCP_URL" }
"https://stage.hdre-eomc.com" = { url_env = "STARCHARGER_ENGINEERING_TEST_MCP_URL" }
"https://rt.hdre-eomc.com"    = { url_env = "STARCHARGER_ENGINEERING_RT_MCP_URL" }
"https://hdre-eomc.com"       = { url_env = "STARCHARGER_ENGINEERING_PROD_MCP_URL" }
```

環境組由「每台 server 解析後的端點與 token」決定：上例產生 3 組（dev+stage、rt、prod），datacenter 在每組各連一次。

### API Contract (`has_api` conditional)

| Operation | Request | Success response | Error response | Auth / permission |
|---|---|---|---|---|
| `GET /ready` | 既有；`?strict=true` 可選 | 既有欄位不變（`mcp` = 預設 host 所在環境組），新增 `"mcp_variants": [{"falcon_hosts": ["https://rt.hdre-eomc.com"], "mcp": [{"name": "starcharger_eng", "state": "ready", "missing_tools": []}]}]` | 503：非 strict 時判斷同現況（只看預設環境組）；strict 時任一環境組有 server 不可用或缺授權工具 | 服務 bearer（既有） |
| MCP 上游呼叫 | 由環境組的 `McpClient` 送出，URL／token 為該環境的變數 | 不變 | 該環境組 server 不可用 → `upstream.source_unavailable`（既有 code） | 該端點自己的 token |
| 問答路由（`/agent/stream`、`/ss-chat/stream`、`/ss-report`、`/v1/chat/completions`） | 不變 | 不變 | 新增內部失敗：`tool_catalog_for` 查不到 host（理論上不會發生）→ 既有 internal error code，不改用預設 | 不變 |

### UI Design (`has_ui` conditional)

| Component / view | States | Interaction | Token evidence | Mockup evidence |
|---|---|---|---|---|
| N/A (has_ui=false) | N/A | N/A | N/A | N/A |

## Flow / Data Flow

```text
開機
  AppConfig ─┬─ resolve_identity_hosts_from_env → (default_host, allowlist)
             └─ check_grants（不變）
  Topology::resolve_variants(config.mcp, env, allowlist)
    → 每個 host 解析每台 server 的端點 → 依「端點集合」分組 → VariantPlan
  boot：每個 Variant 同時 McpFleet::start(label = hosts) → CatalogRouter
  greeting 檢查：greeting_fetcher 用到的 server 不可有 by_falcon_host

請求
  identity → falcon_host
  handler：catalog = state.tool_catalog_for(falcon_host)?   ← 唯一選擇點
  → authz / availability / prompt / tools / catalog.route → 該環境組的 McpClient
```

**API-to-UI transformer**: N/A（has_ui=false）

## Errors / Boundaries

| Case | Trigger | Expected behavior | Recovery |
|---|---|---|---|
| normal：不分環境 | 出貨 config，沒有 `by_falcon_host` | 一組 `McpFleet`，所有 host 指向同一個 receiver；行為與現在相同 | N/A |
| normal：分環境 | 如設定範例 | rt 請求只用 rt 組 | N/A |
| boundary：沒帶 host header | 請求未帶 `X-Falcon-Api-Base-Url` | 用預設 host 所在環境組（與身分驗證一致） | N/A |
| boundary：多 host 共用端點 | 兩個 host 指向同一變數 | 合為一組，只連一次 | N/A |
| error：ERR-001 漏設 host | `by_falcon_host` 沒涵蓋 allowlist 某 host | 開機失敗：`MissingHostMapping { server, host }` | 補對照 |
| error：ERR-002 多餘 host | 對照列了 allowlist 外的 host | 開機失敗：`UnknownHost { server, host }` | 修正拼字或 allowlist |
| error：ERR-004 宣告不明確 | `url_env` 與 `by_falcon_host` 同時存在或皆無 | 開機失敗：`AmbiguousEndpoint { server }`／`NoEndpoint { server }` | 擇一 |
| error：host 正規化不一致 | 對照的 key 寫成 `https://RT.hdre-eomc.com/` | 以 `normalize_base_url` 正規化後比對；無法解析的 key 開機失敗 | 修正 key |
| error：變數 | 宣告的變數沒值、沒被宣告的 `*_MCP_URL` 有值、跨 server 共用變數 | 沿用既有錯誤；同一 server 內多 host 共用不算錯 | 修正環境變數 |
| error：歡迎詞 | `greeting_fetcher` 用到的 server 有 `by_falcon_host` | 開機失敗：指名 server（歡迎詞分環境不在本期） | 移除對照或另開 work item |
| error：ERR-003 執行中斷線 | 某環境組 server 不可用 | 該環境的請求依既有可用性判斷回 `upstream.source_unavailable`；其他組不受影響 | 既有重連 |
| error：eval 無預設 host | eval 執行時無 `FALCON_API_BASE_URL` 且無 `[identity].base_url`，但有 `by_falcon_host` | eval 回錯並說明需要預設 host | 設定預設 host |

## Decisions

| ID | Decision | Rationale | Rejected | Reversibility |
|---|---|---|---|---|
| D-001 | 路由鍵 = `IdentityContext.falcon_host` | 已由該 Falcon 驗過 token，可信；與權限、session 記憶用同一個鍵 | 原始 header（未驗證）；由模型或 prompt 判斷 | 高：只改 handler 一行 |
| D-002 | 每輪在取 catalog 快照時選一次 | 既有設計已保證一輪一份 catalog；換清單的點只有這裡，無法中途混環境 | 在 `catalog.route` 時才選（同一輪可能混用） | 高 |
| D-003 | 每組不同端點一個 `McpFleet`，開機時預先連線；共用 server 在每組各連一次 | 沿用 `McpFleet` 全部監控與重連邏輯；bulkhead 隔離；請求不需建立連線 | 請求時才連（握手延遲、失敗面擴大）；單一 fleet 加別名合併 catalog（要改 `ToolCatalog` 與路由，風險較高） | 中：之後可改成共用 server 單連線而不影響設定格式 |
| D-004 | server 二擇一：`url_env`（共用）或 `by_falcon_host`（必須涵蓋所有 allowlist host） | 沒有隱性預設；要共用就明確寫同一個變數；符合 deny-by-default | 漏設時退回 `url_env`（就是本次問題的成因）；全域環境開關（無法表達 datacenter 共用） | 高：之後要放寬只需加規則 |
| D-005 | 所有檢查在 `Topology::resolve_variants` 開機時完成 | fail fast；純函式，可不碰真實環境變數測試（沿用 `EnvView`） | 執行時才發現 | 高 |
| D-006 | `/ready` 只新增 `mcp_variants`；`mcp` 維持代表預設環境組；非 strict 判斷不變 | 守 guardrails「不改 probe 回應格式」的精神：既有消費端不受影響 | 改 `mcp` 內容或結構（破壞相容）；另開路由（部署檢查要改兩處） | 高（FU-003 待核可） |
| D-007 | 連 gateway 用每環境網址（gateway 方式 B），不送 `X-Env` header | 目前 client 無法逐請求加 header；網址分流讓 token、連線、工具清單自然隔離 | 單一連線逐請求帶 header（工具清單可能不同、一輪一致性難保證）；由 gateway 驗 Falcon token（信任邊界外移） | 中：MCP stateless 規格與 client 支援成熟後可重評 |
| D-008 | 歡迎詞維持用預設環境組，並在開機檢查其 server 不分環境 | 歡迎詞是開機預產、全域共用；本期只有工程 server 分環境，且歡迎詞已排除工程工具 | 本期就做分環境歡迎詞（範圍變大） | 高：日後 datacenter 分環境時改成每組各產一批 |
| D-009 | eval CLI 只跑預設 host 的環境組 | eval 不帶使用者身分；live 模式維持 all-or-nothing | eval 跑全部環境組（不在需求內） | 高 |

## Steps

| Step | Files | Action | Depends on | Estimate | Verification |
|---|---|---|---|---|---|
| S1 | `src/config.rs` [MODIFY] | 新增 `McpEndpointConfig`、`by_falcon_host`，`url_env` 改 `Option` | none | 1h | `cargo check`；出貨 config 仍可載入（既有 test `shipped_config_*`） |
| S2 | `src/mcp_topology.rs` [MODIFY] | `resolve_variants`、分組、新錯誤、共用變數規則調整；`resolve` 保留為「無對照」的特例 | S1 | 3h | 新 unit tests：AC-003、ERR-002、ERR-004、正規化、共用變數、分組數 |
| S3 | `src/appstate.rs` [MODIFY] | 拆出 `resolve_identity_hosts_from_env`（純函式包裝） | none | 0.5h | 既有 identity tests 通過 |
| S4 | `src/mcp_fleet.rs` [MODIFY] | `label` 參數與 task span | none | 0.5h | 既有 fleet tests 通過 |
| S5 | `src/boot.rs`、`src/catalog_router.rs` [NEW] | 多組同時啟動、`CatalogRouter`、歡迎詞檢查 | S2、S4 | 2h | boot tests：兩組各自就緒；一組連不上不擋另一組（Degraded） |
| S6 | `src/appstate.rs`、`src/main.rs`、`src/lib.rs` [MODIFY] | `catalogs` 欄位、`tool_catalog_for`、關機逐組 | S3、S5 | 1.5h | `cargo build`；既有 tests 通過 |
| S7 | `src/server/handler.rs` [MODIFY] | 兩處改 `tool_catalog_for`、span 加 `falcon_host` | S6 | 1h | SEAM-001 測試（AC-001、AC-002、AC-004） |
| S8 | `src/server/handler.rs`、`src/server/dto.rs` [MODIFY] | `/ready` 新增 `mcp_variants`、strict 涵蓋所有組 | S6 | 1.5h | route test：AC-006；既有 `/ready` 測試不變 |
| S9 | `src/runtime/eval/runner.rs` [MODIFY] | 只啟動預設組；無預設 host 回錯 | S5 | 1h | `cargo run --bin eval -- --pipeline-only`、replay smoke |
| S10 | `src/test_support.rs` [MODIFY] | 多環境組 `AppState` helper | S6 | 1h | 被 S7、S8 測試使用 |
| S11 | `config/config.toml`、`.env.example`、`CLAUDE.md`、`docs/reference/**`、`CHANGELOG.md` [MODIFY] | 文件與範例 | S2–S9 | 1.5h | `bash scripts/check-doc-links.sh` |
| S12 | 全部 | CI 全套 | S1–S11 | 0.5h | fmt、clippy `-D warnings`、`cargo test`、兩支 eval、doc links、error-format |

總估時約 15 小時（2 個工作天），不含 FU-001 的 gateway 開設。

## Selected Seam

| Field | Decision |
|---|---|
| Seam ID | SEAM-001 |
| Selected boundary | handler 層整合：以 `build_router(state).oneshot(...)` 送出帶身分的問答請求，`AppState` 掛兩組 in-memory stub MCP（每組各自記錄收到的 `tools/call`） |
| Repository evidence | `src/test_support.rs` 的 `stub_mcp_with_tools`、`app_state_with_hosts`、`publish`；`src/server/handler.rs` 既有 18 個 tokio 測試以 `oneshot` 驗證路由；`src/engineering_acceptance.rs` 以 stub 驗證工程工具呼叫；指令 `cargo test` |
| Lower-seam rationale | 只測 `CatalogRouter::for_host` 無法證明 handler 真的用了身分的 host、也無法證明工具呼叫只到該組；E2E 需要真實 gateway 與多個 Falcon，成本高且不穩 |
| Residual lower-level checks | `mcp_topology` unit tests（對照涵蓋、allowlist、變數、分組）；`boot` tests（多組啟動與 Degraded）；`/ready` route test |
| Reliability and execution cost | 全部 in-memory、無網路、可暫停 tokio 時鐘；增加約 10 個測試，秒級 |

## Test Strategy

| Level | Scope | Command / evidence | Applicability |
|---|---|---|---|
| Unit | `Topology::resolve_variants` 規則與分組（AC-003、ERR-001、ERR-002、ERR-004）；`CatalogRouter` 查表 | `cargo test --lib mcp_topology catalog_router` | required |
| Integration | SEAM-001：AC-001、AC-002、AC-004；`/ready`：AC-006；既有全套：AC-005 | `cargo test` | required（has_api） |
| Component | UI | N/A | N/A (has_ui=false) |
| E2E | 完整旅程 | N/A | N/A (has_e2e=false)；上線後以 `/ready?strict=true` 與 log 的 `falcon_host` 抽查 |

## References

| Document | Path |
|---|---|
| PRD | `docs/work/mcp-per-env-routing/prd.md` |
| Architecture map | `.agent/knowledge/system-context.md`（部分過時：仍寫五條路由；本案相關的 identity／catalog 描述以程式為準） |
| API reference | `docs/reference/index.md`、`docs/reference/endpoints/ready.md`、`docs/reference/modules/mcp-client.md` |
| Design tokens | N/A (has_ui=false) |
| agentgateway 環境連線說明 | 使用者 2026-12-10 提供的「Agent 串接 agentgateway 不同環境 MCP 連線說明」（方式 B：`/mcp/<專案>/<環境>`） |
| AWS tenant routing | https://aws.amazon.com/blogs/networking-and-content-delivery/tenant-routing-strategies-for-saas-applications-on-aws |
| OWASP fail securely／deny by default | https://devguide.owasp.org/02-foundations/03-security-principles 、 https://cheatsheetseries.owasp.org/cheatsheets/Authorization_Cheat_Sheet.html |
| Bulkhead pattern | https://learn.microsoft.com/azure/architecture/patterns/bulkhead |
| Twelve-Factor dev/prod parity | https://12factor.net/dev-prod-parity |
| MCP 路由實務 | https://gravitee.io/corpus/gen-473/dandelion-chip/mcp-server-routing.html |
| MCP stateless 規格 | https://modelcontextprotocol.io/seps/2567-sessionless-mcp |

## Gate 2 自檢

- [x] Capability Snapshot 與 manifest 一致。
- [x] Files 覆蓋每個 FR 的實作影響（FR-001：handler／appstate／catalog_router；FR-002：config／topology；FR-003：topology／boot；FR-004：dto／handler；FR-005：fleet／handler）。
- [x] Contracts/API/UI 條件式章節已填寫或標示 N/A。
- [x] Flow / Data Flow、Errors、Decisions、Steps 完整。
- [x] Selected Seam 有 repository evidence、成本判斷與 residual checks。
- [x] Test Strategy trace PRD AC / ERR，且 capability false 項目為 N/A。
- [ ] Gate 2 evidence 已可被 QA / implement 下游讀取（待 team 設計核可；`typed_contracts` 的 `cargo check` 於 S1 實作時取得）。

## Gate Package（team 設計核可）

**Changes since previous Gate**：首次提案，範圍如 PRD §3。

**Evidence checklist**

| 準則 | 證據 |
|---|---|
| 需求可追溯 | PRD FR-001～005、AC-001～006 對應 Steps 與 Test Strategy |
| 符合既有架構 | 選擇點沿用「一輪一份 catalog」；連線管理沿用 `McpFleet`；路由鍵沿用 `IdentityContext` |
| 相容 | 出貨 config 不變；`/ready` 只新增欄位（AC-005、D-006） |
| 外部做法 | 「最佳實踐對照」一節 |
| 機器檢查 | `check-prd.py --tier team` PASS；`check-selected-seam.py` PASS |

**Risks and open questions**：FU-001（gateway 路由與環境對應，DevOps）；FU-003（`/ready` 新增欄位）；FU-004（漏設即開機失敗，本 spec 依此設計）；共用 server 連線數 = 環境組數 × 1。

**Decision options**：核可 → `meta.yml` spec 改 `approved`、進 QA plan；要求修改（指名決策 ID）；停止。
