use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::tool::{Tool, ToolContext, ToolPermission, TypedTool};

const MAX_RESULTS: usize = 200;
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    "dist",
    "build",
    ".idea",
    ".vscode",
];

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GlobParams {
    #[schemars(description = "Glob pattern to match files, e.g. '**/*.rs', 'src/*.toml'")]
    pub pattern: String,
    #[schemars(description = "Directory to search in (defaults to the working directory)")]
    pub path: Option<String>,
}

pub fn glob_tool() -> impl Tool {
    TypedTool::new(
        "Glob",
        "Find files matching a glob pattern (supports *, **, ?). Skips build artifacts and VCS directories. Returns up to 200 paths.",
        ToolPermission::ReadOnly,
        |params: GlobParams, ctx: ToolContext| async move {
            let base = match &params.path {
                Some(p) => ctx.resolve_path(p)?,
                None => ctx.working_dir.clone(),
            };
            if !base.is_dir() {
                anyhow::bail!("'{}' is not a directory", base.display());
            }
            let root = ctx.working_dir.clone();
            let pattern = params.pattern.clone();
            let (matches, truncated) = tokio::task::spawn_blocking(move || {
                let mut out = Vec::new();
                let truncated = walk(&base, &base, &pattern, &mut out);
                out.sort();
                (out, truncated)
            })
            .await?;

            if matches.is_empty() {
                return Ok(format!("No files matched pattern '{}'.", params.pattern));
            }
            let mut lines: Vec<String> = matches
                .iter()
                .map(|p| {
                    let rel = p.strip_prefix(&root).unwrap_or(p);
                    rel.to_string_lossy().replace('\\', "/")
                })
                .collect();
            if truncated {
                lines.push(format!("[Result limit of {MAX_RESULTS} reached]"));
            }
            Ok(lines.join("\n"))
        },
    )
}

fn walk(dir: &Path, base: &Path, pattern: &str, out: &mut Vec<PathBuf>) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if SKIPPED_DIRS.contains(&name.as_ref()) {
                continue;
            }
            if walk(&path, base, pattern, out) {
                return true;
            }
        } else if file_type.is_file() {
            let Ok(rel) = path.strip_prefix(base) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if glob_match(pattern, &rel_str) {
                out.push(path);
                if out.len() >= MAX_RESULTS {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn collect_files(base: &Path, max_files: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_walk(base, &mut out, max_files);
    out
}

fn collect_walk(dir: &Path, out: &mut Vec<PathBuf>, max_files: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if SKIPPED_DIRS.contains(&name.as_ref()) || name.starts_with('.') {
                continue;
            }
            if collect_walk(&path, out, max_files) {
                return true;
            }
        } else if file_type.is_file() {
            if name.starts_with('.') {
                continue;
            }
            out.push(path);
            if out.len() >= max_files {
                return true;
            }
        }
    }
    false
}

pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    match_segments(&pat, &txt)
}

fn match_segments(pat: &[char], txt: &[char]) -> bool {
    if pat.is_empty() {
        return txt.is_empty();
    }
    if pat[0] == '*' && pat.get(1) == Some(&'*') {
        let rest = &pat[2..];
        let rest = if rest.first() == Some(&'/') {
            &rest[1..]
        } else {
            rest
        };
        if match_segments(rest, txt) {
            return true;
        }
        for (i, &c) in txt.iter().enumerate() {
            if c == '/' && match_segments(rest, &txt[i + 1..]) {
                return true;
            }
        }
        return false;
    }

    let pat_end = pat.iter().position(|&c| c == '/').unwrap_or(pat.len());
    let txt_end = txt.iter().position(|&c| c == '/').unwrap_or(txt.len());
    let pat_seg = &pat[..pat_end];
    let txt_seg = &txt[..txt_end];
    if !match_segment(pat_seg, txt_seg) {
        return false;
    }
    match (pat.get(pat_end), txt.get(txt_end)) {
        (None, None) => true,
        (Some(_), Some(_)) => match_segments(&pat[pat_end + 1..], &txt[txt_end + 1..]),
        _ => false,
    }
}

fn match_segment(pat: &[char], txt: &[char]) -> bool {
    if pat.is_empty() {
        return txt.is_empty();
    }
    match pat[0] {
        '*' => match_segment(&pat[1..], txt) || (!txt.is_empty() && match_segment(pat, &txt[1..])),
        '?' => !txt.is_empty() && match_segment(&pat[1..], &txt[1..]),
        '[' => {
            if txt.is_empty() {
                return false;
            }
            let Some(close) = pat.iter().position(|&c| c == ']') else {
                return pat[0] == txt[0] && match_segment(&pat[1..], &txt[1..]);
            };
            let class = &pat[1..close];
            let (negated, class) = if class.first() == Some(&'!') || class.first() == Some(&'^') {
                (true, &class[1..])
            } else {
                (false, class)
            };
            let mut hit = false;
            let mut i = 0;
            while i < class.len() {
                if i + 2 < class.len() && class[i + 1] == '-' {
                    if class[i] <= txt[0] && txt[0] <= class[i + 2] {
                        hit = true;
                    }
                    i += 3;
                } else {
                    if class[i] == txt[0] {
                        hit = true;
                    }
                    i += 1;
                }
            }
            (hit != negated) && match_segment(&pat[close + 1..], &txt[1..])
        }
        c => !txt.is_empty() && c == txt[0] && match_segment(&pat[1..], &txt[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    #[test]
    fn matches_glob_patterns() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "src/agent/mod.rs"));
        assert!(glob_match("**/*.rs", "main.rs"));
        assert!(glob_match("src/**/*.rs", "src/main.rs"));
        assert!(!glob_match("src/**/tool?.rs", "src/tools/tool.rs"));
        assert!(glob_match("src/**/tool.rs", "src/tools/tool.rs"));
        assert!(glob_match("Cargo.t?ml", "Cargo.toml"));
        assert!(glob_match("[Cc]argo.toml", "Cargo.toml"));
        assert!(!glob_match("[!C]argo.toml", "Cargo.toml"));
    }
}
