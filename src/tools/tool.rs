use std::{
    collections::HashMap,
    future::Future,
    marker::PhantomData,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use async_openai::types::chat::{ChatCompletionTool, ChatCompletionTools, FunctionObject};
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::cancel::CancellationToken;

use super::{
    builtin::todo::TodoItem,
    permission::{PermissionManager, PermissionRule, ToolApprover},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPermission {
    ReadOnly,
    Write,
    Execute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    ReadOnly,
    Plan,
    AcceptEdits,
    Auto,
}

impl PermissionMode {
    pub fn allows(&self, permission: ToolPermission) -> bool {
        match self {
            Self::ReadOnly | Self::Plan => permission == ToolPermission::ReadOnly,
            Self::AcceptEdits => permission != ToolPermission::Execute,
            Self::Auto => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: message.into(),
            is_error: true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FileState {
    pub modified: Option<SystemTime>,
    pub len: u64,
}

impl FileState {
    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            modified: metadata.modified().ok(),
            len: metadata.len(),
        }
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub working_dir: PathBuf,
    pub todos: Arc<Mutex<Vec<TodoItem>>>,
    pub file_states: Arc<Mutex<HashMap<PathBuf, FileState>>>,
    pub permissions: Arc<Mutex<PermissionManager>>,
    pub cancellation: CancellationToken,
    pub skills: Arc<crate::agent::skills::SkillCatalog>,
    pub background_tasks: Arc<crate::agent::subagent::BackgroundTaskRegistry>,
    pub shell: Arc<tokio::sync::Mutex<Option<crate::agent::shell::PersistentShell>>>,
    pub checkpoints: Arc<Mutex<crate::agent::checkpoint::CheckpointStore>>,
    pub hooks: Arc<crate::agent::hooks::HookRunner>,
    pub tool_search: Arc<Mutex<crate::tools::tool_search::ToolSearchState>>,
    pub custom_agents: Arc<crate::agent::agents::AgentCatalog>,
    pub custom_commands: Arc<crate::agent::commands::CommandCatalog>,
    pub auto_memory: Option<Arc<crate::agent::auto_memory::AutoMemoryStore>>,
}

impl ToolContext {
    pub fn new(working_dir: impl Into<PathBuf>, permission_mode: PermissionMode) -> Self {
        Self::with_permissions(
            working_dir,
            PermissionManager::new(permission_mode, Vec::new(), None),
            CancellationToken::new(),
        )
    }

    pub fn with_permissions(
        working_dir: impl Into<PathBuf>,
        permissions: PermissionManager,
        cancellation: CancellationToken,
    ) -> Self {
        let working_dir = working_dir.into();
        let working_dir = working_dir.canonicalize().unwrap_or(working_dir);
        let skills = crate::agent::skills::SkillCatalog::discover(&working_dir);
        let hooks = crate::agent::hooks::HookRunner::discover(&working_dir);
        let custom_agents = crate::agent::agents::AgentCatalog::discover(&working_dir);
        let custom_commands = crate::agent::commands::CommandCatalog::discover(&working_dir);
        let auto_memory =
            crate::agent::auto_memory::AutoMemoryStore::for_project(&working_dir, None)
                .map(Arc::new);
        Self {
            working_dir,
            todos: Arc::new(Mutex::new(Vec::new())),
            file_states: Arc::new(Mutex::new(HashMap::new())),
            permissions: Arc::new(Mutex::new(permissions)),
            cancellation,
            skills: Arc::new(skills),
            background_tasks: Arc::new(crate::agent::subagent::BackgroundTaskRegistry::new()),
            shell: Arc::new(tokio::sync::Mutex::new(None)),
            checkpoints: Arc::new(Mutex::new(
                crate::agent::checkpoint::CheckpointStore::default(),
            )),
            hooks: Arc::new(hooks),
            tool_search: Arc::new(Mutex::new(
                crate::tools::tool_search::ToolSearchState::default(),
            )),
            custom_agents: Arc::new(custom_agents),
            custom_commands: Arc::new(custom_commands),
            auto_memory,
        }
    }

    pub fn snapshot_before_write(&self, path: &Path) {
        if let Ok(mut store) = self.checkpoints.lock() {
            store.snapshot_file(path);
        }
    }

    pub fn permission_mode(&self) -> PermissionMode {
        self.permissions
            .lock()
            .map(|p| p.mode())
            .unwrap_or(PermissionMode::ReadOnly)
    }

    pub fn set_permission_mode(&self, mode: PermissionMode) {
        if let Ok(mut perms) = self.permissions.lock() {
            perms.set_mode(mode);
        }
    }

    pub fn pre_plan_mode(&self) -> PermissionMode {
        self.permissions
            .lock()
            .map(|p| p.pre_plan_mode())
            .unwrap_or(PermissionMode::AcceptEdits)
    }

    pub fn plan_file(&self) -> Option<PathBuf> {
        self.permissions
            .lock()
            .ok()
            .and_then(|p| p.plan_file().map(Path::to_path_buf))
    }

    pub fn set_plan_file(&self, path: Option<PathBuf>) {
        if let Ok(mut perms) = self.permissions.lock() {
            perms.set_plan_file(path);
        }
    }

    pub fn add_permission_rule(&self, rule: PermissionRule) {
        if let Ok(mut perms) = self.permissions.lock() {
            perms.add_rule(rule);
        }
    }

    pub fn set_approver(&self, approver: Option<ToolApprover>) {
        if let Ok(mut perms) = self.permissions.lock() {
            perms.set_approver(approver);
        }
    }

    pub fn clear_file_states(&self) {
        if let Ok(mut states) = self.file_states.lock() {
            states.clear();
        }
    }

    pub fn record_file_state(&self, path: &Path, metadata: &std::fs::Metadata) {
        if let Ok(mut states) = self.file_states.lock() {
            states.insert(path.to_path_buf(), FileState::from_metadata(metadata));
        }
    }

    pub fn verify_file_readable_for_edit(
        &self,
        path: &Path,
        metadata: &std::fs::Metadata,
    ) -> anyhow::Result<()> {
        let states = self
            .file_states
            .lock()
            .map_err(|_| anyhow::anyhow!("File state lock poisoned"))?;
        let Some(recorded) = states.get(path) else {
            anyhow::bail!(
                "File '{}' has not been read yet. Use Read first before modifying it.",
                path.display()
            );
        };
        let current = FileState::from_metadata(metadata);
        let unchanged = match (recorded.modified, current.modified) {
            (Some(prev), Some(now)) => prev == now && recorded.len == current.len,
            _ => recorded.len == current.len,
        };
        if !unchanged {
            anyhow::bail!(
                "File '{}' has been modified since it was last read. Read it again before editing.",
                path.display()
            );
        }
        Ok(())
    }

    pub fn resolve_path(&self, path: &str) -> anyhow::Result<PathBuf> {
        let raw = Path::new(path);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.working_dir.join(raw)
        };
        let normalized = normalize_path(&joined);
        let root = normalize_path(&self.working_dir);
        if !normalized.starts_with(&root) {
            anyhow::bail!(
                "Path '{}' escapes the working directory '{}'",
                path,
                self.working_dir.display()
            );
        }
        Ok(normalized)
    }

    pub fn resolve_path_with_plan(&self, path: &str) -> anyhow::Result<PathBuf> {
        self.resolve_path(path).or_else(|err| {
            let raw = Path::new(path);
            let joined = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                self.working_dir.join(raw)
            };
            let normalized = normalize_path(&joined);
            let is_plan = self
                .plan_file()
                .map(|p| normalize_path(&p) == normalized)
                .unwrap_or(false);
            if is_plan { Ok(normalized) } else { Err(err) }
        })
    }
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn input_schema(&self) -> Value;

    fn permission(&self) -> ToolPermission {
        ToolPermission::Write
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput>;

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
}

pub struct TypedTool<P, F> {
    name: String,
    description: String,
    permission: ToolPermission,
    schema: Value,
    handler: F,
    _marker: PhantomData<fn(P)>,
}

impl<P, F, Fut> TypedTool<P, F>
where
    P: DeserializeOwned + JsonSchema,
    F: Fn(P, ToolContext) -> Fut + Send + Sync,
    Fut: Future<Output = anyhow::Result<String>> + Send,
{
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        permission: ToolPermission,
        handler: F,
    ) -> Self {
        let mut schema = serde_json::to_value(schemars::schema_for!(P))
            .unwrap_or_else(|_| serde_json::json!({"type": "object"}));
        if let Some(obj) = schema.as_object_mut() {
            obj.remove("$schema");
        }
        Self {
            name: name.into(),
            description: description.into(),
            permission,
            schema,
            handler,
            _marker: PhantomData,
        }
    }
}

impl<P, F, Fut> Tool for TypedTool<P, F>
where
    P: DeserializeOwned + JsonSchema + Send + 'static,
    F: Fn(P, ToolContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = anyhow::Result<String>> + Send + 'static,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    fn permission(&self) -> ToolPermission {
        self.permission
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let params: P = match serde_json::from_value(input) {
                Ok(params) => params,
                Err(err) => return ToolOutput::error(format!("Invalid tool arguments: {err}")),
            };
            match (self.handler)(params, ctx.clone()).await {
                Ok(content) => ToolOutput::ok(content),
                Err(err) => ToolOutput::error(format!("{err:#}")),
            }
        })
    }
}
