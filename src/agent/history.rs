use async_openai::types::chat::{
    ChatCompletionMessageToolCalls, ChatCompletionRequestAssistantMessageArgs,
    ChatCompletionRequestMessage, ChatCompletionRequestSystemMessageArgs,
    ChatCompletionRequestToolMessageArgs, ChatCompletionRequestUserMessageArgs,
};

pub const SUMMARY_PREFIX: &str = "<conversation-summary>\n";
pub const SUMMARY_SUFFIX: &str = "\n</conversation-summary>";
pub const MAX_SINGLE_TOOL_OUTPUT_CHARS: usize = 50_000;

pub fn cap_tool_output(content: &str, max_chars: usize) -> String {
    let total = content.chars().count();
    if total <= max_chars {
        return content.to_string();
    }
    let half = max_chars / 2;
    let head: String = content.chars().take(half).collect();
    let tail: String = content
        .chars()
        .rev()
        .take(max_chars - half)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{head}\n...[tool output truncated: {total} chars total]...\n{tail}")
}

#[derive(Debug, Clone, Copy)]
struct UsageCalibration {
    real_prompt_tokens: usize,
    message_count: usize,
}

#[derive(Debug, Clone)]
pub struct ConversationHistory {
    messages: Vec<ChatCompletionRequestMessage>,
    calibration: Option<UsageCalibration>,
}

impl ConversationHistory {
    pub fn new(system_prompt: &str) -> anyhow::Result<Self> {
        let system = ChatCompletionRequestSystemMessageArgs::default()
            .content(system_prompt)
            .build()?
            .into();
        Ok(Self {
            messages: vec![system],
            calibration: None,
        })
    }

    pub fn from_messages(messages: Vec<ChatCompletionRequestMessage>) -> anyhow::Result<Self> {
        if messages.is_empty() {
            anyhow::bail!("Conversation history must contain at least one message");
        }
        Ok(Self {
            messages,
            calibration: None,
        })
    }

    pub fn observe_prompt_tokens(&mut self, real_prompt_tokens: usize) {
        self.calibration = Some(UsageCalibration {
            real_prompt_tokens,
            message_count: self.messages.len(),
        });
    }

    pub fn last_real_prompt_tokens(&self) -> Option<usize> {
        self.calibration.map(|c| c.real_prompt_tokens)
    }

    pub fn push_raw(&mut self, message: ChatCompletionRequestMessage) {
        self.messages.push(message);
    }

    pub fn messages(&self) -> &[ChatCompletionRequestMessage] {
        &self.messages
    }

    pub fn set_system_prompt(&mut self, system_prompt: &str) -> anyhow::Result<()> {
        let system = ChatCompletionRequestSystemMessageArgs::default()
            .content(system_prompt)
            .build()?;
        if let Some(first) = self.messages.first_mut() {
            *first = system.into();
        } else {
            self.messages.push(system.into());
        }
        Ok(())
    }

    pub fn into_messages(self) -> Vec<ChatCompletionRequestMessage> {
        self.messages
    }

    pub fn truncate(&mut self, len: usize) {
        if len < self.messages.len() {
            self.messages.truncate(len.max(1));
            self.calibration = None;
        }
    }

    pub fn push_user(&mut self, prompt: &str) -> anyhow::Result<()> {
        let msg = ChatCompletionRequestUserMessageArgs::default()
            .content(prompt)
            .build()?;
        self.messages.push(msg.into());
        Ok(())
    }

    pub fn push_assistant(
        &mut self,
        content: &str,
        tool_calls: &[ChatCompletionMessageToolCalls],
    ) -> anyhow::Result<()> {
        let mut builder = ChatCompletionRequestAssistantMessageArgs::default();
        if !content.is_empty() {
            builder.content(content);
        }
        if !tool_calls.is_empty() {
            builder.tool_calls(tool_calls.to_vec());
        }
        self.messages.push(builder.build()?.into());
        Ok(())
    }

    pub fn push_tool_result(&mut self, tool_call_id: &str, content: &str) -> anyhow::Result<()> {
        let capped = cap_tool_output(content, MAX_SINGLE_TOOL_OUTPUT_CHARS);
        let msg = ChatCompletionRequestToolMessageArgs::default()
            .tool_call_id(tool_call_id)
            .content(capped)
            .build()?;
        self.messages.push(msg.into());
        Ok(())
    }

    pub fn prune_old_tool_outputs(&mut self, keep_recent: usize, min_chars: usize) -> usize {
        let protected = keep_recent.max(4);
        if self.messages.len() <= protected + 1 {
            return 0;
        }
        let cutoff = self.messages.len() - protected;
        let mut saved = 0;
        for msg in &mut self.messages[1..cutoff] {
            if let ChatCompletionRequestMessage::Tool(tool) = msg {
                let current = content_text(&tool.content);
                let len = current.chars().count();
                if len > min_chars {
                    saved += len;
                    tool.content = format!(
                        "[Earlier tool output pruned ({len} chars) to save context. Re-run the tool if you need its contents again.]"
                    )
                    .into();
                }
            }
        }
        saved
    }

    pub fn estimated_tokens(&self) -> usize {
        if let Some(cal) = self.calibration
            && self.messages.len() >= cal.message_count
        {
            let delta: usize = self.messages[cal.message_count..]
                .iter()
                .map(estimate_message_tokens)
                .sum();
            return cal.real_prompt_tokens + delta;
        }
        self.messages.iter().map(estimate_message_tokens).sum()
    }

    pub fn needs_compaction(&self, threshold: usize) -> bool {
        threshold > 0 && self.estimated_tokens() > threshold
    }

    pub fn compaction_split(
        &self,
        keep_recent: usize,
    ) -> Option<(
        Vec<ChatCompletionRequestMessage>,
        Vec<ChatCompletionRequestMessage>,
    )> {
        if self.messages.len() <= keep_recent + 2 {
            return None;
        }
        let mut split = self.messages.len() - keep_recent;
        while split < self.messages.len()
            && matches!(self.messages[split], ChatCompletionRequestMessage::Tool(_))
        {
            split += 1;
        }
        if split <= 1 || split >= self.messages.len() {
            return None;
        }
        let old = self.messages[1..split].to_vec();
        let recent = self.messages[split..].to_vec();
        Some((old, recent))
    }

    pub fn apply_compaction(
        &mut self,
        summary: &str,
        recent: Vec<ChatCompletionRequestMessage>,
    ) -> anyhow::Result<()> {
        let summary_msg = ChatCompletionRequestUserMessageArgs::default()
            .content(format!(
                "Here is a summary of the earlier conversation to preserve context:\n{SUMMARY_PREFIX}{summary}{SUMMARY_SUFFIX}"
            ))
            .build()?;
        let mut next = Vec::with_capacity(recent.len() + 2);
        next.push(self.messages[0].clone());
        next.push(summary_msg.into());
        next.extend(recent);
        self.messages = next;
        Ok(())
    }
}

pub fn render_transcript(messages: &[ChatCompletionRequestMessage]) -> String {
    let mut out = String::new();
    for msg in messages {
        match msg {
            ChatCompletionRequestMessage::User(user) => {
                out.push_str(&format!("User: {}\n", content_text(&user.content)));
            }
            ChatCompletionRequestMessage::Assistant(assistant) => {
                if let Some(content) = &assistant.content {
                    out.push_str(&format!("Assistant: {}\n", content_text(content)));
                }
                if let Some(calls) = &assistant.tool_calls {
                    for call in calls {
                        if let ChatCompletionMessageToolCalls::Function(fc) = call {
                            out.push_str(&format!(
                                "Assistant called tool {} with arguments: {}\n",
                                fc.function.name, fc.function.arguments
                            ));
                        }
                    }
                }
            }
            ChatCompletionRequestMessage::Tool(tool) => {
                out.push_str(&format!("Tool result: {}\n", content_text(&tool.content)));
            }
            ChatCompletionRequestMessage::System(sys) => {
                out.push_str(&format!("System: {}\n", content_text(&sys.content)));
            }
            _ => {}
        }
    }
    out
}

fn content_text<T: serde::Serialize>(content: &T) -> String {
    match serde_json::to_value(content) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(value @ serde_json::Value::Array(_)) => {
            let mut parts = Vec::new();
            if let Some(arr) = value.as_array() {
                for item in arr {
                    if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                        parts.push(text.to_string());
                    }
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

fn estimate_message_tokens(msg: &ChatCompletionRequestMessage) -> usize {
    let tokens = match msg {
        ChatCompletionRequestMessage::System(s) => estimate_text_tokens(&content_text(&s.content)),
        ChatCompletionRequestMessage::Developer(d) => {
            estimate_text_tokens(&content_text(&d.content))
        }
        ChatCompletionRequestMessage::User(u) => estimate_text_tokens(&content_text(&u.content)),
        ChatCompletionRequestMessage::Assistant(a) => {
            let content_tokens = a
                .content
                .as_ref()
                .map(content_text)
                .map(|s| estimate_text_tokens(&s))
                .unwrap_or(0);
            let calls_tokens = a
                .tool_calls
                .as_ref()
                .map(|calls| {
                    calls
                        .iter()
                        .map(|c| match c {
                            ChatCompletionMessageToolCalls::Function(fc) => {
                                estimate_text_tokens(&fc.function.name)
                                    + estimate_text_tokens(&fc.function.arguments)
                            }
                            ChatCompletionMessageToolCalls::Custom(cc) => {
                                estimate_text_tokens(&cc.custom_tool.name)
                                    + estimate_text_tokens(&cc.custom_tool.input)
                            }
                        })
                        .sum::<usize>()
                })
                .unwrap_or(0);
            content_tokens + calls_tokens
        }
        ChatCompletionRequestMessage::Tool(t) => estimate_text_tokens(&content_text(&t.content)),
        ChatCompletionRequestMessage::Function(f) => {
            estimate_text_tokens(&f.name) + estimate_text_tokens(f.content.as_deref().unwrap_or(""))
        }
    };
    tokens + 4
}

pub fn estimate_text_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut non_ascii = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    (ascii / 4 + non_ascii * 2 / 3 + 1).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compaction_never_splits_tool_calls_from_results() {
        let mut history = ConversationHistory::new("system").unwrap();
        history.push_user("hello").unwrap();
        let calls = vec![ChatCompletionMessageToolCalls::Function(
            async_openai::types::chat::ChatCompletionMessageToolCall {
                id: "call_1".into(),
                function: async_openai::types::chat::FunctionCall {
                    name: "Read".into(),
                    arguments: "{}".into(),
                },
            },
        )];
        history.push_assistant("", &calls).unwrap();
        history.push_tool_result("call_1", "file content").unwrap();
        history.push_assistant("done", &[]).unwrap();

        let (old, recent) = history.compaction_split(2).unwrap();
        assert!(matches!(
            old.last(),
            Some(ChatCompletionRequestMessage::Tool(_))
        ));
        assert!(matches!(
            recent.first(),
            Some(ChatCompletionRequestMessage::Assistant(_))
        ));
        assert_eq!(recent.len(), 1);

        history.apply_compaction("summary", recent).unwrap();
        assert_eq!(history.messages().len(), 3);
        assert!(history.estimated_tokens() > 0);
    }
}
