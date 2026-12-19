use std::{io::Write, path::PathBuf};

use agentloom::{
    agent::{
        Agent, AgentConfig, AgentEvent,
        session::{latest_session_in, resolve_session_in},
    },
    cancel::CancelledError,
    cli::run_repl,
    tui::{run_tui, should_use_tui},
};
use futures::StreamExt;
use tracing::Level;
use tracing_subscriber::FmtSubscriber;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();

    let subscriber = FmtSubscriber::builder()
        .with_max_level(Level::WARN)
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config = AgentConfig::from_env();
    config.persist_session = true;

    let mut prompt_parts = Vec::new();
    let mut resume_target: Option<Option<String>> = None;
    let mut continue_latest = false;
    let mut force_plain = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--no-session" => config.persist_session = false,
            "--plain" => force_plain = true,
            "--tui" => force_plain = false,
            "--continue" | "-c" => continue_latest = true,
            "--resume" | "-r" => {
                let next = iter.next();
                if let Some(id) = next.as_deref()
                    && !id.starts_with('-')
                {
                    resume_target = Some(Some(id.to_string()));
                } else {
                    if let Some(flag) = next {
                        prompt_parts.push(flag);
                    }
                    resume_target = Some(None);
                }
            }
            "--help" | "-h" => {
                println!(
                    r#"Usage: agentloom [OPTIONS] [PROMPT]

Options:
  --resume, -r [ID]  Resume a session by ID/prefix (default: latest)
  --continue, -c     Continue the most recent session
  --no-session       Do not persist this session to disk
  --plain            Use line-oriented REPL instead of the full-screen TUI
  --help, -h         Show this help message"#
                );
                return Ok(());
            }
            _ => prompt_parts.push(arg),
        }
    }

    let resume_path = resolve_resume_path(&config, resume_target, continue_latest)?;
    let mut agent = Agent::with_resume_target(config, resume_path.as_deref())?;
    for status in agent.connect_configured_mcp().await {
        if status.connected {
            eprintln!(
                "[MCP] {} connected ({} tools)",
                status.name, status.tool_count
            );
        } else {
            eprintln!(
                "[MCP] {} failed: {}",
                status.name,
                status.error.as_deref().unwrap_or("unknown error")
            );
        }
    }

    if prompt_parts.is_empty() {
        if should_use_tui(force_plain) {
            return run_tui(agent).await;
        }
        if let Some(id) = agent.session_id() {
            eprintln!("[session {id}]");
        }
        return run_repl(agent).await;
    }

    let prompt = prompt_parts.join(" ");
    let stream = agent.run_stream(&prompt);
    futures::pin_mut!(stream);

    while let Some(event) = stream.next().await {
        match event {
            Ok(AgentEvent::TurnStart { turn }) => {
                eprintln!("\n--- Turn {turn} ---");
            }
            Ok(AgentEvent::TextDelta(text)) => {
                print!("{text}");
                std::io::stdout().flush()?;
            }
            Ok(AgentEvent::ReasoningDelta(reasoning)) => {
                eprint!("\x1b[2m{reasoning}\x1b[0m");
            }
            Ok(AgentEvent::ToolCall {
                name, arguments, ..
            }) => {
                eprintln!("\n[Tool call] {name}({arguments})");
            }
            Ok(AgentEvent::ToolResult { name, output, .. }) => {
                let status = if output.is_error { "ERROR" } else { "OK" };
                let preview: String = output.content.chars().take(300).collect();
                eprintln!("[Tool result {status}] {name}: {preview}");
            }
            Ok(AgentEvent::MentionsAttached { files }) => {
                eprintln!("[Attached: {}]", files.join(", "));
            }
            Ok(AgentEvent::Compacted {
                before_tokens,
                after_tokens,
            }) => {
                eprintln!("\n[Context compacted] {before_tokens} -> {after_tokens} tokens");
            }
            Ok(AgentEvent::Done {
                total_turns,
                total_usage,
                ..
            }) => {
                println!(
                    "\n\nFinished in {total_turns} turn(s). Tokens: {} (prompt: {}, completion: {})",
                    total_usage.total_tokens,
                    total_usage.prompt_tokens,
                    total_usage.completion_tokens
                );
            }
            Err(err) => {
                if err.downcast_ref::<CancelledError>().is_some() {
                    eprintln!("\nInterrupted.");
                    break;
                }
                return Err(err);
            }
            _ => {}
        }
    }

    Ok(())
}

fn resolve_resume_path(
    config: &AgentConfig,
    resume: Option<Option<String>>,
    continue_latest: bool,
) -> anyhow::Result<Option<PathBuf>> {
    let root = config.session_dir.as_deref();
    if let Some(id) = resume {
        return match id {
            Some(id) => Ok(Some(resolve_session_in(root, &config.working_dir, &id)?)),
            None => latest_session_in(root, &config.working_dir)?
                .map(Some)
                .ok_or_else(|| anyhow::anyhow!("No previous session found to resume")),
        };
    }
    if continue_latest {
        return latest_session_in(root, &config.working_dir)?
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("No previous session found to continue"));
    }
    Ok(None)
}
