use std::collections::BTreeMap;

use async_openai::types::chat::{
    ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls, CompletionUsage,
    CreateChatCompletionStreamResponse, FinishReason, FunctionCall,
};

#[derive(Debug, Default)]
struct ToolCallParts {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug)]
pub struct AccumulatedTurn {
    pub content: String,
    pub tool_calls: Vec<ChatCompletionMessageToolCalls>,
    pub finish_reason: Option<FinishReason>,
    pub usage: Option<CompletionUsage>,
}

#[derive(Debug, Default)]
pub struct StreamAccumulator {
    content: String,
    tool_calls: BTreeMap<u32, ToolCallParts>,
    finish_reason: Option<FinishReason>,
    usage: Option<CompletionUsage>,
}

impl StreamAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn content_so_far(&self) -> &str {
        &self.content
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty() && self.tool_calls.is_empty()
    }

    pub fn push_chunk(&mut self, chunk: CreateChatCompletionStreamResponse) -> Vec<String> {
        if let Some(usage) = chunk.usage {
            self.usage = Some(usage);
        }
        let mut deltas = Vec::new();
        for choice in chunk.choices {
            if let Some(text) = choice.delta.content
                && !text.is_empty()
            {
                self.content.push_str(&text);
                deltas.push(text);
            }
            if let Some(calls) = choice.delta.tool_calls {
                for call in calls {
                    let entry = self.tool_calls.entry(call.index).or_default();
                    if let Some(id) = call.id
                        && (entry.id.is_empty() || entry.id != id)
                    {
                        entry.id = id;
                    }
                    if let Some(func) = call.function {
                        if let Some(name) = func.name
                            && (entry.name.is_empty() || entry.name != name)
                        {
                            entry.name.push_str(&name);
                        }
                        if let Some(args) = func.arguments {
                            entry.arguments.push_str(&args);
                        }
                    }
                }
            }
            if choice.finish_reason.is_some() {
                self.finish_reason = choice.finish_reason;
            }
        }
        deltas
    }

    pub fn finish(self) -> AccumulatedTurn {
        let tool_calls = self
            .tool_calls
            .into_iter()
            .map(|(index, parts)| {
                let id = if parts.id.is_empty() {
                    format!("call_{index}")
                } else {
                    parts.id
                };
                ChatCompletionMessageToolCalls::Function(ChatCompletionMessageToolCall {
                    id,
                    function: FunctionCall {
                        name: parts.name,
                        arguments: parts.arguments,
                    },
                })
            })
            .collect();
        AccumulatedTurn {
            content: self.content,
            tool_calls,
            finish_reason: self.finish_reason,
            usage: self.usage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::chat::{
        ChatChoiceStream, ChatCompletionMessageToolCallChunk, ChatCompletionStreamResponseDelta,
        FunctionCallStream,
    };

    #[allow(deprecated)]
    fn chunk(
        content: Option<&str>,
        tool_calls: Option<Vec<ChatCompletionMessageToolCallChunk>>,
        finish: Option<FinishReason>,
    ) -> CreateChatCompletionStreamResponse {
        CreateChatCompletionStreamResponse {
            id: "test".into(),
            choices: vec![ChatChoiceStream {
                index: 0,
                delta: ChatCompletionStreamResponseDelta {
                    content: content.map(str::to_string),
                    function_call: None,
                    tool_calls,
                    role: None,
                    refusal: None,
                },
                finish_reason: finish,
                logprobs: None,
            }],
            created: 0,
            model: "mock".into(),
            service_tier: None,
            system_fingerprint: None,
            object: "chat.completion.chunk".into(),
            usage: None,
        }
    }

    #[test]
    fn accumulates_split_tool_call_arguments() {
        let mut acc = StreamAccumulator::new();
        let d1 = acc.push_chunk(chunk(Some("Hello "), None, None));
        let d2 = acc.push_chunk(chunk(Some("world"), None, None));
        acc.push_chunk(chunk(
            None,
            Some(vec![ChatCompletionMessageToolCallChunk {
                index: 0,
                id: Some("call_abc".into()),
                r#type: Some(async_openai::types::chat::FunctionType::Function),
                function: Some(FunctionCallStream {
                    name: Some("Read".into()),
                    arguments: Some("{\"file_".into()),
                }),
            }]),
            None,
        ));
        acc.push_chunk(chunk(
            None,
            Some(vec![ChatCompletionMessageToolCallChunk {
                index: 0,
                id: None,
                r#type: None,
                function: Some(FunctionCallStream {
                    name: None,
                    arguments: Some("path\":\"a.rs\"}".into()),
                }),
            }]),
            Some(FinishReason::ToolCalls),
        ));

        assert_eq!(d1, vec!["Hello ".to_string()]);
        assert_eq!(d2, vec!["world".to_string()]);
        let turn = acc.finish();
        assert_eq!(turn.content, "Hello world");
        assert_eq!(turn.finish_reason, Some(FinishReason::ToolCalls));
        let ChatCompletionMessageToolCalls::Function(fc) = &turn.tool_calls[0] else {
            panic!("expected function call");
        };
        assert_eq!(fc.id, "call_abc");
        assert_eq!(fc.function.name, "Read");
        assert_eq!(fc.function.arguments, "{\"file_path\":\"a.rs\"}");
    }
}
