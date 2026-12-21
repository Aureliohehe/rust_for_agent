pub mod bash;
pub mod edit;
pub mod glob;
pub mod grep;
pub mod memory;
pub mod plan;
pub mod read;
pub mod skill;
pub mod task;
pub mod todo;
pub mod write;

use super::registry::ToolRegistry;

pub fn register_builtin_tools(registry: &mut ToolRegistry) {
    registry
        .register(read::read_tool())
        .register(write::write_tool())
        .register(edit::edit_tool())
        .register(glob::glob_tool())
        .register(grep::grep_tool())
        .register(bash::bash_tool())
        .register(bash::bash_output_tool())
        .register(bash::kill_shell_tool())
        .register(todo::todo_tool())
        .register(skill::skill_tool())
        .register(memory::save_memory_tool())
        .register(memory::read_memory_tool())
        .register(memory::delete_memory_tool())
        .register(plan::exit_plan_mode_tool())
        .register(task::task_output_tool())
        .register(task::task_stop_tool())
        .register(crate::tools::tool_search::tool_search_tool());
}
