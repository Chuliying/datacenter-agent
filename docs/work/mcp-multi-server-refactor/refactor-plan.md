# 多台 MCP server 改動：缺陷驗證與重構規劃

- 狀態：**規劃 v2，執行中**。Q8、Q4、Q6、Q10 已於 2026-12-04 回答（第 13 節），其餘開放問題在各自擋住的步驟開工前再問。執行狀態看 [`plan/plan.md`](plan/plan.md)，驗證證據看 [`implement-report.md`](implement-report.md)。本文件是設計依據，不含程式碼。
- 對象：`spike/mcp-bearer-auth` 分支工作區的未 commit 改動（HEAD `3d13a3c`，2026-12-04 的工作區狀態）。文中行號都以這個狀態為準，檔案一動就會位移。
- **基底更正（2026-12-04，交接時發現）**：這個分支的 HEAD `3d13a3c` 不是 `main`。本機與 remote 的 `main` 都在 `7d6903c`；`3d13a3c` 是疊在上面的一個未合併 commit（per-request Falcon host，另存在 `fork/feat/identity-multi-falcon-host`），動了 21 個檔案。本文說「`main` 上就有」的地方，當時是對 `HEAD` 驗的；已補查：`mcp_client.rs`、`agent/tools.rs`、`llm_connector/`、`agent/wiring.rs`、`agent/payload.rs`、`agent/engine.rs`、`Cargo.toml` 在 `main` 與 `HEAD` 之間完全相同，所以 B1–B4、B8、B19 的結論對 `main` 成立。但 `handler.rs`、`appstate.rs`、`config.rs`、`codes.rs` 在兩者之間有差異，這幾個檔案的行號與 B6、B7 的細節在 `main` 上要重新對一次。「從 `main` 重做」也因此多一個要決定的事：基底是 `main` 還是那個 identity 分支（併入 Q8）。
- 文件形狀：這是 supporting document。規劃當時依交辦約束只新增這一個檔案；2026-12-04 進版控時已補上 `meta.yml`（`execution_mode: refactor`）、登錄 [`../index.md`](../index.md)，第 7 節轉成 canonical [`plan/plan.md`](plan/plan.md)。本文內容除了狀態標記與第 12、13 節的回填之外，維持規劃 v2 的原文。
- 與現況權威的關係：第 5 節的錯誤邊界是 [`reference/prd.md`](../../reference/prd.md) FR-009（「對 client 只回 stable code；完整 upstream chain 去敏後留 server log」）與 FR-007（audit 不輸出 credential URL、raw upstream error）的落地，不是新需求。
- **v2 相對 v1 改了什麼**（2026-12-04，同一天）。v1 有四處是遷就現有程式而不是照最佳做法寫的，使用者指出專案還小、有餘裕調整之後，四處全部改掉，另外加上協定升版：

  | 題目 | v1 | v2 |
  |---|---|---|
  | 工具命名 | 名字不變，config 宣告每台擁有哪些工具 | **`server__tool` 前綴**，路由由前綴決定，不需要擁有權清單（4.3） |
  | 上游不在時 | 開機 fail-closed，不做重連 | **catalog refresh**：重連、工具清單更新、降級開機、「資料來源不可用」是同一個機制（4.6、T8） |
  | legacy 迴圈 | 留著，只修它的洩漏點 | **刪掉**，eval live 模式改跑正式 pipeline（T4） |
  | 對外錯誤 | 只處理 MCP 錯誤，其餘加棘輪擋新增 | **所有**對 client 與 audit 的錯誤都換成不含自由字串的型別，棘輪從零例外開始（T3） |
  | rmcp / MCP 協定 | 沒提 | **client 端升到 rmcp 3.12**，已實測可對接現行 0.17 server（第 8 節、T2） |
  | 實作起點 | 疊在現有 diff 上 | **從 `main` 重做**，spike 留作參考（T0；這一點使用者沒有明講同意，列為 Q8） |

## 0. 結論

1. **URL 洩漏成立，而且比 review 寫的更廣。** 已用真實的 `McpHandle::call_tool_text` 實測重現。出口有三類：回餵模型、**HTTP 回應本體**（SSE error frame、OpenAI 相容錯誤物件）、**audit 紀錄**。這條洩漏**不是這個分支引入的**，`main` 上單台部署現在就會在 datacenter MCP 斷線時把它的 URL 送進 OpenRouter。升 rmcp 不會修掉它：3.12.1 的錯誤訊息一樣帶 URL（附錄 D）。
2. **新發現一個正式環境現在就有的可用性問題：上游 MCP 重啟之後，agent 必須跟著重啟。** 用真的 `datacenter-mcp` 執行檔實測：server 重啟後，現行 client（rmcp 0.17）的每一次呼叫都永久失敗，新建一個 client 則正常。原因是 datacenter-mcp 是有 session 的，重啟後舊 session 不存在，而 0.17 client 不會重新握手。同一個測試換成 rmcp 3.12.1 client，三次呼叫全部自動恢復（附錄 D）。
3. **D5 / D6 / D8 / D9 都確認**，是實際跑 mutation 驗的。措辭更正：這四條不是「程式現在寫錯」，是「把它改錯之後測試照樣全綠」。另外多驗到一條更要緊的：把「多台時禁用 `"*"`」這道**安全性檢查整段拿掉，測試也全綠**。N3 也比描述更糟，三處 header 任改都綠。
4. **建議的做法是從 `main` 重做，不是在現有 diff 上修。** 現有約 1200 行改動裡，路由表、env 拓樸規則、conventions 標題、兩份連線迴圈在目標設計下都不存在，能沿用的大約三成（bearer token 規則、握手與列工具逾時、收尾、stub 擴充、`examples/probe_mcp.rs`）。spike 不丟，commit 起來當參考。
5. **設計上採用的四個決定**：工具名加 server 前綴；對模型與對 client 各一道「型別裡沒有自由字串」的錯誤邊界；宣告式拓樸加上會自己重連與更新的工具目錄；每輪只解一次工具集，prompt、tool array、路由都從同一份快照來。細節在第 4、5 節，前後對照在第 6 節。
6. **rmcp 升版建議一起做，而且排前面。** 量過了：把 `Cargo.toml` 改成 3.12.1 之後第一輪編譯只有 2 個檔案、9 個錯誤；實測新 client 對現行 0.17 server 可以直接握手（協商到 `2025-06-18`），所以 **client 可以單獨升，不必等上游**。它直接修掉第 2 點，也讓 T8 少寫一大塊。server 端升到無 session 的 `2026-07-28` 是別的 repo 的事，列為後續。
7. **一個決定這批能不能算完成的事實沒有變**：出貨用的 `config/config.toml` 沒有任何一條 grant 提到工程 MCP 的工具。第二台現在連得上、列得出工具、但沒有任何 pipeline 叫得動。哪個權限碼解鎖哪些工程工具是產品決定，不在本規劃內（X3、第 14 節），但它不做，「多台」就只是基礎建設。

## 1. 驗證方法與基線

| 項目 | 做法 |
|---|---|
| 讀碼 | 直接讀工作區現況，不看 diff 摘要；每條結論附檔案與行號 |
| 依賴行為 | 讀 `~/.cargo/registry` 內 `rmcp-0.17.0`、`rmcp-3.12.1`、`reqwest-0.13.4` 原始碼；rmcp 的 changelog 與 MCP `2026-07-28` 規格的 changelog 取自官方來源（第 8 節列出） |
| 洩漏重現 | 在 repo 外建一個只依賴本 crate 的小程式，起一個本機假 MCP HTTP server，握手後讓它消失，呼叫真實的 `call_tool_text`（附錄 A） |
| Mutation | 把工作區複製到 repo 外，每次只套一個變異，跑 `cargo test --offline --lib --bins --tests`（附錄 B） |
| 上游重啟 | 用本機已建好的真實 `datacenter-mcp` 執行檔（rmcp 0.17、`LocalSessionManager`）綁 loopback，client 連上後把 server 殺掉重起，再呼叫。client 分別用本 repo 現行程式（rmcp 0.17）與一支 rmcp 3.12.1 的探針（附錄 D） |
| 升版成本 | 把工作區複製到 repo 外，只改 `Cargo.toml` 的 rmcp 版本，跑 `cargo check --all-targets`，數編譯錯誤（附錄 E） |
| 基線 | 未變異的複本：exit 0，lib 366 passed / 0 failed，整合測試全綠（六個 live 測試為 ignored） |

repo 本體沒有被修改、沒有 commit、沒有 stash、沒有切分支。`target/` 內的測試執行檔在這個 session 的沙箱裡無法執行，所以所有測試都在 repo 外的複本上跑。`~/datacenter-mcp` 只讀取原始碼並執行它既有的執行檔，沒有重建、沒有寫入。

沒有驗到的事，明講：

- 兩台**線上的**上游都沒有連（沒有憑證，也不該連）。本機那支 `datacenter-mcp` 執行檔是 2026-06-26 建的，廣告 6 支工具；線上版本廣告幾支我不知道。「19 個名字」這個數字無法離線確認。
- 工程那台（Python 寫的）完全沒有實測。rmcp 3.x client 對它的相容性、它是不是真的無 session，都只有 `examples/probe_mcp.rs` 的註解可以依據。
- 失敗情境實測過的有：連線被拒、HTTP 500、上游重啟後 session 失效。逾時、401、回傳壞 JSON 沒有實測。
- 升版只量了「第一輪編譯錯誤」。9 個是下限，修掉之後可能露出下一層；也沒有在升版後跑過測試。
- rmcp `ServiceError` 自己的 `Display`（不經 anyhow）也會帶出 URL 這一點，是從原始碼推得的，沒有單獨執行。

## 2. 缺陷驗證結果

| ID | 判定 | 一句話 |
|---|---|---|
| D1 URL 洩漏 | **確認，範圍更廣** | 實測重現；出口有三類，且 `main` 已存在 |
| D2 token 有設、URL 沒設被跳過 | 確認 | `continue` 發生在讀 token 之前 |
| D3 「`DATACENTER_MCP_URL` 是最低要求」 | 確認 | 程式只要求至少一台；連測試名稱都寫錯 |
| D4 conventions 標題列出全部工具 | **確認，描述有三處不準** | 只影響 fetcher 與 legacy prompt、grant 其實已在現場、後果比「混淆」嚴重 |
| D5 `servers_without_granted_tools` | 確認（mutation 存活）；doc 錯誤確認 | 唯一呼叫端只寫 log，測試碰不到 |
| D6 `server_count()` | 確認（mutation 存活） | 現行實作是對的，是「寫死 1 也全綠」 |
| D8 `MCP_LIST_TIMEOUT` | 確認（mutation 存活） | 沒有任何「掛住的 server」測試 |
| D9 `list_openrouter_tools` 多台 bail | 確認（mutation 存活） | 測試只在單台 handle 上呼叫它 |
| D10 內建 sink 遮蔽 | **確認，另有一個延伸** | `"*"` 會把內建 sink 發給 fetcher |
| N3 header 三處手動同步 | **確認，比描述更糟** | 三處各自改掉都綠 |
| N4 `same_endpoint` 區分大小寫 | 確認，後果與描述不符 | 不會靜悄悄連兩次，會以誤導的撞名訊息中止開機 |
| N7 `config.spike.toml` | 確認，處置要修正 | 刪之前要先搶救內容 |
| D7 `main.rs` 無測試模組 | 確認 | 維持不動，但會被第 7 節 T5 順帶化解一半 |
| N8 六個整合測試 + 兩個 example 用單台 handle | 確認，但目標不對 | 見 4.4 |

### D1：URL 洩漏

**路徑。** [`call_tool_text`](../../../src/mcp_client.rs#L417) 在 428–432 行把 rmcp 的錯誤用 `with_context` 包成 `anyhow::Error` 回傳。rmcp 那一側是巢狀的 `thiserror`：`ServiceError::TransportSend` 的 Display 是 `"Transport send error: {0}"`（`rmcp-0.17.0/src/service.rs:34`），內層 `DynamicTransportError` 是 `"Transport [{transport_name}] error: {error}"`（`src/transport.rs:230`），再內層 `StreamableHttpError::Client` 是 `"Client error: {0}"`，最內層 reqwest 的 Display 結尾固定補上 `" for url ({url})"`（`reqwest-0.13.4/src/error.rs:280`）。

**實測輸出**（URL 路徑放了識別字串 `SECRET-INTERNAL-ENG`）：

```text
[down]  {e}   = calling MCP tool `get_revenue`
[down]  {e:#} = calling MCP tool `get_revenue`: Transport send error: Transport [rmcp::transport::worker::WorkerTransport<…StreamableHttpClientWorker<reqwest::async_impl::client::Client>>] error: Client error: error sending request for url (http://127.0.0.1:57225/SECRET-INTERNAL-ENG/mcp)
[http 500] {e:#} = calling MCP tool `get_revenue`: Transport send error: Transport [rmcp::…] error: Unexpected content type: Some("text/plain")
```

讀法：`{e}` 只印最外層 context，不漏；`{e:#}` 與 `{e:?}` 漏出完整 URL（含路徑）。HTTP 500 那種失敗不帶 URL，但會把 Rust 內部型別路徑送出去，這說明這段文字從來不是為模型寫的。

**出口。** 同一個 `anyhow::Error` 有三類去處：

| 類別 | 位置 | 送到哪裡 |
|---|---|---|
| A 模型 | `llm_connector/agent.rs:491` `"ERROR: tool call failed: {e:#}"` | tool message，下一輪進 OpenRouter。**只在 eval 路徑可達**：唯一的直接引用是 [`runtime/turn.rs:200`](../../../src/runtime/turn.rs#L200) 的 `LlmAgentPort`，而它從未被建構（`llm_connector/mod.rs:19–22` 自己寫明）；實際呼叫者是 eval runner 的 `generate`（[`runner.rs:257`](../../../src/runtime/eval/runner.rs#L257)）。正式服務的模型出口是下一列 |
| A 模型 | [`agent/tools.rs:762`](../../../src/agent/tools.rs#L762) `Rejected { reason: "… Transport error: {e:#} …" }` | [`payload.rs:601`](../../../src/agent/payload.rs#L601) 組成 tool message；`last_rejections` 還會在後續 nudge 再引用一次 |
| B HTTP client | [`agent/tools.rs:751`](../../../src/agent/tools.rs#L751) 第二次失敗時 `AgentError::Capability("… {e:#}")` | [`engine.rs:503`](../../../src/agent/engine.rs#L503) → [`handler.rs:1749`](../../../src/server/handler.rs#L1749) 的 SSE `StreamFrame::Error`；以及 `resolve_outcome` → [`handler.rs:1513`](../../../src/server/handler.rs#L1513)、[`:1667`](../../../src/server/handler.rs#L1667) 的 OpenAI 錯誤物件 |
| C audit | 同一個字串被當成 `AuditEvent::ResponseFailed.error_code` | [`handler.rs:908`](../../../src/server/handler.rs#L908)、`:1505`、`:1659` |

`MCP_TRANSPORT_RETRIES` 是 1（[`tools.rs:630`](../../../src/agent/tools.rs#L630)），所以 B、C 在同一輪同一支工具第二次失敗時就會發生，不是罕見路徑。

**review 說對的部分。** `route()` 確實不是洩漏路徑。[`mcp_client.rs:387–391`](../../../src/mcp_client.rs#L387) 的註解、[`:799–801`](../../../src/mcp_client.rs#L799) 的測試註解、[`mcp-client.md`](../../reference/modules/mcp-client.md) 第 15 行，三處都把「路由失敗訊息不含端點」寫成像是「端點不會進模型」。第 782 行那支測試只斷言了「查無此工具」這一條路徑。

**要補充的三點。**

1. 這是既有缺陷。`git show HEAD:src/mcp_client.rs` 第 183 行與 `HEAD:src/llm_connector/agent.rs` 第 491 行已經是同樣的寫法。所以修復應該能獨立於這個分支先進 `main`（開放問題 Q4）。
2. bearer token 不在這條鏈上（reqwest 的錯誤不帶 header）。但 URL 整串會出去，所以任何把憑證放在 query string 的端點都會連憑證一起漏。[`mcp-client.md`](../../reference/modules/mcp-client.md) 第 30 行已經記過這個風險。
3. 握手失敗的 context 直接內插 `{url}`（[`mcp_client.rs:120`](../../../src/mcp_client.rs#L120)）。目前只流向開機錯誤與 eval CLI，是 operator 端，不算洩漏，但它說明 URL 現在是到處可以隨手 format 的普通字串。

### D2、D3：拓樸規則

- **D2 確認。** [`appstate.rs:752–754`](../../../src/appstate.rs#L752) 在 `N_MCP_URL` 未設時直接 `continue`，token 要到 772 行才讀。同一個函式的 756–758 行對「URL 設了但空白」是報錯。兩條規則對同一種半成品設定給出相反的答案。
- **D3 確認。** [`appstate.rs:794–798`](../../../src/appstate.rs#L794) 的條件是 `specs.is_empty()`，訊息卻點名 `DATACENTER_MCP_URL`。只設 `STARCHARGER_ENG_MCP_URL` 可以通過這一關。測試 [`no_url_at_all_names_the_one_key_every_deployment_needs`](../../../src/appstate.rs#L908) 的名稱、`.env.example` 的 `Required` 註解、`mcp-client.md` 第 21 行都重複了同一個不成立的說法。
- 補充：用出貨 config 的話，只設工程那台仍然開不了機，但是死在後面的 grant 驗證（datacenter 的工具沒被廣告），訊息會說成 grant 寫錯。所以「datacenter 必要」目前是靠 config 間接成立，不是靠這裡的檢查。

### D4：conventions 標題比 grant 寬

**機制確認。** [`fan_out_peers`](../../../src/mcp_client.rs#L212) 在 255–259 行用「這台廣告的全部工具名」當 scope，[`scope_instructions`](../../../src/mcp_client.rs#L520) 把它渲染成 `## These conventions apply only to: …`，開機時就定型成一個 `String`。[`compose_fetcher_instruction`](../../../src/agent/wiring.rs#L690) 先寫「For this turn you may call only these granted data tools: …」，緊接著用 `compose_with_mcp` 把那個定型字串接在後面。

**描述不準的三處。**

1. 不是「每個 stage prompt」。`compose_with_mcp` 只有一個呼叫點（[`wiring.rs:721`](../../../src/agent/wiring.rs#L721)），所以受影響的是五條 pipeline 的 **fetcher** stage，加上 legacy 的整體 system prompt（[`appstate.rs:571`](../../../src/appstate.rs#L571)、[`runner.rs:315`](../../../src/runtime/eval/runner.rs#L315)）。analyst 與 charter 不受影響。而且只有連了兩台以上才會出現標題；單台是原文照搬。
2. 「修法要多拉一條 grant 的管線」不成立。`compose_fetcher_instruction` 的參數裡已經有 `grant` 與 `discovered`，701 行就算出了 `granted`。缺的不是 grant，是 instructions 在開機時已經被壓成字串、scope 寫死在裡面。真正要改的是把 `Arc<Option<String>>` 換成保留「哪台、哪段文字」的結構，到組 prompt 時才依本輪工具渲染。
3. 後果不只是混淆。模型若照標題去叫一支不在 tool array 裡的工具，[`payload.rs:568`](../../../src/agent/payload.rs#L568) 會回 `AgentError::UnknownTool`，那是**致命錯誤**（整個 stage 失敗），不是可重試的 `Rejected`。另外標題會把使用者無權使用的工具名攤在 prompt 裡。

### D5、D6、D8、D9：測試全綠的四個變異

四條都實際套用變異後跑過，結果全部 exit 0、366 passed（附錄 B）。

- **D5。** [`servers_without_granted_tools`](../../../src/mcp_client.rs#L352) 的述詞現在的方向是對的。把 363 行的 `!` 拿掉，測試全綠。原因有兩層：它唯一的呼叫端 [`appstate.rs:525`](../../../src/appstate.rs#L525) 只拿結果去寫 `tracing::warn!`；而所有會建 `AppState` 的測試都走 [`from_peer_for_tests`](../../../src/mcp_client.rs#L73)，route map 是空的，356 行直接 return。
  doc 的錯誤也確認：350 行說「沒有 route map 的 handle（單台）回空」，但正式開機一律走 `fan_out`，[`build_routes` 在 288 行無條件呼叫](../../../src/mcp_client.rs#L288)，單台也有 route map。所以那個提前返回實際上只對測試 fixture 與 `McpClient::handle()` 生效，正式的單台部署會走完整個 filter。
- **D6。** [`server_count()`](../../../src/mcp_client.rs#L339) 現在回 `self.peers.len()`，是對的。改成回 `1`，測試全綠。它的用途只有一個：[`appstate.rs:517`](../../../src/appstate.rs#L517) 的「多台時禁用 `"*"`」。
- **順帶驗到的一條。** 直接把 `appstate.rs:517` 那個條件換成 `if false`，測試也全綠。那段註解自己說明了為什麼它是安全性檢查：greeting pipeline 用的是沒被 authz 收窄的 insight fetcher grant，而 `GET /greeting` 不需要 Falcon header。這道檢查目前沒有任何迴歸保護。
- **D8。** 把 [`mcp_client.rs:228–235`](../../../src/mcp_client.rs#L228) 的 timeout 包裝與常數一起拿掉，測試全綠。stub server 的 `list_tools` 永遠立刻回應。
- **D9。** 把 [`list_openrouter_tools`](../../../src/mcp_client.rs#L327) 的多台 bail 換成「取第一台」，測試全綠。

另一個方向的變異也跑了：把 [`route()` 開頭的單台捷徑](../../../src/mcp_client.rs#L383)拿掉，366 個測試只有 3 個失敗（一個專門測捷徑的，兩個 handler 測試）。這個數字的意思是：整個 router 層只有兩個測試真的透過 handle 打了一次工具呼叫，而且兩個都靠捷徑。

### D10：內建 sink 遮蔽

確認。[`build_tool`](../../../src/agent/wiring.rs#L878) 在 884 行先查 `code_tool(name)`，命中就直接回內建工具；[`validate_grant`](../../../src/agent/wiring.rs#L822) 在 830 行同樣先認內建。所以 server 若廣告一支叫 `emit_chart` 的工具，它永遠不會被路由到，也沒有任何訊息。

延伸：[`expand_grant`](../../../src/agent/wiring.rs#L861) 把 `"*"` 展開成全部廣告名之後才交給 `build_tool`。所以單台加 `"*"` 的設定下，server 只要廣告一個 `emit_chart`，fetcher 就會拿到**內建的** chart sink。等於上游可以靠取名字改變某個 stage 持有的能力。

### N3、N4、N7

- **N3。** `# MCP server conventions` 出現在 [`appstate.rs:571`](../../../src/appstate.rs#L571)、[`runner.rs:315`](../../../src/runtime/eval/runner.rs#L315)、[`wiring.rs:662`](../../../src/agent/wiring.rs#L662)。三處各自改掉都跑過，全部全綠；repo 裡沒有任何測試引用這個字串。所以「改掉其中兩個照樣綠」說得太保守，三個都改也一樣。
- **N4。** [`same_endpoint`](../../../src/appstate.rs#L705) 只 trim 並去掉結尾斜線，大小寫敏感，確認。但後果不是「靜悄悄連兩次」：兩個名字指到同一台，兩邊廣告的工具完全相同，`build_routes` 會在開機時以「工具被兩台廣告」中止。它自己的 doc comment（731–733 行）就在講這個。所以實際後果是開機失敗加上一個離原因很遠的訊息。另外主機名大小寫不敏感、路徑大小寫敏感，直接整串轉小寫是錯的修法。
- **N7。** `config/config.spike.toml` 未版控、不在 `.gitignore`、沒有任何程式或文件引用，確認。但它不是純垃圾，見 X3 與附錄 C。同樣未版控的 `examples/probe_mcp.rs` 有完整的用途說明，看起來是要留的，需要人確認是否一起 commit。

## 3. 清單之外的發現

| ID | 發現 | 位置 |
|---|---|---|
| X1 | 開機連線序列有兩份手抄副本，連逾時常數與收尾函式都各有一份，註解寫著「matching the serving binary」 | [`main.rs:131–174`](../../../src/main.rs#L131)、[`runner.rs:205–234`](../../../src/runtime/eval/runner.rs#L205)、[`runner.rs:327`](../../../src/runtime/eval/runner.rs#L327) |
| X2 | **執行期的工具呼叫沒有任何逾時。** `tools/list` 有 30 秒上限，但 `call_tool` 沒有，`mcp_client.rs:225` 的註解自己寫了 rmcp 0.17 不替 request 設逾時；`src` 內也找不到涵蓋整輪的時限。上游掛住，該輪就掛到 HTTP client 自己斷線 | [`mcp_client.rs:428`](../../../src/mcp_client.rs#L428) |
| X3 | 出貨 config 沒有任何 grant 指向工程工具；第二台目前無人可用 | [`config/config.toml`](../../../config/config.toml) |
| X4 | D1 的第三類出口（HTTP 回應與 audit） | 見 D1 |
| X5 | `"*"` 加上 server 廣告內建名，會把內建 sink 發給 fetcher。省略 grant 區段時 fetcher 的預設就是 `["*"]` | 見 D10；[`config.rs:548`](../../../src/config.rs#L548) |
| X6 | 連線是循序的，每台握手 30 秒加列工具 30 秒，沒有總時限。N 台最壞是 N×60 秒才失敗 | [`main.rs:134`](../../../src/main.rs#L134)、[`mcp_client.rs:224`](../../../src/mcp_client.rs#L224) |
| X7 | 傳送失敗後 transport 沒有死：連線被拒時，第二次呼叫拿到的是同樣的送出錯誤，不是 `TransportClosed`。所以上游**短暫斷線**後回來，不必重啟 agent。但上游**重啟**是另一回事，見 X8 | 附錄 A |
| X8 | **上游重啟後，現行 client 永久失效。** `datacenter-mcp` 用 `LocalSessionManager`（有 session）；重啟後舊 session 不存在，rmcp 0.17 client 不重新握手，之後每次呼叫都回 `Unexpected content type: None`。已用真實執行檔實測，`main` 上就有 | 附錄 D；`~/datacenter-mcp/src/main.rs:113` |
| X9 | `/ready` 只檢查 LLM 的 api key 與 base URL，不看 MCP。X8 發生時 `/ready` 照樣回 200 | [`handler.rs:84`](../../../src/server/handler.rs#L84) |
| X10 | legacy 路徑大半是死碼。`LlmAgentPort` 從未被建構；`AppState::generation_config` 連一個呼叫點都沒有（它是 N3 三處 header 之一）；`llm_connector::generate` 只剩 eval 的 live 模式在用 | `llm_connector/mod.rs:19`、[`appstate.rs:563`](../../../src/appstate.rs#L563)、[`runner.rs:257`](../../../src/runtime/eval/runner.rs#L257) |
| X11 | eval 的 response baseline 是空的（`"status": "pending"`、`cases: []`），CI 跑的三個 eval 檔案裡也沒有任何工具名。所以改工具名、換掉 legacy 迴圈，都沒有既有基線會被弄壞 | [`response-baseline.json`](../../../config/runtime/evals/response-baseline.json) |
| X12 | rmcp 釘在 0.17（2026-02-27），最新是 3.12.1（2026-12-02），中間隔三個 major。`Cargo.toml` 的註解說版本要跟 server 一樣「握手才會完全相符」，實測不成立：3.12.1 client 與 0.17 server 正常協商 | [`Cargo.toml`](../../../Cargo.toml)（第 7–8 行）；附錄 D |
| X13 | pipeline 本來就是**每個請求**現建的（handler 裡每個端點都呼叫 `build_*_pipeline(&state.tools, …)`）。所以「每輪取一份工具目錄快照」不需要改請求流程，只是把參數從定型的 `Vec` 換成快照 | [`handler.rs:525`](../../../src/server/handler.rs#L525)、`:540`、`:568`、`:640` |

## 4. 設計判斷

4.1、4.2、4.4 是對原本六點設計判斷的評估，v1 就有；4.3、4.5、4.6 在 v2 改了結論。

### 4.1 「根本錯誤是把 `anyhow::Error` 帶過信任邊界」：同意，補一句

同意方向。要補的是：anyhow 是載具，不是原因。原因是把一個**開放式的錯誤鏈**交給會把它渲染給不可信對象的 sink。從原始碼看，rmcp 的 `ServiceError` 即使不經 anyhow、只用 `{e}`，Display 裡也已經巢狀帶著 reqwest 的 URL。所以這條邊界不能定義成「不准傳 anyhow」，要定義成「跨過去的型別裡不能有來自上游或 transport 的自由字串」。

### 4.2 「sink 的輸出型別本身必須不可能攜帶祕密」：同意原則，不同意那個型別的長相

提案是 `ToolCallError { model_text, kind, ref_id, detail }`，`detail` 私有。兩個問題：

- **`detail` 私有擋不住。** 只要型別 `derive(Debug)`，`{e:?}` 就把它印出來。手寫 Debug 可以擋，但那又回到「靠某一行寫對」。
- **`model_text: String` 是洞。** 欄位型別是 `String`，建構的人填什麼都行，包括 `format!("{e:#}")`。

建議改成：錯誤值裡只有封閉的 `kind` 列舉和一個 `ref_id`。完整錯誤鏈在 `mcp_client` 模組內連同 `ref_id` 記進 log，然後**丟掉**。給模型的句子由 `kind` 加工具名用固定句型產生，不是存起來的欄位。這樣 `{:?}`、`{:#}`、任何未來的 formatter 都印不出不存在的東西。

**v2 把同一個做法推到第二道邊界。** v1 只處理 MCP 錯誤，對 repo 裡另外十一處把非 MCP 錯誤用 `{e:#}` 送出去的地方（`handler.rs` 537、552、580、653、1423、1556；`agent.rs` 303、312、333、464、504）只加棘輪擋新增。那是遷就：`AgentError::Capability(String)` 總共只有 17 個建構點（`engine.rs` 2、`llm.rs` 10、`payload.rs` 2、`tools.rs` 2、`handler.rs` 1），`AppError::BadGateway(String)` 4 個。這個數量可以一次改完，改完之後 CI 的棘輪就是「零例外」，不必維護一份允許清單。`agent.rs` 那五處會隨 legacy 迴圈一起刪掉（T4）。

### 4.3 四個「讓缺陷整類消失」的決定

| 提案 | 評估 |
|---|---|
| server 身分用名字，URL 只活在建 transport 的幾行 | **同意。** 補一個手段：URL 包成一個 Debug 會遮蔽的 newtype，要取出原字串只能呼叫一個具名方法，這樣「哪裡用到了 URL」可以 grep 出來 |
| 拓樸改宣告式 | **同意結論，前提描述要修正。** 現在並不是「從環境變數命名規則反推有幾台」：台數由程式裡的常數 [`KNOWN_MCP_SERVERS`](../../../src/appstate.rs#L719) 決定。env 決定的是「這些已知的 server 裡，這個部署有哪幾台」。真正的缺口是沒有任何地方陳述**意圖**，所以「沒設」無法跟「忘了設」區分。宣告式能解 D2、D3，是因為「有宣告就必須有 URL」這條規則取代了兩條互相矛盾的規則 |
| 工具名加 `server__tool` 前綴 | **v2 改為同意。** 見下 |
| 單一 per-turn `ResolvedToolset` | **同意。** 現況佐證：`expand_grant` 在同一輪被呼叫兩次（[`wiring.rs:701`](../../../src/agent/wiring.rs#L701) 給 prompt、[`:853`](../../../src/agent/wiring.rs#L853) 給 tool array），兩次的結果必須一致但沒有任何東西保證 |

**為什麼 v2 改成加前綴。** v1 反對的理由有四個，重新量過之後只有一個站得住：

| v1 的理由 | 重新檢查 |
|---|---|
| 影響約 40 個檔案 | **高估。** 那 40 個是全 repo 提到工具名的檔案，絕大多數是測試、註解與文件。`src` 的非測試程式碼裡寫死工具名的只有兩個檔案（`src/config.rs` 的 SS 預設 grant、`src/agent/tools.rs` 的 `ToolId`）。真正要跟著改的是 grant 設定、七個 prompt 檔（31 處）、`config/report_template/ss_report.html` 的標籤、以工具名當 key 的 artifact slot（[`wiring.rs:894`](../../../src/agent/wiring.rs#L894)） |
| eval 基線要重定 | **不成立。** response baseline 是空的，CI 的 eval 檔案裡沒有工具名（X11） |
| 沒有拿掉「開機取決於第三方命名」 | 成立，但那是 4.5、4.6 在處理的事，跟要不要前綴無關 |
| server 自己的 instructions 用原名互相指涉，加了前綴會對不上 | **成立，這是加前綴真正的代價。** 處理方式見 5.3，風險列在第 11 節 |

而前綴換來的東西，v1 的「宣告擁有權」方案給不了：

- **路由不需要任何表。** 名字裡的 server 段就是路由。v1 要在 config 維護一份「哪台擁有哪些工具」的清單，那是第二份要跟上游同步的資料。
- **跨 server 撞名不可能發生**，而不是「會被靜態檢查抓到」。`build_routes` 的撞名中止、`same_endpoint`、N4 整組不存在。
- **內建 sink 與 MCP 工具的命名空間天然不相交**：內建名不含 `__`，MCP 工具名一定含。D10、X5 無法表示。
- **新增一台 server 不會碰到既有的任何名字。** 這是多台設計最該有的性質。
- 模型、log、audit、SSE frame 裡的工具名都自帶來源，除錯時不必查表。

連帶決定：**不支援任何萬用字元**。出貨 config 的 grant 已經全部是逐一列名，註解還特別寫了「刻意用 EXPLICIT 清單，絕不用 `"*"`」；只有「整段省略時 fetcher 預設 `["*"]`」這條路還留著（[`config.rs:548`](../../../src/config.rs#L548)）。把它拿掉之後，「多台時禁用 `"*"`」那道沒有迴歸保護的安全性檢查就不需要存在，X5 也沒有入口。這是 Q1。

### 4.4 測試：「改了 arity 就要改 fixture 的預設 arity」：同意原則，不同意拿 N8 當例子

原則同意，而且有數字：拿掉單台捷徑只弄壞 3 個測試。「1」還留在三個地方：[`route()` 的捷徑](../../../src/mcp_client.rs#L383)、[`scope_instructions` 的 `server_count <= 1`](../../../src/mcp_client.rs#L528)、以及 `McpClient::handle()` / `from_peer_for_tests` 這兩個只會產生空 route map 的建構路徑。

但 N8 那六個整合測試（`agent_pipeline`、`llm_connector`、`fetcher_datacenter`、`report_pipeline_coverage`、`streaming_datacenter`、`ss_chat_pipeline`）每一個都是 `#[ignore]`，需要真的 datacenter MCP 與 OpenRouter key。CI 的 `cargo test` 不跑它們。把它們改成多台 handle 不會讓預設測試多覆蓋任何東西。

該改的是 [`src/test_support.rs:169`](../../../src/test_support.rs#L169)：所有在程序內建 `AppState` 的測試都從這裡拿 handle。把它的預設改成兩台，每個 router 層測試就自動走過多台路徑。v2 再加一條：**stub 要斷言它在線上收到的是不帶前綴的名字**，否則「忘了在送出前去掉前綴」這種錯沒有測試會抓到。

D7 同意維持不動。T5 把連線與收尾從 `main.rs` 抽到 library 之後，「部分失敗時要回收已開的 session」就能在 lib 裡測，D7 擔心的東西有一半會自然被蓋到。

### 4.5 開機時拿 grants 對照上游廣告的工具：v2 改成「靜態的歸靜態，上游的歸上游」

現在的訊息「grant names tool … which the MCP server did not advertise」把三種原因混在一起：grant 打錯字、上游改名、上游沒起來。加了前綴之後這三種可以拆開，而且拆法不需要 v1 那份擁有權清單：

| 情況 | 怎麼知道 | 怎麼處理 |
|---|---|---|
| grant 裡的名字沒有前綴、或前綴不是任何宣告過的 server、或用了 `"*"` | 只看 config，純函式 | **開機中止**，不需要網路 |
| 前綴對、server 連得上、但它沒廣告這支工具 | 列完工具才知道 | 這支工具標成不可用；需要它的請求回「資料來源不可用」；error 級 log 點名 server 與工具並附最接近的名字 |
| 前綴對、server 連不上 | 連線失敗 | 這台標成不可用，背景持續重試 |

第二、三列都不讓開機失敗，理由在 4.6。打錯字因此不會在部署當下被擋下來，這是代價；補償方式是 `/ready` 的嚴格模式（5.6），讓部署流程自己決定要不要把「有任何缺漏」當成失敗。這是 Q3。

### 4.6 開機逾時與部分失敗策略：v2 改成「config 錯才中止，上游的狀態一律不擋開機」

v1 同意「開機 fail-closed」，理由是降級做不對：沒有重連，降級開機之後那台會一直缺到下次重啟；也沒有「資料來源不可用」的概念，缺工具的請求會被當成授權不足（[`authz.rs:171–177`](../../../src/server/authz.rs#L171)、[`appstate.rs:458–460`](../../../src/appstate.rs#L458)）。

那兩個理由都是「現在沒有」，不是「不該有」。而且 fail-closed 有一個 v1 自己列出來但接受了的代價：單一實例部署下，工程那台在我們重啟的當下剛好掛著，整個 agent（含 datacenter 的功能）就起不來。再加上 X8：就算開機時到齊，上游之後重啟，現況也是永久失效。所以「上游不在」這件事本來就必須在執行期處理，開機只是它發生的其中一個時間點。

v2 把四件 v1 分開列為「不做」的事合成一個機制，因為它們是同一件事的不同觸發時機：

| 觸發 | 動作 |
|---|---|
| 開機 | 每台各自連線、列工具（並行，有總時限）。時限到了就帶著已經就緒的那幾台開始服務 |
| 某台連不上或列不出 | 標成不可用，退避重試 |
| 呼叫失敗且分類為連線類或 session 類 | 立刻觸發該台重新探測，不等下一個週期 |
| server 通知工具清單有變、或週期到了 | 重新列工具，換上新快照，比對差異並記 log |

對應地，授權結果從兩種變三種：允許、權限不足、**資料來源不可用**。第三種有自己的 stable code，不會再被說成權限問題。`/ready` 也開始回報每台的狀態（X9）。

需要補的三件事跟 v1 一樣：連線並行，讓最壞時間是 max 不是 sum（X6）；加總時限；執行期的 `call_tool` 加逾時（X2）。

升 rmcp 之後這個機制要自己寫的部分會少一塊：3.x 的 transport 在 session 失效時會自己重新握手並重送（實測過）。剩下要寫的是「一開始就連不上」的重試，以及工具清單的更新。

## 5. 目標設計

以下是形狀，不是最終簽名。

### 5.1 兩道錯誤邊界

第一道在 `src/mcp_client.rs`，擋「上游與 transport 的文字」進到 agent 其他部分：

```rust
pub struct ToolCallError { kind: ToolFailureKind, ref_id: ErrorRef }   // 欄位私有；沒有任何 String

pub enum ToolFailureKind { Unreachable, Timeout, SessionLost, Protocol { code: i32 }, NotRoutable }

impl ToolCallError {
    pub fn kind(&self) -> ToolFailureKind;
    pub fn is_retryable(&self) -> bool;
    pub fn model_text(&self, tool: &str) -> String;  // 由 kind + ref_id 套固定句型
}
// 刻意不做：impl Display、impl std::error::Error、From<anyhow::Error>、任何 pub 建構子
```

不實作 `std::error::Error` 是關鍵：它不能被 `?` 轉成 anyhow，也不能被 `{:#}` 走訪。舊寫法 `format!("… {e:#}")` 會直接編譯失敗。完整錯誤鏈只在這個模組內連同 `ref_id` 記一次 log，記之前把 URL 換成 server 名字，然後丟掉。

> **T1 實作後的實際形狀（2026-12-04，與上面的草圖不同之處）。** 依 Q10 的回答，`ToolCallError` 多一個 `upstream: Option<UpstreamMessage>`：只有上游回 JSON-RPC error 時才有，內容是清洗、截長過的 `message`，只能從 `model_text()` 出去，到不了 `AgentError`。所以「沒有任何 String」不再成立，改寫後的不變量在 `plan/journal.md` 的 Q10 deviation 與 [`mcp-client.md`](../../reference/modules/mcp-client.md) 的表格。`ToolFailureKind` 目前是 `Unreachable`、`Timeout`、`Protocol { code }`、`Unclassified`：`SessionLost` 在 rmcp 0.17 產生不了（拿不到 HTTP status），T2 才加；`NotRoutable` 屬於多台路由，T6 之後才有意義；`is_retryable()` 沒有呼叫者，先不放。另有 `summary() -> &'static str` 給對外與 audit 路徑用。log 裡的 URL 是整段換成 `[redacted-url]`，不是換成 server 名字（單台時還沒有 server 名字）。

第二道在 agent 對外的出口，擋「任何內部錯誤文字」進到 HTTP 回應與 audit：

```rust
pub struct ClientFault { code: StableCode, ref_id: ErrorRef }          // 一樣沒有 String

// 唯一的建構方式：記 log，然後只留下 code 與 ref_id
pub fn seal(code: StableCode, detail: &dyn std::fmt::Display) -> ClientFault;
```

- `AgentError::Capability(String)` → `AgentError::Capability(ClientFault)`
- `AgentEvent::Error { message: String }` → `AgentEvent::Error(ClientFault)`
- `AppError::BadGateway(String)` → `AppError::Upstream(ClientFault)`
- SSE error frame 的 `data` 與 OpenAI 錯誤物件的 `message`：由 `code` 對應的固定句子加上 `ref_id` 產生
- audit 的 `error_code`：就是 `code` 的字串，這也是這個欄位名字本來的意思

`ref_id` 在最內層產生一次、一路帶出去，所以使用者回報的編號可以直接對到 server log 裡那一筆完整錯誤。`StableCode` 對應 [`codes.rs`](../../../src/server/codes.rs) 既有的常數，另加一個 `upstream.source_unavailable`。

> **T3 實作後的實際形狀（2026-12-07，與上面的草圖不同之處）。** `ClientFault`、`StableCode`、`seal` 在 crate 根的 [`src/fault.rs`](../../../src/fault.rs)（`agent` 建構 fault，不能依賴 `server` 的 handler；唯一往 `server` 的邊是葉模組 `server::codes`）。`StableCode` 是 `codes.rs` 13 個常數的封閉 enum，用在 audit 的 `error_code`；`ClientFault` 與 `seal` 用的是更小的 `FaultCode`（`upstream.error`、`server.unavailable`、`server.internal`，第二輪加入），無損轉成 `StableCode`，其他 code 不能被 seal；`upstream.source_unavailable` **沒有加**（決定歸 T8，MCP 致命失敗維持 `upstream.error`）。除了 `seal` 還有第二個建構子 `ClientFault::from_tool_call(&ToolCallError)`：MCP 來源**沿用** `mcp_client` 已記 log 的 `mcp-` ref，不再記一次（`seal` 的 ref 是 `err-` 開頭，兩者一眼可分）。`AppError::BadGateway(String)` 換成 `AppError::Fault(ClientFault)`，不是 `Upstream`：status 由 code 決定（`upstream.error` 502、`server.unavailable` 503、`server.internal` 500），pipeline 建構失敗因此是 `500 server.internal`，不再是 502。`BadRequest`、`ServiceUnavailable` 留著，只放我們自己寫的文字；第二輪起它們與其他非 fault 的對外錯誤文字都是 `&'static str`（見 [`server.md`](../../reference/modules/server.md#對外錯誤邊界fault)）。`AgentError` 另有 `into_fault()`：`Mismatch` 封成 `server.internal`，`MissingArtifact`、`UnknownTool` 封成 `upstream.error`；`Orchestrator::run_emitting` 回 `Result<_, ClientFault>`，終端 `Error` 事件與回傳值是同一個 fault（同一個 ref）。`seal` 的 log 與 MCP 共用 `log_detail`（遮 URL、跳脫、限長）；LLM 錯誤記 `error_chain`（含 source）。另外兩件草圖沒寫到、實作時發現的：async-openai 自己會把 provider 回應本體原樣記 log（預設 filter 加 `async_openai=off`），以及 JSON extractor 的拒絕文字帶 serde 的型別名與 body 片段（改成每種拒絕一句固定文字）。

### 5.2 拓樸

```toml
[mcp.servers.datacenter]
url_env = "DATACENTER_MCP_URL"

[mcp.servers.eng]
url_env   = "STARCHARGER_ENG_MCP_URL"
token_env = "STARCHARGER_ENG_MCP_TOKEN"
```

- 表的 key 就是 server 名字，也是下游唯一認得的身分，同時是工具名的前綴。限制：小寫英數與單底線、不含 `__`、長度有上限。
- 祕密與 URL 仍然只走 env。規則只有一條：**宣告了就必須有 URL**。token 有設而沒有任何宣告用到它，報錯。
- 這改變了一件事，要講清楚：「這個部署有哪幾台」從 env 的事實變成 config 的事實。某個環境如果沒有工程那台，要換一份 config，不是少設一個 env。理由是同一份 config 裡的 grant 會寫到 `eng__…` 的工具名，server 表與 grant 表本來就該一起變（Q2）。

### 5.3 命名

- 模型看到的名字是 `{server}__{tool}`，送上線的是原名。現有的 [`McpTool`](../../../src/agent/tools.rs#L646) 已經把 `name` 與 `mcp_name` 分開，接縫是現成的。
- agent 內部（grant、prompt、artifact key、log、audit、SSE `tool_call` frame）一律用帶前綴的名字。原名只存在於送出請求的那一行。
- 切分規則：第一個 `__` 之前是 server。server 名不含 `__`，所以上游工具名裡就算有 `__` 也不會切錯。
- 加前綴後超過 function name 長度上限（64）或含不合法字元的工具：不收進目錄，記 log。現有最長的 `starcharger_get_engineering_dashboard` 是 37 個字元，配 `eng__` 是 42。這也是建議 server 名取短的原因。
- 內建工具（`emit_chart`、`emit_report`、`emit_ss_report`）名字不含 `__`，由一支單元測試釘住。
- conventions 區塊的標題要告訴模型對照關係，例如：「以下是 server `eng` 的使用慣例；它的工具在你這邊都帶 `eng__` 前綴，下文提到的是不帶前綴的原名」。**不改寫上游的文字本身**，改寫第三方文字太脆弱。

### 5.4 工具目錄、快照、supervisor

- `ServerName`、`Endpoint`（Debug 遮蔽，取原字串要呼叫具名方法）。
- `McpFleet`：library 內唯一的連線、重試、收尾實作，`main.rs` 與 eval 共用。每台 server 一個背景任務（supervisor），負責 4.6 表裡的四種觸發。
- `ToolCatalog`：**不可變的快照**。每台 server 一筆：`Ready { tools, conventions }` 或 `Unavailable { since }`。工具項目是 `Builtin(…)` 或 `Mcp { server, wire_name, schema }` 兩個不相交的變體。
- 快照透過 `tokio::sync::watch` 發布（tokio 內建，不加依賴）。每個請求在開頭取一次，之後 prompt、tool array、路由都用**同一份**。
- `StageToolset::resolve(&catalog, grant)`：一次產出 tool array、grant 那句話、conventions 區塊，以及「grant 要但目前拿不到」的清單。渲染 conventions 的函式只收 `&StageToolset`，所以它列不出不在本輪的工具。

### 5.5 授權的第三種結果

先算權限（只看 Falcon 權限與 config，跟上游狀態無關），再看可用性：

1. 意圖需要的工具不在使用者的有效 grant 裡 → `authz.insufficient`，跟現在一樣。
2. 在 grant 裡，但其中有工具目前不可用 → `upstream.source_unavailable`（HTTP 503）。
3. 都在 → 允許。

順序不能反：先看可用性的話，會對沒有權限的人透露「那個資料來源現在掛了」。

### 5.6 `/ready`

- 200 的條件：LLM 設定齊全，且**至少一台** server 就緒。本體列出每台的狀態與缺漏的工具，只用 server 名字。
- 加一個嚴格模式（例如查詢參數）：有任何一台不可用、或任何一支被 grant 的工具缺漏，就回 503。給部署流程與 smoke check 用。
- 預設不用嚴格模式，是因為單一實例時「工程那台掛了就把整個 agent 踢出流量」正是要避免的事（Q3）。

## 6. 架構圖與前後對照

### 6.1 現況（工作區，含未 commit 改動）

```mermaid
flowchart TB
  subgraph BOOT["開機（main.rs 與 eval runner 各抄一份）"]
    ENV["env：KNOWN_MCP_SERVERS × *_MCP_URL / *_MCP_TOKEN"] --> RES["resolve_mcp_servers<br/>URL 沒設就跳過（D2）"]
    RES --> CONN["循序連線<br/>每台 握手 30s + 列工具 30s（X6）"]
    CONN --> FAN["McpHandle::fan_out<br/>build_routes：工具名 → 第幾台<br/>scope_instructions：conventions 壓成一個 String"]
    FAN --> ABORT{"任何一台失敗<br/>或工具撞名？"}
    ABORT -- 是 --> DEAD["開機中止"]
  end
  ABORT -- 否 --> STATE["AppState（開機後不再變）<br/>tools: Vec（全部工具）<br/>instructions: String（全部工具的標題，D4）<br/>mcp: McpHandle（peers + routes + URL 當 label）"]

  subgraph REQ["每個請求"]
    H["handler"] --> AUTHZ["authz：需要的工具 ⊆ grant？<br/>否 → authz.insufficient"]
    AUTHZ --> BUILD["build_*_pipeline(&state.tools, instructions)<br/>expand_grant 算兩次：prompt 一次、tool array 一次"]
    BUILD --> ENGINE["agent engine<br/>fetcher → analyst → charter → finalizer"]
    ENGINE --> TOOL["McpTool::call"]
    TOOL --> ROUTE["McpHandle::route（單台走捷徑）"]
    ROUTE --> RMCP["rmcp 0.17 peer<br/>無呼叫逾時（X2）<br/>session 失效不重連（X8）"]
  end
  STATE --> H
  RMCP --> UP1[("datacenter-mcp<br/>有 session")]
  RMCP --> UP2[("工程 MCP<br/>需 bearer token")]

  RMCP -. "anyhow 錯誤鏈（含 URL）" .-> TOOL
  TOOL -. "第 1 次失敗：Rejected { reason: {e:#} }" .-> MODEL["OpenRouter / 模型"]
  TOOL -. "第 2 次失敗：AgentError::Capability(String)" .-> OUT["SSE error frame<br/>OpenAI 錯誤物件"]
  OUT -. "同一個字串" .-> AUDIT["audit error_code"]

  subgraph LEGACY["legacy 迴圈（只剩 eval live 在用）"]
    GEN["llm_connector::generate"] -. "ERROR: tool call failed: {e:#}" .-> MODEL
  end
  READY["/ready：只看 LLM 設定（X9）"]
```

### 6.2 目標

```mermaid
flowchart TB
  subgraph BOOT["開機（lib 內唯一一份，main 與 eval 共用）"]
    CFG["config：[mcp.servers.name]<br/>url_env / token_env"] --> STATIC{"靜態檢查（純函式）<br/>宣告了就要有 URL<br/>grant 的前綴都是宣告過的 server<br/>沒有萬用字元"}
    STATIC -- 不過 --> DEAD["開機中止（只有 config 錯會走到這）"]
    STATIC -- 過 --> FLEET["McpFleet：每台一個 supervisor<br/>並行連線，有總時限"]
  end

  subgraph SUP["supervisor（每台一個背景任務）"]
    PROBE["連線 / 列工具"] --> PUB["發布新的 ToolCatalog 快照"]
    PUB --> WAIT["等：週期、list_changed 通知、呼叫失敗的 nudge"]
    WAIT --> PROBE
  end
  FLEET --> PROBE
  PUB --> WATCH[("watch：最新的 ToolCatalog<br/>每台 Ready { tools, conventions } 或 Unavailable")]

  subgraph REQ["每個請求"]
    H["handler：開頭取一份快照"] --> AUTHZ{"authz（三種結果）"}
    AUTHZ -- 權限不足 --> E403["authz.insufficient"]
    AUTHZ -- 來源不可用 --> E503["upstream.source_unavailable"]
    AUTHZ -- 允許 --> TS["StageToolset::resolve(快照, grant)<br/>一次產出：tool array + grant 句 + conventions"]
    TS --> ENGINE["agent engine<br/>fetcher → analyst → charter → finalizer"]
    ENGINE --> TOOL["McpTool::call<br/>名字 server__tool → 切前綴 → 原名"]
    TOOL --> CALL["McpFleet::call(server, 原名)<br/>有呼叫逾時"]
    CALL --> RMCP["rmcp 3.x peer<br/>session 失效自動重新握手"]
  end
  WATCH --> H
  RMCP --> UP1[("datacenter-mcp")]
  RMCP --> UP2[("工程 MCP")]

  RMCP -. "原始錯誤" .-> SEAL1["邊界一（mcp_client 內）<br/>分類 → 去敏記 log（帶 ref_id）→ 丟掉"]
  SEAL1 -. "ToolCallError { kind, ref_id }（無字串）" .-> TOOL
  SEAL1 -. "連線類 / session 類失敗" .-> WAIT
  TOOL -. "固定句型 + ref_id" .-> MODEL["OpenRouter / 模型"]
  ENGINE -. "任何內部錯誤" .-> SEAL2["邊界二：seal()<br/>記 log → ClientFault { code, ref_id }（無字串）"]
  SEAL2 -. "stable code + 固定句子 + ref_id" .-> OUT["SSE error frame / OpenAI 錯誤物件"]
  SEAL2 -. "stable code" .-> AUDIT["audit error_code"]
  WATCH --> READY["/ready：LLM 設定 + 每台狀態 + 缺漏工具"]
```

### 6.3 逐項對照

| 面向 | 現況 | 目標 |
|---|---|---|
| server 的身分 | URL 字串（當 label 存在 handle 裡） | 名字；URL 只在建 transport 的地方，且 Debug 遮蔽 |
| 有哪幾台 | 程式常數 × env 有沒有設 | config 宣告；env 只給 URL 與 token |
| 開機失敗的條件 | 任何一台連不上、工具撞名、grant 對不到廣告的工具 | 只有 config 本身有錯 |
| 連線 | 循序，N×60 秒 | 並行，有總時限 |
| 開機序列的實作 | 兩份（`main.rs`、eval runner） | 一份（lib） |
| 模型看到的工具名 | 上游原名 | `server__tool` |
| 路由 | `HashMap<工具名, 第幾台>`，單台另有捷徑 | 切前綴；沒有表，沒有單台特例 |
| 跨 server 撞名 | 開機中止，訊息帶 URL | 不可能發生 |
| 上游取了內建工具的名字 | 靜靜被內建遮蔽；配 `"*"` 會把內建 sink 發給 fetcher | 不可能發生（命名空間不相交、沒有萬用字元） |
| 工具清單 | 開機時定型，之後不變 | 快照，可更新；每個請求用同一份 |
| conventions 標題 | 開機時壓成字串，列出該台全部工具 | 每輪依本輪工具集渲染，只列在場的 |
| header 字串 | 三處手抄（其中一處是死碼） | 一個渲染函式 |
| 工具呼叫逾時 | 沒有 | 有 |
| 上游重啟 | 永久失效，要重啟 agent | 自動恢復 |
| 上游一開始就不在 | 開機中止 | 降級開機，背景重試 |
| 上游不在時的請求 | 工具連續失敗兩次 → 502，本體帶內部錯誤鏈 | 503 `upstream.source_unavailable`，本體只有 code 與 ref_id |
| 給模型的工具錯誤 | `{e:#}`（URL、Rust 型別路徑） | 固定句型 + ref_id |
| 給 client 的錯誤 | 自由字串 | stable code + 固定句子 + ref_id |
| audit 的 `error_code` | 錯誤訊息全文 | stable code |
| `/ready` | 只看 LLM 設定 | 加上每台 MCP 的狀態 |
| legacy 迴圈 | 存在，eval live 在用，是洩漏出口之一 | 刪除；eval 跑正式 pipeline |
| 測試 fixture | 預設單台、空路由表 | 預設兩台；stub 檢查線上收到的名字 |
| rmcp / 協定 | 0.17 / 協商到 `2025-06-18` | 3.12 / 現在仍是 `2025-06-18`，上游升級後自動用 `2026-07-28` |

## 7. 工作序列

相依關係：

```text
T0 ─┬─ T1 ── T2 ─────────────── T5 ── T6 ── T7 ── T8 ── T9
    ├─ T1 ── T3 ──────────────────────────────────┘（T8 的新 code 走 T3 的型別）
    └─ T4 ───────────────────────────── ┘（T7 之前完成，prompt 渲染才只剩一個使用端）
```

T1、T2、T3、T4 都跟「多台」無關，可以各自先進 `main`。T5 到 T8 才是多台本身。

| 步驟 | 內容 | 處理 | 改變哪些簽名 | 大小 |
|---|---|---|---|---|
| T0 | 基線：spike 留底、從 `main` 開分支 | N7 | 無 | 小 |
| T1 | MCP 錯誤邊界與呼叫逾時 | D1（模型出口）、X2 | `call_tool_text` 的錯誤型別 | 小 |
| T2 | rmcp 0.17 → 3.12（只升 client） | X8、X12 | 無（對外簽名不變） | 小 |
| T3 | 對外錯誤邊界全面化 | D1（HTTP 與 audit 出口）、X4、FR-009 | `AgentError::Capability`、`AgentEvent::Error`、`AppError::BadGateway` | 中 |
| T4 | 刪 legacy 迴圈，eval live 改跑正式 pipeline | X10、N3 的兩處 | 刪除 `llm_connector::generate` / `agent_stream`、`LlmAgentPort`、`generation_config` | 中 |
| T5 | 宣告式拓樸與 `McpFleet` | D2、D3、D8、X1、X6 | 開機介面；`McpClient::connect_*` | 中 |
| T6 | `ToolCatalog`、前綴命名、fixture | D5、D6、D9、D10、N4、N8、X5 | `AppState.tools`、五個 `build_*_pipeline`、`McpHandle` 的呼叫介面 | 大 |
| T7 | `StageToolset` 與單一渲染 | D4、N3 | 只動 `wiring.rs` 內部 | 小 |
| T8 | catalog refresh、授權第三種結果、`/ready` | X8 的剩餘部分、X9 | authz 的回傳型別、`/ready` 的回應 | 大 |
| T9 | 文件與棘輪 | 無 | 無 | 小 |

「大小」是相對值，沒有估工時。

### T0：基線

- 由人或原 session 把目前工作區 commit 在 `spike/mcp-bearer-auth` 上，**只當參考，不合併**（Q8）。這是別的 session 的工作成果，本規劃沒有動它。
- 附錄 C 的內容確認已保存。`config/config.spike.toml` 不進新分支。注意它現在未版控但會被 `Dockerfile` 的 `COPY config ./config` 打包進 image。
- 從 `main` 開新分支。從 spike 沿用的東西照搬或小改：bearer token 的處理規則、握手與列工具的逾時、收尾時回收 session、stub 的 instructions 支援、`examples/probe_mcp.rs`。
- 驗證：新分支 `cargo test` 全綠。

### T1：MCP 錯誤邊界與呼叫逾時

- `call_tool_text` 回 `Result<String, ToolCallError>`（5.1 的第一道）。分類只在 `mcp_client` 內做，因為只有它看得到 rmcp 的錯誤型別。
- 同一個函式加上呼叫逾時（數值見 Q6）。
- 改使用端：[`tools.rs:762`](../../../src/agent/tools.rs#L762) 的 `Rejected` 改用 `model_text()`；[`tools.rs:751`](../../../src/agent/tools.rs#L751) 的 `Capability` 先用固定字串，T3 再換型別；`agent.rs:491` 同樣改掉（T4 會把整個檔案刪掉，但 T1 要能獨立進 `main`，不能留著它漏）。
- spike 裡三處不實的不變量敘述（[`mcp_client.rs:387–391`](../../../src/mcp_client.rs#L387) 的註解、`:799–801` 的測試註解、`mcp-client.md` 第 15 行）不要搬過來。文件只寫真的那一條，並指向下面的測試。

**為什麼排第一。** 它現在就在 `main` 上漏；它不需要等任何開放問題；後面每一步都會動到呼叫路徑，先把型別立起來，之後就不可能把洩漏寫回去。

**驗證，由強到弱：**

1. **無法表示（編譯期）。** `compile_fail` doctest：`anyhow::Error::from(err)` 不能編譯；`format!("{}", err)` 不能編譯；在模組外建構 `ToolCallError` 不能編譯。每一支都配一支**能編譯的對照組**（同一段程式拿掉那一行），因為 `compile_fail` 對任何編譯錯誤都會過，包括打錯字。
2. **簽名檢查。** `McpHandle` 的公開方法簽名裡不出現 `anyhow`。（T1 實作只套用到 `call_tool_text`；`list_openrouter_tools` 留到 T6 由工具目錄取代時處理，見 `plan/journal.md` 2026-12-04 的 deviation。）
3. **汙點測試（後盾，不是證明）。** 用真的 HTTP transport 連本機假 server，URL 路徑與 token 都放隨機識別字串。走過連線被拒、HTTP 500、401、掛住到逾時、壞 JSON、session 失效。收集**每一個**對外產物：tool message、SSE frame、OpenAI 錯誤物件、audit 紀錄。斷言裡面沒有識別字串，也沒有 `reqwest`、`rmcp::`、`http`。附錄 A、D 的小程式可以直接改成這支測試。
4. DoD 明寫：只有第 3 項不算完成。上一輪的錯就是「測了一條路徑」。

### T2：rmcp 升版（只升 client）

內容與理由在第 8 節。這裡只列步驟。

- `Cargo.toml` 兩處 rmcp 改成 3.12；改掉那段「版本要跟 server 一樣」的註解。
- 修編譯錯誤：`mcp_client.rs` 4 處（`server_info` 變成 `Option`、`CallToolRequestParams` 改用建構函式、沒有 `task` 欄位）；`test_support.rs` 5 處（stub server 的型別）；4 個 deprecation 警告也要清，CI 的 clippy 是 `-D warnings`。
- 連線改用 `ClientLifecycleMode::Auto`（先試新協定，不行就退回握手）。`reinit_on_expired_session` 預設已經是開的，不要關。
- T1 的分類補上 3.x 才有的 `SessionExpired`、`SessionRecoveryTimeout` → `SessionLost`。

**驗證：**

- 既有測試全綠。
- 把附錄 D 的探針收成一支測試：stub HTTP server 在 client 連上後丟掉 session（回 404），斷言下一次呼叫成功，而且 server 看到第二次握手。對應的變異（把 `reinit_on_expired_session` 關掉）必須讓它失敗。
- 人工：用 `examples/probe_mcp.rs` 對真的工程那台（HTTPS + bearer）跑一次。這是唯一能確認 TLS 與那台 Python server 相容的方式，自動測試做不到。

### T3：對外錯誤邊界全面化

- 引入 `ClientFault` 與 `seal()`（5.1 的第二道）。
- 17 個 `AgentError::Capability(String)` 建構點、4 個 `AppError::BadGateway(String)`、`handler.rs:1423` 與 `:1556` 兩處，逐一決定 stable code 並改用 `seal()`。
- `AgentEvent::Error`、`StreamFrame::Error`、OpenAI 錯誤物件、audit 的 `error_code` 改從 `ClientFault` 產生。
- falcon-client 的 error 事件型別已經是 `{ data: string; code?: string }`，所以這是相容的變更：`data` 從內部錯誤全文變成固定句子加編號，`code` 開始穩定出現。仍然要通知 falcon-client（Q9）。

**驗證：**

- 編譯期：`ClientFault` 沒有 `String` 欄位、沒有 `From<String>`、沒有 `From<anyhow::Error>`，同樣用成對的 doctest 釘住。
- T1 的汙點測試擴大：除了 MCP 失敗，再加「LLM 回錯誤」與「pipeline 建構失敗」兩種來源，同一組對外產物、同一組斷言。
- 每個 stable code 至少有一支 handler 測試斷言 HTTP 狀態與 `code`。
- audit 測試：`error_code` 的值屬於 `codes.rs` 的常數集合。

### T4：刪 legacy 迴圈，eval live 改跑正式 pipeline

- 刪除：`runtime/turn.rs` 的 `LlmAgentPort`（從未建構）、`AppState::generation_config`（零呼叫點）、`llm_connector::agent_stream` 與 `generate`、`runner.rs` 的 `live_eval_system_prompt`。`llm_connector` 裡正式路徑還在用的部分（LLM client）留著。
- eval 的 `run_response_live` 改成建正式的 pipeline 來跑。它需要一個合成的身分與權限集合，因為正式 pipeline 會依 Falcon 權限收窄工具。
- 這跟 work item `eval-evaluator-registry-fix` 有交集，那邊的範圍寫明不含 `ResponseBaselineEvaluator` 的遷移。兩邊要先講好誰做（Q5）。

**為什麼要做。** eval live 現在量的是一條正式環境不會走的路，量出來的東西不代表正式行為；而那條路是 D1 的出口之一，也是 N3 三處 header 裡的兩處。response baseline 目前是空的（X11），所以現在換沒有任何既有基線會壞，等基線錄了才換就要重錄。

**驗證：**

- `grep` 確認 `LlmAgentPort`、`generation_config`、`agent_stream` 為零。
- CI 既有的 `eval --pipeline-only` 與 `eval --response --replay` 照過（這兩個模式不經過被刪的程式）。
- live 模式人工跑一次，確認走的是正式 pipeline（從 log 的 stage 名稱可以看出來）。

### T5：宣告式拓樸與 `McpFleet`

- `AppConfig` 新增 `[mcp.servers.*]`；解析函式收一個 env lookup 閉包，純函式可測。
- `McpFleet::start`：每台一個 supervisor；並行做第一次連線與列工具；等到全部就緒或總時限到。這一步的 supervisor 只做「第一次連線」，重試與更新在 T8 加進同一個迴圈。
- `main.rs` 與 eval runner 都改用它。兩份連線迴圈、兩個逾時常數、兩個收尾函式各剩一份。
- 這一步先維持「任何一台沒就緒就中止開機」，因為降級需要的東西（快照、第三種授權結果）要到 T6、T8 才有。T8 才把它放寬。

**驗證：**

- D2、D3：純函式測試。「token 有設、沒有宣告用到它」報錯；「宣告了、URL 沒設」報錯；錯誤訊息不點名任何特定 server。
- D8：stub 的 `list_tools` 永不回應，配 `tokio::time::pause()`，斷言時限到時回錯誤。對應的變異（拿掉 timeout）必須失敗。
- 部分失敗：兩台，第二台握手失敗，斷言第一台的 session 被回收。
- X6：兩台都掛住時，總耗時（虛擬時間）是單台時限，不是兩倍。

### T6：`ToolCatalog`、前綴命名、fixture

- 建目錄：每台列回來的工具加上前綴收進快照；不合法的名字跳過並記 log。
- 靜態檢查（純函式，開機第一步）：grant 裡每個非內建的名字都有前綴，且前綴是宣告過的 server；沒有萬用字元；server 名合法。
- `McpTool` 用帶前綴的名字當 `name`、原名當 `mcp_name`。artifact key 跟著用帶前綴的名字。
- 刪除：`build_routes`、`route()` 與單台捷徑、`same_endpoint`、`server_count`、`servers_without_granted_tools`、`list_openrouter_tools`、`McpClient::handle()`、`from_peer_for_tests`、`expand_grant` 的萬用字元分支、「多台禁用 `"*"`」的檢查。
- `AppState.tools` 換成快照的 `watch` 接收端；五個 `build_*_pipeline` 的 `discovered` 與 `mcp_instructions` 兩個參數換成一個 `&ToolCatalog`。**這五個簽名只在這一步改一次。**
- 名稱替換：`config/config.toml` 的 grant、[`config.rs`](../../../src/config.rs) 的 SS 預設 grant、[`tools.rs`](../../../src/agent/tools.rs) 的 `ToolId`、七個 prompt 檔、SS 報表模板的標籤。
- `test_support` 的預設 stub 改成兩台，並斷言線上收到的工具名不帶前綴。
- 六個 live 測試與兩個 example 做機械式遷移（N8）。

**為什麼這一步最大，而且不拆。** 目錄、命名、fixture 三件事互相卡住：fixture 要為新的建構方式重寫，名字一換所有斷言工具名的測試都要動，分開做等於每個測試改兩三遍。

**驗證：**

- D5、D6、D9：對應的函式不存在了，`grep` 為零。
- D10：stub server 廣告一支叫 `emit_chart` 的工具，斷言目錄裡它叫 `<server>__emit_chart`，而且任何 stage 拿到的 `emit_chart` 都是內建那支。
- 撞名：兩台廣告同名工具，斷言兩支都在、各自路由到自己那台。
- 靜態檢查每一條各有純函式測試，各有對應的變異。
- 線上名稱：stub 收到帶前綴的名字就讓測試失敗。
- arity：會打工具呼叫的 router 層測試，現在全部跨兩台。
- prompt 改名沒有自動測試能證明模型行為不變。`eval --pipeline-only` 要過；人工用 live 模式比對改名前後各 pipeline 的工具呼叫序列（Q7）。

### T7：`StageToolset` 與單一渲染

- `StageToolset::resolve(catalog, grant)` 取代兩次獨立的 `expand_grant`。
- conventions 區塊只包含本輪有工具在場的 server，標題用 5.3 的對照說明，只列本輪在場的工具。
- header 字串只剩一個定義（T4 之後使用端也只剩 `wiring.rs` 一個）。
- 不留單台特例：單台部署一樣有歸屬標題。

**驗證：**

- 性質測試：對任意的 grant 子集，conventions 標題裡出現的每一個工具名，都在同一個 toolset 的 tool array 裡。這是 D4 的「構造不出來」。
- 某台在本輪沒有任何工具時，它的 conventions 不出現。
- header 的 snapshot 測試一份。N3 的變異會被它抓到。

### T8：catalog refresh、授權第三種結果、`/ready`

- supervisor 補上 4.6 表裡其餘三種觸發：失敗後退避重試、呼叫失敗的 nudge（多個同時失敗只觸發一次探測）、`list_changed` 通知與週期更新。每次成功都發布新快照並記錄與上一份的差異。
- 開機放寬：總時限到了就開始服務，沒就緒的標成不可用。config 靜態錯誤仍然中止。
- 授權改成三種結果（5.5）；新增 `upstream.source_unavailable`。
- `/ready` 加上每台狀態與嚴格模式（5.6）。
- 收尾順序：先停 supervisor，再回收 session（各有時限）。

**驗證：**

- 降級開機：兩台，一台不回應。斷言時限到後開始服務；只需要另一台的 pipeline 正常；需要那台的請求回 503 與 `upstream.source_unavailable`，**不是** `authz.insufficient`。
- 恢復：那台後來可用，斷言下一個請求成功，不需要重啟。
- 權限優先：沒有權限的使用者在來源不可用時拿到的仍是 `authz.insufficient`。
- 工具消失：更新後某支被 grant 的工具不見了，斷言需要它的請求回 503、log 點名 server 與工具。
- 一致性：請求進行中發布新快照，斷言該請求的 tool array 與路由仍來自同一份舊快照。
- nudge 合併：十個並行呼叫同時失敗，斷言只觸發一次探測。
- 時間相關的測試用記憶體內的 stub 加 `tokio::time::pause()`；經過真 socket 的測試不要暫停時間，用很短的真實時限。

### T9：文件與棘輪

- 同步 [`mcp-client.md`](../../reference/modules/mcp-client.md)、`.env.example`、[`system-context.md`](../../../.agent/knowledge/system-context.md)、`config.toml` 的註解、端點文件裡的錯誤格式。
- 文件裡每一條不變量都指向強制它的測試或型別。沒有強制手段的不寫成不變量。
- CI 棘輪：`src/server`、`src/agent`、`src/mcp_client.rs` 的非測試程式碼裡，`{e:#}`、`{:#}`、`{e:?}` 只准出現在 `tracing::` 巨集與 `seal()` 內，**允許清單是空的**。這只是後盾；真正擋住的是型別。
- 把附錄 B 的 mutation 清單重跑一次，寫進這個 work item 的驗證紀錄。

## 8. MCP 協定與 rmcp 升版

**問題：協定該升版了，要不要一起做？**

**建議：client 端一起做，排在 T2；server 端不在這個 repo，另案。**

### 8.1 現在落後多少

| | 本 repo | 最新 |
|---|---|---|
| rmcp | 0.17.0（2026-02-27） | 3.12.1（2026-12-02） |
| rmcp 認得的最新協定 | `2025-06-18` | `2026-07-28` |
| 實際協商到的協定 | `2025-06-18` | 取決於上游 |

上游 `datacenter-mcp` 也是 rmcp 0.17，所以就算 client 升了，現在協商到的還是 `2025-06-18`。

### 8.2 `2026-07-28` 這版協定跟我們有關的變更

| 變更 | 對這個專案的意義 |
|---|---|
| 拿掉協定層的 session 與 `Mcp-Session-Id` | X8 那一類問題在協定層不存在。兩端都升上去之後，上游重啟對 client 完全透明 |
| 拿掉 `initialize` 握手，每個請求自帶協定版本與 client 資訊；新增 `server/discover` | 連線不再有「握手成功過」這個狀態要維護 |
| `tools/list` 的結果必須帶 `ttlMs` 與 `cacheScope` | T8 的週期更新可以直接用上游給的 TTL，不必自己猜間隔 |
| 清單變更通知改走 `subscriptions/listen` | T8 的 `list_changed` 觸發在新協定下走這條 |
| `tools/list` 應以固定順序回傳 | 對 prompt cache 有利；我們自己組 tool array 時也該固定順序 |
| 所有結果帶 `resultType`；新增「需要更多輸入」的多輪往返結果 | client 要能認得並拒絕它（我們不提供互動輸入），歸到 `Protocol` |
| 拿掉 SSE 續傳；斷掉的串流上進行中的請求就是丟了 | 要靠我們自己的重試。現有工具都是唯讀查詢，重送是安全的 |

### 8.3 實測結果

三個實驗，細節在附錄 D、E：

1. **rmcp 3.12.1 client 對現行 0.17 `datacenter-mcp`：可以直接用。** 握手模式與 `Auto` 模式都成功，協商到 `2025-06-18`，列出 6 支工具。所以 `Cargo.toml` 那句「版本要一樣握手才會完全相符」不成立，client 可以單獨升。
2. **上游重啟：0.17 client 永久失效，3.12.1 client 自動恢復。** 同一支 server、同一個殺掉重起的動作。3.x 的 transport 收到 session 失效後會重新握手並重送（`reinit_on_expired_session`，預設開）。
3. **升版成本：第一輪編譯 2 個檔案、9 個錯誤、4 個 deprecation 警告。** 全部集中在 `mcp_client.rs` 與 `test_support.rs`。這個專案對 rmcp 的使用面很小。

另外從實測順帶看到：3.12.1 的錯誤訊息一樣帶 `for url (…)`，所以**升版不能取代 T1**。

### 8.4 為什麼排在前面，而不是最後

- 它修掉一個正式環境現在就有的問題（X8），而且修法是改版本號加九個編譯錯誤。
- T8 要寫的重連邏輯會因此少一塊。先升再寫 T8，就不會寫出一段升版後馬上要刪的程式。
- **有一個順序上的風險，要求 client 先升：** 依 rmcp 的 changelog，1.4.0 起 server 端 session 的預設 keep-alive 是 5 分鐘。如果 `datacenter-mcp` 先升到 1.4 以上而 agent 還在 0.17，agent 只要閒置超過 5 分鐘，session 就會過期，然後落入 X8 的永久失效。這一點是從 changelog 讀到的，沒有實測。
- T1 的錯誤分類只有二十行左右，升版後補兩個 variant 的成本很低，所以不必為了升版延後安全性修復。

### 8.5 不在這個 repo 的部分

- `datacenter-mcp` 升 rmcp、改成無 session：那是它自己的 repo。升上去之後我們的 `Auto` 模式會自動用新協定，這邊不用再改。
- 工程那台（Python）：它用哪個 SDK、支援到哪版協定，我沒有資料。
- 建議把「上游升到 `2026-07-28`」列成後續項目，並注意 8.4 的順序。

### 8.6 升版本身的風險

- 跨三個 major。很多型別加了 `#[non_exhaustive]`，不能再用 struct 字面值建構，要改用建構函式。
- `Auto` 模式會先送一次 `server/discover`。舊 server 回「不支援」就立刻退回握手（對 0.17 實測如此）；但如果某台 server 對不認得的方法是掛住不回，會等 10 秒才退回。工程那台的行為未知。（**2026-12-07 更正**：不會退回。rmcp 3.12.1 的 streamable HTTP worker 在 startup 階段只等 discover 的回應，退回用的 `initialize` 送不出去；結束它的是握手時限（呼叫時限）：`mcp_error_taint::a_server_discover_never_answered_ends_the_handshake_at_the_call_timeout_without_fallback`。）
- 預設同時最多 16 個進行中的請求，超過的會排隊。
- TLS：0.17 與 3.12 的 feature 名稱相同，複本編譯時也有編進 rustls，但我沒有實際對 HTTPS 端點握手過。T2 的人工驗證就是為了這個。
- rmcp 3.12.1 要求 Rust 1.88 以上；`Dockerfile` 用的是 1.91，沒有問題。

來源：[rmcp CHANGELOG](https://github.com/modelcontextprotocol/rust-sdk/blob/main/crates/rmcp/CHANGELOG.md)、[rmcp README](https://github.com/modelcontextprotocol/rust-sdk/blob/main/README.md)、[rmcp 3.x 遷移指南](https://github.com/modelcontextprotocol/rust-sdk/discussions/969)（沒有讀到內文，只知道它存在）、[MCP 2026-07-28 changelog](https://modelcontextprotocol.io/specification/2026-07-28/changelog)。

## 9. 缺陷去向

**在這個設計下整類消失**（不是修好，是那段程式或那種狀態不存在了）：

| 缺陷 | 因為哪個決定 | 步驟 |
|---|---|---|
| D2、D3 | 「宣告了就必須有 URL」取代兩條矛盾的規則 | T5 |
| D5、D6 | 這兩個函式服務的是「多台禁用 `"*"`」與路由表內省，兩者都不存在了 | T6 |
| D9 | 單台 API 刪除 | T6 |
| D10、X5 | 內建名不含 `__`、MCP 工具名一定含；沒有萬用字元 | T6 |
| N4 | 沒有路由表，沒有撞名檢查，同一端點掛兩個名字只是兩組不同前綴的工具 | T6 |
| D4 | conventions 的渲染函式只拿得到本輪的 toolset | T7 |
| N3 | 三處裡兩處隨 legacy 刪除，剩下一個渲染函式 | T4、T7 |
| X1 | 連線實作只剩一份 | T5 |
| X10 | 死碼刪除 | T4 |
| D1 的模型出口 | `ToolCallError` 沒有字串、沒有 `Display` | T1 |
| D1 的 HTTP 與 audit 出口、X4 | `ClientFault` 沒有字串 | T3 |
| 「上游的狀態決定能不能開機」 | 開機只會因為 config 錯誤中止 | T8 |

**仍需逐條處理**（是真的程式，要靠測試顧）：

| 缺陷 | 處理 | 步驟 |
|---|---|---|
| D8 | 逾時要一支掛住的 stub 才測得到 | T5 |
| X2 | 加逾時與對應的 kind | T1 |
| X6 | 並行與總時限 | T5 |
| X8 | 升版解決 session 失效；「一開始就連不上」由 supervisor 重試 | T2、T8 |
| X9 | `/ready` 回報 MCP 狀態 | T8 |
| N7 | spike config 不進新分支；內容已抄在附錄 C | T0 |
| N8 | 機械式遷移，因為 API 被刪 | T6 |
| X3 | **本規劃不處理**，見第 14 節 | 無 |
| D7 | 不處理；T5 順帶蓋到收尾邏輯 | 無 |

## 10. 技術難點

依「最可能卡住」排序。

1. **把 rmcp 的錯誤分類成封閉的 kind。** 錯誤是巢狀的，中間一層是動態型別（`Box<dyn Error>`），要往下轉型才分得出「連不上」「逾時」「session 失效」「協定錯誤」。轉不出來的要有一個保守的預設，而且不能因為分不出來就把原文帶出去。升版後 variant 還會變。
2. **log 去敏不能用字串比對。** reqwest 印出來的 URL 是正規化過的（預設 port 會省略、結尾斜線可能不同），拿 config 裡的字串去 replace 會漏。做法應該是把錯誤文字裡任何長得像 URL 的片段整段換成 server 名字。
3. **`compile_fail` doctest 會假過。** 它對任何編譯錯誤都算通過。穩定版 Rust 不檢查錯誤碼，所以每一支都要配一支「拿掉那一行就能編譯」的對照組，否則改個函式名它就默默失去作用。
4. **每輪一份快照的一致性。** tool array、prompt、路由必須來自同一份快照，但 supervisor 可能在請求進行中換掉它。快照裡不能直接放連線物件的複本，要放「到那台 server 的把手」，否則重連之後舊快照會指到死掉的連線。
5. **三種授權結果的順序與資訊洩漏。** 見 5.5。另外 greeting 用的是沒被權限收窄的 grant，而且不需要 Falcon header，它在來源不可用時該回什麼要單獨想。
6. **前綴改名對模型行為的影響無法用單元測試證明。** 31 處 prompt 改名、名字變長、多了 `__`、server 自己的說明文字用的是原名。只能靠 eval 與人工比對。
7. **eval live 改跑正式 pipeline 需要身分。** 正式 pipeline 依 Falcon 權限收窄工具，eval 要有一個合成的身分與權限集合，而且每個 case 要指定走哪條 pipeline。
8. **17 加 4 個錯誤建構點各自該對到哪個 stable code。** 這是逐一判斷，不是機械式替換。判斷錯了使用者會看到不對的錯誤類別。
9. **supervisor 的併發。** 更新與進行中的呼叫互相不能卡住；多個呼叫同時失敗只能觸發一次探測；退避；收尾時要先停 supervisor 再關連線，否則它會在關閉途中重連。
10. **時間相關的測試。** `tokio::time::pause()` 配記憶體內的 stub 很好用，配真的 socket 會出問題（時間會在等 IO 時自動快轉）。逾時類測試與汙點類測試要用不同的 fixture。

## 11. 實作時容易出 bug 的地方

| 位置 | 會怎麼錯 | 怎麼擋 |
|---|---|---|
| 送出請求前去前綴 | 忘了去，上游收到 `eng__xxx` 回「沒有這支工具」 | stub 收到帶前綴的名字就讓測試失敗（T6） |
| 前綴切分 | 用最後一個 `__` 切、或 server 名允許含 `__`，上游工具名裡有 `__` 時切錯 | server 名驗證 + 切第一個；針對 `a__b__c` 的單元測試 |
| 寫死的工具名 | `config.rs` 的 SS 預設 grant、`tools.rs` 的 `ToolId` 沒跟著改，與 config 對不上 | 靜態檢查會在開機時抓到前者；後者要測試 |
| artifact key | key 是 `{stage}.{工具名}`，名字一換，analyst、charter、報表模板裡用舊 key 讀資料的地方全部讀不到 | 全文搜尋舊名；pipeline 層測試要真的讀一次 artifact |
| server 的 conventions | 文字裡用原名，模型照著叫，tool array 裡沒有那個名字 → `UnknownTool`，而它是**致命錯誤**（[`payload.rs:568`](../../../src/agent/payload.rs#L568)） | 5.3 的標題說明；eval 觀察；必要時把 `UnknownTool` 改成可重試（目前列為範圍外） |
| `Rejected { reason: String }` | 這個欄位仍然是自由字串。T1 讓 MCP 錯誤塞不進去，但別種錯誤來源還是可以 | 汙點測試；T9 的棘輪 |
| 去敏 | 見第 10 節第 2 點 | 汙點測試用的 URL 要含預設 port 與結尾斜線兩種變形 |
| `ref_id` | 每一層各自產生一個新的，log 與回應對不起來 | 只在最內層產生；測試斷言回應裡的編號出現在 log 那一筆 |
| 快照 | 建 pipeline 時用快照、呼叫時卻走全域的最新狀態 | T8 的一致性測試 |
| `watch` 的 borrow | 拿著 `borrow()` 的 guard 跨 `await`，會卡住發布端 | 一律先 clone 出 `Arc` 再放手；程式碼審查項目 |
| 狀態抖動 | 一次列工具失敗就把整台標成不可用，所有請求瞬間 503，下一秒又恢復 | 失敗後立刻短間隔重試；狀態切換要記 log 以便觀察頻率 |
| 更新後工具變少 | 新快照少了一支工具，進行中的請求還拿著舊 tool array，叫下去失敗 | 歸類成 `NotRoutable` → `Rejected`，不是致命 |
| 重新握手後進行中的請求 | rmcp 不重送這些請求（server 可能已經處理過），它們會以錯誤返回 | 現有的一次重試機制接得住；工具都是唯讀的所以重送安全。若將來加入有副作用的工具，這一點要重看 |
| `Auto` 模式 | 對不認得 `server/discover` 的 server 多一次往返；掛住的話多 10 秒（2026-12-07 更正：掛住時不退回，由握手時限結束，見 8.6） | 連線時限要涵蓋它；T2 對工程那台的人工驗證 |
| `/ready` 語意改變 | 部署平台若拿它當流量開關，行為會變 | Q3；上線前確認平台設定 |
| 授權順序 | 先查可用性再查權限，洩漏來源狀態給無權限者 | T8 的「權限優先」測試 |
| `eval --pipeline-only` | 它在 CI 是離線跑的。T6 之後建 pipeline 需要目錄，不能變成需要連線 | 提供合成目錄的建構方式；CI 會直接抓到 |
| 收尾 | supervisor 沒先停，關閉途中重連，程序不結束 | T8 的收尾順序；收尾有時限 |
| 並行上限 | rmcp 3.x 預設同時 16 個請求，報表類 pipeline 若一次發很多工具呼叫會排隊，看起來像變慢 | 知道有這個數字；必要時調 |

## 12. 現在就存在的 bug

「`main`」表示已發佈的程式就有；「spike」表示只存在於這個分支的未 commit 改動。

| # | 問題 | 在哪 | 影響 | 依據 | 修在 |
|---|---|---|---|---|---|
| B1 | MCP 連不上時，內部 URL（含路徑）被送給模型、HTTP client、audit | `main` | 內部端點外洩到 OpenRouter 與使用者端；URL 若帶 query string 憑證會一起漏 | 實測（附錄 A） | T1、T3（已修，見表下 T01、T03 標記） |
| B2 | 同一條路徑在上游回非預期內容時，把 Rust 內部型別路徑送出去 | `main` | 資訊外洩，程度較輕 | 實測（附錄 A） | T1、T3（已修，見表下 T01、T03 標記） |
| B3 | 上游 MCP 重啟後，agent 的每次工具呼叫永久失敗，要重啟 agent | `main` | 上游每次部署都會造成 agent 中斷，直到有人發現並重啟 | 實測，真實 server（附錄 D） | T2 |
| B4 | 工具呼叫沒有逾時，整輪也沒有 | `main` | 上游掛住時請求掛住 | 讀碼 | T1（工具呼叫逾時已修；整輪逾時未做，見表下） |
| B5 | `/ready` 不看 MCP | `main` | B3、B4 發生時健康檢查仍然是綠的 | 讀碼 | T8 |
| B6 | pipeline 建構錯誤與 LLM 錯誤用 `{e:#}` 放進 HTTP 回應本體（`handler.rs` 537、552、580、653、1423、1556） | `main` | 內部錯誤細節外洩；違反 FR-009 | 讀碼 | T3（已修，見表下 T03 標記） |
| B7 | audit 的 `error_code` 欄位裝的是錯誤訊息全文 | `main` | audit 含內部細節，違反 FR-007；欄位也無法拿來統計 | 讀碼 | T3（已修，見表下 T03 標記） |
| B8 | 上游廣告與內建同名的工具會被靜靜遮蔽；配預設的 `"*"` grant 會讓 fetcher 拿到內建的 chart sink | `main` | 上游可以靠取名字改變某個 stage 的能力。需要上游配合才會發生 | 讀碼 | T6 |
| B9 | 開機完全取決於上游當下是否可用 | `main`（一台）、spike（兩台） | 上游故障期間 agent 無法重啟 | 讀碼 | T8 |
| B10 | MCP 回 `is_error = true` 時 audit 仍記成功 | `main` | audit 的工具成功率不可信。`mcp-client.md` 已記錄 | 文件 | 範圍外 |
| B11 | token 有設、URL 沒設時整台被靜靜跳過 | spike | 設定寫一半不會有任何訊息 | 讀碼 | T5 |
| B12 | 錯誤訊息、測試名稱、`.env.example`、文件都說 `DATACENTER_MCP_URL` 必要，程式實際只要求至少一台 | spike | 誤導 | 讀碼 | T5 |
| B13 | conventions 標題列出該台全部工具，包含本輪沒授權的 | spike | 模型可能去叫不存在的工具（致命錯誤）；使用者無權使用的工具名出現在 prompt | 讀碼 | T7 |
| B14 | 同一端點用不同大小寫寫兩次，會以「工具撞名」中止開機 | spike | 訊息離真正原因很遠 | 讀碼 | T6 |
| B15 | 「多台時禁用 `"*"`」這道安全性檢查沒有任何測試 | spike | 拿掉它測試照樣全綠 | mutation（附錄 B） | T6（檢查本身不再需要） |
| B16 | 連線循序、沒有總時限 | spike | 兩台都掛住時要 120 秒才失敗 | 讀碼 | T5 |
| B17 | 出貨 config 沒有任何 grant 用到工程工具 | spike | 第二台連上了但沒有人能用 | 讀碼 | 範圍外（X3） |
| B18 | `config/config.spike.toml` 未版控，但 `Dockerfile` 會把整個 `config/` 打包 | spike | 從這個工作區建 image 會把 spike 設定帶進去 | 讀碼 | T0 |
| B19 | `Cargo.toml` 註解說 rmcp 版本必須跟 server 一樣 | `main` | 不成立；會讓人不敢升版 | 實測（附錄 D） | T2 |

T01 標記（2026-12-04，證據在 [`implement-report.md`](implement-report.md#t01-evidence)）：

- **B1、B2 的 MCP 來源已關閉**，三類出口都由測試覆蓋（`cargo test --lib mcp_error_taint`）。模型出口：`connection_refused_after_the_handshake_leaks_nothing`、`http_500_leaks_nothing`、`http_401_leaks_nothing`、`a_hung_upstream_times_out_as_timeout_and_leaks_nothing`、`a_malformed_json_body_ends_at_the_timeout_and_leaks_nothing`、`a_lost_session_leaks_nothing`（`Rejected.reason`）與 `the_legacy_loop_tool_message_leaks_nothing`（legacy 迴圈）。HTTP client 與 audit 出口（MCP 錯誤造成的那一條）：`an_unreachable_mcp_leaks_nothing_into_the_sse_error_frame_or_audit`、`an_unreachable_mcp_leaks_nothing_into_the_openai_error_object_or_audit`、`an_unreachable_mcp_leaks_nothing_into_the_streamed_openai_error_or_audit`。型別面由 `cargo test --doc mcp_client` 的 `compile_fail` doctest 擋。**仍開著**：非 MCP 來源的出口（B6、B7：pipeline 建構與 LLM 錯誤用 `{e:#}` 進 HTTP 回應，audit 的 `error_code` 裝訊息全文），歸 T3；`AgentError::Capability` 仍是 `String`。另外 rmcp 自己的 log 會印出完整 URL（含 query），屬 operator 端 log，不在 B1 的三類出口內。
- **B4 的工具呼叫部分已關閉**：`[mcp].tool_call_timeout_ms`（預設 60000）。測試：`a_hung_upstream_times_out_as_timeout_and_leaks_nothing`（拿掉逾時包裝時失敗，見 mutation T01-M1）、`config::tests::mcp_tool_call_timeout_defaults_overrides_and_rejects_zero`。「整輪也沒有逾時」這一半沒有在 T1 處理：時限只約束單次呼叫，上游一直掛住時一個 report stage 最壞要 (授權的資料工具數 + 1) × 時限才失敗（六支工具、預設值時是 7 × 60 秒，不是先前說的「兩次、120 秒」），由 `a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls` 釘住；legacy 迴圈沒有 stage 層級的失敗上限（最多 16 輪，每輪跑模型要求的所有呼叫）。**已知、既有的限制，T2 必須關掉**：rmcp 0.17 的 worker 一次只送一個 POST、要等到回應 header；我們的時限不中止 rmcp 的請求，也不送 `notifications/cancelled`。所以任何在回應 header 之前的停頓（上游程序停住、連線被黑洞、proxy 卡住），不論 JSON 或 SSE 模式，都會讓整個 handle 卡死到那個 POST 自己死掉，上游恢復了也一樣；上面那七次呼叫裡只有第一次真的送到上游。由 `characterisation_one_hung_call_wedges_the_handle_after_the_upstream_recovers` 釘住，T2 修好後翻轉它。SSE 模式（datacenter MCP 的設定）只避開「排在慢但會回答的呼叫後面」；JSON 模式連這個也會排隊（`characterisation_concurrent_calls_queue_behind_a_json_mode_server`）。
- **T01 第二輪（同日，回應獨立 reviewer）**：log 帶出 reqwest 的 source 鏈並限長、跳脫控制字元；上游 message 清掉控制／bidi 字元並遮 URL；時限改成 `connect_http` 的必要參數；移除不會產生的 `SessionLost` 與 `is_retryable`；只有 `-32602` 叫模型改參數。明細與殺掉的 mutant 見 [`implement-report.md`](implement-report.md#t01-round-2)。

T02 標記（2026-12-07，證據在 [`implement-report.md`](implement-report.md#t02-evidence)）：

- **B3 已關閉**（rmcp 3.12.1，`reinit_on_expired_session(true)`）。測試：`cargo test --lib mcp_session_recovery`——`a_forgotten_session_is_re_established_and_the_next_call_succeeds`、`tools_list_recovers_after_a_forgotten_session_too`、`a_server_that_went_away_and_came_back_on_the_same_port_is_used_again`、`a_restart_during_a_call_fails_that_call_and_the_next_call_succeeds`、`a_re_handshake_that_never_answers_fails_as_session_lost`、`a_re_handshake_that_fails_reports_its_status_and_a_later_call_recovers`、`a_call_streaming_when_another_call_re_establishes_the_session_fails_as_session_lost`、`a_slow_call_on_the_old_session_fails_as_session_lost_when_another_call_re_establishes_it`；mutation T02-M1（關掉 `reinit_on_expired_session`）讓模組的八支全失敗（另有 `a_lost_session_leaks_nothing`、`the_default_log_filter_…`，共 10 支）。真的 datacenter-mcp：`examples/mcp_loopback_restart.rs`（同一個 client 在 server 被殺掉、同 port 重啟後列工具與呼叫都成功）。
- **B19 已關閉**：`Cargo.toml` 的註解改成「client 版本不必與 server 相同」，依據同上的 example 與 `mcp_client::tests::connect_probes_server_discover_then_falls_back_to_the_initialize_handshake`（`ClientLifecycleMode::Auto` 對 0.17 式的 server 退回 `initialize`）。
- T1 留給 T2 的 wedge 也關閉：`mcp_error_taint::one_hung_call_does_not_wedge_the_handle_after_the_upstream_recovers`、`more_hung_calls_than_the_in_flight_limit_do_not_wedge_the_handle`（取代 `characterisation_one_hung_call_wedges_the_handle_after_the_upstream_recovers`；mutation T02-M2 讓兩支都失敗）。server 連取消都不回答時：header 前的 POST 由 client 立刻關掉（`stalled_posts_are_closed_by_the_client_even_when_the_server_stalls_cancellations`）；已開的 SSE 請求串流每 ≤ 5 秒放掉一條、server 恢復後全部放掉（`stalled_sse_streams_wait_for_their_cancellation_and_drain_when_the_server_recovers`，釘住 rmcp 的行為，不是我們的保證）。握手與 `tools/list` 整段在呼叫時限放棄（第三輪；對真的 server 只有這個界限有效：它在每條請求串流上送 keep-alive，read timeout 不會觸發）。

T03 標記（2026-12-07，證據在 [`implement-report.md`](implement-report.md#t03-evidence)）：

- **B1、B2 全部關閉**（T1 關了 MCP 來源，T3 關了其餘來源與型別面）：`AgentError::Capability`、`AgentEvent::Error`、`StreamFrame::Error`、`AppError::Fault` 都只裝 `ClientFault`（code + ref，沒有字串），由 `src/fault.rs`、`agent::payload`、`agent::events`、`server::error` 的成對 doctest 擋。MCP 來源的 handler 測試改用共用斷言：`mcp_error_taint::an_unreachable_mcp_leaks_nothing_into_the_sse_error_frame_or_audit`、`..._openai_error_object_or_audit`、`..._streamed_openai_error_or_audit`、`an_http_500_leaks_nothing_into_the_sse_error_frame_or_audit`、`a_json_rpc_error_message_reaches_the_model_but_no_handler_artifact`、`a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls`（對外的 ref 是 `mcp-`，就是 `MCP tools/call failed` 那一行的 ref）。
- **B6 已關閉**：pipeline 建構失敗（四個 selector 與 `/v1` 兩處）與 LLM 錯誤一律 `seal`。修法：`AppError::BadGateway(String)` → `AppError::Fault(ClientFault)`、`llm.rs` 九個建構點。測試：`fault_taint::every_pipeline_construction_site_fails_as_server_internal_and_leaks_nothing`（六個建構點）、`an_llm_http_500_with_a_hostile_body_leaks_nothing_and_cannot_forge_or_flood_the_log`、`an_llm_http_400_error_object_leaks_nothing`、`a_broken_llm_stream_frame_leaks_nothing`、`a_refused_llm_connection_leaks_nothing`（每支三個對外面：SSE frame、OpenAI 物件、OpenAI 串流），另有 prelude 與授權 audit 失敗（`a_failing_audit_sink_fails_the_prelude_as_server_unavailable_and_leaks_nothing`、`a_failing_authorization_audit_is_server_unavailable_and_leaks_nothing`）、OpenAI middleware（`route::tests::an_openai_middleware_internal_error_is_sealed_as_server_internal`）、JSON 拒絕文字（`a_malformed_request_body_is_request_invalid_without_type_names_or_body_echo`）。
- **B7 已關閉**：`AuditEvent::ResponseFailed.error_code` 的型別是 `StableCode`。測試：`fault_taint::assert_fault_outward`（每支汙點測試：值屬於 `StableCode::ALL` 且等於預期 code）、`every_authored_code_keeps_its_status_through_the_router`（`authz.insufficient`）。

T09 標記（2026-12-07，全部 19 項的去向；證據在 [`implement-report.md`](implement-report.md#t09-evidence)）。「已修」＝有測試釘住；「已消失」＝那段程式或狀態不存在了；「仍開著」＝沒處理。

| # | 去向 | 依據 |
|---|---|---|
| B1 | 已修 | `mcp_error_taint::*`（模型、HTTP、audit 三類出口）、`fault_taint::*`；型別面是 `mcp_client`、`fault` 的成對 doctest |
| B2 | 已修 | 同 B1 |
| B3 | 已修 | `mcp_session_recovery::*`；`examples/mcp_loopback_restart.rs`（真的 server，現在經 `boot::start_mcp`） |
| B4 | 一半已修、一半仍開著 | 工具呼叫逾時：`mcp_error_taint::a_hung_upstream_times_out_as_timeout_and_leaks_nothing`、`boot::tests::the_configured_call_timeout_reaches_the_fleet_deadline_and_every_handle`。整輪／整個 stage 的時限**仍開著**（最壞 (授權資料工具數 + 1) × 時限，`a_hung_upstream_fails_a_six_tool_stage_after_seven_timed_out_calls`） |
| B5 | 已修 | `source_availability::ready_reports_each_server_and_strict_requires_every_granted_tool` |
| B6 | 已修 | `fault_taint::every_pipeline_construction_site_fails_as_server_internal_and_leaks_nothing` 與 LLM 各失敗模式的 `fault_taint` 測試 |
| B7 | 已修 | `ResponseFailed.error_code: StableCode`（型別）；`fault_taint::assert_fault_outward` |
| B8 | 已修 | `tool_catalog::tests::an_upstream_emit_chart_is_prefixed_and_never_the_builtin`、`agent::toolset::tests::a_builtin_name_is_always_the_builtin_even_when_a_server_advertises_it`；`"*"` grant 已消失（`tool_catalog::tests::a_wildcard_of_any_kind_fails_the_static_check`） |
| B9 | 已修 | `mcp_fleet::tests::degraded_start_serves_the_ready_server_at_the_deadline_and_recovers_the_other`、`a_degraded_start_returns_once_every_first_attempt_ended`；`source_availability::a_request_needing_a_down_server_is_source_unavailable_and_recovers_without_restart` |
| B10 | 仍開著 | 範圍外；`mcp-client.md`「Tool result semantics」記載 |
| B11 | 已修 | 宣告了就必須有 URL（`mcp_topology::tests::declared_with_its_url_unset_names_that_server_and_variable_only`）；沒人用的 token 讓開機中止（`a_token_no_declaration_uses_is_an_error_naming_only_it`、`unused_mcp_variables_are_recognised_by_suffix_in_any_case_unless_blank`） |
| B12 | 已修 | 錯誤訊息只說宣告的變數（`declared_with_its_url_unset_names_that_server_and_variable_only`）；出貨 config 只宣告 `datacenter`（`the_shipped_config_declares_only_datacenter_on_its_existing_variable`）；`.env.example` 與文件改成「每台宣告的 server 都要有」 |
| B13 | 已修 | `agent::toolset::tests::every_name_the_prompt_shows_is_in_the_array_for_every_grant_subset`、`the_rendering_for_one_stage_over_two_servers_is_exact` |
| B14 | 已消失 | 路由表與撞名檢查（`same_endpoint`、`build_routes`）已刪除；同一端點宣告兩次只是兩組不同前綴的工具 |
| B15 | 已消失 | 「多台禁用 `"*"`」的檢查隨萬用字元一起刪除；萬用字元在靜態檢查就被拒（`a_wildcard_of_any_kind_fails_the_static_check`） |
| B16 | 已修 | `mcp_fleet::tests::two_hung_servers_fail_start_after_one_deadline_not_two`、`servers_start_concurrently_so_two_slow_ones_fit_one_deadline` |
| B17 | 仍開著 | 範圍外（X3）：出貨 config 仍沒有任何 grant 用到工程工具 |
| B18 | 已消失 | `config/config.spike.toml` 不在這個分支（`git log --all -- config/config.spike.toml` 沒有紀錄，`config/` 下沒有這個檔） |
| B19 | 已修 | `Cargo.toml` 註解；`mcp_client::tests::connect_probes_server_discover_then_falls_back_to_the_initialize_handshake`、`examples/mcp_loopback_restart.rs` |

合計：已修 13（B1、B2、B3、B5、B6、B7、B8、B9、B11、B12、B13、B16、B19），已消失 3（B14、B15、B18），仍開著 3（B4 的整輪時限那一半、B10、B17）。
第 9 節兩張表沒有狀態欄，沒有標記。

B3 值得單獨確認一次：我測的是本機那支 2026-06-26 建的執行檔，行為由 `LocalSessionManager` 決定，線上版本的原始碼（`~/datacenter-mcp/src/main.rs`）也是這樣寫的。但線上是否曾經有人因為這個重啟過 agent，我不知道。如果有，那就是它。

## 13. 開放問題

每一題都附建議。標「擋 T*」的表示該步驟開工前要有答案。

**已回答（2026-12-04，使用者逐題選擇；紀錄在 [`plan/journal.md`](plan/journal.md)）：** Q8 從 `main`（`7d6903c`）重做、spike 留作參考；Q4 T1、T2、T3 各自獨立進 `main`；Q6 做成 config 值，預設 60 秒；Q10 讓模型看到，包型別並截長。其餘題目尚未回答。

**Q1（擋 T6）萬用字元與 server 短名。**
建議：不支援任何萬用字元，grant 一律逐一列名，省略 grant 區段時不再有預設值；server 名用短的（`datacenter`、`eng`）。代價是新增上游工具後要在 grant 加一行才會生效，這跟出貨 config 現在的寫法一致。如果想保留「這台的全部」這種寫法，可以支援 `eng__*`，但那會把「上游加一支工具就自動交給模型」這條路留著。

**Q2（擋 T5）某個環境沒有其中一台時怎麼辦？**
建議：換一份 config（用既有的 `--config`），不是少設一個 env。理由在 5.2。要確認的是：現在有沒有哪個環境只部署了 datacenter 那台？有的話，那個環境需要自己的 config 檔，或是 image 裡多放一份。

**Q3（擋 T8）上游不在時的開機與 `/ready`。**
建議：開機不因上游狀態中止；`/ready` 在至少一台就緒時回 200，另提供嚴格模式給部署流程。請人判斷的是兩件事：部署平台現在有沒有拿 `/ready` 當流量開關；以及「grant 打錯字不會擋住部署」這個代價能不能接受。不能接受的話，替代方案是「連得上的 server 若缺少被 grant 的工具就中止開機」，代價是上游改名會讓我們下次重啟失敗。

**Q4 T1、T2、T3 要不要各自先進 `main`？**
建議要。三個都跟多台無關：T1 與 T3 是既有的洩漏，T2 修的是既有的可用性問題。

**Q5（擋 T4）eval live 的遷移由誰做？**
`eval-evaluator-registry-fix` 的範圍寫明不含這一塊。建議在這裡做，因為它同時刪掉一個洩漏出口與兩處重複的 header；開工前跟那個 work item 的負責人對一下，避免兩邊同時改 `runner.rs`。

**Q6（擋 T1）執行期工具呼叫的逾時要多久？**
需要知道 datacenter 報表類工具的正常耗時上限，這個我沒有資料。建議做成 config 值，預設先給一個寬鬆的數字。

**Q7（擋 T6）前綴改名後，模型行為要怎麼驗收？**
沒有自動化的方法。建議：改名前先用 live 模式對每條 pipeline 各錄一次工具呼叫序列，改名後再錄一次比對。誰來看、看幾題，需要有人決定。

**Q8（擋 T0）從 `main` 重做、spike 留作參考：同意嗎？**
另外要選基底：`main`（`7d6903c`）還是 identity 分支（`3d13a3c`，未合併）。建議 T1–T4 以 `main` 為基底，因為它們要能獨立先進 `main`；T5 之後如果 identity 那個 commit 屆時已合併就自然包含，還沒合併就要先確認它會不會進 `main`，因為兩邊都改 `appstate.rs`、`config.rs`、`handler.rs`。
這是我的建議，使用者沒有明確說好。理由在第 0 節第 4 點。不同意的話，T5 到 T7 改成在現有 diff 上修改，步驟內容不變，但每一步的 diff 會混著「刪 spike 的東西」與「加新的東西」，比較難審。

**Q9（擋 T3、T6）falcon-client 要配合的兩件事。**
(a) error 事件的 `data` 會從內部錯誤全文變成固定句子加編號，`code` 會穩定出現。(b) `tool_call` 事件裡的工具名會帶前綴。falcon-client 目前沒有任何依工具名分支的邏輯（只有測試裡出現工具名），所以 (b) 只影響畫面上顯示的名字。要不要在送給前端之前轉成顯示用的名稱，請前端決定；我的建議是照實送，前端要好看的名字就自己對照。

**Q10（擋 T1）上游在 JSON-RPC 錯誤裡回的訊息，要不要讓模型看到？**
這是 server 自己寫的文字（例如「參數 X 格式錯誤」），模型需要它才能自我修正。建議讓它通過，但包成一個只能在 `mcp_client` 內由上游回應建構的型別，並截長度。它跟工具的正常回傳內容屬於同一個信任等級。

**Q11 greeting 在來源不可用時回什麼？**
greeting 列的是意圖名稱，不是工具名（[`authz.rs:67`](../../../src/server/authz.rs#L67)）。建議不動它：使用者照樣看到那個意圖，點下去才拿到 503 與明確的訊息。另一個選擇是把來源不可用的意圖標示出來，那需要前端配合。

## 14. 範圍界線

**不在這次範圍內：**

| 項目 | 原因 |
|---|---|
| 把工程工具接進 grants、決定哪個 Falcon 權限碼解鎖哪些工具（X3、B17） | 這是產品與授權的決定，不是重構。但它不做，第二台就沒有人能用。請另開 work item；附錄 C 有 spike 當時的對應 |
| 上游 server 升 rmcp、改成無 session 的 `2026-07-28` | 不在這個 repo。見 8.5 |
| `is_error = true` 仍回 `ToolResult { ok: true }`（B10） | 已記錄的既有缺口；要改 audit 的語意，另案 |
| `UnknownTool` 從致命改成可重試 | 既有設計。T7 之後觸發機率會下降；如果 Q7 的驗收發現前綴讓它變常見，再拉進來 |
| `Rejected { reason }` 換成不含自由字串的型別 | T1 之後 MCP 錯誤已經進不去；其餘來源是我們自己寫的文字。再包一層的效益不高 |
| FR-013 的 Capability Gateway、Evidence Hub | 另一個 work item（`evidence-pack-skillpackage-finalllmport`）。本規劃的 `McpFleet` 與工具目錄是它之後可以接上的東西，但不是它 |
| 替 `main.rs` 加測試模組（D7） | 既有結構；T5 之後大部分邏輯已不在 `main.rs` |
| 六個 live 測試的內容 | 只做編譯所需的機械式修改 |
| 有副作用的 MCP 工具 | 現在全部是唯讀查詢，重試策略建立在這個前提上 |

**v1 列為範圍外、v2 納入的：** 執行期重連與降級開機、定期更新工具清單與漂移偵測、非 MCP 錯誤的對外渲染、工具名前綴、legacy 迴圈。納入的理由都在第 4 節。

**刻意納入、可能被質疑是擴張的三項：**

- **X2（呼叫逾時）。** T1 本來就要定義 `Timeout` 這個 kind，加逾時是同一個函式裡的幾行。
- **X1（去重連線序列）。** T5 換了 spec 型別之後兩份副本都得改，不如只留一份。
- **T2（升版）。** 量過是 9 個編譯錯誤，換來的是修掉 B3 並讓 T8 變小。

## 附錄 A：洩漏重現

做法（repo 外的獨立小專案，path dependency 指向本 repo，沿用本 repo 的 `Cargo.lock`）：

1. 用 `tokio::net::TcpListener` 起一個本機 HTTP server：`initialize` 回一個合法的 JSON-RPC result，`notifications/initialized` 回 202，`GET` 回 405，`tools/call` 視模式回正常結果或 HTTP 500。
2. `McpClient::connect_http("http://127.0.0.1:<port>/SECRET-INTERNAL-ENG/mcp")`，取 `handle()`。
3. 依序：正常呼叫；切到 500 模式呼叫；關掉 server 後呼叫兩次。每次印出 `{e}` 與 `{e:#}`。

結果摘要：

| 情境 | `{e}` 含 URL | `{e:#}` 含 URL | 備註 |
|---|---|---|---|
| 正常 | 不適用 | 不適用 | `Ok("ok")` |
| HTTP 500 | 否 | 否 | 帶出 Rust transport 型別路徑 |
| server 消失 | 否 | **是** | `{e:?}` 也是 |
| server 消失，第二次 | 否 | **是** | 錯誤相同，transport 未關閉 |

## 附錄 B：Mutation 結果

指令：`cargo test --offline --lib --bins --tests`，每次從乾淨複本套一個變異。每次都確認過 crate 有重新編譯。

| 變異 | 位置 | 結果 | T09 重跑（2026-12-07） |
|---|---|---|---|
| （基線） | | 通過，lib 366 passed | 通過，lib 528 passed（`ac0ca0c` 的複本，不含本輪新增的測試） |
| D5：拿掉述詞的 `!` | `mcp_client.rs:363` | **存活** | 已消失：那個述詞隨萬用字元與單台 API 刪除（T6） |
| D6：`server_count()` 回 `1` | `mcp_client.rs:340` | **存活** | 已消失：`server_count()` 隨路由表刪除（T6） |
| D8：拿掉 `tools/list` 的 timeout 與常數 | `mcp_client.rs:228–235`、`:473` | **存活** | 被抓到（同一個變異套在現在的位置 `mcp_fleet.rs:615`）：`mcp_fleet::tests::degraded_start_serves_the_ready_server_at_the_deadline_and_recovers_the_other`、`source_availability::a_request_needing_a_down_server_is_source_unavailable_and_recovers_without_restart`、`source_availability::ready_reports_each_server_and_strict_requires_every_granted_tool` |
| D9：多台 bail 換成取第一台 | `mcp_client.rs:328–334` | **存活** | 已消失：單台 API 刪除（T6） |
| 多台禁用 `"*"` 的條件換成 `if false` | `appstate.rs:517` | **存活** | 已消失：萬用字元不再支援，靜態檢查直接拒絕（`a_wildcard_of_any_kind_fails_the_static_check`） |
| N3：header 改字（`appstate.rs`） | `appstate.rs:571` | **存活** | 已消失：這處渲染刪除，只剩 `agent/toolset.rs` 一處（T7） |
| N3：header 改字（`runner.rs`） | `runner.rs:315` | **存活** | 已消失：隨 legacy eval 迴圈刪除（T4） |
| N3：header 改字（`wiring.rs`） | `wiring.rs:662` | **存活** | 被抓到（同一個變異套在唯一剩下的 `CONVENTIONS_HEADER`，`agent/toolset.rs:47`）：`agent::toolset::tests::a_single_server_gets_the_attribution_heading`、`the_rendering_for_one_stage_over_two_servers_is_exact` |
| 拿掉 `route()` 的單台捷徑 | `mcp_client.rs:383–385` | 被抓到，3 個測試失敗 | 已消失：沒有單台捷徑了，路由一律經 `ToolCatalog::route` |
| `same_endpoint` 改成不做事 | `appstate.rs:706` | 被抓到，1 個測試失敗 | 已消失：`same_endpoint` 隨路由表刪除（T6） |

第 7 節每一步的驗證都應該包含「對應的變異會失敗」。上表前八列在做完之後應該全部變成「被抓到」或「那段程式已不存在」。

T09 重跑：前八列全部是「被抓到」（D8、N3 wiring 兩列）或「已消失」（其餘六列）。指令同上（`cargo test --offline --lib`），每個變異在 `git archive HEAD` 的複本上、各用獨立的 target 目錄並先 `cargo clean -p datacenter-agent`（共用 target 時 cargo 沒有重新編譯，第一次重跑因此無效，已重做）。

## 附錄 C：從 `config/config.spike.toml` 搶救的資料

那個檔案是把出貨 config 的 grant 整份換成工程工具的單一上游版本。刪檔前要保留的只有下面這些。

工程 MCP 廣告、且 spike 當時有授權的七支工具：

```text
starcharger_get_engineering_dashboard
starcharger_get_dashboard_periods
starcharger_search_sites
starcharger_get_site_detail
starcharger_search_weekly_reports
starcharger_search_survey_cases
starcharger_compare_snapshots
```

spike 當時的權限對應：`hdrenewables:elecsvc:starcharger:engproj` 解鎖以上全部七支；`finance`、`opperf`、`bizdev` 三個權限碼在那份設定裡是空的，因為那個上游沒有對應的工具。出貨 config 裡 `engproj` 目前是空陣列，註解寫著還沒有工程專案的端點。

這份對應是 spike 為了連線測試寫的，不是經過確認的授權設計，不能直接搬進出貨 config。

## 附錄 D：上游重啟與跨版本相容性實測

環境：本機既有的 `datacenter-mcp` 執行檔（2026-06-26 建，二進位內含 `rmcp-0.17.0`；原始碼用 `LocalSessionManager::default()`），以 `BIND_ADDR=127.0.0.1` 綁在 loopback 的臨時 port，`DATACENTER_API_BASE` 指向一個不存在的位址（測試只做握手與列工具，不會打到後端）。兩支 client 都在 repo 外。

流程：client 連上、列工具 → 殺掉 server → 重新啟動同一支 server → 同一個 client 再列三次。

**client A：本 repo 現行程式（`McpClient::connect_http`，rmcp 0.17）**

```text
0.17 tools before restart: Ok(6)
0.17 after restart, attempt 1: ERR Transport send error: Transport [rmcp::…StreamableHttpClientWorker<reqwest::…Client>>] error: Unexpected content type: None
0.17 after restart, attempt 2: ERR …同上
0.17 after restart, attempt 3: ERR …同上
0.17 fresh client: Ok(6)
```

**client B：rmcp 3.12.1 探針**

```text
A initialize: negotiated=Some("2025-06-18") server=Some("Some((\"rmcp\", \"0.17.0\"))")
A tools before restart: 6
B auto: negotiated=Some("2025-06-18") tools=Ok(6)
C after restart, attempt 1: OK tools=6
C after restart, attempt 2: OK tools=6
C after restart, attempt 3: OK tools=6
```

讀法：

- 0.17 client 在上游重啟後不會自己恢復；新建一個 client 就正常，所以問題在 client 手上那個過期的 session。
- 3.12.1 client 對 0.17 server 可以握手（握手模式與 `Auto` 模式都行），協商到 `2025-06-18`。
- 3.12.1 client 在上游重啟後第一次呼叫就成功。重啟後的 server log 顯示它建立了一個新 session，也就是 client 重新握手了。
- 順帶：第一次跑的時候 server 沒起來，3.12.1 的握手錯誤是 `…Client error: error sending request for url (http://127.0.0.1:18765/mcp), when send initialize request`。**新版的錯誤訊息一樣帶 URL。**

另外在 v1 階段用手寫的假 server 做過同一件事（握手時發 `Mcp-Session-Id`，之後對該 session 回 404）：0.17 client 同樣永久失敗，假 server 全程只看到一次 `initialize`。

## 附錄 E：升版編譯量測

做法：把工作區複製到 repo 外，只把 `Cargo.toml` 兩處 rmcp 版本改成 `3.12.1`，跑 `cargo check --all-targets`。

| 檔案 | 行 | 錯誤 |
|---|---|---|
| `src/mcp_client.rs` | 128、129 | `server_info` 現在是 `Option<Implementation>`，不能直接取 `.name`、`.version` |
| `src/mcp_client.rs` | 422 | `CallToolRequestParams` 是 `#[non_exhaustive]`，不能用 struct 字面值建構 |
| `src/mcp_client.rs` | 426 | `CallToolRequestParams` 沒有 `task` 欄位 |
| `src/test_support.rs` | 40 | `rmcp::model::Content` 不存在 |
| `src/test_support.rs` | 96 | `ServerHandler::call_tool` 的回傳型別改成 `CallToolResponse` |
| `src/test_support.rs` | 75、191 | `#[non_exhaustive]` 的 struct 不能用字面值建構 |
| `src/test_support.rs` | 207 | `rmcp::model::Tool` 沒有 `execution` 欄位 |
| `src/test_support.rs` | 41、74、75、77 | 警告：`ServerInfo` 已改名為 `ServerConfig`（CI 的 clippy 會擋） |

lib 4 個錯誤，測試再加 5 個。編譯器在型別檢查階段就停了，`tests/` 與 `examples/` 還沒被檢查到，所以這是下限。reqwest 仍然解析到 0.13.4，沒有引入第二份。
