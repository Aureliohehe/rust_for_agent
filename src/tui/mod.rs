use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use futures::StreamExt;
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Wrap,
    },
};
use tokio::sync::mpsc;

use crate::{
    agent::{Agent, AgentEvent},
    cancel::{CancellationToken, CancelledError},
    cli::{
        PendingApproval, ReplCommand, channel_approver, extract_diff, format_args_preview,
        handle_command, parse_command,
    },
    tools::{ApprovalDecision, PermissionMode},
};

mod markdown;
mod theme;

/// 运行中状态图标的旋转帧。
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    ("/help", "Show help and keyboard shortcuts"),
    ("/clear", "Clear conversation history and file read state"),
    ("/compact", "Summarize earlier conversation to free context"),
    ("/model", "Show or switch the active model (/model <name>)"),
    ("/plan", "Enter Plan Mode (read-only + plan approval)"),
    (
        "/permissions",
        "Set mode: read_only | plan | accept_edits | auto",
    ),
    (
        "/rewind",
        "Roll back file edits and history (/rewind [steps])",
    ),
    (
        "/checkpoints",
        "List file checkpoints created before each turn",
    ),
    ("/tools", "List registered tools"),
    ("/skills", "List discovered SKILL.md skills"),
    ("/mcp", "Show MCP server connection status"),
    ("/hooks", "Show configured lifecycle hooks"),
    ("/commands", "List custom slash commands"),
    ("/agents", "List custom subagents"),
    ("/tasks", "List background subagent and shell tasks"),
    ("/status", "Show model, session, memory, and token usage"),
    ("/sessions", "List recent persisted sessions"),
    ("/resume", "Resume a session by ID/prefix"),
    ("/exit", "Exit the agent (Ctrl+D also exits)"),
];

pub fn should_use_tui(force_plain: bool) -> bool {
    !force_plain && io::stdin().is_terminal() && io::stdout().is_terminal()
}

pub async fn run_tui(agent: Agent) -> anyhow::Result<()> {
    let mut terminal = ratatui::try_init()?;
    let result = run_tui_loop(&mut terminal, agent).await;
    ratatui::restore();
    result
}

enum AgentCommand {
    Prompt(String),
    Slash(ReplCommand),
    Interrupt,
    Shutdown,
}

struct StateSnapshot {
    model: String,
    mode: PermissionMode,
    estimated_tokens: usize,
    message_count: usize,
}

impl StateSnapshot {
    fn capture(agent: &Agent) -> Self {
        Self {
            model: agent.config.model.clone(),
            mode: agent.permission_mode(),
            estimated_tokens: agent.estimated_tokens(),
            message_count: agent.messages().len(),
        }
    }
}

enum UiUpdate {
    Event(AgentEvent),
    TurnError(String),
    TurnFinished(StateSnapshot),
    SystemOutput(String, StateSnapshot),
    Exited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayEntry {
    User(String),
    Assistant(String),
    Reasoning(String),
    ToolCall {
        name: String,
        summary: String,
    },
    ToolResult {
        name: String,
        is_error: bool,
        body: String,
    },
    System(String),
    Error(String),
}

struct AppState {
    model: String,
    mode: PermissionMode,
    working_dir: PathBuf,
    entries: Vec<DisplayEntry>,
    input: InputBuffer,
    completion: Option<CompletionState>,
    approval: Option<PendingApproval>,
    scroll_from_bottom: u16,
    running: bool,
    status: String,
    estimated_tokens: usize,
    message_count: usize,
    custom_commands: Vec<(String, String)>,
    should_quit: bool,
    spinner_frame: usize,
}

async fn run_tui_loop(terminal: &mut DefaultTerminal, mut agent: Agent) -> anyhow::Result<()> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<AgentCommand>();
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<UiUpdate>();
    let (approval_tx, mut approval_rx) = mpsc::unbounded_channel::<PendingApproval>();
    agent.set_approver(Some(channel_approver(approval_tx)));

    let mut state = AppState {
        model: agent.config.model.clone(),
        mode: agent.permission_mode(),
        working_dir: agent.working_dir().to_path_buf(),
        entries: vec![DisplayEntry::System(format!(
            "AgentLoom 交互式会话\n模型: {} | 模式: {:?} | 目录: {}\n输入 /help 查看命令，@路径 引用文件，Esc 中断运行。",
            agent.config.model,
            agent.permission_mode(),
            display_dir(agent.working_dir())
        ))],
        input: InputBuffer::default(),
        completion: None,
        approval: None,
        scroll_from_bottom: 0,
        running: false,
        status: "就绪".to_string(),
        estimated_tokens: agent.estimated_tokens(),
        message_count: agent.messages().len(),
        custom_commands: agent
            .custom_commands()
            .commands
            .values()
            .map(|c| (c.name.clone(), c.description.clone()))
            .collect(),
        should_quit: false,
        spinner_frame: 0,
    };
    let session_label = agent.session_id().map(str::to_string);

    let mut worker_agent = agent;
    let worker = tokio::spawn(async move {
        loop {
            let Some(cmd) = cmd_rx.recv().await else {
                break;
            };
            match cmd {
                AgentCommand::Prompt(prompt) => {
                    let token = CancellationToken::new();
                    {
                        let mut stream =
                            Box::pin(worker_agent.run_stream_with_cancel(&prompt, token.clone()));
                        loop {
                            tokio::select! {
                                ev = stream.next() => {
                                    match ev {
                                        Some(Ok(event)) => {
                                            let done = matches!(event, AgentEvent::Done { .. });
                                            if ui_tx.send(UiUpdate::Event(event)).is_err() || done {
                                                break;
                                            }
                                        }
                                        Some(Err(err)) => {
                                            let msg = if err.downcast_ref::<CancelledError>().is_some() {
                                                "[interrupted]".to_string()
                                            } else {
                                                format!("[error] {err:#}")
                                            };
                                            let _ = ui_tx.send(UiUpdate::TurnError(msg));
                                            break;
                                        }
                                        None => break,
                                    }
                                }
                                cmd = cmd_rx.recv() => {
                                    match cmd {
                                        Some(AgentCommand::Interrupt) => token.cancel(),
                                        None | Some(AgentCommand::Shutdown) => {
                                            token.cancel();
                                            return;
                                        }
                                        Some(_) => {}
                                    }
                                }
                            }
                        }
                    }
                    let _ = ui_tx.send(UiUpdate::TurnFinished(StateSnapshot::capture(
                        &worker_agent,
                    )));
                }
                AgentCommand::Slash(cmd) => {
                    if cmd == ReplCommand::Exit {
                        let _ = ui_tx.send(UiUpdate::Exited);
                        break;
                    }
                    let mut buf = Vec::new();
                    match handle_command(&mut worker_agent, cmd, &mut buf).await {
                        Ok(should_exit) => {
                            let text = String::from_utf8_lossy(&buf).into_owned();
                            let snapshot = StateSnapshot::capture(&worker_agent);
                            if !text.trim().is_empty() {
                                let _ = ui_tx.send(UiUpdate::SystemOutput(text, snapshot));
                            } else {
                                let _ = ui_tx.send(UiUpdate::TurnFinished(snapshot));
                            }
                            if should_exit {
                                let _ = ui_tx.send(UiUpdate::Exited);
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = ui_tx.send(UiUpdate::TurnError(format!("[error] {err:#}")));
                        }
                    }
                }
                AgentCommand::Interrupt => {}
                AgentCommand::Shutdown => break,
            }
        }
    });

    let mut events = EventStream::new();
    // 定时 tick：驱动运行中 spinner 动画与光标闪烁。
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(120));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while !state.should_quit {
        terminal.draw(|frame| render(frame, &state, session_label.as_deref()))?;

        tokio::select! {
            _ = tick.tick() => {
                if state.running {
                    state.spinner_frame = state.spinner_frame.wrapping_add(1);
                }
            }
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                        handle_key(key, &mut state, &cmd_tx);
                    }
                    Some(Ok(Event::Mouse(mouse))) => {
                        match mouse.kind {
                            MouseEventKind::ScrollUp => {
                                state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(3);
                            }
                            MouseEventKind::ScrollDown => {
                                state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(3);
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Event::Paste(text))) => {
                        state.input.insert_str(&text);
                        update_completion(&mut state);
                    }
                    Some(Err(err)) => {
                        state.status = format!("Event error: {err}");
                    }
                    None => break,
                    _ => {}
                }
            }
            Some(update) = ui_rx.recv() => {
                match update {
                    UiUpdate::Event(ev) => apply_agent_event(&mut state, ev),
                    UiUpdate::TurnError(msg) => {
                        state.entries.push(DisplayEntry::Error(msg));
                        state.scroll_from_bottom = 0;
                    }
                    UiUpdate::TurnFinished(snapshot) => {
                        state.running = false;
                        state.status = "就绪".to_string();
                        apply_snapshot(&mut state, snapshot);
                    }
                    UiUpdate::SystemOutput(text, snapshot) => {
                        state.entries.push(DisplayEntry::System(text.trim_end().to_string()));
                        state.scroll_from_bottom = 0;
                        apply_snapshot(&mut state, snapshot);
                    }
                    UiUpdate::Exited => {
                        state.should_quit = true;
                    }
                }
            }
            Some(pending) = approval_rx.recv() => {
                state.status = format!("等待审批: {}", pending.request.tool_name);
                state.approval = Some(pending);
            }
        }
    }

    let _ = cmd_tx.send(AgentCommand::Shutdown);
    let _ = worker.await;
    Ok(())
}

fn apply_snapshot(state: &mut AppState, snapshot: StateSnapshot) {
    state.model = snapshot.model;
    state.mode = snapshot.mode;
    state.estimated_tokens = snapshot.estimated_tokens;
    state.message_count = snapshot.message_count;
}

fn apply_agent_event(state: &mut AppState, event: AgentEvent) {
    match event {
        AgentEvent::TurnStart { turn } => {
            state.running = true;
            state.status = format!("第 {turn} 轮运行中… (Esc 中断)");
        }
        AgentEvent::ReasoningDelta(delta) => {
            if let Some(DisplayEntry::Reasoning(text)) = state.entries.last_mut() {
                text.push_str(&delta);
            } else {
                state.entries.push(DisplayEntry::Reasoning(delta));
            }
        }
        AgentEvent::TextDelta(delta) => {
            if let Some(DisplayEntry::Assistant(text)) = state.entries.last_mut() {
                text.push_str(&delta);
            } else {
                state.entries.push(DisplayEntry::Assistant(delta));
            }
            state.scroll_from_bottom = 0;
        }
        AgentEvent::ToolCall {
            name, arguments, ..
        } => {
            let summary = format_args_preview(&name, &arguments);
            state.entries.push(DisplayEntry::ToolCall { name, summary });
            state.scroll_from_bottom = 0;
        }
        AgentEvent::ToolResult { name, output, .. } => {
            let body = if !output.is_error {
                if let Some(diff) = extract_diff(&output.content) {
                    diff.trim_end().to_string()
                } else {
                    let preview: String = output
                        .content
                        .lines()
                        .take(4)
                        .collect::<Vec<_>>()
                        .join("\n");
                    preview.chars().take(400).collect()
                }
            } else {
                output.content.chars().take(600).collect()
            };
            state.entries.push(DisplayEntry::ToolResult {
                name,
                is_error: output.is_error,
                body,
            });
            state.scroll_from_bottom = 0;
        }
        AgentEvent::Compacted {
            before_tokens,
            after_tokens,
        } => {
            state.entries.push(DisplayEntry::System(format!(
                "上下文已压缩: {before_tokens} → {after_tokens} tokens"
            )));
        }
        AgentEvent::MentionsAttached { files } => {
            state.entries.push(DisplayEntry::System(format!(
                "已附加: {}",
                files.join(", ")
            )));
        }
        AgentEvent::TurnEnd { .. } => {}
        AgentEvent::Done {
            total_turns,
            total_usage,
            ..
        } => {
            state.running = false;
            state.status = format!(
                "完成 · 共 {total_turns} 轮 | {} tokens (入 {}, 出 {})",
                total_usage.total_tokens, total_usage.prompt_tokens, total_usage.completion_tokens
            );
            state.scroll_from_bottom = 0;
        }
    }
}

fn handle_key(key: KeyEvent, state: &mut AppState, cmd_tx: &mpsc::UnboundedSender<AgentCommand>) {
    if let Some(pending) = state.approval.take() {
        let mut keep_open = false;
        let decision = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => Some(ApprovalDecision::Allow),
            KeyCode::Char('a') | KeyCode::Char('A') => Some(ApprovalDecision::AllowAlways),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(ApprovalDecision::Deny),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let _ = cmd_tx.send(AgentCommand::Interrupt);
                Some(ApprovalDecision::Deny)
            }
            _ => {
                keep_open = true;
                None
            }
        };
        if keep_open {
            state.approval = Some(pending);
        } else if let Some(d) = decision {
            let _ = pending.respond.send(d);
            state.status = "就绪".to_string();
        }
        return;
    }

    match key.code {
        KeyCode::Char('d')
            if key.modifiers.contains(KeyModifiers::CONTROL) && state.input.is_empty() =>
        {
            state.should_quit = true;
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if state.running {
                let _ = cmd_tx.send(AgentCommand::Interrupt);
                state.status = "正在取消…".to_string();
            } else if !state.input.is_empty() {
                state.input.clear();
                state.completion = None;
            } else {
                state.should_quit = true;
            }
        }
        KeyCode::Esc => {
            if state.completion.is_some() {
                state.completion = None;
            } else if state.running {
                let _ = cmd_tx.send(AgentCommand::Interrupt);
                state.status = "正在取消…".to_string();
            }
        }
        KeyCode::Tab => {
            if let Some(comp) = state.completion.take() {
                comp.apply(&mut state.input);
            }
        }
        KeyCode::Up if state.completion.is_some() => {
            if let Some(comp) = state.completion.as_mut() {
                comp.move_selection(-1);
            }
        }
        KeyCode::Down if state.completion.is_some() => {
            if let Some(comp) = state.completion.as_mut() {
                comp.move_selection(1);
            }
        }
        KeyCode::PageUp => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(10);
        }
        KeyCode::PageDown => {
            state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(10);
        }
        KeyCode::Enter => {
            let is_newline = key
                .modifiers
                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
            if is_newline {
                state.input.insert_char('\n');
                state.completion = None;
            } else {
                let text = state.input.text().trim().to_string();
                if text.is_empty() {
                    return;
                }
                state.input.clear();
                state.completion = None;
                state.entries.push(DisplayEntry::User(text.clone()));
                state.scroll_from_bottom = 0;
                if let Some(cmd) = parse_command(&text) {
                    if matches!(cmd, ReplCommand::Unknown(_)) {
                        let _ = cmd_tx.send(AgentCommand::Prompt(text));
                        state.running = true;
                    } else {
                        let _ = cmd_tx.send(AgentCommand::Slash(cmd));
                    }
                } else {
                    let _ = cmd_tx.send(AgentCommand::Prompt(text));
                    state.running = true;
                    state.status = "运行中… (Esc 中断)".to_string();
                }
            }
        }
        code => {
            if state.input.handle_key(code, key.modifiers) {
                update_completion(state);
            }
        }
    }
}

fn update_completion(state: &mut AppState) {
    if state.input.lines.len() != 1 {
        state.completion = None;
        return;
    }
    let line = &state.input.lines[0];
    let col = state.input.col;
    if line.starts_with('/') && !line.contains(char::is_whitespace) {
        let prefix = &line[..col.min(line.len())];
        let mut items: Vec<(String, String)> = BUILTIN_COMMANDS
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(n, d)| ((*n).to_string(), (*d).to_string()))
            .collect();
        for (name, desc) in &state.custom_commands {
            let full = format!("/{name}");
            if full.starts_with(prefix) && !items.iter().any(|(n, _)| n == &full) {
                items.push((full, desc.clone()));
            }
        }
        state.completion = if items.is_empty() {
            None
        } else {
            Some(CompletionState::Slash { items, selected: 0 })
        };
        return;
    }

    let before = &line[..col.min(line.len())];
    if let Some(at_pos) = before.rfind('@') {
        let token = &before[at_pos + 1..];
        if !token.contains(char::is_whitespace) {
            let matches = matching_files(&state.working_dir, token, 8);
            if !matches.is_empty() {
                state.completion = Some(CompletionState::Mention {
                    items: matches,
                    selected: 0,
                    start: at_pos,
                    end: col,
                });
                return;
            }
        }
    }
    state.completion = None;
}

fn matching_files(root: &Path, query: &str, limit: usize) -> Vec<String> {
    let query_lc = query.to_ascii_lowercase();
    let files = crate::tools::builtin::glob::collect_files(root, 1_000);
    let mut scored: Vec<(usize, String)> = files
        .into_iter()
        .filter_map(|p| {
            let rel = p
                .strip_prefix(root)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            let rel_lc = rel.to_ascii_lowercase();
            if query_lc.is_empty() {
                return Some((0, rel));
            }
            rel_lc.find(&query_lc).map(|pos| (pos + rel.len() / 8, rel))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(limit).map(|(_, r)| r).collect()
}

#[derive(Debug, Clone)]
enum CompletionState {
    Slash {
        items: Vec<(String, String)>,
        selected: usize,
    },
    Mention {
        items: Vec<String>,
        selected: usize,
        start: usize,
        end: usize,
    },
}

impl CompletionState {
    fn move_selection(&mut self, delta: isize) {
        let len = match self {
            Self::Slash { items, .. } => items.len(),
            Self::Mention { items, .. } => items.len(),
        };
        if len == 0 {
            return;
        }
        let selected = match self {
            Self::Slash { selected, .. } | Self::Mention { selected, .. } => selected,
        };
        let next = (*selected as isize + delta).rem_euclid(len as isize) as usize;
        *selected = next;
    }

    fn apply(self, input: &mut InputBuffer) {
        match self {
            Self::Slash { items, selected } => {
                if let Some((name, _)) = items.get(selected) {
                    input.set_text(&format!("{name} "));
                }
            }
            Self::Mention {
                items,
                selected,
                start,
                end,
            } => {
                if let Some(path) = items.get(selected) {
                    let needs_quotes = path.contains(char::is_whitespace);
                    let replacement = if needs_quotes {
                        format!("@\"{path}\" ")
                    } else {
                        format!("@{path} ")
                    };
                    let line = &mut input.lines[0];
                    line.replace_range(start..end.min(line.len()), &replacement);
                    input.row = 0;
                    input.col = start + replacement.len();
                }
            }
        }
    }

    fn render(&self, frame: &mut Frame, area: Rect) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        let title = match self {
            Self::Slash { .. } => " 命令 ",
            Self::Mention { .. } => " 文件 ",
        };
        let (items, selected): (Vec<ListItem>, usize) = match self {
            Self::Slash { items, selected } => (
                items
                    .iter()
                    .map(|(name, desc)| {
                        ListItem::new(Line::from(vec![
                            Span::styled(
                                format!(" {name:<16}"),
                                Style::default()
                                    .fg(theme::ACCENT)
                                    .add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(desc.clone(), Style::default().fg(theme::MUTED)),
                        ]))
                    })
                    .collect(),
                *selected,
            ),
            Self::Mention {
                items, selected, ..
            } => (
                items
                    .iter()
                    .map(|p| {
                        ListItem::new(Line::from(vec![
                            Span::styled(" @", Style::default().fg(theme::ACCENT_2)),
                            Span::styled(p.clone(), Style::default().fg(theme::TEXT)),
                        ]))
                    })
                    .collect(),
                *selected,
            ),
        };
        let mut list_state = ListState::default().with_selected(Some(selected));
        let list = List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(theme::border())
                    .title(Span::styled(title, Style::default().fg(theme::BORDER))),
            )
            .highlight_style(
                Style::default()
                    .bg(theme::SURFACE)
                    .fg(theme::ACCENT)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("❯ ");
        frame.render_stateful_widget(list, area, &mut list_state);
    }
}

#[derive(Debug, Default, Clone)]
pub struct InputBuffer {
    pub lines: Vec<String>,
    pub row: usize,
    pub col: usize,
}

impl InputBuffer {
    pub fn is_empty(&self) -> bool {
        self.lines.iter().all(String::is_empty)
    }

    pub fn text(&self) -> String {
        if self.lines.is_empty() {
            String::new()
        } else {
            self.lines.join("\n")
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.lines.push(String::new());
        self.row = 0;
        self.col = 0;
    }

    pub fn set_text(&mut self, text: &str) {
        self.lines = text.split('\n').map(str::to_string).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.lines.len() - 1;
        self.col = self.lines[self.row].len();
    }

    pub fn insert_char(&mut self, c: char) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        let line = &mut self.lines[self.row];
        let col = self.col.min(line.len());
        if c == '\n' {
            let rest = line.split_off(col);
            self.row += 1;
            self.col = 0;
            self.lines.insert(self.row, rest);
        } else {
            line.insert(col, c);
            self.col = col + c.len_utf8();
        }
    }

    pub fn insert_str(&mut self, text: &str) {
        for c in text.chars() {
            if c != '\r' {
                self.insert_char(c);
            }
        }
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            let line = &mut self.lines[self.row];
            if let Some((idx, _)) = line[..self.col].char_indices().next_back() {
                line.remove(idx);
                self.col = idx;
            }
        } else if self.row > 0 {
            let current = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.lines[self.row].len();
            self.lines[self.row].push_str(&current);
        }
    }

    fn delete(&mut self) {
        let line_len = self.lines[self.row].len();
        if self.col < line_len {
            self.lines[self.row].remove(self.col);
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
        }
    }

    pub fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.row = self.row.min(self.lines.len() - 1);
        self.col = self.col.min(self.lines[self.row].len());
        match code {
            KeyCode::Char(c) => {
                if modifiers.contains(KeyModifiers::CONTROL) {
                    match c {
                        'j' => self.insert_char('\n'),
                        'k' => self.lines[self.row].truncate(self.col),
                        'u' => {
                            self.lines[self.row].drain(..self.col);
                            self.col = 0;
                        }
                        _ => return false,
                    }
                } else {
                    self.insert_char(c);
                }
            }
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Left => {
                if self.col > 0 {
                    if let Some((idx, _)) =
                        self.lines[self.row][..self.col].char_indices().next_back()
                    {
                        self.col = idx;
                    }
                } else if self.row > 0 {
                    self.row -= 1;
                    self.col = self.lines[self.row].len();
                }
            }
            KeyCode::Right => {
                let len = self.lines[self.row].len();
                if self.col < len {
                    if let Some(ch) = self.lines[self.row][self.col..].chars().next() {
                        self.col += ch.len_utf8();
                    }
                } else if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = 0;
                }
            }
            KeyCode::Up => {
                if self.row > 0 {
                    self.row -= 1;
                    self.col = self.col.min(self.lines[self.row].len());
                }
            }
            KeyCode::Down => {
                if self.row + 1 < self.lines.len() {
                    self.row += 1;
                    self.col = self.col.min(self.lines[self.row].len());
                }
            }
            KeyCode::Home => self.col = 0,
            KeyCode::End => self.col = self.lines[self.row].len(),
            _ => return false,
        }
        true
    }
}

fn render(frame: &mut Frame, state: &AppState, session_label: Option<&str>) {
    let area = frame.area();
    let input_height = (state.input.lines.len() as u16 + 2).clamp(3, 8);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(5),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .split(area);

    // ── 顶栏：品牌徽章 + 模型 + 模式徽章 + 目录 ──
    let header = Line::from(vec![
        Span::styled(" AgentLoom ", theme::badge()),
        Span::styled(
            format!(" {} ", state.model),
            Style::default().fg(theme::ACCENT_2),
        ),
        Span::styled(
            format!(" {} ", mode_label(state.mode)),
            theme::mode_badge(state.mode),
        ),
        Span::styled(
            format!(" {} ", display_dir(&state.working_dir)),
            Style::default().fg(theme::MUTED),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), chunks[0]);

    // ── 对话区：圆角边框 + 滚动条 ──
    let lines = build_display_lines(&state.entries);
    let inner_width = chunks[1].width.saturating_sub(2).max(1) as usize;
    let view_height = chunks[1].height.saturating_sub(2) as usize;
    let total_height: usize = lines
        .iter()
        .map(|l| (l.width().max(1)).div_ceil(inner_width))
        .sum();
    let max_scroll = total_height.saturating_sub(view_height);
    let scroll_y = max_scroll
        .saturating_sub(state.scroll_from_bottom as usize)
        .min(u16::MAX as usize) as u16;

    let title: Line = if state.scroll_from_bottom > 0 {
        Line::from(vec![
            Span::styled(" Conversation ", Style::default().fg(theme::BORDER)),
            Span::styled(
                format!("↑{} ", state.scroll_from_bottom),
                Style::default().fg(theme::WARN),
            ),
            Span::styled("PgDn", Style::default().fg(theme::MUTED)),
            Span::styled(" 回到底部", Style::default().fg(theme::BORDER)),
        ])
    } else {
        Line::from(Span::styled(
            " Conversation ",
            Style::default().fg(theme::BORDER),
        ))
    };
    let conversation = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(theme::border())
                .title(title)
                .title_style(Style::default()),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0));
    frame.render_widget(conversation, chunks[1]);
    if total_height > view_height {
        let mut scrollbar_state =
            ScrollbarState::new(total_height.saturating_sub(1)).position(scroll_y as usize);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(None)
                .thumb_symbol("█")
                .track_style(Style::default().fg(theme::BORDER))
                .thumb_style(Style::default().fg(theme::ACCENT)),
            chunks[1],
            &mut scrollbar_state,
        );
    }

    // ── 输入区：圆角边框，运行中边框转黄 ──
    let input_title = if state.running {
        Line::from(vec![
            Span::styled(
                format!("{} 运行中 ", SPINNER[state.spinner_frame % SPINNER.len()]),
                Style::default().fg(theme::WARN),
            ),
            Span::styled("Esc 中断", Style::default().fg(theme::BORDER)),
            Span::styled(" · 仍可输入", Style::default().fg(theme::BORDER)),
        ])
    } else {
        Line::from(vec![
            Span::styled("Enter", Style::default().fg(theme::ACCENT_2)),
            Span::styled(" 发送 ", Style::default().fg(theme::BORDER)),
            Span::styled("Shift+Enter", Style::default().fg(theme::ACCENT_2)),
            Span::styled(" 换行 ", Style::default().fg(theme::BORDER)),
            Span::styled("Tab", Style::default().fg(theme::ACCENT_2)),
            Span::styled(" 补全 ", Style::default().fg(theme::BORDER)),
            Span::styled("@文件", Style::default().fg(theme::ACCENT_2)),
            Span::styled(" 附件", Style::default().fg(theme::BORDER)),
        ])
    };
    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if state.running {
            theme::WARN
        } else {
            theme::ACCENT
        }))
        .title(input_title.alignment(Alignment::Right))
        .title_bottom(Line::from(Span::styled(
            format!(" {:?} ", state.mode),
            theme::mode_badge(state.mode),
        )));
    let input_text: Vec<Line> = if state.input.is_empty() {
        vec![Line::from(Span::styled(
            "输入消息，/ 查看命令，@ 引用文件…",
            Style::default().fg(theme::MUTED),
        ))]
    } else {
        state
            .input
            .lines
            .iter()
            .map(|l| Line::from(l.clone()))
            .collect()
    };
    let input_para = Paragraph::new(input_text).block(input_block).scroll((
        state.input.row.saturating_sub(input_height as usize - 3) as u16,
        0,
    ));
    frame.render_widget(input_para, chunks[2]);

    let inner_x = chunks[2].x + 1;
    let inner_y = chunks[2].y + 1;
    let visible_row_offset = state.input.row.saturating_sub(input_height as usize - 3) as u16;
    let cursor_x = inner_x
        + state
            .input
            .col
            .min(chunks[2].width.saturating_sub(2) as usize) as u16;
    let cursor_y = inner_y + (state.input.row as u16).saturating_sub(visible_row_offset);
    if cursor_y < chunks[2].bottom().saturating_sub(1) {
        frame.set_cursor_position((cursor_x, cursor_y));
    }

    // ── 状态栏：左状态 + 右侧统计 ──
    let status_color = if state.running || state.status.starts_with("[error]") {
        theme::WARN
    } else {
        theme::MUTED
    };
    let spinner = if state.running {
        format!("{} ", SPINNER[state.spinner_frame % SPINNER.len()])
    } else {
        String::new()
    };
    let status_line = Line::from(vec![
        Span::styled(
            format!(" {spinner}{}", state.status),
            Style::default().fg(status_color),
        ),
        Span::styled(
            format!(
                " ~{} tok · {} msg{}",
                state.estimated_tokens,
                state.message_count,
                session_label.map(|s| format!(" · {s}")).unwrap_or_default()
            ),
            Style::default().fg(theme::BORDER),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(status_line).alignment(Alignment::Left),
        chunks[3],
    );

    if let Some(comp) = &state.completion {
        let popup_height = match comp {
            CompletionState::Slash { items, .. } => (items.len() as u16 + 2).min(12),
            CompletionState::Mention { items, .. } => (items.len() as u16 + 2).min(12),
        };
        let popup_area = Rect {
            x: chunks[2].x + 1,
            y: chunks[2].y.saturating_sub(popup_height),
            width: chunks[2].width.saturating_sub(2).min(96),
            height: popup_height,
        };
        frame.render_widget(Clear, popup_area);
        comp.render(frame, popup_area);
    }

    if let Some(pending) = &state.approval {
        render_approval(frame, chunks[1], pending);
    }
}

fn mode_label(mode: PermissionMode) -> String {
    match mode {
        PermissionMode::ReadOnly => "只读".to_string(),
        PermissionMode::Plan => "计划".to_string(),
        PermissionMode::AcceptEdits => "自动改文件".to_string(),
        PermissionMode::Auto => "自动".to_string(),
    }
}

/// Windows canonicalize 前缀 `\\?\` 会让路径显示变长，剥掉以便阅读。
fn display_dir(dir: &Path) -> String {
    let s = dir.display().to_string();
    s.trim_start_matches("\\\\?\\").to_string()
}

fn render_approval(frame: &mut Frame, area: Rect, pending: &PendingApproval) {
    let is_plan = pending.request.tool_name == "ExitPlanMode";
    let accent = if is_plan { theme::SPECIAL } else { theme::WARN };
    let max_width = area.width.saturating_sub(8).clamp(28, 92) as usize;
    let inner_width = max_width.saturating_sub(8);

    let title = if is_plan {
        " 计划审批 · Plan Approval "
    } else {
        " 工具审批 · Tool Approval "
    };

    let mut body_lines: Vec<Line> = Vec::new();
    if is_plan {
        let plan = pending
            .request
            .arguments
            .get("plan")
            .and_then(|v| v.as_str())
            .unwrap_or(&pending.request.target);
        body_lines.push(Line::from(Span::styled(
            plan.to_string(),
            Style::default().fg(theme::TEXT),
        )));
    } else {
        let reason = if pending.request.reason.is_empty() {
            pending.request.tool_name.clone()
        } else {
            pending.request.reason.clone()
        };
        body_lines.push(Line::from(vec![
            Span::styled(" 原因 ", Style::default().fg(theme::MUTED)),
            Span::styled(
                truncate(&reason, inner_width),
                Style::default().fg(theme::TEXT),
            ),
        ]));
        body_lines.push(Line::from(vec![
            Span::styled(" 目标 ", Style::default().fg(theme::MUTED)),
            Span::styled(
                truncate(&pending.request.target, inner_width),
                Style::default().fg(theme::ACCENT_2),
            ),
        ]));
        body_lines.push(Line::from(""));
        // 参数按 key: value 展示，长值截断。
        let mut keys: Vec<&String> = pending
            .request
            .arguments
            .as_object()
            .map(|m| m.keys().collect())
            .unwrap_or_default();
        keys.sort();
        let arg_count = keys.len();
        for key in keys {
            let value = pending.request.arguments[key].as_str().unwrap_or("");
            body_lines.push(Line::from(vec![
                Span::styled(
                    format!(" {key} "),
                    Style::default()
                        .fg(theme::ACCENT)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    truncate(
                        &value.replace('\n', " ⏎ "),
                        inner_width.saturating_sub(key.len() + 2),
                    ),
                    Style::default().fg(theme::TEXT),
                ),
            ]));
        }
        if arg_count == 0 {
            let raw = serde_json::to_string_pretty(&pending.request.arguments).unwrap_or_default();
            body_lines.push(Line::from(Span::styled(
                truncate(&raw, inner_width),
                Style::default().fg(theme::MUTED),
            )));
        }
    }

    let footer = Line::from(vec![
        Span::styled(" y ", Style::default().fg(Color::Black).bg(accent)),
        Span::styled(
            if is_plan {
                " 批准 "
            } else {
                " 允许一次 "
            },
            Style::default().fg(theme::TEXT),
        ),
        Span::raw("  "),
        if !is_plan {
            Span::styled(" a ", Style::default().fg(Color::Black).bg(theme::ACCENT_2))
        } else {
            Span::raw("   ")
        },
        if !is_plan {
            Span::styled(" 本会话总是允许 ", Style::default().fg(theme::TEXT))
        } else {
            Span::raw("")
        },
        Span::raw("  "),
        Span::styled(
            " n/Esc ",
            Style::default().fg(Color::Black).bg(theme::BORDER),
        ),
        Span::styled(" 拒绝 ", Style::default().fg(theme::TEXT)),
    ]);

    // 尺寸按内容自适应：宽度跟随最长正文行，高度为正文 + 边框 + 按键行。
    let content_width = body_lines
        .iter()
        .map(|l| l.width())
        .max()
        .unwrap_or(24)
        .clamp(24, inner_width);
    let width = (content_width as u16 + 8).min(area.width.max(20));
    let wanted_height = body_lines.len() as u16 + 5;
    let height = wanted_height.clamp(8, area.height.max(8));
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let popup = Rect {
        x,
        y,
        width,
        height,
    };
    frame.render_widget(Clear, popup);

    let paragraph = Paragraph::new(body_lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(accent))
                .title(Span::styled(title, Style::default().fg(accent)))
                .title_bottom(footer.alignment(Alignment::Center))
                .padding(ratatui::widgets::Padding::horizontal(1)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, popup);
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let kept: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

fn build_display_lines(entries: &[DisplayEntry]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for entry in entries {
        match entry {
            DisplayEntry::User(text) => {
                lines.push(Line::from(""));
                for (idx, l) in text.lines().enumerate() {
                    if idx == 0 {
                        lines.push(Line::from(vec![
                            Span::styled(" ❯ ", theme::badge()),
                            Span::styled(
                                l.to_string(),
                                Style::default()
                                    .fg(theme::TEXT)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ]));
                    } else {
                        lines.push(Line::from(vec![
                            Span::raw("   "),
                            Span::styled(
                                l.to_string(),
                                Style::default()
                                    .fg(theme::TEXT)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ]));
                    }
                }
            }
            DisplayEntry::Assistant(text) => {
                let mut md = markdown::render_markdown(text);
                if md.is_empty() {
                    md.push(Line::from(""));
                }
                lines.extend(md);
            }
            DisplayEntry::Reasoning(text) => {
                for l in text.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("  {l}"),
                        Style::default()
                            .fg(theme::MUTED)
                            .add_modifier(Modifier::ITALIC),
                    )));
                }
            }
            DisplayEntry::ToolCall { name, summary } => {
                lines.push(Line::from(vec![
                    Span::styled("  ▸ ", Style::default().fg(theme::ACCENT)),
                    Span::styled(
                        name.clone(),
                        Style::default()
                            .fg(theme::ACCENT)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" {summary}"), Style::default().fg(theme::MUTED)),
                ]));
            }
            DisplayEntry::ToolResult {
                name,
                is_error,
                body,
            } => {
                let (color, tag) = if *is_error {
                    (theme::BAD, "✗")
                } else {
                    (theme::GOOD, "✓")
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {tag} "), Style::default().fg(color)),
                    Span::styled(
                        name.clone(),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                ]));
                if body.contains("@@")
                    && body
                        .lines()
                        .any(|l| l.starts_with('+') || l.starts_with('-'))
                {
                    for l in body.lines() {
                        let style = if l.starts_with('+') && !l.starts_with("+++") {
                            Style::default()
                                .fg(theme::GOOD)
                                .bg(theme::SURFACE)
                                .add_modifier(Modifier::BOLD)
                        } else if l.starts_with('-') && !l.starts_with("---") {
                            Style::default()
                                .fg(theme::BAD)
                                .bg(theme::SURFACE)
                                .add_modifier(Modifier::BOLD)
                        } else if l.starts_with("@@") {
                            Style::default().fg(theme::ACCENT_2)
                        } else {
                            Style::default().fg(theme::MUTED)
                        };
                        lines.push(Line::from(Span::styled(format!("    {l} "), style)));
                    }
                } else {
                    for l in body.lines() {
                        lines.push(Line::from(Span::styled(
                            format!("    {l}"),
                            Style::default().fg(if *is_error { theme::BAD } else { theme::MUTED }),
                        )));
                    }
                }
            }
            DisplayEntry::System(text) => {
                for l in text.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("  ⓘ {l}"),
                        Style::default().fg(theme::MUTED),
                    )));
                }
            }
            DisplayEntry::Error(text) => {
                for l in text.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("  ✗ {l}"),
                        Style::default().fg(theme::BAD).add_modifier(Modifier::BOLD),
                    )));
                }
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_buffer_handles_multiline_and_unicode_editing() {
        let mut buf = InputBuffer::default();
        buf.insert_str("你好a");
        assert_eq!(buf.col, 7);
        buf.handle_key(KeyCode::Backspace, KeyModifiers::empty());
        assert_eq!(buf.text(), "你好");
        assert_eq!(buf.col, 6);
        buf.insert_char('\n');
        buf.insert_str("world");
        assert_eq!(buf.text(), "你好\nworld");
        buf.handle_key(KeyCode::Left, KeyModifiers::empty());
        buf.handle_key(KeyCode::Up, KeyModifiers::empty());
        assert_eq!(buf.row, 0);
        buf.handle_key(KeyCode::End, KeyModifiers::empty());
        buf.insert_char('!');
        assert_eq!(buf.text(), "你好!\nworld");
        buf.handle_key(KeyCode::Down, KeyModifiers::empty());
        buf.handle_key(KeyCode::Home, KeyModifiers::empty());
        buf.handle_key(KeyCode::Backspace, KeyModifiers::empty());
        assert_eq!(buf.text(), "你好!world");
    }

    #[test]
    fn matching_files_ranks_prefix_matches() {
        let dir = std::env::temp_dir().join(format!("ai_tui_files_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("README.md"), "docs").unwrap();
        let files = matching_files(&dir, "main", 5);
        assert!(files.iter().any(|f| f == "src/main.rs"), "{files:?}");
        std::fs::remove_dir_all(dir).ok();
    }
}
