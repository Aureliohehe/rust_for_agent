use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_SNAPSHOT_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct FileSnapshot {
    pub path: PathBuf,
    pub existed: bool,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub id: usize,
    pub prompt_preview: String,
    pub history_len: usize,
    pub created_at_ms: u64,
    pub files: Vec<FileSnapshot>,
}

#[derive(Debug, Clone)]
pub struct CheckpointInfo {
    pub id: usize,
    pub prompt_preview: String,
    pub file_count: usize,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone)]
pub struct RewindOutcome {
    pub steps: usize,
    pub history_len: usize,
    pub restored: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

#[derive(Debug, Default)]
pub struct CheckpointStore {
    next_id: usize,
    active: Option<usize>,
    checkpoints: Vec<Checkpoint>,
}

impl CheckpointStore {
    pub fn begin_turn(&mut self, prompt: &str, history_len: usize) -> usize {
        self.next_id += 1;
        let id = self.next_id;
        self.checkpoints.push(Checkpoint {
            id,
            prompt_preview: prompt.chars().take(80).collect(),
            history_len,
            created_at_ms: now_ms(),
            files: Vec::new(),
        });
        self.active = Some(id);
        id
    }

    pub fn end_turn(&mut self) {
        self.active = None;
    }

    pub fn snapshot_file(&mut self, path: &Path) {
        let Some(active_id) = self.active else {
            return;
        };
        let Some(cp) = self.checkpoints.iter_mut().find(|c| c.id == active_id) else {
            return;
        };
        if cp.files.iter().any(|f| f.path == path) {
            return;
        }
        let (existed, content) = match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() && meta.len() <= MAX_SNAPSHOT_BYTES => {
                match std::fs::read(path) {
                    Ok(bytes) => (true, bytes),
                    Err(_) => (false, Vec::new()),
                }
            }
            Ok(_) => (false, Vec::new()),
            Err(_) => (false, Vec::new()),
        };
        cp.files.push(FileSnapshot {
            path: path.to_path_buf(),
            existed,
            content,
        });
    }

    pub fn list(&self) -> Vec<CheckpointInfo> {
        self.checkpoints
            .iter()
            .map(|c| CheckpointInfo {
                id: c.id,
                prompt_preview: c.prompt_preview.clone(),
                file_count: c.files.len(),
                created_at_ms: c.created_at_ms,
            })
            .collect()
    }

    pub fn rewind(&mut self, steps: usize) -> anyhow::Result<RewindOutcome> {
        if self.checkpoints.is_empty() {
            anyhow::bail!("No checkpoints available to rewind");
        }
        let steps = steps.max(1).min(self.checkpoints.len());
        let split = self.checkpoints.len() - steps;
        let removed = self.checkpoints.split_off(split);
        self.active = None;

        let mut restored = Vec::new();
        let mut deleted = Vec::new();
        let mut seen = HashSet::new();
        for cp in removed.iter().rev() {
            for snap in cp.files.iter().rev() {
                if !seen.insert(snap.path.clone()) {
                    continue;
                }
                if snap.existed {
                    if let Some(parent) = snap.path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&snap.path, &snap.content)?;
                    restored.push(snap.path.clone());
                } else if snap.path.exists() {
                    std::fs::remove_file(&snap.path)?;
                    deleted.push(snap.path.clone());
                }
            }
        }
        let history_len = removed.first().map(|c| c.history_len).unwrap_or(1);
        Ok(RewindOutcome {
            steps,
            history_len,
            restored,
            deleted,
        })
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
