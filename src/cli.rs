use std::{collections::VecDeque, io};

use futures::StreamExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};

use crate::{
    agent::{
        Agent, AgentEvent,
        session::{latest_session_in, list_sessions_in, resolve_session_in},
    },
    cancel::{CancellationToken, CancelledError},
    tools::{ApprovalDecision, PermissionMode, ToolApprovalRequest, ToolApprover},
};

pub const HELP_TEXT: &str = r#"Available commands:
  /help                         Show this help message
  /clear                        Clear conversation history and file read state
  /compact                      Summarize earlier conversation to free context
  /model [name]                 Show or switch the active model
  /plan                         Enter Plan Mode (read-only + plan file + ExitPlanMode approval)
  /permissions [mode]           Show or set mode: read_only | plan | accept_edits | auto
  /tools                        List registered tools
  /skills                       List discovered SKILL.md skills
  /mcp                          Show MCP server connection status
  /hooks                        Show configured lifecycle hooks
  /commands                     List custom slash commands (.claude/commands/*.md)
  /agents                       List custom subagents (.claude/agents/*.md)
  /tasks                        List background subagent tasks
  /status                       Show model, session, memory, and token usage
  /sessions                     List recent persisted sessions for this directory
  /resume [id]                  Resume a session by ID/prefix (default: latest)
  /rewind [steps]               Roll back file edits and history by N checkpoints (default: 1)
  /checkpoints                  List file checkpoints created before each turn
  /exit, /quit                  Exit the agent (Ctrl+D also exits)

Tips:
- Press Ctrl+C while the agent is running to interrupt the current turn.
- Mention @path/to/file or @"path with spaces" to attach file contents to your prompt.
- End a line with '\' to enter a multi-line prompt.
- When prompted for approval: y = allow once, a = allow always (session), n = deny."#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplCommand {
    Help,
    Clear,
    Compact,
    Model(Option<String>),
    Permissions(Option<String>),
    Plan,
    Tools,
    Skills,
    Mcp,
    Hooks,
    Commands,
    Agents,
    Tasks,
    Status,
    Sessions,
    Resume(Option<String>),
    Rewind(Option<String>),
    Checkpoints,
    Exit,
    Unknown(String),
}

pub fn parse_command(line: &str) -> Option<ReplCommand> {
    let trimmed = line.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let rest = parts.collect::<Vec<_>>().join(" ");
    let arg = if rest.is_empty() { None } else { Some(rest) };
    Some(match cmd {
        "/help" | "/h" => ReplCommand::Help,
        "/clear" => ReplCommand::Clear,
        "/compact" => ReplCommand::Compact,
        "/model" => ReplCommand::Model(arg),
        "/permissions" | "/perm" => ReplCommand::Permissions(arg),
        "/plan" => ReplCommand::Plan,
        "/tools" => ReplCommand::Tools,
        "/skills" => ReplCommand::Skills,
        "/mcp" => ReplCommand::Mcp,
        "/hooks" => ReplCommand::Hooks,
        "/commands" => ReplCommand::Commands,
        "/agents" => ReplCommand::Agents,
        "/tasks" => ReplCommand::Tasks,
        "/status" => ReplCommand::Status,
        "/sessions" => ReplCommand::Sessions,
        "/resume" => ReplCommand::Resume(arg),
        "/rewind" => ReplCommand::Rewind(arg),
        "/checkpoints" => ReplCommand::Checkpoints,
        "/exit" | "/quit" | "/q" => ReplCommand::Exit,
        other => ReplCommand::Unknown(other.to_string()),
    })
}

pub struct PendingApproval {
    pub request: ToolApprovalRequest,
    pub respond: oneshot::Sender<ApprovalDecision>,
}

pub fn channel_approver(tx: mpsc::UnboundedSender<PendingApproval>) -> ToolApprover {
    ToolApprover::new(move |request| {
        let tx = tx.clone();
        async move {
            let (respond, rx) = oneshot::channel();
            if tx.send(PendingApproval { request, respond }).is_err() {
                return ApprovalDecision::Deny;
            }
            rx.await.unwrap_or(ApprovalDecision::Deny)
        }
    })
}

pub async fn run_repl(mut agent: Agent) -> anyhow::Result<()> {
    let (input_tx, input_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let stdin = tokio::io::stdin();
        let mut lines = BufReader::new(stdin).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if input_tx.send(line).is_err() {
                break;
            }
        }
    });

    let (approval_tx, approval_rx) = mpsc::unbounded_channel::<PendingApproval>();
    agent.set_approver(Some(channel_approver(approval_tx)));

    let stdout = tokio::io::stdout();
    run_repl_loop(agent, input_rx, approval_rx, stdout).await
}

pub async fn run_repl_loop<W: AsyncWrite + Unpin>(
    mut agent: Agent,
    mut input_rx: mpsc::UnboundedReceiver<String>,
    mut approval_rx: mpsc::UnboundedReceiver<PendingApproval>,
    mut out: W,
) -> anyhow::Result<()> {
    write_str(
        &mut out,
        &format!(
            "AgentLoom 交互式会话\n模型: {} | 模式: {:?} | 目录: {}\n输入 /help 查看命令，/exit 退出。\n",
            agent.config.model,
            agent.permission_mode(),
            agent.working_dir().display()
        ),
    )
    .await?;

    let mut pending_input: VecDeque<String> = VecDeque::new();
    let mut eof = false;

    loop {
        let line = if let Some(queued) = pending_input.pop_front() {
            queued
        } else {
            if eof {
                break;
            }
            write_str(&mut out, "\n> ").await?;
            tokio::select! {
                line = input_rx.recv() => {
                    let Some(line) = line else { break };
                    line
                }
                _ = tokio::signal::ctrl_c() => {
                    write_str(&mut out, "\n(Press Ctrl+D or type /exit to quit)\n").await?;
                    continue;
                }
            }
        };

        let line = read_multiline(line, &mut input_rx, &mut out).await?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(cmd) = parse_command(trimmed) {
            if matches!(cmd, ReplCommand::Unknown(_))
                && let Some(expanded) = agent.expand_custom_command(trimmed)
            {
                run_turn(
                    &mut agent,
                    &expanded,
                    &mut input_rx,
                    &mut approval_rx,
                    &mut out,
                    &mut pending_input,
                    &mut eof,
                )
                .await?;
                continue;
            }
            if handle_command(&mut agent, cmd, &mut out).await? {
                break;
            }
            continue;
        }

        run_turn(
            &mut agent,
            trimmed,
            &mut input_rx,
            &mut approval_rx,
            &mut out,
            &mut pending_input,
            &mut eof,
        )
        .await?;
    }

    write_str(&mut out, "Goodbye.\n").await?;
    out.flush().await?;
    Ok(())
}

async fn run_turn<W: AsyncWrite + Unpin>(
    agent: &mut Agent,
    prompt: &str,
    input_rx: &mut mpsc::UnboundedReceiver<String>,
    approval_rx: &mut mpsc::UnboundedReceiver<PendingApproval>,
    out: &mut W,
    pending_input: &mut VecDeque<String>,
    eof: &mut bool,
) -> anyhow::Result<()> {
    write_str(out, "\n").await?;
    let token = CancellationToken::new();
    let stream = agent.run_stream_with_cancel(prompt, token.clone());
    futures::pin_mut!(stream);

    loop {
        tokio::select! {
            event = stream.next() => {
                match event {
                    Some(Ok(AgentEvent::TurnStart { turn })) => {
                        write_str(out, &format!("--- turn {turn} ---\n")).await?;
                    }
                    Some(Ok(AgentEvent::TextDelta(text))) => {
                        write_str(out, &text).await?;
                        out.flush().await?;
                    }
                    Some(Ok(AgentEvent::ReasoningDelta(reasoning))) => {
                        write_str(out, &format!("\x1b[2m{reasoning}\x1b[0m")).await?;
                        out.flush().await?;
                    }
                    Some(Ok(AgentEvent::ToolCall { name, arguments, .. })) => {
                        write_str(out, &format!("\n[tool] {name} {}\n", format_args_preview(&name, &arguments))).await?;
                    }
                    Some(Ok(AgentEvent::ToolResult { name, output, .. })) => {
                        if output.is_error {
                            write_str(out, &format!("[tool error] {name}: {}\n", output.content)).await?;
                        } else if let Some(diff) = extract_diff(&output.content) {
                            write_str(out, &format!("[diff] {name}\n{diff}\n")).await?;
                        } else {
                            let preview: String = output.content.lines().take(4).collect::<Vec<_>>().join("\n");
                            let preview: String = preview.chars().take(300).collect();
                            write_str(out, &format!("[tool ok] {name}: {preview}\n")).await?;
                        }
                    }
                    Some(Ok(AgentEvent::Compacted { before_tokens, after_tokens })) => {
                        write_str(out, &format!("[context compacted: {before_tokens} -> {after_tokens} tokens]\n")).await?;
                    }
                    Some(Ok(AgentEvent::MentionsAttached { files })) => {
                        write_str(out, &format!("[attached: {}]\n", files.join(", "))).await?;
                    }
                    Some(Ok(AgentEvent::TurnEnd { .. })) => {}
                    Some(Ok(AgentEvent::Done { total_turns, total_usage, .. })) => {
                        write_str(out, &format!(
                            "\n[done in {total_turns} turn(s) | {} tokens (in: {}, out: {})]\n",
                            total_usage.total_tokens, total_usage.prompt_tokens, total_usage.completion_tokens
                        )).await?;
                        break;
                    }
                    Some(Err(err)) => {
                        if err.downcast_ref::<CancelledError>().is_some() {
                            write_str(out, "\n[interrupted]\n").await?;
                        } else {
                            write_str(out, &format!("\n[error] {err:#}\n")).await?;
                        }
                        break;
                    }
                    None => break,
                }
            }
            approval = approval_rx.recv() => {
                if let Some(pending) = approval {
                    let decision = prompt_approval(pending.request, input_rx, out).await?;
                    let _ = pending.respond.send(decision);
                }
            }
            line = input_rx.recv(), if !*eof => {
                match line {
                    Some(line) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        write_str(out, "[queued for after current turn]\n").await?;
                        pending_input.push_back(trimmed.to_string());
                    }
                    None => {
                        *eof = true;
                        token.cancel();
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                token.cancel();
                write_str(out, "\n[cancelling...]\n").await?;
            }
        }
    }
    out.flush().await?;
    Ok(())
}

async fn prompt_approval<W: AsyncWrite + Unpin>(
    request: ToolApprovalRequest,
    input_rx: &mut mpsc::UnboundedReceiver<String>,
    out: &mut W,
) -> anyhow::Result<ApprovalDecision> {
    if request.tool_name == "ExitPlanMode" {
        let plan = request
            .arguments
            .get("plan")
            .and_then(|v| v.as_str())
            .unwrap_or(&request.target);
        write_str(
            out,
            &format!(
                "\n[plan approval requested]\n{plan}\n\nApprove plan and start implementation? [y]es / [n]o: "
            ),
        )
        .await?;
    } else {
        let detail = if request.tool_name == "Edit" || request.tool_name == "Write" {
            serde_json::to_string_pretty(&request.arguments).unwrap_or_default()
        } else {
            request.target.clone()
        };
        write_str(
            out,
            &format!(
                "\n[approval required] {}\n  Tool: {}\n  Input: {}\n  Allow? [y]es / [n]o / [a]lways: ",
                request.reason, request.tool_name, detail
            ),
        )
        .await?;
    }
    out.flush().await?;

    tokio::select! {
        line = input_rx.recv() => {
            let Some(line) = line else { return Ok(ApprovalDecision::Deny) };
            Ok(match line.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => ApprovalDecision::Allow,
                "a" | "always" => ApprovalDecision::AllowAlways,
                _ => ApprovalDecision::Deny,
            })
        }
        _ = tokio::signal::ctrl_c() => {
            write_str(out, "\n[denied: interrupted]\n").await?;
            Ok(ApprovalDecision::Deny)
        }
    }
}

pub async fn handle_command<W: AsyncWrite + Unpin>(
    agent: &mut Agent,
    cmd: ReplCommand,
    out: &mut W,
) -> anyhow::Result<bool> {
    match cmd {
        ReplCommand::Help => write_str(out, HELP_TEXT).await?,
        ReplCommand::Clear => {
            agent.clear_history()?;
            write_str(out, "[conversation cleared]\n").await?;
        }
        ReplCommand::Compact => {
            write_str(out, "[compacting context...]\n").await?;
            out.flush().await?;
            match agent.compact_now().await {
                Ok(Some((before, after))) => {
                    write_str(out, &format!("[compacted: {before} -> {after} tokens]\n")).await?;
                }
                Ok(None) => write_str(out, "[not enough history to compact]\n").await?,
                Err(err) => write_str(out, &format!("[compact error] {err:#}\n")).await?,
            }
        }
        ReplCommand::Model(None) => {
            write_str(out, &format!("Current model: {}\n", agent.config.model)).await?;
        }
        ReplCommand::Model(Some(model)) => {
            agent.set_model(model.clone());
            write_str(out, &format!("[model set to {model}]\n")).await?;
        }
        ReplCommand::Permissions(None) => {
            write_str(
                out,
                &format!(
                    "Current permission mode: {:?} (options: read_only, plan, accept_edits, auto)\n",
                    agent.permission_mode()
                ),
            )
            .await?;
        }
        ReplCommand::Permissions(Some(mode)) => match mode.as_str() {
            "read_only" | "readonly" => {
                agent.set_permission_mode(PermissionMode::ReadOnly);
                write_str(out, "[permission mode set to ReadOnly]\n").await?;
            }
            "plan" => {
                agent.set_permission_mode(PermissionMode::Plan);
                let plan_path = agent
                    .plan_file()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                write_str(
                    out,
                    &format!("[Plan Mode enabled | plan file: {plan_path}]\n"),
                )
                .await?;
            }
            "accept_edits" | "edits" => {
                agent.set_permission_mode(PermissionMode::AcceptEdits);
                write_str(out, "[permission mode set to AcceptEdits]\n").await?;
            }
            "auto" => {
                agent.set_permission_mode(PermissionMode::Auto);
                write_str(out, "[permission mode set to Auto]\n").await?;
            }
            other => {
                write_str(
                    out,
                    &format!(
                        "[unknown mode '{other}'; use read_only, plan, accept_edits, or auto]\n"
                    ),
                )
                .await?;
            }
        },
        ReplCommand::Plan => {
            agent.set_permission_mode(PermissionMode::Plan);
            let plan_path = agent
                .plan_file()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            write_str(
                out,
                &format!("[Plan Mode enabled | plan file: {plan_path}]\n"),
            )
            .await?;
        }
        ReplCommand::Tools => {
            write_str(out, &format!("Tools: {}\n", agent.tool_names().join(", "))).await?;
        }
        ReplCommand::Skills => {
            if agent.skills().is_empty() {
                write_str(
                    out,
                    "[no skills found in .claude/skills, .agents/skills, or ~/.claude/skills]\n",
                )
                .await?;
            } else {
                write_str(out, "Available skills:\n").await?;
                for skill in agent.skills().skills.values() {
                    write_str(
                        out,
                        &format!(
                            "  - {} ({:?}): {}\n",
                            skill.name, skill.scope, skill.description
                        ),
                    )
                    .await?;
                }
            }
        }
        ReplCommand::Mcp => {
            if agent.mcp_status().is_empty() {
                write_str(out, "[no MCP servers connected (configure .mcp.json)]\n").await?;
            } else {
                for status in agent.mcp_status() {
                    if status.connected {
                        write_str(
                            out,
                            &format!(
                                "  {}: connected ({} tools)\n",
                                status.name, status.tool_count
                            ),
                        )
                        .await?;
                    } else {
                        write_str(
                            out,
                            &format!(
                                "  {}: failed - {}\n",
                                status.name,
                                status.error.as_deref().unwrap_or("unknown error")
                            ),
                        )
                        .await?;
                    }
                }
            }
        }
        ReplCommand::Hooks => {
            let hooks = agent.hooks();
            if hooks.is_empty() {
                write_str(
                    out,
                    "[no hooks configured (add hooks to .claude/settings.json or .agentloom/settings.json)]\n",
                )
                .await?;
            } else {
                write_str(
                    out,
                    &format!("Loaded hooks from: {}\n", hooks.sources().len()),
                )
                .await?;
                for src in hooks.sources() {
                    write_str(out, &format!("  - {}\n", src.display())).await?;
                }
            }
        }
        ReplCommand::Commands => {
            if agent.custom_commands().is_empty() {
                write_str(out, "[no custom commands found in .claude/commands]\n").await?;
            } else {
                write_str(out, "Custom commands:\n").await?;
                for cmd in agent.custom_commands().commands.values() {
                    let hint = cmd
                        .argument_hint
                        .as_deref()
                        .map(|h| format!(" {h}"))
                        .unwrap_or_default();
                    write_str(
                        out,
                        &format!("  /{}{hint}  -  {}\n", cmd.name, cmd.description),
                    )
                    .await?;
                }
            }
        }
        ReplCommand::Agents => {
            if agent.custom_agents().is_empty() {
                write_str(out, "[no custom subagents found in .claude/agents]\n").await?;
            } else {
                write_str(out, "Custom subagents:\n").await?;
                for a in agent.custom_agents().agents.values() {
                    write_str(
                        out,
                        &format!(
                            "  {}  -  {} (tools: {})\n",
                            a.name,
                            a.description,
                            if a.tools.is_empty() {
                                "all".into()
                            } else {
                                a.tools.join(", ")
                            }
                        ),
                    )
                    .await?;
                }
            }
        }
        ReplCommand::Tasks => {
            let tasks = agent.background_tasks();
            if tasks.is_empty() {
                write_str(out, "[no background tasks]\n").await?;
            } else {
                for t in tasks {
                    write_str(
                        out,
                        &format!(
                            "  {}  {}  [{}]  {}\n",
                            t.id,
                            t.status.as_str(),
                            t.subagent_type,
                            t.description
                        ),
                    )
                    .await?;
                }
            }
        }
        ReplCommand::Status => {
            write_str(
                out,
                &format!(
                    "Model: {}\nMode: {:?}\nDirectory: {}\nSession: {}\nMemory files: {}\nAuto memory: {}\nMessages: {}\nEstimated tokens: {}\n",
                    agent.config.model,
                    agent.permission_mode(),
                    agent.working_dir().display(),
                    agent.session_id().unwrap_or("(ephemeral)"),
                    agent.memory_sources().len(),
                    agent
                        .auto_memory_dir()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "(disabled)".to_string()),
                    agent.messages().len(),
                    agent.estimated_tokens()
                ),
            )
            .await?;
        }
        ReplCommand::Sessions => {
            let current = agent.session_id().unwrap_or("");
            match list_sessions_in(agent.config.session_dir.as_deref(), agent.working_dir()) {
                Ok(sessions) if sessions.is_empty() => {
                    write_str(out, "[no persisted sessions for this directory]\n").await?;
                }
                Ok(sessions) => {
                    write_str(out, "Recent sessions:\n").await?;
                    for s in sessions {
                        let marker = if s.session_id == current { "*" } else { " " };
                        write_str(
                            out,
                            &format!(
                                "  {marker} {}  model={}  records={}  created={}\n",
                                s.session_id, s.model, s.records, s.created_at_ms
                            ),
                        )
                        .await?;
                    }
                }
                Err(err) => write_str(out, &format!("[sessions error] {err:#}\n")).await?,
            }
        }
        ReplCommand::Resume(arg) => {
            let root = agent.config.session_dir.as_deref();
            let target = match arg {
                Some(id) => resolve_session_in(root, agent.working_dir(), &id),
                None => latest_session_in(root, agent.working_dir())
                    .and_then(|opt| opt.ok_or_else(|| anyhow::anyhow!("no persisted sessions"))),
            };
            match target {
                Ok(path) => match agent.resume_session(&path) {
                    Ok(id) => {
                        write_str(
                            out,
                            &format!(
                                "[resumed session {id} | {} messages | model: {}]\n",
                                agent.messages().len(),
                                agent.config.model
                            ),
                        )
                        .await?;
                    }
                    Err(err) => write_str(out, &format!("[resume error] {err:#}\n")).await?,
                },
                Err(err) => write_str(out, &format!("[resume] {err:#}\n")).await?,
            }
        }
        ReplCommand::Rewind(arg) => {
            let steps = match arg {
                Some(ref s) => match s.parse::<usize>() {
                    Ok(n) if n > 0 => n,
                    _ => {
                        write_str(out, "[usage: /rewind [positive integer steps]]\n").await?;
                        return Ok(false);
                    }
                },
                None => 1,
            };
            match agent.rewind(steps) {
                Ok(outcome) => {
                    let mut msg = format!(
                        "[rewound {} checkpoint(s) | {} message(s) remaining]",
                        outcome.steps,
                        agent.messages().len()
                    );
                    if !outcome.restored.is_empty() {
                        msg.push_str(&format!(
                            "\n  restored: {}",
                            outcome
                                .restored
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    if !outcome.deleted.is_empty() {
                        msg.push_str(&format!(
                            "\n  deleted: {}",
                            outcome
                                .deleted
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                    }
                    if outcome.restored.is_empty() && outcome.deleted.is_empty() {
                        msg.push_str(" (no file changes to restore)");
                    }
                    msg.push('\n');
                    write_str(out, &msg).await?;
                }
                Err(err) => write_str(out, &format!("[rewind] {err:#}\n")).await?,
            }
        }
        ReplCommand::Checkpoints => {
            let checkpoints = agent.checkpoints();
            if checkpoints.is_empty() {
                write_str(out, "[no checkpoints recorded yet]\n").await?;
            } else {
                write_str(out, "Checkpoints:\n").await?;
                for cp in checkpoints.iter().rev().take(20) {
                    write_str(
                        out,
                        &format!(
                            "  #{}  files={}  {}\n",
                            cp.id, cp.file_count, cp.prompt_preview
                        ),
                    )
                    .await?;
                }
            }
        }
        ReplCommand::Exit => return Ok(true),
        ReplCommand::Unknown(cmd) => {
            write_str(
                out,
                &format!("Unknown command '{cmd}'. Type /help for help.\n"),
            )
            .await?;
        }
    }
    Ok(false)
}

async fn read_multiline<W: AsyncWrite + Unpin>(
    first: String,
    input_rx: &mut mpsc::UnboundedReceiver<String>,
    out: &mut W,
) -> io::Result<String> {
    let mut buf = first;
    while buf.trim_end().ends_with('\\') {
        buf.pop();
        if buf.ends_with('\r') {
            buf.pop();
        }
        write_str(out, "... ").await?;
        out.flush().await?;
        match input_rx.recv().await {
            Some(next) => {
                buf.push('\n');
                buf.push_str(&next);
            }
            None => break,
        }
    }
    Ok(buf)
}

pub(crate) fn format_args_preview(name: &str, args: &serde_json::Value) -> String {
    let key = match name {
        "Bash" => "command",
        "Read" | "Write" | "Edit" => "file_path",
        "Glob" | "Grep" => "pattern",
        _ => return args.to_string(),
    };
    args.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| args.to_string())
}

pub(crate) fn extract_diff(content: &str) -> Option<&str> {
    let start = content.find("```diff\n")? + "```diff\n".len();
    let rest = &content[start..];
    let end = rest.rfind("```").unwrap_or(rest.len());
    Some(&rest[..end])
}

async fn write_str<W: AsyncWrite + Unpin>(out: &mut W, text: &str) -> io::Result<()> {
    out.write_all(text.as_bytes()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slash_commands() {
        assert_eq!(parse_command("/help"), Some(ReplCommand::Help));
        assert_eq!(parse_command("hello"), None);
        assert_eq!(
            parse_command("/model gpt-4o"),
            Some(ReplCommand::Model(Some("gpt-4o".into())))
        );
        assert_eq!(
            parse_command("/permissions read_only"),
            Some(ReplCommand::Permissions(Some("read_only".into())))
        );
        assert_eq!(parse_command("/exit"), Some(ReplCommand::Exit));
        assert_eq!(parse_command("/sessions"), Some(ReplCommand::Sessions));
        assert_eq!(
            parse_command("/resume abc123"),
            Some(ReplCommand::Resume(Some("abc123".into())))
        );
        assert_eq!(parse_command("/resume"), Some(ReplCommand::Resume(None)));
        assert_eq!(parse_command("/plan"), Some(ReplCommand::Plan));
        assert_eq!(parse_command("/skills"), Some(ReplCommand::Skills));
        assert_eq!(parse_command("/mcp"), Some(ReplCommand::Mcp));
        assert_eq!(parse_command("/tasks"), Some(ReplCommand::Tasks));
    }
}
