---
output: docs/work/mcp-per-env-routing/qa-report.md
stage: qa-report
slug: mcp-per-env-routing
---

# MCP 依 Falcon 環境分流 驗收報告

**Spec**: `spec.md` v1.3.1 · **PRD**: `prd.md` v1.2.1 · **QA plan**: `qa-plan.md`
**Capabilities**: `has_ui=false` · `has_api=true` · `typed_contracts=true` · `has_e2e=false`
**驗收日期**: 2026-12-11

## 1. Pre-flight Checklist

- [x] 編譯：`cargo build --all-targets` → 0 errors
- [x] Lint：`cargo fmt -- --check`、`cargo clippy --all-targets --all-features -- -D warnings` → clean
- [x] Coding rules：錯誤用 typed enum（`TopologyError`、`RouterError`）；secret 只從 env；log／audit 不含 URL

## 2. 測試執行

- `cargo test`（在 commit `0ae4589` 重新跑，不沿用舊結果）→ **715 passed / 0 failed**（lib 613）
- `cargo run --bin eval -- --pipeline-only` → 3/3
- `cargo run --bin eval -- --response --replay config/runtime/evals/replay-smoke.json` → 2/2
- `bash scripts/check-doc-links.sh`、`bash scripts/check-error-format.sh` → PASS
- 不連真實上游：MCP 用 in-process stub 與 `FakeMcpHttp`，LLM 用 `ScriptedChatCompletions`
- E2E（L5）：N/A（`has_e2e=false`）

## 3. AC 追溯（11/11 PASS）

| AC | 測試 | 狀態 |
|---|---|---|
| AC-001 rt 請求只打 rt 組 | `env_routing_an_rt_request_reaches_only_the_rt_variant`、`env_routing_the_sse_route_also_uses_the_rt_variant`、`each_variant_routes_to_its_own_upstream` | ✅ |
| AC-002 沒帶 host 用預設組 | `env_routing_a_request_without_a_host_uses_the_default_variant` | ✅ |
| AC-003 漏設 host 開機失敗 | `a_by_falcon_host_table_missing_an_allowed_host_is_rejected`、`a_router_missing_an_allowed_host_fails_assembly` | ✅ |
| AC-004 該組缺工具不改用別組 | `env_routing_a_missing_source_in_the_rt_variant_never_falls_back_to_the_default` | ✅ |
| AC-005 出貨 config 一組 | `shipped_config_resolves_to_one_variant`＋全套測試 | ✅ |
| AC-006 strict `/ready` 各組 | `env_routing_strict_ready_reports_every_variant` | ✅ |
| AC-007 停用環境 | `a_disabled_host_gets_a_variant_without_that_server`、`env_routing_strict_ready_ignores_servers_a_variant_does_not_declare` | ✅ |
| AC-008 allowlist 覆寫 | `a_listed_host_outside_the_allowlist_is_only_a_warning`、`variables_of_hosts_outside_the_allowlist_are_not_required` | ✅ |
| AC-009 log 帶 host | `env_routing_the_pipeline_logs_carry_the_falcon_host`、`env_routing_the_audit_records_name_the_falcon_host` | ✅ |
| AC-010 歡迎詞依環境 | `env_routing_greetings_come_from_the_callers_variant` | ✅ |
| AC-011 單組入口 | `single_variant_resolve_accepts_only_a_uniform_by_falcon_host_table`、`the_default_variant_entry_point_connects_only_the_default_host` | ✅ |

## 4. 錯誤與邊界

| ID | 測試 | 狀態 |
|---|---|---|
| ERR-001／TC-ERR01 漏設 host，訊息不含值 | `a_by_falcon_host_table_missing_an_allowed_host_is_rejected` | ✅ |
| ERR-004 宣告不明確 | `ambiguous_or_missing_endpoints_are_rejected` | ✅ |
| TC-B01 key 正規化後重複 | `keys_that_normalize_to_the_same_host_are_rejected` | ✅ |
| TC-B02 同一變數當 URL 又當 token | `a_variable_used_as_url_and_token_by_one_server_is_rejected` | ✅ |
| TC-B03 某 host 全部停用 | `a_host_with_no_server_left_is_rejected` | ✅ |
| TC-B04 相同端點合為一組 | `hosts_with_the_same_endpoints_share_one_variant` | ✅ |
| TC-B05 多組查不到 host | `an_unknown_host_gets_no_catalog_when_there_are_several_variants` | ✅ |
| TC-B06 單組任何 host | `a_single_variant_serves_any_host` | ✅ |

## 5. Mutation check

- 拿掉涵蓋檢查 → `MissingHostMapping` 測試失敗。
- 拿掉空組檢查 → `EmptyVariant` 測試失敗。
- `run_chat_stream` 改回 `tool_catalog()` → SSE 路由測試失敗。
- `/ready` 只看預設組（舊版）→ `env_routing_strict_ready_reports_every_variant` 失敗。

## 6. 殘留風險

- live eval 多組時退回預設組的分支沒有專屬測試（見 implement-report）。
- 實際分環境要等 DevOps 開好各環境的 MCP 路由，上線前用 `/ready?strict=true` 確認每組都 ready（見 [DevOps 配合說明](devops-guide.md)）。

## 7. 結論

**PASS**。可進入 release gate；push／PR 需使用者同意。
