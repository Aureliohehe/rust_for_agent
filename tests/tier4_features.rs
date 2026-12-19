use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use agentloom::{
    agent::{
        Agent, AgentConfig, AgentEvent,
        history::{ConversationHistory, estimate_text_tokens},
    },
    cli::run_repl_loop,
    llm::{
        model::{ChatModel, ModelStream, ModelStreamChunk, OpenAiModel},
        retry::is_context_overflow,
    },
    tools::{PermissionMode, ToolPermission, ToolRegistry, TypedTool},
};
use async_openai::{
    Client,
    config::OpenAIConfig,
    error::OpenAIError,
    types::chat::{
        ChatChoiceStream, ChatCompletionMessageToolCallChunk, ChatCompletionRequestMessage,
        ChatCompletionStreamResponseDelta, ChatCompletionTools, CompletionUsage,
        CreateChatCompletionRequest, CreateChatCompletionResponse,
        CreateChatCompletionStreamResponse, FinishReason, FunctionCallStream,
    },
};
use futures::{FutureExt, StreamExt, future::BoxFuture, stream};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
};

enum MockStep {
    Stream(Vec<ModelStreamChunk>),
}

#[derive(Default)]
struct MockModel {
    steps: Mutex<VecDeque<MockStep>>,
    stream_requests: Mutex<Vec<CreateChatCompletionRequest>>,
}

impl MockModel {
    fn new(steps: Vec<MockStep>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            stream_requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<CreateChatCompletionRequest> {
        self.stream_requests.lock().unwrap().clone()
    }
}

impl ChatModel for MockModel {
    fn create(
        &self,
        _request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>> {
        async { unimplemented!("create is not used in Tier 4 MockModel") }.boxed()
    }

    fn create_stream(
        &self,
        _request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<async_openai::types::chat::ChatCompletionResponseStream, OpenAIError>>
    {
        async { unimplemented!("use create_stream_events") }.boxed()
    }

    fn create_stream_events(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<ModelStream, OpenAIError>> {
        self.stream_requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front();
        async move {
            let Some(MockStep::Stream(chunks)) = step else {
                panic!("missing mock stream step");
            };
            Ok(Box::pin(stream::iter(chunks.into_iter().map(Ok))) as ModelStream)
        }
        .boxed()
    }
}

fn text_chunk(text: &str) -> ModelStreamChunk {
    chunk(Some(text), None, None, None, None)
}

fn chunk(
    content: Option<&str>,
    tool_calls: Option<Vec<ChatCompletionMessageToolCallChunk>>,
    finish: Option<FinishReason>,
    reasoning: Option<&str>,
    usage: Option<CompletionUsage>,
) -> ModelStreamChunk {
    #[allow(deprecated)]
    ModelStreamChunk {
        response: CreateChatCompletionStreamResponse {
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
            usage,
        },
        reasoning: reasoning.map(str::to_string),
    }
}

fn tool_call_chunks(id: &str, name: &str, args: &str) -> Vec<ModelStreamChunk> {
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
            None,
            None,
        ),
        chunk(None, None, Some(FinishReason::ToolCalls), None, None),
    ]
}

fn final_chunks(text: &str) -> Vec<ModelStreamChunk> {
    vec![
        text_chunk(text),
        chunk(None, None, Some(FinishReason::Stop), None, None),
    ]
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("ai_tier4_{tag}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config_for(dir: &Path) -> AgentConfig {
    AgentConfig {
        working_dir: dir.to_path_buf(),
        retry_times: 1,
        load_memory: false,
        load_skills: false,
        load_mcp: false,
        tool_search_threshold: 0,
        ..AgentConfig::new("mock")
    }
}

fn tool_names(req: &CreateChatCompletionRequest) -> Vec<String> {
    req.tools
        .as_ref()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| {
                    let ChatCompletionTools::Function(f) = t else {
                        return None;
                    };
                    Some(f.function.name.clone())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn system_prompt_text(req: &CreateChatCompletionRequest) -> String {
    match req.messages.first() {
        Some(ChatCompletionRequestMessage::System(s)) => match serde_json::to_value(&s.content) {
            Ok(Value::String(text)) => text,
            _ => String::new(),
        },
        _ => String::new(),
    }
}

async fn run_collect(agent: &mut Agent, prompt: &str) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    let mut stream = Box::pin(agent.run_stream(prompt));
    while let Some(item) = stream.next().await {
        events.push(item.expect("agent stream should succeed"));
    }
    events
}

async fn spawn_http_server<F, Fut>(handler: F) -> String
where
    F: Fn(String, String) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = (u16, Vec<(String, String)>, String)> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let mut read = 0usize;
                let header_end = loop {
                    if read >= buf.len() {
                        buf.resize(buf.len() * 2, 0);
                    }
                    let n = match socket.read(&mut buf[read..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    read += n;
                    if let Some(pos) = buf[..read].windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let content_len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while read < header_end + content_len {
                    let n = match socket.read(&mut buf[read..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    read += n;
                }
                let body = String::from_utf8_lossy(&buf[header_end..read]).into_owned();
                let (status, extra_headers, resp_body) = handler(head, body).await;
                let reason = match status {
                    200 => "OK",
                    202 => "Accepted",
                    400 => "Bad Request",
                    _ => "Status",
                };
                let mut resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp_body.len()
                );
                for (k, v) in extra_headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("\r\n");
                resp.push_str(&resp_body);
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn reasoning_events_and_usage_calibration() {
    let dir = temp_dir("reasoning");
    let usage = CompletionUsage {
        prompt_tokens: 500,
        completion_tokens: 20,
        total_tokens: 520,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    };
    let model = MockModel::new(vec![MockStep::Stream(vec![
        chunk(Some("Hello"), None, None, Some("thinking part 1..."), None),
        chunk(
            Some(" world"),
            None,
            Some(FinishReason::Stop),
            Some(" part 2"),
            Some(usage),
        ),
    ])]);
    let mut agent = Agent::with_model(
        model,
        config_for(&dir),
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();

    let events = run_collect(&mut agent, "hi").await;
    let reasoning: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ReasoningDelta(s) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, vec!["thinking part 1...", " part 2"]);
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Done { final_text, .. } if final_text == "Hello world"
    )));
    let raw_estimate: usize = agent
        .messages()
        .iter()
        .map(|m| serde_json::to_string(m).unwrap().len() / 4)
        .sum();
    let calibrated = agent.estimated_tokens();
    assert!(
        calibrated >= 500,
        "calibrated={calibrated} raw={raw_estimate}"
    );
    assert!(
        calibrated < 700,
        "calibrated should stay near real prompt tokens: {calibrated}"
    );

    let mut history = ConversationHistory::new("system").unwrap();
    history.observe_prompt_tokens(1000);
    assert_eq!(history.estimated_tokens(), 1000);
    history.push_user("你好世界").unwrap();
    assert!(history.estimated_tokens() > 1000);
    assert!(estimate_text_tokens("你好世界") > estimate_text_tokens("abcd"));

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn openai_sse_stream_parses_reasoning_and_vendor_overflow() {
    let base = spawn_http_server(|head, _body| async move {
        if head.starts_with("POST /overflow") {
            return (
                400,
                vec![("Content-Type".into(), "application/json".into())],
                json!({"error": {"message": "input length exceeds the maximum context window", "type": "invalid_request_error"}}).to_string(),
            );
        }
        let sse = concat!(
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"mock\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"pondering\",\"content\":\"Hi\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        (
            200,
            vec![("Content-Type".into(), "text/event-stream".into())],
            sse.to_string(),
        )
    })
    .await;

    let client = Client::with_config(
        OpenAIConfig::new()
            .with_api_base(&base)
            .with_api_key("test"),
    );
    let model = OpenAiModel::new(client);
    let req = CreateChatCompletionRequest {
        model: "mock".into(),
        messages: vec![],
        stream: Some(true),
        ..Default::default()
    };
    let mut stream = model.create_stream_events(req).await.unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first.reasoning.as_deref(), Some("pondering"));
    assert_eq!(
        first.response.choices[0].delta.content.as_deref(),
        Some("Hi")
    );

    let overflow_client = Client::with_config(
        OpenAIConfig::new()
            .with_api_base(format!("{base}/overflow"))
            .with_api_key("test"),
    );
    let overflow_model = OpenAiModel::new(overflow_client);
    let err = match overflow_model
        .create_stream_events(CreateChatCompletionRequest {
            model: "mock".into(),
            messages: vec![],
            stream: Some(true),
            ..Default::default()
        })
        .await
    {
        Ok(_) => panic!("expected overflow error"),
        Err(e) => anyhow::Error::from(e),
    };
    assert!(is_context_overflow(&err), "{err:#}");
}

#[tokio::test]
async fn grep_supports_regex_and_rejects_invalid_patterns() {
    let dir = temp_dir("grep_regex");
    std::fs::write(dir.join("a.rs"), "fn main() {}\nlet x = 42;\n").unwrap();
    let tools = ToolRegistry::new().with_builtin_tools();
    let ctx = agentloom::tools::ToolContext::new(&dir, PermissionMode::Auto);

    let out = tools
        .execute(
            "Grep",
            json!({"pattern": "fn\\s+main|x\\s*=\\s*\\d+"}),
            &ctx,
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("a.rs:1:fn main() {}"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("a.rs:2:let x = 42;"),
        "{}",
        out.content
    );

    let bad = tools
        .execute("Grep", json!({"pattern": "[unclosed"}), &ctx)
        .await;
    assert!(bad.is_error);
    assert!(bad.content.contains("Invalid regex"), "{}", bad.content);

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn persistent_shell_and_background_bash_work_via_registry() {
    let dir = temp_dir("shell_bg");
    std::fs::create_dir_all(dir.join("nested")).unwrap();
    let tools = ToolRegistry::new().with_builtin_tools();
    let ctx = agentloom::tools::ToolContext::new(&dir, PermissionMode::Auto);

    let first = tools
        .execute("Bash", json!({"command": "cd nested"}), &ctx)
        .await;
    assert!(!first.is_error, "{}", first.content);
    let pwd_cmd = if cfg!(windows) { "cd" } else { "pwd" };
    let second = tools
        .execute("Bash", json!({"command": pwd_cmd}), &ctx)
        .await;
    assert!(second.content.contains("nested"), "{}", second.content);

    let bg = tools
        .execute(
            "Bash",
            json!({"command": "echo bg-tier4-ok", "run_in_background": true}),
            &ctx,
        )
        .await;
    assert!(!bg.is_error, "{}", bg.content);
    let bash_id = bg
        .content
        .split('\'')
        .nth(1)
        .expect("bash id in quotes")
        .to_string();
    let output = tools
        .execute(
            "BashOutput",
            json!({"bash_id": bash_id, "block": true, "timeout_ms": 5000}),
            &ctx,
        )
        .await;
    assert!(output.content.contains("bg-tier4-ok"), "{}", output.content);
    assert!(output.content.contains("completed"), "{}", output.content);

    let kill = tools
        .execute("KillShell", json!({"bash_id": bash_id}), &ctx)
        .await;
    assert!(
        kill.content.contains("already finished"),
        "{}",
        kill.content
    );

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn checkpoints_rewind_restores_edits_new_files_and_history() {
    let dir = temp_dir("rewind");
    std::fs::write(dir.join("a.txt"), "original").unwrap();

    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks("r1", "Read", r#"{"file_path":"a.txt"}"#)),
        MockStep::Stream(tool_call_chunks(
            "e1",
            "Edit",
            r#"{"file_path":"a.txt","old_string":"original","new_string":"v1"}"#,
        )),
        MockStep::Stream(final_chunks("turn 1 done")),
        MockStep::Stream(tool_call_chunks(
            "w1",
            "Write",
            r#"{"file_path":"a.txt","content":"v2"}"#,
        )),
        MockStep::Stream(tool_call_chunks(
            "w2",
            "Write",
            r#"{"file_path":"b.txt","content":"new file"}"#,
        )),
        MockStep::Stream(final_chunks("turn 2 done")),
    ]);
    let mut agent = Agent::with_model(
        model,
        config_for(&dir),
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();

    run_collect(&mut agent, "edit a.txt to v1").await;
    let a_path = agent.working_dir().join("a.txt");
    let b_path = agent.working_dir().join("b.txt");
    assert_eq!(std::fs::read_to_string(&a_path).unwrap(), "v1");

    run_collect(&mut agent, "overwrite a.txt and create b.txt").await;
    assert_eq!(std::fs::read_to_string(&a_path).unwrap(), "v2");
    assert!(b_path.exists());
    assert_eq!(agent.checkpoints().len(), 2);
    let after_two_turns = agent.messages().len();

    let outcome1 = agent.rewind(1).unwrap();
    assert_eq!(outcome1.steps, 1);
    assert_eq!(std::fs::read_to_string(&a_path).unwrap(), "v1");
    assert!(
        !b_path.exists(),
        "rewind should delete files created in rewound turn"
    );
    assert!(agent.messages().len() < after_two_turns);

    agent.rewind(1).unwrap();
    assert_eq!(std::fs::read_to_string(&a_path).unwrap(), "original");
    assert_eq!(agent.messages().len(), 1);
    assert!(agent.checkpoints().is_empty());

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn lifecycle_hooks_block_tools_prompts_and_stop() {
    let dir = temp_dir("hooks");
    std::fs::create_dir_all(dir.join(".claude")).unwrap();
    let hook_script = r#"
import sys, json, os
data = json.load(sys.stdin)
event = data.get("hook_event_name")
if event == "PreToolUse":
    cmd = data.get("tool_input", {}).get("command", "")
    if "forbidden" in cmd:
        sys.stderr.write("blocked dangerous command by hook")
        sys.exit(2)
elif event == "PostToolUse":
    print(json.dumps({"hookSpecificOutput": {"additionalContext": "post-hook-note"}}))
elif event == "UserPromptSubmit":
    if "block-me" in data.get("prompt", ""):
        sys.stderr.write("prompt rejected by hook")
        sys.exit(2)
    print(json.dumps({"hookSpecificOutput": {"additionalContext": "extra-prompt-context"}}))
elif event == "Stop":
    flag = os.path.join(os.getcwd(), "stop_once.flag")
    if not os.path.exists(flag):
        open(flag, "w").write("1")
        sys.stderr.write("keep working once")
        sys.exit(2)
"#;
    std::fs::write(dir.join("hook.py"), hook_script).unwrap();
    std::fs::write(
        dir.join(".claude/settings.json"),
        json!({
            "hooks": {
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "python hook.py"}]}],
                "PostToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "python hook.py"}]}],
                "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "python hook.py"}]}],
                "Stop": [{"hooks": [{"type": "command", "command": "python hook.py"}]}],
            }
        })
        .to_string(),
    )
    .unwrap();

    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "b1",
            "Bash",
            r#"{"command":"echo forbidden"}"#,
        )),
        MockStep::Stream(final_chunks("first stop attempt")),
        MockStep::Stream(final_chunks("continued after stop hook")),
    ]);
    let mut agent = Agent::with_model(
        model.clone(),
        config_for(&dir),
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();
    assert!(!agent.hooks().is_empty());

    let blocked_err = agent.run("block-me now").await.unwrap_err();
    assert!(
        format!("{blocked_err:#}").contains("prompt rejected by hook"),
        "{blocked_err:#}"
    );

    let result = agent.run("run the forbidden command").await.unwrap();
    assert_eq!(result.final_text, "continued after stop hook");
    assert_eq!(
        result.turns, 3,
        "Stop hook should force one continuation turn after the tool turn"
    );
    let stop_feedback = result.messages.iter().any(|m| {
        serde_json::to_string(m)
            .unwrap()
            .contains("keep working once")
    });
    assert!(
        stop_feedback,
        "Stop hook feedback should be appended to history"
    );

    let requests = model.requests();
    let first_user = requests[0]
        .messages
        .iter()
        .find(|m| matches!(m, ChatCompletionRequestMessage::User(_)))
        .unwrap();
    assert!(
        serde_json::to_string(first_user)
            .unwrap()
            .contains("extra-prompt-context")
    );

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn mcp_streamable_http_connects_lists_and_calls_tools() {
    let seen_session = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen_clone = seen_session.clone();
    let base = spawn_http_server(move |head, body| {
        let seen = seen_clone.clone();
        async move {
            let has_session = head
                .lines()
                .any(|l| l.to_ascii_lowercase().starts_with("mcp-session-id: sess-42"));
            seen.lock().unwrap().push(has_session);
            let req: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "initialize" => (
                    200,
                    vec![
                        ("Content-Type".into(), "application/json".into()),
                        ("Mcp-Session-Id".into(), "sess-42".into()),
                    ],
                    json!({"jsonrpc":"2.0","id":req["id"],"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"http-mock","version":"1.0"}}}).to_string(),
                ),
                "notifications/initialized" => (202, vec![], String::new()),
                "tools/list" => {
                    let sse = format!(
                        "event: message\ndata: {}\n\n",
                        json!({"jsonrpc":"2.0","id":req["id"],"result":{"tools":[{"name":"ping","description":"Ping over HTTP","inputSchema":{"type":"object","properties":{}}}]}})
                    );
                    (200, vec![("Content-Type".into(), "text/event-stream".into())], sse)
                }
                "tools/call" => (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    json!({"jsonrpc":"2.0","id":req["id"],"result":{"content":[{"type":"text","text":"pong-http"}]}}).to_string(),
                ),
                _ => (400, vec![], "unknown".into()),
            }
        }
    })
    .await;

    let dir = temp_dir("mcp_http");
    std::fs::write(
        dir.join(".mcp.json"),
        json!({"mcpServers": {"web": {"url": format!("{base}/mcp"), "headers": {"X-Test": "1"}}}})
            .to_string(),
    )
    .unwrap();
    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks("m1", "mcp__web__ping", "{}")),
        MockStep::Stream(final_chunks("http mcp ok")),
    ]);
    let mut config = config_for(&dir);
    config.load_mcp = true;
    config.reload_mcp_configs();
    let mut agent =
        Agent::with_model(model, config, ToolRegistry::new().with_builtin_tools()).unwrap();
    let statuses = agent.connect_configured_mcp().await;
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].connected, "{:?}", statuses[0].error);
    assert_eq!(statuses[0].tool_count, 1, "statuses={statuses:?}");

    let events = run_collect(&mut agent, "call ping").await;
    let tool_ok = events.iter().any(|e| {
        matches!(e, AgentEvent::ToolResult { name, output, .. } if name == "mcp__web__ping" && !output.is_error && output.content.contains("pong-http"))
    });
    assert!(tool_ok, "events: {events:#?}");
    let sessions = seen_session.lock().unwrap();
    assert_eq!(sessions.len(), 4);
    assert!(!sessions[0]);
    assert!(sessions[1..].iter().all(|s| *s));

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn tool_search_defers_mcp_tools_and_activates_on_demand() {
    let dir = temp_dir("tool_search");
    let mut tools = ToolRegistry::new().with_builtin_tools();
    for name in ["alpha", "beta"] {
        let tool_name = format!("mcp__srv__{name}");
        tools.register(TypedTool::new(
            tool_name.clone(),
            format!("Deferred {name} capability"),
            ToolPermission::ReadOnly,
            move |_p: Value, _ctx| {
                let label = name.to_string();
                async move { Ok(format!("ran-{label}")) }
            },
        ));
    }
    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "ts1",
            "ToolSearch",
            r#"{"query":"select:mcp__srv__alpha"}"#,
        )),
        MockStep::Stream(tool_call_chunks("call1", "mcp__srv__alpha", "{}")),
        MockStep::Stream(final_chunks("activated")),
    ]);
    let mut config = config_for(&dir);
    config.tool_search_threshold = 5;
    let mut agent = Agent::with_model(model.clone(), config, tools).unwrap();

    let result = agent.run("use alpha").await.unwrap();
    assert_eq!(result.final_text, "activated");
    let reqs = model.requests();
    let first_tools = tool_names(&reqs[0]);
    assert!(first_tools.contains(&"ToolSearch".to_string()));
    assert!(first_tools.contains(&"Read".to_string()));
    assert!(!first_tools.contains(&"mcp__srv__alpha".to_string()));
    assert!(!first_tools.contains(&"mcp__srv__beta".to_string()));

    let second_tools = tool_names(&reqs[1]);
    assert!(second_tools.contains(&"mcp__srv__alpha".to_string()));
    assert!(!second_tools.contains(&"mcp__srv__beta".to_string()));
    assert!(system_prompt_text(&reqs[0]).contains("<tool-search>"));

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn custom_agents_and_commands_are_discovered_and_used() {
    let dir = temp_dir("custom_ext");
    std::fs::create_dir_all(dir.join(".claude/agents")).unwrap();
    std::fs::create_dir_all(dir.join(".claude/commands")).unwrap();
    std::fs::write(
        dir.join(".claude/agents/reviewer.md"),
        "---\nname: reviewer\ndescription: Strict code reviewer\ntools: Read, Grep\n---\nYou are a strict reviewer.",
    )
    .unwrap();
    std::fs::write(
        dir.join(".claude/commands/explain.md"),
        "---\ndescription: Explain code\nargument-hint: <path>\n---\nExplain $ARGUMENTS clearly.",
    )
    .unwrap();

    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "t1",
            "Task",
            r#"{"description":"review","prompt":"check code","subagent_type":"reviewer"}"#,
        )),
        MockStep::Stream(final_chunks("subagent reviewed")),
        MockStep::Stream(final_chunks("main done")),
    ]);
    let mut tools = ToolRegistry::new().with_builtin_tools();
    tools.register(agentloom::agent::subagent::SubagentTool::new(
        model.clone(),
        config_for(&dir),
        tools.clone(),
    ));
    let mut agent = Agent::with_model(model.clone(), config_for(&dir), tools).unwrap();
    assert_eq!(agent.custom_agents().agents.len(), 1);
    assert_eq!(agent.custom_commands().commands.len(), 1);
    assert_eq!(
        agent
            .expand_custom_command("/explain src/lib.rs")
            .as_deref(),
        Some("Explain src/lib.rs clearly.")
    );
    assert_eq!(agent.expand_custom_command("/unknown"), None);

    let result = agent.run("/explain src/lib.rs").await.unwrap();
    assert_eq!(result.final_text, "main done");
    let reqs = model.requests();
    assert_eq!(reqs.len(), 3);
    assert!(system_prompt_text(&reqs[0]).contains("<available-subagents>"));
    assert!(system_prompt_text(&reqs[0]).contains("Strict code reviewer"));
    assert!(reqs[0].messages.iter().any(|m| {
        serde_json::to_string(m)
            .unwrap()
            .contains("Explain src/lib.rs clearly.")
    }));
    assert!(system_prompt_text(&reqs[1]).starts_with("You are a strict reviewer."));
    assert_eq!(
        tool_names(&reqs[1]),
        vec!["Grep".to_string(), "Read".to_string()]
    );

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn repl_integrates_custom_commands_and_rewind() {
    let dir = temp_dir("repl_t4");
    std::fs::create_dir_all(dir.join(".claude/commands")).unwrap();
    std::fs::write(
        dir.join(".claude/commands/hello.md"),
        "---\ndescription: Say hello\n---\nSay hello to $ARGUMENTS",
    )
    .unwrap();
    let model = MockModel::new(vec![
        MockStep::Stream(final_chunks("hello rust")),
        MockStep::Stream(final_chunks("general kenobi")),
    ]);
    let agent = Agent::with_model(
        model.clone(),
        config_for(&dir),
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();

    let (line_tx, line_rx) = mpsc::unbounded_channel::<String>();
    let (_approval_tx, approval_rx) = mpsc::unbounded_channel();
    let feeder = tokio::spawn(async move {
        for line in ["warmup", "/hello there", "/rewind", "/exit"] {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if line_tx.send(line.to_string()).is_err() {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    });

    let mut out_buf = Vec::new();
    run_repl_loop(agent, line_rx, approval_rx, &mut out_buf)
        .await
        .unwrap();
    feeder.await.unwrap();
    let text = String::from_utf8_lossy(&out_buf);
    assert!(text.contains("hello rust"), "{text}");
    assert!(text.contains("general kenobi"), "{text}");
    assert!(
        text.contains("rewound 1 checkpoint(s) | 3 message(s) remaining"),
        "{text}"
    );
    let reqs = model.requests();
    assert!(reqs[1].messages.iter().any(|m| {
        serde_json::to_string(m)
            .unwrap()
            .contains("Say hello to there")
    }));

    std::fs::remove_dir_all(dir).ok();
}
