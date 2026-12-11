# `GET /greeting`

> ← 回 [端點總覽](./index.md) ｜ [專案主體](../index.md)
>
> **Source**：[`src/server/handler.rs`](../../../src/server/handler.rs) → `greeting()`；預生成 [`src/server/greeting.rs`](../../../src/server/greeting.rs)；回應型別 [`dto.rs`](../../../src/server/dto.rs) → `GreetingResponse`

## 用途
回傳一句**預生成、具資料感知**的歡迎詞。開機時數個背景任務各跑一次**兩階段 greeting
pipeline**（`fetcher → analyst`），把結果存進 `AppState::greetings`；本端點隨機挑一句。
歡迎詞會引用資料，所以**每個 MCP 組各自產生一池**（見 [mcp_client · 依 Falcon 環境分組](../modules/mcp-client.md#依-falcon-環境分組)），
本端點取選到的 Falcon host 那組。

greeting 用 [sub-agent 層](../modules/agent.md)的 `build_greeting_pipeline`，
兩份 prompt 是 `greeting_fetcher_system` / `greeting_analyst_system`。fetcher 的工具是
`[insight.grants].fetcher`（`{server}__{tool}` 名稱），從當下的工具目錄快照解析。

## 契約
| 項目 | 值 |
|---|---|
| 方法 / 路徑 | `GET /greeting` |
| 認證 | **需要**（bearer） |
| 成功 | `200 OK` |
| 失敗 | `503 Service Unavailable`（greetings 尚未就緒，請稍後重試） |

### 回應 body
```json
{ "greeting": "...", "scope": "full", "capabilities": ["revenue", "charging", "member", "site-build"] }
```

`scope` 為 `"full"`（資料感知問候）或 `"neutral"`（權限不足時的中性問候，不含任何數字）。
`capabilities` 列出此使用者**實際能跑**的分析意圖：`[authz.intent_tools]` 中所需工具全部被其權限解鎖的意圖
（不含 `unknown` / `report`；所需工具為空的意圖一律列入），持有任一 `[authz].ss_chat_permissions` 時另加 `"ss-chat"`。
未帶 `X-Falcon-Authorization` 時為完整清單；空陣列代表此帳號沒有任何可用主題，前端應直接說明而非列出會被拒絕的主題
（判定：`authz::greeting_capabilities`）。

### 依權限縮放（`X-Falcon-Authorization` 選用）
本端點不在 identity middleware 之內（探測與歡迎詞必須在解析使用者前就能用），但**若請求帶
`X-Falcon-Authorization: Bearer <FALCON_ACCESS_TOKEN>`**，handler 會向 Falcon 解析權限並決定：

| 情況 | 回應 |
|---|---|
| 未帶 header | 全域資料感知問候（舊行為） |
| 權限解鎖 `[insight.grants].fetcher` 的**每一個**工具 | 全域資料感知問候，`scope: "full"` |
| 權限只解鎖部分工具、無工具（如僅 `engproj`）、header 格式錯誤、Falcon 無法驗證 | 中性問候 `請選擇事業單位，或直接輸入想了解的營運問題。`，`scope: "neutral"`，仍是 `200` |
| `X-Falcon-Api-Base-Url` 指向白名單外（或格式錯誤）的 Falcon | 同上，中性問候、`scope: "neutral"`、`200`；token 不會送往任何 Falcon |

判定為 `authz::greeting_scope_allows`。保守設計：預生成的問候可能同時引用營收、會員與站點數字，
只要有一類工具不在使用者權限內就整句換掉，避免使用者在歡迎詞先看到自己提問會被拒絕的數字。

## 行為註記
- 選池：`X-Falcon-Api-Base-Url` 在允許清單內 → 那個 host 所屬組的池；沒帶或不在清單、且沒帶 `X-Falcon-Authorization` → 預設 host 那組；
  帶了 token 但 host 被拒 → 中性歡迎詞（與改版前相同）。
- 從那組的池（`Greetings::pool(index)`）隨機 `choose`。
- 若 vector 還空（背景任務未完成）→ `AppError::ServiceUnavailable`（`503 server.unavailable`）。
- 生成時機：開機時 `main` 為每組 spawn 三個背景任務，各產生一句（log 帶 `variant=<label>`）。開機是降級模式（有 MCP server 還沒 ready 也照樣開），
  所以 greeting fetcher 需要的工具在當下的目錄快照裡可能還不在：這時任務**等下一份目錄快照**再試，
  不會因為開機那一刻 server 還沒好就永遠失敗。其他失敗（LLM、MCP 呼叫）記一筆 `greeting.failed` 後丟掉那一句（`error` 欄位是經 `log_detail` 遮蔽 URL、跳脫、限長的錯誤鏈）。
- 一句 greeting 從 pipeline 到本端點的文字由 `server::route::tests::the_greeting_the_pipeline_writes_is_the_one_served` 釘住
  （analyst 寫的那句就是本端點回的那句）。
- 生成邏輯與 prompt 來源見 [server 模組 · greeting](../modules/server.md#greeting) 與
  [agent 模組](../modules/agent.md)。

## 範例（curl）
```bash
curl -s http://localhost:8080/greeting \
  -H "Authorization: Bearer $GLOBAL_TOKEN"
# → {"greeting":"...","scope":"full"}
# 尚未就緒 → 503 Service Unavailable

curl -s http://localhost:8080/greeting \
  -H "Authorization: Bearer $GLOBAL_TOKEN" \
  -H "X-Falcon-Authorization: Bearer $FALCON_ACCESS_TOKEN"
# 權限不足的角色 → {"greeting":"請選擇事業單位，或直接輸入想了解的營運問題。","scope":"neutral"}
```

## 相關
- 預生成任務 → [server 模組](../modules/server.md)
- prompt 載入（`greeting_fetcher_system` / `greeting_analyst_system` / `greeting_user`）
  → [專案主體 · 啟動與組裝](../index.md#4-啟動與組裝top-level-接線)
