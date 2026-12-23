use crate::backend::agy;
use crate::types::{
    Backend, BoxFuture, Config, Error, Event, EventRx, ModelInfo, Result, SessionInfo,
    SessionOpts, TurnRequest, TurnResult, Usage,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

const PROTOCOL_VERSION: u64 = 1;

#[derive(Debug, Deserialize)]
struct RpcError {
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Debug, Default, Deserialize)]
#[allow(dead_code)]
struct InitializeResult {
    #[serde(default, alias = "protocolVersion")]
    protocol_version: Option<u64>,
    #[serde(default, alias = "agentCapabilities")]
    agent_capabilities: Option<AgentCapabilities>,
    #[serde(default, alias = "agentInfo")]
    agent_info: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
#[allow(dead_code)]
struct AgentCapabilities {
    #[serde(default)]
    load_session: Option<bool>,
    #[serde(default, rename = "loadSession")]
    load_session_camel: Option<bool>,
    #[serde(default)]
    session_capabilities: Option<Value>,
    #[serde(default, rename = "sessionCapabilities")]
    session_capabilities_camel: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct SessionIdResult {
    #[serde(alias = "sessionId")]
    session_id: String,
}

#[derive(Debug, Deserialize)]
struct SessionListResult {
    #[serde(default)]
    sessions: Vec<WireSession>,
}

#[derive(Debug, Deserialize)]
struct WireSession {
    #[serde(alias = "sessionId")]
    session_id: String,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PermissionOption {
    #[serde(alias = "optionId")]
    option_id: String,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PermissionRequest {
    #[serde(default)]
    options: Vec<PermissionOption>,
}

struct ActiveTurn {
    tx: mpsc::Sender<Event>,
    text: String,
}

type PendingMap = HashMap<u64, oneshot::Sender<Result<Value>>>;
type TurnMap = HashMap<String, ActiveTurn>;

struct ProcState {
    alive: AtomicBool,
    next_id: AtomicU64,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    pending: Mutex<PendingMap>,
    turns: Mutex<TurnMap>,
    stderr_buf: Mutex<String>,
}

impl ProcState {
    fn new(child: Child, stdin: ChildStdin) -> Self {
        Self {
            alive: AtomicBool::new(true),
            next_id: AtomicU64::new(1),
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(Some(child)),
            pending: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            stderr_buf: Mutex::new(String::new()),
        }
    }

    async fn write_json(&self, val: &Value) -> Result<()> {
        let mut line = serde_json::to_string(val)
            .map_err(|e| Error::Protocol(format!("serialize rpc: {e}")))?;
        line.push('\n');
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or_else(|| Error::ProcessExited {
            code: None,
            stderr: "stdin closed".to_string(),
        })?;
        stdin.write_all(line.as_bytes()).await.map_err(|e| Error::ProcessExited {
            code: None,
            stderr: e.to_string(),
        })?;
        stdin.flush().await.map_err(|e| Error::ProcessExited {
            code: None,
            stderr: e.to_string(),
        })?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err(Error::ProcessExited {
                code: None,
                stderr: self.stderr_buf.lock().await.trim().to_string(),
            });
        }

        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if let Err(e) = self.write_json(&msg).await {
            self.pending.lock().await.remove(&id);
            return Err(e);
        }

        match rx.await {
            Ok(res) => res,
            Err(_) => Err(Error::ProcessExited {
                code: None,
                stderr: self.stderr_buf.lock().await.trim().to_string(),
            }),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_json(&msg).await
    }

    async fn fail_all(&self, code: Option<i32>, stderr: String) {
        self.alive.store(false, Ordering::SeqCst);
        let mut pending = self.pending.lock().await;
        for (_, waiter) in pending.drain() {
            let _ = waiter.send(Err(Error::ProcessExited {
                code,
                stderr: stderr.clone(),
            }));
        }
        let mut turns = self.turns.lock().await;
        for (_, turn) in turns.drain() {
            let err_msg = Error::ProcessExited {
                code,
                stderr: stderr.clone(),
            }
            .to_string();
            let _ = turn.tx.send(Event::Error { message: err_msg }).await;
        }
    }
}

struct Inner {
    cfg: Config,
    bin: PathBuf,
    proc: Mutex<Option<Arc<ProcState>>>,
}

pub struct AcpBackend {
    inner: Arc<Inner>,
}

impl AcpBackend {
    pub async fn connect(cfg: Config) -> Result<Self> {
        let bin = agy::find_binary(cfg.binary.as_deref())?;
        let backend = Self {
            inner: Arc::new(Inner {
                cfg,
                bin,
                proc: Mutex::new(None),
            }),
        };
        let _ = backend.ensure_proc().await?;
        Ok(backend)
    }

    async fn ensure_proc(&self) -> Result<Arc<ProcState>> {
        let mut guard = self.inner.proc.lock().await;
        if let Some(existing) = guard.as_ref()
            && existing.alive.load(Ordering::SeqCst)
        {
            return Ok(Arc::clone(existing));
        }

        let proc_state = spawn_and_init(&self.inner.bin, &self.inner.cfg).await?;
        *guard = Some(Arc::clone(&proc_state));
        Ok(proc_state)
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        let proc_state = self.ensure_proc().await?;
        proc_state.request(method, params).await
    }
}

impl Drop for AcpBackend {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.proc.try_lock()
            && let Some(proc_state) = guard.take()
        {
            proc_state.alive.store(false, Ordering::SeqCst);
            if let Ok(mut stdin_guard) = proc_state.stdin.try_lock()
                && let Ok(mut child_guard) = proc_state.child.try_lock()
            {
                let stdin = stdin_guard.take();
                if let Some(child) = child_guard.take()
                    && let Ok(handle) = tokio::runtime::Handle::try_current()
                {
                    handle.spawn(async move {
                        agy::shutdown_child(child, stdin).await;
                    });
                }
            }
        }
    }
}

async fn spawn_and_init(bin: &PathBuf, cfg: &Config) -> Result<Arc<ProcState>> {
    let mut cmd = Command::new(bin);
    cmd.arg("acp").arg("--process-per-session");
    if cfg.allow_all {
        cmd.arg("--dangerously-skip-permissions");
    }
    if !cfg.extra_args.is_empty() {
        cmd.args(&cfg.extra_args);
    }
    if let Some(cwd) = &cfg.cwd {
        cmd.current_dir(agy::clean_path(cwd));
    }
    cmd.envs(&cfg.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| Error::Protocol("failed to open agy acp stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::Protocol("failed to open agy acp stdout".into()))?;
    let stderr = child.stderr.take();

    let state = Arc::new(ProcState::new(child, stdin));

    // Drain stderr into buffer so exit errors include diagnostics.
    if let Some(stderr) = stderr {
        let state_err = Arc::clone(&state);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut buf = state_err.stderr_buf.lock().await;
                if !buf.is_empty() {
                    buf.push('\n');
                }
                buf.push_str(&line);
                if buf.len() > 8192 {
                    let mut cut = buf.len() - 4096;
                    while !buf.is_char_boundary(cut) {
                        cut += 1;
                    }
                    let keep = buf.split_off(cut);
                    *buf = keep;
                }
            }
        });
    }

    // Reader task routes responses, session/update notifications, and permission requests.
    let state_rd = Arc::clone(&state);
    let allow_all = cfg.allow_all;
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            let method = msg.get("method").and_then(|m| m.as_str());
            let id = msg.get("id");

            match (method, id) {
                (Some("session/request_permission"), Some(req_id)) => {
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    let outcome = select_permission_outcome(&params, allow_all);
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": { "outcome": outcome }
                    });
                    let _ = state_rd.write_json(&reply).await;
                }
                (Some("session/update"), None) => {
                    if let Some(params) = msg.get("params") {
                        handle_session_update(&state_rd, params).await;
                    }
                }
                (Some(_other), Some(req_id)) => {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32601, "message": "method not found" }
                    });
                    let _ = state_rd.write_json(&reply).await;
                }
                (None, Some(resp_id)) => {
                    if let Some(id_num) = resp_id.as_u64() {
                        let waiter = state_rd.pending.lock().await.remove(&id_num);
                        if let Some(tx) = waiter {
                            if let Some(err_val) = msg.get("error") {
                                let _ = tx.send(Err(map_rpc_error(err_val)));
                            } else {
                                let result = msg.get("result").cloned().unwrap_or(Value::Null);
                                let _ = tx.send(Ok(result));
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // EOF: child closed stdout / exited.
        let code = if let Some(mut child) = state_rd.child.lock().await.take() {
            match tokio::time::timeout(std::time::Duration::from_millis(500), child.wait()).await {
                Ok(Ok(status)) => status.code(),
                _ => {
                    let _ = child.kill().await;
                    child.wait().await.ok().and_then(|s| s.code())
                }
            }
        } else {
            None
        };
        let stderr = state_rd.stderr_buf.lock().await.trim().to_string();
        state_rd.fail_all(code, stderr).await;
    });

    // Send initialize handshake (accepting both camelCase and snake_case keys).
    let init_val = state
        .request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": "gravpath",
                    "version": crate::types::VERSION,
                }
            }),
        )
        .await?;
    let _parsed: InitializeResult = serde_json::from_value(init_val)
        .map_err(|e| Error::Protocol(format!("invalid initialize response: {e}")))?;

    Ok(state)
}

fn map_rpc_error(err_val: &Value) -> Error {
    let parsed: RpcError = match serde_json::from_value(err_val.clone()) {
        Ok(e) => e,
        Err(_) => return Error::Protocol(err_val.to_string()),
    };
    match parsed.code {
        -32000 => Error::AuthRequired(parsed.message),
        -32002 => Error::SessionNotFound(parsed.message),
        code => Error::Protocol(format!("rpc {code}: {}", parsed.message)),
    }
}

fn select_permission_outcome(params: &Value, allow_all: bool) -> Value {
    let parsed: PermissionRequest =
        serde_json::from_value(params.clone()).unwrap_or(PermissionRequest { options: Vec::new() });

    let chosen = if allow_all {
        parsed
            .options
            .iter()
            .find(|o| {
                o.kind
                    .as_deref()
                    .map(|k| k.to_ascii_lowercase().contains("allow"))
                    .unwrap_or(false)
            })
            .or_else(|| parsed.options.first())
    } else {
        parsed
            .options
            .iter()
            .find(|o| {
                o.kind
                    .as_deref()
                    .map(|k| {
                        let kl = k.to_ascii_lowercase();
                        kl.contains("reject") || kl.contains("deny")
                    })
                    .unwrap_or(false)
            })
    };

    if let Some(opt) = chosen {
        json!({
            "outcome": "selected",
            "optionId": opt.option_id,
        })
    } else {
        json!({ "outcome": "cancelled" })
    }
}

async fn handle_session_update(state: &ProcState, params: &Value) {
    let sid = params
        .get("sessionId")
        .or_else(|| params.get("session_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let update = params.get("update").cloned().unwrap_or(Value::Null);
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("session_update"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let event = match kind {
        "agent_message_chunk" => {
            let text = update
                .pointer("/content/text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Event::Text { text }
        }
        "agent_thought_chunk" => {
            let text = update
                .pointer("/content/text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Event::Thought { text }
        }
        "tool_call" => {
            let name = update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let input = update
                .get("rawInput")
                .or_else(|| update.get("input"))
                .cloned()
                .unwrap_or(Value::Null);
            Event::ToolCall { name, input }
        }
        "tool_call_update" => {
            let status = update.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if status == "completed" || status == "failed" {
                let name = update
                    .get("title")
                    .or_else(|| update.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let output = update
                    .get("rawOutput")
                    .or_else(|| update.get("output"))
                    .cloned()
                    .unwrap_or(Value::Null);
                Event::ToolResult {
                    name,
                    output,
                    is_error: status == "failed",
                }
            } else {
                Event::Raw { payload: update }
            }
        }
        _ => Event::Raw { payload: update },
    };

    let tx = {
        let mut turns = state.turns.lock().await;
        if let Some(turn) = turns.get_mut(sid) {
            if let Event::Text { text } = &event {
                turn.text.push_str(text);
            }
            Some(turn.tx.clone())
        } else {
            None
        }
    };

    if let Some(tx) = tx {
        let _ = tx.send(event).await;
    }
}

fn extract_usage(result: &Value) -> Usage {
    if let Some(u) = result.pointer("/_meta/antigravity/turnUsage")
        && let Ok(parsed) = serde_json::from_value::<Usage>(u.clone())
    {
        return parsed;
    }
    if let Some(u) = result.get("usage")
        && let Ok(parsed) = serde_json::from_value::<Usage>(u.clone())
    {
        return parsed;
    }
    Usage::default()
}

impl Backend for AcpBackend {
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> {
        Box::pin(async move { agy::models(&self.inner.bin, &self.inner.cfg.env).await })
    }

    fn create_session(&self, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        Box::pin(async move {
            let cwd = opts
                .cwd
                .as_deref()
                .or(self.inner.cfg.cwd.as_deref())
                .map(agy::clean_path);
            let mut params = json!({
                "mcpServers": [],
            });
            if let Some(dir) = &cwd {
                params["cwd"] = json!(dir.to_string_lossy());
            }
            let model = opts.model.or_else(|| self.inner.cfg.model.clone());
            if let Some(m) = &model {
                params["model"] = json!(m);
            }

            let val = self.rpc("session/new", params).await?;
            let parsed: SessionIdResult = serde_json::from_value(val)
                .map_err(|e| Error::Protocol(format!("invalid session/new response: {e}")))?;

            if let Some(m) = &model {
                let _ = self
                    .rpc(
                        "session/set_model",
                        json!({ "sessionId": parsed.session_id, "modelId": m }),
                    )
                    .await;
            }
            if let Some(mode) = &opts.mode {
                let _ = self
                    .rpc(
                        "session/set_mode",
                        json!({ "sessionId": parsed.session_id, "modeId": mode }),
                    )
                    .await;
            }

            Ok(SessionInfo {
                id: parsed.session_id,
                cwd,
                model,
                title: None,
            })
        })
    }

    fn resume_session(&self, id: &str, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        let id = id.to_string();
        Box::pin(async move {
            let cwd = opts
                .cwd
                .as_deref()
                .or(self.inner.cfg.cwd.as_deref())
                .map(agy::clean_path);
            let mut params = json!({ "sessionId": id });
            if let Some(dir) = &cwd {
                params["cwd"] = json!(dir.to_string_lossy());
            }
            let val = self.rpc("session/resume", params).await?;
            let parsed: SessionIdResult = serde_json::from_value(val)
                .map_err(|e| Error::Protocol(format!("invalid session/resume response: {e}")))?;

            let model = opts.model.or_else(|| self.inner.cfg.model.clone());
            if let Some(m) = &model {
                let _ = self
                    .rpc(
                        "session/set_model",
                        json!({ "sessionId": parsed.session_id, "modelId": m }),
                    )
                    .await;
            }
            if let Some(mode) = &opts.mode {
                let _ = self
                    .rpc(
                        "session/set_mode",
                        json!({ "sessionId": parsed.session_id, "modeId": mode }),
                    )
                    .await;
            }

            Ok(SessionInfo {
                id: parsed.session_id,
                cwd,
                model,
                title: None,
            })
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
        Box::pin(async move {
            let val = self.rpc("session/list", json!({})).await?;
            let parsed: SessionListResult = serde_json::from_value(val)
                .map_err(|e| Error::Protocol(format!("invalid session/list response: {e}")))?;
            Ok(parsed
                .sessions
                .into_iter()
                .map(|s| SessionInfo {
                    id: s.session_id,
                    cwd: s.cwd,
                    model: s.model,
                    title: s.title,
                })
                .collect())
        })
    }

    fn close_session(&self, id: &str) -> BoxFuture<'_, Result<()>> {
        let id = id.to_string();
        Box::pin(async move {
            let _ = self.rpc("session/close", json!({ "sessionId": id })).await?;
            Ok(())
        })
    }

    fn send_turn(&self, session_id: &str, req: TurnRequest) -> BoxFuture<'_, Result<EventRx>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(256);

            let mut req = req;
            if req.model.is_none() {
                req.model = self.inner.cfg.model.clone();
            }

            if req.schema.is_some() {
                let bin = self.inner.bin.clone();
                let env = self.inner.cfg.env.clone();
                let cwd = self.inner.cfg.cwd.clone();
                let allow_all = self.inner.cfg.allow_all;
                let extra_args = self.inner.cfg.extra_args.clone();
                tokio::spawn(async move {
                    match agy::oneshot_schema(
                        &bin,
                        &env,
                        cwd.as_deref(),
                        Some(&session_id),
                        &req,
                        allow_all,
                        &extra_args,
                    )
                    .await
                    {
                        Ok(res) => {
                            if !res.text.is_empty() {
                                let _ = tx.send(Event::Text { text: res.text.clone() }).await;
                            }
                            let _ = tx.send(Event::Done(res)).await;
                        }
                        Err(e) => {
                            let _ = tx.send(Event::Error { message: e.to_string() }).await;
                        }
                    }
                });
                return Ok(rx);
            }

            let proc_state = self.ensure_proc().await?;
            if let Some(model) = &req.model {
                let _ = proc_state
                    .request(
                        "session/set_model",
                        json!({ "sessionId": session_id, "modelId": model }),
                    )
                    .await;
            }

            proc_state.turns.lock().await.insert(
                session_id.clone(),
                ActiveTurn {
                    tx: tx.clone(),
                    text: String::new(),
                },
            );

            let params = json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": req.prompt }],
            });

            let proc_bg = Arc::clone(&proc_state);
            let sid_bg = session_id.clone();
            let timeout_ms = req.timeout_ms;
            tokio::spawn(async move {
                let start = Instant::now();
                let fut = proc_bg.request("session/prompt", params);
                let rpc_res = if let Some(ms) = timeout_ms {
                    match tokio::time::timeout(std::time::Duration::from_millis(ms), fut).await {
                        Ok(r) => r,
                        Err(_) => {
                            let _ = proc_bg
                                .notify("session/cancel", json!({ "sessionId": sid_bg }))
                                .await;
                            Err(Error::Timeout)
                        }
                    }
                } else {
                    fut.await
                };

                let finished = proc_bg.turns.lock().await.remove(&sid_bg);
                let accumulated_text = finished.map(|t| t.text).unwrap_or_default();

                match rpc_res {
                    Ok(val) => {
                        let status = val
                            .get("stopReason")
                            .or_else(|| val.get("stop_reason"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("end_turn")
                            .to_string();
                        let usage = extract_usage(&val);
                        let duration_ms = start.elapsed().as_millis() as u64;
                        let _ = tx
                            .send(Event::Done(TurnResult {
                                session_id: sid_bg,
                                status,
                                text: accumulated_text,
                                structured_output: None,
                                usage,
                                duration_ms,
                            }))
                            .await;
                    }
                    Err(e) => {
                        let _ = tx.send(Event::Error { message: e.to_string() }).await;
                    }
                }
            });

            Ok(rx)
        })
    }

    fn cancel_turn(&self, session_id: &str) -> BoxFuture<'_, Result<()>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            let proc_state = self.ensure_proc().await?;
            proc_state
                .notify("session/cancel", json!({ "sessionId": session_id }))
                .await
        })
    }

    fn acp_raw(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
        let method = method.to_string();
        Box::pin(async move { self.rpc(&method, params).await })
    }
}
