use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use schemars::JsonSchema;
use serde::Deserialize;

use super::memory::{home_dir, project_root};

pub const AUTO_MEMORY_INDEX_FILE: &str = "MEMORY.md";
pub const AUTO_MEMORY_INDEX_MAX_LINES: usize = 200;
pub const AUTO_MEMORY_INDEX_MAX_BYTES: usize = 25 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    User,
    Feedback,
    Project,
    Reference,
}

impl MemoryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Feedback => "feedback",
            Self::Project => "project",
            Self::Reference => "reference",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryWriteMode {
    #[default]
    Append,
    Replace,
}

#[derive(Debug)]
pub struct MemorySaveOutcome {
    pub path: PathBuf,
    pub index_over_limit: bool,
}

#[derive(Debug, Clone)]
pub struct AutoMemoryStore {
    root: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl AutoMemoryStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn for_project(working_dir: &Path, override_dir: Option<&Path>) -> Option<Self> {
        if let Some(dir) = override_dir {
            return Some(Self::new(expand_home(dir)));
        }
        let home = home_dir()?;
        let project = repository_identity_root(working_dir);
        let mut hasher = DefaultHasher::new();
        project.hash(&mut hasher);
        let slug = project
            .file_name()
            .map(|name| sanitize_slug(&name.to_string_lossy()))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "project".to_string());
        Some(Self::new(
            home.join(".agentloom")
                .join("projects")
                .join(format!("{slug}-{:016x}", hasher.finish()))
                .join("memory"),
        ))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn load_index(&self) -> anyhow::Result<String> {
        let raw = match std::fs::read_to_string(self.root.join(AUTO_MEMORY_INDEX_FILE)) {
            Ok(raw) => raw,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(String::new()),
            Err(err) => return Err(err.into()),
        };
        Ok(cap_index(&raw))
    }

    pub fn read(&self, name: &str) -> anyhow::Result<String> {
        let name = validate_memory_name(name)?;
        let path = self.root.join(format!("{name}.md"));
        Ok(std::fs::read_to_string(path)?)
    }

    pub fn save(
        &self,
        kind: MemoryKind,
        name: &str,
        description: &str,
        content: &str,
        mode: MemoryWriteMode,
    ) -> anyhow::Result<MemorySaveOutcome> {
        let name = validate_memory_name(name)?;
        let description = description.trim();
        if description.is_empty() || description.contains(['\r', '\n']) {
            anyhow::bail!("Memory description must be a non-empty single line");
        }
        if description.chars().count() > 240 {
            anyhow::bail!("Memory description must be at most 240 characters");
        }
        if content.trim().is_empty() {
            anyhow::bail!("Memory content cannot be empty");
        }
        if content.len() > 100 * 1024 {
            anyhow::bail!("Memory content must be at most 100 KB");
        }

        let _guard = self
            .lock
            .lock()
            .map_err(|_| anyhow::anyhow!("Auto memory lock poisoned"))?;
        std::fs::create_dir_all(&self.root)?;
        let path = self.root.join(format!("{name}.md"));
        let existing = match std::fs::read_to_string(&path) {
            Ok(existing) => Some(existing),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let body = match (mode, existing) {
            (MemoryWriteMode::Append, Some(existing)) => {
                let previous = strip_frontmatter(&existing).trim_end();
                if previous.is_empty() {
                    content.trim().to_string()
                } else {
                    format!("{previous}\n\n{}", content.trim())
                }
            }
            _ => content.trim().to_string(),
        };
        let modified_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let topic = format!(
            "---\ntype: {}\ndescription: {}\nmodified_ms: {}\n---\n\n{}\n",
            kind.as_str(),
            description,
            modified_ms,
            body
        );
        std::fs::write(&path, topic)?;

        let index_path = self.root.join(AUTO_MEMORY_INDEX_FILE);
        let index = match std::fs::read_to_string(&index_path) {
            Ok(index) => index,
            Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err.into()),
        };
        let filename = format!("{name}.md");
        let entry = format!("- [{description}]({filename})");
        let index = upsert_index_entry(&index, &filename, &entry);
        std::fs::write(index_path, &index)?;
        Ok(MemorySaveOutcome {
            path,
            index_over_limit: index_exceeds_limit(&index),
        })
    }

    pub fn delete(&self, name: &str) -> anyhow::Result<PathBuf> {
        let name = validate_memory_name(name)?;
        let _guard = self
            .lock
            .lock()
            .map_err(|_| anyhow::anyhow!("Auto memory lock poisoned"))?;
        let path = self.root.join(format!("{name}.md"));
        std::fs::remove_file(&path)?;
        let index_path = self.root.join(AUTO_MEMORY_INDEX_FILE);
        let index = std::fs::read_to_string(&index_path).unwrap_or_default();
        let filename = format!("{name}.md");
        let next = remove_index_entry(&index, &filename);
        std::fs::write(index_path, next)?;
        Ok(path)
    }
}

pub fn render_auto_memory_section(store: &AutoMemoryStore) -> String {
    let index = match store.load_index() {
        Ok(index) if index.trim().is_empty() => "No auto memories saved yet.".to_string(),
        Ok(index) => index,
        Err(err) => {
            tracing::warn!("Failed to load auto memory index: {err:#}");
            "Auto memory index could not be loaded.".to_string()
        }
    };
    format!(
        "\n\n<auto-memory>\nRepository-scoped auto memory is stored at {}.\nSave durable user preferences, corrections, project decisions, and external references with SaveMemory. Classify them as user, feedback, project, or reference. Update an existing topic instead of creating duplicates. Do not save secrets, transient task details, code-derivable architecture or file paths, debugging fixes, or information already present in project instruction files. Use ReadMemory to load a relevant topic body on demand; DeleteMemory removes stale topics.\n\nMEMORY.md index (first {AUTO_MEMORY_INDEX_MAX_LINES} lines or {AUTO_MEMORY_INDEX_MAX_BYTES} bytes):\n{index}\n</auto-memory>",
        store.root().display()
    )
}

fn cap_index(raw: &str) -> String {
    let mut out = String::new();
    let mut truncated = raw.lines().count() > AUTO_MEMORY_INDEX_MAX_LINES;
    for line in raw.lines().take(AUTO_MEMORY_INDEX_MAX_LINES) {
        if out.len() + line.len() + usize::from(!out.is_empty()) > AUTO_MEMORY_INDEX_MAX_BYTES {
            truncated = true;
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if truncated {
        out.push_str("\n[Auto memory index truncated; consolidate or remove stale entries]");
    }
    out
}

fn index_exceeds_limit(index: &str) -> bool {
    index.lines().count() > AUTO_MEMORY_INDEX_MAX_LINES || index.len() > AUTO_MEMORY_INDEX_MAX_BYTES
}

fn upsert_index_entry(index: &str, filename: &str, entry: &str) -> String {
    let mut out = remove_index_entry(index, filename);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(entry);
    out.push('\n');
    out
}

fn remove_index_entry(index: &str, filename: &str) -> String {
    let link = format!("]({filename})");
    let mut out = index
        .lines()
        .filter(|line| !line.contains(&link))
        .collect::<Vec<_>>()
        .join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn strip_frontmatter(raw: &str) -> &str {
    let Some(rest) = raw.strip_prefix("---\n") else {
        return raw;
    };
    let Some((_, body)) = rest.split_once("\n---\n") else {
        return raw;
    };
    body
}

fn validate_memory_name(name: &str) -> anyhow::Result<String> {
    let name = name.trim().strip_suffix(".md").unwrap_or(name.trim());
    if name.is_empty() || name.len() > 64 || name.eq_ignore_ascii_case("memory") {
        anyhow::bail!("Memory name must be 1-64 characters and cannot be MEMORY");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!("Memory name may contain only ASCII letters, digits, '-' and '_'");
    }
    Ok(name.to_string())
}

fn repository_identity_root(working_dir: &Path) -> PathBuf {
    let root = project_root(working_dir);
    let Ok(raw) = std::fs::read_to_string(root.join(".git")) else {
        return root;
    };
    let Some(gitdir) = raw.trim().strip_prefix("gitdir:").map(str::trim) else {
        return root;
    };
    let gitdir = Path::new(gitdir);
    let gitdir = if gitdir.is_absolute() {
        gitdir.to_path_buf()
    } else {
        root.join(gitdir)
    };
    let gitdir = gitdir.canonicalize().unwrap_or(gitdir);
    let is_worktree = gitdir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "worktrees");
    if is_worktree
        && let Some(main_root) = gitdir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
    {
        return main_root.to_path_buf();
    }
    root
}

fn expand_home(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    path.to_path_buf()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("ai_auto_mem_{}_{nanos}", std::process::id()))
    }

    #[test]
    fn saves_appends_reads_and_deletes_topic_memories() {
        let dir = temp_dir();
        let store = AutoMemoryStore::new(&dir);
        store
            .save(
                MemoryKind::Feedback,
                "feedback_testing",
                "Use cargo test",
                "Run all targets.",
                MemoryWriteMode::Append,
            )
            .unwrap();
        store
            .save(
                MemoryKind::Feedback,
                "feedback_testing",
                "Use the full test suite",
                "Run clippy too.",
                MemoryWriteMode::Append,
            )
            .unwrap();

        let topic = store.read("feedback_testing").unwrap();
        assert!(topic.contains("type: feedback"));
        assert!(topic.contains("Run all targets."));
        assert!(topic.contains("Run clippy too."));
        let index = store.load_index().unwrap();
        assert_eq!(index.matches("feedback_testing.md").count(), 1);
        assert!(index.contains("Use the full test suite"));

        store.delete("feedback_testing").unwrap();
        assert!(!dir.join("feedback_testing.md").exists());
        assert!(!store.load_index().unwrap().contains("feedback_testing"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn rejects_path_traversal_and_caps_the_startup_index() {
        let dir = temp_dir();
        let store = AutoMemoryStore::new(&dir);
        assert!(
            store
                .save(
                    MemoryKind::Project,
                    "../outside",
                    "bad",
                    "bad",
                    MemoryWriteMode::Replace,
                )
                .is_err()
        );
        let raw = (0..205)
            .map(|i| format!("- [memory {i}](topic_{i}.md)"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(AUTO_MEMORY_INDEX_FILE), raw).unwrap();
        let capped = store.load_index().unwrap();
        assert!(capped.contains("topic_199.md"));
        assert!(!capped.contains("topic_200.md"));
        assert!(capped.contains("truncated"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn subdirectories_share_the_project_memory_directory() {
        let dir = temp_dir();
        let root = dir.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        let base = AutoMemoryStore::for_project(&root, None).unwrap();
        let nested = AutoMemoryStore::for_project(&root.join("src/nested"), None).unwrap();
        assert_eq!(base.root(), nested.root());
        std::fs::remove_dir_all(dir).ok();
    }
}
