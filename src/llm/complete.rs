use async_openai::types::chat::{
    ChatCompletionRequestSystemMessageArgs, ChatCompletionRequestUserMessageArgs,
    CreateChatCompletionRequestArgs,
};
use backon::{ExponentialBuilder, Retryable};

use super::{client::default_client, semaphore::get_semaphore};

pub const DEFAULT_MAX_TOKENS: u32 = 4096;

pub async fn chat_complete(
    model: &str,
    system: Option<&str>,
    prompt: &str,
) -> anyhow::Result<String> {
    let _permit = get_semaphore().acquire().await?;
    let op = || async {
        let mut messages = vec![];
        if let Some(system) = system {
            messages.push(
                ChatCompletionRequestSystemMessageArgs::default()
                    .content(system)
                    .build()?
                    .into(),
            );
        }
        messages.push(
            ChatCompletionRequestUserMessageArgs::default()
                .content(prompt)
                .build()?
                .into(),
        );
        let request = CreateChatCompletionRequestArgs::default()
            .model(model)
            .messages(messages)
            .max_tokens(DEFAULT_MAX_TOKENS)
            .build()?;
        let response = default_client().chat().create(request).await?;
        response
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .ok_or_else(|| anyhow::anyhow!("No content in response"))
    };
    op.retry(ExponentialBuilder::default().with_max_times(3))
        .await
}
