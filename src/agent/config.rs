use std::{collections::BTreeMap, path::PathBuf};

use crate::{
    constant::LIQUID_LFM_2,
    mcp::{McpServerConfig, load_mcp_configs},
    tools::{PermissionMode, PermissionRule, ToolApprover},
};

pub const DEFAULT_SYSTEM_PROMPT: &str = r#"You are an AI agent that solves tasks using tools, in the style of Claude Code.

Guidelines:
- Think step by step and use tools to inspect the environment before making changes.
- Read a file with Read before editing it with Edit or overwriting it with Write. Prefer Edit for targeted changes and Write for new files.
- Use Glob to find files by name and Grep to search file contents rather than guessing paths.
- Use TodoList to plan and track multi-step tasks; keep exactly one task in_progress.
- Use the Task tool to delegate focused read-only exploration or independent subtasks to a subagent when it keeps the main context clean.
- After making changes, verify them (e.g. run tests or read the result) before reporting completion.
- Be concise, accurate, and direct in your final answer."#;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub model: String,
    pub system_prompt: String,
    pub max_turns: usize,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    pub permission_mode: PermissionMode,
    pub permission_rules: Vec<PermissionRule>,
    pub approver: Option<ToolApprover>,
    pub working_dir: PathBuf,
    pub compact_threshold_tokens: usize,
    pub keep_recent_messages: usize,
    pub retry_times: usize,
    pub load_memory: bool,
    pub auto_memory: bool,
    pub auto_memory_dir: Option<PathBuf>,
    pub persist_session: bool,
    pub session_dir: Option<PathBuf>,
    pub load_skills: bool,
    pub load_mcp: bool,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub plan_file: Option<PathBuf>,
    pub tool_search_threshold: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl AgentConfig {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            ..Self::base()
        }
    }

    pub fn from_env() -> Self {
        let model = std::env::var("AGENT_MODEL").unwrap_or_else(|_| LIQUID_LFM_2.to_string());
        let mut config = Self::new(model);
        if let Ok(turns) = std::env::var("AGENT_MAX_TURNS")
            && let Ok(n) = turns.parse()
        {
            config.max_turns = n;
        }
        if let Ok(threshold) = std::env::var("AGENT_COMPACT_THRESHOLD")
            && let Ok(n) = threshold.parse()
        {
            config.compact_threshold_tokens = n;
        }
        if let Ok(mode) = std::env::var("AGENT_PERMISSION_MODE") {
            match mode.as_str() {
                "read_only" | "readonly" => config.permission_mode = PermissionMode::ReadOnly,
                "plan" => config.permission_mode = PermissionMode::Plan,
                "accept_edits" => config.permission_mode = PermissionMode::AcceptEdits,
                _ => {}
            }
        }
        if let Ok(rules) = std::env::var("AGENT_PERMISSION_RULES") {
            for item in rules.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(rule) = parse_rule(item) {
                    config.permission_rules.push(rule);
                }
            }
        }
        if let Ok(val) = std::env::var("AGENT_LOAD_MEMORY") {
            config.load_memory = !matches!(val.as_str(), "0" | "false" | "off");
        }
        if let Ok(val) = std::env::var("AGENT_AUTO_MEMORY") {
            config.auto_memory = !matches!(val.as_str(), "0" | "false" | "off");
        }
        if let Ok(dir) = std::env::var("AGENT_AUTO_MEMORY_DIR")
            && !dir.trim().is_empty()
        {
            config.auto_memory_dir = Some(PathBuf::from(dir));
        }
        if let Ok(dir) = std::env::var("AGENT_SESSION_DIR")
            && !dir.trim().is_empty()
        {
            config.session_dir = Some(PathBuf::from(dir));
        }
        if let Ok(val) = std::env::var("AGENT_LOAD_SKILLS") {
            config.load_skills = !matches!(val.as_str(), "0" | "false" | "off");
        }
        if let Ok(val) = std::env::var("AGENT_LOAD_MCP") {
            config.load_mcp = !matches!(val.as_str(), "0" | "false" | "off");
        }
        if let Ok(path) = std::env::var("AGENT_PLAN_FILE")
            && !path.trim().is_empty()
        {
            config.plan_file = Some(PathBuf::from(path));
        }
        if let Ok(n) = std::env::var("AGENT_TOOL_SEARCH_THRESHOLD")
            && let Ok(n) = n.parse()
        {
            config.tool_search_threshold = n;
        }
        config.reload_mcp_configs();
        config
    }

    pub fn reload_mcp_configs(&mut self) {
        if self.load_mcp {
            self.mcp_servers = load_mcp_configs(&self.working_dir);
        } else {
            self.mcp_servers.clear();
        }
    }

    fn base() -> Self {
        Self {
            model: LIQUID_LFM_2.to_string(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            max_turns: 25,
            max_tokens: 4096,
            temperature: None,
            permission_mode: PermissionMode::Auto,
            permission_rules: Vec::new(),
            approver: None,
            working_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            compact_threshold_tokens: 60_000,
            keep_recent_messages: 8,
            retry_times: 3,
            load_memory: true,
            auto_memory: true,
            auto_memory_dir: None,
            persist_session: false,
            session_dir: None,
            load_skills: true,
            load_mcp: true,
            mcp_servers: BTreeMap::new(),
            plan_file: None,
            tool_search_threshold: 25,
        }
    }
}

fn parse_rule(item: &str) -> Option<PermissionRule> {
    let (effect, rest) = item.split_once(':')?;
    let effect = match effect.trim().to_ascii_lowercase().as_str() {
        "allow" => crate::tools::RuleEffect::Allow,
        "ask" => crate::tools::RuleEffect::Ask,
        "deny" => crate::tools::RuleEffect::Deny,
        _ => return None,
    };
    let (tool, pattern) = match rest.split_once('(') {
        Some((tool, pat)) => (
            tool.trim(),
            Some(pat.trim().trim_end_matches(')').to_string()),
        ),
        None => (rest.trim(), None),
    };
    Some(PermissionRule::new(effect, tool, pattern))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_permission_rule_syntax() {
        let rule = parse_rule("deny:Bash(rm -rf:*)").unwrap();
        assert_eq!(rule.effect, crate::tools::RuleEffect::Deny);
        assert_eq!(rule.tool, "Bash");
        assert_eq!(rule.pattern.as_deref(), Some("rm -rf:*"));
        let allow_all = parse_rule("allow:Read").unwrap();
        assert_eq!(allow_all.tool, "Read");
        assert_eq!(allow_all.pattern, None);
    }
}
