use crate::jobs::{
    JobKind, JobRegistry, JobStatus, LaunchMode, LaunchOutcome, DEFAULT_TASK_TTL_MS, MAX_WAIT_MS,
};
use crate::metrics::{now_unix_secs, record_metric, MetricEvent};
use crate::session::SessionManager;
use crate::wakeup::start_wakeup_server;
use anyhow::Result;
use kly_core::{
    execute_batch, execute_command, BatchJob, BatchRequest, ExecOptions, RootFence,
    DEFAULT_BATCH_BUDGET_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        for &ver in SUPPORTED_PROTOCOL_VERSIONS {
            if ver == req {
                return ver;
            }
        }
    }
    SUPPORTED_PROTOCOL_VERSIONS[0]
}

fn env_auto_async_ms() -> Option<u64> {
    std::env::var("KLY_AUTO_ASYNC_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
}

fn cached_tool_definitions() -> &'static Value {
    static TOOLS: OnceLock<Value> = OnceLock::new();
    TOOLS.get_or_init(|| {
        json!([
            {
                "name": "run",
                "description": "Execute a single macOS shell command or in-process built-in (map, sym, du, rg, fd, outline, slice, diff, jq, sed, compact, fetch) with 150ms orphan-pipe close, smart_digest output shaping, and optional wait_ms async promotion.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "cmd": { "type": "string", "description": "Command or pipeline to execute." },
                        "cwd": { "type": "string", "description": "Working directory (defaults to current directory)." },
                        "timeout_ms": { "type": "integer", "description": "Execution timeout in milliseconds (default 30000)." },
                        "wait_ms": { "type": "integer", "description": "Optional grace window in milliseconds before promoting a slow command to a background job (0 starts in background immediately; omit to run synchronously)." },
                        "compact": { "type": "boolean", "description": "Strip build noise and collapse duplicates (default false)." },
                        "max_output_bytes": { "type": "integer", "description": "Inline UTF-8 byte cap (default 16384)." }
                    },
                    "required": ["cmd"],
                    "additionalProperties": false
                }
            },
            {
                "name": "run_batch",
                "description": "Execute multiple independent commands in parallel (cmds) or a dependency DAG (jobs with id, after, after_any, $OUT_<id>, $FILE_<id>) within a strict 8,800 B inline budget, with optional wait_ms async promotion.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "cwd": { "type": "string", "description": "Default working directory for all commands/jobs." },
                        "cmds": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "List of independent commands to execute in parallel."
                        },
                        "jobs": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "cmd": { "type": "string" },
                                    "cwd": { "type": "string" },
                                    "after": { "type": "array", "items": { "type": "string" } },
                                    "after_any": { "type": "array", "items": { "type": "string" } },
                                    "compact": { "type": "boolean" }
                                },
                                "required": ["id", "cmd"],
                                "additionalProperties": false
                            },
                            "description": "DAG jobs with dependency ordering and $OUT_<id> / $FILE_<id> substitution."
                        },
                        "timeout_ms": { "type": "integer", "description": "Per-command timeout in milliseconds (default 30000)." },
                        "wait_ms": { "type": "integer", "description": "Optional grace window in milliseconds before promoting a slow batch to a background job (0 starts in background immediately; omit to run synchronously)." },
                        "max_output_bytes": { "type": "integer", "description": "Total inline byte budget for the batch (default 8800)." }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "session",
                "description": "Manage stateful macOS PTY background sessions and promoted async run/run_batch jobs (start, read delta, write, wait, kill, list).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["start", "read", "write", "wait", "kill", "list"],
                            "description": "Session or background job lifecycle action."
                        },
                        "id": { "type": "string", "description": "Session or background job identifier." },
                        "cmd": { "type": "string", "description": "Command to launch (required for start)." },
                        "cwd": { "type": "string", "description": "Working directory for start." },
                        "input": { "type": "string", "description": "Text to write to PTY stdin (for write)." },
                        "wait_for": { "type": "string", "description": "Regex pattern on PTY output or port:<N> to wait for." },
                        "timeout_ms": { "type": "integer", "description": "Wait timeout in milliseconds (default 15000, max 600000)." }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            }
        ])
    })
}

/// Strictly 3 MCP tools with zero `anyOf` or `oneOf` in their input schemas.
pub fn tool_definitions_json() -> Value {
    cached_tool_definitions().clone()
}

#[derive(Deserialize)]
struct JsonRpcRequest {
    id: Option<Box<RawValue>>,
    #[serde(default)]
    method: String,
    params: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    protocol_version: Option<String>,
}

#[derive(Deserialize)]
struct TaskRequestMeta {
    ttl: Option<u64>,
}

#[derive(Deserialize)]
struct ToolCallParams {
    #[serde(default)]
    name: String,
    arguments: Option<Box<RawValue>>,
    task: Option<TaskRequestMeta>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskIdParams {
    task_id: String,
}

#[derive(Deserialize)]
struct RunArgs {
    cmd: String,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
    wait_ms: Option<u64>,
    compact: Option<bool>,
    max_output_bytes: Option<usize>,
}

#[derive(Deserialize)]
struct RunBatchArgs {
    cwd: Option<String>,
    #[serde(default)]
    cmds: Vec<String>,
    #[serde(default)]
    jobs: Vec<BatchJob>,
    timeout_ms: Option<u64>,
    wait_ms: Option<u64>,
    max_output_bytes: Option<usize>,
}

#[derive(Deserialize)]
struct SessionArgs {
    action: String,
    id: Option<String>,
    cmd: Option<String>,
    cwd: Option<String>,
    input: Option<String>,
    wait_for: Option<String>,
    timeout_ms: Option<u64>,
}

#[derive(Serialize)]
struct JsonRpcResult<'a, T: Serialize> {
    jsonrpc: &'static str,
    id: &'a RawValue,
    result: T,
}

#[derive(Serialize)]
struct JsonRpcNotification<T: Serialize> {
    jsonrpc: &'static str,
    method: &'static str,
    params: T,
}

#[derive(Serialize)]
struct JsonRpcError<'a> {
    jsonrpc: &'static str,
    id: Option<&'a RawValue>,
    error: RpcErrorBody,
}

#[derive(Serialize)]
struct RpcErrorBody {
    code: i32,
    message: String,
}

#[derive(Serialize)]
struct EmptyObj {}

#[derive(Serialize)]
struct ToolsListResult<'a> {
    tools: &'a Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolCallResult {
    content: [ContentBlock; 1],
    is_error: bool,
}

#[derive(Serialize)]
struct ContentBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

enum DispatchReply {
    ToolResult(ToolCallResult),
    McpTaskCreated(Value),
}

fn encode_json_line<T: Serialize>(val: &T) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(256);
    serde_json::to_writer(&mut buf, val)?;
    buf.push(b'\n');
    Ok(buf)
}

fn build_initialize_result(requested_version: Option<&str>) -> Value {
    let version = negotiate_protocol_version(requested_version);
    let capabilities = if version == "2025-11-25" {
        json!({
            "tools": {},
            "tasks": {
                "list": {},
                "cancel": {},
                "requests": {
                    "tools": {
                        "call": {}
                    }
                }
            }
        })
    } else {
        json!({ "tools": {} })
    };

    json!({
        "protocolVersion": version,
        "capabilities": capabilities,
        "serverInfo": {
            "name": "kly",
            "version": env!("CARGO_PKG_VERSION"),
        }
    })
}

pub async fn run_stdio_server(fence: RootFence) -> Result<()> {
    let fence = Arc::new(fence);
    let sessions = Arc::new(SessionManager::new((*fence).clone()));
    let jobs = Arc::new(JobRegistry::new());
    let _wakeup_guard = start_wakeup_server(Arc::clone(&jobs)).ok();

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();

    // Dedicated buffered stdout writer task keeps JSON-RPC frames atomic across concurrent tasks.
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(128);
    let writer_task = tokio::spawn(async move {
        let mut stdout = BufWriter::new(tokio::io::stdout());
        while let Some(frame) = rx.recv().await {
            if stdout.write_all(&frame).await.is_err() {
                break;
            }
            // Drain any immediately queued frames before flushing.
            while let Ok(next) = rx.try_recv() {
                if stdout.write_all(&next).await.is_err() {
                    return;
                }
            }
            if stdout.flush().await.is_err() {
                break;
            }
        }
    });

    // Forward MCP `notifications/tasks/status` for explicit MCP Tasks when they reach terminal states.
    {
        let tx_notify = tx.clone();
        jobs.set_status_notifier(Arc::new(move |snap| {
            let notif = JsonRpcNotification {
                jsonrpc: "2.0",
                method: "notifications/tasks/status",
                params: snap.to_mcp_task_json(),
            };
            if let Ok(frame) = encode_json_line(&notif) {
                let _ = tx_notify.try_send(frame);
            }
        }));
    }

    let mut in_flight: JoinSet<()> = JoinSet::new();

    while let Some(line) = lines.next_line().await? {
        // Reap finished background tool tasks without blocking.
        while in_flight.try_join_next().is_some() {}

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: JsonRpcRequest = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let frame = encode_json_line(&JsonRpcError {
                    jsonrpc: "2.0",
                    id: None,
                    error: RpcErrorBody {
                        code: -32700,
                        message: format!("parse error: {err}"),
                    },
                })?;
                let _ = tx.send(frame).await;
                continue;
            }
        };

        // JSON-RPC notifications have no id and expect no response.
        let Some(req_id) = req.id else {
            continue;
        };

        match req.method.as_str() {
            "initialize" => {
                let requested = req
                    .params
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<InitializeParams>(raw.get()).ok())
                    .and_then(|p| p.protocol_version);
                let result = build_initialize_result(requested.as_deref());
                let frame = encode_json_line(&JsonRpcResult {
                    jsonrpc: "2.0",
                    id: req_id.as_ref(),
                    result,
                })?;
                let _ = tx.send(frame).await;
            }
            "ping" => {
                let frame = encode_json_line(&JsonRpcResult {
                    jsonrpc: "2.0",
                    id: req_id.as_ref(),
                    result: EmptyObj {},
                })?;
                let _ = tx.send(frame).await;
            }
            "tools/list" => {
                let frame = encode_json_line(&JsonRpcResult {
                    jsonrpc: "2.0",
                    id: req_id.as_ref(),
                    result: ToolsListResult {
                        tools: cached_tool_definitions(),
                    },
                })?;
                let _ = tx.send(frame).await;
            }
            "tools/call" => {
                let params: ToolCallParams = match req.params {
                    Some(raw) => match serde_json::from_str(raw.get()) {
                        Ok(p) => p,
                        Err(err) => {
                            let frame = encode_json_line(&JsonRpcResult {
                                jsonrpc: "2.0",
                                id: req_id.as_ref(),
                                result: ToolCallResult {
                                    content: [ContentBlock {
                                        kind: "text",
                                        text: format!("error: invalid tool call params: {err}"),
                                    }],
                                    is_error: true,
                                },
                            })?;
                            let _ = tx.send(frame).await;
                            continue;
                        }
                    },
                    None => ToolCallParams {
                        name: String::new(),
                        arguments: None,
                        task: None,
                    },
                };

                let fence_c = Arc::clone(&fence);
                let sessions_c = Arc::clone(&sessions);
                let jobs_c = Arc::clone(&jobs);
                let tx_c = tx.clone();

                in_flight.spawn(async move {
                    let reply = dispatch_tool(
                        &params.name,
                        params.arguments,
                        params.task,
                        &fence_c,
                        &sessions_c,
                        &jobs_c,
                    )
                    .await;
                    let encoded = match reply {
                        DispatchReply::ToolResult(result) => encode_json_line(&JsonRpcResult {
                            jsonrpc: "2.0",
                            id: req_id.as_ref(),
                            result,
                        }),
                        DispatchReply::McpTaskCreated(task_obj) => {
                            encode_json_line(&JsonRpcResult {
                                jsonrpc: "2.0",
                                id: req_id.as_ref(),
                                result: json!({ "task": task_obj }),
                            })
                        }
                    };
                    if let Ok(frame) = encoded {
                        let _ = tx_c.send(frame).await;
                    }
                });
            }
            "tasks/get" => {
                let frame = handle_tasks_get(req_id.as_ref(), req.params, &jobs)?;
                let _ = tx.send(frame).await;
            }
            "tasks/list" => {
                let tasks: Vec<Value> = jobs
                    .list()
                    .into_iter()
                    .map(|s| s.to_mcp_task_json())
                    .collect();
                let frame = encode_json_line(&JsonRpcResult {
                    jsonrpc: "2.0",
                    id: req_id.as_ref(),
                    result: json!({ "tasks": tasks }),
                })?;
                let _ = tx.send(frame).await;
            }
            "tasks/cancel" => {
                let frame = handle_tasks_cancel(req_id.as_ref(), req.params, &jobs)?;
                let _ = tx.send(frame).await;
            }
            "tasks/result" => {
                let jobs_c = Arc::clone(&jobs);
                let tx_c = tx.clone();
                let params_raw = req.params;
                in_flight.spawn(async move {
                    if let Ok(frame) =
                        handle_tasks_result(req_id.as_ref(), params_raw, &jobs_c).await
                    {
                        let _ = tx_c.send(frame).await;
                    }
                });
            }
            other => {
                let frame = encode_json_line(&JsonRpcError {
                    jsonrpc: "2.0",
                    id: Some(req_id.as_ref()),
                    error: RpcErrorBody {
                        code: -32601,
                        message: format!("method not found: {other}"),
                    },
                })?;
                let _ = tx.send(frame).await;
            }
        }
    }

    // Drain in-flight tool calls, release status notifier sender, and flush remaining responses before shutdown.
    while in_flight.join_next().await.is_some() {}
    drop(_wakeup_guard);
    jobs.clear_status_notifier();
    jobs.cancel_all();
    sessions.kill_all();
    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

fn parse_task_id(params: Option<Box<RawValue>>) -> Result<String> {
    let raw = params.ok_or_else(|| anyhow::anyhow!("missing params"))?;
    let parsed: TaskIdParams = serde_json::from_str(raw.get())
        .map_err(|e| anyhow::anyhow!("invalid taskId params: {e}"))?;
    Ok(parsed.task_id)
}

fn handle_tasks_get(
    req_id: &RawValue,
    params: Option<Box<RawValue>>,
    jobs: &JobRegistry,
) -> Result<Vec<u8>> {
    let task_id = match parse_task_id(params) {
        Ok(id) => id,
        Err(err) => {
            return encode_json_line(&JsonRpcError {
                jsonrpc: "2.0",
                id: Some(req_id),
                error: RpcErrorBody {
                    code: -32602,
                    message: err.to_string(),
                },
            });
        }
    };
    match jobs.get(&task_id, false) {
        Some(snap) => encode_json_line(&JsonRpcResult {
            jsonrpc: "2.0",
            id: req_id,
            result: snap.to_mcp_task_json(),
        }),
        None => encode_json_line(&JsonRpcError {
            jsonrpc: "2.0",
            id: Some(req_id),
            error: RpcErrorBody {
                code: -32602,
                message: format!("unknown task '{task_id}'"),
            },
        }),
    }
}

fn handle_tasks_cancel(
    req_id: &RawValue,
    params: Option<Box<RawValue>>,
    jobs: &JobRegistry,
) -> Result<Vec<u8>> {
    let task_id = match parse_task_id(params) {
        Ok(id) => id,
        Err(err) => {
            return encode_json_line(&JsonRpcError {
                jsonrpc: "2.0",
                id: Some(req_id),
                error: RpcErrorBody {
                    code: -32602,
                    message: err.to_string(),
                },
            });
        }
    };
    match jobs.cancel(&task_id) {
        Ok(snap) => encode_json_line(&JsonRpcResult {
            jsonrpc: "2.0",
            id: req_id,
            result: snap.to_mcp_task_json(),
        }),
        Err(err) => encode_json_line(&JsonRpcError {
            jsonrpc: "2.0",
            id: Some(req_id),
            error: RpcErrorBody {
                code: -32602,
                message: err.to_string(),
            },
        }),
    }
}

async fn handle_tasks_result(
    req_id: &RawValue,
    params: Option<Box<RawValue>>,
    jobs: &JobRegistry,
) -> Result<Vec<u8>> {
    let task_id = match parse_task_id(params) {
        Ok(id) => id,
        Err(err) => {
            return encode_json_line(&JsonRpcError {
                jsonrpc: "2.0",
                id: Some(req_id),
                error: RpcErrorBody {
                    code: -32602,
                    message: err.to_string(),
                },
            });
        }
    };

    match jobs.wait(&task_id, MAX_WAIT_MS).await {
        Ok(outcome) => {
            let snap = outcome.snapshot;
            let (text, is_error) = match snap.status {
                JobStatus::Completed => (snap.output.unwrap_or_default(), false),
                JobStatus::Failed => (
                    format!("error: {}", snap.output.unwrap_or(snap.status_message)),
                    true,
                ),
                JobStatus::Cancelled => (snap.output.unwrap_or(snap.status_message), true),
                JobStatus::Working => (
                    format!(
                        "error: task '{}' did not finish within {}ms",
                        snap.id, MAX_WAIT_MS
                    ),
                    true,
                ),
            };
            encode_json_line(&JsonRpcResult {
                jsonrpc: "2.0",
                id: req_id,
                result: ToolCallResult {
                    content: [ContentBlock { kind: "text", text }],
                    is_error,
                },
            })
        }
        Err(err) => encode_json_line(&JsonRpcError {
            jsonrpc: "2.0",
            id: Some(req_id),
            error: RpcErrorBody {
                code: -32602,
                message: err.to_string(),
            },
        }),
    }
}

fn tool_ok(text: String) -> DispatchReply {
    DispatchReply::ToolResult(ToolCallResult {
        content: [ContentBlock { kind: "text", text }],
        is_error: false,
    })
}

fn tool_err(err: impl std::fmt::Display) -> DispatchReply {
    DispatchReply::ToolResult(ToolCallResult {
        content: [ContentBlock {
            kind: "text",
            text: format!("error: {err}"),
        }],
        is_error: true,
    })
}

async fn execute_run_payload(args: RunArgs, fence: RootFence) -> Result<String> {
    let cwd = args
        .cwd
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
    let mut opts = ExecOptions::new(cwd);
    opts.fence = fence;
    if let Some(t) = args.timeout_ms {
        opts.timeout_ms = t;
    }
    if let Some(c) = args.compact {
        opts.compact = c;
    }
    if let Some(m) = args.max_output_bytes {
        opts.max_output_bytes = m;
    }

    let res = execute_command(&args.cmd, &opts).await?;
    record_metric(MetricEvent {
        ts: now_unix_secs(),
        tool: "run".into(),
        verb: res.verb.clone(),
        verbs: vec![res.verb.clone()],
        duration_ms: res.duration_ms,
        raw_bytes: res.raw_bytes,
        output_bytes: res.output_bytes,
        batch_size: 1,
        builtin: res.used_builtin,
        orphan_closed: res.orphan_pipes_closed,
    });
    Ok(format!(
        "[exit={} | {}ms]\n{}",
        res.exit_code, res.duration_ms, res.output
    ))
}

async fn execute_batch_payload(args: RunBatchArgs, fence: RootFence) -> Result<String> {
    let cwd = args
        .cwd
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
    let timeout_ms = args.timeout_ms.unwrap_or(30_000);
    let max_output_bytes = args.max_output_bytes.unwrap_or(DEFAULT_BATCH_BUDGET_BYTES);

    let res = execute_batch(BatchRequest {
        cwd,
        cmds: args.cmds,
        jobs: args.jobs,
        max_output_bytes,
        timeout_ms,
        fence,
    })
    .await?;

    let count = res.items.len();
    let any_builtin = res.items.iter().any(|i| i.used_builtin);
    let any_orphan = res.items.iter().any(|i| i.orphan_pipes_closed);
    let item_verbs: Vec<String> = res.items.iter().map(|i| i.verb.clone()).collect();
    record_metric(MetricEvent {
        ts: now_unix_secs(),
        tool: "run_batch".into(),
        verb: "batch".into(),
        verbs: item_verbs,
        duration_ms: res.total_duration_ms,
        raw_bytes: res.total_raw_bytes,
        output_bytes: res.output_bytes,
        batch_size: count,
        builtin: any_builtin,
        orphan_closed: any_orphan,
    });

    Ok(format!(
        "[batch: {} items | {}ms | {}B inline]\n{}",
        count, res.total_duration_ms, res.output_bytes, res.formatted
    ))
}

async fn dispatch_tool(
    name: &str,
    arguments: Option<Box<RawValue>>,
    task_meta: Option<TaskRequestMeta>,
    fence: &RootFence,
    sessions: &SessionManager,
    jobs: &Arc<JobRegistry>,
) -> DispatchReply {
    let raw_args = arguments.as_deref().map(RawValue::get).unwrap_or("{}");

    match name {
        "run" => {
            let args: RunArgs = match serde_json::from_str(raw_args) {
                Ok(a) => a,
                Err(e) => return tool_err(format!("invalid 'run' arguments: {e}")),
            };
            let summary = args.cmd.clone();
            let fence_owned = fence.clone();

            if let Some(meta) = task_meta {
                let ttl_ms = meta.ttl.unwrap_or(DEFAULT_TASK_TTL_MS);
                let outcome = jobs
                    .launch(
                        JobKind::Run,
                        summary,
                        LaunchMode::McpTask { ttl_ms },
                        execute_run_payload(args, fence_owned),
                    )
                    .await;
                return match outcome {
                    LaunchOutcome::Promoted(snap) => {
                        DispatchReply::McpTaskCreated(snap.to_mcp_task_json())
                    }
                    LaunchOutcome::Immediate(Ok(text)) => tool_ok(text),
                    LaunchOutcome::Immediate(Err(e)) => tool_err(e),
                };
            }

            let effective_wait = args.wait_ms.or_else(env_auto_async_ms);
            if let Some(grace_ms) = effective_wait {
                let outcome = jobs
                    .launch(
                        JobKind::Run,
                        summary,
                        LaunchMode::GraceWindow { grace_ms },
                        execute_run_payload(args, fence_owned),
                    )
                    .await;
                return match outcome {
                    LaunchOutcome::Immediate(Ok(text)) => tool_ok(text),
                    LaunchOutcome::Immediate(Err(e)) => tool_err(e),
                    LaunchOutcome::Promoted(snap) => tool_ok(snap.format_running_handle()),
                };
            }

            match execute_run_payload(args, fence_owned).await {
                Ok(text) => tool_ok(text),
                Err(e) => tool_err(e),
            }
        }
        "run_batch" => {
            let args: RunBatchArgs = match serde_json::from_str(raw_args) {
                Ok(a) => a,
                Err(e) => return tool_err(format!("invalid 'run_batch' arguments: {e}")),
            };
            let summary = format!("batch(cmds={}, jobs={})", args.cmds.len(), args.jobs.len());
            let fence_owned = fence.clone();

            if let Some(meta) = task_meta {
                let ttl_ms = meta.ttl.unwrap_or(DEFAULT_TASK_TTL_MS);
                let outcome = jobs
                    .launch(
                        JobKind::RunBatch,
                        summary,
                        LaunchMode::McpTask { ttl_ms },
                        execute_batch_payload(args, fence_owned),
                    )
                    .await;
                return match outcome {
                    LaunchOutcome::Promoted(snap) => {
                        DispatchReply::McpTaskCreated(snap.to_mcp_task_json())
                    }
                    LaunchOutcome::Immediate(Ok(text)) => tool_ok(text),
                    LaunchOutcome::Immediate(Err(e)) => tool_err(e),
                };
            }

            let effective_wait = args.wait_ms.or_else(env_auto_async_ms);
            if let Some(grace_ms) = effective_wait {
                let outcome = jobs
                    .launch(
                        JobKind::RunBatch,
                        summary,
                        LaunchMode::GraceWindow { grace_ms },
                        execute_batch_payload(args, fence_owned),
                    )
                    .await;
                return match outcome {
                    LaunchOutcome::Immediate(Ok(text)) => tool_ok(text),
                    LaunchOutcome::Immediate(Err(e)) => tool_err(e),
                    LaunchOutcome::Promoted(snap) => tool_ok(snap.format_running_handle()),
                };
            }

            match execute_batch_payload(args, fence_owned).await {
                Ok(text) => tool_ok(text),
                Err(e) => tool_err(e),
            }
        }
        "session" => {
            let args: SessionArgs = match serde_json::from_str(raw_args) {
                Ok(a) => a,
                Err(e) => return tool_err(format!("invalid 'session' arguments: {e}")),
            };
            let timeout_ms = args.timeout_ms.unwrap_or(15_000).min(MAX_WAIT_MS);
            let action = args.action.clone();

            let res = dispatch_session_or_job(args, timeout_ms, sessions, jobs).await;
            match res {
                Ok(out) => {
                    record_metric(MetricEvent {
                        ts: now_unix_secs(),
                        tool: "session".into(),
                        verb: action.clone(),
                        verbs: vec![format!("session:{action}")],
                        duration_ms: 0,
                        raw_bytes: out.len(),
                        output_bytes: out.len(),
                        batch_size: 1,
                        builtin: true,
                        orphan_closed: false,
                    });
                    tool_ok(out)
                }
                Err(e) => tool_err(e),
            }
        }
        other => tool_err(format!("unknown tool '{other}'")),
    }
}

async fn dispatch_session_or_job(
    args: SessionArgs,
    timeout_ms: u64,
    sessions: &SessionManager,
    jobs: &JobRegistry,
) -> Result<String> {
    if args.action == "list" {
        let mut lines = sessions.list_lines();
        for job in jobs.list() {
            lines.push(format!(
                "{}: status={} kind={} elapsed={}ms cmd={}",
                job.id,
                job.status.as_tool_str(),
                job.kind.as_str(),
                job.elapsed_ms,
                job.summary
            ));
        }
        if lines.is_empty() {
            return Ok("[no active sessions or background jobs]".into());
        }
        return Ok(lines.join("\n"));
    }

    if let Some(ref id) = args.id {
        if jobs.contains(id) {
            return match args.action.as_str() {
                "read" => jobs.read_delta(id),
                "wait" => {
                    let outcome = jobs.wait(id, timeout_ms).await?;
                    Ok(JobRegistry::format_wait_outcome(&outcome))
                }
                "kill" => {
                    let snap = jobs.cancel(id)?;
                    Ok(format!(
                        "[status=failed | job_id={}]\n{}",
                        snap.id, snap.status_message
                    ))
                }
                "write" => anyhow::bail!(
                    "job '{id}' is a non-interactive background job; 'write' is only valid for PTY sessions"
                ),
                other => anyhow::bail!(
                    "action '{other}' is not valid for background job '{id}' (use read|wait|kill|list)"
                ),
            };
        }
    }

    sessions
        .handle(
            &args.action,
            args.id,
            args.cmd,
            args.cwd,
            args.input,
            args.wait_for,
            timeout_ms,
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_schema_has_zero_anyof_and_keeps_three_tools() {
        let tools = tool_definitions_json();
        let arr = tools.as_array().expect("tools must be array");
        assert_eq!(arr.len(), 3, "must expose strictly 3 MCP tools");
        let names: Vec<&str> = arr.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["run", "run_batch", "session"]);

        let serialized = serde_json::to_string(&tools).unwrap();
        assert!(!serialized.contains("anyOf"), "schema must have 0 anyOf");
        assert!(!serialized.contains("oneOf"), "schema must have 0 oneOf");
        assert!(serialized.contains("\"wait_ms\""));
        assert!(serialized.contains("\"wait\""));
    }

    #[test]
    fn initialize_negotiates_mcp_tasks_capability_for_2025_11_25() {
        let v_new = build_initialize_result(Some("2025-11-25"));
        assert_eq!(v_new["protocolVersion"], "2025-11-25");
        assert!(v_new["capabilities"]["tasks"].is_object());

        let v_old = build_initialize_result(Some("2024-11-05"));
        assert_eq!(v_old["protocolVersion"], "2024-11-05");
        assert!(v_old["capabilities"]["tasks"].is_null());
    }

    #[tokio::test]
    async fn wait_ms_auto_promotes_slow_run_and_collects_via_session_wait() {
        let fence = RootFence::default();
        let sessions = SessionManager::new(fence.clone());
        let jobs = Arc::new(JobRegistry::new());

        let raw_args = RawValue::from_string(
            json!({
                "cmd": "sleep 0.25 && echo ASYNC_DONE_42",
                "cwd": std::env::temp_dir(),
                "wait_ms": 40,
                "timeout_ms": 5000
            })
            .to_string(),
        )
        .unwrap();

        let reply = dispatch_tool("run", Some(raw_args), None, &fence, &sessions, &jobs).await;
        let first_text = match reply {
            DispatchReply::ToolResult(r) => {
                assert!(!r.is_error, "unexpected error: {}", r.content[0].text);
                r.content[0].text.clone()
            }
            DispatchReply::McpTaskCreated(_) => panic!("expected ToolResult"),
        };
        assert!(
            first_text.contains("[status=running | job_id="),
            "expected running handle, got: {first_text}"
        );
        assert!(
            !first_text.contains("ASYNC_DONE_42"),
            "first running result must never leak stdout"
        );

        let listed = jobs.list();
        assert_eq!(listed.len(), 1);
        let job_id = listed[0].id.clone();

        // Collect via session(action="wait")
        let wait_args = RawValue::from_string(
            json!({
                "action": "wait",
                "id": job_id,
                "timeout_ms": 5000
            })
            .to_string(),
        )
        .unwrap();
        let wait_reply =
            dispatch_tool("session", Some(wait_args), None, &fence, &sessions, &jobs).await;
        let wait_text = match wait_reply {
            DispatchReply::ToolResult(r) => {
                assert!(!r.is_error);
                r.content[0].text.clone()
            }
            DispatchReply::McpTaskCreated(_) => panic!("expected ToolResult"),
        };
        assert!(
            wait_text.contains("[status=completed | job_id=")
                && wait_text.contains("ASYNC_DONE_42"),
            "expected completed payload, got: {wait_text}"
        );

        // Subsequent delta read must not re-send output
        let read_args =
            RawValue::from_string(json!({ "action": "read", "id": job_id }).to_string()).unwrap();
        let read_reply =
            dispatch_tool("session", Some(read_args), None, &fence, &sessions, &jobs).await;
        let read_text = match read_reply {
            DispatchReply::ToolResult(r) => r.content[0].text.clone(),
            DispatchReply::McpTaskCreated(_) => panic!("expected ToolResult"),
        };
        assert!(
            read_text.contains("previously delivered"),
            "got: {read_text}"
        );
    }

    #[tokio::test]
    async fn mcp_tasks_protocol_lifecycle_create_get_result_and_cancel() {
        let fence = RootFence::default();
        let sessions = SessionManager::new(fence.clone());
        let jobs = Arc::new(JobRegistry::new());

        // 1. Create MCP task via params.task
        let raw_args = RawValue::from_string(
            json!({
                "cmd": "sleep 0.1 && echo MCP_TASK_OK",
                "cwd": std::env::temp_dir()
            })
            .to_string(),
        )
        .unwrap();
        let reply = dispatch_tool(
            "run",
            Some(raw_args),
            Some(TaskRequestMeta { ttl: Some(60_000) }),
            &fence,
            &sessions,
            &jobs,
        )
        .await;
        let task_id = match reply {
            DispatchReply::McpTaskCreated(v) => {
                assert_eq!(v["status"], "working");
                v["taskId"].as_str().unwrap().to_owned()
            }
            DispatchReply::ToolResult(r) => {
                panic!(
                    "expected McpTaskCreated, got ToolResult: {}",
                    r.content[0].text
                )
            }
        };

        // 2. tasks/get
        let req_id = RawValue::from_string("1".into()).unwrap();
        let get_params = RawValue::from_string(json!({ "taskId": task_id }).to_string()).unwrap();
        let get_frame = handle_tasks_get(req_id.as_ref(), Some(get_params), &jobs).unwrap();
        let get_json: Value = serde_json::from_slice(&get_frame).unwrap();
        assert_eq!(get_json["result"]["taskId"], task_id);

        // 3. tasks/result awaits completion
        let res_params = RawValue::from_string(json!({ "taskId": task_id }).to_string()).unwrap();
        let res_frame = handle_tasks_result(req_id.as_ref(), Some(res_params), &jobs)
            .await
            .unwrap();
        let res_json: Value = serde_json::from_slice(&res_frame).unwrap();
        assert_eq!(res_json["result"]["isError"], false);
        assert!(res_json["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("MCP_TASK_OK"));

        // 4. tasks/cancel on a long-running task
        let slow_args = RawValue::from_string(
            json!({ "cmd": "sleep 30", "cwd": std::env::temp_dir() }).to_string(),
        )
        .unwrap();
        let slow_reply = dispatch_tool(
            "run",
            Some(slow_args),
            Some(TaskRequestMeta { ttl: None }),
            &fence,
            &sessions,
            &jobs,
        )
        .await;
        let slow_id = match slow_reply {
            DispatchReply::McpTaskCreated(v) => v["taskId"].as_str().unwrap().to_owned(),
            DispatchReply::ToolResult(_) => panic!("expected McpTaskCreated"),
        };
        let cancel_params =
            RawValue::from_string(json!({ "taskId": slow_id }).to_string()).unwrap();
        let cancel_frame =
            handle_tasks_cancel(req_id.as_ref(), Some(cancel_params), &jobs).unwrap();
        let cancel_json: Value = serde_json::from_slice(&cancel_frame).unwrap();
        assert_eq!(cancel_json["result"]["status"], "cancelled");
    }
}
