# Implement Report：rt Falcon host 權限驗證

Execution Mode: `bug-fix`
Executed At: 2026-12-09 14:29 +08:00

## 現象與根因

- rt permissions API 回傳完整星舟與星星資料權限，但 Chief of Staff nodes 回傳空 capabilities。
- shipped Falcon allowlist 只有 dev / stage / prod；BFF 傳 rt host 時，runtime fail-closed 成 neutral greeting。

## 修正

- shipped `[identity].allowed_base_urls` 加入 `https://rt.hdre-eomc.com`。
- `.env.example` override 範例與授權參考文件同步加入 rt。
- 測試從 shipped config 實際建立 `FalconHosts`，驗證 `select(rt)` 成功且未知 host 仍 fail-closed。

## RED → GREEN → REFACTOR

- RED：`shipped_config_allows_rt_falcon_host` 0 passed / 1 failed，訊息為 `rt must be allowlisted`。
- GREEN：加入 rt host 後，rt provider selection 測試與既有 identity policy test 通過。
- REFACTOR：Astra review 後將重複 list membership 測試補強為 runtime `FalconHosts::select`。

## Review

- GPT-6.2 Astra 首輪指出：後端候選必須包含 multi-Falcon 前置 commit `3d13a3c`；只搬設定到 `origin/main` 無效。
- 已從 `3d13a3c` 建立乾淨 branch `codex/rt-falcon-host-release`，不含原工作目錄的 MCP refactor。
- Reviewer 另要求發布後確認 effective `FALCON_API_ALLOWED_BASE_URLS` 沒有覆蓋 rt；已列為 release gate。
- GPT-6.2 Astra 最終只讀 review：無 findings；token forwarding 前的 host validation 與 redirect deny 均保留。

## Execution Checklist

```text
Skill: implement
Executed At: 2026-12-09 14:38 +08:00
Files: config/config.toml, .env.example, README, src/config.rs, src/server/falcon.rs, 2 reference docs, work-item artifact
Report: docs/work/rt-falcon-host-allowlist/implement-report.md

Step 1: 環境與邊界 - PASS
  Evidence: bug-fix；live API 與 allowlist root cause；guardrails / manifest 已讀
Step 2: RED-GREEN-REFACTOR - PASS
  Evidence: RED 1 failed → GREEN；Astra finding 後補強 runtime host selection assertion
Step 3: 專案模式與完整驗證 - PASS
  Evidence: clean candidate 包含 3d13a3c；Astra 無 findings；cargo check / fmt / clippy / tests / docs 全通過

Gate:
  type-check: PASS（cargo check）
  lint: PASS（fmt + clippy）
  test: PASS（focused 1/1；library 343/343，整合測試全通過，live tests 依既有設定 ignored）
  UI mockup: N/A
```

## Security Preflight

- manifest-aware secret scan PASS（91 files；1 個既有 suppression）。
- auth review PASS：rt 為固定 HTTPS allowlist 項目，未知 host 仍 fail-closed，redirect 不跟隨。
- dependency audit：N/A（未變更 Cargo manifest 或 lockfile）。

## Documentation Impact

- `README.md`、`docs/reference/modules/server.md`、`docs/reference/endpoints/agent-stream.md`：多 Falcon 環境清單加入 rt。
