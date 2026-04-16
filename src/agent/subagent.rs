use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_openai::types::chat::{ChatCompletionTool, ChatCompletionTools, FunctionObject};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Notify;

use crate::{
    cancel::CancellationToken,
    llm::model::ChatModel,
    tools::{Tool, ToolContext, ToolOutput, ToolPermission, ToolRegistry, tool::PermissionMode},
};

use super::{config::AgentConfig, core::Agent};

const EXPLORE_SYSTEM_PROMPT: &str = r#"You are an exploration subagent. Investigate the codebase or environment using read-only tools and report concise, concrete findings (file paths, symbols, line references, answers). Do not modify anything."#;

const GENERAL_SUBAGENT_SYSTEM_PROMPT: &str = r#"You are a subagent tasked with completing an assigned task independently using the available tools. Work autonomously and return a clear, concise summary of what you did and the outcome."#;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskParams {
    #[schemars(description = "Short (3-5 word) description of the subtask")]
    pub description: String,
    #[schemars(description = "Detailed, self-contained instructions for the subagent")]
    pub prompt: String,
    #[schemars(
        description = "Agent type: 'explore' (read-only, default) or 'general' (can edit/run commands)"
    )]
    pub subagent_type: Option<String>,
    #[schemars(
        description = "Run asynchronously in the background and return a task_id immediately (default: false)"
    )]
    pub run_in_background: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Stopped,
}

impl BackgroundTaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    pub fn is_finished(self) -> bool {
        self != Self::Running
    }
}

#[derive(Debug, Clone)]
pub struct BackgroundTaskInfo {
    pub id: String,
    pub description: String,
    pub subagent_type: String,
    pub status: BackgroundTaskStatus,
}

#[derive(Debug)]
pub struct BackgroundTaskHandle {
    pub id: String,
    pub description: String,
    pub subagent_type: String,
    pub status: Mutex<BackgroundTaskStatus>,
    pub output: Arc<Mutex<String>>,
    pub cancellation: CancellationToken,
    pub notify: Notify,
}

impl BackgroundTaskHandle {
    pub fn snapshot(&self) -> (BackgroundTaskStatus, String) {
        let status = self
            .status
            .lock()
            .map(|s| *s)
            .unwrap_or(BackgroundTaskStatus::Failed);
        let output = self
            .output
            .lock()
            .map(|o| o.clone())
            .unwrap_or_else(|_| "Task output lock poisoned".to_string());
        (status, output)
    }

    pub async fn wait(&self, timeout: Duration, cancel: &CancellationToken) -> bool {
        if self.status.lock().map(|s| s.is_finished()).unwrap_or(true) {
            return true;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.status.lock().map(|s| s.is_finished()).unwrap_or(true) {
            return true;
        }
        tokio::select! {
            _ = notified => true,
            _ = tokio::time::sleep(timeout) => false,
            _ = cancel.cancelled() => false,
        }
    }
}

#[derive(Debug, Default)]
pub struct BackgroundTaskRegistry {
    inner: Mutex<RegistryInner>,
}

#[derive(Debug, Default)]
struct RegistryInner {
    next_id: u64,
    tasks: HashMap<String, Arc<BackgroundTaskHandle>>,
}

impl BackgroundTaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn spawn<F, Fut>(
        &self,
        description: String,
        subagent_type: String,
        parent_token: &CancellationToken,
        run: F,
    ) -> String
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<String>> + Send + 'static,
    {
        self.spawn_streaming(description, subagent_type, parent_token, move |token, _| {
            run(token)
        })
    }

    pub fn spawn_streaming<F, Fut>(
        &self,
        description: String,
        subagent_type: String,
        parent_token: &CancellationToken,
        run: F,
    ) -> String
    where
        F: FnOnce(CancellationToken, Arc<Mutex<String>>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<String>> + Send + 'static,
    {
        let (id, handle) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.next_id += 1;
            let id = format!("task_{}", inner.next_id);
            let handle = Arc::new(BackgroundTaskHandle {
                id: id.clone(),
                description,
                subagent_type,
                status: Mutex::new(BackgroundTaskStatus::Running),
                output: Arc::new(Mutex::new(String::new())),
                cancellation: parent_token.child_token(),
                notify: Notify::new(),
            });
            inner.tasks.insert(id.clone(), handle.clone());
            (id, handle)
        };

        let token = handle.cancellation.clone();
        let live_output = handle.output.clone();
        tokio::spawn(async move {
            let result = run(token.clone(), live_output).await;
            let status = if token.is_cancelled() {
                BackgroundTaskStatus::Stopped
            } else if result.is_ok() {
                BackgroundTaskStatus::Completed
            } else {
                BackgroundTaskStatus::Failed
            };
            let text = match result {
                Ok(text) => text,
                Err(err) => format!("{err:#}"),
            };
            if let Ok(mut slot) = handle.status.lock() {
                *slot = status;
            }
            if let Ok(mut slot) = handle.output.lock() {
                *slot = text;
            }
            handle.notify.notify_waiters();
        });

        id
    }

    pub fn get(&self, id: &str) -> Option<Arc<BackgroundTaskHandle>> {
        self.inner
            .lock()
            .ok()
            .and_then(|inner| inner.tasks.get(id).cloned())
    }

    pub fn list(&self) -> Vec<BackgroundTaskInfo> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut infos: Vec<BackgroundTaskInfo> = inner
            .tasks
            .values()
            .map(|h| BackgroundTaskInfo {
                id: h.id.clone(),
                description: h.description.clone(),
                subagent_type: h.subagent_type.clone(),
                status: h
                    .status
                    .lock()
                    .map(|s| *s)
                    .unwrap_or(BackgroundTaskStatus::Failed),
            })
            .collect();
        infos.sort_by(|a, b| a.id.cmp(&b.id));
        infos
    }
}

pub struct SubagentTool {
    model: Arc<dyn ChatModel>,
    base_config: AgentConfig,
    available_tools: ToolRegistry,
}

impl SubagentTool {
    pub fn new(
        model: Arc<dyn ChatModel>,
        base_config: AgentConfig,
        available_tools: ToolRegistry,
    ) -> Self {
        Self {
            model,
            base_config,
            available_tools,
        }
    }
}

async fn run_subagent(
    model: Arc<dyn ChatModel>,
    mut base_config: AgentConfig,
    available_tools: ToolRegistry,
    custom_agents: &super::agents::AgentCatalog,
    params: &TaskParams,
    live_mode: PermissionMode,
    token: CancellationToken,
) -> anyhow::Result<String> {
    base_config.permission_mode = live_mode;
    let kind = params.subagent_type.as_deref().unwrap_or("explore");
    let mut child_config = base_config;
    let child_tools = if let Some(custom) = custom_agents.get(kind) {
        child_config.system_prompt = custom.system_prompt.clone();
        if let Some(m) = &custom.model {
            child_config.model = m.clone();
        }
        if custom.tools.is_empty() {
            available_tools
        } else {
            let names: Vec<&str> = custom.tools.iter().map(String::as_str).collect();
            let subset = available_tools.subset(&names);
            let only_read_only =
                !subset.is_empty() && names.iter().all(|n| available_tools.is_read_only(n));
            if only_read_only {
                child_config.permission_mode = PermissionMode::ReadOnly;
            }
            subset
        }
    } else {
        match kind {
            "explore" => {
                child_config.system_prompt = EXPLORE_SYSTEM_PROMPT.to_string();
                child_config.permission_mode = PermissionMode::ReadOnly;
                available_tools.read_only_subset()
            }
            "general" => {
                child_config.system_prompt = GENERAL_SUBAGENT_SYSTEM_PROMPT.to_string();
                available_tools
            }
            other => {
                let mut known = vec!["explore".to_string(), "general".to_string()];
                known.extend(custom_agents.agents.keys().cloned());
                anyhow::bail!(
                    "Unknown subagent_type '{other}'. Available: {}",
                    known.join(", ")
                );
            }
        }
    };
    child_config.max_turns = child_config.max_turns.min(15);
    child_config.persist_session = false;
    let mut child = Agent::with_model(model, child_config, child_tools)?;
    let result = child.run_with_cancel(&params.prompt, token).await?;
    Ok(format!(
        "[Subagent '{}' finished in {} turn(s), {} tokens]\n{}",
        params.description, result.turns, result.usage.total_tokens, result.final_text
    ))
}

impl Tool for SubagentTool {
    fn name(&self) -> &str {
        "Task"
    }

    fn description(&self) -> &str {
        "Launch an isolated subagent to handle a focused subtask. Use 'explore' for read-only codebase investigation, or 'general' for independent multi-step work. Set run_in_background=true to run asynchronously and poll with TaskOutput. The subagent does not see the parent conversation, so provide complete instructions."
    }

    fn input_schema(&self) -> Value {
        let mut schema = serde_json::to_value(schemars::schema_for!(TaskParams))
            .unwrap_or_else(|_| serde_json::json!({"type": "object"}));
        if let Some(obj) = schema.as_object_mut() {
            obj.remove("$schema");
        }
        schema
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::ReadOnly
    }

    fn to_chat_tool(&self) -> ChatCompletionTools {
        ChatCompletionTools::Function(ChatCompletionTool {
            function: FunctionObject {
                name: self.name().to_string(),
                description: Some(self.description().to_string()),
                parameters: Some(self.input_schema()),
                strict: None,
            },
        })
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let params: TaskParams = match serde_json::from_value(input) {
                Ok(params) => params,
                Err(err) => return ToolOutput::error(format!("Invalid tool arguments: {err}")),
            };
            if params.run_in_background.unwrap_or(false) {
                let description = params.description.clone();
                let kind = params
                    .subagent_type
                    .clone()
                    .unwrap_or_else(|| "explore".to_string());
                let registry = ctx.background_tasks.clone();
                let model = self.model.clone();
                let base_config = self.base_config.clone();
                let available_tools = self.available_tools.clone();
                let custom_agents = ctx.custom_agents.clone();
                let live_mode = ctx.permission_mode();
                let id = registry.spawn(
                    description.clone(),
                    kind,
                    &ctx.cancellation,
                    move |token| async move {
                        run_subagent(
                            model,
                            base_config,
                            available_tools,
                            &custom_agents,
                            &params,
                            live_mode,
                            token,
                        )
                        .await
                    },
                );
                return ToolOutput::ok(format!(
                    "Started background subagent '{id}' ({description}). Use TaskOutput with task_id=\"{id}\" (optionally block=true) to retrieve the result, or TaskStop to cancel it."
                ));
            }

            let token = ctx.cancellation.child_token();
            let model = self.model.clone();
            let base_config = self.base_config.clone();
            let available_tools = self.available_tools.clone();
            let custom_agents = ctx.custom_agents.clone();
            let live_mode = ctx.permission_mode();
            match run_subagent(
                model,
                base_config,
                available_tools,
                &custom_agents,
                &params,
                live_mode,
                token,
            )
            .await
            {
                Ok(text) => ToolOutput::ok(text),
                Err(err) => ToolOutput::error(format!("Subagent failed: {err:#}")),
            }
        })
    }
}
