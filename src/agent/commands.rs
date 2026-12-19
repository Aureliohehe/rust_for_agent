use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use super::{
    memory::{home_dir, is_sensitive_path, project_root},
    skills::{parse_frontmatter_map, split_tool_list},
};

#[derive(Debug, Clone)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub allowed_tools: Vec<String>,
    pub body: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct CommandCatalog {
    pub commands: BTreeMap<String, CustomCommand>,
}

impl CommandCatalog {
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
            catalog.scan_dir(&home.join(".claude/commands"), home, "");
            catalog.scan_dir(&home.join(".agentloom/commands"), home, "");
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
            catalog.scan_dir(&dir.join(".claude/commands"), &root, "");
            catalog.scan_dir(&dir.join(".agentloom/commands"), &root, "");
        }
        catalog
    }

    fn scan_dir(&mut self, dir: &Path, allowed_root: &Path, prefix: &str) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                if let Ok(name) = std::fs::canonicalize(&path)
                    && name.starts_with(allowed_root)
                {
                    let sub = path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let next_prefix = if prefix.is_empty() {
                        sub
                    } else {
                        format!("{prefix}:{sub}")
                    };
                    self.scan_dir(&path, allowed_root, &next_prefix);
                }
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some("md") || is_sensitive_path(&path) {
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
            let full_name = if prefix.is_empty() {
                fallback
            } else {
                format!("{prefix}:{fallback}")
            };
            if let Some(cmd) = parse_custom_command(&raw, canonical, &full_name) {
                self.commands.insert(cmd.name.clone(), cmd);
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&CustomCommand> {
        self.commands.get(name)
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    pub fn expand(&self, name: &str, args: &str) -> Option<String> {
        let cmd = self.get(name)?;
        let mut body = cmd.body.replace("$ARGUMENTS", args);
        let positional: Vec<&str> = args.split_whitespace().collect();
        for (idx, arg) in positional.iter().enumerate() {
            body = body.replace(&format!("${}", idx + 1), arg);
        }
        if !args.is_empty() && !cmd.body.contains("$ARGUMENTS") {
            body.push_str(&format!("\n\nArguments: {args}"));
        }
        Some(body)
    }
}

fn parse_custom_command(raw: &str, path: PathBuf, fallback: &str) -> Option<CustomCommand> {
    let (meta, body) = parse_frontmatter_map(raw);
    let name = meta
        .get("name")
        .cloned()
        .filter(|n| is_valid_command_name(n))
        .unwrap_or_else(|| fallback.to_string());
    if !is_valid_command_name(&name) || body.trim().is_empty() {
        return None;
    }
    let description = meta
        .get("description")
        .cloned()
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| {
            body.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("Custom command")
                .trim_start_matches('#')
                .trim()
                .chars()
                .take(120)
                .collect()
        });
    let argument_hint = meta.get("argument-hint").cloned();
    let allowed_tools = meta
        .get("allowed-tools")
        .or_else(|| meta.get("allowed_tools"))
        .map(|s| split_tool_list(s))
        .unwrap_or_default();
    Some(CustomCommand {
        name,
        description,
        argument_hint,
        allowed_tools,
        body: body.trim().to_string(),
        path,
    })
}

fn is_valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_arguments_and_positional_placeholders() {
        let catalog = CommandCatalog {
            commands: BTreeMap::from([(
                "review".into(),
                CustomCommand {
                    name: "review".into(),
                    description: "Review".into(),
                    argument_hint: None,
                    allowed_tools: vec![],
                    body: "Review $1 with focus on $ARGUMENTS".into(),
                    path: PathBuf::new(),
                },
            )]),
        };
        assert_eq!(
            catalog.expand("review", "src/main.rs security").as_deref(),
            Some("Review src/main.rs with focus on src/main.rs security")
        );
    }
}
