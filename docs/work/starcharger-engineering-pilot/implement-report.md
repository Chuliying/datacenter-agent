# 星舟工程第一階段驗收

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
