# datacenter-agent

## 專案概述

Rust 寫的 analytics agent HTTP 服務。收到自然語言問題後，用 LLM（OpenRouter／OpenAI 相容）的 tool-calling 迴圈去呼叫 MCP server 的工具（主要是 `datacenter-mcp`），取資料再回答、畫圖或產 HTML 報表。
前端是 falcon-client 的 Chief of Staff（透過 BFF 呼叫）。

技術：Rust 2021、axum 0.8、tokio、rmcp 3.12（MCP client，可同時連多台 server）、async-openai、tower-http、governor 限流、SQLite（session memory）。

主要路由（細節見 `docs/reference/endpoints/`）：

| 路由 | 用途 |
|---|---|
| `/agent/stream` | SSE，星舟快充（EV）問答，依 intent 走 insight 或 report pipeline |
| `/ss-chat/stream` | SSE，星星電力投資平台（`ss_*` tools）問答 |
| `/ss-report` | SSE，星星電力 HTML 報表 |
| `/v1/chat/completions` | OpenAI 相容（串流／非串流） |
| `/greeting` | 預先產生的歡迎詞 |
| `/health`、`/ready` | 探針，回應格式不准改；`/ready?strict=true` 會檢查每台 MCP server 與每個授權工具 |

## AI 任務啟動流程

1. 先讀 `.agent/skills/_shared/skill-router/SKILL.md`（見檔尾 skill-commons 區塊）
2. 讀 `.agent/guardrails.md`（硬規則）與 `.agent/project-manifest.md`（路徑、git 流程）
3. 現況以 `docs/reference/index.md` 為準；目標樣貌看 `docs/reference/prd.md`
4. 新工作項的文件放 `docs/work/<slug>/`

## 環境設定

- Rust：`Dockerfile` 釘 1.91；CI 用 `dtolnay/rust-toolchain@stable`，每次都拿**最新** stable。新版 clippy 常多出 lint，本機舊版過了 CI 還是會紅，PR 前用最新 stable 跑一次 clippy（見下方「常用指令」）
- clone 後：`git submodule update --init .agent/skills/_shared`，再 `bash .agent/skills/_shared/bootstrap/onboard.sh`
- `cp .env.example .env`，必填：
  - `OPENROUTER_API_KEY`、`OPENROUTER_MODEL`
  - `GLOBAL_TOKEN`：所有路由的服務 bearer
  - `DATACENTER_MCP_URL`：本機預設 `http://127.0.0.1:8000/mcp`（先在 `datacenter-mcp` 跑 `cargo run -- --serve`）
  - `ACTOR_KEY_PEPPER`：至少 32 bytes
  - `FALCON_API_BASE_URL`（或 `config.toml` 的 `[identity].base_url`）：沒有預設值，故意的
- 本機測身分驗證：照 `scripts/dev-falcon-stub.md` 起一個假的 Falcon permissions 端點
- `config/mcp-config.toml` 是 datacenter-mcp 的 endpoint 對照副本，agent 程式不讀它

## 常用指令

```bash
cargo run -- --config config/config.toml      # 預設 0.0.0.0:8080，-v 開 debug log
cargo fmt -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo run --bin eval -- --pipeline-only                                           # 離線 input pipeline eval
cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json # 回放 eval
bash scripts/check-doc-links.sh                                                   # 文件連結
bash scripts/check-error-format.sh                                                # 錯誤格式化檢查

# 用 CI 同一版 clippy（Homebrew 的 cargo-clippy 會蓋過 rustup，要把 toolchain 的 bin 放 PATH 最前面）
rustup toolchain install stable --profile minimal -c clippy
PATH="$(rustup run stable rustc --print sysroot)/bin:$PATH" cargo clippy --all-targets --all-features -- -D warnings
```

CI（`.github/workflows/runtime.yml`）就是跑上面這幾個，PR 前全部要過。

## 架構

| 位置 | 做什麼 |
|---|---|
| `src/main.rs` | 只做啟動（CLI 參數、組 AppState、掛路由） |
| `src/boot.rs` | 啟動時連 MCP server、檢查 grant |
| `src/appstate.rs` | 唯一共享狀態：tool catalog、PromptBank、LLM 設定、Falcon hosts、runtime |
| `src/mcp_topology.rs` | 解析 `[mcp.servers.*]`（含 `by_falcon_host`），算出要連哪幾組（variant） |
| `src/mcp_fleet.rs`、`src/mcp_client.rs` | 多台 MCP server 的連線、重連、重新讀工具清單；每個 variant 一個 fleet |
| `src/catalog_router.rs` | 依請求驗過的 Falcon host 選 variant 的工具目錄；查不到就 fail closed |
| `src/tool_catalog.rs` | 目前可用的工具快照（每個請求取一次） |
| `src/server/` | 路由、bearer 驗證、Falcon 身分（`identity.rs`、`falcon.rs`）、權限（`authz.rs`）、限流 |
| `src/agent/` | sub-agent pipeline：fetcher → analyst → charter／composer → renderer |
| `src/runtime/` | 每輪前置：injection 偵測、intent、answer policy、memory、audit、eval |
| `src/fault.rs` | 錯誤封裝：對外只給穩定 code＋error ref，細節只進 log |
| `src/starcharger_engineering.rs` | 選用的星舟工程資料來源 |
| `src/bin/eval.rs` | eval CLI |
| `config/config.toml` | 總設定：MCP servers、prompt 對照、各 pipeline 的 tool grant、權限對照、身分、限流 |
| `config/prompt_guide/*.md` | 各 stage 的 system prompt |
| `config/runtime/*.toml` | intents、injection、lexicon、thresholds、eval 資料 |
| `config/report_template/*.html` | 報表 HTML 模板 |

請求流程：bearer → Falcon 身分（`X-Falcon-Authorization` + `X-Falcon-Api-Base-Url` allowlist）→ 依 host 選 MCP variant → 可用工具 = `boot grant ∩ 使用者權限 ∩ intent 需要` → 檢查工具所在 server 是否可用 → LLM／MCP。

## 測試

- 不連真實上游：MCP 用 in-process stub／`FakeMcpHttp`，LLM 用 `ScriptedChatCompletions`（`src/test_support.rs`）
- 單元測試放各模組的 `tests.rs` 或 `#[cfg(test)] mod tests`；`src/` 下的 `*_taint.rs`、`env_routing.rs`、`source_availability.rs`、`mcp_session_recovery.rs`、`engineering_acceptance.rs` 是只在測試編譯的整合測試（經過真 router）；`tests/` 是 crate 外的契約測試
- staging 冒煙：`scripts/staging-smoke.sh`

## 本機端到端

拓樸：falcon-client（`:3000`）→ agent（`:8080`）→ datacenter-mcp（`:8088/mcp`）→ 資料中心 API。

- datacenter-mcp 要在它自己的 repo 目錄跑（讀 cwd 的 `config.toml`），並設 `DATACENTER_API_BASE`。資料中心只在公司網路，要開 VPN
- `.env` 有 `PORT=8080`：用 `set -a; source .env` 匯出後，同一個 shell 起的 `next dev` 也會吃到而搶 8080，起前端要明確給 `PORT=3000`
- falcon-client 接本機 agent 要設 `EOMC_AGENT_BASE_URL`、`EOMC_AGENT_TOKEN`（= `GLOBAL_TOKEN`），沒設會接到線上
- 不想用真帳號登入：照 `scripts/dev-falcon-stub.md` 起假 Falcon，把它的 URL 放進 `FALCON_API_ALLOWED_BASE_URLS` 與 `by_falcon_host`，用 curl 打 `/agent/stream`

## 常見任務

**新增或改 prompt**：先在 `config/config.toml` 的 `[prompts.*]` 加對照，再建 `config/prompt_guide/` 的 Markdown；不准把 prompt 寫死在程式碼。

**接上新的 MCP tool**：agent 內的工具名一律是 `<server>__<tool>`（例：`datacenter__bill_revenue`），不能用 `*`。要改 `config/config.toml` 三處：
1. 對應 pipeline 的 `[*.grants].fetcher`
2. `[authz.permission_tools]`：哪個 Falcon 權限可以用
3. `[authz.intent_tools]`：哪個 intent 需要它

**接上新的 MCP server**：加 `[mcp.servers.<name>]`，`url_env` 指向結尾 `_MCP_URL` 的環境變數，要 token 再加結尾 `_MCP_TOKEN` 的 `token_env`。要依 Falcon 環境接不同端點，改寫 `[mcp.servers.<name>.by_falcon_host]`，每個允許的 host 一行（可 `disabled = true`），少一個 host 開不起來；請求依身分驗過的 host 選那組，不會退回別的環境（見 [mcp_client · 依 Falcon 環境分組](docs/reference/modules/mcp-client.md#依-falcon-環境分組)）。

開機檢查：grant 寫到沒宣告的 server、宣告的環境變數沒設、設了沒人用的 `*_MCP_URL`／`*_MCP_TOKEN`，都會直接開不起來；server 有宣告但沒提供某個工具，只會寫 log。

## 規則與陷阱

- 只用 Rust、async（tokio），不准 blocking I/O
- secret 只從環境變數讀，不准寫進程式碼或 log
- 錯誤不准把內部訊息傳給 client 或 audit：用 `fault::seal`；`{e:#}`、`{err:?}` 只能出現在 `seal()`、`log_detail()`、`log_field()` 的參數裡（CI 會擋）
- handler 不直接呼叫 LLM／MCP，透過 `AppState` 拿 handle
- production 路徑不准 `unwrap()`；啟動時的 `expect` 要附說明
- 公開的 struct／fn 都要 `///`，模組要 `//!`；模組「是什麼」只寫在 `//!`，`docs/reference/modules/` 只寫落差與陷阱
- `config/` 要能整包掛成 volume：路徑相對於 config 檔，用 `--config` 指定，不假設固定路徑
- `config.toml` 的 `version = 1` 不准改
- `RUNTIME_ENABLED=false` 時只剩 `/health`、`/ready`、`/greeting`，prompt 路由回 503
- 改了行為就同步更新 `docs/reference/` 對應頁面與 `CHANGELOG.md`

## Git

- 正式 repo 是 `HDRenewables/lakehouse-agent`，base branch `main`，PR 進 `main`
- commit 用 conventional commits（`feat(scope): ...`）
- 版本號在 `Cargo.toml`，發版時同步 `CHANGELOG.md`

<!-- skill-commons:start (generated, do not edit; run onboard.sh) -->
本專案使用 **skill-commons** 開發流程框架(以 git submodule 掛載於 `.agent/skills/_shared/`)。

任何開發任務(PRD、技術 spec、QA 方案、功能實作、除錯、code review),**必須先讀取 `.agent/skills/_shared/skill-router/SKILL.md`**,並依其「任務類型判斷表」載入對應 skill,再開始動作。

session 開始時請先執行 `bash .agent/skills/_shared/bootstrap/check.sh` 確認 bootstrap 設定正確;若出現警告,依指示修正後再繼續。

domain 專屬模式(檔案組織、命名、API 慣例)見 `.agent/project-manifest.md` 指向的 domain skills。

<!-- skill-commons-stamp: b661d6a3d86c -->
<!-- skill-commons:end -->
