use std::path::{Path, PathBuf};

use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    builtin::glob::{collect_files, glob_match},
    tool::{Tool, ToolContext, ToolPermission, TypedTool},
};

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILES_SCANNED: usize = 5_000;
const MAX_LINE_PREVIEW: usize = 500;
const DEFAULT_MAX_RESULTS: usize = 100;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GrepParams {
    #[schemars(
        description = "Regular expression pattern to search for in file contents (e.g. 'fn\\s+main' or 'TODO|FIXME')"
    )]
    pub pattern: String,
    #[schemars(description = "File or directory to search in (defaults to the working directory)")]
    pub path: Option<String>,
    #[schemars(description = "Glob filter for files to search, e.g. '*.rs' or 'src/**'")]
    pub include: Option<String>,
    #[schemars(description = "Case-insensitive matching (default: false)")]
    pub ignore_case: Option<bool>,
    #[schemars(description = "Number of context lines to show before and after each match (0-5)")]
    pub context_lines: Option<usize>,
    #[schemars(description = "Maximum number of matching lines to return (default: 100)")]
    pub max_results: Option<usize>,
}

pub fn grep_tool() -> impl Tool {
    TypedTool::new(
        "Grep",
        "Search file contents with a regular expression (ripgrep-style output: path:line:text). Skips hidden files, build directories, binary files, and files larger than 2MB.",
        ToolPermission::ReadOnly,
        |params: GrepParams, ctx: ToolContext| async move {
            if params.pattern.is_empty() {
                anyhow::bail!("pattern must not be empty");
            }
            let ignore_case = params.ignore_case.unwrap_or(false);
            let regex = RegexBuilder::new(&params.pattern)
                .case_insensitive(ignore_case)
                .build()
                .map_err(|err| {
                    anyhow::anyhow!("Invalid regex pattern '{}': {err}", params.pattern)
                })?;
            let target = match &params.path {
                Some(p) => ctx.resolve_path(p)?,
                None => ctx.working_dir.clone(),
            };
            if !target.exists() {
                anyhow::bail!("'{}' does not exist", target.display());
            }
            let root = ctx.working_dir.clone();
            let max_results = params
                .max_results
                .unwrap_or(DEFAULT_MAX_RESULTS)
                .clamp(1, 500);
            let context = params.context_lines.unwrap_or(0).min(5);
            let include = params.include.clone();

            let (output, truncated) = tokio::task::spawn_blocking(move || {
                search_files(
                    &root,
                    &target,
                    &regex,
                    include.as_deref(),
                    context,
                    max_results,
                )
            })
            .await?;

            if output.is_empty() {
                return Ok(format!("No matches found for '{}'.", params.pattern));
            }
            let mut result = output.join("\n");
            if truncated {
                result.push_str(&format!(
                    "\n[Result limit of {max_results} matches reached]"
                ));
            }
            Ok(result)
        },
    )
}

fn search_files(
    root: &Path,
    target: &Path,
    regex: &Regex,
    include: Option<&str>,
    context: usize,
    max_results: usize,
) -> (Vec<String>, bool) {
    let files = if target.is_file() {
        vec![target.to_path_buf()]
    } else {
        collect_files(target, MAX_FILES_SCANNED)
    };

    let mut out = Vec::new();
    let mut hits = 0usize;
    for file in files {
        if let Some(glob) = include {
            let rel = file.strip_prefix(root).unwrap_or(&file);
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if !glob_match(glob, &rel_str)
                && !file
                    .file_name()
                    .map(|n| glob_match(glob, &n.to_string_lossy()))
                    .unwrap_or(false)
            {
                continue;
            }
        }
        if search_one_file(
            root,
            &file,
            regex,
            context,
            max_results,
            &mut hits,
            &mut out,
        ) {
            return (out, true);
        }
    }
    (out, false)
}

#[allow(clippy::too_many_arguments)]
fn search_one_file(
    root: &Path,
    file: &Path,
    regex: &Regex,
    context: usize,
    max_results: usize,
    hits: &mut usize,
    out: &mut Vec<String>,
) -> bool {
    let Some(metadata) = std::fs::metadata(file).ok() else {
        return false;
    };
    if metadata.len() > MAX_FILE_BYTES {
        return false;
    }
    let Some(bytes) = std::fs::read(file).ok() else {
        return false;
    };
    if bytes.contains(&0) {
        return false;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return false;
    };
    let lines: Vec<&str> = text.lines().collect();
    let rel: PathBuf = file.strip_prefix(root).unwrap_or(file).to_path_buf();
    let rel_str = rel.to_string_lossy().replace('\\', "/");

    let mut matched = vec![false; lines.len()];
    let mut file_hits = 0;
    for (idx, line) in lines.iter().enumerate() {
        if regex.is_match(line) {
            matched[idx] = true;
            file_hits += 1;
        }
    }
    if file_hits == 0 {
        return false;
    }

    let mut show = matched.clone();
    if context > 0 {
        for (idx, &is_match) in matched.iter().enumerate() {
            if is_match {
                let start = idx.saturating_sub(context);
                let end = (idx + context + 1).min(lines.len());
                show[start..end].fill(true);
            }
        }
    }

    let mut prev_shown: Option<usize> = None;
    for (idx, &is_shown) in show.iter().enumerate() {
        if !is_shown {
            continue;
        }
        if let Some(prev) = prev_shown
            && idx > prev + 1
        {
            out.push("--".to_string());
        }
        prev_shown = Some(idx);
        let sep = if matched[idx] { ":" } else { "-" };
        let preview: String = lines[idx].chars().take(MAX_LINE_PREVIEW).collect();
        out.push(format!("{rel_str}{sep}{}{sep}{preview}", idx + 1));
        if matched[idx] {
            *hits += 1;
            if *hits >= max_results {
                return true;
            }
        }
    }
    false
}
