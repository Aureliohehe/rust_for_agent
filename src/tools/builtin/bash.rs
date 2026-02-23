use std::{
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use schemars::JsonSchema;
use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

use crate::{
    agent::shell::PersistentShell,
    cancel::CancellationToken,
    tools::tool::{Tool, ToolContext, ToolPermission, TypedTool},
};

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_OUTPUT_CHARS: usize = 20_000;
const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
const MAX_WAIT_TIMEOUT_MS: u64 = 300_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BashParams {
    #[schemars(description = "Shell command to execute in the working directory")]
    pub command: String,
    #[schemars(description = "Timeout in seconds (default: 120)")]
    pub timeout: Option<u64>,
    #[schemars(
        description = "Run the command in the background and return a shell ID immediately (default: false)"
    )]
    pub run_in_background: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BashOutputParams {
    #[schemars(
        description = "ID of the background shell returned by Bash(run_in_background=true)"
    )]
    pub bash_id: String,
    #[schemars(description = "Wait for the command to finish before returning (default: false)")]
    pub block: Option<bool>,
    #[schemars(
        description = "Maximum time to wait in milliseconds when block=true (default: 30000)"
    )]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KillShellParams {
    #[schemars(description = "ID of the running background shell to terminate")]
    pub bash_id: String,
}

pub fn bash_tool() -> impl Tool {
    TypedTool::new(
        "Bash",
        "Execute a shell command in a persistent shell session (cd and exported environment variables persist across calls) and return its exit code, stdout, and stderr. Set run_in_background=true for long-running commands and poll with BashOutput.",
        ToolPermission::Execute,
        |params: BashParams, ctx: ToolContext| async move {
            let timeout_secs = params.timeout.unwrap_or(DEFAULT_TIMEOUT_SECS).clamp(1, 600);
            if params.run_in_background.unwrap_or(false) {
                let description: String = params.command.chars().take(80).collect();
                let registry = ctx.background_tasks.clone();
                let working_dir = ctx.working_dir.clone();
                let command = params.command.clone();
                let id = registry.spawn_streaming(
                    description,
                    "bash".to_string(),
                    &ctx.cancellation,
                    move |token, live| async move {
                        run_one_shot(
                            &command,
                            &working_dir,
                            Duration::from_secs(timeout_secs),
                            &token,
                            Some(live),
                        )
                        .await
                    },
                );
                return Ok(format!(
                    "Started background shell '{id}'. Use BashOutput with bash_id=\"{id}\" (optionally block=true) to check output, or KillShell to terminate it."
                ));
            }

            if PersistentShell::supports_persistent() {
                let mut guard = ctx.shell.lock().await;
                if guard.is_none() {
                    *guard = PersistentShell::spawn(&ctx.working_dir).ok();
                }
                if let Some(shell) = guard.as_mut() {
                    let res = shell
                        .execute(
                            &params.command,
                            Duration::from_secs(timeout_secs),
                            &ctx.cancellation,
                        )
                        .await;
                    match res {
                        Ok(out) => {
                            let mut result = String::new();
                            if let Some(code) = out.exit_code {
                                result.push_str(&format!("Exit code: {code}\n"));
                            } else {
                                result.push_str("Exit code: terminated by signal\n");
                            }
                            let stdout = truncate(&out.stdout);
                            let stderr = truncate(&out.stderr);
                            if !stdout.is_empty() {
                                result.push_str(&format!("STDOUT:\n{stdout}\n"));
                            }
                            if !stderr.is_empty() {
                                result.push_str(&format!("STDERR:\n{stderr}\n"));
                            }
                            if out.cwd != ctx.working_dir {
                                result.push_str(&format!("[Shell cwd: {}]\n", out.cwd.display()));
                            }
                            let failed = out.exit_code != Some(0);
                            if failed {
                                return Err(anyhow::anyhow!(result));
                            }
                            return Ok(result);
                        }
                        Err(err) => {
                            if let Some(mut dead) = guard.take() {
                                dead.shutdown().await;
                            }
                            return Err(err);
                        }
                    }
                }
            }

            run_one_shot(
                &params.command,
                &ctx.working_dir,
                Duration::from_secs(timeout_secs),
                &ctx.cancellation,
                None,
            )
            .await
        },
    )
}

pub fn bash_output_tool() -> impl Tool {
    TypedTool::new(
        "BashOutput",
        "Check the status and output of a background shell started with Bash(run_in_background=true). Set block=true to wait until it finishes or times out.",
        ToolPermission::ReadOnly,
        |params: BashOutputParams, ctx: ToolContext| async move {
            let handle = ctx
                .background_tasks
                .get(&params.bash_id)
                .ok_or_else(|| anyhow::anyhow!("Unknown background shell '{}'", params.bash_id))?;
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
                "(no output yet; command is still running)".to_string()
            } else {
                output
            };
            Ok(format!(
                "Shell {} [{}]\nStatus: {}\n{}",
                handle.id,
                handle.description,
                status.as_str(),
                body
            ))
        },
    )
}

pub fn kill_shell_tool() -> impl Tool {
    TypedTool::new(
        "KillShell",
        "Terminate a running background shell by its bash_id.",
        ToolPermission::ReadOnly,
        |params: KillShellParams, ctx: ToolContext| async move {
            let handle = ctx
                .background_tasks
                .get(&params.bash_id)
                .ok_or_else(|| anyhow::anyhow!("Unknown background shell '{}'", params.bash_id))?;
            let (status, _) = handle.snapshot();
            if status.is_finished() {
                return Ok(format!(
                    "Background shell '{}' has already finished with status '{}'.",
                    handle.id,
                    status.as_str()
                ));
            }
            handle.cancellation.cancel();
            handle
                .wait(Duration::from_millis(2_000), &ctx.cancellation)
                .await;
            let (status, _) = handle.snapshot();
            Ok(format!(
                "Kill requested for background shell '{}'. Current status: '{}'.",
                handle.id,
                status.as_str()
            ))
        },
    )
}

async fn run_one_shot(
    command: &str,
    working_dir: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
    live: Option<Arc<Mutex<String>>>,
) -> anyhow::Result<String> {
    let mut cmd = shell_command(command);
    cmd.current_dir(working_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut wait_handle = tokio::spawn(async move { child.wait().await });

    let run = async {
        let out_task = async {
            match stdout {
                Some(s) => drain_stream(s, live.clone()).await,
                None => String::new(),
            }
        };
        let err_task = async {
            match stderr {
                Some(s) => drain_stream(s, live.clone()).await,
                None => String::new(),
            }
        };
        let (stdout_text, stderr_text, status) = tokio::join!(out_task, err_task, &mut wait_handle);
        let status = status??;
        let stdout = truncate(&stdout_text);
        let stderr = truncate(&stderr_text);
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "terminated by signal".to_string());

        let mut result = format!("Exit code: {code}\n");
        if !stdout.is_empty() {
            result.push_str(&format!("STDOUT:\n{stdout}\n"));
        }
        if !stderr.is_empty() {
            result.push_str(&format!("STDERR:\n{stderr}\n"));
        }
        if status.success() {
            Ok(result)
        } else {
            Err(anyhow::anyhow!(result))
        }
    };

    tokio::select! {
        _ = cancel.cancelled() => {
            wait_handle.abort();
            anyhow::bail!("Command cancelled by user");
        }
        res = tokio::time::timeout(timeout, run) => {
            match res {
                Ok(r) => r,
                Err(_) => {
                    wait_handle.abort();
                    anyhow::bail!("Command timed out after {} seconds", timeout.as_secs());
                }
            }
        }
    }
}

async fn drain_stream(
    mut stream: impl AsyncRead + Unpin,
    live: Option<Arc<Mutex<String>>>,
) -> String {
    let mut out = String::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let text = String::from_utf8_lossy(&chunk[..n]);
                out.push_str(&text);
                if let Some(slot) = &live
                    && let Ok(mut guard) = slot.lock()
                {
                    guard.push_str(&text);
                }
            }
        }
    }
    out
}

fn shell_command(command: &str) -> Command {
    if let Ok(shell) = std::env::var("AGENT_SHELL") {
        let mut parts = shell.split_whitespace();
        if let Some(bin) = parts.next() {
            let mut cmd = Command::new(bin);
            cmd.args(parts).arg(command);
            return cmd;
        }
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

fn truncate(text: &str) -> String {
    if text.chars().count() <= MAX_OUTPUT_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(MAX_OUTPUT_CHARS / 2).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(MAX_OUTPUT_CHARS / 2)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{head}\n...[output truncated]...\n{tail}")
}
