use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use agentloom::{
    agent::{Agent, AgentConfig, AgentEvent, subagent::SubagentTool},
    llm::model::ChatModel,
    tools::{PermissionMode, ToolPermission, ToolRegistry},
};
use async_openai::{
    error::OpenAIError,
    types::chat::{
        ChatChoice, ChatChoiceStream, ChatCompletionMessageToolCallChunk,
        ChatCompletionMessageToolCalls, ChatCompletionRequestMessage,
        ChatCompletionResponseMessage, ChatCompletionStreamResponseDelta, CompletionUsage,
        CreateChatCompletionRequest, CreateChatCompletionResponse,
        CreateChatCompletionStreamResponse, FinishReason, FunctionCallStream, Role,
    },
};
use futures::{FutureExt, StreamExt, future::BoxFuture, stream};

#[derive(Clone)]
enum MockStep {
    Stream(Vec<CreateChatCompletionStreamResponse>),
    Complete(String),
}

struct MockModel {
    steps: Mutex<VecDeque<MockStep>>,
    requests: Mutex<Vec<CreateChatCompletionRequest>>,
}

impl MockModel {
    fn new(steps: Vec<MockStep>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
        })
    }
}

#[allow(deprecated)]
impl ChatModel for MockModel {
    fn create(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>> {
        self.requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front();
        async move {
            let Some(MockStep::Complete(summary)) = step else {
                panic!("expected Complete step");
            };
            Ok(CreateChatCompletionResponse {
                id: "mock-complete".into(),
                choices: vec![ChatChoice {
                    index: 0,
                    message: ChatCompletionResponseMessage {
                        content: Some(summary),
                        refusal: None,
                        tool_calls: None,
                        annotations: None,
                        role: Role::Assistant,
                        function_call: None,
                        audio: None,
                    },
                    finish_reason: Some(FinishReason::Stop),
                    logprobs: None,
                }],
                created: 0,
                model: "mock".into(),
                service_tier: None,
                system_fingerprint: None,
                object: "chat.completion".into(),
                usage: Some(CompletionUsage {
                    prompt_tokens: 100,
                    completion_tokens: 20,
                    total_tokens: 120,
                    prompt_tokens_details: None,
                    completion_tokens_details: None,
                }),
            })
        }
        .boxed()
    }

    fn create_stream(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<async_openai::types::chat::ChatCompletionResponseStream, OpenAIError>>
    {
        self.requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front();
        async move {
            let Some(MockStep::Stream(chunks)) = step else {
                panic!("expected Stream step");
            };
            let s = stream::iter(chunks.into_iter().map(Ok));
            Ok(Box::pin(s) as async_openai::types::chat::ChatCompletionResponseStream)
        }
        .boxed()
    }
}

fn text_chunk(text: &str) -> CreateChatCompletionStreamResponse {
    stream_chunk(Some(text), None, None, None)
}

#[allow(deprecated)]
fn stream_chunk(
    content: Option<&str>,
    tool_calls: Option<Vec<ChatCompletionMessageToolCallChunk>>,
    finish: Option<FinishReason>,
    usage: Option<CompletionUsage>,
) -> CreateChatCompletionStreamResponse {
    CreateChatCompletionStreamResponse {
        id: "mock-chunk".into(),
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
        usage,
    }
}

fn tool_turn(calls: &[(&str, &str, &str)], text: &str) -> MockStep {
    let mut chunks = Vec::new();
    if !text.is_empty() {
        chunks.push(text_chunk(text));
    }
    for (idx, (id, name, args)) in calls.iter().enumerate() {
        chunks.push(stream_chunk(
            None,
            Some(vec![
                ChatCompletionMessageToolCallChunk {
                    index: idx as u32,
                    id: Some((*id).to_string()),
                    r#type: Some(async_openai::types::chat::FunctionType::Function),
                    function: Some(FunctionCallStream {
                        name: Some((*name).to_string()),
                        arguments: Some(String::new()),
                    }),
                },
                ChatCompletionMessageToolCallChunk {
                    index: idx as u32,
                    id: None,
                    r#type: None,
                    function: Some(FunctionCallStream {
                        name: None,
                        arguments: Some((*args).to_string()),
                    }),
                },
            ]),
            None,
            None,
        ));
    }
    chunks.push(stream_chunk(
        None,
        None,
        Some(FinishReason::ToolCalls),
        Some(CompletionUsage {
            prompt_tokens: 50,
            completion_tokens: 15,
            total_tokens: 65,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        }),
    ));
    MockStep::Stream(chunks)
}

fn final_turn(text: &str) -> MockStep {
    MockStep::Stream(vec![
        text_chunk(text),
        stream_chunk(
            None,
            None,
            Some(FinishReason::Stop),
            Some(CompletionUsage {
                prompt_tokens: 60,
                completion_tokens: 10,
                total_tokens: 70,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            }),
        ),
    ])
}

fn temp_workspace(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("agentloom_{tag}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_config(dir: &std::path::Path) -> AgentConfig {
    AgentConfig {
        working_dir: dir.to_path_buf(),
        retry_times: 1,
        ..AgentConfig::new("mock-model")
    }
}

#[tokio::test]
async fn agent_runs_multi_turn_tool_loop() {
    let dir = temp_workspace("loop");
    let model = MockModel::new(vec![
        tool_turn(
            &[(
                "call_1",
                "Write",
                r#"{"file_path":"notes.txt","content":"hello agent"}"#,
            )],
            "Creating the file first.",
        ),
        tool_turn(&[("call_2", "Read", r#"{"file_path":"notes.txt"}"#)], ""),
        final_turn("The file contains: hello agent"),
    ]);
    let tools = ToolRegistry::new().with_builtin_tools();
    let mut agent = Agent::with_model(model.clone(), test_config(&dir), tools).unwrap();

    let result = agent
        .run("Create notes.txt and tell me what is in it")
        .await
        .unwrap();

    assert_eq!(result.turns, 3);
    assert_eq!(result.final_text, "The file contains: hello agent");
    assert_eq!(result.usage.total_tokens, 200);
    assert_eq!(
        std::fs::read_to_string(dir.join("notes.txt")).unwrap(),
        "hello agent"
    );
    assert_eq!(result.messages.len(), 7);

    let tool_contents: Vec<String> = result
        .messages
        .iter()
        .filter_map(|m| match m {
            ChatCompletionRequestMessage::Tool(t) => {
                Some(serde_json::to_value(&t.content).unwrap().to_string())
            }
            _ => None,
        })
        .collect();
    assert!(tool_contents[1].contains("hello agent"));

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn agent_recovers_from_tool_error() {
    let dir = temp_workspace("recover");
    std::fs::write(dir.join("a.txt"), "actual content").unwrap();
    let model = MockModel::new(vec![
        tool_turn(
            &[(
                "call_bad",
                "Edit",
                r#"{"file_path":"a.txt","old_string":"missing","new_string":"x"}"#,
            )],
            "",
        ),
        final_turn("Edit failed because old_string did not match."),
    ]);
    let tools = ToolRegistry::new().with_builtin_tools();
    let mut agent = Agent::with_model(model, test_config(&dir), tools).unwrap();

    let mut saw_error = false;
    let mut saw_done = false;
    {
        let stream = agent.run_stream("edit a.txt");
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                AgentEvent::ToolResult { output, .. } => {
                    saw_error = output.is_error;
                }
                AgentEvent::Done { final_text, .. } => {
                    saw_done = true;
                    assert!(final_text.contains("did not match"));
                }
                _ => {}
            }
        }
    }
    assert!(saw_error);
    assert!(saw_done);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn permission_mode_blocks_execute_tools() {
    let dir = temp_workspace("perm");
    let model = MockModel::new(vec![
        tool_turn(&[("call_bash", "Bash", r#"{"command":"echo hi"}"#)], ""),
        final_turn("Bash is blocked in read-only mode."),
    ]);
    let tools = ToolRegistry::new().with_builtin_tools();
    let mut config = test_config(&dir);
    config.permission_mode = PermissionMode::ReadOnly;
    let mut agent = Agent::with_model(model, config, tools).unwrap();

    let mut blocked = false;
    {
        let stream = agent.run_stream("run echo");
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            if let AgentEvent::ToolResult { name, output, .. } = event.unwrap() {
                assert_eq!(name, "Bash");
                assert!(output.is_error);
                assert!(output.content.contains("Permission denied"));
                blocked = true;
            }
        }
    }
    assert!(blocked);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn max_turns_stops_runaway_loop() {
    let dir = temp_workspace("max_turns");
    let model = MockModel::new(vec![
        tool_turn(&[("c1", "Glob", r#"{"pattern":"*.rs"}"#)], ""),
        tool_turn(&[("c2", "Glob", r#"{"pattern":"*.rs"}"#)], ""),
        tool_turn(&[("c3", "Glob", r#"{"pattern":"*.rs"}"#)], ""),
    ]);
    let tools = ToolRegistry::new().with_builtin_tools();
    let mut config = test_config(&dir);
    config.max_turns = 3;
    let mut agent = Agent::with_model(model, config, tools).unwrap();

    let err = agent.run("loop forever").await.unwrap_err();
    assert!(err.to_string().contains("maximum turn limit"));

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn auto_compaction_summarizes_old_context() {
    let dir = temp_workspace("compact");
    let long_prompt = "x".repeat(600);
    let model = MockModel::new(vec![
        final_turn(&"y".repeat(600)),
        MockStep::Complete("Summary: user sent x, assistant replied y.".into()),
        final_turn("done after compaction"),
    ]);
    let tools = ToolRegistry::new();
    let mut config = test_config(&dir);
    config.compact_threshold_tokens = 100;
    config.keep_recent_messages = 1;
    let mut agent = Agent::with_model(model.clone(), config, tools).unwrap();

    let _ = agent.run(&long_prompt).await.unwrap();
    let mut compacted = false;
    {
        let stream = agent.run_stream("next question");
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            if let AgentEvent::Compacted {
                before_tokens,
                after_tokens,
            } = event.unwrap()
            {
                assert!(before_tokens > after_tokens);
                compacted = true;
            }
        }
    }
    assert!(compacted);
    assert_eq!(model.requests.lock().unwrap().len(), 3);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn subagent_runs_in_isolated_context() {
    let dir = temp_workspace("subagent");
    std::fs::write(dir.join("lib.rs"), "pub fn answer() -> u32 { 42 }").unwrap();
    let model = MockModel::new(vec![
        // Parent turn 1: spawn explore subagent
        tool_turn(
            &[(
                "task_1",
                "Task",
                r#"{"description":"Find answer","prompt":"Read lib.rs and report the answer","subagent_type":"explore"}"#,
            )],
            "",
        ),
        // Child turn 1: read lib.rs
        tool_turn(&[("child_1", "Read", r#"{"file_path":"lib.rs"}"#)], ""),
        // Child turn 2: final report
        final_turn("answer() returns 42"),
        // Parent turn 2: final answer
        final_turn("The subagent found that answer() returns 42."),
    ]);

    let mut base_tools = ToolRegistry::new().with_builtin_tools();
    let subagent = SubagentTool::new(model.clone(), test_config(&dir), base_tools.clone());
    base_tools.register(subagent);

    let mut agent = Agent::with_model(model.clone(), test_config(&dir), base_tools).unwrap();
    let result = agent.run("What does answer() return?").await.unwrap();

    assert_eq!(result.turns, 2);
    assert!(result.final_text.contains("42"));
    assert_eq!(model.requests.lock().unwrap().len(), 4);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn parallel_read_only_tools_and_custom_typed_tool() {
    use schemars::JsonSchema;
    use serde::Deserialize;

    #[derive(Deserialize, JsonSchema)]
    struct AddParams {
        a: i64,
        b: i64,
    }

    let dir = temp_workspace("custom");
    let mut tools = ToolRegistry::new();
    tools.register(agentloom::tools::TypedTool::new(
        "Add",
        "Add two integers",
        ToolPermission::ReadOnly,
        |p: AddParams, _ctx| async move { Ok((p.a + p.b).to_string()) },
    ));

    let model = MockModel::new(vec![
        tool_turn(
            &[
                ("add_1", "Add", r#"{"a":20,"b":22}"#),
                ("add_2", "Add", r#"{"a":1,"b":2}"#),
            ],
            "",
        ),
        final_turn("20+22=42 and 1+2=3"),
    ]);
    let mut agent = Agent::with_model(model.clone(), test_config(&dir), tools).unwrap();
    let result = agent.run("compute").await.unwrap();

    let tool_msgs: Vec<_> = result
        .messages
        .iter()
        .filter_map(|m| match m {
            ChatCompletionRequestMessage::Tool(t) => Some(&t.tool_call_id),
            _ => None,
        })
        .collect();
    assert_eq!(tool_msgs, vec!["add_1", "add_2"]);

    let ChatCompletionRequestMessage::Assistant(assistant) = &result.messages[2] else {
        panic!("expected assistant message");
    };
    let Some(ChatCompletionMessageToolCalls::Function(_)) =
        assistant.tool_calls.as_ref().and_then(|c| c.first())
    else {
        panic!("expected function tool call");
    };

    std::fs::remove_dir_all(dir).ok();
}
