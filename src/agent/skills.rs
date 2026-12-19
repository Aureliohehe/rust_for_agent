use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use super::memory::{home_dir, is_sensitive_path, project_root};

const MAX_SKILL_BODY_CHARS: usize = 30_000;
const MAX_DESCRIPTION_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillScope {
    User,
    Project,
}

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub allowed_tools: Vec<String>,
    pub path: PathBuf,
    pub base_dir: PathBuf,
    pub scope: SkillScope,
}

#[derive(Debug, Clone, Default)]
pub struct SkillCatalog {
    pub skills: BTreeMap<String, Skill>,
}

impl SkillCatalog {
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
            for sub in [".claude/skills", ".agents/skills", ".agentloom/skills"] {
                let dir = home.join(sub);
                catalog.scan_dir(&dir, home, SkillScope::User);
            }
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
            for sub in [".claude/skills", ".agents/skills", ".agentloom/skills"] {
                let skills_dir = dir.join(sub);
                catalog.scan_dir(&skills_dir, &root, SkillScope::Project);
            }
        }
        catalog
    }

    fn scan_dir(&mut self, skills_dir: &Path, allowed_root: &Path, scope: SkillScope) {
        let Ok(entries) = std::fs::read_dir(skills_dir) else {
            return;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let file = if path.is_dir() {
                path.join("SKILL.md")
            } else if path.extension().and_then(|s| s.to_str()) == Some("md") {
                path.clone()
            } else {
                continue;
            };
            if !file.is_file() || is_sensitive_path(&file) {
                continue;
            }
            let Ok(canonical) = file.canonicalize() else {
                continue;
            };
            if !canonical.starts_with(allowed_root) {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&canonical) else {
                continue;
            };
            let fallback_name = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(skill) = parse_skill(&raw, canonical, scope, &fallback_name) {
                self.skills.insert(skill.name.clone(), skill);
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.get(name)
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn render_prompt_section(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "\n\n<available-skills>\nThe following skills provide specialized instructions. When the user's request matches a skill description, call the Skill tool with its name to load the full instructions BEFORE starting the task.\n",
        );
        for skill in self.skills.values() {
            out.push_str(&format!("- {}: {}\n", skill.name, skill.description));
        }
        out.push_str("</available-skills>");
        out
    }

    pub fn render_tool_body(&self, name: &str, args: Option<&str>) -> anyhow::Result<String> {
        let skill = self
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("Unknown skill '{name}'"))?;
        let raw = std::fs::read_to_string(&skill.path)
            .map_err(|e| anyhow::anyhow!("Cannot read skill '{}': {e}", skill.path.display()))?;
        let (_, body) = split_frontmatter(&raw);
        let body = cap_chars(body.trim(), MAX_SKILL_BODY_CHARS);
        let base = skill.base_dir.to_string_lossy().replace('\\', "/");
        let mut out = format!(
            "<skill name=\"{}\" base_dir=\"{base}\">\n{body}\n</skill>\n\nSkill directory: {base}\nUse the Read tool to inspect any scripts, templates, or reference files mentioned above relative to this directory.",
            skill.name
        );
        if !skill.allowed_tools.is_empty() {
            out.push_str(&format!(
                "\nSuggested tools for this skill: {}",
                skill.allowed_tools.join(", ")
            ));
        }
        if let Some(args) = args.filter(|s| !s.trim().is_empty()) {
            out.push_str(&format!("\nUser arguments for this skill: {}", args.trim()));
        }
        Ok(out)
    }
}

fn parse_skill(
    raw: &str,
    canonical: PathBuf,
    scope: SkillScope,
    fallback_name: &str,
) -> Option<Skill> {
    let (meta, body) = split_frontmatter(raw);
    let name = meta.name.filter(|n| is_valid_skill_name(n)).or_else(|| {
        if is_valid_skill_name(fallback_name) {
            Some(fallback_name.to_string())
        } else {
            None
        }
    })?;
    let description = meta
        .description
        .filter(|d| !d.trim().is_empty())
        .unwrap_or_else(|| first_line_description(body));
    let base_dir = canonical.parent()?.to_path_buf();
    Some(Skill {
        name,
        description: cap_chars(&description, MAX_DESCRIPTION_CHARS),
        allowed_tools: meta.allowed_tools,
        path: canonical,
        base_dir,
        scope,
    })
}

#[derive(Debug, Default)]
struct SkillMeta {
    name: Option<String>,
    description: Option<String>,
    allowed_tools: Vec<String>,
}

pub(crate) fn parse_frontmatter_map(raw: &str) -> (BTreeMap<String, String>, &str) {
    let trimmed = raw.trim_start_matches('\u{feff}');
    let Some(rest) = trimmed
        .strip_prefix("---\n")
        .or_else(|| trimmed.strip_prefix("---\r\n"))
    else {
        return (BTreeMap::new(), raw);
    };
    let mut map = BTreeMap::new();
    let mut offset = 0;
    let mut lines = rest.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let clean = line.trim_end_matches(['\r', '\n']);
        if clean.trim() == "---" {
            let body = &rest[offset + line.len()..];
            return (map, body);
        }
        offset += line.len();
        let Some((key, value)) = clean.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        let parsed = if matches!(value, ">" | "|" | ">-" | "|-") {
            let mut parts = Vec::new();
            while let Some(next) = lines.peek() {
                let next_clean = next.trim_end_matches(['\r', '\n']);
                if next_clean.trim() == "---"
                    || (!next_clean.starts_with(' ')
                        && !next_clean.starts_with('\t')
                        && !next_clean.trim().is_empty())
                {
                    break;
                }
                parts.push(next_clean.trim().to_string());
                offset += next.len();
                lines.next();
            }
            let sep = if value.starts_with('|') { "\n" } else { " " };
            parts.join(sep)
        } else {
            unquote(value)
        };
        map.insert(key, parsed);
    }
    (BTreeMap::new(), raw)
}

pub(crate) fn split_tool_list(raw: &str) -> Vec<String> {
    raw.split([',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn split_frontmatter(raw: &str) -> (SkillMeta, &str) {
    let (map, body) = parse_frontmatter_map(raw);
    if map.is_empty() {
        return (SkillMeta::default(), raw);
    }
    let meta = SkillMeta {
        name: map.get("name").cloned(),
        description: map.get("description").cloned(),
        allowed_tools: map
            .get("allowed-tools")
            .or_else(|| map.get("allowed_tools"))
            .map(|s| split_tool_list(s))
            .unwrap_or_default(),
    };
    (meta, body)
}

fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn first_line_description(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .or_else(|| body.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("No description provided")
        .trim_start_matches('#')
        .trim()
        .to_string()
}

fn cap_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let head: String = text.chars().take(max_chars).collect();
    format!("{head}\n...[skill content truncated]...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn discovers_skills_parses_frontmatter_and_project_overrides_user() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("ai_skills_{}_{nanos}", std::process::id()));
        let home = base.join("home");
        let proj = base.join("proj");
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        std::fs::create_dir_all(home.join(".claude/skills/pdf")).unwrap();
        std::fs::create_dir_all(proj.join(".claude/skills/pdf")).unwrap();
        std::fs::create_dir_all(proj.join(".claude/skills/review")).unwrap();

        std::fs::write(
            home.join(".claude/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: User PDF skill\n---\nUser body",
        )
        .unwrap();
        std::fs::write(
            proj.join(".claude/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: >\n  Project PDF skill\n  with two lines\nallowed-tools: Read, Bash\n---\nProject body",
        )
        .unwrap();
        std::fs::write(
            proj.join(".claude/skills/review/SKILL.md"),
            "# Review helper\nCheck diffs carefully.",
        )
        .unwrap();

        let catalog = SkillCatalog::discover_with_home(&proj, Some(&home));
        assert_eq!(catalog.len(), 2);
        let pdf = catalog.get("pdf").unwrap();
        assert_eq!(pdf.description, "Project PDF skill with two lines");
        assert_eq!(pdf.scope, SkillScope::Project);
        assert_eq!(pdf.allowed_tools, vec!["Read", "Bash"]);
        let body = catalog.render_tool_body("pdf", Some("a.pdf")).unwrap();
        assert!(body.contains("Project body"));
        assert!(body.contains("a.pdf"));

        let review = catalog.get("review").unwrap();
        assert_eq!(review.description, "Check diffs carefully.");
        assert_eq!(first_line_description("# Title only\n"), "Title only");
        let prompt = catalog.render_prompt_section();
        assert!(prompt.contains("- pdf: Project PDF skill with two lines"));

        std::fs::remove_dir_all(base).ok();
    }
}
