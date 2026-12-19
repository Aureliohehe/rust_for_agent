use std::{
    collections::hash_map::DefaultHasher,
    fs::{File, OpenOptions},
    hash::{Hash, Hasher},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use async_openai::types::chat::{
    ChatCompletionRequestMessage, ChatCompletionRequestSystemMessageArgs,
};
use serde::{Deserialize, Serialize};

use super::{history::ConversationHistory, memory::home_dir};

const SESSION_VERSION: u32 = 1;
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionRecord {
    Header {
        session_id: String,
        working_dir: PathBuf,
        model: String,
        system_prompt: String,
        created_at_ms: u64,
        version: u32,
    },
    Message {
        message: Box<ChatCompletionRequestMessage>,
    },
    Compaction {
        summary: String,
        keep_last: usize,
    },
    Pruned {
        keep_recent: usize,
        min_chars: usize,
    },
    Rewind {
        keep_len: usize,
    },
    Cleared,
}

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub session_id: String,
    pub path: PathBuf,
    pub model: String,
    pub created_at_ms: u64,
    pub modified_at_ms: u64,
    pub records: usize,
}

#[derive(Debug)]
pub struct LoadedSession {
    pub session_id: String,
    pub model: String,
    pub working_dir: PathBuf,
    pub messages: Vec<ChatCompletionRequestMessage>,
}

pub struct SessionStore {
    pub session_id: String,
    pub path: PathBuf,
    file: File,
}

impl SessionStore {
    pub fn create(working_dir: &Path, model: &str, system_prompt: &str) -> anyhow::Result<Self> {
        let dir = session_dir_for(working_dir)?;
        Self::create_at(&dir, working_dir, model, system_prompt)
    }

    pub fn create_in(
        root: &Path,
        working_dir: &Path,
        model: &str,
        system_prompt: &str,
    ) -> anyhow::Result<Self> {
        let dir = session_dir_in(root, working_dir);
        Self::create_at(&dir, working_dir, model, system_prompt)
    }

    fn create_at(
        dir: &Path,
        working_dir: &Path,
        model: &str,
        system_prompt: &str,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let now = now_ms();
        let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("{now:x}-{seq:04x}");
        let path = dir.join(format!("{session_id}.jsonl"));
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)?;
        let mut store = Self {
            session_id,
            path,
            file,
        };
        store.write_record(&SessionRecord::Header {
            session_id: store.session_id.clone(),
            working_dir: working_dir.to_path_buf(),
            model: model.to_string(),
            system_prompt: system_prompt.to_string(),
            created_at_ms: now,
            version: SESSION_VERSION,
        })?;
        Ok(store)
    }

    pub fn open_append(path: &Path) -> anyhow::Result<Self> {
        let loaded = Self::load(path)?;
        let file = OpenOptions::new().append(true).open(path)?;
        Ok(Self {
            session_id: loaded.session_id,
            path: path.to_path_buf(),
            file,
        })
    }

    pub fn load(path: &Path) -> anyhow::Result<LoadedSession> {
        let file = File::open(path)?;
        let reader = BufReader::new(file);
        let mut header: Option<(String, String, PathBuf)> = None;
        let mut history = ConversationHistory::new("placeholder")?;

        for (idx, line) in reader.lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let record: SessionRecord = match serde_json::from_str(&line) {
                Ok(rec) => rec,
                Err(err) => {
                    tracing::warn!(
                        "Skipping malformed session record {} in {}: {err}",
                        idx + 1,
                        path.display()
                    );
                    continue;
                }
            };
            match record {
                SessionRecord::Header {
                    session_id,
                    model,
                    working_dir,
                    system_prompt,
                    ..
                } => {
                    history = ConversationHistory::new(&system_prompt)?;
                    header = Some((session_id, model, working_dir));
                }
                SessionRecord::Message { message } => {
                    history.push_raw(*message);
                }
                SessionRecord::Compaction { summary, keep_last } => {
                    let all = history.messages();
                    if all.len() > keep_last + 1 {
                        let recent = all[all.len() - keep_last..].to_vec();
                        history.apply_compaction(&summary, recent)?;
                    }
                }
                SessionRecord::Pruned {
                    keep_recent,
                    min_chars,
                } => {
                    history.prune_old_tool_outputs(keep_recent, min_chars);
                }
                SessionRecord::Rewind { keep_len } => {
                    history.truncate(keep_len);
                }
                SessionRecord::Cleared => {
                    let system = history.messages().first().cloned();
                    if let Some(sys) = system {
                        history = ConversationHistory::from_messages(vec![sys])?;
                    }
                }
            }
        }

        let (session_id, model, working_dir) = header
            .ok_or_else(|| anyhow::anyhow!("Session file '{}' has no header", path.display()))?;
        Ok(LoadedSession {
            session_id,
            model,
            working_dir,
            messages: history.into_messages(),
        })
    }

    pub fn append_messages(
        &mut self,
        messages: &[ChatCompletionRequestMessage],
    ) -> anyhow::Result<()> {
        for msg in messages {
            self.write_record(&SessionRecord::Message {
                message: Box::new(msg.clone()),
            })?;
        }
        self.file.flush()?;
        Ok(())
    }

    pub fn record_compaction(&mut self, summary: &str, keep_last: usize) -> anyhow::Result<()> {
        self.write_record(&SessionRecord::Compaction {
            summary: summary.to_string(),
            keep_last,
        })?;
        self.file.flush()?;
        Ok(())
    }

    pub fn record_pruned(&mut self, keep_recent: usize, min_chars: usize) -> anyhow::Result<()> {
        self.write_record(&SessionRecord::Pruned {
            keep_recent,
            min_chars,
        })?;
        self.file.flush()?;
        Ok(())
    }

    pub fn record_cleared(&mut self) -> anyhow::Result<()> {
        self.write_record(&SessionRecord::Cleared)?;
        self.file.flush()?;
        Ok(())
    }

    pub fn record_rewind(&mut self, keep_len: usize) -> anyhow::Result<()> {
        self.write_record(&SessionRecord::Rewind { keep_len })?;
        self.file.flush()?;
        Ok(())
    }

    fn write_record(&mut self, record: &SessionRecord) -> anyhow::Result<()> {
        let mut line = serde_json::to_string(record)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        Ok(())
    }
}

pub fn session_root() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("AGENT_SESSION_DIR")
        && !dir.trim().is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    home_dir().map(|h| h.join(".agentloom").join("sessions"))
}

pub fn session_dir_for(working_dir: &Path) -> anyhow::Result<PathBuf> {
    let root = session_root().ok_or_else(|| anyhow::anyhow!("Cannot determine home directory"))?;
    Ok(session_dir_in(&root, working_dir))
}

pub fn session_dir_in(root: &Path, working_dir: &Path) -> PathBuf {
    let canonical = working_dir
        .canonicalize()
        .unwrap_or_else(|_| working_dir.to_path_buf());
    let mut hasher = DefaultHasher::new();
    canonical.hash(&mut hasher);
    let slug = canonical
        .file_name()
        .map(|s| sanitize_slug(&s.to_string_lossy()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "workspace".to_string());
    root.join(format!("{slug}-{:016x}", hasher.finish()))
}

pub fn list_sessions(working_dir: &Path) -> anyhow::Result<Vec<SessionSummary>> {
    list_sessions_in(None, working_dir)
}

pub fn list_sessions_in(
    root: Option<&Path>,
    working_dir: &Path,
) -> anyhow::Result<Vec<SessionSummary>> {
    let dir = match root {
        Some(root) => session_dir_in(root, working_dir),
        None => session_dir_for(working_dir)?,
    };
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(out);
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut lines = BufReader::new(file).lines();
        let Some(Ok(first)) = lines.next() else {
            continue;
        };
        let Ok(SessionRecord::Header {
            session_id,
            model,
            created_at_ms,
            ..
        }) = serde_json::from_str::<SessionRecord>(&first)
        else {
            continue;
        };
        let records = 1 + lines.map_while(Result::ok).count();
        let modified_at_ms = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(created_at_ms);
        out.push(SessionSummary {
            session_id,
            path,
            model,
            created_at_ms,
            modified_at_ms,
            records,
        });
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.modified_at_ms));
    out.truncate(20);
    Ok(out)
}

pub fn resolve_session(working_dir: &Path, id_or_path: &str) -> anyhow::Result<PathBuf> {
    resolve_session_in(None, working_dir, id_or_path)
}

pub fn resolve_session_in(
    root: Option<&Path>,
    working_dir: &Path,
    id_or_path: &str,
) -> anyhow::Result<PathBuf> {
    let direct = Path::new(id_or_path);
    if direct.is_file() {
        return Ok(direct.to_path_buf());
    }
    let sessions = list_sessions_in(root, working_dir)?;
    let mut matches: Vec<&SessionSummary> = sessions
        .iter()
        .filter(|s| s.session_id.starts_with(id_or_path))
        .collect();
    if matches.is_empty() {
        anyhow::bail!(
            "No session found matching '{id_or_path}' in '{}'",
            working_dir.display()
        );
    }
    if matches.len() > 1 {
        anyhow::bail!(
            "Ambiguous session prefix '{id_or_path}' ({} matches)",
            matches.len()
        );
    }
    Ok(matches.remove(0).path.clone())
}

pub fn latest_session(working_dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    latest_session_in(None, working_dir)
}

pub fn latest_session_in(
    root: Option<&Path>,
    working_dir: &Path,
) -> anyhow::Result<Option<PathBuf>> {
    Ok(list_sessions_in(root, working_dir)?
        .into_iter()
        .next()
        .map(|s| s.path))
}

pub fn system_message(system_prompt: &str) -> anyhow::Result<ChatCompletionRequestMessage> {
    Ok(ChatCompletionRequestSystemMessageArgs::default()
        .content(system_prompt)
        .build()?
        .into())
}

fn sanitize_slug(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_session_replays_messages_compaction_and_clear() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ai_sess_{}_{nanos}", std::process::id()));
        let work = dir.join("proj");
        std::fs::create_dir_all(&work).unwrap();

        let mut store =
            SessionStore::create_in(&dir.join("sessions"), &work, "mock", "sys").unwrap();
        let mut history = ConversationHistory::new("sys").unwrap();
        history.push_user("hello").unwrap();
        history.push_assistant("hi there", &[]).unwrap();
        store.append_messages(&history.messages()[1..]).unwrap();
        store
            .record_compaction("user greeted, assistant replied", 0)
            .unwrap();
        history
            .apply_compaction("user greeted, assistant replied", vec![])
            .unwrap();

        let loaded = SessionStore::load(&store.path).unwrap();
        assert_eq!(loaded.model, "mock");
        assert_eq!(loaded.messages.len(), 2);

        store.record_cleared().unwrap();
        let cleared = SessionStore::load(&store.path).unwrap();
        assert_eq!(cleared.messages.len(), 1);

        std::fs::remove_dir_all(dir).ok();
    }
}
