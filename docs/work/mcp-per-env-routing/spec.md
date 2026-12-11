# MCP 依 Falcon 環境分流 技術規格

**Story ID**: S-MCP-ENV-01
**Spec 版本**: v1.3.1
**對應 PRD**: `docs/work/mcp-per-env-routing/prd.md` @ v1.2.0
**Stage**: approved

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
| v1.3.1 | 2026-12-11 16:00 | 實作時釐清：log、audit、`/ready` 的 host 一律去掉 scheme（`host_label`），因為 log／audit 不得含 URL；`/greeting` 沒帶 token 時，`X-Falcon-Api-Base-Url` 在允許清單內就用那組，否則用預設 host | handler、audit、dto | PRD v1.2.1 | Claude |
| v1.3.0 | 2026-12-11 12:10 | 使用者核可並調整範圍：datacenter 也分環境（出貨 config 全部指向現在的變數）；歡迎詞改為每組各自產生；舊單組 API 接受「全部相同」的對照；FU-003、FU-004 定案 | config、greeting、topology、boot | PRD v1.2.0 | Claude |
| v1.2.0 | 2026-12-11 11:50 | 審查複查修正：eval 改用新的預設組入口、舊 API 拒絕分環境 config；`tool_catalog_for` 查不到時 fail closed；空的環境組開機失敗；audit 改由 `AuditCtx` 帶 host | boot、eval、handler、audit | PRD v1.1.0 | Claude |
| v1.1.0 | 2026-12-11 11:20 | 依獨立審查修正：單一環境組與 eval 的路由、`disabled` 對照、allowlist 覆寫、log 與 audit 帶 host、catalog 單一來源、平行關機、保留既有 boot API、變數共用與分組規則、追溯與估時 | 同上，加 audit、eval、整合測試 | PRD v1.1.0 | Claude |

## 現況（基準 `c365416`）

```text
開機：AppConfig → check_grants → Topology::resolve(config, env) → McpFleet::start → 一個 CatalogReceiver
請求：bearer → identity（X-Falcon-Api-Base-Url 選 Falcon、驗 token）→ handler 取 state.tool_catalog()
      → authz（boot ∩ 權限 ∩ intent）→ 可用性判斷 → LLM／MCP（catalog.route 找 server handle）
```

- 讀 catalog 的正式路徑只有四處：`/ready`（`src/server/handler.rs:111`）、`run_chat_stream`（:769，服務 `/agent/stream`、`/ss-chat/stream`、`/ss-report` 與 eval 的 `agent_stream_turn`）、`run_chat_completions`（:1352）、背景歡迎詞（`src/server/greeting.rs:92`）。後兩個問答路徑都標註「ONE catalog snapshot for the whole turn」。沒有其他 MCP client。
- 正式請求的 `IdentityContext.falcon_host`（`src/server/identity.rs`）在 handler 之前已確定，且是 allowlist 內、已正規化的 host。例外：eval live 模式用 `AppState::without_identity`，host 是合成的 `https://no-identity.invalid`（`src/appstate.rs`、`src/runtime/eval/runner.rs:339`）。
- actor key、每人限流、Falcon 權限快取都已依 host 分開（`src/server/actor.rs`、`src/server/falcon.rs`）。
- MCP 連線由 `McpFleet`（`src/mcp_fleet.rs`）管理：每台 server 一個 task、重連、重讀清單，透過 `watch` 發布新的 `ToolCatalog`；關機時每組最多等 `tool_call_timeout_ms`（預設 60 秒）。
- 歡迎詞在背景以 `state.catalog` 產生、存在單一 `greetings` 清單（`src/server/greeting.rs`、`src/appstate.rs`）；取資料只用 `InsightGrants::greeting_fetcher()`（datacenter 工具，已排除星舟工程工具，`src/config.rs:728`）。
- 問答的 pipeline 在 `tokio::spawn` 的背景 task 執行（`src/server/handler.rs:940`），沒有掛上請求的 span；工具呼叫的警告 log 都在那個 task 裡（`src/mcp_client.rs`、`src/agent/tools.rs`）。
- audit 只有身分事件帶 `falcon_host`；回應完成／失敗事件沒有（`src/runtime/audit.rs`）。

## 最佳實踐對照

| 來源 | 要點 | 本設計怎麼用 |
|---|---|---|
| AWS「Tenant routing strategies for SaaS」 | 租戶從已驗證的身分（token）取得；silo 模式下路由到租戶專屬資源；對照放低延遲查表 | 以 `identity.falcon_host`（該 Falcon 已驗過 token）當路由鍵；環境→連線組是記憶體查表 |
| OWASP「Fail securely／Deny by default」 | 失敗時回到安全狀態；未明確允許就拒絕；明確設定優於隱性預設 | 對照必須涵蓋每個環境；沒有隱性退回；還沒有資料來源的環境明確標 `disabled`；某環境不可用時回錯，不改用別的環境 |
| Microsoft「Bulkhead pattern」 | 每個下游一個獨立連線池，故障不擴散 | 每組不同端點一個獨立 `McpFleet`；rt 斷線不影響其他環境 |
| Twelve-Factor（III Config、IV Backing services、X Dev/prod parity） | 端點與憑證放環境變數；後端服務是可替換的附加資源；各環境盡量一致 | 對照寫在 config，URL／token 只在環境變數；各環境同一份程式、不同附加資源 |
| 啟動時驗證設定（fail fast） | 設定錯誤在開機時就失敗，不等到第一個請求 | 對照涵蓋、變數規則、路由涵蓋全部在開機檢查 |
| MCP 閘道實務（Gravitee、agentgateway、Zuplo） | 依環境／租戶把請求對應到專屬 MCP server 池；每個請求記錄使用者與 upstream | 環境組對應 gateway 的 `/mcp/<專案>/<環境>`；log span 與 audit 帶 host |
| MCP 2026-07-28 規格（stateless） | 協定去掉 session，請求各自獨立 | 目前不依賴；日後 client 支援每請求 header 時，可評估改成單一連線帶環境 header（見 D-007） |

## 設計推導（第一性原則）

**要保證的事**：使用者拿到的資料，必須來自「驗證這個使用者的那個環境」所對應的資料來源；沒有對應來源時，寧可答不出來，也不能拿別的環境的資料。

**已知事實**

1. 請求屬於哪個環境，在進入 handler 前就已確定且經過驗證：token 只能被發出它的 Falcon 驗過。
2. MCP 連線是長連線，開機時建立，有握手成本與重連監控（`McpFleet`）。
3. 一輪問答需要一份一致的工具清單，中途換清單會讓授權與路由對不上。
4. 資料來源分兩種：會隨環境不同的（星舟工程）與所有環境共用一份的（datacenter）。
5. agentgateway 以網址路徑區分環境；agent 目前無法逐請求加自訂 header；rt 路由還不存在。

**推導**

| 由 | 推出 | 對應決策 |
|---|---|---|
| 1 | 路由鍵用已驗證的 `falcon_host`，不是原始 header、不是 prompt、不是模型判斷 | D-001 |
| 3 | 選擇點只能有一個：每輪取 catalog 快照的那一刻 | D-002 |
| 2 | 連線要事先建好，請求只查表；不在請求時臨時連 | D-003 |
| 4 | 「分不分環境」是每台 server 各自的屬性，不是全域開關 | D-004 |
| 要保證的事＋5 | 沒有對照不能有隱性預設；沒有來源的環境要能明確「停用」 | D-004、D-010 |
| 要保證的事 | 設定錯在開機擋下；路由一定涵蓋所有可被選到的 host | D-005、D-011 |
| 5 | 每個環境一個網址，以連線組對應，不靠 header | D-003、D-007 |

## Files

| Path | Operation | Purpose |
|---|---|---|
| `src/config.rs` | MODIFY | `McpServerConfig`：`url_env` 改為 `Option`，新增 `by_falcon_host: BTreeMap<String, McpEndpointConfig>`；新增 `McpEndpointConfig { url_env: Option, token_env: Option, disabled: bool }`（`deny_unknown_fields`） |
| `src/mcp_topology.rs` | MODIFY | 新增 `Topology::resolve_variants`、`VariantPlan`、`Variant`；新規則與 `TopologyError` 變體；變數共用規則調整；既有 `resolve` 保留：沒有對照，或對照裡每個 entry 都指向同一組變數且沒有停用時，視同單組 |
| `src/boot.rs` | MODIFY | 保留 `start_mcp`／`start_mcp_all_ready`／`BootedMcp`（單組，既有 5 個整合測試與 src 內呼叫者不變；遇到解析出多組端點的 config 回明確錯誤）；新增 `start_mcp_variants`（server，Degraded）回傳 `BootedVariants`，與 `start_mcp_default_variant`（eval，AllReady，只啟動預設 host 那組）；各組平行啟動、平行關機 |
| `src/mcp_fleet.rs` | MODIFY | `start` 多收 `label`（環境組名），supervisor task 掛 span；`granted` 由呼叫端依該組實有的 server 過濾後傳入（避免停用的 server 被持續警告缺工具） |
| `src/catalog_router.rs` | NEW | `CatalogRouter`：host → `CatalogReceiver`；單一組時任何 host 都回那一組；`default()`、`variants()` |
| `src/appstate.rs` | MODIFY | `greetings` 改為每組一份（以組的索引對應）；移除 `catalog` 欄位，改為 `catalogs: Arc<CatalogRouter>`；`tool_catalog()` 改由 `catalogs.default()` 衍生；新增 `tool_catalog_for(host)`；`resolve_identity_config` 改為 `pub(crate)`，`AppState::new` 改收已解析的身分設定；`assemble` 檢查路由涵蓋 `falcon_hosts` 的每個 host |
| `src/lib.rs` | MODIFY | 掛上 `catalog_router` 模組 |
| `src/server/handler.rs` | MODIFY | 兩處問答取 catalog 改為 `tool_catalog_for(&identity.falcon_host)`；turn span 加 `falcon_host`；背景 pipeline 改為 `tokio::spawn(fut.instrument(Span::current()))`（兩條路由）；`/ready` 彙整各環境組 |
| `src/server/dto.rs` | MODIFY | `ReadyBody` 新增 `mcp_variants: Vec<ReadyVariant>`（既有 `mcp` 不變） |
| `src/server/greeting.rs` | MODIFY | 每個環境組各自 spawn 歡迎詞 task，讀該組的 receiver、寫入該組的歡迎詞清單 |
| `src/server/handler.rs`（`/greeting`） | MODIFY | `resolve_greeting_scope` 一併回傳選到的 host；依 host 取該組的歡迎詞清單 |
| `src/runtime/audit.rs` | MODIFY | `AuditCtx` 新增 `falcon_host: Option<String>`（與 `actor_key` 並列），回應完成／失敗事件由此帶出，不必改 10 個建構點 |
| `src/source_availability.rs`、`src/engineering_acceptance.rs` 等測試 | MODIFY | 改用新 helper 取代直接覆寫 `state.catalog` |
| `src/main.rs` | MODIFY | 開機先解析身分設定，再 `start_mcp_variants`；banner 與「tool catalog built」log 改為逐組；關機平行 |
| `src/runtime/eval/runner.rs` | MODIFY | live 模式改呼叫 `start_mcp_default_variant`，只啟動預設 host 那組（單組 router，合成 host 自然對應）；有對照卻無法解析預設 host 時回錯；預設 host 對某 server 為 `disabled` 時，用到它的 eval case 會失敗（屬預期） |
| `src/test_support.rs` | MODIFY | `AppState` struct literal 改用 `catalogs`；新增「兩組 stub」的 `AppState` helper |
| `config/config.toml` | MODIFY | datacenter 改用 `by_falcon_host`，四個環境與本機 stub host 全部指向 `DATACENTER_MCP_URL`；星舟工程的註解範例同樣寫法；註解說明 `disabled` |
| `.env.example` | MODIFY | 範例變數 `STARCHARGER_ENGINEERING_*_MCP_URL`；說明本機 stub host 與對照的關係 |
| `CLAUDE.md` | MODIFY | 「接上新的 MCP server」補分環境寫法與開機檢查 |
| `docs/reference/modules/mcp-client.md` | MODIFY | 環境組、選擇點、陷阱（本機 stub host、session 記憶） |
| `docs/reference/endpoints/ready.md` | MODIFY | `mcp_variants` 欄位與 strict／非 strict 語意 |
| `CHANGELOG.md` | MODIFY | `[Unreleased]` Added |

## Contracts

### Data Contracts (`typed_contracts` conditional)

| Contract | Source | Shape / fields | Evidence |
|---|---|---|---|
| `McpServerConfig` | `src/config.rs` | `url_env: Option<String>`、`token_env: Option<String>`、`by_falcon_host: BTreeMap<String, McpEndpointConfig>`（`#[serde(default)]`） | `cargo check`（S1） |
| `McpEndpointConfig` | `src/config.rs` NEW | `url_env: Option<String>`、`token_env: Option<String>`、`disabled: bool`（預設 false）；`disabled = true` 時不可有 `url_env`／`token_env`，否則必須有 `url_env` | 同上 |
| `VariantPlan` | `src/mcp_topology.rs` NEW | `default_host: String`、`variants: Vec<Variant>`、`warnings: Vec<TopologyWarning>`；`Variant { label: String, hosts: Vec<String>, topology: Topology }`；各組 `hosts` 互斥、聯集等於 allowlist | 同上 |
| 分組鍵 | `src/mcp_topology.rs` | 每個 host 解析後的 `BTreeSet<(server, url, token)>`（停用的 server 不在集合內）；集合相同的 host 為同一組 | 同上 |
| `CatalogRouter` | `src/catalog_router.rs` NEW | `default_host`、`by_host: HashMap<String, usize>`、`variants: Vec<(label, hosts, CatalogReceiver)>`；`for_host(&str) -> Option<Arc<ToolCatalog>>`（只有一組時一律回該組） | 同上 |
| `ReadyVariant` | `src/server/dto.rs` NEW | `label: String`、`falcon_hosts: Vec<String>`、`mcp: Vec<ReadyServer>` | 同上 |

出貨設定（`config/config.toml`，本期）：

```toml
[mcp.servers.datacenter.by_falcon_host]
"https://dev.hdre-eomc.com"   = { url_env = "DATACENTER_MCP_URL" }
"https://stage.hdre-eomc.com" = { url_env = "DATACENTER_MCP_URL" }
"https://rt.hdre-eomc.com"    = { url_env = "DATACENTER_MCP_URL" }
"https://hdre-eomc.com"       = { url_env = "DATACENTER_MCP_URL" }
"http://127.0.0.1:8787"       = { url_env = "DATACENTER_MCP_URL" }   # 本機 Falcon stub（部署時不在 allowlist，只記警告）
```

全部指向同一變數，解析後只有 1 組，行為與改版前相同。之後補位置的範例（rt 路由開好前）：

```toml
[mcp.servers.datacenter.by_falcon_host]
"https://dev.hdre-eomc.com"   = { url_env = "DATACENTER_DEV_MCP_URL" }
"https://stage.hdre-eomc.com" = { url_env = "DATACENTER_DEV_MCP_URL" }
"https://rt.hdre-eomc.com"    = { url_env = "DATACENTER_MCP_URL" }
"https://hdre-eomc.com"       = { url_env = "DATACENTER_MCP_URL" }

[mcp.servers.starcharger_eng.by_falcon_host]
"https://dev.hdre-eomc.com"   = { url_env = "STARCHARGER_ENGINEERING_TEST_MCP_URL" }
"https://stage.hdre-eomc.com" = { url_env = "STARCHARGER_ENGINEERING_TEST_MCP_URL" }
"https://rt.hdre-eomc.com"    = { disabled = true }                 # 等 gateway 開好 rt 路由
"https://hdre-eomc.com"       = { disabled = true }
```

上例產生 2 組：dev+stage、rt+prod（rt+prod 沒有工程 server）。

### API Contract (`has_api` conditional)

| Operation | Request | Success response | Error response | Auth / permission |
|---|---|---|---|---|
| `GET /ready` | 既有；`?strict=true` 可選 | 既有欄位不變（`mcp` = 預設 host 所在的組），新增 `"mcp_variants": [{"label": "rt+prod", "falcon_hosts": ["https://rt.hdre-eomc.com", "https://hdre-eomc.com"], "mcp": [{"name": "datacenter", "state": "ready", "missing_tools": []}]}]` | 503。非 strict：判斷同現況，只看預設組；預設組全斷時整個實例回 503（其他組健康也一樣），與現況一致。strict：任一組有 server 不可用，或缺該組實有 server 的授權工具 | 服務 bearer（既有） |
| MCP 上游呼叫 | 由該組的 `McpClient` 送出，URL／token 為該組的變數 | 不變 | 該組缺 server（停用）或 server 不可用 → `upstream.source_unavailable`（既有 code） | 該端點自己的 token |
| 問答路由（`/agent/stream`、`/ss-chat/stream`、`/ss-report`、`/v1/chat/completions`） | 不變 | 不變 | 正常不會出現：路由涵蓋在開機已檢查（D-011）。若 `tool_catalog_for` 仍回 `None`（例如測試在建構後改了 `falcon_hosts`），回既有 internal error，**絕不**退回預設組 | 不變 |

### UI Design (`has_ui` conditional)

| Component / view | States | Interaction | Token evidence | Mockup evidence |
|---|---|---|---|---|
| N/A (has_ui=false) | N/A | N/A | N/A | N/A |

## Flow / Data Flow

```text
開機（main）
  identity = resolve_identity_config(config.identity)       ← 只解析一次
  check_grants（不變）
  plan = Topology::resolve_variants(config.mcp, env, identity.allowed_base_urls)
  booted = start_mcp_variants(plan)                        ← 各組平行 McpFleet::start(label)
  router = CatalogRouter::from(booted)
  AppState::new(config, router, identity, ...)             ← assemble 檢查 router 涵蓋 falcon_hosts
  spawn_greeting_tasks：每組各自產生歡迎詞

/greeting
  host = falcon_hosts.select(X-Falcon-Api-Base-Url)（失敗且帶 token → 中性；未帶 token → 預設 host）
  → 該 host 所屬組的歡迎詞清單

請求
  identity → falcon_host
  handler：catalog = state.tool_catalog_for(falcon_host)    ← 唯一選擇點
  span(falcon_host) → tokio::spawn(pipeline.instrument(Span::current()))
  → authz / availability / prompt / tools / catalog.route → 該組的 McpClient
  → audit ResponseCompleted/Failed { falcon_host }

eval live
  start_mcp_default_variant（只有預設 host 的那組，all-or-nothing）→ 單組 router → 合成 host 對應到該組
```

**API-to-UI transformer**: N/A（has_ui=false）

## Errors / Boundaries

| Case | Trigger | Expected behavior | Recovery |
|---|---|---|---|
| normal：全部同一位置 | 出貨 config，對照全部指向 `DATACENTER_MCP_URL` | 一組 `McpFleet`；`for_host` 對任何 host 回同一組；行為與現在相同（AC-005、AC-011） | N/A |
| normal：分環境 | 如設定範例 | rt 請求只用 rt 組（AC-001） | N/A |
| boundary：沒帶 host header | 請求未帶 `X-Falcon-Api-Base-Url` | 身分層用預設 host，路由也用預設 host 的組（AC-002） | N/A |
| boundary：多 host 共用端點 | 兩個 host 解析出相同的 (server, url, token) 集合 | 合為一組，只連一次 | N/A |
| boundary：allowlist 由環境變數覆寫 | `FALCON_API_ALLOWED_BASE_URLS` 縮小清單 | 只建立清單內 host 的組；對照多出的 host 記警告（AC-008） | N/A |
| boundary：本機 stub | 預設 host 是 `http://127.0.0.1:8787`，config 用了對照卻沒列它 | 開機失敗（ERR-001）；出貨 config 不用對照，不受影響 | 本機 config 加一行該 host 的對照 |
| error：ERR-001 漏設 host | `by_falcon_host` 沒涵蓋 allowlist 某 host | 開機失敗：`MissingHostMapping { server, host }` | 補對照（可 `disabled`） |
| error：ERR-002 多餘 host | 對照列了 allowlist 外的 host | 開機繼續，警告指名 server 與 host | 若是拼字錯誤則修正 |
| error：重複 key | 兩個 key 正規化後相同（如 `https://RT.…/` 與 `https://rt.…`） | 開機失敗：`DuplicateHost { server, host }` | 刪一個 |
| error：ERR-004 宣告不明確 | `url_env` 與 `by_falcon_host` 同時存在或皆無；entry 同時 `disabled` 又有 `url_env` | 開機失敗：`AmbiguousEndpoint { server }`／`NoEndpoint { server }` | 擇一 |
| error：變數 | 宣告的變數沒值；沒被宣告的 `*_MCP_URL` 有值；跨 server 共用變數；同一變數一處當 URL 一處當 token | 開機失敗（沿用與延伸既有規則）；同一 server 內多 host 以相同角色共用同一變數不算錯 | 修正環境變數 |
| error：ERR-003 執行中斷線 | 某組 server 不可用 | 該組需要此 server 的請求回 `upstream.source_unavailable`；其他組不受影響（AC-004） | 既有重連 |
| error：ERR-005 停用的環境 | rt 標 `disabled`，rt 使用者問工程問題 | 回 `upstream.source_unavailable`；不打任何工程端點（AC-007） | 開好路由後改對照 |
| error：空的環境組 | 某個 host 的所有 server 都 `disabled`（解析後沒有任何 server） | 開機失敗：`EmptyVariant { hosts }`（延續既有 `NoServers` 規則；避免預設組為空時非 strict `/ready` 永久 503） | 至少保留一台共用 server，或修正對照 |
| error：舊入口遇到分環境 config | `start_mcp`／`Topology::resolve` 收到解析出多組端點（或含 `disabled`）的對照 | 回明確錯誤，指向 `start_mcp_variants` | 改用新入口 |
| error：查不到 host 的 catalog | 執行時 `tool_catalog_for` 回 `None`（開機檢查後不應發生） | internal error，fail closed，不退回預設組 | 查設定與測試 fixture |
| error：eval 無預設 host | 有對照，但無 `FALCON_API_BASE_URL` 也無 `[identity].base_url` | eval 回錯，說明需要預設 host | 設定預設 host |

## Decisions

| ID | Decision | Rationale | Rejected | Reversibility |
|---|---|---|---|---|
| D-001 | 路由鍵 = `IdentityContext.falcon_host` | 已由該 Falcon 驗過 token，可信；與權限快取、限流、session 記憶用同一個鍵 | 原始 header（未驗證）；由模型或 prompt 判斷 | 高：只改 handler 兩行 |
| D-002 | 每輪在取 catalog 快照時選一次 | 既有設計已保證一輪一份 catalog；換清單的點只有這裡，同一輪無法混環境 | 在 `catalog.route` 時才選（同一輪可能混用） | 高 |
| D-003 | 每組不同端點一個 `McpFleet`，開機預先連線；共用 server 在每組各連一次；各組平行啟動與關機 | 沿用 `McpFleet` 全部監控與重連邏輯；bulkhead 隔離；請求不需建連線；平行關機避免組數×60 秒 | 請求時才連（握手延遲、失敗面擴大）；單一 fleet 加別名合併 catalog（要改 `ToolCatalog` 與路由，風險較高） | 中：之後可改成共用 server 單連線而不影響設定格式 |
| D-004 | server 二擇一：`url_env`（共用）或 `by_falcon_host`（必須涵蓋所有 allowlist host） | 沒有隱性預設；要共用就明確寫同一個變數 | 漏設時退回 `url_env`（就是本次問題的成因）；全域環境開關（無法表達 datacenter 共用） | 高 |
| D-005 | 拓樸檢查在 `Topology::resolve_variants` 開機時完成；多出的 host 只警告 | fail fast；純函式，以 `EnvView` 測試；多出的 host 永遠不會被選到，擋下只會讓以環境變數縮小 allowlist 的部署開不起來 | 多出的 host 也擋下（與 allowlist 覆寫衝突） | 高 |
| D-006 | `/ready` 只新增 `mcp_variants`；`mcp` 維持代表預設組；非 strict 判斷不變（預設組全斷 → 整個實例 503） | 守 guardrails「不改 probe 回應格式」的精神；非 strict 行為與現況一致，避免部署檢查意外變寬或變嚴 | 改 `mcp` 內容或結構；非 strict 改看所有組 | 高（FU-003 待核可） |
| D-007 | 連 gateway 用每環境網址（gateway 方式 B），不送 `X-Env` header | 目前 client 無法逐請求加 header；網址分流讓 token、連線、工具清單自然隔離 | 單一連線逐請求帶 header（工具清單可能不同、一輪一致性難保證）；由 gateway 驗 Falcon token（信任邊界外移） | 中：MCP stateless 規格與 client 支援成熟後可重評 |
| D-008 | 歡迎詞每組各自產生；`/greeting` 依選到的 host 取該組 | datacenter 也要分環境，歡迎詞含 datacenter 數字，共用會洩漏別的環境數字 | 歡迎詞固定用預設組（v1.2 設計，datacenter 分環境後不成立） | 高 |
| D-009 | eval 只啟動預設 host 的那組；單組 router 對任何 host 回該組 | eval 的合成 host 不在 allowlist；單組時不需查 host，既有 fixture 與 eval 不用改 | 給 eval 一個特殊 host 對照（多一個例外） | 高 |
| D-010 | 對照可明確 `disabled = true` | 還沒有資料來源的環境（如 rt）不必被迫指向別的環境；需要時答「來源不可用」 | 強迫每個環境都指向某個端點（會逼人指向 QA，即本次問題） | 高 |
| D-011 | `AppState` 只有一個 catalog 來源（`catalogs`），`tool_catalog()` 由它衍生；`assemble` 檢查路由涵蓋 `falcon_hosts` 每個 host | 避免兩個來源不同步；「查不到 host」從執行時錯誤變成開機錯誤 | 保留 `catalog` 欄位當預設（兩個來源，測試已直接覆寫它） | 中：測試 fixture 需一起改 |
| D-012 | 保留既有單組 boot API（對照全部相同時視同單組；多組時回錯），新增 `start_mcp_variants` 與 `start_mcp_default_variant` | 既有 5 個整合測試讀出貨 config，對照全部相同所以不用改；單組語意清楚；eval 有自己的 all-or-nothing 入口 | 直接改 `start_mcp` 回傳型別；讓舊入口靜默只取某一組 | 高 |
| D-013 | 背景 pipeline 掛請求 span；audit 由 `AuditCtx.falcon_host` 帶出 host | 工具呼叫 log 在背景 task 內，不掛 span 就看不到環境；audit 才能追到哪個環境的資料 | 只在 fleet 掛 label（只涵蓋 supervisor log） | 高；audit 為新增欄位 |

## Steps

| Step | Files | Action | Depends on | Estimate | Verification |
|---|---|---|---|---|---|
| S1 | `src/config.rs` [MODIFY] | `McpEndpointConfig`、`by_falcon_host`、`url_env: Option` | none | 1h | `cargo check`；`shipped_config_*` 測試通過 |
| S2 | `src/mcp_topology.rs` [MODIFY] | `resolve_variants`、分組、`disabled`、重複 key、空組、變數規則、警告；舊 `resolve` 接受全部相同的對照、多組回錯 | S1 | 4h | unit tests：AC-003、AC-008、ERR-002、ERR-004、重複 key、空組、URL／token 角色衝突、分組數 |
| S3 | `src/appstate.rs`、`src/main.rs` [MODIFY] | `resolve_identity_config` 改 `pub(crate)`，main 解析一次並傳入 `AppState::new` | none | 1h | 既有 identity tests 通過 |
| S4 | `src/mcp_fleet.rs` [MODIFY] | `label` 參數、supervisor span；`granted` 依組過濾 | none | 1h | 既有 fleet tests 通過；停用組不產生缺工具警告 |
| S5 | `src/boot.rs`、`src/catalog_router.rs` [NEW] | `start_mcp_variants`、`start_mcp_default_variant`、平行啟動與關機、`CatalogRouter` | S2、S4 | 3h | boot tests：兩組各自就緒；一組連不上不擋另一組；AC-011 |
| S6 | `src/appstate.rs`、`src/lib.rs` [MODIFY] | 移除 `catalog` 欄位、`catalogs`、`tool_catalog_for`、路由涵蓋檢查 | S3、S5 | 2h | `cargo build` |
| S6b | `src/appstate.rs`、`src/server/greeting.rs`、`src/server/handler.rs` [MODIFY] | 歡迎詞每組一份、每組 spawn、`/greeting` 依 host 取 | S6 | 2h | AC-010 |
| S7 | `src/test_support.rs`、`src/source_availability.rs`、`src/engineering_acceptance.rs` 等 [MODIFY] | fixture 改用 `catalogs`；新增兩組 stub helper | S6 | 3h | 既有全部測試通過（AC-005） |
| S8 | `src/server/handler.rs` [MODIFY] | 兩處 `tool_catalog_for`（`None` 時 internal error）；span 加 `falcon_host`；背景 pipeline `instrument` | S6 | 1.5h | SEAM-001：AC-001、AC-002、AC-004、AC-007 |
| S9 | `src/runtime/audit.rs`、`src/server/handler.rs` [MODIFY] | `AuditCtx` 加 `falcon_host`，兩處建構點填入 | S8 | 1h | audit tests；AC-009 用 `install_tracing_capture` |
| S10 | `src/server/handler.rs`、`src/server/dto.rs` [MODIFY] | `/ready` 新增 `mcp_variants`、strict 涵蓋所有組且跳過停用的 server | S6 | 1.5h | route test：AC-006、AC-007 的 `/ready` 部分；既有 `/ready` 測試不變 |
| S11 | `src/runtime/eval/runner.rs`、`src/main.rs` [MODIFY] | eval 改用 `start_mcp_default_variant`；main banner／log 逐組；平行關機 | S5 | 1.5h | `cargo run --bin eval -- --pipeline-only`、replay smoke |
| S12 | `config/config.toml`、`.env.example`、`CLAUDE.md`、`docs/reference/**`、`CHANGELOG.md` [MODIFY] | 文件與範例 | S2–S11 | 1.5h | `bash scripts/check-doc-links.sh` |
| S13 | 全部 | CI 全套 | S1–S12 | 0.5h | fmt、clippy `-D warnings`、`cargo test`、兩支 eval、doc links、error-format |

總估時約 24.5 小時（約 3 個工作天），不含 FU-001 的 gateway 開設。

## Selected Seam

| Field | Decision |
|---|---|
| Seam ID | SEAM-001 |
| Selected boundary | handler 層整合：以 router 的 `oneshot` 送出帶身分的問答請求，`AppState` 掛兩組 in-memory stub MCP（每組各自記錄收到的 `tools/call`） |
| Repository evidence | `src/test_support.rs` 的 `stub_mcp_with_tools`、`app_state_with_hosts`、`publish`、`install_tracing_capture`；`src/server/route.rs` 與 `src/server/handler.rs` 的 router 測試以 `oneshot` 驗證；`src/engineering_acceptance.rs` 以 stub 驗證工程工具呼叫；指令 `cargo test` |
| Lower-seam rationale | 只測 `CatalogRouter::for_host` 無法證明 handler 真的用了身分的 host、也無法證明工具呼叫只到該組；E2E 需要真實 gateway 與多個 Falcon，成本高且不穩 |
| Residual lower-level checks | `mcp_topology` unit tests（對照涵蓋、停用、allowlist 覆寫、變數、分組）；`boot` tests（多組啟動、Degraded、平行關機、單組入口接受全部相同的對照）；`/ready` route test；audit 欄位 |
| Reliability and execution cost | 全部 in-memory、無網路、可暫停 tokio 時鐘；增加約 15 個測試，秒級 |

## Test Strategy

| Level | Scope | Command / evidence | Applicability |
|---|---|---|---|
| Unit | `Topology::resolve_variants`：AC-003（ERR-001）、AC-008（ERR-002）、ERR-004、重複 key、變數角色衝突、分組；`CatalogRouter` 單組／多組查表 | `cargo test --lib -- mcp_topology catalog_router` | required |
| Integration | SEAM-001：AC-001、AC-002、AC-004（ERR-003）、AC-007（ERR-005）、AC-009；`/ready`：AC-006；歡迎詞：AC-010；單組入口：AC-011；既有全套：AC-005 | `cargo test` | required（has_api） |
| Component | UI | N/A | N/A (has_ui=false) |
| E2E | 完整旅程 | N/A | N/A (has_e2e=false)；上線後以 `/ready?strict=true`、log 的 `falcon_host` 與 audit 抽查 |

NFR「請求路徑不建立連線」：SEAM-001 的 stub 只在建立 `AppState` 時被連線，測試斷言請求期間 stub 的連線數不變。

## References

| Document | Path |
|---|---|
| PRD | `docs/work/mcp-per-env-routing/prd.md` |
| Architecture map | `.agent/knowledge/system-context.md`（部分過時：仍寫五條路由；本案相關描述以程式為準） |
| API reference | `docs/reference/index.md`、`docs/reference/endpoints/ready.md`、`docs/reference/modules/mcp-client.md` |
| Design tokens | N/A (has_ui=false) |
| agentgateway 環境連線說明 | 使用者 2026-12-10 提供的「Agent 串接 agentgateway 不同環境 MCP 連線說明」（方式 B：`/mcp/<專案>/<環境>`） |
| AWS tenant routing | https://aws.amazon.com/blogs/networking-and-content-delivery/tenant-routing-strategies-for-saas-applications-on-aws |
| OWASP fail securely／deny by default | https://devguide.owasp.org/02-foundations/03-security-principles 、 https://cheatsheetseries.owasp.org/cheatsheets/Authorization_Cheat_Sheet.html |
| Bulkhead pattern | https://learn.microsoft.com/azure/architecture/patterns/bulkhead |
| Twelve-Factor dev/prod parity | https://12factor.net/dev-prod-parity |
| MCP 路由實務 | https://gravitee.io/corpus/gen-473/dandelion-chip/mcp-server-routing.html 、 https://zuplo.com/blog/2026/06/05/what-the-best-mcp-gateways-do-in-2026 |
| MCP stateless 規格 | https://modelcontextprotocol.io/seps/2567-sessionless-mcp |

## Gate 2 自檢

- [x] Capability Snapshot 與 manifest 一致。
- [x] Files 覆蓋每個 FR 的實作影響（FR-001：handler／appstate／catalog_router；FR-002：config／topology；FR-003：topology／boot／appstate；FR-004：dto／handler；FR-005：handler／fleet／audit；FR-006：greeting／handler／appstate）。
- [x] Contracts/API/UI 條件式章節已填寫或標示 N/A。
- [x] Flow / Data Flow、Errors、Decisions、Steps 完整。
- [x] Selected Seam 有 repository evidence、成本判斷與 residual checks。
- [x] Test Strategy trace PRD AC-001～011 與 ERR-001～005，capability false 項目為 N/A。
- [x] Gate 2 evidence 已可被 QA / implement 下游讀取（使用者 2026-12-11 核可；`typed_contracts` 的 `cargo check` 於 S1 取得）。

## Gate Package（team 設計核可）

**Changes since previous Gate**：首次提案。v1.1.0 依獨立審查修正 5 項重要問題（eval／單組路由、`disabled`、allowlist 覆寫、log 與 audit、catalog 單一來源）與 8 項次要問題；v1.2.0 依複查修正 eval 入口矛盾、查不到 host 的行為、空的環境組、audit 寫法。

**Evidence checklist**

| 準則 | 證據 |
|---|---|
| 需求可追溯 | PRD FR-001～005、AC-001～010、ERR-001～005 對應 Steps 與 Test Strategy |
| 符合既有架構 | 選擇點沿用「一輪一份 catalog」；連線管理沿用 `McpFleet`；路由鍵沿用 `IdentityContext`；既有 boot API 保留 |
| 隔離完整 | 讀 catalog 的四個路徑都已處理（問答兩處依 host、`/ready` 彙整、歡迎詞每組各自產生）；權限快取、限流、記憶已依 host 分開 |
| 相容 | 出貨 config 不變；`/ready` 只新增欄位；非 strict 判斷不變（AC-005、D-006） |
| 外部做法 | 「最佳實踐對照」一節 |
| 獨立審查 | 2026-12-11 fresh session 審查兩輪：首輪 5 項重要、8 項次要；複查確認全部處理，另提 4 項新問題（N1～N4），本版已處理 |
| 機器檢查 | `check-prd.py --tier team` PASS；`check-selected-seam.py` PASS（skill-commons v0.10.0 的腳本） |

**Risks and open questions**：FU-001（gateway 路由與環境對應，DevOps）；部署主機的 `FALCON_API_BASE_URL` 必須是對照裡的 host，否則開機失敗（fail fast，部署前檢查）；共用 server 連線數 = 組數 × 1；改對照後 session 記憶可能重播舊環境的回答（發布說明提醒）；預設組全斷時整個實例 503（與現況一致）。

**Decision**：使用者 2026-12-11 核可（`/ready` 新增欄位：同意；漏設即開機失敗：同意；兩個 MCP 都分環境、本期全部指向現在的位置）。`meta.yml` spec 已改 `approved`。
