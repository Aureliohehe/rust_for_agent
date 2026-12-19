use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agentloom::{
    agent::{Agent, AgentConfig, AgentEvent},
    cancel::{CancellationToken, CancelledError},
    cli::{PendingApproval, channel_approver, run_repl_loop},
    llm::model::ChatModel,
    tools::{
        ApprovalDecision, PermissionMode, PermissionRule, RuleEffect, ToolApprover, ToolContext,
        ToolPermission, ToolRegistry,
    },
};
use async_openai::{
    error::OpenAIError,
    types::chat::{
        ChatChoiceStream, ChatCompletionMessageToolCallChunk, ChatCompletionRequestMessage,
        ChatCompletionStreamResponseDelta, CreateChatCompletionRequest,
        CreateChatCompletionResponse, CreateChatCompletionStreamResponse, FinishReason,
        FunctionCallStream,
    },
};
use futures::{FutureExt, StreamExt, future::BoxFuture, stream};
use serde_json::json;
use tokio::io::AsyncWrite;

struct MockModel {
    steps: Mutex<VecDeque<Vec<CreateChatCompletionStreamResponse>>>,
}

impl MockModel {
    fn new(steps: Vec<Vec<CreateChatCompletionStreamResponse>>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
        })
    }
}

impl ChatModel for MockModel {
    fn create(
        &self,
        _request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>> {
        async { unimplemented!("create is not used in MockModel") }.boxed()
    }

    fn create_stream(
        &self,
        _request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<async_openai::types::chat::ChatCompletionResponseStream, OpenAIError>>
    {
        let step = self.steps.lock().unwrap().pop_front();
        async move {
            let chunks = step.expect("missing mock step");
            Ok(Box::pin(stream::iter(chunks.into_iter().map(Ok)))
                as async_openai::types::chat::ChatCompletionResponseStream)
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

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ai_tier1_{tag}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config_for(dir: &Path) -> AgentConfig {
    AgentConfig {
        working_dir: dir.to_path_buf(),
        retry_times: 1,
        ..AgentConfig::new("mock")
    }
}

async fn run_registry_tool(
    registry: &ToolRegistry,
    ctx: &ToolContext,
    name: &str,
    args: serde_json::Value,
) -> agentloom::tools::ToolOutput {
    registry.execute(name, args, ctx).await
}

#[tokio::test]
async fn grep_searches_contents_with_filters_and_context() {
    let dir = temp_dir("grep");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("target")).unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        "line one\npub struct Agent;\nline three\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/note.txt"), "agent in txt\n").unwrap();
    std::fs::write(dir.join("target/gen.rs"), "pub struct Agent;\n").unwrap();
    std::fs::write(dir.join(".secret"), "agent secret\n").unwrap();

    let registry = ToolRegistry::new().with_builtin_tools();
    let ctx = ToolContext::new(&dir, PermissionMode::Auto);

    let out = run_registry_tool(
        &registry,
        &ctx,
        "Grep",
        json!({"pattern": "agent", "ignore_case": true, "include": "*.rs", "context_lines": 1}),
    )
    .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("src/lib.rs:2:pub struct Agent;"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("src/lib.rs-1-line one"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("src/lib.rs-3-line three"),
        "{}",
        out.content
    );
    assert!(!out.content.contains("note.txt"));
    assert!(!out.content.contains("target"));
    assert!(!out.content.contains(".secret"));

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn edit_requires_read_detects_external_changes_and_returns_diff() {
    let dir = temp_dir("edit");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello world\nfoo bar\n").unwrap();

    let registry = ToolRegistry::new().with_builtin_tools();
    let ctx = ToolContext::new(&dir, PermissionMode::Auto);

    let blind = run_registry_tool(
        &registry,
        &ctx,
        "Edit",
        json!({"file_path": "a.txt", "old_string": "hello", "new_string": "hi"}),
    )
    .await;
    assert!(blind.is_error);
    assert!(
        blind.content.contains("has not been read yet"),
        "{}",
        blind.content
    );

    let read = run_registry_tool(&registry, &ctx, "Read", json!({"file_path": "a.txt"})).await;
    assert!(!read.is_error);

    let edited = run_registry_tool(
        &registry,
        &ctx,
        "Edit",
        json!({"file_path": "a.txt", "old_string": "hello", "new_string": "hi"}),
    )
    .await;
    assert!(!edited.is_error, "{}", edited.content);
    assert!(
        edited.content.contains("-hello world"),
        "{}",
        edited.content
    );
    assert!(edited.content.contains("+hi world"), "{}", edited.content);

    tokio::time::sleep(Duration::from_millis(20)).await;
    std::fs::write(&file, "externally changed\nfoo bar\n").unwrap();

    let stale = run_registry_tool(
        &registry,
        &ctx,
        "Edit",
        json!({"file_path": "a.txt", "old_string": "foo", "new_string": "baz"}),
    )
    .await;
    assert!(stale.is_error);
    assert!(
        stale.content.contains("modified since it was last read"),
        "{}",
        stale.content
    );

    let blind_write = run_registry_tool(
        &registry,
        &ctx,
        "Write",
        json!({"file_path": "b.txt", "content": "first"}),
    )
    .await;
    assert!(!blind_write.is_error);
    let overwrite_unread = run_registry_tool(
        &registry,
        &ctx,
        "Write",
        json!({"file_path": "a.txt", "content": "overwrite"}),
    )
    .await;
    assert!(overwrite_unread.is_error);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn permission_rules_and_approver_control_execution() {
    let dir = temp_dir("perm");
    let ctx = ToolContext::new(&dir, PermissionMode::Auto);
    let registry = ToolRegistry::new().with_builtin_tools();

    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let prompts_clone = prompts.clone();
    ctx.set_approver(Some(ToolApprover::new(move |req| {
        let prompts = prompts_clone.clone();
        async move {
            prompts.lock().unwrap().push(req.target.clone());
            if req.target.contains("deny-me") {
                ApprovalDecision::Deny
            } else {
                ApprovalDecision::AllowAlways
            }
        }
    })));

    ctx.add_permission_rule(PermissionRule::new(
        RuleEffect::Deny,
        "Bash",
        Some("echo blocked*".into()),
    ));

    let allowed = run_registry_tool(
        &registry,
        &ctx,
        "Bash",
        json!({"command": "echo once-and-always"}),
    )
    .await;
    assert!(!allowed.is_error, "{}", allowed.content);

    let second = run_registry_tool(
        &registry,
        &ctx,
        "Bash",
        json!({"command": "echo once-and-always"}),
    )
    .await;
    assert!(!second.is_error);

    let denied =
        run_registry_tool(&registry, &ctx, "Bash", json!({"command": "echo deny-me"})).await;
    assert!(denied.is_error);
    assert!(denied.content.contains("denied"), "{}", denied.content);

    let blocked = run_registry_tool(
        &registry,
        &ctx,
        "Bash",
        json!({"command": "echo blocked now"}),
    )
    .await;
    assert!(blocked.is_error);
    assert!(
        blocked.content.contains("Denied by permission rule"),
        "{}",
        blocked.content
    );

    let asked = prompts.lock().unwrap().clone();
    assert_eq!(asked, vec!["echo once-and-always", "echo deny-me"]);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn cancellation_interrupts_slow_tool_and_keeps_history_valid() {
    let dir = temp_dir("cancel");
    let mut tools = ToolRegistry::new();
    tools.register(agentloom::tools::TypedTool::new(
        "Slow",
        "Sleeps for a long time",
        ToolPermission::ReadOnly,
        |_p: serde_json::Value, _ctx| async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok("done".to_string())
        },
    ));

    let model = MockModel::new(vec![tool_call_chunks("s1", "Slow", "{}")]);
    let mut agent = Agent::with_model(model, config_for(&dir), tools).unwrap();
    let token = CancellationToken::new();
    let cancel_clone = token.clone();

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel_clone.cancel();
    });

    let start = std::time::Instant::now();
    let mut saw_cancel = false;
    {
        let stream = agent.run_stream_with_cancel("run slow", token);
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            if let Err(err) = event {
                assert!(err.downcast_ref::<CancelledError>().is_some());
                saw_cancel = true;
            }
        }
    }
    assert!(saw_cancel);
    assert!(start.elapsed() < Duration::from_secs(3));

    let tool_results = agent
        .messages()
        .iter()
        .filter(|m| matches!(m, ChatCompletionRequestMessage::Tool(_)))
        .count();
    assert_eq!(tool_results, 1);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn cancellation_during_streaming_preserves_partial_text() {
    let dir = temp_dir("cancel_stream");
    let token = CancellationToken::new();
    let cancel_in_stream = token.clone();

    struct PendingModel {
        token: CancellationToken,
    }
    impl ChatModel for PendingModel {
        fn create(
            &self,
            _r: CreateChatCompletionRequest,
        ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>> {
            async { unimplemented!("create is not used in PendingModel") }.boxed()
        }
        fn create_stream(
            &self,
            _r: CreateChatCompletionRequest,
        ) -> BoxFuture<
            '_,
            Result<async_openai::types::chat::ChatCompletionResponseStream, OpenAIError>,
        > {
            let token = self.token.clone();
            async move {
                let first = stream::iter(vec![Ok(text_chunk("partial answer"))]);
                let tail = stream::once(async move {
                    token.cancel();
                    std::future::pending::<Result<CreateChatCompletionStreamResponse, OpenAIError>>(
                    )
                    .await
                });
                Ok(Box::pin(first.chain(tail))
                    as async_openai::types::chat::ChatCompletionResponseStream)
            }
            .boxed()
        }
    }

    let mut agent = Agent::with_model(
        Arc::new(PendingModel {
            token: cancel_in_stream,
        }),
        config_for(&dir),
        ToolRegistry::new(),
    )
    .unwrap();

    let mut text = String::new();
    {
        let stream = agent.run_stream_with_cancel("hi", token);
        futures::pin_mut!(stream);
        while let Some(ev) = stream.next().await {
            match ev {
                Ok(AgentEvent::TextDelta(t)) => text.push_str(&t),
                Err(e) => {
                    assert!(e.downcast_ref::<CancelledError>().is_some());
                    break;
                }
                _ => {}
            }
        }
    }
    assert_eq!(text, "partial answer");
    assert_eq!(agent.messages().len(), 3);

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

async fn timeout_join(task: tokio::task::JoinHandle<anyhow::Result<()>>) {
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("REPL did not finish in time")
        .unwrap()
        .unwrap();
}

async fn wait_for_output(buf: &SharedBuffer, needle: &str) {
    for _ in 0..100 {
        if buf.text().contains(needle) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for '{needle}' in:\n{}", buf.text());
}

#[tokio::test]
async fn repl_handles_commands_chat_and_interactive_approval() {
    let dir = temp_dir("repl");
    let model = MockModel::new(vec![
        final_chunks("2 + 2 = 4"),
        tool_call_chunks("b1", "Bash", r#"{"command":"echo approved-run"}"#),
        final_chunks("Command finished."),
    ]);
    let tools = ToolRegistry::new().with_builtin_tools();
    let mut agent = Agent::with_model(model, config_for(&dir), tools).unwrap();

    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    let (approval_tx, approval_rx) = tokio::sync::mpsc::unbounded_channel::<PendingApproval>();
    agent.set_approver(Some(channel_approver(approval_tx)));
    let out = SharedBuffer::default();

    let task = tokio::spawn(run_repl_loop(agent, input_rx, approval_rx, out.clone()));

    input_tx.send("/status".into()).unwrap();
    input_tx.send("what is 2+2?".into()).unwrap();
    wait_for_output(&out, "2 + 2 = 4").await;

    input_tx.send("run echo".into()).unwrap();
    wait_for_output(&out, "[approval required]").await;
    input_tx.send("y".into()).unwrap();
    wait_for_output(&out, "Command finished.").await;

    input_tx.send("/clear".into()).unwrap();
    input_tx.send("/exit".into()).unwrap();

    task.await.unwrap().unwrap();
    let output = out.text();
    assert!(output.contains("Mode: Auto"), "{output}");
    assert!(output.contains("[approval required]"), "{output}");
    assert!(output.contains("approved-run"), "{output}");
    assert!(output.contains("[conversation cleared]"), "{output}");
    assert!(output.contains("Goodbye."), "{output}");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn repl_slash_model_permissions_and_compact() {
    let dir = temp_dir("repl_cmds");
    let model = MockModel::new(vec![final_chunks("hi")]);
    let agent = Agent::with_model(model, config_for(&dir), ToolRegistry::new()).unwrap();

    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_approval_tx, approval_rx) = tokio::sync::mpsc::unbounded_channel();
    let out = SharedBuffer::default();

    input_tx.send("/model new-model".into()).unwrap();
    input_tx.send("/permissions read_only".into()).unwrap();
    input_tx.send("/tools".into()).unwrap();
    input_tx.send("/compact".into()).unwrap();
    input_tx.send("hello".into()).unwrap();
    input_tx.send("/exit".into()).unwrap();

    let task = tokio::spawn(run_repl_loop(agent, input_rx, approval_rx, out.clone()));
    timeout_join(task).await;

    let output = out.text();
    assert!(output.contains("[model set to new-model]"), "{output}");
    assert!(
        output.contains("[permission mode set to ReadOnly]"),
        "{output}"
    );
    assert!(
        output.contains("[not enough history to compact]"),
        "{output}"
    );
    assert!(output.contains("hi"), "{output}");
    assert!(output.contains("Goodbye."), "{output}");

    std::fs::remove_dir_all(dir).ok();
}
