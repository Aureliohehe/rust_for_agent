use std::pin::Pin;

use async_openai::{
    Client,
    config::{Config, OpenAIConfig},
    error::{ApiError, ApiErrorResponse, OpenAIError},
    types::chat::{
        ChatCompletionResponseStream, CreateChatCompletionRequest, CreateChatCompletionResponse,
        CreateChatCompletionStreamResponse,
    },
};
use async_stream::try_stream;
use futures::{Stream, StreamExt, future::BoxFuture};
use serde_json::Value;

use super::client::default_client;

#[derive(Debug, Clone)]
pub struct ModelStreamChunk {
    pub response: CreateChatCompletionStreamResponse,
    pub reasoning: Option<String>,
}

pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelStreamChunk, OpenAIError>> + Send>>;

pub trait ChatModel: Send + Sync {
    fn create(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>>;

    fn create_stream(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<ChatCompletionResponseStream, OpenAIError>>;

    fn create_stream_events(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<ModelStream, OpenAIError>> {
        Box::pin(async move {
            let stream = self.create_stream(request).await?;
            let mapped = stream.map(|item| {
                item.map(|response| ModelStreamChunk {
                    response,
                    reasoning: None,
                })
            });
            Ok(Box::pin(mapped) as ModelStream)
        })
    }
}

#[derive(Clone)]
pub struct OpenAiModel {
    client: Client<OpenAIConfig>,
}

impl OpenAiModel {
    pub fn new(client: Client<OpenAIConfig>) -> Self {
        Self { client }
    }

    pub fn from_env() -> Self {
        Self {
            client: default_client().clone(),
        }
    }

    pub fn client(&self) -> &Client<OpenAIConfig> {
        &self.client
    }
}

impl Default for OpenAiModel {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ChatModel for OpenAiModel {
    fn create(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>> {
        Box::pin(async move { self.client.chat().create(request).await })
    }

    fn create_stream(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<ChatCompletionResponseStream, OpenAIError>> {
        Box::pin(async move { self.client.chat().create_stream(request).await })
    }

    fn create_stream_events(
        &self,
        mut request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<ModelStream, OpenAIError>> {
        Box::pin(async move {
            request.stream = Some(true);
            let config = self.client.config();
            let url = config.url("/chat/completions");
            let response = reqwest::Client::new()
                .post(url)
                .headers(config.headers())
                .query(&config.query())
                .json(&request)
                .send()
                .await
                .map_err(OpenAIError::Reqwest)?;

            let status = response.status();
            if !status.is_success() {
                return Err(read_error_response(response).await);
            }

            let mut bytes_stream = Box::pin(response.bytes_stream());
            let stream = try_stream! {
                let mut buffer = String::new();
                let mut event_data = String::new();
                while let Some(next) = bytes_stream.next().await {
                    let bytes = next.map_err(OpenAIError::Reqwest)?;
                    buffer.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(idx) = buffer.find('\n') {
                        let line = buffer[..idx].trim_end_matches('\r').to_string();
                        buffer.drain(..=idx);
                        if line.is_empty() {
                            if !event_data.trim().is_empty() {
                                let data = std::mem::take(&mut event_data);
                                if data.trim() != "[DONE]" {
                                    yield parse_stream_chunk(&data)?;
                                }
                            }
                        } else if !line.starts_with(':')
                            && let Some(rest) = line.strip_prefix("data:")
                        {
                            if !event_data.is_empty() {
                                event_data.push('\n');
                            }
                            event_data.push_str(rest.trim_start());
                        }
                    }
                }
                if !event_data.trim().is_empty() && event_data.trim() != "[DONE]" {
                    yield parse_stream_chunk(&event_data)?;
                }
            };
            Ok(Box::pin(stream) as ModelStream)
        })
    }
}

fn parse_stream_chunk(data: &str) -> Result<ModelStreamChunk, OpenAIError> {
    let value: Value = serde_json::from_str(data)
        .map_err(|err| OpenAIError::JSONDeserialize(err, data.to_string()))?;
    if let Some(err_val) = value.get("error").filter(|v| !v.is_null()) {
        let message = err_val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown stream error")
            .to_string();
        let r#type = err_val
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string);
        let code = err_val
            .get("code")
            .and_then(Value::as_str)
            .map(str::to_string);
        return Err(OpenAIError::ApiError(ApiErrorResponse {
            status_code: reqwest::StatusCode::BAD_REQUEST,
            api_error: ApiError {
                message,
                r#type,
                param: err_val
                    .get("param")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                code,
            },
        }));
    }
    let reasoning = extract_reasoning(&value);
    let response: CreateChatCompletionStreamResponse = serde_json::from_value(value)
        .map_err(|err| OpenAIError::JSONDeserialize(err, data.to_string()))?;
    Ok(ModelStreamChunk {
        response,
        reasoning,
    })
}

fn extract_reasoning(value: &Value) -> Option<String> {
    let choices = value.get("choices")?.as_array()?;
    let mut out = String::new();
    for choice in choices {
        let delta = choice.get("delta").unwrap_or(choice);
        for key in ["reasoning_content", "reasoning", "thinking"] {
            if let Some(text) = delta.get(key).and_then(Value::as_str)
                && !text.is_empty()
            {
                out.push_str(text);
                break;
            }
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

async fn read_error_response(response: reqwest::Response) -> OpenAIError {
    let status = response.status();
    let bytes = match response.bytes().await {
        Ok(b) => b,
        Err(e) => return OpenAIError::Reqwest(e),
    };
    if let Ok(wrapped) = serde_json::from_slice::<async_openai::error::WrappedError>(&bytes) {
        return OpenAIError::ApiError(ApiErrorResponse {
            status_code: status,
            api_error: wrapped.error,
        });
    }
    OpenAIError::ApiError(ApiErrorResponse {
        status_code: status,
        api_error: ApiError {
            message: String::from_utf8_lossy(&bytes).into_owned(),
            r#type: None,
            param: None,
            code: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reasoning_content_from_sse_chunk() {
        let chunk = parse_stream_chunk(
            r#"{"id":"c1","object":"chat.completion.chunk","created":1,"model":"deepseek","choices":[{"index":0,"delta":{"reasoning_content":"thinking...","content":"Hi"}}]}"#,
        )
        .unwrap();
        assert_eq!(chunk.reasoning.as_deref(), Some("thinking..."));
        assert_eq!(
            chunk.response.choices[0].delta.content.as_deref(),
            Some("Hi")
        );
    }
}
