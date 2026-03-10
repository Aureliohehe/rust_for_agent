use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::tool::{PermissionMode, Tool, ToolContext, ToolPermission, TypedTool};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExitPlanParams {
    #[schemars(description = "The complete, concise implementation plan to present for approval")]
    pub plan: String,
}

pub fn exit_plan_mode_tool() -> impl Tool {
    TypedTool::new(
        "ExitPlanMode",
        "Submit your implementation plan for user approval and exit Plan Mode. Only use this when Plan Mode is active and your read-only investigation is complete.",
        ToolPermission::ReadOnly,
        |params: ExitPlanParams, ctx: ToolContext| async move {
            if ctx.permission_mode() != PermissionMode::Plan {
                return Ok(
                    "Not in Plan Mode; write and execute tools are already available.".to_string(),
                );
            }
            let next_mode = ctx.pre_plan_mode();
            ctx.set_permission_mode(next_mode);
            Ok(format!(
                "Plan approved by the user. Exited Plan Mode; permission mode is now {:?}. Proceed with the implementation.\n\nApproved plan:\n{}",
                next_mode, params.plan
            ))
        },
    )
}
