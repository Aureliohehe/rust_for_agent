use std::collections::{BTreeMap, BTreeSet};

use async_openai::types::chat::ChatCompletionTools;
use schemars::JsonSchema;
use serde::Deserialize;

use super::tool::{Tool, ToolPermission, TypedTool};

#[derive(Debug, Clone)]
pub struct DeferredTool {
    pub name: String,
    pub description: String,
    pub definition: ChatCompletionTools,
}

#[derive(Debug, Default)]
pub struct ToolSearchState {
    pub enabled: bool,
    pub deferred: BTreeMap<String, DeferredTool>,
    pub activated: BTreeSet<String>,
}

impl ToolSearchState {
    pub fn filter_definitions(&self, all: Vec<ChatCompletionTools>) -> Vec<ChatCompletionTools> {
        if !self.enabled {
            return all;
        }
        all.into_iter()
            .filter(|def| {
                let ChatCompletionTools::Function(f) = def else {
                    return true;
                };
                !self.deferred.contains_key(&f.function.name)
                    || self.activated.contains(&f.function.name)
            })
            .collect()
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ToolSearchParams {
    #[schemars(
        description = "Keywords to search deferred tools by name/description, or 'select:name1,name2' to load exact tools by name"
    )]
    pub query: String,
    #[schemars(description = "Maximum number of tools to activate (default: 5)")]
    pub max_results: Option<usize>,
}

pub fn tool_search_tool() -> impl Tool {
    TypedTool::new(
        "ToolSearch",
        "Search and activate deferred tools (such as MCP tools) that are not yet in the active tool list. Use 'select:exact_tool_name' or keywords describing the capability you need.",
        ToolPermission::ReadOnly,
        |params: ToolSearchParams, ctx| async move {
            let mut state = ctx
                .tool_search
                .lock()
                .map_err(|_| anyhow::anyhow!("Tool search state lock poisoned"))?;
            if !state.enabled {
                return Ok(
                    "ToolSearch is inactive: all registered tools are already loaded.".to_string(),
                );
            }
            let max_results = params.max_results.unwrap_or(5).clamp(1, 20);
            let query = params.query.trim();
            let mut selected: Vec<String> = Vec::new();
            if let Some(names) = query.strip_prefix("select:") {
                for name in names.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if (state.deferred.contains_key(name) || state.activated.contains(name))
                        && !selected.iter().any(|s| s == name)
                    {
                        selected.push(name.to_string());
                    }
                }
            } else {
                let terms: Vec<String> = query
                    .to_ascii_lowercase()
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                let mut scored: Vec<(usize, &String)> = state
                    .deferred
                    .keys()
                    .filter_map(|name| {
                        let tool = &state.deferred[name];
                        let name_lc = name.to_ascii_lowercase();
                        let desc_lc = tool.description.to_ascii_lowercase();
                        let mut score = 0usize;
                        for term in &terms {
                            if name_lc == term.as_str() {
                                score += 10;
                            } else if name_lc.contains(term.as_str()) {
                                score += 5;
                            }
                            if desc_lc.contains(term.as_str()) {
                                score += 2;
                            }
                        }
                        if score > 0 { Some((score, name)) } else { None }
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
                for (_, name) in scored.into_iter().take(max_results) {
                    selected.push(name.clone());
                }
            }

            if selected.is_empty() {
                let available: Vec<&str> = state
                    .deferred
                    .keys()
                    .filter(|k| !state.activated.contains(*k))
                    .map(String::as_str)
                    .take(30)
                    .collect();
                return Ok(format!(
                    "No deferred tools matched '{query}'. Still deferred: {}",
                    available.join(", ")
                ));
            }

            let mut out = String::from(
                "Activated the following tools (their schemas are now loaded and callable):\n",
            );
            for name in selected {
                state.activated.insert(name.clone());
                if let Some(tool) = state.deferred.get(&name)
                    && let ChatCompletionTools::Function(f) = &tool.definition
                {
                    let schema = f
                        .function
                        .parameters
                        .as_ref()
                        .map(|p| serde_json::to_string_pretty(p).unwrap_or_else(|_| p.to_string()))
                        .unwrap_or_else(|| "{\"type\":\"object\"}".to_string());
                    out.push_str(&format!(
                        "\n### {}\n{}\nInput schema:\n```json\n{schema}\n```\n",
                        tool.name, tool.description
                    ));
                }
            }
            Ok(out)
        },
    )
}
