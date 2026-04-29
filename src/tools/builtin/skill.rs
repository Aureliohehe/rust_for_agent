use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::tool::{Tool, ToolContext, ToolPermission, TypedTool};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SkillParams {
    #[schemars(description = "Name of the skill to load (from <available-skills>)")]
    pub skill: String,
    #[schemars(description = "Optional arguments or context to pass to the skill")]
    pub args: Option<String>,
}

pub fn skill_tool() -> impl Tool {
    TypedTool::new(
        "Skill",
        "Load the full instructions for a specialized skill listed in <available-skills>. Call this before performing a task that matches a skill's description.",
        ToolPermission::ReadOnly,
        |params: SkillParams, ctx: ToolContext| async move {
            ctx.skills
                .render_tool_body(&params.skill, params.args.as_deref())
        },
    )
}
