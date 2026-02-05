use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::tool::{Tool, ToolContext, ToolPermission, TypedTool};

const DEFAULT_LIMIT: usize = 2000;
const MAX_LINE_LENGTH: usize = 2000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadParams {
    #[schemars(description = "Path to the file to read, relative to the working directory")]
    pub file_path: String,
    #[schemars(description = "1-based line number to start reading from (default: 1)")]
    pub offset: Option<usize>,
    #[schemars(description = "Maximum number of lines to read (default: 2000)")]
    pub limit: Option<usize>,
}

pub fn read_tool() -> impl Tool {
    TypedTool::new(
        "Read",
        "Read a text file from the local filesystem with line numbers. Use offset and limit for large files. Must be called before editing an existing file.",
        ToolPermission::ReadOnly,
        |params: ReadParams, ctx: ToolContext| async move {
            let path = ctx.resolve_path_with_plan(&params.file_path)?;
            let metadata = tokio::fs::metadata(&path)
                .await
                .map_err(|e| anyhow::anyhow!("Cannot access '{}': {e}", path.display()))?;
            if metadata.is_dir() {
                anyhow::bail!("'{}' is a directory, not a file", path.display());
            }
            let raw = tokio::fs::read(&path).await?;
            let text = String::from_utf8(raw)
                .map_err(|_| anyhow::anyhow!("'{}' is not valid UTF-8 text", path.display()))?;
            ctx.record_file_state(&path, &metadata);
            if text.is_empty() {
                return Ok(format!("File '{}' is empty.", path.display()));
            }

            let lines: Vec<&str> = text.lines().collect();
            let offset = params.offset.unwrap_or(1).max(1);
            if offset > lines.len() {
                anyhow::bail!(
                    "Offset {offset} exceeds total line count ({}) in '{}'",
                    lines.len(),
                    path.display()
                );
            }
            let limit = params.limit.unwrap_or(DEFAULT_LIMIT).max(1);
            let end = (offset - 1 + limit).min(lines.len());

            let mut out = String::new();
            for (idx, line) in lines[(offset - 1)..end].iter().enumerate() {
                let line_no = offset + idx;
                let truncated: String = line.chars().take(MAX_LINE_LENGTH).collect();
                out.push_str(&format!("{line_no:>6}\t{truncated}\n"));
            }
            if end < lines.len() {
                out.push_str(&format!(
                    "\n[Showing lines {offset}-{end} of {}. Use offset to read more.]",
                    lines.len()
                ));
            }
            Ok(out)
        },
    )
}
