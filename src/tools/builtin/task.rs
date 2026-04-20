use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::tool::{Tool, ToolContext, ToolPermission, TypedTool};

const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskOutputParams {
    #[schemars(description = "ID of the background task returned by Task (e.g. task_1)")]
    pub task_id: String,
    #[schemars(description = "Wait for the task to finish before returning (default: false)")]
    pub block: Option<bool>,
    #[schemars(
        description = "Maximum time to wait in milliseconds when block=true (default: 30000)"
    )]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskStopParams {
    #[schemars(description = "ID of the running background task to stop")]
    pub task_id: String,
}

pub fn task_output_tool() -> impl Tool {
    TypedTool::new(
        "TaskOutput",
        "Check the status and result of a background subagent started with Task(run_in_background=true). Set block=true to wait until it finishes or times out.",
        ToolPermission::ReadOnly,
        |params: TaskOutputParams, ctx: ToolContext| async move {
            let handle = ctx
                .background_tasks
                .get(&params.task_id)
                .ok_or_else(|| anyhow::anyhow!("Unknown background task '{}'", params.task_id))?;
            if params.block.unwrap_or(false) {
                let timeout = Duration::from_millis(
                    params
                        .timeout_ms
                        .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS)
                        .clamp(100, MAX_WAIT_TIMEOUT_MS),
                );
                handle.wait(timeout, &ctx.cancellation).await;
            }
            let (status, output) = handle.snapshot();
            let body = if output.is_empty() {
                "(no output yet; task is still running)".to_string()
            } else {
                output
            };
            Ok(format!(
                "Task {} [{} | {}]\nStatus: {}\n{}",
                handle.id,
                handle.subagent_type,
                handle.description,
                status.as_str(),
                body
            ))
        },
    )
}

pub fn task_stop_tool() -> impl Tool {
    TypedTool::new(
        "TaskStop",
        "Stop a running background subagent by its task_id.",
        ToolPermission::ReadOnly,
        |params: TaskStopParams, ctx: ToolContext| async move {
            let handle = ctx
                .background_tasks
                .get(&params.task_id)
                .ok_or_else(|| anyhow::anyhow!("Unknown background task '{}'", params.task_id))?;
            let (status, _) = handle.snapshot();
            if status.is_finished() {
                return Ok(format!(
                    "Background task '{}' has already finished with status '{}'.",
                    handle.id,
                    status.as_str()
                ));
            }
            handle.cancellation.cancel();
            handle
                .wait(Duration::from_millis(1_000), &ctx.cancellation)
                .await;
            let (status, _) = handle.snapshot();
            Ok(format!(
                "Stop requested for background task '{}'. Current status: '{}'.",
                handle.id,
                status.as_str()
            ))
        },
    )
}
