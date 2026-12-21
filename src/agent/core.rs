use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use async_openai::types::chat::{
    ChatCompletionMessageToolCalls, ChatCompletionRequestMessage, ChatCompletionStreamOptions,
    ChatCompletionToolChoiceOption, CreateChatCompletionRequest, CreateChatCompletionRequestArgs,
    CreateChatCompletionResponse, ToolChoiceOptions,
};
use async_stream::try_stream;
use backon::{ExponentialBuilder, Retryable};
use futures::{Stream, StreamExt};
use serde_json::Value;

use crate::{
    cancel::{CancellationToken, CancelledError},
    llm::{
        model::{ChatModel, ModelStream, OpenAiModel},
        retry::{is_context_overflow, is_retryable_error},
        semaphore::get_semaphore,
    },
    mcp::{McpClient, McpServerStatus, McpTool},
    tools::{
        PermissionManager, PermissionMode, ToolApprover, ToolContext, ToolOutput, ToolRegistry,
    },
};

use super::{
    accumulator::StreamAccumulator,
    auto_memory::{AutoMemoryStore, render_auto_memory_section},
    config::AgentConfig,
    event::{AgentEvent, AgentRunResult, TokenUsage},
    history::{ConversationHistory, render_transcript},
    memory::{home_dir, load_project_memory, render_memory_section},
    mentions::expand_mentions,
    session::{LoadedSession, SessionStore, session_dir_in, system_message},
    skills::SkillCatalog,
    subagent::SubagentTool,
};

const COMPACT_SYSTEM_PROMPT: &str = r#"You are a context compaction assistant. Summarize the conversation transcript concisely but thoroughly so another agent can continue the task seamlessly.
Preserve:
1. The user's original goal and constraints.
2. Key decisions, discoveries, and exact file paths touched.
3. Important tool outputs (errors, test results, signatures).
4. Current progress and remaining next steps.
Output plain markdown without preamble."#;

struct ToolInvocation {
    id: String,
    name: String,
    arguments: Result<Value, String>,
    read_only: bool,
}

pub struct Agent {
    model: Arc<dyn ChatModel>,
    pub config: AgentConfig,
    pub tools: ToolRegistry,
    pub history: ConversationHistory,
    ctx: ToolContext,
    system_prompt: String,
    memory_sources: Vec<PathBuf>,
    auto_memory: Option<Arc<AutoMemoryStore>>,
    session: Option<SessionStore>,
    persisted_len: usize,
    mcp_status: Vec<McpServerStatus>,
}

impl Agent {
    pub fn new(config: AgentConfig) -> anyhow::Result<Self> {
        Self::with_resume_target(config, None)
    }

    pub fn with_resume_target(config: AgentConfig, resume: Option<&Path>) -> anyhow::Result<Self> {
        let model: Arc<dyn ChatModel> = Arc::new(OpenAiModel::from_env());
        let mut tools = ToolRegistry::new().with_builtin_tools();
        let subagent = SubagentTool::new(model.clone(), config.clone(), tools.clone());
        tools.register(subagent);
        match resume {
            Some(path) => Self::resume_with_model(model, config, tools, path),
            None => Self::with_model(model, config, tools),
        }
    }

    pub fn with_model(
        model: Arc<dyn ChatModel>,
        mut config: AgentConfig,
        mut tools: ToolRegistry,
    ) -> anyhow::Result<Self> {
        if !config.load_mcp {
            config.mcp_servers.clear();
        }
        let auto_memory = if config.auto_memory {
            AutoMemoryStore::for_project(&config.working_dir, config.auto_memory_dir.as_deref())
                .map(Arc::new)
        } else {
            tools
                .remove("SaveMemory")
                .remove("ReadMemory")
                .remove("DeleteMemory");
            None
        };
        let permissions = PermissionManager::new(
            config.permission_mode,
            config.permission_rules.clone(),
            config.approver.clone(),
        );
        let mut ctx = ToolContext::with_permissions(
            &config.working_dir,
            permissions,
            CancellationToken::new(),
        );
        ctx.auto_memory = auto_memory.clone();
        if !config.load_skills {
            ctx.skills = Arc::new(SkillCatalog::default());
        }
        if let Ok(mut perms) = ctx.permissions.lock() {
            perms.set_working_dir(ctx.working_dir.clone());
        }
        let plan_file = config
            .plan_file
            .clone()
            .unwrap_or_else(|| default_plan_file(&ctx.working_dir));
        ctx.set_plan_file(Some(plan_file));

        let (base_prompt, memory_sources) = build_system_prompt(
            &config,
            &ctx.skills,
            &ctx.custom_agents,
            auto_memory.as_deref(),
        );
        let system_prompt = compose_system_prompt(
            &base_prompt,
            config.permission_mode,
            ctx.plan_file().as_deref(),
            false,
        );
        let history = ConversationHistory::new(&system_prompt)?;
        let session = if config.persist_session {
            let created = match config.session_dir.as_deref() {
                Some(root) => {
                    SessionStore::create_in(root, &config.working_dir, &config.model, &base_prompt)
                }
                None => SessionStore::create(&config.working_dir, &config.model, &base_prompt),
            };
            match created {
                Ok(store) => Some(store),
                Err(err) => {
                    tracing::warn!("Failed to create session store: {err:#}");
                    None
                }
            }
        } else {
            None
        };
        let persisted_len = history.messages().len();
        let mut agent = Self {
            model,
            config,
            tools,
            history,
            ctx,
            system_prompt: base_prompt,
            memory_sources,
            auto_memory,
            session,
            persisted_len,
            mcp_status: Vec::new(),
        };
        agent.refresh_tool_search();
        Ok(agent)
    }

    fn refresh_tool_search(&mut self) {
        const CORE_TOOLS: &[&str] = &[
            "Read",
            "Write",
            "Edit",
            "Glob",
            "Grep",
            "Bash",
            "BashOutput",
            "KillShell",
            "TodoList",
            "Skill",
            "ExitPlanMode",
            "Task",
            "TaskOutput",
            "TaskStop",
            "SaveMemory",
            "ReadMemory",
            "DeleteMemory",
            "ToolSearch",
        ];
        let threshold = self.config.tool_search_threshold;
        let enabled = threshold > 0 && self.tools.len() > threshold;
        let mut deferred = std::collections::BTreeMap::new();
        if enabled {
            for name in self.tools.names() {
                if CORE_TOOLS.contains(&name.as_str()) {
                    continue;
                }
                if let Some(tool) = self.tools.get(&name) {
                    deferred.insert(
                        name.clone(),
                        crate::tools::tool_search::DeferredTool {
                            name,
                            description: tool.description().to_string(),
                            definition: tool.to_chat_tool(),
                        },
                    );
                }
            }
        }
        if let Ok(mut state) = self.ctx.tool_search.lock() {
            let activated = std::mem::take(&mut state.activated);
            state.enabled = enabled && !deferred.is_empty();
            state.deferred = deferred;
            let next_activated = activated
                .into_iter()
                .filter(|name| state.deferred.contains_key(name))
                .collect();
            state.activated = next_activated;
        }
        if let Err(err) = self.refresh_system_prompt() {
            tracing::warn!("Failed to refresh system prompt: {err:#}");
        }
    }

    pub fn resume_with_model(
        model: Arc<dyn ChatModel>,
        mut config: AgentConfig,
        tools: ToolRegistry,
        session_path: &Path,
    ) -> anyhow::Result<Self> {
        let loaded = SessionStore::load(session_path)?;
        if !loaded.model.trim().is_empty() {
            config.model = loaded.model.clone();
        }
        let persist = config.persist_session;
        config.persist_session = false;
        let mut agent = Self::with_model(model, config, tools)?;
        agent.apply_loaded_session(session_path, loaded, persist)?;
        Ok(agent)
    }

    pub fn resume_session(&mut self, session_path: &Path) -> anyhow::Result<String> {
        let loaded = SessionStore::load(session_path)?;
        if !loaded.model.trim().is_empty() {
            self.config.model = loaded.model.clone();
        }
        let session_id = loaded.session_id.clone();
        self.apply_loaded_session(session_path, loaded, self.config.persist_session)?;
        Ok(session_id)
    }

    fn apply_loaded_session(
        &mut self,
        session_path: &Path,
        loaded: LoadedSession,
        persist: bool,
    ) -> anyhow::Result<()> {
        if !self.config.load_skills {
            self.ctx.skills = Arc::new(SkillCatalog::default());
        }
        let (base_prompt, memory_sources) = build_system_prompt(
            &self.config,
            &self.ctx.skills,
            &self.ctx.custom_agents,
            self.auto_memory.as_deref(),
        );
        let system_prompt = compose_system_prompt(
            &base_prompt,
            self.permission_mode(),
            self.ctx.plan_file().as_deref(),
            self.tool_search_enabled(),
        );
        let mut messages = loaded.messages;
        if messages.is_empty() {
            messages.push(system_message(&system_prompt)?);
        } else {
            messages[0] = system_message(&system_prompt)?;
        }
        self.history = ConversationHistory::from_messages(messages)?;
        self.system_prompt = base_prompt;
        self.memory_sources = memory_sources;
        self.ctx.clear_file_states();
        self.persisted_len = self.history.messages().len();
        self.session = if persist {
            Some(SessionStore::open_append(session_path)?)
        } else {
            None
        };
        Ok(())
    }

    pub fn model(&self) -> &Arc<dyn ChatModel> {
        &self.model
    }

    pub fn working_dir(&self) -> &std::path::Path {
        &self.ctx.working_dir
    }

    pub fn permission_mode(&self) -> PermissionMode {
        self.ctx.permission_mode()
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.ctx.set_permission_mode(mode);
        self.config.permission_mode = mode;
        if let Err(err) = self.refresh_system_prompt() {
            tracing::warn!("Failed to refresh system prompt: {err:#}");
        }
    }

    pub fn plan_file(&self) -> Option<PathBuf> {
        self.ctx.plan_file()
    }

    pub fn skills(&self) -> &SkillCatalog {
        &self.ctx.skills
    }

    pub fn background_tasks(&self) -> Vec<super::subagent::BackgroundTaskInfo> {
        self.ctx.background_tasks.list()
    }

    pub fn mcp_status(&self) -> &[McpServerStatus] {
        &self.mcp_status
    }

    pub fn checkpoints(&self) -> Vec<super::checkpoint::CheckpointInfo> {
        self.ctx
            .checkpoints
            .lock()
            .map(|s| s.list())
            .unwrap_or_default()
    }

    pub fn hooks(&self) -> &super::hooks::HookRunner {
        &self.ctx.hooks
    }

    pub fn custom_agents(&self) -> &super::agents::AgentCatalog {
        &self.ctx.custom_agents
    }

    pub fn custom_commands(&self) -> &super::commands::CommandCatalog {
        &self.ctx.custom_commands
    }

    pub fn expand_custom_command(&self, prompt: &str) -> Option<String> {
        let trimmed = prompt.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        let (name, args) = match rest.split_once(char::is_whitespace) {
            Some((n, a)) => (n, a.trim()),
            None => (rest, ""),
        };
        self.ctx.custom_commands.expand(name, args)
    }

    fn tool_search_enabled(&self) -> bool {
        self.ctx
            .tool_search
            .lock()
            .map(|s| s.enabled)
            .unwrap_or(false)
    }

    fn hook_base(&self) -> super::hooks::HookBase {
        super::hooks::HookBase {
            session_id: self.session_id().unwrap_or("").to_string(),
            cwd: self.ctx.working_dir.clone(),
        }
    }

    pub fn rewind(&mut self, steps: usize) -> anyhow::Result<super::checkpoint::RewindOutcome> {
        let outcome = self
            .ctx
            .checkpoints
            .lock()
            .map_err(|_| anyhow::anyhow!("Checkpoint lock poisoned"))?
            .rewind(steps)?;
        self.history.truncate(outcome.history_len);
        self.ctx.clear_file_states();
        self.refresh_system_prompt()?;
        if let Some(session) = self.session.as_mut() {
            session.record_rewind(self.history.messages().len())?;
            self.persisted_len = self.history.messages().len();
        }
        Ok(outcome)
    }

    pub async fn connect_configured_mcp(&mut self) -> Vec<McpServerStatus> {
        if !self.config.load_mcp || self.config.mcp_servers.is_empty() {
            return Vec::new();
        }
        let servers = self.config.mcp_servers.clone();
        let mut statuses = Vec::new();
        for (name, server_cfg) in servers {
            if server_cfg.disabled {
                continue;
            }
            match McpClient::connect(
                &name,
                &server_cfg,
                &self.ctx.working_dir,
                &self.ctx.cancellation,
            )
            .await
            {
                Ok((client, defs)) => {
                    let tool_count = defs.len();
                    for def in defs {
                        self.tools.register(McpTool::new(client.clone(), def));
                    }
                    statuses.push(McpServerStatus {
                        name,
                        connected: true,
                        tool_count,
                        error: None,
                    });
                }
                Err(err) => {
                    statuses.push(McpServerStatus {
                        name,
                        connected: false,
                        tool_count: 0,
                        error: Some(format!("{err:#}")),
                    });
                }
            }
        }
        if self.tools.contains("Task") {
            let subagent =
                SubagentTool::new(self.model.clone(), self.config.clone(), self.tools.clone());
            self.tools.register(subagent);
        }
        self.mcp_status = statuses.clone();
        self.refresh_tool_search();
        statuses
    }

    fn refresh_system_prompt(&mut self) -> anyhow::Result<()> {
        let prompt = compose_system_prompt(
            &self.system_prompt,
            self.permission_mode(),
            self.ctx.plan_file().as_deref(),
            self.tool_search_enabled(),
        );
        self.history.set_system_prompt(&prompt)
    }

    pub fn set_approver(&mut self, approver: Option<ToolApprover>) {
        self.ctx.set_approver(approver);
    }

    pub fn set_model(&mut self, model: impl Into<String>) {
        self.config.model = model.into();
    }

    pub fn clear_history(&mut self) -> anyhow::Result<()> {
        self.history = ConversationHistory::new(&self.system_prompt)?;
        self.refresh_system_prompt()?;
        self.ctx.clear_file_states();
        if let Some(session) = self.session.as_mut() {
            session.record_cleared()?;
        }
        self.persisted_len = self.history.messages().len();
        Ok(())
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|s| s.session_id.as_str())
    }

    pub fn memory_sources(&self) -> &[PathBuf] {
        &self.memory_sources
    }

    pub fn auto_memory_dir(&self) -> Option<&Path> {
        self.auto_memory.as_ref().map(|store| store.root())
    }

    fn sync_session(&mut self) -> anyhow::Result<()> {
        if let Some(session) = self.session.as_mut() {
            if self.persisted_len > self.history.messages().len() {
                self.persisted_len = 1;
            }
            let new_messages = &self.history.messages()[self.persisted_len..];
            if !new_messages.is_empty() {
                session.append_messages(new_messages)?;
                self.persisted_len = self.history.messages().len();
            }
        }
        Ok(())
    }

    async fn recover_context_overflow(
        &mut self,
        stage: usize,
    ) -> anyhow::Result<Option<AgentEvent>> {
        let before_tokens = self.history.estimated_tokens();
        if stage == 1 {
            let keep_recent = self.config.keep_recent_messages;
            let freed = self.history.prune_old_tool_outputs(keep_recent, 400);
            if freed > 0 {
                if let Some(session) = self.session.as_mut() {
                    session.record_pruned(keep_recent, 400)?;
                }
                return Ok(Some(AgentEvent::Compacted {
                    before_tokens,
                    after_tokens: self.history.estimated_tokens(),
                }));
            }
        }
        if let Some((before, after)) = self.compact_now().await? {
            return Ok(Some(AgentEvent::Compacted {
                before_tokens: before,
                after_tokens: after,
            }));
        }
        Ok(None)
    }

    pub fn estimated_tokens(&self) -> usize {
        self.history.estimated_tokens()
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.tools.names()
    }

    pub async fn run(&mut self, prompt: &str) -> anyhow::Result<AgentRunResult> {
        self.run_with_cancel(prompt, CancellationToken::new()).await
    }

    pub async fn run_with_cancel(
        &mut self,
        prompt: &str,
        token: CancellationToken,
    ) -> anyhow::Result<AgentRunResult> {
        let mut final_text = String::new();
        let mut turns = 0;
        let mut usage = TokenUsage::default();
        {
            let stream = self.run_stream_with_cancel(prompt, token);
            futures::pin_mut!(stream);
            while let Some(event) = stream.next().await {
                if let AgentEvent::Done {
                    final_text: text,
                    total_turns,
                    total_usage,
                } = event?
                {
                    final_text = text;
                    turns = total_turns;
                    usage = total_usage;
                }
            }
        }
        Ok(AgentRunResult {
            final_text,
            turns,
            usage,
            messages: self.history.messages().to_vec(),
        })
    }

    pub fn run_stream<'a>(
        &'a mut self,
        prompt: &'a str,
    ) -> impl Stream<Item = anyhow::Result<AgentEvent>> + 'a {
        self.run_stream_with_cancel(prompt, CancellationToken::new())
    }

    #[allow(clippy::collapsible_if)]
    pub fn run_stream_with_cancel<'a>(
        &'a mut self,
        prompt: &'a str,
        token: CancellationToken,
    ) -> impl Stream<Item = anyhow::Result<AgentEvent>> + 'a {
        try_stream! {
            token.check()?;
            self.ctx.cancellation = token.clone();
            self.refresh_system_prompt()?;
            let expanded_command = self.expand_custom_command(prompt);
            let mut effective_prompt = expanded_command.unwrap_or_else(|| prompt.to_string());
            if !self.ctx.hooks.is_empty() {
                match self
                    .ctx
                    .hooks
                    .run_user_prompt_submit(&effective_prompt, &self.hook_base())
                    .await
                {
                    Ok(Some(extra)) => {
                        effective_prompt
                            .push_str(&format!("\n\n<hook-context>\n{extra}\n</hook-context>"));
                    }
                    Ok(None) => {}
                    Err(block) => {
                        Err(anyhow::anyhow!("Prompt blocked by hook: {}", block.reason))?
                    }
                }
            }
            if let Ok(mut store) = self.ctx.checkpoints.lock() {
                store.begin_turn(prompt, self.history.messages().len());
            }
            let expansion = expand_mentions(&effective_prompt, &self.ctx);
            if !expansion.attached.is_empty() {
                let files = expansion
                    .attached
                    .iter()
                    .map(|p| {
                        p.strip_prefix(&self.ctx.working_dir)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .replace('\\', "/")
                    })
                    .collect();
                yield AgentEvent::MentionsAttached { files };
            }
            self.history.push_user(&expansion.text)?;
            self.sync_session()?;
            let mut total_usage = TokenUsage::default();
            let mut final_text = String::new();
            let mut turn = 0;
            let mut stop_hook_active = false;

            loop {
                if token.is_cancelled() {
                    Err(CancelledError)?;
                }
                if turn >= self.config.max_turns {
                    Err(anyhow::anyhow!(
                        "Agent reached maximum turn limit ({})",
                        self.config.max_turns
                    ))?;
                }
                self.refresh_system_prompt()?;
                turn += 1;
                yield AgentEvent::TurnStart { turn };

                if self.history.needs_compaction(self.config.compact_threshold_tokens) {
                    if let Some((before_tokens, after_tokens)) =
                        self.compact_with_trigger("auto").await?
                    {
                        yield AgentEvent::Compacted {
                            before_tokens,
                            after_tokens,
                        };
                    }
                }

                let mut recovery_stage = 0;
                let finished = 'request: loop {
                    let request = self.build_request()?;
                    let stream_result = tokio::select! {
                        _ = token.cancelled() => Err(CancelledError.into()),
                        res = self.create_stream_with_retry(request) => res,
                    };
                    let mut stream = match stream_result {
                        Ok(stream) => stream,
                        Err(err) => {
                            if is_context_overflow(&err) && recovery_stage < 2 {
                                recovery_stage += 1;
                                if let Some(event) =
                                    self.recover_context_overflow(recovery_stage).await?
                                {
                                    yield event;
                                    continue 'request;
                                }
                            }
                            Err(err)?
                        }
                    };
                    let mut acc = StreamAccumulator::new();
                    let finished = loop {
                        let next = tokio::select! {
                            _ = token.cancelled() => None,
                            item = stream.next() => item,
                        };
                        match next {
                            Some(Ok(chunk)) => {
                                if let Some(reasoning) = chunk.reasoning {
                                    yield AgentEvent::ReasoningDelta(reasoning);
                                }
                                for delta in acc.push_chunk(chunk.response) {
                                    yield AgentEvent::TextDelta(delta);
                                }
                            }
                            Some(Err(err)) => {
                                let err = anyhow::Error::from(err);
                                if acc.is_empty()
                                    && is_context_overflow(&err)
                                    && recovery_stage < 2
                                {
                                    recovery_stage += 1;
                                    if let Some(event) =
                                        self.recover_context_overflow(recovery_stage).await?
                                    {
                                        yield event;
                                        continue 'request;
                                    }
                                }
                                Err(err)?;
                            }
                            None => {
                                if token.is_cancelled() {
                                    let partial = acc.content_so_far();
                                    if !partial.is_empty() {
                                        self.history.push_assistant(partial, &[])?;
                                        self.sync_session()?;
                                    }
                                    Err(CancelledError)?;
                                }
                                break acc.finish();
                            }
                        }
                    };
                    break finished;
                };
                if let Some(usage) = &finished.usage {
                    total_usage.add(usage);
                    self.history
                        .observe_prompt_tokens(usage.prompt_tokens as usize);
                }
                if !finished.content.is_empty() {
                    final_text = finished.content.clone();
                }
                self.history
                    .push_assistant(&finished.content, &finished.tool_calls)?;
                self.sync_session()?;
                yield AgentEvent::TurnEnd {
                    turn,
                    finish_reason: finished.finish_reason,
                    usage: finished.usage.clone(),
                };

                if finished.tool_calls.is_empty() {
                    if !self.ctx.hooks.is_empty() {
                        if let Some(block) =
                            self.ctx.hooks.run_stop(stop_hook_active, &self.hook_base()).await
                        {
                            stop_hook_active = true;
                            self.history
                                .push_user(&format!("[Stop hook feedback]\n{}", block.reason))?;
                            self.sync_session()?;
                            continue;
                        }
                    }
                    if let Ok(mut store) = self.ctx.checkpoints.lock() {
                        store.end_turn();
                    }
                    yield AgentEvent::Done {
                        final_text: final_text.clone(),
                        total_turns: turn,
                        total_usage: total_usage.clone(),
                    };
                    break;
                }

                let invocations = self.prepare_invocations(&finished.tool_calls);
                for inv in &invocations {
                    let arguments = match &inv.arguments {
                        Ok(value) => value.clone(),
                        Err(raw) => Value::String(raw.clone()),
                    };
                    yield AgentEvent::ToolCall {
                        id: inv.id.clone(),
                        name: inv.name.clone(),
                        arguments,
                    };
                }

                let outputs = self.execute_invocations(&invocations, &token).await;
                for (inv, output) in invocations.iter().zip(outputs) {
                    yield AgentEvent::ToolResult {
                        id: inv.id.clone(),
                        name: inv.name.clone(),
                        output: output.clone(),
                    };
                    self.history.push_tool_result(&inv.id, &output.content)?;
                }
                self.sync_session()?;
                if token.is_cancelled() {
                    Err(CancelledError)?;
                }
            }
        }
    }

    fn build_request(&self) -> anyhow::Result<CreateChatCompletionRequest> {
        let mut builder = CreateChatCompletionRequestArgs::default();
        builder
            .model(&self.config.model)
            .messages(self.history.messages().to_vec())
            .max_tokens(self.config.max_tokens)
            .stream_options(ChatCompletionStreamOptions {
                include_usage: Some(true),
                include_obfuscation: None,
            });
        if let Some(temp) = self.config.temperature {
            builder.temperature(temp);
        }
        if !self.tools.is_empty() {
            let defs = self.tools.definitions();
            let defs = match self.ctx.tool_search.lock() {
                Ok(state) => state.filter_definitions(defs),
                Err(_) => defs,
            };
            if !defs.is_empty() {
                builder.tools(defs);
                builder.tool_choice(ChatCompletionToolChoiceOption::Mode(
                    ToolChoiceOptions::Auto,
                ));
            }
        }
        Ok(builder.build()?)
    }

    async fn create_stream_with_retry(
        &self,
        request: CreateChatCompletionRequest,
    ) -> anyhow::Result<ModelStream> {
        let token = &self.ctx.cancellation;
        let _permit = tokio::select! {
            _ = token.cancelled() => Err(CancelledError)?,
            permit = get_semaphore().acquire() => permit?,
        };
        let model = &self.model;
        let op = || async {
            tokio::select! {
                _ = token.cancelled() => Err(CancelledError.into()),
                res = model.create_stream_events(request.clone()) => res.map_err(anyhow::Error::from),
            }
        };
        let sleep_token = token.clone();
        let cancellable_sleep = move |duration: std::time::Duration| {
            let t = sleep_token.clone();
            async move {
                tokio::select! {
                    _ = t.cancelled() => {}
                    _ = tokio::time::sleep(duration) => {}
                }
            }
        };
        let stream = op
            .retry(ExponentialBuilder::default().with_max_times(self.config.retry_times))
            .when(|err: &anyhow::Error| is_retryable_error(err))
            .sleep(cancellable_sleep)
            .await?;
        Ok(stream)
    }

    fn prepare_invocations(
        &self,
        tool_calls: &[ChatCompletionMessageToolCalls],
    ) -> Vec<ToolInvocation> {
        tool_calls
            .iter()
            .map(|call| match call {
                ChatCompletionMessageToolCalls::Function(fc) => {
                    let raw = fc.function.arguments.trim();
                    let arguments = if raw.is_empty() {
                        Ok(serde_json::json!({}))
                    } else {
                        serde_json::from_str::<Value>(raw).map_err(|err| format!("{err}: {raw}"))
                    };
                    ToolInvocation {
                        id: fc.id.clone(),
                        name: fc.function.name.clone(),
                        arguments,
                        read_only: self.tools.is_read_only(&fc.function.name),
                    }
                }
                ChatCompletionMessageToolCalls::Custom(cc) => ToolInvocation {
                    id: cc.id.clone(),
                    name: cc.custom_tool.name.clone(),
                    arguments: Err("Custom tools are not supported".to_string()),
                    read_only: false,
                },
            })
            .collect()
    }

    async fn execute_invocations(
        &self,
        invocations: &[ToolInvocation],
        token: &CancellationToken,
    ) -> Vec<ToolOutput> {
        let mut results: Vec<Option<ToolOutput>> = vec![None; invocations.len()];
        let read_only_indices: Vec<usize> = invocations
            .iter()
            .enumerate()
            .filter(|(_, inv)| inv.read_only)
            .map(|(i, _)| i)
            .collect();
        let mutating_indices: Vec<usize> = invocations
            .iter()
            .enumerate()
            .filter(|(_, inv)| !inv.read_only)
            .map(|(i, _)| i)
            .collect();

        if !token.is_cancelled() {
            let read_only_results = futures::future::join_all(
                read_only_indices
                    .into_iter()
                    .map(|i| async move { (i, self.execute_one(&invocations[i]).await) }),
            )
            .await;
            for (i, output) in read_only_results {
                results[i] = Some(output);
            }
        }

        for i in mutating_indices {
            if token.is_cancelled() {
                break;
            }
            results[i] = Some(self.execute_one(&invocations[i]).await);
        }

        results
            .into_iter()
            .map(|r| {
                r.unwrap_or_else(|| ToolOutput::error("Cancelled by user before tool execution"))
            })
            .collect()
    }

    async fn execute_one(&self, inv: &ToolInvocation) -> ToolOutput {
        match &inv.arguments {
            Err(err) => {
                ToolOutput::error(format!("Invalid JSON arguments for '{}': {err}", inv.name))
            }
            Ok(args) => {
                tracing::debug!(tool = %inv.name, "executing tool");
                self.tools.execute(&inv.name, args.clone(), &self.ctx).await
            }
        }
    }

    pub async fn compact_now(&mut self) -> anyhow::Result<Option<(usize, usize)>> {
        self.compact_with_trigger("manual").await
    }

    async fn compact_with_trigger(
        &mut self,
        trigger: &str,
    ) -> anyhow::Result<Option<(usize, usize)>> {
        let before_tokens = self.history.estimated_tokens();
        let mut compact_prompt = COMPACT_SYSTEM_PROMPT.to_string();
        if !self.ctx.hooks.is_empty()
            && let Some(note) = self
                .ctx
                .hooks
                .run_pre_compact(trigger, &self.hook_base())
                .await
        {
            compact_prompt.push_str(&format!("\n\nPreCompact hook instructions:\n{note}"));
        }
        let Some((old, recent)) = self
            .history
            .compaction_split(self.config.keep_recent_messages)
        else {
            return Ok(None);
        };
        let transcript = render_transcript(&old);
        let token = &self.ctx.cancellation;
        let response: CreateChatCompletionResponse = tokio::select! {
            _ = token.cancelled() => Err(CancelledError)?,
            res = self.model.create(
                CreateChatCompletionRequestArgs::default()
                    .model(&self.config.model)
                    .messages(vec![
                        ChatCompletionRequestMessage::System(
                            async_openai::types::chat::ChatCompletionRequestSystemMessageArgs::default()
                                .content(compact_prompt)
                                .build()?,
                        ),
                        ChatCompletionRequestMessage::User(
                            async_openai::types::chat::ChatCompletionRequestUserMessageArgs::default()
                                .content(format!(
                                    "Summarize the following conversation transcript:\n\n{transcript}"
                                ))
                                .build()?,
                        ),
                    ])
                    .max_tokens(2048u32)
                    .build()?,
            ) => res?,
        };
        let summary = response
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .ok_or_else(|| anyhow::anyhow!("Empty compaction summary"))?;
        let keep_last = recent.len();
        self.history.apply_compaction(&summary, recent)?;
        if let Some(session) = self.session.as_mut() {
            session.record_compaction(&summary, keep_last)?;
            self.persisted_len = self.history.messages().len();
        }
        Ok(Some((before_tokens, self.history.estimated_tokens())))
    }

    pub fn messages(&self) -> &[ChatCompletionRequestMessage] {
        self.history.messages()
    }
}

fn build_system_prompt(
    config: &AgentConfig,
    skills: &SkillCatalog,
    agents: &super::agents::AgentCatalog,
    auto_memory: Option<&AutoMemoryStore>,
) -> (String, Vec<PathBuf>) {
    let mut prompt = config.system_prompt.clone();
    let mut sources = Vec::new();
    if config.load_memory {
        let memory = load_project_memory(&config.working_dir);
        prompt.push_str(&render_memory_section(&memory));
        sources = memory.sources;
    }
    if let Some(store) = auto_memory {
        prompt.push_str(&render_auto_memory_section(store));
    }
    if config.load_skills {
        prompt.push_str(&skills.render_prompt_section());
    }
    prompt.push_str(&agents.render_prompt_section());
    (prompt, sources)
}

fn compose_system_prompt(
    base: &str,
    mode: PermissionMode,
    plan_file: Option<&Path>,
    tool_search_enabled: bool,
) -> String {
    let mut out = base.to_string();
    if tool_search_enabled {
        out.push_str(
            "\n\n<tool-search>\nAdditional tools (including MCP tools) are deferred to save context. When you need a capability not in your current tool list, call ToolSearch with keywords or 'select:tool_name' to load its schema, then call the tool directly.\n</tool-search>",
        );
    }
    if mode == PermissionMode::Plan {
        let plan_path = plan_file
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "the designated plan file".to_string());
        out.push_str(&format!(
            "\n\n<plan-mode>\nPlan Mode is ACTIVE. You must NOT modify source files or run write/execute tools.\n1. Use read-only tools (Read, Glob, Grep, explore subagents) to investigate the request thoroughly.\n2. Write your concise, step-by-step implementation plan to '{plan_path}' using Write or Edit (this is the ONLY file you are allowed to modify).\n3. When the plan is ready, call the ExitPlanMode tool with the full plan text to request user approval.\n4. Write and execute permissions are unlocked only after the user approves. If rejected, refine the plan based on the feedback.\n</plan-mode>"
        ));
    }
    out
}

fn default_plan_file(working_dir: &Path) -> PathBuf {
    let root = home_dir()
        .map(|h| h.join(".agentloom").join("plans"))
        .unwrap_or_else(|| working_dir.join(".agentloom").join("plans"));
    session_dir_in(&root, working_dir).join("current-plan.md")
}
