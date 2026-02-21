use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

use crate::cancel::CancellationToken;

#[derive(Debug)]
pub struct ShellOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub cwd: PathBuf,
}

pub struct PersistentShell {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr_buf: Arc<Mutex<String>>,
    pub cwd: PathBuf,
    counter: u64,
}

impl PersistentShell {
    pub fn supports_persistent() -> bool {
        std::env::var("AGENT_SHELL")
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
    }

    pub fn spawn(working_dir: &Path) -> anyhow::Result<Self> {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/Q", "/D"]);
            c
        } else {
            Command::new("sh")
        };
        cmd.current_dir(working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("Failed to capture shell stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("Failed to capture shell stdout"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("Failed to capture shell stderr"))?;

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let err_slot = stderr_buf.clone();
        tokio::spawn(async move {
            let mut chunk = [0u8; 8192];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut guard = err_slot.lock().unwrap_or_else(|e| e.into_inner());
                        guard.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            stderr_buf,
            cwd: working_dir.to_path_buf(),
            counter: 0,
        })
    }

    pub async fn execute(
        &mut self,
        command: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> anyhow::Result<ShellOutput> {
        self.counter += 1;
        let sentinel = format!("__AI_AGENT_DONE_{}__", self.counter);
        if let Ok(mut buf) = self.stderr_buf.lock() {
            buf.clear();
        }

        #[cfg(windows)]
        let script = format!("{command}\r\necho {sentinel}%ERRORLEVEL%__& cd\r\n");
        #[cfg(not(windows))]
        let script = format!("{command}\necho \"{sentinel}$?__\"\npwd\n");

        self.stdin.write_all(script.as_bytes()).await?;
        self.stdin.flush().await?;

        let Self {
            child, stdout, cwd, ..
        } = self;
        let read_result = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = child.kill().await;
                anyhow::bail!("Command cancelled by user");
            }
            res = tokio::time::timeout(timeout, read_until_done(stdout, cwd, &sentinel)) => {
                match res {
                    Ok(r) => r,
                    Err(_) => {
                        let _ = child.kill().await;
                        anyhow::bail!("Command timed out after {} seconds", timeout.as_secs());
                    }
                }
            }
        };

        match read_result {
            Ok((exit_code, stdout_text, new_cwd)) => {
                let stderr = self
                    .stderr_buf
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                self.cwd = new_cwd;
                Ok(ShellOutput {
                    exit_code,
                    stdout: stdout_text,
                    stderr,
                    cwd: self.cwd.clone(),
                })
            }
            Err(err) => {
                let _ = self.child.kill().await;
                Err(err)
            }
        }
    }

    pub async fn shutdown(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

async fn read_until_done(
    reader: &mut BufReader<ChildStdout>,
    current_cwd: &Path,
    sentinel: &str,
) -> anyhow::Result<(Option<i32>, String, PathBuf)> {
    let mut stdout = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            anyhow::bail!("Shell process exited unexpectedly");
        }
        if let Some(pos) = line.find(sentinel) {
            if pos > 0 {
                stdout.push_str(&line[..pos]);
            }
            let rest = line[pos + sentinel.len()..].trim();
            let code_str = rest.strip_suffix("__").unwrap_or(rest).trim();
            let exit_code = code_str.parse::<i32>().ok();
            line.clear();
            let n = reader.read_line(&mut line).await?;
            let cwd = if n == 0 {
                current_cwd.to_path_buf()
            } else {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    current_cwd.to_path_buf()
                } else {
                    PathBuf::from(trimmed)
                }
            };
            return Ok((exit_code, stdout, cwd));
        }
        stdout.push_str(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn persistent_shell_preserves_cwd_and_env() {
        let dir = std::env::temp_dir().join(format!(
            "ai_shell_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let mut shell = PersistentShell::spawn(&dir).unwrap();
        let cancel = CancellationToken::new();

        #[cfg(windows)]
        let script = "cd sub && set AI_SHELL_TEST=hello42";
        #[cfg(not(windows))]
        let script = "cd sub && export AI_SHELL_TEST=hello42";
        let first = shell
            .execute(script, Duration::from_secs(10), &cancel)
            .await
            .unwrap();
        assert_eq!(first.exit_code, Some(0));
        assert!(first.cwd.ends_with("sub"));

        #[cfg(windows)]
        let check = "echo %CD%:%AI_SHELL_TEST%";
        #[cfg(not(windows))]
        let check = "echo \"$PWD:$AI_SHELL_TEST\"";
        let second = shell
            .execute(check, Duration::from_secs(10), &cancel)
            .await
            .unwrap();
        assert_eq!(second.exit_code, Some(0));
        assert!(second.stdout.contains("hello42"), "{}", second.stdout);
        assert!(second.cwd.ends_with("sub"));

        shell.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }
}
