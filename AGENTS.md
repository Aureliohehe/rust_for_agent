# AGENTS.md

本文件为 AI 编码代理在本仓库中工作时遵循的项目约定。

## 项目简介

`agentloom` 是基于 Rust（Edition 2024）实现的 Claude Code 风格 AI Agent 框架与终端客户端，兼容 OpenAI Chat Completions 协议，提供全屏 Ratatui TUI、行式 REPL、类型安全工具系统、权限与 Plan Mode、上下文压缩、JSONL 会话持久化、仓库级 Auto Memory、子代理、Skills、Hooks 与 MCP 客户端。

## 修改后提交与推送（默认工作流）

每次完成代码或文档修改后，按以下流程收尾：

1. **本地验证**：先运行并通过与改动相关的检查（完整检查命令见下节）。
2. **检查改动**：执行 `git status` 与 `git diff`，仅暂存本次任务相关的文件，不混入无关改动、构建产物或临时文件。
3. **提交 Commit**：使用 Conventional Commits 风格编写简洁明确的中文提交信息，例如：
   - `feat: 新增 ...`
   - `fix: 修复 ...`
   - `docs: 更新 ...`
   - `test: 补充 ...`
   - `refactor: 重构 ...`
   - `chore: 调整 ...`
4. **推送远程**：提交后执行 `git push origin main`，将 `main` 分支同步到 `origin`。
5. **异常处理**：若测试未通过或功能尚未完成，先修复或向用户说明阻塞原因，不要提交或推送未验证的半成品；禁止在未获用户明确授权时使用 `git push --force`。

## 构建、测试与检查命令

```bash
# 格式检查与自动格式化
cargo fmt --all -- --check
cargo fmt --all

# 静态检查（要求零警告）
cargo clippy --all-targets -- -D warnings

# 完整测试（内置 MockModel 与本地服务，无需真实 API Key）
cargo test --all-targets

# Release 构建
cargo build --release --locked

# 本地运行（TTY 默认进入全屏 TUI，--plain 使用行式 REPL）
cargo run
```

## 代码与架构约定

- **模块边界**：
  - `src/agent/`：Agent 主循环（`core.rs`）、上下文与压缩（`history.rs`）、快照回滚（`checkpoint.rs`）、会话（`session.rs`）、分层记忆、仓库级 Auto Memory 与 `@` 引用、Hooks、Skills、子代理、持久化 Shell。
  - `src/tools/`：`Tool` / `TypedTool` / `ToolContext`、注册表、权限管理、Diff 与内置工具；新增工具需准确标注 `ToolPermission::{ReadOnly, Write, Execute}`。
  - `src/llm/`：`ChatModel` 抽象、`OpenAiModel` SSE 解析、错误分类重试与并发限流。
  - `src/tui/` / `src/cli.rs` / `src/main.rs`：交互界面（`tui/mod.rs` 主循环、`tui/theme.rs` 配色、`tui/markdown.rs` Markdown 渲染）与 CLI 入口。
- **异步流写法**：在 `async_stream::try_stream!` 宏内部避免使用 let-chain，保持嵌套 `if` 写法。
- **跨平台路径**：`ToolContext` 会 canonicalize 路径（Windows 下带 `\\?\` 前缀），测试断言路径时需考虑该行为。
- **测试隔离**：测试使用临时目录作为工作区，并按需关闭 `load_memory` / `auto_memory` / `load_skills` / `load_mcp` / `load_hooks`，或将 `auto_memory_dir` 指向临时目录，避免读写宿主机配置。

## 安全与文档同步

- **敏感信息**：严禁提交 `.env`、API Key、Token 或私钥；新增环境变量时同步更新 `.env.example` 与 `README.md` 的环境变量表。
- **文档同步**：新增或调整功能、CLI 参数、斜杠命令、目录结构时，同步更新 `README.md` 对应章节。
