use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    diff::unified_diff,
    tool::{Tool, ToolContext, ToolPermission, TypedTool},
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteParams {
    #[schemars(description = "Path to the file to write, relative to the working directory")]
    pub file_path: String,
    #[schemars(description = "Full content to write to the file (overwrites existing content)")]
    pub content: String,
}

pub fn write_tool() -> impl Tool {
    TypedTool::new(
        "Write",
        "Write content to a file, creating parent directories if needed. To overwrite an existing file, you must Read it first. Prefer Edit for targeted changes.",
        ToolPermission::Write,
        |params: WriteParams, ctx: ToolContext| async move {
            let path = ctx.resolve_path_with_plan(&params.file_path)?;
            let existing = match tokio::fs::metadata(&path).await {
                Ok(meta) => {
                    if meta.is_dir() {
                        anyhow::bail!("'{}' is a directory", path.display());
                    }
                    ctx.verify_file_readable_for_edit(&path, &meta)?;
                    Some(tokio::fs::read_to_string(&path).await?)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };

            ctx.snapshot_before_write(&path);
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&path, params.content.as_bytes()).await?;
            let new_metadata = tokio::fs::metadata(&path).await?;
            ctx.record_file_state(&path, &new_metadata);

            match existing {
                Some(old) => {
                    let diff = unified_diff(&old, &params.content, 3);
                    Ok(format!(
                        "Overwrote '{}' ({} bytes).\n```diff\n{diff}```",
                        path.display(),
                        params.content.len()
                    ))
                }
                None => Ok(format!(
                    "Created file '{}' ({} bytes).",
                    path.display(),
                    params.content.len()
                )),
            }
        },
    )
}
