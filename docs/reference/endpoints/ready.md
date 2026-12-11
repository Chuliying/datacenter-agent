# `GET /ready`

> ← 回 [端點總覽](./index.md) ｜ [專案主體](../index.md)
>
> **Source**：[`src/server/handler.rs`](../../../src/server/handler.rs) → `ready()`；回應型別 [`dto.rs`](../../../src/server/dto.rs) → `ReadyBody` / `ReadyChecks` / `ReadyServer` / `ReadyVariant` / `ReadyQuery`

## 用途
Readiness 探針：服務是否**準備好接流量**。檢查三件事：
1. `OPENROUTER_API_KEY` 非空（`checks.api_key`）。
2. LLM `base_url` 可達 —— 對 base url 發 `HEAD`（2s timeout 的 probe client）（`checks.base_url_reachable`）。
3. MCP：預設 Falcon host 那組**至少一台**宣告的 MCP server 是 ready（`mcp`）。加 `?strict=true` 時改成**每一組的每一台**都 ready、且被授權的工具都在（`mcp_variants`）。

## 契約
| 項目 | 值 |
|---|---|
| 方法 / 路徑 | `GET /ready`、`GET /ready?strict=true` |
| 認證 | **需要**（bearer；現況 — 見下方註記） |
| 成功 | `200 OK`（`ready=true`） |
| 失敗 | `503 Service Unavailable`（`ready=false`，body 同樣形狀） |
| `strict` 不是 `true`／`false` | `400`，`{"error":"invalid query: `strict` must be `true` or `false`","code":"request.invalid"}` |

> 現況 `/ready` 走 bearer，缺 token 回 `418`（不是 503）。Kubernetes HTTP probe 可配置 headers；實際相容性取決於 deployment profile，而 repo 沒有部署 manifest。完成樣貌要求明確決定並測試 probe auth policy，見 [PRD FR-011](../prd.md)。

### 回應 body
```json
{
  "ready": true,
  "strict": false,
  "checks": { "api_key": true, "base_url_reachable": true },
  "mcp": [
    { "name": "datacenter", "state": "ready", "missing_tools": [] },
    { "name": "eng", "state": "unavailable", "missing_tools": ["eng__bill_revenue"] }
  ],
  "mcp_variants": [
    {
      "label": "all",
      "falcon_hosts": [],
      "mcp": [
        { "name": "datacenter", "state": "ready", "missing_tools": [] },
        { "name": "eng", "state": "unavailable", "missing_tools": ["eng__bill_revenue"] }
      ]
    }
  ]
}
```

- `mcp`：每一台在 `[mcp.servers.<name>]` 宣告的 server，依名稱排序。`state` 是 `ready` 或 `unavailable`。
- `missing_tools`：這台 server 的工具裡，被授權（四段 grants 與 `[authz.permission_tools]`、`[authz.intent_tools]` 的聯集）卻不在目前目錄裡的，排序過。server
  unavailable 時就是它被授權的全部工具。
- `mcp_variants`（附加欄位）：每個 MCP 組，預設 host 那組排第一。一組 = 解析後 MCP 端點完全相同的 Falcon host（見
  [mcp_client · 依 Falcon 環境分組](../modules/mcp-client.md#依-falcon-環境分組)）。
  - `label`：所有 host 共用一組時是 `all`，否則是那組的 host（去掉 scheme）用 `+` 串起。
  - `falcon_hosts`：那組的 host，去掉 scheme；只有一組時是空陣列（代表全部 host）。
  - `mcp`：那組宣告的 server。非預設組只檢查它有宣告的 server 的授權工具；對某環境 `disabled` 的 server 不在那組裡，也不要求它的工具。
- `mcp` 等於預設 host 那組的 `mcp`，舊的 client 不用改。
- body 只有 config 裡的名字與去掉 scheme 的 host：沒有 URL、沒有錯誤文字。

## 行為註記
- `ready = api_key && base_url_reachable && 預設組至少一台 ready && (!strict || 每組每台都 ready 且沒有缺的工具)`。
- 沒有任何一台 ready 時，不加 `strict` 也是 `503`。
- 讀的是當下那一份工具目錄快照（supervisor 發布的最新一份，見 [mcp_client · fleet](../modules/mcp-client.md#fleet每台-server-一個-supervisor)）。
- base url probe 失敗只記 `warn`，不讓 handler 崩。
- probe client timeout 在 [`appstate.rs`](../../../src/appstate.rs) 建構（2 秒）。
- 測試：`source_availability::ready_reports_each_server_and_strict_requires_every_granted_tool`
  （預設與 strict 的狀態碼與 body、`strict=maybe` 回 400、server 回來後 strict 變 200、拼錯的授權工具讓 strict 失敗、
  沒有 server ready 時不加 strict 也 503、body 不含 URL 與錯誤文字）；
  `env_routing::env_routing_strict_ready_reports_every_variant`（rt 組缺工具 → strict 503、`mcp` 仍是預設組、不帶 URL）；
  `env_routing::env_routing_strict_ready_ignores_servers_a_variant_does_not_declare`。

## 維運說明
- **接流量用不加 `strict` 的；部署管線與 smoke check 用 `?strict=true`。** 單一 instance 的部署不該因為一個資料來源掛了就整個退出流量：
  不加 `strict` 時，只要還有一台 server ready 就是 200，需要掛掉那台的請求各自回
  `503 upstream.source_unavailable`（見 [端點總覽 · client 契約](./index.md#client-契約)）。
- strict 失敗的情況（每一種都在 body 裡看得到）：
  - 有一台宣告的 server 是 `unavailable`；
  - 有一個被授權的工具，它的前綴對不上任何 **ready** 的宣告 server 所列出的工具（例如 server 更新後改了工具名、或 grant 拼錯）：
    這個工具會列在它那台 server 的 `missing_tools` 底下。
- 報表路由（`/ss-report`，以及走 report pipeline 的 prompt）的可用性是**全有或全無**：只要有一支**權限允許**的工具不可用，整份報表回
  `503 upstream.source_unavailable`，不會少掉那個主題照樣出報表。只有**權限**會把報表縮成允許的主題。
- 一台 server 若一直以 keep-alive 撐著握手不回答，它會維持 `unavailable` 直到那次握手結束：fleet 不放棄進行中的握手，同一台一次只有一個嘗試
  （見 [mcp_client · fleet](../modules/mcp-client.md#fleet每台-server-一個-supervisor)）。
- `missing_tools` 跟著目錄快照變：server 的 `notifications/tools/list_changed`、`[mcp].refresh_interval_ms`（預設 5 分鐘）的定期重列、
  或工具呼叫以連線或 session 錯誤失敗後的探測，才會更新它。rmcp 的工具列表快取沒有打開，每次重列都真的問 server。

## 範例（curl）
```bash
curl -i http://localhost:8080/ready \
  -H "Authorization: Bearer $GLOBAL_TOKEN"
# 就緒（至少一台 MCP server ready）→ 200 OK
# 未就緒 → 503 Service Unavailable，body 同樣形狀

curl -i "http://localhost:8080/ready?strict=true" \
  -H "Authorization: Bearer $GLOBAL_TOKEN"
# 每台 server ready、每個授權的工具都在 → 200；否則 503
# 缺 token → 418（現況；見上方註記）
```

## 相關
- 純存活檢查 → [`/health`](./health.md)
- API key / base url 來源 → [appstate（LlmDefaults）](../modules/server.md) 與環境變數
