use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::tools::tool::{Tool, ToolContext, ToolPermission, TypedTool};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TodoItem {
    #[schemars(description = "Short, actionable task description")]
    pub title: String,
    #[schemars(description = "Task status: pending, in_progress, or completed")]
    pub status: TodoStatus,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TodoParams {
    #[schemars(description = "The complete updated task list, replacing the previous list")]
    pub todos: Vec<TodoItem>,
}

pub fn todo_tool() -> impl Tool {
    TypedTool::new(
        "TodoList",
        "Track a structured task list for multi-step work. Replaces the current list on each call. Keep exactly one task in_progress.",
        ToolPermission::ReadOnly,
        |params: TodoParams, ctx: ToolContext| async move {
            let in_progress = params
                .todos
                .iter()
                .filter(|t| t.status == TodoStatus::InProgress)
                .count();
            if in_progress > 1 {
                anyhow::bail!("Keep at most one task in_progress at a time");
            }
            let rendered = render_todos(&params.todos);
            let mut guard = ctx
                .todos
                .lock()
                .map_err(|_| anyhow::anyhow!("Todo state poisoned"))?;
            *guard = params.todos;
            Ok(format!("Task list updated:\n{rendered}"))
        },
    )
}

pub fn render_todos(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "(empty task list)".to_string();
    }
    todos
        .iter()
        .map(|item| {
            let mark = match item.status {
                TodoStatus::Pending => "[ ]",
                TodoStatus::InProgress => "[~]",
                TodoStatus::Completed => "[x]",
            };
            format!("{mark} {}", item.title)
        })
        .collect::<Vec<_>>()
        .join("\n")
}
