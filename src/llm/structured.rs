use async_openai::types::chat::{
    ChatCompletionRequestSystemMessageArgs, ChatCompletionRequestUserMessageArgs,
    CreateChatCompletionRequestArgs, ResponseFormat, ResponseFormatJsonSchema,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;

use crate::models::action_plan::ActionPlan;

use super::{client::default_client, complete::DEFAULT_MAX_TOKENS, semaphore::get_semaphore};

pub async fn chat_complete_structured(
    model: &str,
    system: Option<&str>,
    prompt: &str,
) -> anyhow::Result<ActionPlan> {
    chat_complete_structured_as(
        model,
        system,
        prompt,
        "action_plan",
        "A step-by-step agent action plan with difficulty and time estimate",
    )
    .await
}

pub async fn chat_complete_structured_as<T>(
    model: &str,
    system: Option<&str>,
    prompt: &str,
    schema_name: &str,
    description: &str,
) -> anyhow::Result<T>
where
    T: JsonSchema + DeserializeOwned,
{
    let _permit = get_semaphore().acquire().await?;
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
    let schema = schemars::schema_for!(T);
    let schema_json = serde_json::to_value(&schema)?;
    let format_setting = ResponseFormat::JsonSchema {
        json_schema: ResponseFormatJsonSchema {
            description: Some(description.to_string()),
            name: schema_name.to_string(),
            schema: schema_json,
            strict: Some(true),
        },
    };
    let request = CreateChatCompletionRequestArgs::default()
        .model(model)
        .messages(messages)
        .response_format(format_setting)
        .max_tokens(DEFAULT_MAX_TOKENS)
        .build()?;
    let response = default_client().chat().create(request).await?;
    let content = response
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .ok_or_else(|| anyhow::anyhow!("No content in response"))?;
    Ok(serde_json::from_str(&content)?)
}
