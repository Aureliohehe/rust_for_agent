<div align="center">

# AgentLoom (`agentloom`)

**基于 Rust 实现的 Claude Code 风格 AI Agent 框架与全屏终端客户端**

> 名字取 "loom（织机）" 之意：编排（Agent Loop）、Hooks、MCP 与子代理如经纬线般交织在一起。

[![Rust](https://img.shields.io/badge/Rust-1.85%2B%20Edition%202024-DEA584?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-3DA639.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux%20%7C%20macOS-555555)](Cargo.toml)
[![Async Runtime](https://img.shields.io/badge/Async-Tokio-000000?logo=tokio&logoColor=white)](https://tokio.rs/)

</div>

`agentloom` 是一个兼容 **OpenAI Chat Completions 协议** 的 AI Agent 框架与命令行工具。Agent 设计参考 **Claude / Claude Code** 的核心机制：流式 Agent 循环（Agent Loop）、类型安全工具调用、规则化权限与 Plan Mode、全屏 Ratatui TUI、文件检查点回滚（`/rewind`）、分层记忆、仓库级 Auto Memory 与 `@文件` 引用、上下文自动/被动压缩、JSONL 会话持久化、后台异步子代理、`SKILL.md` 渐进式技能加载、生命周期 Hooks，以及 MCP（stdio / Streamable HTTP）与 ToolSearch 延迟工具加载。

可接入任何兼容 OpenAI Chat Completions 的 API 端点（如 OpenAI、OpenRouter、DeepSeek、Kimi、vLLM 等），也可通过 `ChatModel` trait 替换为自定义模型实现。

---

## 目录

- [核心亮点](#核心亮点)
- [实际运行效果](#实际运行效果)
- [技术栈](#技术栈)
- [系统架构](#系统架构)
- [快速开始](#快速开始)
- [环境要求](#环境要求)
- [安装与配置](#安装与配置)
- [环境变量说明](#环境变量说明)
- [使用教程](#使用教程)
- [部署方案](#部署方案)
- [项目目录结构](#项目目录结构)
- [API 接口说明](#api-接口说明)
- [测试与开发指南](#测试与开发指南)
- [常见问题（FAQ）](#常见问题faq)
- [贡献指南](#贡献指南)
- [开源许可证](#开源许可证)

---

## 核心亮点

| 模块 | 能力说明 |
| --- | --- |
| **流式 Agent 循环** | 边接收边产出文本、推理过程（`reasoning_content` / `reasoning` / `thinking`）与工具调用；只读工具并发执行，写入/执行类工具串行执行；工具报错作为 `is_error` 结果反馈给模型自我纠正 |
| **类型安全工具体系** | 基于 `TypedTool` + `schemars` + `serde` 自动生成 JSON Schema；内置 Claude Code 风格工具，文件操作默认限制在工作区内 |
| **编辑安全与 Diff** | 强制先读后写（Read-before-Edit）、外部修改（mtime）检测、路径逃逸拦截，写入前自动创建快照并返回统一行级 Diff |
| **权限与 Plan Mode** | `ReadOnly` / `Plan` / `AcceptEdits` / `Auto` 四种模式；支持 `Deny > 会话允许 > Ask > Allow` 规则链（命令前缀与路径通配符）及异步人工审批回调 |
| **全屏 TUI 与行式 REPL** | Ratatui + Crossterm 全屏界面：流式渲染、Markdown 高亮（标题/加粗/行内代码/代码块）、红绿 Diff 底色、运行中 spinner 动画、圆角边框与统一配色主题、`/` 与 `@文件` 补全弹窗、`Esc`/`Ctrl+C` 中断、`y/n/a` 审批弹窗、鼠标滚轮翻页；非 TTY 环境自动回退行式 REPL |
| **检查点与回滚** | 每轮提问前自动创建检查点，`Write` / `Edit` 前备份原文件；`/rewind [steps]` 同时回滚文件改动与对话历史 |
| **上下文管理** | 按 ASCII / CJK 区分估算并用 API 真实 `prompt_tokens` 校准；超阈值自动压缩（Auto-Compact），遇到上下文溢出时自动执行 Micro-compact → Compact → 重试 |
| **分层记忆与 `@文件`** | 自动加载 `~/.claude/CLAUDE.md`、`~/.agentloom/CLAUDE.md` 及仓库链路上的 `CLAUDE.md` / `AGENTS.md`，支持 `@import` 递归导入与提示词 `@path` 附件展开（自动过滤敏感文件） |
| **仓库级 Auto Memory** | `MEMORY.md` 索引启动加载（最多 200 行 / 25 KB），主题 Markdown 按需读取；模型通过 `SaveMemory` / `ReadMemory` / `DeleteMemory` 自动维护用户偏好、反馈、项目上下文与外部引用 |
| **子代理与后台任务** | `Task` 派生独立上下文子代理（`explore` / `general` / 自定义），支持 `run_in_background` 异步执行、`TaskOutput` 查询与 `TaskStop` 独立取消 |
| **持久化 Shell** | `Bash` 默认在跨平台持久化 Shell 中运行（保留 `cd` 与环境变量），支持超时、取消与后台运行（`BashOutput` / `KillShell`） |
| **生态兼容** | 自动发现 `.claude/` 下的 Skills、自定义子代理、斜杠命令、Hooks 与 MCP 配置；MCP 支持 stdio 与 Streamable HTTP；工具数超阈值时自动启用 ToolSearch |
| **会话持久化与重试** | JSONL 事件溯源会话（支持压缩/清理/回滚重放与断点恢复）；全局信号量限流 + `backon` 指数退避，按错误类型精确决定是否重试 |

---

## 实际运行效果

> 以下截图均在真实 Windows 终端中启动编译后的 `agentloom` 二进制捕获。为在无真实 API Key 的环境下验证完整闭环，模型端指向本地 OpenAI 兼容 SSE 测试服务；图中的 `Read`、`Edit`、`Bash (cargo test)`、Diff 渲染、权限审批、`/rewind` 文件恢复与测试统计均为程序真实执行结果。

### 1. 全屏 TUI：流式推理、工具调用、Diff 高亮与命令执行

![全屏 TUI 会话](docs/images/tui-session.png)

### 2. 危险操作人工审批弹窗（`y` 允许一次 / `a` 会话总是允许 / `n` 拒绝）

![工具审批弹窗](docs/images/tui-approval.png)

### 3. `/` 斜杠命令自动补全与 `@文件` 引用

![斜杠命令补全](docs/images/tui-commands.png)

### 4. `/rewind` 一键回滚文件改动与对话历史

![检查点回滚](docs/images/tui-rewind.png)

### 5. 行式 REPL（`--plain` / 非 TTY 自动回退）

![行式 REPL](docs/images/cli-repl.png)

### 6. 完整测试套件运行结果（64 passed, 0 failed）

![cargo test 运行结果](docs/images/cargo-test.png)

---

## 技术栈

| 依赖 | 用途 |
| --- | --- |
| [tokio](https://crates.io/crates/tokio) | 异步运行时、进程管理、信号与通道 |
| [ratatui](https://crates.io/crates/ratatui) / [crossterm](https://crates.io/crates/crossterm) | 全屏终端 UI 渲染与跨平台键鼠事件流 |
| [async-openai](https://crates.io/crates/async-openai) | OpenAI Chat Completions 请求/响应类型与客户端配置 |
| [reqwest](https://crates.io/crates/reqwest) | 自解析 SSE 流（提取推理增量）与 MCP Streamable HTTP 传输（rustls） |
| [serde](https://crates.io/crates/serde) / [serde_json](https://crates.io/crates/serde_json) | 消息、工具参数、JSONL 会话与配置序列化 |
| [schemars](https://crates.io/crates/schemars) | 从 Rust 结构体自动生成工具参数 JSON Schema |
| [async-stream](https://crates.io/crates/async-stream) / [futures](https://crates.io/crates/futures) | `AgentEvent` 流与并发工具执行 |
| [backon](https://crates.io/crates/backon) | 可恢复错误的指数退避重试 |
| [regex](https://crates.io/crates/regex) | `Grep` 正则搜索与 Hooks `matcher` 匹配 |
| [anyhow](https://crates.io/crates/anyhow) / [tracing](https://crates.io/crates/tracing) / [dotenvy](https://crates.io/crates/dotenvy) | 错误处理、日志与 `.env` 加载 |

---

## 系统架构

```mermaid
flowchart TB
    subgraph Entry["入口与交互层"]
        Main["main.rs<br/>CLI 参数 / 单次任务模式"]
        TUI["tui/<br/>Ratatui + Crossterm 全屏 TUI<br/>theme 配色 · markdown 渲染"]
        REPL["cli.rs<br/>行式 REPL / 斜杠命令 / 终端审批"]
        Cancel["cancel.rs<br/>CancellationToken 统一取消"]
    end

    subgraph Core["Agent 核心层 (src/agent/)"]
        Loop["core.rs<br/>Agent Loop / 并发工具调度 / 溢出恢复"]
        History["history.rs<br/>用量校准 Token 估算<br/>Auto-Compact / Micro-compact"]
        Checkpoint["checkpoint.rs<br/>文件快照与 /rewind"]
        Session["session.rs<br/>JSONL 事件溯源与恢复"]
        Context["memory.rs · auto_memory.rs · mentions.rs<br/>分层记忆 / Auto Memory / @文件展开"]
        Ext["hooks.rs · skills.rs<br/>agents.rs · commands.rs · subagent.rs<br/>生命周期钩子 / 技能 / 自定义扩展 / 子代理"]
    end

    subgraph Tools["工具与权限层 (src/tools/)"]
        Registry["ToolRegistry<br/>Schema 导出 / 分发执行"]
        Perm["PermissionManager<br/>ReadOnly / Plan / AcceptEdits / Auto<br/>规则链 + ToolApprover"]
        Builtin["内置工具<br/>Read · Write · Edit · Glob · Grep<br/>Bash · BashOutput · KillShell<br/>Task · TaskOutput · TaskStop<br/>TodoList · Skill · ToolSearch · ExitPlanMode<br/>SaveMemory · ReadMemory · DeleteMemory"]
        Search["ToolSearch<br/>扩展工具按需激活"]
    end

    subgraph LLM["模型接入层 (src/llm/)"]
        Trait["ChatModel Trait"]
        OpenAI["OpenAiModel<br/>SSE 流式解析 / Reasoning 提取"]
        Retry["retry.rs + semaphore.rs<br/>错误分类重试 / 全局并发限流"]
    end

    subgraph External["外部服务与协议"]
        API["OpenAI 兼容 API<br/>(OpenAI / OpenRouter / DeepSeek / Kimi / vLLM)"]
        MCP["src/mcp.rs<br/>MCP stdio / Streamable HTTP"]
        Disk["本地文件系统<br/>~/.agentloom/sessions · .claude/ · .mcp.json"]
    end

    Main --> TUI
    Main --> REPL
    Main --> Loop
    TUI --> Loop
    REPL --> Loop
    Cancel -.中断.-> Loop
    Loop --> History
    Loop --> Checkpoint
    Loop --> Session
    Loop --> Context
    Loop --> Ext
    Loop --> Registry
    Registry --> Perm
    Perm --> Builtin
    Perm --> Search
    Loop --> Trait
    Trait --> OpenAI
    OpenAI --> Retry
    Retry --> API
    Registry <-->|"mcp__server__tool"| MCP
    Session --> Disk
    Context --> Disk
    Ext --> Disk
```

**单轮 Agent 循环流程**：

1. `run_stream` 触发 `UserPromptSubmit` Hooks 与 `@文件` 展开，写入用户消息与轮前检查点。
2. 携带对话历史与激活的工具 Schema 请求模型（受全局信号量限流与错误分类重试保护）。
3. 流式产出 `ReasoningDelta` / `TextDelta` / `ToolCall`；若发生上下文溢出，先 Micro-compact 再 Compact 后自动重试。
4. 无工具调用时触发 `Stop` Hooks（若被拦截则继续循环，受 `max_turns` 保护），产出 `Done` 结束。
5. 有工具调用时，经 `PreToolUse` Hooks 与 `PermissionManager`（含人工审批）分发执行：只读工具并发、写/执行工具串行；`PostToolUse` Hooks 追加反馈，结果回填历史进入下一轮。

---

## 快速开始

```bash
# 1. 克隆仓库
git clone <your-repo-url>
cd rust_for_agent

# 2. 配置 API 端点与密钥
cp .env.example .env
# Windows PowerShell 可使用：Copy-Item .env.example .env
# 编辑 .env，填入 OPENAI_BASE_URL、OPENAI_API_KEY，并按需设置 AGENT_MODEL

# 3. 启动（终端 TTY 下默认进入全屏 TUI）
cargo run --release

# 单次任务模式（支持 @文件 引用）
cargo run --release -- "查看 @src/lib.rs 并总结 llm 模块的功能"
```

---

## 环境要求

| 依赖项 | 要求 | 说明 |
| --- | --- | --- |
| **Rust 工具链** | **1.85.0+**（Edition 2024） | 本项目在 `rustc 1.94.1` / `cargo 1.94.1` 上开发与验证 |
| **操作系统** | Windows 10/11、Linux、macOS | 已在 Windows 11 上完成构建、TUI、持久化 Shell 与测试验证 |
| **模型服务** | 兼容 OpenAI Chat Completions 的 API | 需支持流式（`stream: true`）与 Function/Tool Calling |
| **终端** | 支持 ANSI / VT 的终端 | 推荐 Windows Terminal、PowerShell、bash、zsh；非 TTY 自动回退行式 REPL |
| **可选外部命令** | `python`、`node` / `npx`、`cargo` 等 | 仅当 MCP stdio 服务、Hooks 脚本或测试需要时安装 |
| **可选容器化** | Docker 20.10+ | 用于容器化构建与运行 |

> 运行 `cargo test --all-targets` **不需要** API Key，也不需要外部模型服务。

---

## 安装与配置

### 方式一：源码构建（推荐）

```bash
cargo build --release --locked
# 产物位置：
#   Linux / macOS: target/release/agentloom
#   Windows:       target/release/agentloom.exe
```

### 方式二：安装到 Cargo 全局 Bin 目录

```bash
cargo install --path . --locked
# 安装后可全局调用（确保 ~/.cargo/bin 已加入 PATH）
agentloom --help
```

### 方式三：作为 Rust 库集成

在你的 `Cargo.toml` 中添加：

```toml
[dependencies]
agentloom = { path = "/path/to/rust_for_agent" }
tokio = { version = "1", features = ["full"] }
futures = "0.3"
```

### 配置文件加载约定

项目会自动发现并兼容 Claude Code 的目录约定（同名配置项目级优先于用户级）：

| 能力 | 自动加载路径 | 关闭方式 |
| --- | --- | --- |
| 环境变量 | 当前目录 `.env` | 不创建 `.env`，直接设置系统环境变量 |
| 分层记忆 | `~/.claude/CLAUDE.md`、`~/.agentloom/CLAUDE.md`、Git 根目录到当前目录链路上的 `CLAUDE.md` / `AGENTS.md` | `AGENT_LOAD_MEMORY=0` |
| Auto Memory | `~/.agentloom/projects/<目录slug>-<hash>/memory/MEMORY.md` 与主题 `.md` 文件；同一仓库子目录及关联 worktree 共享 | `AGENT_AUTO_MEMORY=0` |
| MCP 服务 | `~/.agentloom/mcp.json`、`~/.claude/mcp.json`、`<git-root>/.mcp.json`、`<git-root>/.claude/mcp.json`、`<cwd>/.mcp.json` | `AGENT_LOAD_MCP=0` |
| 生命周期 Hooks | `~/.claude/settings.json`、`~/.agentloom/settings.json`、`.claude/settings.json`、`.claude/settings.local.json`、`.agentloom/settings.json` | `AGENT_LOAD_HOOKS=0` |
| Skills 技能 | 用户级与项目链路上的 `.claude/skills`、`.agents/skills`、`.agentloom/skills` 下的 `SKILL.md` | `AGENT_LOAD_SKILLS=0` |
| 自定义子代理 | `~/.claude/agents/*.md`、`.claude/agents/*.md` | 移除对应 `.md` 文件 |
| 自定义斜杠命令 | `~/.claude/commands/*.md`、`.claude/commands/*.md`（子目录映射为 `/namespace:cmd`） | 移除对应 `.md` 文件 |
| 会话持久化 | `~/.agentloom/sessions/<目录slug>-<hash>/<session_id>.jsonl` | `--no-session` 或修改 `AGENT_SESSION_DIR` |

---

## 环境变量说明

CLI 启动时会通过 `dotenvy` 自动读取当前目录的 `.env`（系统环境变量优先）。

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `OPENAI_BASE_URL` | `https://api.openai.com/v1` | OpenAI 兼容 API 基础地址（如 `https://openrouter.ai/api/v1`） |
| `OPENAI_API_KEY` | - | API 密钥（**请勿提交真实密钥到仓库**） |
| `AGENT_MODEL` | `liquid/lfm-2.5-2.6b:free` | 默认模型名称（对应 `src/constant.rs` 中的 `LIQUID_LFM_2`） |
| `AGENT_MAX_CONCURRENCY` | `3` | 全局并发模型请求上限（`<= 0` 时回退为 3） |
| `AGENT_MAX_TURNS` | `25` | 单次任务最大 Agent 循环轮数 |
| `AGENT_COMPACT_THRESHOLD` | `60000` | 触发自动上下文压缩的估算 Token 阈值（`0` 表示关闭自动压缩） |
| `AGENT_LOAD_MEMORY` | `true` | 是否加载分层记忆文件（`0` / `false` / `off` 关闭） |
| `AGENT_AUTO_MEMORY` | `true` | 是否启用仓库级 Auto Memory 及三个记忆工具（`0` / `false` / `off` 关闭） |
| `AGENT_AUTO_MEMORY_DIR` | `~/.agentloom/projects/<目录slug>-<hash>/memory` | 自定义 Auto Memory 存储目录，支持 `~/`，建议使用绝对路径 |
| `AGENT_SESSION_DIR` | `~/.agentloom/sessions` | JSONL 会话持久化根目录 |
| `AGENT_LOAD_SKILLS` | `true` | 是否发现 `SKILL.md` 技能（`0` / `false` / `off` 关闭） |
| `AGENT_LOAD_MCP` | `true` | 是否加载 MCP 配置（`0` / `false` / `off` 关闭） |
| `AGENT_PLAN_FILE` | `~/.agentloom/plans/<目录slug>-<hash>/current-plan.md` | Plan Mode 下唯一允许编辑的计划文件路径 |
| `AGENT_PERMISSION_MODE` | `auto` | 初始权限模式：`auto` / `accept_edits` / `read_only` / `plan` |
| `AGENT_PERMISSION_RULES` | - | 分号分隔的权限规则，如 `deny:Bash(rm -rf:*);allow:Bash(cargo test:*)` |
| `AGENT_SHELL` | 未设置（Windows 使用持久化 `cmd`，Unix 使用持久化 `sh`） | 设置后（如 `bash -c`）改用一次性 Shell 执行命令 |
| `AGENT_LOAD_HOOKS` | `true` | 是否加载 `settings.json` 中的生命周期 Hooks（`0` / `false` / `off` 关闭） |
| `AGENT_TOOL_SEARCH_THRESHOLD` | `25` | 工具总数超过该阈值时启用 ToolSearch 延迟加载（`0` 表示关闭） |

---

## 使用教程

### 1. CLI 启动参数

```text
Usage: agentloom [OPTIONS] [PROMPT]

Options:
  --resume, -r [ID]  按会话 ID 或前缀恢复会话（省略 ID 时恢复最近一次）
  --continue, -c     恢复当前目录最近一次会话
  --no-session       本次运行不写入会话文件
  --plain            使用行式 REPL 而非全屏 TUI
  --tui              强制尝试全屏 TUI（默认在 stdin/stdout 均为 TTY 时自动启用）
  --help, -h         显示帮助信息
```

- **交互模式**：不带 `[PROMPT]` 启动。TTY 下进入全屏 TUI；管道/重定向或指定 `--plain` 时进入行式 REPL。
- **单次任务模式**：带上 `[PROMPT]` 直接执行并流式输出到终端，结束后退出，适合脚本与 CI 调用。

### 2. 全屏 TUI 快捷键

| 按键 | 功能 |
| --- | --- |
| `Enter` | 发送当前输入 |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+J` | 输入框内换行 |
| `/` | 弹出内置与自定义斜杠命令补全（`↑`/`↓` 选择，`Tab` 填入） |
| `@` | 弹出工作区文件路径补全；也可直接输入 `@src/main.rs` 或 `@"path with spaces.txt"` |
| `Ctrl+K` / `Ctrl+U` | 删除至行尾 / 删除至行首 |
| `Esc` | 关闭补全弹窗；Agent 运行中立即中断当前轮次 |
| `Ctrl+C` | 运行中中断当前轮次；有输入时清空输入框；空闲且输入为空时退出 |
| `Ctrl+D` | 输入为空时退出 |
| `PageUp` / `PageDown` / 鼠标滚轮 | 翻阅历史对话 |
| `y` / `a` / `n`（或 `Esc`） | 审批弹窗：允许一次 / 本会话总是允许 / 拒绝 |

### 3. 斜杠命令

在 TUI 或行式 REPL 中输入 `/help` 可随时查看：

| 命令 | 说明 |
| --- | --- |
| `/help`（`/h`） | 显示帮助与快捷键 |
| `/clear` | 清空对话历史与文件读取状态 |
| `/compact` | 立即总结早期对话以释放上下文 |
| `/model [name]` | 查看或切换当前模型 |
| `/plan` | 进入 Plan Mode（只读 + 计划文件 + `ExitPlanMode` 审批） |
| `/permissions [mode]`（`/perm`） | 查看或切换 `read_only` / `plan` / `accept_edits` / `auto` |
| `/tools` | 列出当前已注册工具 |
| `/skills` | 列出已发现的 `SKILL.md` 技能 |
| `/mcp` | 查看 MCP 服务器连接状态与工具数 |
| `/hooks` | 查看已加载的生命周期 Hooks 来源 |
| `/commands` | 列出自定义斜杠命令 |
| `/agents` | 列出自定义子代理类型 |
| `/tasks` | 列出后台子代理任务 |
| `/status` | 查看模型、权限模式、会话 ID、记忆文件数、Auto Memory 路径与估算 Token |
| `/sessions` | 列出当前目录最近的持久化会话 |
| `/resume [id]` | 恢复指定 ID/前缀（或最近一次）会话 |
| `/checkpoints` | 查看最近 20 个轮前检查点 |
| `/rewind [steps]` | 回滚 N 个检查点的文件改动与对话历史（默认 1 步） |
| `/exit`（`/quit` / `/q`） | 退出程序 |

### 4. 内置工具一览

| 工具 | 权限级别 | 说明 |
| --- | --- | --- |
| `Read` | `ReadOnly` | 带行号分页读取文件（`offset` / `limit`），登记文件读取状态 |
| `Glob` | `ReadOnly` | 按 `*` / `**` / `?` 查找文件，自动跳过 `.git`、`target`、`node_modules` |
| `Grep` | `ReadOnly` | 基于 `regex` 的正则内容搜索，支持文件过滤、忽略大小写与上下文行 |
| `TodoList` | `ReadOnly` | 维护结构化任务清单（最多一个 `in_progress`） |
| `Task` / `TaskOutput` / `TaskStop` | `ReadOnly` | 派生独立上下文子代理、查询后台任务结果、独立取消后台任务 |
| `Skill` | `ReadOnly` | 按需加载 `SKILL.md` 完整指令正文 |
| `ReadMemory` | `ReadOnly` | 按主题名读取 Auto Memory 正文 |
| `SaveMemory` / `DeleteMemory` | `Write` | 新增、追加、覆盖或删除 Auto Memory，并同步维护 `MEMORY.md` 索引 |
| `ToolSearch` | `ReadOnly` | 关键词搜索或 `select:name1,name2` 激活延迟加载的扩展工具 |
| `ExitPlanMode` | `ReadOnly`* | Plan Mode 下提交计划供用户审批，批准后恢复原权限模式 |
| `Write` | `Write` | 新建文件；覆盖已有文件前必须先 `Read`，自动快照并输出 Diff |
| `Edit` | `Write` | 精确字符串替换；强制先读后写与 mtime 校验，自动快照并输出 Diff |
| `Bash` | `Execute` | 持久化 Shell 执行命令，支持超时、取消与 `run_in_background` |
| `BashOutput` / `KillShell` | `ReadOnly` | 查询后台 Shell 实时/最终输出、终止后台 Shell |

### 5. 权限模式与规则语法

- **`ReadOnly`**：仅允许只读工具，适合代码审查与只读探索。
- **`Plan`**：仅允许只读工具与读写指定计划文件；模型调用 `ExitPlanMode` 经用户批准后自动恢复到进入前的模式。
- **`AcceptEdits`**：自动放行文件读写；`Bash` 命令需要人工审批（无审批器时拒绝）。
- **`Auto`（默认）**：只读工具直接放行；写文件与 `Bash` 在配置了审批器时逐次询问，无审批器时放行。

规则按 **`Deny` > 会话内总是允许 > `Ask` > `Allow`** 顺序匹配：

```bash
# .env 配置示例：禁止危险删除，自动放行 cargo 测试与源码读取
AGENT_PERMISSION_RULES=deny:Bash(rm -rf:*);allow:Bash(cargo test:*);allow:Read
```

### 6. MCP 服务器配置

在项目根目录创建 `.mcp.json`（格式与 Claude Code 一致）：

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]
    },
    "remote-api": {
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer <your-token>" }
    }
  }
}
```

工具以 `mcp__<server>__<tool>` 命名注册；`annotations.readOnlyHint=true` 的工具自动标记为只读。工具总数超过 `AGENT_TOOL_SEARCH_THRESHOLD`（默认 25）时，模型会通过 `ToolSearch` 按需激活 MCP 工具。

### 7. 生命周期 Hooks

在 `.claude/settings.json` 或 `.agentloom/settings.json` 中配置（兼容 Claude Code 格式）：

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [{ "type": "command", "command": "python check_cmd.py", "timeout": 10 }]
      }
    ],
    "UserPromptSubmit": [
      {
        "hooks": [{ "type": "command", "command": "python inject_context.py" }]
      }
    ]
  }
}
```

- 支持事件：`PreToolUse`、`PostToolUse`、`UserPromptSubmit`、`PreCompact`、`Stop`。
- 钩子通过 **stdin** 接收 JSON 负载（含 `session_id`、`cwd`、`hook_event_name`、`tool_name`、`tool_input` 等）。
- 退出码 `2` 表示拦截并将 stderr 反馈给模型；也可输出 JSON 使用 `permissionDecision`（`allow` / `deny` / `ask`）、`additionalContext` 或 `decision: "block"`。

### 8. 自定义子代理与斜杠命令

- **子代理**：在 `.claude/agents/reviewer.md` 中编写带 Frontmatter（`name`、`description`、`tools`、`model`）的 Markdown 文件，即可在 `Task` 工具中通过 `subagent_type="reviewer"` 调用。
- **斜杠命令**：在 `.claude/commands/review.md` 中编写提示词模板，支持 `$ARGUMENTS` 与 `$1`、`$2` 位置参数；在 TUI/REPL 中输入 `/review src/main.rs` 即可展开执行。

### 9. 作为 Rust 库使用

以下示例演示如何注册自定义工具并流式运行 Agent（完整可运行代码见 [`examples/agent_chat.rs`](examples/agent_chat.rs)）：

```rust
use agentloom::{
    agent::{Agent, AgentConfig, AgentEvent},
    tools::{PermissionMode, ToolPermission, ToolRegistry, TypedTool},
};
use futures::StreamExt;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
struct WeatherParams {
    #[schemars(description = "City name, e.g. Shanghai")]
    city: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();

    let weather_tool = TypedTool::new(
        "GetWeather",
        "Get the current weather for a given city",
        ToolPermission::ReadOnly,
        |params: WeatherParams, _ctx| async move {
            Ok(format!("The weather in {} is sunny, 24°C.", params.city))
        },
    );

    let mut tools = ToolRegistry::new().with_builtin_tools();
    tools.register(weather_tool);

    let mut config = AgentConfig::from_env();
    config.permission_mode = PermissionMode::ReadOnly;
    let mut agent = Agent::with_model(
        std::sync::Arc::new(agentloom::llm::model::OpenAiModel::from_env()),
        config,
        tools,
    )?;

    let stream = agent.run_stream("上海天气如何？");
    futures::pin_mut!(stream);
    while let Some(event) = stream.next().await {
        match event? {
            AgentEvent::TextDelta(text) => print!("{text}"),
            AgentEvent::ToolCall { name, arguments, .. } => println!("\n[call] {name} {arguments}"),
            AgentEvent::Done { final_text, .. } => println!("\n\nFinal:\n{final_text}"),
            _ => {}
        }
    }
    Ok(())
}
```

运行仓库自带示例：

```bash
cargo run --example agent_chat -- "上海天气怎么样？"
cargo run --example stream_chat
```

---

## 部署方案

`agentloom` 是**本地 CLI/TUI 工具与 Rust 库**，不监听网络端口、不依赖数据库，因此**无需数据库初始化、反向代理或服务端 HTTPS 配置**。部署的核心是分发二进制并安全配置 API 密钥。

### 1. 本地开发环境

```bash
cargo build
cargo test --all-targets
cargo run -- --plain   # 或直接 cargo run 进入 TUI
```

### 2. 生产环境 / 云服务器（Linux）

在构建机或服务器上编译 Release 二进制并安装到系统路径：

```bash
cargo build --release --locked
sudo install -m 755 target/release/agentloom /usr/local/bin/agentloom

# 无桌面/SSH 非交互环境建议使用行式 REPL 或单次任务模式（全屏 TUI 需要 TTY，可配合 ssh -t）
agentloom --plain
agentloom --no-session "总结当前目录下的 README.md"
```

**密钥安全建议**：
- 不要将 `.env` 提交到 Git（已在 `.gitignore` 中忽略）。
- 服务器上若使用 `.env` 文件，请设置 `chmod 600 .env`；更推荐通过进程管理器（systemd `EnvironmentFile=`）或云密钥服务注入环境变量。
- 无人工值守的自动化任务建议显式设置 `AGENT_PERMISSION_MODE=read_only` 或通过 `AGENT_PERMISSION_RULES` 拒绝危险命令。

### 3. Docker 部署

仓库根目录提供了多阶段构建的 [`Dockerfile`](Dockerfile)（`rust:1-slim-bookworm` 构建 + `debian:bookworm-slim` 运行，内置 CA 证书，以非 root 用户 `agent` 运行）：

```bash
# 构建镜像
docker build -t agentloom:0.1.0 -t agentloom:latest .

# 验证安装
docker run --rm agentloom:latest --help

# 单次任务（挂载当前目录到 /workspace 并传入 .env）
docker run --rm \
  -v "$PWD:/workspace" \
  --env-file .env \
  agentloom:latest --no-session "列出当前目录的文件并总结项目结构"

# 交互式会话（-it 分配 TTY；Windows PowerShell 可将 $PWD 替换为 ${PWD}）
docker run --rm -it \
  -v "$PWD:/workspace" \
  --env-file .env \
  agentloom:latest --plain
```

> 运行镜像为精简的 `debian:bookworm-slim`，默认仅包含 `agentloom` 二进制与 CA 证书，**不内置 `cargo`、`python`、`node`/`npx`**。若 Agent 需要在容器内通过 `Bash` 调用这些工具链（或运行 stdio MCP 服务），请基于运行阶段额外安装对应工具，或将 MCP 服务配置为 Streamable HTTP（`url`）模式。

### 4. 跨平台构建

标准 Rust target 交叉编译（需预先安装对应 target 与链接器，未逐一验证所有交叉工具链）：

```bash
rustup target add x86_64-unknown-linux-musl
cargo build --release --locked --target x86_64-unknown-linux-musl
```

---

## 项目目录结构

```text
.
├── Cargo.toml                 # 包配置与依赖清单
├── Cargo.lock                 # 锁定依赖版本
├── Dockerfile                 # 多阶段 Docker 构建（非 root 运行）
├── .dockerignore              # Docker 构建上下文忽略规则
├── .env.example               # 环境变量配置模板
├── LICENSE                    # MIT 开源许可证
├── AGENTS.md                  # AI 编码代理工作约定（验证、提交与推送流程）
├── README.md                  # 项目文档
├── docs/
│   └── images/                # 真实运行截图
├── examples/
│   ├── agent_chat.rs          # 自定义工具 + 只读权限 Agent 示例
│   └── stream_chat.rs         # 并发流式问答示例
├── src/
│   ├── main.rs                # CLI 入口：TTY 进入 TUI（--plain 回退 REPL），带参单次执行
│   ├── lib.rs                 # 库入口
│   ├── tui/                   # 全屏 TUI（mod 主循环 · theme 配色 · markdown 渲染）
│   ├── cli.rs                 # 行式 REPL、斜杠命令与终端审批
│   ├── cancel.rs              # CancellationToken（流式 / 重试 / 子进程取消）
│   ├── constant.rs            # 预定义模型常量
│   ├── mcp.rs                 # MCP 客户端（stdio / Streamable HTTP / JSON-RPC 2.0）
│   ├── agent.rs               # Agent 模块导出
│   ├── agent/
│   │   ├── core.rs            # Agent 主循环、并发工具调度、溢出恢复
│   │   ├── config.rs          # AgentConfig 与默认系统提示词
│   │   ├── event.rs           # AgentEvent / AgentRunResult / TokenUsage
│   │   ├── accumulator.rs     # 流式分片聚合（文本 + tool_calls）
│   │   ├── history.rs         # 用量校准 Token 估算、Micro-compact 与自动压缩
│   │   ├── checkpoint.rs      # 文件快照检查点与 /rewind 回滚
│   │   ├── hooks.rs           # 生命周期 Hooks
│   │   ├── shell.rs           # 跨平台持久化 Shell
│   │   ├── agents.rs          # .claude/agents/*.md 自定义子代理
│   │   ├── commands.rs        # .claude/commands/*.md 自定义斜杠命令
│   │   ├── memory.rs          # 分层记忆加载与 @import
│   │   ├── auto_memory.rs     # 仓库级 Auto Memory、索引截断与主题文件维护
│   │   ├── mentions.rs        # 提示词 @文件 / @目录 展开
│   │   ├── session.rs         # JSONL 会话持久化与恢复
│   │   ├── skills.rs          # SKILL.md 技能发现与渐进加载
│   │   └── subagent.rs        # Task 子代理与后台任务注册表
│   ├── tools.rs               # 工具模块导出
│   ├── tools/
│   │   ├── tool.rs            # Tool / TypedTool / ToolContext / 文件状态
│   │   ├── registry.rs        # ToolRegistry（权限与 Hooks 分发执行）
│   │   ├── tool_search.rs     # ToolSearch 延迟工具索引
│   │   ├── permission.rs      # 权限规则、Plan Mode 与 ToolApprover
│   │   ├── diff.rs            # 统一行级 Diff 生成器
│   │   └── builtin/           # 内置工具实现
│   ├── llm.rs                 # LLM 模块声明
│   ├── llm/
│   │   ├── client.rs          # 复用的 async-openai Client
│   │   ├── model.rs           # ChatModel / OpenAiModel / SSE 推理流解析
│   │   ├── retry.rs           # 上下文溢出识别与可重试错误分类
│   │   ├── complete.rs        # 普通对话补全
│   │   ├── stream.rs          # 流式输出
│   │   ├── structured.rs      # 基于 JSON Schema 的结构化输出
│   │   └── semaphore.rs       # 全局并发信号量
│   └── models/
│       └── action_plan.rs     # ActionPlan 结构化输出示例模型
└── tests/
    ├── agent_integration.rs   # 基于 MockModel 的端到端 Agent 测试
    ├── tier1_features.rs      # Grep / 编辑保护 / 权限审批 / 取消 / REPL
    ├── tier2_features.rs      # 分层记忆 / Auto Memory / @引用 / 溢出恢复 / 重试 / 会话恢复
    ├── tier3_features.rs      # Skills / MCP stdio / 后台子代理 / Plan Mode
    └── tier4_features.rs      # 推理流 / 用量校准 / 后台 Shell / 回滚 / Hooks / MCP HTTP / ToolSearch / TUI
```

---

## API 接口说明

本项目不提供 HTTP 服务端接口，对外 API 分为 **CLI 接口** 与 **Rust 库接口**。

### 1. Rust 库核心类型

| 类型 / 模块 | 关键签名与用途 |
| --- | --- |
| `agent::Agent` | `Agent::new(config)`、`Agent::with_model(model, config, tools)`、`run(prompt)`、`run_stream(prompt)`、`run_stream_with_cancel(prompt, token)`、`rewind(steps)`、`compact_now()`、`resume_session(path)`、`connect_configured_mcp()` |
| `agent::AgentConfig` | `AgentConfig::from_env()` / `AgentConfig::new(model)`；可配置 `model`、`system_prompt`、`max_turns`、`max_tokens`、`temperature`、`working_dir`、`permission_mode`、`permission_rules`、`approver`、`compact_threshold_tokens`、`keep_recent_messages`、`retry_times`、`auto_memory`、`auto_memory_dir` 等 |
| `agent::AutoMemoryStore` | 仓库级自动记忆存储；`load_index()` 加载受限索引，`read()` 读取主题，`save()` 追加或覆盖并更新索引，`delete()` 删除主题 |
| `agent::AgentEvent` | `TurnStart`、`ReasoningDelta(String)`、`TextDelta(String)`、`ToolCall { id, name, arguments }`、`ToolResult { id, name, output }`、`MentionsAttached`、`Compacted`、`TurnEnd`、`Done { final_text, total_turns, total_usage }` |
| `llm::model::ChatModel` | `create`、`create_stream`、`create_stream_events`（默认实现）；实现该 trait 即可接入非 OpenAI 模型或测试 `MockModel` |
| `tools::ToolRegistry` | `ToolRegistry::new().with_builtin_tools()`、`register(tool)`、`execute(name, args, ctx)` |
| `tools::TypedTool` | `TypedTool::new(name, description, ToolPermission, handler)`；`P: DeserializeOwned + JsonSchema`，`handler: Fn(P, ToolContext) -> Future<Output = anyhow::Result<String>>` |
| `tools::PermissionRule` | `PermissionRule::allow / ask / deny(tool, pattern)`、`PermissionRule::new(RuleEffect, tool, pattern)` |
| `tools::ToolApprover` | `ToolApprover::new(|req: ToolApprovalRequest| async { ApprovalDecision::Allow / AllowAlways / Deny })` |
| `llm::{complete, stream, structured}` | `chat_complete`、`chat_stream_with_retry`、`chat_complete_structured`、`chat_complete_structured_as::<T>` |

### 2. CLI 单次任务输出约定

单次任务模式下：
- 助手正文输出到 **stdout**。
- 轮次标记（`--- Turn N ---`）、工具调用与结果摘要、附件提示、压缩提示、Token 用量统计输出到 **stderr**（推理增量以暗色 ANSI 输出到 stderr）。
- 用户中断（`CancelledError`）时输出 `Interrupted.` 并正常结束；其余错误以非零退出码返回。

---

## 测试与开发指南

### 常用命令

```bash
# 格式检查
cargo fmt --all -- --check

# 静态检查（要求零警告）
cargo clippy --all-targets -- -D warnings

# 运行全部测试（无需 API Key）
cargo test --all-targets
```

当前测试基线：**68 个测试全部通过**（30 个单元测试 + 7 个 `agent_integration` + 7 个 `tier1_features` + 7 个 `tier2_features` + 7 个 `tier3_features` + 10 个 `tier4_features`）。测试通过 `MockModel`、本地子进程与本地 TCP/HTTP 服务覆盖多轮工具调用、Auto Memory 跨会话读写、权限审批、取消、压缩恢复、MCP stdio/HTTP、Hooks、回滚与 TUI 输入逻辑。

### 开发约定

- **新增工具**：优先使用 `TypedTool` 定义参数结构体并派生 `JsonSchema`，根据副作用准确标注 `ToolPermission::{ReadOnly, Write, Execute}`，并在 `src/tools/builtin/` 与 `registry.rs` 中注册。
- **异步流**：在 `async_stream::try_stream!` 宏内避免使用 let-chain（保持嵌套 `if` 以确保宏展开兼容）。
- **Windows 路径**：`ToolContext` 会对工作目录与文件路径执行 `canonicalize`（Windows 下带 `\\?\` 前缀），断言路径时请注意归一化。
- **测试隔离**：使用临时目录作为 `working_dir`，并在测试中显式关闭不需要的 `load_memory` / `auto_memory` / `load_skills` / `load_mcp` / `load_hooks`，或将 `auto_memory_dir` 指向临时目录，避免读写宿主机配置。
- **提交前**：请确保 `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings` 与 `cargo test --all-targets` 全部通过，并为新功能补充集成测试。

---

## 常见问题（FAQ）

**Q1：启动后提示 API Key 缺失、401 或模型 404？**
检查 `.env` 中的 `OPENAI_BASE_URL`、`OPENAI_API_KEY` 与 `AGENT_MODEL` 是否与服务商控制台一致。注意 `OPENAI_BASE_URL` 通常需要包含 `/v1`（例如 `https://openrouter.ai/api/v1`）。

**Q2：为什么启动后进入的是行式 REPL 而不是全屏 TUI？**
全屏 TUI 要求 stdin 和 stdout 同时连接到交互式终端（TTY）。在管道、IDE 内置非交互终端、输出重定向或指定 `--plain` 时会自动回退到行式 REPL。

**Q3：`Edit` 提示必须先 `Read`、文件已被外部修改或 `old_string not found`？**
这是编辑保护机制：修改已有文件前必须先用 `Read` 读取；若文件在读取后被外部改动（mtime 变化），需要重新 `Read`；`old_string` 必须与文件中的文本（含缩进与换行符）完全匹配且唯一，或在确认后设置 `replace_all=true`。

**Q4：对话变长后超出模型上下文窗口怎么办？**
默认在估算 Token 超过 60,000 时会自动压缩早期对话；若 API 直接返回上下文溢出错误，Agent 会依次尝试 Micro-compact（清理旧工具长输出）和 Compact（总结早期对话）后重试。可通过 `AGENT_COMPACT_THRESHOLD` 调整阈值，或随时手动执行 `/compact`、`/clear`。

**Q5：`/rewind` 能撤销所有文件改动吗？**
`/rewind` 通过快照恢复由 `Write` / `Edit` 工具产生的改动（单文件上限 10 MB），并同步截断对话历史。通过 `Bash` 命令直接修改或删除的文件不在快照捕获范围内，请谨慎审批 Shell 命令。

**Q6：可以直接复用 Claude Code 的配置吗？**
可以。`agentloom` 会自动读取用户级与项目级的 `.claude/` 目录下的 `CLAUDE.md`、`skills/`、`agents/`、`commands/`、`settings.json`（Hooks）以及 `.mcp.json`。可使用对应的 `AGENT_LOAD_*=0` 环境变量单独关闭。

**Q7：Windows 下路径为什么显示 `\\?\D:\...` 前缀？**
这是 Rust 标准库 `Path::canonicalize` 在 Windows 上返回扩展长度路径的正常行为，不影响文件读写与工具使用。

**Q8：没有 API Key 能验证项目功能吗？**
可以。直接运行 `cargo test --all-targets` 即可离线执行全部 64 个端到端与单元测试，覆盖工具调用、MCP、Hooks、Shell、权限与回滚等核心逻辑。

---

## 贡献指南

欢迎提交 Issue 与 Pull Request：

1. Fork 本仓库并创建特性分支：`git checkout -b feat/your-feature`。
2. 保持代码风格与现有模块一致，默认不写冗余注释，公开 API 保持类型安全。
3. 提交前完成本地验证：
   ```bash
   cargo fmt --all
   cargo clippy --all-targets -- -D warnings
   cargo test --all-targets
   ```
4. 新功能请附带覆盖真实场景的测试（参考 `tests/` 下的 `MockModel` 与本地服务测试模式）。
5. 提交清晰的 Commit Message 并发起 Pull Request，说明改动动机、实现方式与验证结果。

---

## 开源许可证

本项目基于 [MIT License](LICENSE) 开源。
