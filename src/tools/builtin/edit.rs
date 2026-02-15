use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    diff::unified_diff,
    tool::{Tool, ToolContext, ToolPermission, TypedTool},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditParams {
    #[schemars(description = "Path to the file to edit, relative to the working directory")]
    pub file_path: String,
    #[schemars(
        description = "Exact text to find and replace. Must match uniquely unless replace_all is true."
    )]
    pub old_string: String,
    #[schemars(description = "Replacement text")]
    pub new_string: String,
    #[schemars(description = "Replace all occurrences of old_string (default: false)")]
    pub replace_all: Option<bool>,
}

pub fn edit_tool() -> impl Tool {
    TypedTool::new(
        "Edit",
        "Perform an exact string replacement in a file. You must Read the file first. Fails if the file changed externally, old_string is not found, or matches multiple times without replace_all=true.",
        ToolPermission::Write,
        |params: EditParams, ctx: ToolContext| async move {
            if params.old_string.is_empty() {
                anyhow::bail!("old_string must not be empty");
            }
            if params.old_string == params.new_string {
                anyhow::bail!("old_string and new_string are identical");
            }
            let path = ctx.resolve_path_with_plan(&params.file_path)?;
            let metadata = tokio::fs::metadata(&path)
                .await
                .map_err(|e| anyhow::anyhow!("Cannot access '{}': {e}", path.display()))?;
            ctx.verify_file_readable_for_edit(&path, &metadata)?;

            let content = tokio::fs::read_to_string(&path)
                .await
                .map_err(|e| anyhow::anyhow!("Cannot read '{}': {e}", path.display()))?;
            let matches = content.matches(&params.old_string).count();
            if matches == 0 {
                anyhow::bail!(
                    "old_string not found in '{}'. Read the file again to get exact context.",
                    path.display()
                );
            }
            let replace_all = params.replace_all.unwrap_or(false);
            if matches > 1 && !replace_all {
                anyhow::bail!(
                    "old_string matches {matches} times in '{}'. Provide more surrounding context or set replace_all=true.",
                    path.display()
                );
            }
            let updated = if replace_all {
                content.replace(&params.old_string, &params.new_string)
            } else {
                content.replacen(&params.old_string, &params.new_string, 1)
            };
            ctx.snapshot_before_write(&path);
            tokio::fs::write(&path, updated.as_bytes()).await?;
            let new_metadata = tokio::fs::metadata(&path).await?;
            ctx.record_file_state(&path, &new_metadata);

            let diff = unified_diff(&content, &updated, 3);
            Ok(format!(
                "Replaced {matches} occurrence(s) in '{}'.\n```diff\n{diff}```",
                path.display()
            ))
        },
    )
}
