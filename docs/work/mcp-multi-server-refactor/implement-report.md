# Implement Report: mcp-multi-server-refactor

每個 task 一節。只記「跑了什麼、結果是什麼、誰審的」；設計在 [`refactor-plan.md`](refactor-plan.md)，
決定與偏離在 [`plan/journal.md`](plan/journal.md)。

測試在沙箱裡以 `CARGO_TARGET_DIR` 指到 repo 外的資料夾執行（repo 內 `target/` 的測試執行檔會
`Permission denied`）。新建的執行檔第一次執行偶爾仍被擋，重跑即過；下面記的都是重跑後的結果。

## T00-EVIDENCE

基底：`main` `7d6903c`（`Patch -> 0.6.1`），2026-12-04。

| 指令 | 結果 |
|---|---|
| `cargo test` | exit 0。lib 331 passed / 0 failed；`src/bin/eval.rs` 4 passed；整合測試 `deployment_contract` 1、`eval_cli` 1、`route_contract` 2、`runtime_contract` 4、`runtime_store_sqlite` 23、`ss_report_render` 4 passed；七個 live 測試與一支 doctest 為 ignored |
| `bash scripts/check-doc-links.sh` | `doc link gate: PASS（92 檔）` |
| `bash .agent/skills/_shared/scripts/work-items.sh check` | `work-item check passed: 7 valid` |
| `python3 .agent/skills/_shared/plan-sync/scripts/planctl.py check --plan-dir docs/work/mcp-multi-server-refactor/plan` | `"pass": true`，10 個 task、9 筆 journal 事件 |

與 `refactor-plan.md` 的出入：文件的基線是 spike 工作區的「lib 366 passed」；`main` 是 331。差的 35 支是
spike 未 commit 改動與 identity commit 帶來的，不在這個分支上。

基底核對（唯讀）：`main` 的 `src/mcp_client.rs` 是 198 行的單台版本，沒有路由表、沒有 `fan_out`、
沒有握手或列工具的逾時。洩漏點在 `main` 上的位置記在 [`plan/journal.md`](plan/journal.md)。
