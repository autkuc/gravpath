use crate::types::{
    Backend, Error, Event, Result, SessionInfo, SessionOpts, TARGET_AGY_VERSION, TurnRequest,
    TurnResult, VERSION,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;
const ERR_AUTH_REQUIRED: i64 = -32000;
const ERR_TIMEOUT: i64 = -32001;
const ERR_SESSION_NOT_FOUND: i64 = -32002;

pub async fn run(backend: Arc<dyn Backend>) -> Result<()> {
    // Bridge std::io::{stdin,stdout} without requiring tokio's `io-std` feature.
    let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(32);
    std::thread::spawn(move || {
        use std::io::Read;
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 8192];
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || in_tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let (mut pump_write, server_read) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        while let Some(chunk) = in_rx.recv().await {
            if pump_write.write_all(&chunk).await.is_err() {
                break;
            }
        }
    });

    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(32);
    let (server_write, mut pump_read) = tokio::io::duplex(64 * 1024);
    let out_pump = tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        while let Ok(n) = pump_read.read(&mut buf).await {
            if n == 0 || out_tx.send(buf[..n].to_vec()).await.is_err() {
                break;
            }
        }
    });
    let out_thread = std::thread::spawn(move || {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        while let Some(chunk) = out_rx.blocking_recv() {
            if stdout.write_all(&chunk).is_err() || stdout.flush().is_err() {
                break;
            }
        }
    });

    let res = run_io(backend, BufReader::new(server_read), server_write).await;
    let _ = out_pump.await;
    let _ = out_thread.join();
    res
}

pub async fn run_io<R, W>(backend: Arc<dyn Backend>, mut reader: R, mut writer: W) -> Result<()>
where
    R: AsyncBufRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::channel::<String>(256);

    let writer_task = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if let Err(err) = writer.write_all(line.as_bytes()).await {
                eprintln!("gravpath acp: write error: {err}");
                break;
            }
            if let Err(err) = writer.write_all(b"\n").await {
                eprintln!("gravpath acp: write newline error: {err}");
                break;
            }
            if let Err(err) = writer.flush().await {
                eprintln!("gravpath acp: flush error: {err}");
                break;
            }
        }
    });

    let mut tasks = JoinSet::new();
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("gravpath acp: invalid json: {err}");
                send_error(&tx, Value::Null, ERR_PARSE, format!("parse error: {err}")).await;
                continue;
            }
        };

        let Some(obj) = msg.as_object() else {
            send_error(
                &tx,
                Value::Null,
                ERR_INVALID_REQUEST,
                "request must be a JSON object".to_string(),
            )
            .await;
            continue;
        };

        let id = obj.get("id").cloned();
        let Some(method) = obj.get("method").and_then(Value::as_str).map(str::to_owned) else {
            send_error(
                &tx,
                id.unwrap_or(Value::Null),
                ERR_INVALID_REQUEST,
                "missing or non-string method".to_string(),
            )
            .await;
            continue;
        };
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

        let backend = Arc::clone(&backend);
        let tx = tx.clone();

        tasks.spawn(async move {
            handle_message(backend, tx, id, method, params).await;
        });

        while let Some(res) = tasks.try_join_next() {
            if let Err(err) = res {
                eprintln!("gravpath acp: task join error: {err}");
            }
        }
    }

    while let Some(res) = tasks.join_next().await {
        if let Err(err) = res {
            eprintln!("gravpath acp: task join error: {err}");
        }
    }

    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

async fn handle_message(
    backend: Arc<dyn Backend>,
    tx: mpsc::Sender<String>,
    id: Option<Value>,
    method: String,
    params: Value,
) {
    let result = match method.as_str() {
        "initialize" => Ok(json!({
            "protocolVersion": 1,
            "agentInfo": {
                "name": "gravpath",
                "version": VERSION,
            },
            "agentCapabilities": {
                "loadSession": true,
                "sessionCapabilities": {
                    "resume": {},
                    "list": {},
                    "close": {},
                }
            },
            "_meta": {
                "targetAgyVersion": TARGET_AGY_VERSION,
            }
        })),
        "session/new" => handle_session_new(backend, params).await,
        "session/resume" => handle_session_resume(backend, params).await,
        "session/list" => handle_session_list(backend).await,
        "session/close" => handle_session_close(backend, params).await,
        "session/prompt" => handle_session_prompt(backend, &tx, params).await,
        "session/cancel" => handle_session_cancel(backend, params).await,
        other => match crate::transform::dispatch(
            backend.as_ref(),
            crate::types::Mode::Acp,
            None,
            crate::transform::Incoming::AcpRaw {
                method: other.to_string(),
                params,
            },
        )
        .await
        {
            Ok(crate::transform::RouteOutcome::Raw(v)) => Ok(v),
            Ok(crate::transform::RouteOutcome::Stream(_)) => Err(Error::Protocol(
                "unexpected stream for raw ACP request".into(),
            )),
            Err(e) => Err(e),
        },
    };

    if let Some(req_id) = id {
        match result {
            Ok(value) => send_result(&tx, req_id, value).await,
            Err(err) => {
                let (code, message) = map_error(&err);
                send_error(&tx, req_id, code, message).await;
            }
        }
    } else if let Err(err) = result {
        eprintln!("gravpath acp: notification {method} failed: {err}");
    }
}

async fn handle_session_new(backend: Arc<dyn Backend>, params: Value) -> Result<Value> {
    let opts = parse_session_opts(&params);
    let info = backend.create_session(opts).await?;
    Ok(session_info_to_acp(&info))
}

async fn handle_session_resume(backend: Arc<dyn Backend>, params: Value) -> Result<Value> {
    let session_id = extract_session_id(&params)?;
    let opts = parse_session_opts(&params);
    let info = backend.resume_session(&session_id, opts).await?;
    Ok(session_info_to_acp(&info))
}

async fn handle_session_list(backend: Arc<dyn Backend>) -> Result<Value> {
    let sessions = backend.list_sessions().await?;
    let list: Vec<Value> = sessions.iter().map(session_info_to_acp).collect();
    Ok(json!({ "sessions": list }))
}

async fn handle_session_close(backend: Arc<dyn Backend>, params: Value) -> Result<Value> {
    let session_id = extract_session_id(&params)?;
    backend.close_session(&session_id).await?;
    Ok(json!({}))
}

async fn handle_session_cancel(backend: Arc<dyn Backend>, params: Value) -> Result<Value> {
    let session_id = extract_session_id(&params)?;
    backend.cancel_turn(&session_id).await?;
    Ok(json!({}))
}

async fn handle_session_prompt(
    backend: Arc<dyn Backend>,
    tx: &mpsc::Sender<String>,
    params: Value,
) -> Result<Value> {
    let session_id = extract_session_id(&params)?;
    let prompt = extract_prompt(&params)?;
    let model = params
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let schema = params.get("schema").cloned();
    let timeout_ms = params
        .get("timeoutMs")
        .or_else(|| params.get("timeout_ms"))
        .and_then(Value::as_u64);

    let req = TurnRequest {
        prompt,
        model,
        schema,
        timeout_ms,
    };

    let mut rx = backend.send_turn(&session_id, req).await?;
    let mut done: Option<TurnResult> = None;
    let mut accumulated_text = String::new();
    let mut last_error: Option<String> = None;

    while let Some(event) = rx.recv().await {
        match event {
            Event::Text { ref text } => {
                accumulated_text.push_str(text);
                send_notification(
                    tx,
                    "session/update",
                    json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": text }
                        }
                    }),
                )
                .await;
            }
            Event::Thought { ref text } => {
                send_notification(
                    tx,
                    "session/update",
                    json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": { "type": "text", "text": text }
                        }
                    }),
                )
                .await;
            }
            Event::ToolCall { ref name, ref input } => {
                send_notification(
                    tx,
                    "session/update",
                    json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "tool_call",
                            "title": name,
                            "rawInput": input
                        }
                    }),
                )
                .await;
            }
            Event::ToolResult {
                ref name,
                ref output,
                is_error,
            } => {
                send_notification(
                    tx,
                    "session/update",
                    json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "title": name,
                            "status": if is_error { "failed" } else { "completed" },
                            "rawOutput": output
                        }
                    }),
                )
                .await;
            }
            Event::Raw { ref payload } => {
                send_notification(
                    tx,
                    "session/update",
                    json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "raw",
                            "payload": payload
                        }
                    }),
                )
                .await;
            }
            Event::Error { message } => {
                send_notification(
                    tx,
                    "session/update",
                    json!({
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "error",
                            "message": message
                        }
                    }),
                )
                .await;
                last_error = Some(message);
            }
            Event::Done(result) => {
                done = Some(result);
            }
        }
    }

    if let Some(res) = done {
        let stop_reason = if res.status.is_empty() {
            "end_turn".to_string()
        } else {
            res.status
        };
        let mut out = json!({
            "sessionId": res.session_id,
            "stopReason": stop_reason,
            "text": res.text,
            "usage": {
                "inputTokens": res.usage.input_tokens,
                "outputTokens": res.usage.output_tokens,
                "thinkingTokens": res.usage.thinking_tokens,
                "cacheReadTokens": res.usage.cache_read_tokens,
                "totalTokens": res.usage.total_tokens,
            },
            "durationMs": res.duration_ms,
        });
        if let Some(structured) = res.structured_output {
            out["structuredOutput"] = structured;
        }
        Ok(out)
    } else if let Some(msg) = last_error {
        Err(Error::Protocol(msg))
    } else {
        Ok(json!({
            "sessionId": session_id,
            "stopReason": "end_turn",
            "text": accumulated_text,
        }))
    }
}

fn parse_session_opts(params: &Value) -> SessionOpts {
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let model = params
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mode = params
        .get("mode")
        .and_then(Value::as_str)
        .map(str::to_owned);
    SessionOpts { cwd, model, mode }
}

fn session_info_to_acp(info: &SessionInfo) -> Value {
    let mut obj = json!({
        "sessionId": info.id,
    });
    if let Some(ref cwd) = info.cwd {
        obj["cwd"] = json!(cwd);
    }
    if let Some(ref model) = info.model {
        obj["model"] = json!(model);
    }
    if let Some(ref title) = info.title {
        obj["title"] = json!(title);
    }
    obj
}

fn extract_session_id(params: &Value) -> Result<String> {
    params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidRequest("missing sessionId".to_string()))
}

fn extract_prompt(params: &Value) -> Result<String> {
    match params.get("prompt") {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Array(blocks)) => {
            let mut out = String::new();
            for block in blocks {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
            Ok(out)
        }
        _ => Err(Error::InvalidRequest("missing prompt".to_string())),
    }
}

fn map_error(err: &Error) -> (i64, String) {
    match err {
        Error::AuthRequired(_) => (ERR_AUTH_REQUIRED, err.to_string()),
        Error::SessionNotFound(_) => (ERR_SESSION_NOT_FOUND, err.to_string()),
        Error::InvalidRequest(_) => (ERR_INVALID_PARAMS, err.to_string()),
        Error::Unsupported(_) => (ERR_METHOD_NOT_FOUND, err.to_string()),
        Error::Timeout => (ERR_TIMEOUT, err.to_string()),
        _ => (ERR_INTERNAL, err.to_string()),
    }
}

async fn send_result(tx: &mpsc::Sender<String>, id: Value, result: Value) {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = tx.send(line).await;
    }
}

async fn send_error(tx: &mpsc::Sender<String>, id: Value, code: i64, message: String) {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = tx.send(line).await;
    }
}

async fn send_notification(tx: &mpsc::Sender<String>, method: &str, params: Value) {
    let payload = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = tx.send(line).await;
    }
}
