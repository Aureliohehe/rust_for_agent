use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use super::{
    memory::{home_dir, is_sensitive_path, project_root},
    skills::{parse_frontmatter_map, split_tool_list},
};

#[derive(Debug, Clone)]
pub struct CustomAgent {
    pub name: String,
    pub description: String,
    pub tools: Vec<String>,
    pub model: Option<String>,
    pub system_prompt: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct AgentCatalog {
    pub agents: BTreeMap<String, CustomAgent>,
}

impl AgentCatalog {
    pub fn discover(working_dir: &Path) -> Self {
        Self::discover_with_home(working_dir, home_dir().as_deref())
    }

    fn discover_with_home(working_dir: &Path, home: Option<&Path>) -> Self {
        let mut catalog = Self::default();
        let root = project_root(working_dir);
        let cwd = working_dir
            .canonicalize()
            .unwrap_or_else(|_| working_dir.to_path_buf());
        if let Some(home) = home {
            catalog.scan_dir(&home.join(".claude/agents"), home);
            catalog.scan_dir(&home.join(".agentloom/agents"), home);
        }
        let mut chain = Vec::new();
        let mut cursor = cwd;
        loop {
            chain.push(cursor.clone());
            if cursor == root || !cursor.pop() {
                break;
            }
        }
        for dir in chain {
            catalog.scan_dir(&dir.join(".claude/agents"), &root);
            catalog.scan_dir(&dir.join(".agentloom/agents"), &root);
        }
        catalog
    }

    fn scan_dir(&mut self, dir: &Path, allowed_root: &Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("md")
                || !path.is_file()
                || is_sensitive_path(&path)
            {
                continue;
            }
            let Ok(canonical) = path.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(allowed_root) {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&canonical) else {
                continue;
            };
            let fallback = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(agent) = parse_custom_agent(&raw, canonical, &fallback) {
                self.agents.insert(agent.name.clone(), agent);
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&CustomAgent> {
        self.agents.get(name)
    }

    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }

    pub fn render_prompt_section(&self) -> String {
        if self.agents.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "\n\n<available-subagents>\nCustom subagent types available via the Task tool's subagent_type parameter:\n",
        );
        for agent in self.agents.values() {
            out.push_str(&format!("- {}: {}\n", agent.name, agent.description));
        }
        out.push_str("</available-subagents>");
        out
    }
}

fn parse_custom_agent(raw: &str, path: PathBuf, fallback: &str) -> Option<CustomAgent> {
    let (meta, body) = parse_frontmatter_map(raw);
    let name = meta
        .get("name")
        .cloned()
        .filter(|n| is_valid_name(n))
        .or_else(|| {
            if is_valid_name(fallback) {
                Some(fallback.to_string())
            } else {
                None
            }
        })?;
    let description = meta
        .get("description")
        .cloned()
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| format!("Custom subagent '{name}'"));
    let tools = meta
        .get("tools")
        .map(|s| split_tool_list(s))
        .unwrap_or_default();
    let model = meta.get("model").cloned().filter(|m| !m.trim().is_empty());
    let system_prompt = body.trim();
    if system_prompt.is_empty() {
        return None;
    }
    Some(CustomAgent {
        name,
        description,
        tools,
        model,
        system_prompt: system_prompt.to_string(),
        path,
    })
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}
