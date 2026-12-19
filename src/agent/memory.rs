use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

const MEMORY_FILENAMES: &[&str] = &["CLAUDE.md", "AGENTS.md"];
const MAX_MEMORY_CHARS: usize = 40_000;
const MAX_IMPORT_DEPTH: usize = 5;

#[derive(Debug, Clone, Default)]
pub struct LoadedMemory {
    pub content: String,
    pub sources: Vec<PathBuf>,
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

pub fn is_sensitive_path(path: &Path) -> bool {
    for comp in path.components() {
        let name = comp.as_os_str().to_string_lossy().to_ascii_lowercase();
        if name == ".env"
            || name.starts_with(".env.")
            || name == ".git"
            || name == ".ssh"
            || name.ends_with(".pem")
            || name.ends_with(".key")
            || name == "id_rsa"
            || name == "id_ed25519"
        {
            return true;
        }
    }
    false
}

pub fn project_root(working_dir: &Path) -> PathBuf {
    let mut current = working_dir
        .canonicalize()
        .unwrap_or_else(|_| working_dir.to_path_buf());
    loop {
        if current.join(".git").exists() {
            return current;
        }
        if !current.pop() {
            break;
        }
    }
    working_dir
        .canonicalize()
        .unwrap_or_else(|_| working_dir.to_path_buf())
}

pub fn load_project_memory(working_dir: &Path) -> LoadedMemory {
    load_project_memory_with_home(working_dir, home_dir().as_deref())
}

fn load_project_memory_with_home(working_dir: &Path, home: Option<&Path>) -> LoadedMemory {
    let root = project_root(working_dir);
    let cwd = working_dir
        .canonicalize()
        .unwrap_or_else(|_| working_dir.to_path_buf());
    let mut chain = Vec::new();
    let mut cursor = cwd.clone();
    loop {
        chain.push(cursor.clone());
        if cursor == root {
            break;
        }
        if !cursor.pop() {
            break;
        }
    }
    chain.reverse();

    let mut dirs = Vec::new();
    if let Some(home) = home {
        dirs.push((home.join(".claude"), home.to_path_buf()));
        dirs.push((home.join(".agentloom"), home.to_path_buf()));
    }
    for dir in chain {
        dirs.push((dir.clone(), root.clone()));
    }

    let mut memory = LoadedMemory::default();
    let mut visited = HashSet::new();
    for (dir, allowed_root) in dirs {
        for filename in MEMORY_FILENAMES {
            let file = dir.join(filename);
            if file.is_file() {
                append_memory_file(&file, &allowed_root, 0, &mut visited, &mut memory);
            }
        }
    }
    memory
}

fn append_memory_file(
    file: &Path,
    allowed_root: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    memory: &mut LoadedMemory,
) {
    if depth > MAX_IMPORT_DEPTH || memory.content.len() >= MAX_MEMORY_CHARS {
        return;
    }
    if is_sensitive_path(file) {
        return;
    }
    let Ok(canonical) = file.canonicalize() else {
        return;
    };
    if !canonical.starts_with(allowed_root) || !visited.insert(canonical.clone()) {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(&canonical) else {
        return;
    };

    let label = canonical
        .strip_prefix(allowed_root)
        .unwrap_or(&canonical)
        .to_string_lossy()
        .replace('\\', "/");
    memory.sources.push(canonical.clone());
    memory
        .content
        .push_str(&format!("\n--- Memory: {label} ---\n"));

    let base_dir = canonical.parent().unwrap_or(allowed_root);
    for line in raw.lines() {
        if let Some(import) = parse_import(line) {
            let target = resolve_import(&import, base_dir);
            append_memory_file(&target, allowed_root, depth + 1, visited, memory);
        } else {
            memory.content.push_str(line);
            memory.content.push('\n');
        }
        if memory.content.len() >= MAX_MEMORY_CHARS {
            memory
                .content
                .push_str("\n[Project memory truncated at size limit]\n");
            break;
        }
    }
}

fn parse_import(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix('@')?;
    if rest.starts_with('"') && rest.ends_with('"') && rest.len() > 2 {
        return Some(rest[1..rest.len() - 1].to_string());
    }
    if rest.contains(char::is_whitespace) {
        return None;
    }
    let cleaned = rest.trim_end_matches([',', '.', ';', ':']);
    if cleaned.is_empty() {
        return None;
    }
    Some(cleaned.to_string())
}

fn resolve_import(import: &str, base_dir: &Path) -> PathBuf {
    if let Some(rel) = import.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rel);
    }
    let raw = Path::new(import);
    if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        base_dir.join(raw)
    }
}

pub fn render_memory_section(memory: &LoadedMemory) -> String {
    if memory.content.trim().is_empty() {
        return String::new();
    }
    format!(
        "\n\n<project-memory>\nThe following project and user memory files were loaded automatically. Follow their instructions.\n{}\n</project-memory>",
        memory.content.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ai_mem_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn loads_hierarchical_memory_with_imports_and_cycle_guard() {
        let root = temp_dir();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::write(
            root.join("CLAUDE.md"),
            "Root rules.\n@docs/guide.md\n@CLAUDE.md\n@.env\n",
        )
        .unwrap();
        std::fs::write(root.join(".env"), "SECRET=123").unwrap();
        std::fs::write(root.join("docs/guide.md"), "Guide details.").unwrap();
        std::fs::write(root.join("src/AGENTS.md"), "Src agent rules.").unwrap();

        let memory = load_project_memory_with_home(&root.join("src/nested"), None);
        assert!(memory.content.contains("Root rules."), "{}", memory.content);
        assert!(
            memory.content.contains("Guide details."),
            "{}",
            memory.content
        );
        assert!(
            memory.content.contains("Src agent rules."),
            "{}",
            memory.content
        );
        assert!(!memory.content.contains("SECRET=123"));
        assert_eq!(memory.sources.len(), 3);

        std::fs::remove_dir_all(root).ok();
    }
}
