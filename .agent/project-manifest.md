## Project Identity

- `name`: `datacenter-agent`
- `type`: `Rust HTTP API Service / Analytics Agent`
- `description`: `透過 MCP 連接資料中心工具，搭配 OpenRouter 相容 LLM 回答自然語言查詢的 analytics agent`

## skill-commons bootstrap

- submodule_path: .agent/skills/_shared
- platforms: claude-code, codex
- delivery_mode: team-sprint
- capability_packs: optional

版本由 submodule gitlink 釘住（`git submodule status` 會印出 `git describe` 結果，目前為
`v0.10.0`），不另存版本號欄位以免與 gitlink 兩處不一致。
首次 clone 後、或 gitlink 變更後執行：

```bash
git submodule update --init .agent/skills/_shared
bash .agent/skills/_shared/bootstrap/onboard.sh
```

`AGENTS.md`、`.claude/` 與 `.codex/skills/` 由 `onboard.sh` 產生，不入版控。`CLAUDE.md` 入版控：專案說明寫在 skill-commons 區塊外，區塊內仍由 `onboard.sh` 更新。

## Skill Roots

- `shared_skills_root`: `.agent/skills/_shared`
- `project_skills_root`: `.agent/skills/project`

## Core Documents

- `guardrails`: `.agent/guardrails.md`
- `system_context`: `.agent/knowledge/system-context.md`
- `api_reference`: `docs/reference/index.md`
- `architecture_map`: `.agent/knowledge/system-context.md`

## Core Code Entrypoints

- `types_entry`: `src/model.rs`
- `api_client_entry`: `src/mcp_client.rs`, `src/llm_connector/client.rs`

## Paths

- `source_roots`: src, config
- `tests_root`: tests
- `test_glob`: tests/**/*.rs
- `work_root`: docs/work
- `docs_root`: docs
- `legacy_artifacts_root`: .agent/artifacts（僅剩 plan/2026-06-29-runtime-correctness/ 這份 retired 三件式 plan，狀態仍 active。歷史 QA artifact 已隨移植文件自 worktree 移除；取回：git show 817418c:docs/agent-runtime-rust-port/qa/input-pipeline-migration-2026-06-30/qa-report.md（該 commit 中已搬到新路徑，勿查舊 .agent 路徑）。新 work item 一律使用 docs/work）

## Stack

- `test_cmd`: cargo test
- `typecheck_cmd`: cargo check
- `lint_cmd`: cargo clippy -- -D warnings
- `framework`: axum 0.8 / tokio / rmcp
- `package_manager`: cargo
- `source_extensions`: rs, toml, json, md
- `has_ui`: false
- `has_api`: true
- `typed_contracts`: true
- `has_e2e`: false
- `build_cmd`: cargo build --release
- `format_cmd`: cargo fmt

## Git Workflow

- `base_branch`: `main`
- `remote`: `origin`
- `branch_pattern`: `codex/<description>`
- `ticket_pattern`: N/A
- `commit_format`: conventional commits
- `integration_flow`: PR -> `main`
- `sprint_tracking`: `false`

## Domain Skill Names

目前尚未建立 project-level domain skills。

## Domain Skill Readiness

- 狀態：未建立；若後續要把 Rust handler、runtime pipeline、eval runner 等重複實作模式沉澱成 project skills，需先從目前程式碼取樣並引用真實檔案。
