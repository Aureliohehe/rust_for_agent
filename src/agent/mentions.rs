use std::path::{Path, PathBuf};

use crate::tools::ToolContext;

use super::memory::is_sensitive_path;

const MAX_ATTACHMENT_BYTES: usize = 100 * 1024;
const MAX_ATTACHMENT_LINES: usize = 2000;
const MAX_DIR_ENTRIES: usize = 100;

#[derive(Debug, Clone, Default)]
pub struct MentionExpansion {
    pub text: String,
    pub attached: Vec<PathBuf>,
}

pub fn expand_mentions(prompt: &str, ctx: &ToolContext) -> MentionExpansion {
    let mut expansion = MentionExpansion {
        text: prompt.to_string(),
        attached: Vec::new(),
    };
    let mut attachments = String::new();

    for candidate in extract_mentions(prompt) {
        let Ok(path) = ctx.resolve_path(&candidate) else {
            continue;
        };
        if is_sensitive_path(&path) || !path.exists() {
            continue;
        }
        let rel = path
            .strip_prefix(&ctx.working_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");

        if path.is_dir() {
            if let Some(listing) = render_directory(&path, &rel) {
                attachments.push_str(&format!(
                    "\n\n<file-attachment path=\"{rel}/\" type=\"directory\">\n{listing}\n</file-attachment>"
                ));
                expansion.attached.push(path);
            }
        } else if path.is_file()
            && let Some((content, metadata)) = read_file_capped(&path)
        {
            ctx.record_file_state(&path, &metadata);
            attachments.push_str(&format!(
                "\n\n<file-attachment path=\"{rel}\">\n{content}\n</file-attachment>"
            ));
            expansion.attached.push(path);
        }
    }

    if !attachments.is_empty() {
        expansion.text.push_str(&attachments);
    }
    expansion
}

fn extract_mentions(prompt: &str) -> Vec<String> {
    let chars: Vec<char> = prompt.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '@' {
            i += 1;
            continue;
        }
        let boundary_ok = i == 0
            || chars[i - 1].is_whitespace()
            || matches!(chars[i - 1], '(' | '[' | '=' | '"' | '\'');
        if !boundary_ok {
            i += 1;
            continue;
        }
        if chars.get(i + 1) == Some(&'"') {
            let start = i + 2;
            let mut end = start;
            while end < chars.len() && chars[end] != '"' {
                end += 1;
            }
            if end > start && end < chars.len() {
                out.push(chars[start..end].iter().collect());
                i = end + 1;
                continue;
            }
        }
        let start = i + 1;
        let mut end = start;
        while end < chars.len()
            && !chars[end].is_whitespace()
            && !matches!(chars[end], '"' | '\'' | '<' | '>' | '`')
        {
            end += 1;
        }
        let raw: String = chars[start..end].iter().collect();
        let cleaned = raw.trim_end_matches([',', '.', ';', ':', '!', '?', ')', ']', '}']);
        if !cleaned.is_empty() {
            out.push(cleaned.to_string());
        }
        i = end.max(i + 1);
    }
    out
}

fn read_file_capped(path: &Path) -> Option<(String, std::fs::Metadata)> {
    let metadata = std::fs::metadata(path).ok()?;
    let bytes = std::fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let mut out = String::new();
    let mut total = 0usize;
    for (idx, line) in text.lines().enumerate() {
        if idx >= MAX_ATTACHMENT_LINES || total >= MAX_ATTACHMENT_BYTES {
            out.push_str(&format!(
                "\n[Attachment truncated: showing {idx} of {} lines]",
                text.lines().count()
            ));
            break;
        }
        out.push_str(&format!("{:>6}\t{line}\n", idx + 1));
        total += line.len();
    }
    if out.is_empty() {
        out.push_str("(empty file)");
    }
    Some((out, metadata))
}

fn render_directory(path: &Path, rel: &str) -> Option<String> {
    let entries = std::fs::read_dir(path).ok()?;
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || is_sensitive_path(&e.path()) {
                return None;
            }
            let suffix = if e.file_type().ok()?.is_dir() {
                "/"
            } else {
                ""
            };
            Some(format!("{rel}/{name}{suffix}"))
        })
        .collect();
    names.sort();
    let truncated = names.len() > MAX_DIR_ENTRIES;
    names.truncate(MAX_DIR_ENTRIES);
    if truncated {
        names.push(format!("[... more than {MAX_DIR_ENTRIES} entries]"));
    }
    Some(names.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::PermissionMode;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn expands_existing_files_and_skips_emails_and_secrets() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ai_mention_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join(".env"), "KEY=secret").unwrap();
        let ctx = ToolContext::new(&dir, PermissionMode::Auto);

        let prompt = "Check @main.rs, mail me@example.com, @.env and @\"main.rs\".";
        let expanded = expand_mentions(prompt, &ctx);
        assert_eq!(expanded.attached.len(), 2);
        assert!(expanded.text.contains("fn main() {}"));
        assert!(expanded.text.contains("me@example.com"));
        assert!(!expanded.text.contains("KEY=secret"));
        assert!(
            ctx.file_states
                .lock()
                .unwrap()
                .contains_key(&ctx.resolve_path("main.rs").unwrap())
        );

        std::fs::remove_dir_all(dir).ok();
    }
}
