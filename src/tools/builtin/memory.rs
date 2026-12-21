use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    agent::auto_memory::{AutoMemoryStore, MemoryKind, MemoryWriteMode},
    tools::tool::{Tool, ToolContext, ToolPermission, TypedTool},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SaveMemoryParams {
    #[schemars(description = "Memory category: user, feedback, project, or reference")]
    #[serde(rename = "type")]
    pub kind: MemoryKind,
    #[schemars(
        description = "Stable topic filename without .md; use ASCII letters, digits, '-' and '_', for example feedback_testing"
    )]
    pub name: String,
    #[schemars(description = "One-line summary shown in MEMORY.md (maximum 240 characters)")]
    pub description: String,
    #[schemars(
        description = "Durable facts to save, without repeating information already in the index"
    )]
    pub content: String,
    #[schemars(
        description = "append (default) adds to the topic; replace rewrites the topic body"
    )]
    pub mode: Option<MemoryWriteMode>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadMemoryParams {
    #[schemars(description = "Topic name from MEMORY.md, with or without .md")]
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteMemoryParams {
    #[schemars(description = "Stale topic name from MEMORY.md, with or without .md")]
    pub name: String,
}

pub fn save_memory_tool() -> impl Tool {
    TypedTool::new(
        "SaveMemory",
        "Save or update a durable repository-scoped auto memory and its MEMORY.md index entry. Use for user preferences, feedback, non-code-derivable project context, or external references.",
        ToolPermission::Write,
        |params: SaveMemoryParams, ctx: ToolContext| async move {
            let store = memory_store(&ctx)?;
            let outcome = store.save(
                params.kind,
                &params.name,
                &params.description,
                &params.content,
                params.mode.unwrap_or_default(),
            )?;
            let mut message = format!("Saved auto memory to {}", outcome.path.display());
            if outcome.index_over_limit {
                message.push_str("\nMEMORY.md exceeds the startup limit of 200 lines or 25 KB. Consolidate topics with replace mode or delete stale entries; excess index content will not load next session.");
            }
            Ok(message)
        },
    )
}

pub fn read_memory_tool() -> impl Tool {
    TypedTool::new(
        "ReadMemory",
        "Read the full Markdown body of a topic listed in the auto-memory MEMORY.md index.",
        ToolPermission::ReadOnly,
        |params: ReadMemoryParams, ctx: ToolContext| async move {
            memory_store(&ctx)?.read(&params.name)
        },
    )
}

pub fn delete_memory_tool() -> impl Tool {
    TypedTool::new(
        "DeleteMemory",
        "Delete a stale auto-memory topic and remove its entry from MEMORY.md.",
        ToolPermission::Write,
        |params: DeleteMemoryParams, ctx: ToolContext| async move {
            let path = memory_store(&ctx)?.delete(&params.name)?;
            Ok(format!("Deleted auto memory {}", path.display()))
        },
    )
}

fn memory_store(ctx: &ToolContext) -> anyhow::Result<Arc<AutoMemoryStore>> {
    ctx.auto_memory
        .clone()
        .ok_or_else(|| anyhow::anyhow!("Auto memory is disabled"))
}
