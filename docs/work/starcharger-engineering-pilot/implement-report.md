# 星舟工程第一、二階段驗收

範圍是 S-ENG-AI-01 的第一個可驗收切片。以 `f82a60e` 為基線，透過既有 `/agent/stream` 查 SC0153、同一 session 追問，以及確認工程題在無權時不派送任何工具或模型請求。

## 本機驗收

使用實際 Axum router、現有授權與 session memory、MCP fleet、async-openai HTTP adapter。營運與工程 MCP 均由 loopback fixtures 提供，生成模型是 loopback script，選工具時從實際收到的 user message 取 SC 編號。正規化模型以可計數的 fixture 啟用。資料內容、工具參數欄位及回覆樣本均屬測試資料。

| 場景 | 驗收結果 | 工程 MCP | 營運 MCP | 生成模型 | 正規化模型 |
|---|---|---:|---:|---:|---:|
| 工程權限，問「SC0153 目前進度如何」 | MCP 線上請求為 `starcharger_get_site_detail`、站號 SC0153，回答含 fixture 進度與截止日 | 1 | 0 | 5 | 0 |
| 同一 session 問「那它最近的待協助事項跟週報呢？」 | MCP 再次收到 SC0153，回答含 fixture 待協助事項與截止日 | 1 | 0 | 5 | 0 |
| 星舟財務、營運績效、父層總覽、星星財務、星星工程，各三個工程請求 | Agent SSE 與 OpenAI 合計 15 次 `authz.insufficient` | 0 | 0 | 0 | 0 |
| 同一使用者查詢成功後撤除工程權限，再追問 | 拒絕且回應不帶舊站號或週報；表中只計此次追問的增量 | 0 | 0 | 0 | 0 |
| 星星電力兩條入口直接送明確星舟站號 | 兩次拒絕 | 0 | 0 | 0 | 0 |

MCP 欄只計該次請求的 `tools/call`。兩台 fixture 的開機握手與工具發現不計入。

## 實作邊界

- 在部署設定中明確宣告 `[mcp.servers.starcharger_eng]` 才啟用，七支工程工具只開給 `engproj`，營運 HTML、星星管線與共用 greeting 維持各自授權。設定方式見 [MCP 參考文件](../../reference/modules/mcp-client.md#星舟工程試接)。
- 工程站號與同站指稱在模型正規化之前解析。追問只重用同一 actor 與 session 最近一輪的結構化站號，每輪重新驗權。工程回答原文不寫入供其他主題重用的對話摘要。
- 未連真實工程 MCP 或模型供應商，真實工具 schema、工程資料及模型行為仍需在可用的測試環境驗證。這輪未部署、未推送。

```text
Skill: implement / verification-before-completion / security
Executed At: 2026-12-08 Asia/Taipei

Steps:
PASS Step 1: 確認使用者核可的第一階段、基線及專案邊界
  Evidence: f82a60e、S-ENG-AI-01 v0.5.4、使用者第一階段核可
PASS Step 2: RED-GREEN
  Evidence: 原版對 SC0153 走 off-scope 而非工程意圖或權限拒絕；新測試證實原有星星入口會派送模型
  Evidence: cargo test --offline --lib engineering_acceptance -- --nocapture，4 通過
PASS Step 3: 全套離線驗證
  Evidence: cargo fmt -- --check；cargo clippy --offline --all-targets --all-features -- -D warnings
  Evidence: cargo test --offline --quiet，661 通過（559 lib，7 略過）
  Evidence: 以 f82a60e 的 diff 核對明列授權、同 actor 記憶與星星入口；secret preflight 通過

Result: PASS
Notes: 僅本機整合驗收，未使用線上工程資料或真實生成模型。
```

## 第二階段驗收

第一階段已存為 `786b8d1`。第二階段經實際 Agent SSE 路由、模型 HTTP adapter、MCP HTTP 呼叫與最終回答驗證。模型及兩台 MCP 的回傳皆由本機 fixtures 提供。下表的日期、字串及數值是測試資料。

| 題組 | 工程 MCP 工具 | 線上參數與結果 |
|---|---|---|
| 最早可查哪一天 | `starcharger_get_dashboard_periods` | 不帶日期，回答最早可查日 |
| 整體進度 | `starcharger_get_engineering_dashboard` | 不帶週次或快照日期，沿用來源的前一週預設。回答包含未填分類提醒、預估未提供原因，空值顯示尚無資料 |
| 延遲原因分組 | `starcharger_search_sites` | 保留 `group_by=delay_reason`，不帶快照日期。截斷時顯示共 7 筆、尚有 5 筆未列 |
| SC0153 進度 | `starcharger_get_site_detail` | 只傳站號，由來源選預設快照 |
| 跨站週報 | `starcharger_search_weekly_reports` | 保留指定期間、內部待協助段落與請電關鍵字 |
| 初勘案分組 | `starcharger_search_survey_cases` | 保留工程負責人分組，不帶快照日期 |
| 跨期異動 | `starcharger_compare_snapshots` | 傳入指定兩日，回答含異動數與兩個資料截止日 |

七題各一次工程工具呼叫，營運 MCP 零呼叫。未指定期間時，測試模型刻意填入 2099 年，線上 MCP 請求已移除這些選填日期和週次。

- **最新單站**：先用預設查詢，再依來源提示以 `as_of_date=2026-12-07` 重查一次。回答只帶重查結果與實際截止日。重查若回舊快照或工具錯誤，串流回 `upstream.error`。
- **最新看板**：模型依期間工具回傳的 `2026-W49` 週次呼叫看板，看板請求未帶 `as_of_date`。回答以看板指標結果的截止日為準。
- **資料提醒**：由 Agent 從本輪工具結果附上實際截止日、來源警告、預估未提供原因與清單截斷資訊。驗收讀取 SSE 最後顯示的答案。
- **授權回歸**：重跑第一階段的 SC0153、同站追問及 18 次拒絕情境。拒絕情境的工程 MCP、營運 MCP、生成模型及正規化模型呼叫均為零。

### 驗證紀錄

- `cargo test --offline --lib engineering_acceptance -- --nocapture`，8 項通過。
- `cargo fmt -- --check`、`cargo clippy --offline --all-targets --all-features -- -D warnings` 通過。
- `cargo test --offline --quiet`，665 項通過，7 項略過。管線評估 3 項、離線回覆重播 2 項均通過。
- 文件連結、工作項目格式、錯誤格式與敏感資訊掃描通過。

真實工程 MCP 的參數與回傳契約、資料和模型選工具表現仍待測試環境確認。第二階段保留在本機工作區待檢閱。

## 測試環境實測

2026-12-08（台北時間）以本機 commit `0b7776e` 啟動 Agent，經 `/agent/stream` 連測試環境的 `starcharger-engineering` MCP `0.1.0+8420aa2` 及 OpenRouter 的 `anthropic/claude-opus-4.7`。本機 Falcon 權限服務提供一個有工程讀取權的測試帳號。MCP 和模型使用真實服務。以轉送器擷取實際 MCP 請求與回傳的日期、警告及計數，並重播 SSE 取得最終答案。

### 七支工程工具

七題都命中預期工具。下列 MCP 呼叫均為 HTTP 200，無工具錯誤，七題 SSE 均正常結束。

| 題目 | MCP 工具 | 線上驗證結果 |
|---|---|---|
| 工程看板最早可查日期 | `starcharger_get_dashboard_periods` | 無參數，最早快照日 2025-01-01，最新資料日 2026-11-30 |
| 工程看板整體進度 | `starcharger_get_engineering_dashboard` | 只傳所需指標，沿用預設 2026-W49 |
| 站點清單總數與兩筆樣本 | `starcharger_search_sites` | 先依狀態分組，再以 `limit=2` 取樣。答案顯示共 220 筆、未列 218 筆 |
| SC0153 進度與待協助 | `starcharger_get_site_detail` | 傳 `sites=["SC0153"]`，取回一站，實際資料截止日 2026-11-30 |
| 最近一週含請電的待協助週報 | `starcharger_search_weekly_reports` | 傳 `keywords=["請電"]`、`has_help=true`、`recent_weeks=1`，來源回傳零筆符合 |
| 進行中初勘按工程負責人分組 | `starcharger_search_survey_cases` | 傳 `group_by=engineer`，限定 A1–A6，資料截止日 2026-11-30 |
| 兩日快照狀態異動 | `starcharger_compare_snapshots` | 保留 2026-11-24 與 2026-11-30，實際起點與迄點分別使用 2026-11-22 與 2026-11-30 的快照 |

### 預設期間

看板未指定期間時，實際請求省略年、月、季、週，MCP 選前一週 2026-W49，該期快照截止日為 2026-11-30。補測「2024 年」時，Agent 兩次未把年份送到 MCP，查成 2026-W49。將問句改成「2024年」時，MCP 則正確收到 `year=2024`。目前的期間比對要求數字後緊接「年」，因此日期寫法會改變查詢結果。

### 最新快照

最新看板先查可用期間，再用 `year=2026, week=49` 查指標。SC0153 的預設快照已是 2026-11-30，真實 MCP 未告知有更新日期，Agent 一次查詢即完成。另外直接以 2026-11-23 查 MCP，來源回傳 2026-11-22 快照並提示 2026-11-30，依提示重查後，實際快照確為 2026-11-30。Agent 自動重查的分支已通過前一輪本機測試，這次測試環境的預設快照與最新快照相同。

### 資料提醒

- 工程看板的未填分類警告在最終回答顯示。站點清單的總筆數與未列筆數也與 MCP 相符。
- 2024 年度指標回傳巢狀的 `forecast_unavailable_reason=no_same_cutoff_data`。模型有說明「無同截止日資料」，但同時顯示原始代碼。Agent 的固定提醒目前只讀根層或 `source` 下的原因欄位。
- 看板和跨期比較在回答內文有列出查到的快照日期。固定頁尾會將指標資料日期與快照日期放進同一個「資料截止日」欄。例如比較題頁尾並列 2026-11-04、2026-11-22、2026-11-30，未標示後兩者才是比較的起、迄快照。

本輪七支工具通過，期間解析與資料提醒仍有上述驗收缺口。驗收標的是 `0b7776e`，本輪實測紀錄留在本機，未推送。

## 缺口修正與複驗

以 `0b7776e` 為基線修正三個實測缺口。複驗使用本機重新建置的 Agent、測試環境的真實工程 MCP `0.1.0+8420aa2`、OpenRouter `anthropic/claude-opus-4.7`，以及本機 Falcon 工程權限測試帳號。

### 本機回歸

- 修正前，「2024 年」的 MCP 請求只有指標欄位，遺失 `year`。預估理由代碼也出現在模型請求，看板頁尾將不同日期併列。新增回歸斷言皆在修正前重現問題。
- 修正後，期間比對接受年份與「年」之間的空格。未指定期間時也會移除選填的月與季。工程 MCP 的預估原因在交給模型前譯為中文；回答頁尾按工具及資料類型標示各截止日。
- `cargo test --offline --lib engineering_acceptance -- --nocapture` 通過 11 項，含原有 18 次拒絕情境的零工具與零模型呼叫檢查。
- `cargo fmt -- --check`、`cargo check --offline` 與全目標 Clippy 通過。全套離線測試 668 項通過、7 項略過。管線評估 3 項、離線回覆重播 2 項通過。

Graph Context: source=search state=missing coverage=unknown fallback=rg

### 真實 MCP 與模型複驗

七題皆命中對應工程工具，MCP HTTP 200，Agent SSE 正常結束。

| 題目 | 複驗結果 |
|---|---|
| 可查期間 | 不帶參數，查得最早快照日 2025-01-01 |
| 預設工程看板 | 請求省略年、月、季、週，採用 2026-W49。資料分類警告仍有顯示 |
| 站點清單 | 先按狀態分組，再取兩筆，結果共 220 筆且未列 218 筆 |
| SC0153 明細 | 帶正確站號，資料截止日 2026-11-30 |
| 跨站週報 | 帶最近一週、待協助及「請電」關鍵字，來源回傳零筆符合 |
| 初勘分組 | 依工程負責人分組，限定 A1–A6 |
| 跨期比較 | 送出指定起迄日並保留狀態篩選，分別標示實際起點和迄點快照 |

三個缺口的複驗均通過。

- **含空格的年份**。「2024 年」實際送出 `year=2024`，MCP 回傳 2024 年度資料。
- **中文預估原因**。2024 年度的預估缺資料，最終回答顯示「預估未提供：無同截止日資料」，未含原始原因代碼。
- **看板與比較截止日**。看板分別標示實績（2026-11-04）、本期快照及年度指標（皆 2026-11-30）、上期快照（2026-11-29）。比較題分別標示起點（2026-11-22）、迄點（2026-11-30）以及實際上線資料（2026-11-04）。

另重跑兩個最新查詢。看板先查可用期間，再以 `year=2026`、`week=49` 查指標。SC0153 的預設快照已是 2026-11-30，測試環境未觸發自動重查；本機回歸涵蓋有較新快照提示的情境。

修正留在本機工作區待檢閱，未提交、未推送。

## Falcon 瀏覽器 E2E 與獨立審查

2026-12-08（台北時間）在本機 Falcon 前端 `f7227143` 登入真實 Falcon Dev 帳號後，從瀏覽器的聊天介面送出題目。前端 BFF 將使用者身份轉交本機 Agent，Agent 以 Falcon Dev 驗權後，呼叫測試環境的真實工程 MCP 和 Claude Opus 4.7。驗收對照 BFF 的串流 HTTP 200、Agent 完成紀錄、MCP 實收工具與參數，以及瀏覽器最終畫面。

七個工具題組全數通過。附加的 SC0153 同站追問也使用同一站號，最終畫面顯示 2026-11-30 的資料截止日。「2024 年」的 MCP 請求包含 `year=2024`，最終畫面有中文預估原因，無原始原因代碼。

GPT-6.2 Astra 獨立審查當日的 Agent 提交 `f82a60e`、`786b8d1`、`0b7776e`，發現三個 P2。三個重現測試先在修正前失敗，修正後通過。Astra 複核修正且未發現新的 P1 或 P2。

| 發現 | 修正與複驗 |
|---|---|
| 部分常見中文期間被當成未指定 | 加入相對月份、空格及序數週次。更新後的瀏覽器詢問「第 49 週」時，MCP 收到 `year=2026, week=49` |
| 週報未指定期間時仍可能帶 `recent_weeks` | 僅在未指定期間時移除該選填參數，保留明確指定的週數。真實瀏覽器週報請求未帶 `recent_weeks` |
| 同輪重複呼叫同一工具會覆蓋前次提醒 | 在本輪保留前次呼叫的來源中繼資料，頁尾可合併提示。測試重現前次獨有的警告、截止日與截斷提醒，並確認最終回答保留。真實站點清單複驗顯示共 220 筆、未列 218 筆 |

最終候選版的 Agent 離線測試 671 項通過、7 項略過。Falcon 聊天 BFF 與錯誤相容性測試 70 項通過。Falcon Dev 的現行 CI 只更新前端，尚無已確認的 Dev 專用 Agent 部署目標，等待連線資訊後再部署與驗收。
