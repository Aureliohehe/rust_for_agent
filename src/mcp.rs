use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::oneshot,
};

use crate::{
    agent::memory::{home_dir, project_root},
    cancel::CancellationToken,
    tools::{Tool, ToolContext, ToolOutput, ToolPermission},
};

const DEFAULT_TIMEOUT_SECS: u64 = 20;
const MAX_MCP_OUTPUT_CHARS: usize = 40_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default, rename = "type")]
    pub transport: Option<String>,
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct McpConfigFile {
    #[serde(default, rename = "mcpServers", alias = "mcp_servers")]
    mcp_servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone)]
pub struct McpServerStatus {
    pub name: String,
    pub connected: bool,
    pub tool_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct McpToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
}

#[derive(Debug, Clone)]
pub struct McpCallResult {
    pub content: String,
    pub is_error: bool,
}

pub fn load_mcp_configs(working_dir: &Path) -> BTreeMap<String, McpServerConfig> {
    load_mcp_configs_with_home(working_dir, home_dir().as_deref())
}

fn load_mcp_configs_with_home(
    working_dir: &Path,
    home: Option<&Path>,
) -> BTreeMap<String, McpServerConfig> {
    let root = project_root(working_dir);
    let mut paths = Vec::new();
    if let Some(home) = home {
        paths.push(home.join(".agentloom/mcp.json"));
        paths.push(home.join(".claude/mcp.json"));
    }
    paths.push(root.join(".mcp.json"));
    paths.push(root.join(".claude/mcp.json"));
    let cwd = working_dir
        .canonicalize()
        .unwrap_or_else(|_| working_dir.to_path_buf());
    if cwd != root {
        paths.push(cwd.join(".mcp.json"));
    }

    let mut out = BTreeMap::new();
    for path in paths {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        match serde_json::from_str::<McpConfigFile>(&raw) {
            Ok(file) => {
                for (name, mut cfg) in file.mcp_servers {
                    if cfg.cwd.is_none() {
                        cfg.cwd = path.parent().map(Path::to_path_buf);
                    }
                    out.insert(name, cfg);
                }
            }
            Err(err) => {
                tracing::warn!("Failed to parse MCP config '{}': {err}", path.display());
            }
        }
    }
    out
}

#[derive(Debug, Serialize)]
struct JsonRpcRequest<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcNotification<'a> {
    jsonrpc: &'static str,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcIncoming {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

enum McpTransport {
    Stdio {
        stdin: tokio::sync::Mutex<ChildStdin>,
        _child: Box<tokio::sync::Mutex<Child>>,
    },
    Http(HttpTransport),
}

struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: reqwest::header::HeaderMap,
    session_id: tokio::sync::Mutex<Option<String>>,
}

pub struct McpClient {
    name: String,
    next_id: AtomicU64,
    timeout: Duration,
    pending: PendingMap,
    transport: McpTransport,
    cancellation: CancellationToken,
}

impl McpClient {
    pub async fn connect(
        name: &str,
        config: &McpServerConfig,
        default_cwd: &Path,
        parent_token: &CancellationToken,
    ) -> anyhow::Result<(Arc<Self>, Vec<McpToolDef>)> {
        let timeout = Duration::from_secs(config.timeout_secs.clamp(1, 300));
        let cancellation = parent_token.child_token();
        if let Some(url) = config.url.as_deref().filter(|u| !u.trim().is_empty()) {
            return Self::connect_http(name, config, url, timeout, cancellation).await;
        }
        if config.command.trim().is_empty() {
            anyhow::bail!("MCP server '{name}' must specify either 'command' or 'url'");
        }
        let mut cmd = Command::new(&config.command);
        cmd.args(&config.args)
            .current_dir(config.cwd.as_deref().unwrap_or(default_cwd))
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            anyhow::anyhow!(
                "Failed to spawn MCP server '{name}' ({}): {e}",
                config.command
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("MCP server '{name}' stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("MCP server '{name}' stdout unavailable"))?;
        let stderr = child.stderr.take();

        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        if let Some(stderr) = stderr {
            let server_name = name.to_string();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(server = %server_name, "MCP stderr: {line}");
                }
            });
        }

        {
            let pending = pending.clone();
            let server_name = name.to_string();
            let token = cancellation.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                loop {
                    tokio::select! {
                        _ = token.cancelled() => break,
                        line = lines.next_line() => {
                            match line {
                                Ok(Some(line)) => {
                                    if line.trim().is_empty() {
                                        continue;
                                    }
                                    if let Ok(msg) = serde_json::from_str::<JsonRpcIncoming>(&line)
                                        && let Some(id) = msg.id.as_ref().and_then(rpc_id)
                                        && let Some(sender) =
                                            pending.lock().ok().and_then(|mut p| p.remove(&id))
                                    {
                                        let outcome = if let Some(err) = msg.error {
                                            Err(format!("JSON-RPC error: {err}"))
                                        } else {
                                            Ok(msg.result.unwrap_or(Value::Null))
                                        };
                                        let _ = sender.send(outcome);
                                    }
                                }
                                _ => break,
                            }
                        }
                    }
                }
                let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                for (_, sender) in guard.drain() {
                    let _ = sender.send(Err(format!("MCP server '{server_name}' closed stdout")));
                }
            });
        }

        let client = Arc::new(Self {
            name: name.to_string(),
            next_id: AtomicU64::new(1),
            timeout,
            pending,
            transport: McpTransport::Stdio {
                stdin: tokio::sync::Mutex::new(stdin),
                _child: Box::new(tokio::sync::Mutex::new(child)),
            },
            cancellation,
        });

        client.initialize("2024-11-05").await?;
        let tools = client.list_tools().await?;
        Ok((client, tools))
    }

    async fn connect_http(
        name: &str,
        config: &McpServerConfig,
        url: &str,
        timeout: Duration,
        cancellation: CancellationToken,
    ) -> anyhow::Result<(Arc<Self>, Vec<McpToolDef>)> {
        let mut headers = reqwest::header::HeaderMap::new();
        for (key, value) in &config.headers {
            let name = reqwest::header::HeaderName::from_bytes(key.as_bytes())
                .map_err(|e| anyhow::anyhow!("Invalid MCP header name '{key}': {e}"))?;
            let val = reqwest::header::HeaderValue::from_str(value)
                .map_err(|e| anyhow::anyhow!("Invalid MCP header value for '{key}': {e}"))?;
            headers.insert(name, val);
        }
        let client = Arc::new(Self {
            name: name.to_string(),
            next_id: AtomicU64::new(1),
            timeout,
            pending: Arc::new(Mutex::new(HashMap::new())),
            transport: McpTransport::Http(HttpTransport {
                client: reqwest::Client::new(),
                url: url.to_string(),
                headers,
                session_id: tokio::sync::Mutex::new(None),
            }),
            cancellation,
        });
        client.initialize("2025-03-26").await?;
        let tools = client.list_tools().await?;
        Ok((client, tools))
    }

    async fn initialize(&self, protocol_version: &str) -> anyhow::Result<()> {
        let init = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "agentloom",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .await?;
        if init.get("protocolVersion").is_none() {
            anyhow::bail!(
                "MCP server '{}' returned an invalid initialize response",
                self.name
            );
        }
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    pub fn server_name(&self) -> &str {
        &self.name
    }

    pub async fn list_tools(&self) -> anyhow::Result<Vec<McpToolDef>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            let batch = result
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in batch {
                let Some(name) = item.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let input_schema = item
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                let read_only = item
                    .get("annotations")
                    .and_then(|a| a.get("readOnlyHint"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                tools.push(McpToolDef {
                    name: name.to_string(),
                    description,
                    input_schema,
                    read_only,
                });
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<McpCallResult> {
        let args = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let result = self
            .request("tools/call", json!({ "name": name, "arguments": args }))
            .await?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut parts = Vec::new();
        if let Some(blocks) = result.get("content").and_then(Value::as_array) {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            parts.push(text.to_string());
                        }
                    }
                    Some("resource") => {
                        if let Some(res) = block.get("resource") {
                            if let Some(text) = res.get("text").and_then(Value::as_str) {
                                parts.push(text.to_string());
                            } else if let Some(uri) = res.get("uri").and_then(Value::as_str) {
                                parts.push(format!("[resource: {uri}]"));
                            }
                        }
                    }
                    Some(kind @ ("image" | "audio")) => {
                        let mime = block
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        parts.push(format!("[{kind} content ({mime}) omitted]"));
                    }
                    _ => parts.push(block.to_string()),
                }
            }
        }
        if parts.is_empty() {
            if let Some(structured) = result.get("structuredContent") {
                parts.push(serde_json::to_string_pretty(structured)?);
            } else {
                parts.push("(empty result)".to_string());
            }
        }
        let joined = parts.join("\n");
        Ok(McpCallResult {
            content: crate::agent::history::cap_tool_output(&joined, MAX_MCP_OUTPUT_CHARS),
            is_error,
        })
    }

    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.cancellation.check()?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        match &self.transport {
            McpTransport::Stdio { .. } => self.request_stdio(id, method, params).await,
            McpTransport::Http(http) => {
                let msg = tokio::select! {
                    _ = self.cancellation.cancelled() => {
                        Err(anyhow::anyhow!("MCP request '{method}' cancelled"))
                    }
                    res = http.send(Some(id), method, Some(params), self.timeout) => res,
                }?;
                let msg = msg.ok_or_else(|| {
                    anyhow::anyhow!(
                        "MCP HTTP server '{}' returned no response for '{method}'",
                        self.name
                    )
                })?;
                parse_rpc_response(&self.name, method, msg)
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        match &self.transport {
            McpTransport::Stdio { .. } => self.notify_stdio(method, params).await,
            McpTransport::Http(http) => {
                tokio::select! {
                    _ = self.cancellation.cancelled() => {
                        Err(anyhow::anyhow!("MCP notification '{method}' cancelled"))
                    }
                    res = http.send(None, method, Some(params), self.timeout) => {
                        res.map(|_| ())
                    }
                }
            }
        }
    }

    async fn request_stdio(&self, id: u64, method: &str, params: Value) -> anyhow::Result<Value> {
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .map_err(|_| anyhow::anyhow!("MCP pending lock poisoned"))?
            .insert(id, tx);

        let payload = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params: Some(params),
        };
        let mut line = serde_json::to_string(&payload)?;
        line.push('\n');

        let McpTransport::Stdio { stdin, .. } = &self.transport else {
            unreachable!("request_stdio called on non-stdio transport");
        };
        let write_result = tokio::select! {
            _ = self.cancellation.cancelled() => Err(anyhow::anyhow!("Cancelled")),
            res = async {
                let mut stdin = stdin.lock().await;
                stdin.write_all(line.as_bytes()).await?;
                stdin.flush().await
            } => res.map_err(anyhow::Error::from),
        };
        if let Err(err) = write_result {
            if let Ok(mut pending) = self.pending.lock() {
                pending.remove(&id);
            }
            return Err(err);
        }

        let response = tokio::select! {
            _ = self.cancellation.cancelled() => Err(anyhow::anyhow!("MCP request '{method}' cancelled")),
            _ = tokio::time::sleep(self.timeout) => Err(anyhow::anyhow!("MCP request '{method}' timed out after {}s", self.timeout.as_secs())),
            res = rx => res
                .map_err(|_| anyhow::anyhow!("MCP server '{}' disconnected during '{method}'", self.name))?
                .map_err(anyhow::Error::msg),
        };
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&id);
        }
        response.map_err(|e| anyhow::anyhow!("MCP server '{}' {method} failed: {e}", self.name))
    }

    async fn notify_stdio(&self, method: &str, params: Value) -> anyhow::Result<()> {
        let payload = JsonRpcNotification {
            jsonrpc: "2.0",
            method,
            params: Some(params),
        };
        let mut line = serde_json::to_string(&payload)?;
        line.push('\n');
        let McpTransport::Stdio { stdin, .. } = &self.transport else {
            unreachable!("notify_stdio called on non-stdio transport");
        };
        let mut stdin = stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }
}

impl HttpTransport {
    async fn send(
        &self,
        id: Option<u64>,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> anyhow::Result<Option<Value>> {
        let payload = match id {
            Some(id) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params.unwrap_or_else(|| json!({})),
            }),
            None => json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params.unwrap_or_else(|| json!({})),
            }),
        };
        let session = self.session_id.lock().await.clone();
        let mut req = self
            .client
            .post(&self.url)
            .headers(self.headers.clone())
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("MCP-Protocol-Version", "2025-03-26")
            .timeout(timeout)
            .json(&payload);
        if let Some(sid) = session.filter(|s| !s.is_empty()) {
            req = req.header("Mcp-Session-Id", sid);
        }
        let response = req.send().await?;
        let status = response.status();
        if let Some(sid) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
        {
            *self.session_id.lock().await = Some(sid.to_string());
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if status == reqwest::StatusCode::ACCEPTED || status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let body = response.text().await?;
        if !status.is_success() {
            anyhow::bail!(
                "MCP HTTP '{method}' failed with HTTP {status}: {}",
                crate::agent::history::cap_tool_output(&body, 500)
            );
        }
        if id.is_none() {
            return Ok(None);
        }
        let messages = if content_type.contains("text/event-stream") {
            parse_sse_json_messages(&body)
        } else if let Ok(batch) = serde_json::from_str::<Vec<Value>>(&body) {
            batch
        } else {
            vec![serde_json::from_str::<Value>(&body)?]
        };
        let id = id.unwrap();
        for msg in messages {
            if rpc_id(msg.get("id").unwrap_or(&Value::Null)) == Some(id) {
                return Ok(Some(msg));
            }
        }
        Ok(None)
    }
}

fn parse_rpc_response(server: &str, method: &str, msg: Value) -> anyhow::Result<Value> {
    let incoming: JsonRpcIncoming = serde_json::from_value(msg)?;
    if let Some(err) = incoming.error {
        anyhow::bail!("MCP server '{server}' {method} JSON-RPC error: {err}");
    }
    Ok(incoming.result.unwrap_or(Value::Null))
}

fn parse_sse_json_messages(body: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut data = String::new();
    for line in body.lines() {
        let clean = line.trim_end_matches('\r');
        if clean.is_empty() {
            if !data.trim().is_empty()
                && let Ok(v) = serde_json::from_str::<Value>(data.trim())
            {
                out.push(v);
            }
            data.clear();
        } else if let Some(rest) = clean.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
        }
    }
    if !data.trim().is_empty()
        && let Ok(v) = serde_json::from_str::<Value>(data.trim())
    {
        out.push(v);
    }
    out
}

pub struct McpTool {
    full_name: String,
    remote_name: String,
    description: String,
    schema: Value,
    permission: ToolPermission,
    client: Arc<McpClient>,
}

impl McpTool {
    pub fn new(client: Arc<McpClient>, def: McpToolDef) -> Self {
        let full_name = format!(
            "mcp__{}__{}",
            sanitize_name(client.server_name()),
            sanitize_name(&def.name)
        );
        let description = if def.description.is_empty() {
            format!(
                "MCP tool '{}' from server '{}'",
                def.name,
                client.server_name()
            )
        } else {
            format!("[MCP:{}] {}", client.server_name(), def.description)
        };
        Self {
            full_name,
            remote_name: def.name,
            description,
            schema: def.input_schema,
            permission: if def.read_only {
                ToolPermission::ReadOnly
            } else {
                ToolPermission::Write
            },
            client,
        }
    }
}

impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.full_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    fn permission(&self) -> ToolPermission {
        self.permission
    }

    fn execute<'a>(&'a self, input: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let call = self.client.call_tool(&self.remote_name, input);
            let result = tokio::select! {
                _ = ctx.cancellation.cancelled() => {
                    return ToolOutput::error("MCP tool call cancelled by user");
                }
                res = call => res,
            };
            match result {
                Ok(res) if res.is_error => ToolOutput::error(res.content),
                Ok(res) => ToolOutput::ok(res.content),
                Err(err) => ToolOutput::error(format!(
                    "MCP tool '{}::{}' failed: {err:#}",
                    self.client.server_name(),
                    self.remote_name
                )),
            }
        })
    }
}

fn rpc_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

fn sanitize_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn loads_mcp_configs_with_project_override() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("ai_mcp_cfg_{}_{nanos}", std::process::id()));
        let home = base.join("home");
        let proj = base.join("proj");
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        std::fs::create_dir_all(home.join(".agentloom")).unwrap();

        std::fs::write(
            home.join(".agentloom/mcp.json"),
            r#"{"mcpServers":{"fs":{"command":"user-fs"},"db":{"command":"user-db"}}}"#,
        )
        .unwrap();
        std::fs::write(
            proj.join(".mcp.json"),
            r#"{"mcpServers":{"fs":{"command":"proj-fs","args":["--root","."]}}}"#,
        )
        .unwrap();

        let configs = load_mcp_configs_with_home(&proj, Some(&home));
        assert_eq!(configs.len(), 2);
        assert_eq!(configs["fs"].command, "proj-fs");
        assert_eq!(configs["db"].command, "user-db");

        std::fs::remove_dir_all(base).ok();
    }
}
