use crate::types::{
    Backend, Error, Event, Result, SessionOpts, TARGET_AGY_VERSION, TurnRequest, TurnResult,
    VERSION,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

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
                eprintln!("gravpath stdio: write error: {err}");
                break;
            }
            if let Err(err) = writer.write_all(b"\n").await {
                eprintln!("gravpath stdio: write newline error: {err}");
                break;
            }
            if let Err(err) = writer.flush().await {
                eprintln!("gravpath stdio: flush error: {err}");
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
                eprintln!("gravpath stdio: invalid json: {err}");
                send_error(&tx, Value::Null, format!("invalid json: {err}")).await;
                continue;
            }
        };

        let Some(obj) = msg.as_object() else {
            send_error(&tx, Value::Null, "request must be a JSON object".to_string()).await;
            continue;
        };

        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let Some(op) = obj.get("op").and_then(Value::as_str).map(str::to_owned) else {
            send_error(&tx, id, "missing or non-string op".to_string()).await;
            continue;
        };
        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

        let backend = Arc::clone(&backend);
        let tx = tx.clone();

        tasks.spawn(async move {
            match dispatch(backend, &tx, &id, &op, params).await {
                Ok(data) => send_ok(&tx, id, data).await,
                Err(err) => send_error(&tx, id, err.to_string()).await,
            }
        });

        while let Some(res) = tasks.try_join_next() {
            if let Err(err) = res {
                eprintln!("gravpath stdio: task join error: {err}");
            }
        }
    }

    while let Some(res) = tasks.join_next().await {
        if let Err(err) = res {
            eprintln!("gravpath stdio: task join error: {err}");
        }
    }

    drop(tx);
    let _ = writer_task.await;
    Ok(())
}

async fn dispatch(
    backend: Arc<dyn Backend>,
    tx: &mpsc::Sender<String>,
    id: &Value,
    op: &str,
    params: Value,
) -> Result<Value> {
    match op {
        "version" => Ok(json!({
            "version": VERSION,
            "target_agy_version": TARGET_AGY_VERSION,
        })),
        "models" => {
            let models = backend.models().await?;
            serde_json::to_value(models).map_err(|e| Error::Protocol(e.to_string()))
        }
        "run" => {
            let req = parse_turn_request(&params)?;
            let provided_sid = params
                .get("session_id")
                .or_else(|| params.get("sessionId"))
                .and_then(Value::as_str)
                .map(str::to_owned);

            let (session_id, ephemeral) = match provided_sid {
                Some(sid) => (sid, false),
                None => {
                    let opts = parse_session_opts(&params);
                    let info = backend.create_session(opts).await?;
                    (info.id, true)
                }
            };

            let turn_res = stream_turn(&backend, tx, id, &session_id, req).await;
            if ephemeral {
                let _ = backend.close_session(&session_id).await;
            }
            turn_res
        }
        "session.create" => {
            let opts = parse_session_opts(&params);
            let info = backend.create_session(opts).await?;
            serde_json::to_value(info).map_err(|e| Error::Protocol(e.to_string()))
        }
        "session.resume" => {
            let session_id = extract_session_id(&params)?;
            let opts = parse_session_opts(&params);
            let info = backend.resume_session(&session_id, opts).await?;
            serde_json::to_value(info).map_err(|e| Error::Protocol(e.to_string()))
        }
        "session.list" => {
            let sessions = backend.list_sessions().await?;
            serde_json::to_value(sessions).map_err(|e| Error::Protocol(e.to_string()))
        }
        "session.send" => {
            let session_id = extract_session_id(&params)?;
            let req = parse_turn_request(&params)?;
            stream_turn(&backend, tx, id, &session_id, req).await
        }
        "session.cancel" => {
            let session_id = extract_session_id(&params)?;
            backend.cancel_turn(&session_id).await?;
            Ok(json!({ "cancelled": true }))
        }
        "session.close" => {
            let session_id = extract_session_id(&params)?;
            backend.close_session(&session_id).await?;
            Ok(json!({ "closed": true }))
        }
        other => Err(Error::InvalidRequest(format!("unknown op: {other}"))),
    }
}

async fn stream_turn(
    backend: &Arc<dyn Backend>,
    tx: &mpsc::Sender<String>,
    id: &Value,
    session_id: &str,
    req: TurnRequest,
) -> Result<Value> {
    let mut rx = backend.send_turn(session_id, req).await?;
    let mut done: Option<TurnResult> = None;
    let mut last_error: Option<String> = None;

    while let Some(event) = rx.recv().await {
        send_event(tx, id, &event).await;
        match event {
            Event::Done(result) => done = Some(result),
            Event::Error { message } => last_error = Some(message),
            _ => {}
        }
    }

    if let Some(res) = done {
        serde_json::to_value(res).map_err(|e| Error::Protocol(e.to_string()))
    } else if let Some(msg) = last_error {
        Err(Error::Protocol(msg))
    } else {
        Ok(json!({ "session_id": session_id }))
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

fn extract_session_id(params: &Value) -> Result<String> {
    params
        .get("session_id")
        .or_else(|| params.get("sessionId"))
        .or_else(|| params.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidRequest("missing session_id".to_string()))
}

fn parse_turn_request(params: &Value) -> Result<TurnRequest> {
    let prompt = params
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| Error::InvalidRequest("missing prompt".to_string()))?;
    let model = params
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let schema = params.get("schema").cloned();
    let timeout_ms = params
        .get("timeout_ms")
        .or_else(|| params.get("timeoutMs"))
        .and_then(Value::as_u64);
    Ok(TurnRequest {
        prompt,
        model,
        schema,
        timeout_ms,
    })
}

async fn send_event(tx: &mpsc::Sender<String>, id: &Value, event: &Event) {
    let payload = json!({
        "id": id,
        "type": "event",
        "event": event,
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = tx.send(line).await;
    }
}

async fn send_ok(tx: &mpsc::Sender<String>, id: Value, data: Value) {
    let payload = json!({
        "id": id,
        "type": "ok",
        "data": data,
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = tx.send(line).await;
    }
}

async fn send_error(tx: &mpsc::Sender<String>, id: Value, message: String) {
    let payload = json!({
        "id": id,
        "type": "error",
        "message": message,
    });
    if let Ok(line) = serde_json::to_string(&payload) {
        let _ = tx.send(line).await;
    }
}
