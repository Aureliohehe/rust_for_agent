use agentloom::{
    agent::{Agent, AgentConfig, AgentEvent},
    tools::{PermissionMode, ToolPermission, ToolRegistry, TypedTool},
};
use futures::StreamExt;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
struct WeatherParams {
    #[schemars(description = "City name, e.g. Shanghai")]
    city: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();

    let weather_tool = TypedTool::new(
        "GetWeather",
        "Get the current weather for a given city",
        ToolPermission::ReadOnly,
        |params: WeatherParams, _ctx| async move {
            Ok(format!("The weather in {} is sunny, 24°C.", params.city))
        },
    );

    let mut tools = ToolRegistry::new().with_builtin_tools();
    tools.register(weather_tool);

    let mut config = AgentConfig::from_env();
    config.permission_mode = PermissionMode::ReadOnly;

    let model: std::sync::Arc<dyn agentloom::llm::model::ChatModel> =
        std::sync::Arc::new(agentloom::llm::model::OpenAiModel::from_env());
    let mut agent = Agent::with_model(model, config, tools)?;

    let prompt = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    let prompt = if prompt.is_empty() {
        "What's the weather in Shanghai? Also list the .rs files under src using Glob.".to_string()
    } else {
        prompt
    };

    let stream = agent.run_stream(&prompt);
    futures::pin_mut!(stream);
    while let Some(event) = stream.next().await {
        match event? {
            AgentEvent::TextDelta(text) => print!("{text}"),
            AgentEvent::ToolCall {
                name, arguments, ..
            } => println!("\n>> Calling {name}: {arguments}"),
            AgentEvent::ToolResult { name, output, .. } => {
                println!("<< {name} (error={}): {}", output.is_error, output.content)
            }
            AgentEvent::Done { final_text, .. } => println!("\n\nFinal answer:\n{final_text}"),
            _ => {}
        }
    }

    Ok(())
}
