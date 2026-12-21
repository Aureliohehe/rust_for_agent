use std::{collections::HashMap, sync::Arc};

use async_openai::types::chat::ChatCompletionTools;
use serde_json::Value;

use super::{
    permission::{ApprovalDecision, PermissionDecision, ToolApprovalRequest, primary_target},
    tool::{Tool, ToolContext, ToolOutput, ToolPermission},
};

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<T: Tool + 'static>(&mut self, tool: T) -> &mut Self {
        self.tools.insert(tool.name().to_string(), Arc::new(tool));
        self
    }

    pub fn register_shared(&mut self, tool: Arc<dyn Tool>) -> &mut Self {
        self.tools.insert(tool.name().to_string(), tool);
        self
    }

    pub fn remove(&mut self, name: &str) -> &mut Self {
        self.tools.remove(name);
        self
    }

    pub fn with_builtin_tools(mut self) -> Self {
        super::builtin::register_builtin_tools(&mut self);
        self
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn subset(&self, names: &[&str]) -> Self {
        let mut registry = Self::new();
        for name in names {
            if let Some(tool) = self.get(name) {
                registry.register_shared(tool);
            }
        }
        registry
    }

    pub fn read_only_subset(&self) -> Self {
        let mut registry = Self::new();
        for tool in self.tools.values() {
            if tool.permission() == ToolPermission::ReadOnly {
                registry.register_shared(tool.clone());
            }
        }
        registry
    }

    pub fn definitions(&self) -> Vec<ChatCompletionTools> {
        let mut tools: Vec<&Arc<dyn Tool>> = self.tools.values().collect();
        tools.sort_by_key(|t| t.name());
        tools.into_iter().map(|t| t.to_chat_tool()).collect()
    }

    pub async fn execute(&self, name: &str, arguments: Value, ctx: &ToolContext) -> ToolOutput {
        let Some(tool) = self.get(name) else {
            return ToolOutput::error(format!(
                "Unknown tool '{name}'. Available tools: {}",
                self.names().join(", ")
            ));
        };
        if let Err(err) = ctx.cancellation.check() {
            return ToolOutput::error(err.to_string());
        }

        let decision = match ctx.permissions.lock() {
            Ok(perms) => perms.decide(name, tool.permission(), &arguments),
            Err(_) => return ToolOutput::error("Permission manager lock poisoned"),
        };

        if let PermissionDecision::Deny(reason) = decision {
            return ToolOutput::error(reason);
        }

        let hook_base = crate::agent::hooks::HookBase {
            session_id: String::new(),
            cwd: ctx.working_dir.clone(),
        };
        let pre_hook = ctx
            .hooks
            .run_pre_tool_use(name, &arguments, &hook_base)
            .await;
        let (hook_allowed, extra_context) = match pre_hook {
            Err(block) => return ToolOutput::error(block.reason),
            Ok(res) => (
                res.decision == Some(crate::agent::hooks::HookPermission::Allow),
                res.additional_context,
            ),
        };

        if let PermissionDecision::Ask(reason) = decision
            && !hook_allowed
        {
            let approver = ctx
                .permissions
                .lock()
                .ok()
                .and_then(|p| p.approver().cloned());
            let Some(approver) = approver else {
                return ToolOutput::error(format!(
                    "{reason}, but no interactive approver is configured"
                ));
            };
            let target = primary_target(name, &arguments);
            let request = ToolApprovalRequest {
                tool_name: name.to_string(),
                arguments: arguments.clone(),
                target: target.clone(),
                reason,
            };
            let approval = tokio::select! {
                _ = ctx.cancellation.cancelled() => {
                    return ToolOutput::error("Cancelled while waiting for approval");
                }
                decision = approver.approve(request) => decision,
            };
            match approval {
                ApprovalDecision::Allow => {}
                ApprovalDecision::AllowAlways => {
                    if let Ok(mut perms) = ctx.permissions.lock() {
                        perms.remember_allow(name, &target);
                    }
                }
                ApprovalDecision::Deny => {
                    return ToolOutput::error(format!(
                        "User denied permission to execute '{name}'"
                    ));
                }
            }
        }

        let mut output = tokio::select! {
            _ = ctx.cancellation.cancelled() => {
                ToolOutput::error("Cancelled by user during tool execution")
            }
            output = tool.execute(arguments.clone(), ctx) => output,
        };

        let response_json = serde_json::json!({
            "content": output.content,
            "is_error": output.is_error,
        });
        if let Some(note) = ctx
            .hooks
            .run_post_tool_use(name, &arguments, &response_json, &hook_base)
            .await
        {
            output
                .content
                .push_str(&format!("\n[PostToolUse hook]\n{note}"));
        }
        if let Some(ctx_text) = extra_context {
            output
                .content
                .push_str(&format!("\n[PreToolUse hook context]\n{ctx_text}"));
        }
        output
    }

    pub fn is_read_only(&self, name: &str) -> bool {
        self.get(name)
            .map(|t| t.permission() == ToolPermission::ReadOnly)
            .unwrap_or(false)
    }
}
