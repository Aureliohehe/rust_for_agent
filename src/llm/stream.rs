use async_openai::types::chat::{
    ChatCompletionRequestSystemMessageArgs, ChatCompletionRequestUserMessageArgs,
    CreateChatCompletionRequestArgs,
};
use async_stream::stream;
use backon::{ExponentialBuilder, Retryable};
use futures::{Stream, StreamExt};

use super::{client::default_client, complete::DEFAULT_MAX_TOKENS, semaphore::get_semaphore};

pub fn chat_stream<'a>(
    model: &'a str,
    system: Option<&'a str>,
    prompt: &'a str,
) -> impl Stream<Item = anyhow::Result<String>> + 'a {
    stream! {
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
        let _permit = get_semaphore().acquire().await?;
        let mut stream = default_client().chat().create_stream(request).await?;
        while let Some(response_result) = stream.next().await {
            match response_result {
                Ok(chunk) => {
                    if let Some(new_text) = chunk
                        .choices
                        .first()
                        .and_then(|c| c.delta.content.as_ref())
                    {
                        yield Ok(new_text.clone());
                    }
                }
                Err(err) => {
                    yield Err(err.into());
                    break;
                }
            }
        }
    }
}

pub async fn chat_stream_with_retry(
    model: &str,
    system: Option<&str>,
    prompt: &str,
) -> anyhow::Result<String> {
    let op = || async {
        let s = chat_stream(model, system, prompt);
        futures::pin_mut!(s);
        let mut output = String::new();
        while let Some(result) = s.next().await {
            match result {
                Ok(txt) => output.push_str(&txt),
                Err(err) => {
                    if output.is_empty() {
                        return Err(err);
                    }
                    tracing::error!("Stream interrupted after partial output: {err}");
                    return Ok(output);
                }
            }
        }
        if output.is_empty() {
            Err(anyhow::anyhow!("Empty stream response"))
        } else {
            Ok(output)
        }
    };
    op.retry(ExponentialBuilder::default().with_max_times(3))
        .await
}
