use async_openai::error::OpenAIError;

use crate::cancel::CancelledError;

const OVERFLOW_PATTERNS: &[&str] = &[
    "context_length_exceeded",
    "context_window_exceeded",
    "model_context_window_exceeded",
    "context length",
    "context window",
    "context limit",
    "context overflow",
    "maximum context",
    "max context",
    "prompt is too long",
    "prompt too long",
    "prompt length",
    "length of the prompt",
    "too many tokens",
    "reduce the length",
    "exceeds the maximum",
    "exceeds the context",
    "exceed_context_limit",
    "maximum number of tokens",
    "maximum allowed tokens",
    "max tokens allowed",
    "token limit",
    "input is too long",
    "input length",
    "request too large",
    "request entity too large",
    "payload too large",
    "total tokens",
    "n_keep",
];

pub fn is_context_overflow(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(openai_err) = cause.downcast_ref::<OpenAIError>() {
            match openai_err {
                OpenAIError::ApiError(resp) => {
                    let code = resp
                        .api_error
                        .code
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let kind = resp
                        .api_error
                        .r#type
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if code.contains("context_length")
                        || code.contains("context_window")
                        || kind.contains("context_length")
                        || resp.status_code.as_u16() == 413
                    {
                        return true;
                    }
                    let msg = resp.api_error.message.to_ascii_lowercase();
                    if OVERFLOW_PATTERNS.iter().any(|p| msg.contains(p)) {
                        return true;
                    }
                }
                OpenAIError::StreamError(stream_err) => {
                    let msg = stream_err.to_string().to_ascii_lowercase();
                    if OVERFLOW_PATTERNS.iter().any(|p| msg.contains(p)) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        let text = cause.to_string().to_ascii_lowercase();
        if OVERFLOW_PATTERNS.iter().any(|p| text.contains(p)) {
            return true;
        }
    }
    false
}

pub fn is_retryable_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if cause.downcast_ref::<CancelledError>().is_some() {
            return false;
        }
        if let Some(openai_err) = cause.downcast_ref::<OpenAIError>() {
            return match openai_err {
                OpenAIError::ApiError(resp) => {
                    let status = resp.status_code.as_u16();
                    if is_context_overflow(err) {
                        false
                    } else {
                        matches!(status, 408 | 409 | 425 | 429) || (500..600).contains(&status)
                    }
                }
                OpenAIError::InvalidArgument(_) => false,
                OpenAIError::JSONDeserialize(_, _) => false,
                OpenAIError::Reqwest(req_err) => {
                    req_err.is_timeout() || req_err.is_connect() || req_err.is_request()
                }
                OpenAIError::StreamError(_) => true,
                _ => true,
            };
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::error::{ApiError, ApiErrorResponse};

    fn api_err(status: u16, code: Option<&str>, msg: &str) -> anyhow::Error {
        OpenAIError::ApiError(ApiErrorResponse {
            status_code: status.to_string().parse().unwrap(),
            api_error: ApiError {
                message: msg.into(),
                r#type: None,
                param: None,
                code: code.map(str::to_string),
            },
        })
        .into()
    }

    #[test]
    fn detects_overflow_and_classifies_retryability() {
        let overflow = api_err(
            400,
            Some("context_length_exceeded"),
            "This model's maximum context length is 8192 tokens",
        );
        assert!(is_context_overflow(&overflow));
        assert!(!is_retryable_error(&overflow));

        let prompt_too_long = api_err(400, None, "Prompt is too long for this model");
        assert!(is_context_overflow(&prompt_too_long));

        let rate_limit = api_err(429, None, "Rate limit reached");
        assert!(!is_context_overflow(&rate_limit));
        assert!(is_retryable_error(&rate_limit));

        let server_err = api_err(502, None, "Bad gateway");
        assert!(is_retryable_error(&server_err));

        let bad_key = api_err(401, None, "Invalid API key");
        assert!(!is_retryable_error(&bad_key));
    }
}
