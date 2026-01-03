use std::sync::OnceLock;

use async_openai::{Client, config::OpenAIConfig};

static CLIENT: OnceLock<Client<OpenAIConfig>> = OnceLock::new();

pub fn build_client() -> Client<OpenAIConfig> {
    Client::with_config(OpenAIConfig::new())
}

pub fn default_client() -> &'static Client<OpenAIConfig> {
    CLIENT.get_or_init(build_client)
}
