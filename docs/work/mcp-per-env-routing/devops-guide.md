# Agent 分環境接 MCP：DevOps 配合說明

更新：2026-12-11　對象：DevOps　聯絡：Agent 開發（Liying）

線上版（可分享、可留言）：https://claude.ai/artifact/QkH2bPSq3bPBgtzCWZSQYU

## 一句話

Agent 改成依「使用者來自哪個 Falcon 環境」去接那個環境的 MCP。程式已完成。要真的分開，需要 DevOps 開好各環境的 MCP 路由、設好環境變數。

## 現在的問題

- rt 的 Agent 接到的是 dev／QA 的 MCP，rt 使用者看到的資料不是 rt 的。
- 原因：Agent 只認一組 MCP 位置，不分環境。

## 改版後怎麼運作

- BFF 送來的 `X-Falcon-Api-Base-Url` 會告訴 Agent 這個使用者是哪個環境（dev／stage／rt／prod）。
- Agent 依這個環境，選 config 裡對應的 MCP 位置。
- 找不到對應就直接報錯，**不會**改接別的環境。
- 只需要一套 Agent，不用每個環境各部署一套。
- Agent 不送自訂 header（例如 `X-Env`），gateway 只要照路徑分流就好。

目前出貨設定：四個環境都指向同一個變數 `DATACENTER_MCP_URL`，行為和改版前一樣。等 DevOps 準備好，Agent 這邊改 config 就能切開。

## 需要 DevOps 做的事

### 1. 開好每個環境的 MCP 路由

照 agentgateway 現有的路徑寫法（`/mcp/<專案>/<環境>`），每個要分開的環境開一條。請 DevOps 填入位置：

| Falcon 環境 | Falcon host | datacenter MCP | 星舟工程 MCP |
|---|---|---|---|
| dev | `https://dev.hdre-eomc.com` | 待填 | `/mcp/starcharger/dev`（預留） |
| stage | `https://stage.hdre-eomc.com` | 待填 | 待填 |
| rt | `https://rt.hdre-eomc.com` | 待填 | 待開（目前沒有） |
| prod | `https://hdre-eomc.com` | 待填 | 待填 |

- 兩個環境可以共用同一條路由，例如 dev 和 stage 都接 qa。
- 某環境還沒有路由，就先標「停用」。Agent 在那個環境不會提供這個 MCP 的功能，也**不會**改接別的環境。
- 請不要讓 rt 先暫接 qa，這正是要修的問題。

### 2. 設環境變數

每個不同的位置用一個變數，名稱規則：

- URL 變數：大寫英文、數字、底線，結尾一定是 `_MCP_URL`。例：`DATACENTER_RT_MCP_URL`。
- token 變數（只有 MCP 端點要 bearer 時才需要）：結尾一定是 `_MCP_TOKEN`。走 gateway 的話，token 由 gateway 注入，Agent 不用設。
- URL 要 `http://` 或 `https://` 開頭，不能夾帳密（`user:pass@`）。

注意：

- config 有宣告的變數沒設 → Agent 開不起來。
- 設了 `*_MCP_URL`／`*_MCP_TOKEN` 卻沒人用 → Agent 也開不起來（避免打錯字沒人發現）。
- 所以新增變數要和 Agent 的 config 變更**同一次上線**。

### 3. 網路

- Agent 所在主機要連得到每一條 MCP 路由（防火牆、白名單）。

### 4. Falcon 設定別動到

- `FALCON_API_BASE_URL` 一定要是上表四個 host 之一。
- 如果有設 `FALCON_API_ALLOWED_BASE_URLS`，裡面每個 host 都要在 Agent config 有對應，否則開不起來。

## 上線流程

1. DevOps 開好路由，把每個環境的位置給 Agent 開發。
2. Agent 開發改 `config/config.toml`，例如：

   ```toml
   [mcp.servers.datacenter.by_falcon_host]
   "https://dev.hdre-eomc.com"   = { url_env = "DATACENTER_DEV_MCP_URL" }
   "https://stage.hdre-eomc.com" = { url_env = "DATACENTER_DEV_MCP_URL" }
   "https://rt.hdre-eomc.com"    = { url_env = "DATACENTER_RT_MCP_URL" }
   "https://hdre-eomc.com"       = { url_env = "DATACENTER_MCP_URL" }

   [mcp.servers.starcharger_eng.by_falcon_host]
   "https://dev.hdre-eomc.com"   = { url_env = "STARCHARGER_ENGINEERING_MCP_URL" }
   "https://stage.hdre-eomc.com" = { url_env = "STARCHARGER_ENGINEERING_MCP_URL" }
   "https://rt.hdre-eomc.com"    = { disabled = true }
   "https://hdre-eomc.com"       = { disabled = true }
   ```

3. DevOps 在部署環境設好對應變數（上例要 `DATACENTER_DEV_MCP_URL`、`DATACENTER_RT_MCP_URL`、`DATACENTER_MCP_URL`、`STARCHARGER_ENGINEERING_MCP_URL`）。
4. 一起部署，然後做下面的驗證。

## 驗證

**看 `/ready?strict=true`**

```bash
curl -s "http://<agent>/ready?strict=true" -H "Authorization: Bearer $GLOBAL_TOKEN"
```

- 回 `200` 才算過；`503` 表示有一組沒好。
- `mcp_variants` 列出每一組：`falcon_hosts` 是哪些環境，`mcp` 是那組每個 MCP 的狀態。
- `state` 要是 `ready`，`missing_tools` 要是空的。

**看 log**

- 開機時每組一行 `tool catalog built`，帶 `variant=<組名>` 和那組的環境。
- 每次問答的 log 和 audit 帶 `falcon_host=rt.hdre-eomc.com` 這類欄位，可以確認 rt 的請求真的走 rt。

## 開不起來時

| 錯誤訊息關鍵字 | 原因 | 處理 |
|---|---|---|
| `has no entry for the allowed Falcon host` | 某個允許的環境在 config 沒有對應 | 請 Agent 開發補 config |
| `is unset or blank` | config 用到的變數沒設 | 補設變數 |
| `is set, but no [mcp.servers.*] declaration uses it` | 多設了沒人用的變數，或名字打錯 | 拿掉或改名 |
| `is not an http:// or https:// URL` | URL 格式不對或夾帳密 | 修正 URL |
| `has no MCP server left` | 某環境所有 MCP 都停用 | 至少開一個，或請 Agent 開發調整 |

錯誤訊息只會寫變數名稱和 host，不會印出 URL 或 token 的值。

## 不需要做的事

- 不用每個環境各部署一套 Agent。
- 不用讓 Agent 送 `X-Env` 或其他自訂 header。
- 不用改 BFF，它本來就會送 `X-Falcon-Api-Base-Url`。

## 參考

- Agent 設定細節：`docs/reference/modules/mcp-client.md`（「依 Falcon 環境分組」一節）
- `/ready` 欄位：`docs/reference/endpoints/ready.md`
