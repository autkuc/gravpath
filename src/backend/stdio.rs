#![cfg(feature = "stdio")]

// Subprocess NDJSON stdio backend speaking gravpath's stdio frontend protocol.
use crate::backend::agy;
use crate::types::{
    Backend, BoxFuture, Config, Error, Event, EventRx, ModelInfo, Result, SessionInfo,
    SessionOpts, TurnRequest,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

struct PendingCall {
    done: oneshot::Sender<Result<Value>>,
    events: Option<mpsc::Sender<Event>>,
}

struct ProcState {
    alive: AtomicBool,
    next_id: AtomicU64,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    pending: Mutex<HashMap<u64, PendingCall>>,
}

impl ProcState {
    fn new(child: Child, stdin: ChildStdin) -> Self {
        Self {
            alive: AtomicBool::new(true),
            next_id: AtomicU64::new(1),
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(Some(child)),
            pending: Mutex::new(HashMap::new()),
        }
    }

    async fn call(
        &self,
        op: &str,
        params: Value,
        events: Option<mpsc::Sender<Event>>,
    ) -> Result<Value> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err(Error::ProcessExited {
                code: None,
                stderr: "stdio backend exited".into(),
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .await
            .insert(id, PendingCall { done: tx, events });

        let mut line = serde_json::to_string(&json!({
            "id": id,
            "op": op,
            "params": params,
        }))
        .map_err(|e| Error::Protocol(e.to_string()))?;
        line.push('\n');

        let write_res = {
            let mut guard = self.stdin.lock().await;
            match guard.as_mut() {
                Some(stdin) => match stdin.write_all(line.as_bytes()).await {
                    Ok(()) => stdin.flush().await,
                    Err(e) => Err(e),
                },
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "stdin closed",
                )),
            }
        };
        if let Err(e) = write_res {
            self.pending.lock().await.remove(&id);
            return Err(Error::ProcessExited {
                code: None,
                stderr: e.to_string(),
            });
        }

        rx.await.unwrap_or_else(|_| {
            Err(Error::ProcessExited {
                code: None,
                stderr: "stdio backend closed response channel".into(),
            })
        })
    }

    async fn fail_all(&self, msg: String) {
        self.alive.store(false, Ordering::SeqCst);
        let mut pending = self.pending.lock().await;
        for (_, call) in pending.drain() {
            if let Some(ev_tx) = call.events {
                let _ = ev_tx.send(Event::Error { message: msg.clone() }).await;
            }
            let _ = call.done.send(Err(Error::ProcessExited {
                code: None,
                stderr: msg.clone(),
            }));
        }
    }
}

pub struct StdioBackend {
    state: Arc<ProcState>,
    model: Option<String>,
}

impl StdioBackend {
    pub async fn connect(cfg: Config) -> Result<Self> {
        let bin = cfg.binary.ok_or_else(|| {
            Error::InvalidRequest("--input stdio requires --bin <COMMAND>".into())
        })?;
        let mut cmd = Command::new(bin);
        if !cfg.extra_args.is_empty() {
            cmd.args(&cfg.extra_args);
        }
        if let Some(cwd) = &cfg.cwd {
            cmd.current_dir(agy::clean_path(cwd));
        }
        cmd.envs(&cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);

        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Protocol("failed to open stdio backend stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Protocol("failed to open stdio backend stdout".into()))?;

        let state = Arc::new(ProcState::new(child, stdin));
        let rd_state = Arc::clone(&state);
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
                let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "event" => {
                        let ev_tx = rd_state
                            .pending
                            .lock()
                            .await
                            .get(&id)
                            .and_then(|c| c.events.clone());
                        if let Some(tx) = ev_tx
                            && let Some(ev_val) = msg.get("event")
                            && let Ok(ev) = serde_json::from_value::<Event>(ev_val.clone())
                        {
                            let _ = tx.send(ev).await;
                        }
                    }
                    "ok" => {
                        if let Some(call) = rd_state.pending.lock().await.remove(&id) {
                            let data = msg.get("data").cloned().unwrap_or(Value::Null);
                            let _ = call.done.send(Ok(data));
                        }
                    }
                    "error" => {
                        if let Some(call) = rd_state.pending.lock().await.remove(&id) {
                            let message = msg
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("stdio backend error")
                                .to_string();
                            if let Some(tx) = call.events {
                                let _ = tx.send(Event::Error { message: message.clone() }).await;
                            }
                            let _ = call.done.send(Err(Error::Protocol(message)));
                        }
                    }
                    _ => {}
                }
            }
            rd_state.fail_all("stdio backend closed stdout".into()).await;
        });

        Ok(Self {
            state,
            model: cfg.model,
        })
    }
}

impl Drop for StdioBackend {
    fn drop(&mut self) {
        self.state.alive.store(false, Ordering::SeqCst);
        if let Ok(mut stdin_guard) = self.state.stdin.try_lock()
            && let Ok(mut child_guard) = self.state.child.try_lock()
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

impl Backend for StdioBackend {
    fn supports_raw_acp(&self) -> bool {
        false
    }

    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> {
        Box::pin(async move {
            let val = self.state.call("models", json!({}), None).await?;
            serde_json::from_value(val)
                .map_err(|e| Error::Protocol(format!("invalid models response: {e}")))
        })
    }

    fn create_session(&self, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        Box::pin(async move {
            let opts = SessionOpts {
                model: opts.model.or_else(|| self.model.clone()),
                ..opts
            };
            let params = serde_json::to_value(&opts).map_err(|e| Error::Protocol(e.to_string()))?;
            let val = self.state.call("session.create", params, None).await?;
            serde_json::from_value(val)
                .map_err(|e| Error::Protocol(format!("invalid session.create response: {e}")))
        })
    }

    fn resume_session(&self, id: &str, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        let id = id.to_string();
        Box::pin(async move {
            let mut params = serde_json::to_value(&SessionOpts {
                model: opts.model.or_else(|| self.model.clone()),
                ..opts
            })
            .map_err(|e| Error::Protocol(e.to_string()))?;
            params["session_id"] = json!(id);
            let val = self.state.call("session.resume", params, None).await?;
            serde_json::from_value(val)
                .map_err(|e| Error::Protocol(format!("invalid session.resume response: {e}")))
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
        Box::pin(async move {
            let val = self.state.call("session.list", json!({}), None).await?;
            serde_json::from_value(val)
                .map_err(|e| Error::Protocol(format!("invalid session.list response: {e}")))
        })
    }

    fn close_session(&self, id: &str) -> BoxFuture<'_, Result<()>> {
        let id = id.to_string();
        Box::pin(async move {
            let _ = self
                .state
                .call("session.close", json!({ "session_id": id }), None)
                .await?;
            Ok(())
        })
    }

    fn send_turn(&self, session_id: &str, req: TurnRequest) -> BoxFuture<'_, Result<EventRx>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(256);
            let mut params = json!({
                "session_id": session_id,
                "prompt": req.prompt,
            });
            if let Some(m) = req.model.or_else(|| self.model.clone()) {
                params["model"] = json!(m);
            }
            if let Some(s) = req.schema {
                params["schema"] = s;
            }
            if let Some(t) = req.timeout_ms {
                params["timeout_ms"] = json!(t);
            }

            let state = Arc::clone(&self.state);
            tokio::spawn(async move {
                let _ = state.call("session.send", params, Some(tx)).await;
            });

            Ok(rx)
        })
    }

    fn cancel_turn(&self, session_id: &str) -> BoxFuture<'_, Result<()>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            let _ = self
                .state
                .call("session.cancel", json!({ "session_id": session_id }), None)
                .await?;
            Ok(())
        })
    }

    fn acp_raw(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
        let method = method.to_string();
        Box::pin(async move { crate::transform::force_acp_via_backend(self, &method, params).await })
    }
}
