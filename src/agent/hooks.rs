use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::memory::home_dir;

const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksSettings {
    #[serde(default)]
    pub hooks: HookGroups,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HookGroups {
    #[serde(default, rename = "PreToolUse")]
    pub pre_tool_use: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PostToolUse")]
    pub post_tool_use: Vec<HookMatcherGroup>,
    #[serde(default, rename = "UserPromptSubmit")]
    pub user_prompt_submit: Vec<HookMatcherGroup>,
    #[serde(default, rename = "PreCompact")]
    pub pre_compact: Vec<HookMatcherGroup>,
    #[serde(default, rename = "Stop")]
    pub stop: Vec<HookMatcherGroup>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookMatcherGroup {
    #[serde(default)]
    pub matcher: Option<String>,
    #[serde(default)]
    pub hooks: Vec<HookCommand>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookCommand {
    #[serde(default = "default_hook_type")]
    pub r#type: String,
    pub command: String,
    #[serde(default)]
    pub timeout: Option<u64>,
}

fn default_hook_type() -> String {
    "command".to_string()
}

#[derive(Debug, Clone, Default)]
pub struct HookRunner {
    groups: HookGroups,
    sources: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct PreToolHookResult {
    pub decision: Option<HookPermission>,
    pub reason: Option<String>,
    pub additional_context: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookPermission {
    Allow,
    Deny,
    Ask,
}

#[derive(Debug, Clone)]
pub struct HookBlock {
    pub reason: String,
}

impl HookRunner {
    pub fn disabled() -> Self {
        Self::default()
    }

    pub fn discover(working_dir: &Path) -> Self {
        if let Ok(val) = std::env::var("AGENT_LOAD_HOOKS")
            && matches!(val.as_str(), "0" | "false" | "off")
        {
            return Self::disabled();
        }
        let mut candidates = Vec::new();
        if let Some(home) = home_dir() {
            candidates.push(home.join(".claude").join("settings.json"));
            candidates.push(home.join(".agentloom").join("settings.json"));
        }
        candidates.push(working_dir.join(".claude").join("settings.json"));
        candidates.push(working_dir.join(".claude").join("settings.local.json"));
        candidates.push(working_dir.join(".agentloom").join("settings.json"));
        Self::from_files(&candidates)
    }

    pub fn from_files(paths: &[PathBuf]) -> Self {
        let mut groups = HookGroups::default();
        let mut sources = Vec::new();
        for path in paths {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            match serde_json::from_str::<HooksSettings>(&text) {
                Ok(settings) => {
                    groups.pre_tool_use.extend(settings.hooks.pre_tool_use);
                    groups.post_tool_use.extend(settings.hooks.post_tool_use);
                    groups
                        .user_prompt_submit
                        .extend(settings.hooks.user_prompt_submit);
                    groups.pre_compact.extend(settings.hooks.pre_compact);
                    groups.stop.extend(settings.hooks.stop);
                    sources.push(path.clone());
                }
                Err(err) => {
                    tracing::warn!("Failed to parse hooks in '{}': {err}", path.display());
                }
            }
        }
        Self { groups, sources }
    }

    pub fn is_empty(&self) -> bool {
        self.groups.pre_tool_use.is_empty()
            && self.groups.post_tool_use.is_empty()
            && self.groups.user_prompt_submit.is_empty()
            && self.groups.pre_compact.is_empty()
            && self.groups.stop.is_empty()
    }

    pub fn sources(&self) -> &[PathBuf] {
        &self.sources
    }

    pub async fn run_pre_tool_use(
        &self,
        tool_name: &str,
        tool_input: &Value,
        base: &HookBase,
    ) -> Result<PreToolHookResult, HookBlock> {
        let payload = json!({
            "session_id": base.session_id,
            "cwd": base.cwd,
            "hook_event_name": "PreToolUse",
            "tool_name": tool_name,
            "tool_input": tool_input,
        });
        let outputs = self
            .run_matching(
                &self.groups.pre_tool_use,
                Some(tool_name),
                &payload,
                &base.cwd,
            )
            .await;
        let mut result = PreToolHookResult::default();
        for out in outputs {
            if out.exit_code == Some(2) {
                return Err(HookBlock {
                    reason: out.blocking_message("PreToolUse hook denied tool execution"),
                });
            }
            if let Some(v) = out.json() {
                let specific = v.get("hookSpecificOutput").unwrap_or(&v);
                let decision = specific
                    .get("permissionDecision")
                    .or_else(|| specific.get("decision"))
                    .and_then(Value::as_str)
                    .and_then(parse_decision);
                let reason = specific
                    .get("permissionDecisionReason")
                    .or_else(|| specific.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let ctx = specific
                    .get("additionalContext")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(d) = decision {
                    if d == HookPermission::Deny {
                        return Err(HookBlock {
                            reason: reason
                                .unwrap_or_else(|| "Denied by PreToolUse hook".to_string()),
                        });
                    }
                    if result.decision != Some(HookPermission::Deny) {
                        result.decision = Some(d);
                    }
                }
                if reason.is_some() {
                    result.reason = reason;
                }
                if ctx.is_some() {
                    result.additional_context = ctx;
                }
            }
        }
        Ok(result)
    }

    pub async fn run_post_tool_use(
        &self,
        tool_name: &str,
        tool_input: &Value,
        tool_response: &Value,
        base: &HookBase,
    ) -> Option<String> {
        let payload = json!({
            "session_id": base.session_id,
            "cwd": base.cwd,
            "hook_event_name": "PostToolUse",
            "tool_name": tool_name,
            "tool_input": tool_input,
            "tool_response": tool_response,
        });
        let outputs = self
            .run_matching(
                &self.groups.post_tool_use,
                Some(tool_name),
                &payload,
                &base.cwd,
            )
            .await;
        let mut notes = Vec::new();
        for out in outputs {
            if out.exit_code == Some(2) {
                notes.push(out.stderr.trim().to_string());
            } else if let Some(v) = out.json() {
                if v.get("decision").and_then(Value::as_str) == Some("block") {
                    if let Some(reason) = v.get("reason").and_then(Value::as_str) {
                        notes.push(reason.to_string());
                    }
                } else if let Some(ctx) = v
                    .get("hookSpecificOutput")
                    .and_then(|s| s.get("additionalContext"))
                    .and_then(Value::as_str)
                {
                    notes.push(ctx.to_string());
                }
            }
        }
        if notes.is_empty() {
            None
        } else {
            Some(notes.join("\n"))
        }
    }

    pub async fn run_user_prompt_submit(
        &self,
        prompt: &str,
        base: &HookBase,
    ) -> Result<Option<String>, HookBlock> {
        let payload = json!({
            "session_id": base.session_id,
            "cwd": base.cwd,
            "hook_event_name": "UserPromptSubmit",
            "prompt": prompt,
        });
        let outputs = self
            .run_matching(&self.groups.user_prompt_submit, None, &payload, &base.cwd)
            .await;
        let mut contexts = Vec::new();
        for out in outputs {
            if out.exit_code == Some(2) {
                return Err(HookBlock {
                    reason: out.blocking_message("Prompt blocked by UserPromptSubmit hook"),
                });
            }
            if let Some(v) = out.json() {
                if v.get("decision").and_then(Value::as_str) == Some("block") {
                    return Err(HookBlock {
                        reason: v
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("Prompt blocked by hook")
                            .to_string(),
                    });
                }
                if let Some(ctx) = v
                    .get("hookSpecificOutput")
                    .and_then(|s| s.get("additionalContext"))
                    .or_else(|| v.get("additionalContext"))
                    .and_then(Value::as_str)
                {
                    contexts.push(ctx.to_string());
                }
            } else if !out.stdout.trim().is_empty() {
                contexts.push(out.stdout.trim().to_string());
            }
        }
        if contexts.is_empty() {
            Ok(None)
        } else {
            Ok(Some(contexts.join("\n")))
        }
    }

    pub async fn run_pre_compact(&self, trigger: &str, base: &HookBase) -> Option<String> {
        let payload = json!({
            "session_id": base.session_id,
            "cwd": base.cwd,
            "hook_event_name": "PreCompact",
            "trigger": trigger,
        });
        let outputs = self
            .run_matching(&self.groups.pre_compact, None, &payload, &base.cwd)
            .await;
        let notes: Vec<String> = outputs
            .into_iter()
            .filter(|o| o.exit_code == Some(2))
            .map(|o| o.blocking_message("PreCompact hook feedback"))
            .collect();
        if notes.is_empty() {
            None
        } else {
            Some(notes.join("\n"))
        }
    }

    pub async fn run_stop(&self, stop_hook_active: bool, base: &HookBase) -> Option<HookBlock> {
        let payload = json!({
            "session_id": base.session_id,
            "cwd": base.cwd,
            "hook_event_name": "Stop",
            "stop_hook_active": stop_hook_active,
        });
        let outputs = self
            .run_matching(&self.groups.stop, None, &payload, &base.cwd)
            .await;
        for out in outputs {
            if out.exit_code == Some(2) {
                return Some(HookBlock {
                    reason: out.blocking_message("Stop hook requested continuation"),
                });
            }
            if let Some(v) = out.json()
                && v.get("decision").and_then(Value::as_str) == Some("block")
            {
                return Some(HookBlock {
                    reason: v
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("Stop hook requested continuation")
                        .to_string(),
                });
            }
        }
        None
    }

    async fn run_matching(
        &self,
        groups: &[HookMatcherGroup],
        tool_name: Option<&str>,
        payload: &Value,
        cwd: &Path,
    ) -> Vec<HookOutput> {
        let mut futures = Vec::new();
        for group in groups {
            if !matcher_matches(group.matcher.as_deref(), tool_name) {
                continue;
            }
            for hook in &group.hooks {
                if hook.r#type != "command" || hook.command.trim().is_empty() {
                    continue;
                }
                futures.push(run_command_hook(hook, payload, cwd));
            }
        }
        futures::future::join_all(futures).await
    }
}

#[derive(Debug, Clone)]
pub struct HookBase {
    pub session_id: String,
    pub cwd: PathBuf,
}

struct HookOutput {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl HookOutput {
    fn json(&self) -> Option<Value> {
        let trimmed = self.stdout.trim();
        if trimmed.is_empty() {
            return None;
        }
        serde_json::from_str(trimmed).ok()
    }

    fn blocking_message(&self, fallback: &str) -> String {
        let err = self.stderr.trim();
        if !err.is_empty() {
            return err.to_string();
        }
        let out = self.stdout.trim();
        if !out.is_empty() {
            return out.to_string();
        }
        fallback.to_string()
    }
}

async fn run_command_hook(hook: &HookCommand, payload: &Value, cwd: &Path) -> HookOutput {
    let timeout = Duration::from_secs(
        hook.timeout
            .unwrap_or(DEFAULT_HOOK_TIMEOUT_SECS)
            .clamp(1, 300),
    );
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("cmd");
        c.args(["/C", &hook.command]);
        c
    } else {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", &hook.command]);
        c
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return HookOutput {
                exit_code: Some(-1),
                stdout: String::new(),
                stderr: format!("Failed to spawn hook '{}': {err}", hook.command),
            };
        }
    };
    let input = payload.to_string();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let wait = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        if let Some(ref mut s) = stdout_pipe {
            let _ = s.read_to_end(&mut out).await;
        }
        if let Some(ref mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut err).await;
        }
        let status = child.wait().await;
        (status, out, err)
    };
    match tokio::time::timeout(timeout, wait).await {
        Ok((Ok(status), out, err)) => HookOutput {
            exit_code: status.code(),
            stdout: String::from_utf8_lossy(&out).into_owned(),
            stderr: String::from_utf8_lossy(&err).into_owned(),
        },
        Ok((Err(e), _, _)) => HookOutput {
            exit_code: Some(-1),
            stdout: String::new(),
            stderr: format!("Hook wait error: {e}"),
        },
        Err(_) => HookOutput {
            exit_code: Some(-1),
            stdout: String::new(),
            stderr: format!("Hook timed out after {}s", timeout.as_secs()),
        },
    }
}

fn matcher_matches(matcher: Option<&str>, tool_name: Option<&str>) -> bool {
    let Some(m) = matcher.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if m == "*" {
        return true;
    }
    let Some(name) = tool_name else {
        return false;
    };
    if m == name || m.split('|').any(|part| part.trim() == name) {
        return true;
    }
    Regex::new(m).map(|re| re.is_match(name)).unwrap_or(false)
}

fn parse_decision(raw: &str) -> Option<HookPermission> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "allow" => Some(HookPermission::Allow),
        "deny" | "block" => Some(HookPermission::Deny),
        "ask" => Some(HookPermission::Ask),
        _ => None,
    }
}
