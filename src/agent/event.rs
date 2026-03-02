use async_openai::types::chat::{ChatCompletionRequestMessage, CompletionUsage, FinishReason};
use serde_json::Value;

use crate::tools::tool::ToolOutput;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

impl TokenUsage {
    pub fn add(&mut self, usage: &CompletionUsage) {
        self.prompt_tokens += u64::from(usage.prompt_tokens);
        self.completion_tokens += u64::from(usage.completion_tokens);
        self.total_tokens += u64::from(usage.total_tokens);
    }
}

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TurnStart {
        turn: usize,
    },
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    ToolResult {
        id: String,
        name: String,
        output: ToolOutput,
    },
    Compacted {
        before_tokens: usize,
        after_tokens: usize,
    },
    MentionsAttached {
        files: Vec<String>,
    },
    TurnEnd {
        turn: usize,
        finish_reason: Option<FinishReason>,
        usage: Option<CompletionUsage>,
    },
    Done {
        final_text: String,
        total_turns: usize,
        total_usage: TokenUsage,
    },
}

#[derive(Debug, Clone)]
pub struct AgentRunResult {
    pub final_text: String,
    pub turns: usize,
    pub usage: TokenUsage,
    pub messages: Vec<ChatCompletionRequestMessage>,
}
