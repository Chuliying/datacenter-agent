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
