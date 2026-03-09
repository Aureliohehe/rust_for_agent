use std::{
    fmt,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    builtin::glob::glob_match,
    tool::{PermissionMode, ToolPermission, normalize_path},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleEffect {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub effect: RuleEffect,
    pub tool: String,
    pub pattern: Option<String>,
}

impl PermissionRule {
    pub fn new(effect: RuleEffect, tool: impl Into<String>, pattern: Option<String>) -> Self {
        Self {
            effect,
            tool: tool.into(),
            pattern,
        }
    }

    pub fn allow(tool: impl Into<String>, pattern: Option<String>) -> Self {
        Self::new(RuleEffect::Allow, tool, pattern)
    }

    pub fn ask(tool: impl Into<String>, pattern: Option<String>) -> Self {
        Self::new(RuleEffect::Ask, tool, pattern)
    }

    pub fn deny(tool: impl Into<String>, pattern: Option<String>) -> Self {
        Self::new(RuleEffect::Deny, tool, pattern)
    }

    pub fn matches(&self, tool_name: &str, target: &str) -> bool {
        if self.tool != "*" && !self.tool.eq_ignore_ascii_case(tool_name) {
            return false;
        }
        match &self.pattern {
            None => true,
            Some(pattern) => match_pattern(pattern, target),
        }
    }
}

pub fn primary_target(tool_name: &str, args: &Value) -> String {
    let key = match tool_name {
        "Bash" => "command",
        "Read" | "Write" | "Edit" => "file_path",
        "Glob" | "Grep" => "pattern",
        _ => return serde_json::to_string(args).unwrap_or_default(),
    };
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn match_pattern(pattern: &str, target: &str) -> bool {
    let pat = pattern.trim();
    let target = target.trim();
    if let Some(prefix) = pat.strip_suffix(":*") {
        return target == prefix || target.starts_with(&format!("{prefix} "));
    }
    if pat.contains('*') || pat.contains('?') || pat.contains('[') {
        let normalized = target.replace('\\', "/");
        if glob_match(pat, &normalized) {
            return true;
        }
        if !pat.contains('/')
            && let Some(base) = normalized.rsplit('/').next()
        {
            return glob_match(pat, base);
        }
        false
    } else {
        target == pat
    }
}

#[derive(Debug, Clone)]
pub struct ToolApprovalRequest {
    pub tool_name: String,
    pub arguments: Value,
    pub target: String,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow,
    AllowAlways,
    Deny,
}

#[derive(Clone)]
pub struct ToolApprover(
    Arc<dyn Fn(ToolApprovalRequest) -> BoxFuture<'static, ApprovalDecision> + Send + Sync>,
);

impl fmt::Debug for ToolApprover {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ToolApprover(..)")
    }
}

impl ToolApprover {
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn(ToolApprovalRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ApprovalDecision> + Send + 'static,
    {
        Self(Arc::new(move |req| Box::pin(f(req))))
    }

    pub async fn approve(&self, request: ToolApprovalRequest) -> ApprovalDecision {
        (self.0)(request).await
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionDecision {
    Allow,
    Ask(String),
    Deny(String),
}

#[derive(Debug, Clone)]
pub struct PermissionManager {
    mode: PermissionMode,
    rules: Vec<PermissionRule>,
    session_allows: Vec<PermissionRule>,
    approver: Option<ToolApprover>,
    working_dir: Option<PathBuf>,
    plan_file: Option<PathBuf>,
    pre_plan_mode: PermissionMode,
}

impl PermissionManager {
    pub fn new(
        mode: PermissionMode,
        rules: Vec<PermissionRule>,
        approver: Option<ToolApprover>,
    ) -> Self {
        Self {
            mode,
            rules,
            session_allows: Vec::new(),
            approver,
            working_dir: None,
            plan_file: None,
            pre_plan_mode: if mode == PermissionMode::Plan {
                PermissionMode::AcceptEdits
            } else {
                mode
            },
        }
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    pub fn rules(&self) -> &[PermissionRule] {
        &self.rules
    }

    pub fn set_approver(&mut self, approver: Option<ToolApprover>) {
        self.approver = approver;
    }

    pub fn set_working_dir(&mut self, dir: PathBuf) {
        self.working_dir = Some(dir);
    }

    pub fn set_plan_file(&mut self, path: Option<PathBuf>) {
        self.plan_file = path;
    }

    pub fn plan_file(&self) -> Option<&Path> {
        self.plan_file.as_deref()
    }

    pub fn pre_plan_mode(&self) -> PermissionMode {
        match self.pre_plan_mode {
            PermissionMode::ReadOnly | PermissionMode::Plan => PermissionMode::AcceptEdits,
            other => other,
        }
    }

    pub fn set_mode(&mut self, mode: PermissionMode) {
        if mode == PermissionMode::Plan && self.mode != PermissionMode::Plan {
            self.pre_plan_mode = self.mode;
        }
        self.mode = mode;
    }

    fn is_plan_file(&self, args: &Value) -> bool {
        let (Some(plan), Some(raw)) = (
            &self.plan_file,
            args.get("file_path").and_then(Value::as_str),
        ) else {
            return false;
        };
        let raw_path = Path::new(raw);
        let joined = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else if let Some(wd) = &self.working_dir {
            wd.join(raw_path)
        } else {
            raw_path.to_path_buf()
        };
        normalize_path(&joined) == normalize_path(plan)
    }

    pub fn add_rule(&mut self, rule: PermissionRule) {
        self.rules.push(rule);
    }

    pub fn decide(
        &self,
        tool_name: &str,
        permission: ToolPermission,
        args: &Value,
    ) -> PermissionDecision {
        let target = primary_target(tool_name, args);
        let matches_effect = |effect: RuleEffect| {
            self.rules
                .iter()
                .find(|r| r.effect == effect && r.matches(tool_name, &target))
        };

        if let Some(rule) = matches_effect(RuleEffect::Deny) {
            return PermissionDecision::Deny(format!(
                "Denied by permission rule for '{}' ({:?})",
                rule.tool, rule.pattern
            ));
        }

        if self
            .session_allows
            .iter()
            .any(|r| r.matches(tool_name, &target))
        {
            return PermissionDecision::Allow;
        }

        if self.mode == PermissionMode::Plan {
            if tool_name == "ExitPlanMode" {
                return PermissionDecision::Ask(
                    "Approve the plan and exit Plan Mode to start implementation".to_string(),
                );
            }
            if permission == ToolPermission::ReadOnly {
                return PermissionDecision::Allow;
            }
            if matches!(tool_name, "Write" | "Edit") && self.is_plan_file(args) {
                return PermissionDecision::Allow;
            }
            let plan_hint = self
                .plan_file
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "the designated plan file".to_string());
            return PermissionDecision::Deny(format!(
                "Plan Mode is active: '{tool_name}' is blocked. Use read-only tools to investigate, write your plan to '{plan_hint}', then call ExitPlanMode for approval."
            ));
        }

        if self.mode == PermissionMode::ReadOnly && permission != ToolPermission::ReadOnly {
            return PermissionDecision::Deny(format!(
                "Permission denied: tool '{tool_name}' requires {permission:?} permission, current mode is ReadOnly"
            ));
        }

        if let Some(rule) = matches_effect(RuleEffect::Ask) {
            return PermissionDecision::Ask(format!(
                "Approval requested by rule for '{}' ({:?})",
                rule.tool, rule.pattern
            ));
        }

        if matches_effect(RuleEffect::Allow).is_some() {
            return PermissionDecision::Allow;
        }

        match self.mode {
            PermissionMode::ReadOnly | PermissionMode::Plan => PermissionDecision::Allow,
            PermissionMode::AcceptEdits => match permission {
                ToolPermission::ReadOnly | ToolPermission::Write => PermissionDecision::Allow,
                ToolPermission::Execute => self.ask_or_deny(
                    &target,
                    "Shell command requires approval in AcceptEdits mode",
                ),
            },
            PermissionMode::Auto => match permission {
                ToolPermission::ReadOnly => PermissionDecision::Allow,
                ToolPermission::Write | ToolPermission::Execute => {
                    self.ask_or_deny(&target, "Confirm tool execution")
                }
            },
        }
    }

    fn ask_or_deny(&self, target: &str, reason: &str) -> PermissionDecision {
        if self.approver.is_some() {
            PermissionDecision::Ask(reason.to_string())
        } else if self.mode == PermissionMode::AcceptEdits {
            PermissionDecision::Deny(format!(
                "Permission denied: shell command '{target}' is blocked in AcceptEdits mode"
            ))
        } else {
            PermissionDecision::Allow
        }
    }

    pub fn approver(&self) -> Option<&ToolApprover> {
        self.approver.as_ref()
    }

    pub fn remember_allow(&mut self, tool_name: &str, target: &str) {
        let pattern = if tool_name == "Bash" {
            let base = target
                .split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            if base.is_empty() {
                None
            } else {
                Some(format!("{base}:*"))
            }
        } else if target.is_empty() {
            None
        } else {
            Some(target.replace('\\', "/"))
        };
        self.session_allows
            .push(PermissionRule::allow(tool_name, pattern));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deny_wins_over_allow_and_mode() {
        let mgr = PermissionManager::new(
            PermissionMode::Auto,
            vec![
                PermissionRule::allow("Bash", Some("git *".into())),
                PermissionRule::deny("Bash", Some("git push*".into())),
            ],
            None,
        );
        assert_eq!(
            mgr.decide(
                "Bash",
                ToolPermission::Execute,
                &json!({"command": "git status"})
            ),
            PermissionDecision::Allow
        );
        assert!(matches!(
            mgr.decide(
                "Bash",
                ToolPermission::Execute,
                &json!({"command": "git push origin"})
            ),
            PermissionDecision::Deny(_)
        ));
    }

    #[test]
    fn matches_path_globs_and_command_prefix() {
        assert!(match_pattern("src/**/*.rs", "src/agent/core.rs"));
        assert!(match_pattern("*.rs", "src/agent/core.rs"));
        assert!(match_pattern("cargo test:*", "cargo test --lib"));
        assert!(match_pattern("cargo test:*", "cargo test"));
        assert!(!match_pattern("cargo test:*", "cargo test123"));
    }
}
