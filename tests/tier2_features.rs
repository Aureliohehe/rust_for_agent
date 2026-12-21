use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agentloom::{
    agent::{
        Agent, AgentConfig, AgentEvent,
        session::{SessionStore, list_sessions_in, session_dir_in},
    },
    cli::run_repl_loop,
    llm::model::ChatModel,
    tools::ToolRegistry,
};
use async_openai::{
    error::{ApiError, ApiErrorResponse, OpenAIError},
    types::chat::{
        ChatChoice, ChatChoiceStream, ChatCompletionMessageToolCallChunk,
        ChatCompletionRequestMessage, ChatCompletionResponseMessage,
        ChatCompletionStreamResponseDelta, CreateChatCompletionRequest,
        CreateChatCompletionResponse, CreateChatCompletionStreamResponse, FinishReason,
        FunctionCallStream, Role,
    },
};
use futures::{FutureExt, StreamExt, future::BoxFuture, stream};
use tokio::io::AsyncWrite;

enum MockStep {
    Stream(Vec<CreateChatCompletionStreamResponse>),
    StreamErr(OpenAIError),
    Complete(String),
}

struct MockModel {
    steps: Mutex<VecDeque<MockStep>>,
    stream_requests: Mutex<Vec<CreateChatCompletionRequest>>,
    complete_requests: Mutex<Vec<CreateChatCompletionRequest>>,
}

impl MockModel {
    fn new(steps: Vec<MockStep>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            stream_requests: Mutex::new(Vec::new()),
            complete_requests: Mutex::new(Vec::new()),
        })
    }
}

#[allow(deprecated)]
impl ChatModel for MockModel {
    fn create(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>> {
        self.complete_requests.lock().unwrap().push(request);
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
                usage: None,
            })
        }
        .boxed()
    }

    fn create_stream(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<async_openai::types::chat::ChatCompletionResponseStream, OpenAIError>>
    {
        self.stream_requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front();
        async move {
            match step {
                Some(MockStep::Stream(chunks)) => {
                    Ok(Box::pin(stream::iter(chunks.into_iter().map(Ok)))
                        as async_openai::types::chat::ChatCompletionResponseStream)
                }
                Some(MockStep::StreamErr(err)) => Err(err),
                other => panic!("expected Stream step, got {}", other.is_some()),
            }
        }
        .boxed()
    }
}

fn text_chunk(text: &str) -> CreateChatCompletionStreamResponse {
    chunk(Some(text), None, None)
}

#[allow(deprecated)]
fn chunk(
    content: Option<&str>,
    tool_calls: Option<Vec<ChatCompletionMessageToolCallChunk>>,
    finish: Option<FinishReason>,
) -> CreateChatCompletionStreamResponse {
    CreateChatCompletionStreamResponse {
        id: "mock".into(),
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

fn tool_call_chunks(id: &str, name: &str, args: &str) -> Vec<CreateChatCompletionStreamResponse> {
    vec![
        chunk(
            None,
            Some(vec![ChatCompletionMessageToolCallChunk {
                index: 0,
                id: Some(id.into()),
                r#type: Some(async_openai::types::chat::FunctionType::Function),
                function: Some(FunctionCallStream {
                    name: Some(name.into()),
                    arguments: Some(args.into()),
                }),
            }]),
            None,
        ),
        chunk(None, None, Some(FinishReason::ToolCalls)),
    ]
}

fn final_chunks(text: &str) -> Vec<CreateChatCompletionStreamResponse> {
    vec![
        text_chunk(text),
        chunk(None, None, Some(FinishReason::Stop)),
    ]
}

fn api_error(status: u16, code: Option<&str>, msg: &str) -> OpenAIError {
    OpenAIError::ApiError(ApiErrorResponse {
        status_code: status.to_string().parse().unwrap(),
        api_error: ApiError {
            message: msg.into(),
            r#type: None,
            param: None,
            code: code.map(str::to_string),
        },
    })
}

fn overflow_error() -> OpenAIError {
    api_error(
        400,
        Some("context_length_exceeded"),
        "This model's maximum context length is 8192 tokens",
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ai_tier2_{tag}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config_for(dir: &Path) -> AgentConfig {
    AgentConfig {
        working_dir: dir.to_path_buf(),
        retry_times: 2,
        load_memory: false,
        auto_memory: false,
        ..AgentConfig::new("mock")
    }
}

fn content_string<T: serde::Serialize>(content: &T) -> String {
    match serde_json::to_value(content) {
        Ok(serde_json::Value::String(s)) => s,
        Ok(value @ serde_json::Value::Array(_)) => value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn message_text(msg: &ChatCompletionRequestMessage) -> String {
    match msg {
        ChatCompletionRequestMessage::System(m) => content_string(&m.content),
        ChatCompletionRequestMessage::User(m) => content_string(&m.content),
        ChatCompletionRequestMessage::Assistant(m) => {
            m.content.as_ref().map(content_string).unwrap_or_default()
        }
        ChatCompletionRequestMessage::Tool(m) => content_string(&m.content),
        _ => String::new(),
    }
}

#[tokio::test]
async fn hierarchical_memory_and_mentions_enable_direct_edit() {
    let dir = temp_dir("memory_mentions");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("CLAUDE.md"),
        "Root rule: prefer small edits.\n@docs/extra.md\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("docs/extra.md"),
        "Imported rule: keep tests green.",
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();

    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "e1",
            "Edit",
            r#"{"file_path":"src/main.rs","old_string":"fn main() {}","new_string":"fn main() { println!(\"hi\"); }"}"#,
        )),
        MockStep::Stream(final_chunks("edited via mention")),
    ]);
    let mut config = config_for(&dir);
    config.load_memory = true;
    let mut agent = Agent::with_model(
        model.clone(),
        config,
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();

    let mut attached = Vec::new();
    let mut final_text = String::new();
    {
        let stream = agent.run_stream("Update @src/main.rs");
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                AgentEvent::MentionsAttached { files } => attached = files,
                AgentEvent::Done {
                    final_text: text, ..
                } => final_text = text,
                _ => {}
            }
        }
    }

    assert_eq!(attached, vec!["src/main.rs"]);
    assert_eq!(final_text, "edited via mention");
    assert_eq!(agent.memory_sources().len(), 2);
    let edited = std::fs::read_to_string(dir.join("src/main.rs")).unwrap();
    assert_eq!(edited, "fn main() { println!(\"hi\"); }\n");

    let requests = model.stream_requests.lock().unwrap();
    let system = message_text(&requests[0].messages[0]);
    assert!(system.contains("<project-memory>"), "{system}");
    assert!(
        system.contains("Root rule: prefer small edits."),
        "{system}"
    );
    assert!(
        system.contains("Imported rule: keep tests green."),
        "{system}"
    );
    let user = message_text(&requests[0].messages[1]);
    assert!(
        user.contains("<file-attachment path=\"src/main.rs\">"),
        "{user}"
    );
    assert!(user.contains("fn main() {}"), "{user}");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn auto_memory_round_trip_loads_only_the_index_in_a_new_session() {
    let dir = temp_dir("auto_memory");
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    let memory_dir = dir.join("auto-memory");
    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "m1",
            "SaveMemory",
            r#"{"type":"feedback","name":"feedback_testing","description":"Preferred verification workflow","content":"Use cargo test --all-targets after code changes.","mode":"append"}"#,
        )),
        MockStep::Stream(tool_call_chunks(
            "m2",
            "ReadMemory",
            r#"{"name":"feedback_testing"}"#,
        )),
        MockStep::Stream(final_chunks("memory saved and recalled")),
    ]);
    let mut config = config_for(&dir);
    config.auto_memory = true;
    config.auto_memory_dir = Some(memory_dir.clone());
    let mut agent = Agent::with_model(
        model,
        config.clone(),
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();

    let result = agent.run("Remember my test preference").await.unwrap();
    assert_eq!(result.final_text, "memory saved and recalled");
    assert_eq!(agent.auto_memory_dir(), Some(memory_dir.as_path()));
    let topic = std::fs::read_to_string(memory_dir.join("feedback_testing.md")).unwrap();
    assert!(topic.contains("type: feedback"));
    assert!(topic.contains("Use cargo test --all-targets after code changes."));
    let index = std::fs::read_to_string(memory_dir.join("MEMORY.md")).unwrap();
    assert!(index.contains("[Preferred verification workflow](feedback_testing.md)"));

    let next_model = MockModel::new(vec![MockStep::Stream(final_chunks("new session"))]);
    let mut next_agent = Agent::with_model(
        next_model.clone(),
        config,
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();
    next_agent.run("Start a new session").await.unwrap();
    let requests = next_model.stream_requests.lock().unwrap();
    let system = message_text(&requests[0].messages[0]);
    assert!(system.contains("<auto-memory>"), "{system}");
    assert!(
        system.contains("Preferred verification workflow"),
        "{system}"
    );
    assert!(
        !system.contains("Use cargo test --all-targets after code changes."),
        "{system}"
    );

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn context_overflow_prunes_old_tool_outputs_and_recovers() {
    let dir = temp_dir("overflow_prune");
    let model = MockModel::new(vec![
        MockStep::StreamErr(overflow_error()),
        MockStep::Stream(final_chunks("recovered after prune")),
    ]);
    let mut config = config_for(&dir);
    config.keep_recent_messages = 4;
    let mut agent = Agent::with_model(model.clone(), config, ToolRegistry::new()).unwrap();

    let old_call = async_openai::types::chat::ChatCompletionMessageToolCall {
        id: "old_call".into(),
        function: async_openai::types::chat::FunctionCall {
            name: "Read".into(),
            arguments: "{}".into(),
        },
    };
    agent.history.push_user("old question").unwrap();
    agent
        .history
        .push_assistant(
            "",
            &[async_openai::types::chat::ChatCompletionMessageToolCalls::Function(old_call)],
        )
        .unwrap();
    agent
        .history
        .push_tool_result("old_call", &"x".repeat(2000))
        .unwrap();
    agent.history.push_assistant("old done", &[]).unwrap();
    agent.history.push_user("recent question").unwrap();
    agent.history.push_assistant("recent answer", &[]).unwrap();

    let mut compacted = false;
    let mut final_text = String::new();
    {
        let stream = agent.run_stream("continue");
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                AgentEvent::Compacted { .. } => compacted = true,
                AgentEvent::Done {
                    final_text: text, ..
                } => final_text = text,
                _ => {}
            }
        }
    }

    assert!(compacted);
    assert_eq!(final_text, "recovered after prune");
    assert!(model.complete_requests.lock().unwrap().is_empty());
    let requests = model.stream_requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let pruned = requests[1]
        .messages
        .iter()
        .find_map(|m| match m {
            ChatCompletionRequestMessage::Tool(t) if t.tool_call_id == "old_call" => {
                Some(content_string(&t.content))
            }
            _ => None,
        })
        .expect("missing old_call tool message");
    assert!(
        pruned.contains("[Earlier tool output pruned (2000 chars)"),
        "{pruned}"
    );

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn context_overflow_falls_back_to_compaction_and_recovers() {
    let dir = temp_dir("overflow_compact");
    let model = MockModel::new(vec![
        MockStep::StreamErr(overflow_error()),
        MockStep::Complete("Summary of earlier short turns".into()),
        MockStep::Stream(final_chunks("recovered after compaction")),
    ]);
    let mut config = config_for(&dir);
    config.keep_recent_messages = 2;
    let mut agent = Agent::with_model(model.clone(), config, ToolRegistry::new()).unwrap();

    agent.history.push_user("u1").unwrap();
    agent.history.push_assistant("a1", &[]).unwrap();
    agent.history.push_user("u2").unwrap();
    agent.history.push_assistant("a2", &[]).unwrap();

    let result = agent.run("u3").await.unwrap();
    assert_eq!(result.final_text, "recovered after compaction");
    assert_eq!(model.complete_requests.lock().unwrap().len(), 1);
    let requests = model.stream_requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let summary_msg = message_text(&requests[1].messages[1]);
    assert!(
        summary_msg.contains("<conversation-summary>"),
        "{summary_msg}"
    );
    assert!(
        summary_msg.contains("Summary of earlier short turns"),
        "{summary_msg}"
    );

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn retryable_errors_retry_and_client_errors_fail_fast() {
    let dir = temp_dir("retry");
    let flaky = MockModel::new(vec![
        MockStep::StreamErr(api_error(429, None, "Rate limit reached")),
        MockStep::Stream(final_chunks("ok after retry")),
    ]);
    let mut agent =
        Agent::with_model(flaky.clone(), config_for(&dir), ToolRegistry::new()).unwrap();
    let result = agent.run("hi").await.unwrap();
    assert_eq!(result.final_text, "ok after retry");
    assert_eq!(flaky.stream_requests.lock().unwrap().len(), 2);

    let bad_request = MockModel::new(vec![
        MockStep::StreamErr(api_error(400, None, "invalid request")),
        MockStep::Stream(final_chunks("should not run")),
    ]);
    let mut agent =
        Agent::with_model(bad_request.clone(), config_for(&dir), ToolRegistry::new()).unwrap();
    let err = agent.run("hi").await.unwrap_err();
    assert!(err.to_string().contains("invalid request"), "{err:#}");
    assert_eq!(bad_request.stream_requests.lock().unwrap().len(), 1);

    std::fs::remove_dir_all(dir).ok();
}

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl AsyncWrite for SharedBuffer {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn jsonl_sessions_resume_across_agents_and_repl_commands() {
    let dir = temp_dir("sessions");
    let session_root = dir.join("sessions");
    std::fs::write(dir.join("note.txt"), "remember me\n").unwrap();

    let first_model = MockModel::new(vec![MockStep::Stream(final_chunks("first reply"))]);
    let mut config = config_for(&dir);
    config.persist_session = true;
    config.session_dir = Some(session_root.clone());
    let mut first_agent =
        Agent::with_model(first_model, config.clone(), ToolRegistry::new()).unwrap();
    let session_id = first_agent.session_id().unwrap().to_string();
    let result = first_agent.run("remember @note.txt").await.unwrap();
    assert_eq!(result.final_text, "first reply");
    drop(first_agent);

    let summaries = list_sessions_in(Some(&session_root), &dir).unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].session_id, session_id);
    assert_eq!(summaries[0].records, 3);

    let second_model = MockModel::new(vec![MockStep::Stream(final_chunks("resumed reply"))]);
    let second_agent =
        Agent::with_model(second_model.clone(), config.clone(), ToolRegistry::new()).unwrap();
    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_approval_tx, approval_rx) = tokio::sync::mpsc::unbounded_channel();
    let out = SharedBuffer::default();

    input_tx.send("/sessions".into()).unwrap();
    input_tx
        .send(format!("/resume {}", &session_id[..10]))
        .unwrap();
    input_tx.send("/status".into()).unwrap();
    input_tx.send("next question".into()).unwrap();
    input_tx.send("/exit".into()).unwrap();

    let task = tokio::spawn(run_repl_loop(
        second_agent,
        input_rx,
        approval_rx,
        out.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("REPL timed out")
        .unwrap()
        .unwrap();

    let output = out.text();
    assert!(output.contains(&session_id), "{output}");
    assert!(
        output.contains(&format!("[resumed session {session_id} | 3 messages")),
        "{output}"
    );
    assert!(
        output.contains(&format!("Session: {session_id}")),
        "{output}"
    );
    assert!(output.contains("resumed reply"), "{output}");

    let path = session_dir_in(&session_root, &dir).join(format!("{session_id}.jsonl"));
    let loaded = SessionStore::load(&path).unwrap();
    assert_eq!(loaded.messages.len(), 5);
    assert!(message_text(&loaded.messages[1]).contains("remember @note.txt"));
    assert_eq!(message_text(&loaded.messages[2]), "first reply");
    assert_eq!(message_text(&loaded.messages[3]), "next question");
    assert_eq!(message_text(&loaded.messages[4]), "resumed reply");

    let requests = second_model.stream_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages.len(), 4);
    assert!(message_text(&requests[0].messages[1]).contains("remember @note.txt"));

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn session_replay_handles_compaction_prune_and_clear() {
    let dir = temp_dir("replay_ops");
    let session_root = dir.join("sessions");
    let model = MockModel::new(vec![
        MockStep::Stream(final_chunks("a1")),
        MockStep::Stream(final_chunks("a2")),
        MockStep::Complete("condensed history".into()),
    ]);
    let mut config = config_for(&dir);
    config.persist_session = true;
    config.session_dir = Some(session_root.clone());
    config.keep_recent_messages = 2;
    let mut agent = Agent::with_model(model, config.clone(), ToolRegistry::new()).unwrap();
    let session_id = agent.session_id().unwrap().to_string();

    agent.run("q1").await.unwrap();
    agent.run("q2").await.unwrap();
    agent.compact_now().await.unwrap();

    let mut resumed = Agent::resume_with_model(
        agent.model().clone(),
        config.clone(),
        ToolRegistry::new(),
        &agent_session_path(&agent),
    )
    .unwrap();
    assert_eq!(resumed.session_id(), Some(session_id.as_str()));
    assert_eq!(resumed.messages().len(), 4);
    assert!(message_text(&resumed.messages()[1]).contains("condensed history"));
    assert_eq!(message_text(&resumed.messages()[2]), "q2");

    resumed.clear_history().unwrap();
    let path = agent_session_path(&resumed);
    let cleared = SessionStore::load(&path).unwrap();
    assert_eq!(cleared.messages.len(), 1);

    std::fs::remove_dir_all(dir).ok();
}

fn agent_session_path(agent: &Agent) -> PathBuf {
    let root = agent.config.session_dir.as_deref().unwrap();
    session_dir_in(root, agent.working_dir()).join(format!("{}.jsonl", agent.session_id().unwrap()))
}
