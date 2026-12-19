use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use agentloom::{
    agent::{Agent, AgentConfig, subagent::SubagentTool},
    cli::{PendingApproval, channel_approver, run_repl_loop},
    llm::model::ChatModel,
    mcp::load_mcp_configs,
    tools::{ApprovalDecision, PermissionMode, ToolApprover, ToolRegistry},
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
use futures::{FutureExt, future::BoxFuture, stream};
use serde_json::json;
use tokio::io::AsyncWrite;

enum MockStep {
    Stream(Vec<CreateChatCompletionStreamResponse>),
}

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
}

impl ChatModel for MockModel {
    fn create(
        &self,
        _request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>> {
        async { unimplemented!("create is not used in Tier 3 MockModel") }.boxed()
    }

    fn create_stream(
        &self,
        request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<async_openai::types::chat::ChatCompletionResponseStream, OpenAIError>>
    {
        self.stream_requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front();
        async move {
            let Some(MockStep::Stream(chunks)) = step else {
                panic!("missing mock stream step");
            };
            Ok(Box::pin(stream::iter(chunks.into_iter().map(Ok)))
                as async_openai::types::chat::ChatCompletionResponseStream)
        }
        .boxed()
    }
}

struct PendingModel;

impl ChatModel for PendingModel {
    fn create(
        &self,
        _request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<CreateChatCompletionResponse, OpenAIError>> {
        async { unimplemented!() }.boxed()
    }

    fn create_stream(
        &self,
        _request: CreateChatCompletionRequest,
    ) -> BoxFuture<'_, Result<async_openai::types::chat::ChatCompletionResponseStream, OpenAIError>>
    {
        async {
            Ok(Box::pin(stream::pending())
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
    let dir = std::env::temp_dir().join(format!("ai_tier3_{tag}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn config_for(dir: &Path) -> AgentConfig {
    AgentConfig {
        working_dir: dir.to_path_buf(),
        retry_times: 1,
        load_memory: false,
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

fn tool_result_text(messages: &[ChatCompletionRequestMessage], id: &str) -> Option<String> {
    messages.iter().find_map(|m| match m {
        ChatCompletionRequestMessage::Tool(t) if t.tool_call_id == id => {
            Some(content_string(&t.content))
        }
        _ => None,
    })
}

#[tokio::test]
async fn skill_tool_injects_summary_and_loads_body_on_demand() {
    let dir = temp_dir("skills");
    std::fs::create_dir_all(dir.join(".claude/skills/deploy")).unwrap();
    std::fs::write(
        dir.join(".claude/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Deploy the service safely\n---\nSECRET_SKILL_BODY: run cargo build --release\n",
    )
    .unwrap();

    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "s1",
            "Skill",
            r#"{"skill":"deploy","args":"production"}"#,
        )),
        MockStep::Stream(final_chunks("skill loaded")),
    ]);
    let mut agent = Agent::with_model(
        model.clone(),
        config_for(&dir),
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();
    assert_eq!(agent.skills().len(), 1);

    let result = agent.run("deploy please").await.unwrap();
    assert_eq!(result.final_text, "skill loaded");

    let requests = model.stream_requests.lock().unwrap();
    let sys = content_string(&match &requests[0].messages[0] {
        ChatCompletionRequestMessage::System(s) => s.content.clone(),
        _ => panic!("expected system message"),
    });
    assert!(sys.contains("<available-skills>"), "{sys}");
    assert!(sys.contains("- deploy: Deploy the service safely"), "{sys}");
    assert!(!sys.contains("SECRET_SKILL_BODY"), "{sys}");

    let tool_body = tool_result_text(&requests[1].messages, "s1").unwrap();
    assert!(
        tool_body.contains("SECRET_SKILL_BODY: run cargo build --release"),
        "{tool_body}"
    );
    assert!(tool_body.contains("production"), "{tool_body}");

    std::fs::remove_dir_all(dir).ok();
}

fn find_python() -> Option<&'static str> {
    for bin in ["python", "python3"] {
        let ok = std::process::Command::new(bin)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Some(bin);
        }
    }
    None
}

#[tokio::test]
async fn mcp_stdio_end_to_end_lists_and_calls_tools() {
    let Some(python) = find_python() else {
        eprintln!("skipping MCP stdio test: python interpreter not found");
        return;
    };
    let dir = temp_dir("mcp");
    std::fs::write(
        dir.join("mock_mcp.py"),
        r#"import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        resp = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock", "version": "1.0"}}
    elif method == "tools/list":
        resp = {"tools": [
            {"name": "echo", "description": "Echo text back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}, "annotations": {"readOnlyHint": True}},
            {"name": "fail", "description": "Always fails", "inputSchema": {"type": "object", "properties": {}}}
        ]}
    elif method == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments", {})
        if name == "echo":
            resp = {"content": [{"type": "text", "text": "ECHO:" + args.get("text", "")}]}
        else:
            resp = {"isError": True, "content": [{"type": "text", "text": "boom"}]}
    else:
        resp = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": resp}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".mcp.json"),
        format!(r#"{{"mcpServers":{{"mock":{{"command":"{python}","args":["mock_mcp.py"]}}}}}}"#),
    )
    .unwrap();

    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "m1",
            "mcp__mock__echo",
            r#"{"text":"hello-mcp"}"#,
        )),
        MockStep::Stream(tool_call_chunks("m2", "mcp__mock__fail", r#"{}"#)),
        MockStep::Stream(final_chunks("mcp test done")),
    ]);
    let mut config = config_for(&dir);
    config.mcp_servers = load_mcp_configs(&dir);
    assert_eq!(config.mcp_servers.len(), 1);

    let mut agent = Agent::with_model(model.clone(), config, ToolRegistry::new()).unwrap();
    let statuses = agent.connect_configured_mcp().await;
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].connected, "{:?}", statuses[0].error);
    assert_eq!(statuses[0].tool_count, 2);
    assert!(agent.tools.is_read_only("mcp__mock__echo"));
    assert!(!agent.tools.is_read_only("mcp__mock__fail"));

    let result = agent.run("use mcp").await.unwrap();
    assert_eq!(result.final_text, "mcp test done");

    let requests = model.stream_requests.lock().unwrap();
    let echo_out = tool_result_text(&requests[2].messages, "m1").unwrap();
    assert!(echo_out.contains("ECHO:hello-mcp"), "{echo_out}");
    let fail_out = tool_result_text(&requests[2].messages, "m2").unwrap();
    assert!(fail_out.contains("boom"), "{fail_out}");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn mcp_connection_failure_is_reported_without_crashing() {
    let dir = temp_dir("mcp_fail");
    let model = MockModel::new(vec![MockStep::Stream(final_chunks("ok"))]);
    let mut config = config_for(&dir);
    config.mcp_servers.insert(
        "missing".into(),
        agentloom::mcp::McpServerConfig {
            command: "definitely-not-a-real-binary-agentloom-12345".into(),
            args: Vec::new(),
            env: Default::default(),
            cwd: None,
            timeout_secs: 2,
            disabled: false,
            url: None,
            headers: Default::default(),
            transport: None,
        },
    );
    let mut agent = Agent::with_model(model, config, ToolRegistry::new()).unwrap();
    let statuses = agent.connect_configured_mcp().await;
    assert_eq!(statuses.len(), 1);
    assert!(!statuses[0].connected);
    assert!(statuses[0].error.is_some());
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn background_subagent_runs_async_and_returns_result_via_task_output() {
    let dir = temp_dir("bg_subagent");
    let parent_model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "t1",
            "Task",
            r#"{"description":"bg research","prompt":"find the answer","run_in_background":true}"#,
        )),
        MockStep::Stream(tool_call_chunks(
            "t2",
            "TaskOutput",
            r#"{"task_id":"task_1","block":true,"timeout_ms":5000}"#,
        )),
        MockStep::Stream(final_chunks("parent done")),
    ]);
    let child_model = MockModel::new(vec![MockStep::Stream(final_chunks(
        "background findings: 42",
    ))]);

    let mut tools = ToolRegistry::new().with_builtin_tools();
    tools.register(SubagentTool::new(
        child_model,
        config_for(&dir),
        tools.clone(),
    ));
    let mut agent = Agent::with_model(parent_model.clone(), config_for(&dir), tools).unwrap();

    let result = agent.run("delegate in background").await.unwrap();
    assert_eq!(result.final_text, "parent done");

    let requests = parent_model.stream_requests.lock().unwrap();
    let started = tool_result_text(&requests[1].messages, "t1").unwrap();
    assert!(started.contains("task_1"), "{started}");
    let output = tool_result_text(&requests[2].messages, "t2").unwrap();
    assert!(output.contains("Status: completed"), "{output}");
    assert!(output.contains("background findings: 42"), "{output}");

    let infos = agent.background_tasks();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].status.as_str(), "completed");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn background_subagent_can_be_stopped_via_task_stop() {
    let dir = temp_dir("bg_stop");
    let parent_model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "t1",
            "Task",
            r#"{"description":"slow task","prompt":"wait forever","run_in_background":true}"#,
        )),
        MockStep::Stream(tool_call_chunks(
            "t2",
            "TaskStop",
            r#"{"task_id":"task_1"}"#,
        )),
        MockStep::Stream(tool_call_chunks(
            "t3",
            "TaskOutput",
            r#"{"task_id":"task_1"}"#,
        )),
        MockStep::Stream(final_chunks("stopped")),
    ]);

    let mut tools = ToolRegistry::new().with_builtin_tools();
    tools.register(SubagentTool::new(
        Arc::new(PendingModel),
        config_for(&dir),
        tools.clone(),
    ));
    let mut agent = Agent::with_model(parent_model.clone(), config_for(&dir), tools).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(5), agent.run("run slow bg"))
        .await
        .expect("background stop timed out")
        .unwrap();
    assert_eq!(result.final_text, "stopped");

    let requests = parent_model.stream_requests.lock().unwrap();
    let output = tool_result_text(&requests[3].messages, "t3").unwrap();
    assert!(output.contains("Status: stopped"), "{output}");

    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn plan_mode_blocks_writes_allows_plan_file_and_unlocks_on_approval() {
    let dir = temp_dir("plan_mode");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let outside_plan = temp_dir("plan_file").join("current-plan.md");

    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "p1",
            "Write",
            r#"{"file_path":"src/blocked.rs","content":"bad"}"#,
        )),
        MockStep::Stream(tool_call_chunks(
            "p2",
            "Bash",
            r#"{"command":"echo blocked"}"#,
        )),
        MockStep::Stream(tool_call_chunks(
            "p3",
            "Write",
            &json!({"file_path": outside_plan.to_string_lossy(), "content": "1. Add feature\n2. Test"}).to_string(),
        )),
        MockStep::Stream(tool_call_chunks(
            "p4",
            "ExitPlanMode",
            r#"{"plan":"1. Add feature\n2. Test"}"#,
        )),
        MockStep::Stream(tool_call_chunks(
            "p5",
            "Write",
            r#"{"file_path":"src/ok.rs","content":"pub fn ok() {}"}"#,
        )),
        MockStep::Stream(final_chunks("plan implemented")),
    ]);

    let approved = Arc::new(Mutex::new(Vec::<String>::new()));
    let approved_clone = approved.clone();
    let mut config = config_for(&dir);
    config.permission_mode = PermissionMode::Plan;
    config.plan_file = Some(outside_plan.clone());
    config.approver = Some(ToolApprover::new(move |req| {
        let approved = approved_clone.clone();
        async move {
            approved.lock().unwrap().push(req.tool_name.clone());
            ApprovalDecision::Allow
        }
    }));

    let mut agent = Agent::with_model(
        model.clone(),
        config,
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();
    let result = agent.run("plan and implement").await.unwrap();
    assert_eq!(result.final_text, "plan implemented");
    assert_eq!(agent.permission_mode(), PermissionMode::AcceptEdits);
    assert_eq!(approved.lock().unwrap().as_slice(), ["ExitPlanMode"]);

    assert!(!dir.join("src/blocked.rs").exists());
    assert!(dir.join("src/ok.rs").exists());
    assert_eq!(
        std::fs::read_to_string(&outside_plan).unwrap(),
        "1. Add feature\n2. Test"
    );

    let requests = model.stream_requests.lock().unwrap();
    let sys = content_string(&match &requests[0].messages[0] {
        ChatCompletionRequestMessage::System(s) => s.content.clone(),
        _ => panic!("expected system message"),
    });
    assert!(sys.contains("<plan-mode>"), "{sys}");
    let blocked = tool_result_text(&requests[1].messages, "p1").unwrap();
    assert!(blocked.contains("Plan Mode is active"), "{blocked}");
    let unlocked_sys = content_string(&match &requests[4].messages[0] {
        ChatCompletionRequestMessage::System(s) => s.content.clone(),
        _ => panic!("expected system message"),
    });
    assert!(!unlocked_sys.contains("<plan-mode>"), "{unlocked_sys}");

    std::fs::remove_dir_all(outside_plan.parent().unwrap()).ok();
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
async fn repl_plan_mode_interactive_approval_and_tier3_commands() {
    let dir = temp_dir("repl_tier3");
    std::fs::create_dir_all(dir.join(".claude/skills/hello")).unwrap();
    std::fs::write(
        dir.join(".claude/skills/hello/SKILL.md"),
        "---\nname: hello\ndescription: Say hello politely\n---\nWave hands.",
    )
    .unwrap();

    let model = MockModel::new(vec![
        MockStep::Stream(tool_call_chunks(
            "e1",
            "ExitPlanMode",
            r#"{"plan":"Step 1: add greeting"}"#,
        )),
        MockStep::Stream(final_chunks("greeting added")),
    ]);
    let mut agent = Agent::with_model(
        model,
        config_for(&dir),
        ToolRegistry::new().with_builtin_tools(),
    )
    .unwrap();
    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
    let (approval_tx, approval_rx) = tokio::sync::mpsc::unbounded_channel::<PendingApproval>();
    agent.set_approver(Some(channel_approver(approval_tx)));
    let out = SharedBuffer::default();

    let task = tokio::spawn(run_repl_loop(agent, input_rx, approval_rx, out.clone()));
    input_tx.send("/skills".into()).unwrap();
    input_tx.send("/mcp".into()).unwrap();
    input_tx.send("/tasks".into()).unwrap();
    input_tx.send("/plan".into()).unwrap();
    input_tx.send("add a greeting".into()).unwrap();

    for _ in 0..100 {
        if out.text().contains("[plan approval requested]") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    input_tx.send("y".into()).unwrap();
    input_tx.send("/status".into()).unwrap();
    input_tx.send("/exit".into()).unwrap();

    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("REPL timed out")
        .unwrap()
        .unwrap();

    let output = out.text();
    assert!(
        output.contains("hello (Project): Say hello politely"),
        "{output}"
    );
    assert!(output.contains("[no MCP servers connected"), "{output}");
    assert!(output.contains("[no background tasks]"), "{output}");
    assert!(output.contains("[Plan Mode enabled"), "{output}");
    assert!(output.contains("Step 1: add greeting"), "{output}");
    assert!(output.contains("greeting added"), "{output}");
    assert!(output.contains("Mode: Auto"), "{output}");

    std::fs::remove_dir_all(dir).ok();
}
