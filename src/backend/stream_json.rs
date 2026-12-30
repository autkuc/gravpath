// Backend driving `agy --input-format stream-json --output-format stream-json`
// directly (one persistent child process per session; no gravpath loopback).
use crate::backend::agy;
use crate::types::{
    Backend, BoxFuture, Config, Error, Event, EventRx, ModelInfo, Result, SessionInfo,
    SessionOpts, TurnRequest, TurnResult, Usage,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, mpsc};

struct ActiveTurn {
    tx: mpsc::Sender<Event>,
    text: String,
    started: Instant,
}

struct SessionProc {
    info: SessionInfo,
    alive: AtomicBool,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    active: Mutex<Option<ActiveTurn>>,
    stderr_buf: Mutex<String>,
}

impl SessionProc {
    async fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let stdin = self.stdin.lock().await.take();
        let child = self.child.lock().await.take();
        if let Some(child) = child {
            agy::shutdown_child(child, stdin).await;
        }
        let _ = self.active.lock().await.take();
    }
}

pub struct StreamJsonBackend {
    binary: PathBuf,
    cfg: Config,
    sessions: Mutex<HashMap<String, Arc<SessionProc>>>,
}

impl StreamJsonBackend {
    pub async fn connect(cfg: Config) -> Result<Self> {
        let binary = agy::find_binary(cfg.binary.as_deref())?;
        Ok(Self {
            binary,
            cfg,
            sessions: Mutex::new(HashMap::new()),
        })
    }

    async fn spawn_session(&self, resume_id: Option<&str>, opts: SessionOpts) -> Result<SessionInfo> {
        let mut cmd = Command::new(&self.binary);
        cmd.arg("--input-format")
            .arg("stream-json")
            .arg("--output-format")
            .arg("stream-json");

        if let Some(id) = resume_id {
            cmd.arg("--conversation").arg(id);
        }
        let model = opts.model.clone().or_else(|| self.cfg.model.clone());
        if let Some(ref m) = model {
            cmd.arg("--model").arg(m);
        }
        if let Some(ref mode) = opts.mode {
            cmd.arg("--mode").arg(mode);
        }
        if self.cfg.allow_all {
            cmd.arg("--dangerously-skip-permissions");
        }
        if !self.cfg.extra_args.is_empty() {
            cmd.args(&self.cfg.extra_args);
        }
        let cwd = opts.cwd.clone().or_else(|| self.cfg.cwd.clone());
        if let Some(ref dir) = cwd {
            cmd.current_dir(agy::clean_path(dir));
        }

        cmd.envs(&self.cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::BinaryNotFound
            } else {
                Error::Io(e)
            }
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Protocol("missing child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Protocol("missing child stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::Protocol("missing child stderr".into()))?;

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_task_buf = Arc::clone(&stderr_buf);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut buf = stderr_task_buf.lock().await;
                if buf.len() < 8192 {
                    buf.push_str(&line);
                    buf.push('\n');
                }
            }
        });

        let mut lines = BufReader::new(stdout).lines();
        let mut init_id = resume_id.map(str::to_owned);
        while let Some(line) = lines.next_line().await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && val.get("event").and_then(Value::as_str) == Some("init")
            {
                if let Some(cid) = val.get("conversation_id").and_then(Value::as_str) {
                    init_id = Some(cid.to_owned());
                }
                break;
            }
        }

        let Some(session_id) = init_id else {
            let err_text = stderr_buf.lock().await.trim().to_string();
            let status = child.wait().await.ok().and_then(|s| s.code());
            return Err(Error::ProcessExited {
                code: status,
                stderr: err_text,
            });
        };

        let info = SessionInfo {
            id: session_id.clone(),
            cwd,
            model,
            title: None,
        };
        let proc = Arc::new(SessionProc {
            info: info.clone(),
            alive: AtomicBool::new(true),
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(Some(child)),
            active: Mutex::new(None),
            stderr_buf: Mutex::new(stderr_buf.lock().await.clone()),
        });

        let reader_proc = Arc::clone(&proc);
        let reader_sid = session_id.clone();
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                let mut guard = reader_proc.active.lock().await;
                let Some(turn) = guard.as_mut() else {
                    continue;
                };
                let (events, finished) =
                    parse_stream_event(&val, &reader_sid, &mut turn.text, turn.started.elapsed().as_millis() as u64);
                let tx = turn.tx.clone();
                if finished {
                    guard.take();
                }
                drop(guard);

                for ev in events {
                    if tx.send(ev).await.is_err() {
                        break;
                    }
                }
            }

            reader_proc.alive.store(false, Ordering::SeqCst);
            if let Some(turn) = reader_proc.active.lock().await.take() {
                let stderr = reader_proc.stderr_buf.lock().await.trim().to_string();
                let message = if stderr.is_empty() {
                    "agy stream-json process exited".to_string()
                } else {
                    format!("agy stream-json process exited: {stderr}")
                };
                let _ = turn.tx.send(Event::Error { message }).await;
            }
        });

        self.sessions.lock().await.insert(session_id, proc);
        Ok(info)
    }
}

fn parse_usage(val: Option<&Value>) -> Usage {
    let Some(u) = val else {
        return Usage::default();
    };
    Usage {
        input_tokens: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
        thinking_tokens: u.get("thinking_tokens").and_then(Value::as_u64).unwrap_or(0),
        cache_read_tokens: u.get("cache_read_tokens").and_then(Value::as_u64).unwrap_or(0),
        total_tokens: u.get("total_tokens").and_then(Value::as_u64).unwrap_or(0),
    }
}

fn parse_stream_event(
    val: &Value,
    fallback_sid: &str,
    accumulated: &mut String,
    elapsed_ms: u64,
) -> (Vec<Event>, bool) {
    match val.get("event").and_then(Value::as_str) {
        Some("step_update") => {
            let su = val.get("step_update").unwrap_or(val);
            if let Some(text) = su
                .get("text_delta")
                .or_else(|| su.get("text"))
                .and_then(Value::as_str)
            {
                accumulated.push_str(text);
                return (vec![Event::Text { text: text.to_owned() }], false);
            }
            if let Some(thought) = su
                .get("thinking_delta")
                .or_else(|| su.get("thought_delta"))
                .and_then(Value::as_str)
            {
                return (vec![Event::Thought { text: thought.to_owned() }], false);
            }
            (vec![Event::Raw { payload: val.clone() }], false)
        }
        Some("result") => {
            let r = val.get("result").unwrap_or(val);
            let session_id = r
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or(fallback_sid)
                .to_owned();
            let raw_status = r.get("status").and_then(Value::as_str).unwrap_or("end_turn");
            let status = match raw_status {
                "SUCCESS" | "OK" => "end_turn".to_owned(),
                other => other.to_lowercase(),
            };
            let text = r
                .get("response")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| std::mem::take(accumulated));
            let structured_output = r.get("structured_output").cloned().filter(|v| !v.is_null());
            let duration_ms = r
                .get("duration_seconds")
                .and_then(Value::as_f64)
                .map(|s| (s * 1000.0) as u64)
                .unwrap_or(elapsed_ms);
            let usage = parse_usage(r.get("usage"));

            let mut out = Vec::new();
            if raw_status.eq_ignore_ascii_case("ERROR")
                && let Some(err) = r.get("error").and_then(Value::as_str)
                && !err.is_empty()
            {
                out.push(Event::Error {
                    message: err.to_owned(),
                });
            }
            out.push(Event::Done(TurnResult {
                session_id,
                status,
                text,
                structured_output,
                usage,
                duration_ms,
            }));
            (out, true)
        }
        Some("init") => (vec![], false),
        _ => (vec![Event::Raw { payload: val.clone() }], false),
    }
}

impl Backend for StreamJsonBackend {
    fn supports_raw_acp(&self) -> bool {
        false
    }

    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> {
        let bin = self.binary.clone();
        let env = self.cfg.env.clone();
        Box::pin(async move { agy::models(&bin, &env).await })
    }

    fn create_session(&self, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        Box::pin(async move { self.spawn_session(None, opts).await })
    }

    fn resume_session(&self, id: &str, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        let id = id.to_owned();
        Box::pin(async move { self.spawn_session(Some(&id), opts).await })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
        Box::pin(async move {
            let guard = self.sessions.lock().await;
            Ok(guard.values().map(|s| s.info.clone()).collect())
        })
    }

    fn close_session(&self, id: &str) -> BoxFuture<'_, Result<()>> {
        let id = id.to_owned();
        Box::pin(async move {
            let proc = self.sessions.lock().await.remove(&id);
            if let Some(p) = proc {
                p.shutdown().await;
            }
            Ok(())
        })
    }

    fn send_turn(&self, session_id: &str, req: TurnRequest) -> BoxFuture<'_, Result<EventRx>> {
        let session_id = session_id.to_owned();
        Box::pin(async move {
            if req.schema.is_some() {
                let bin = self.binary.clone();
                let cwd = self.cfg.cwd.clone();
                let allow_all = self.cfg.allow_all;
                let extra = self.cfg.extra_args.clone();
                let env = self.cfg.env.clone();
                let (tx, rx) = mpsc::channel(4);
                tokio::spawn(async move {
                    match agy::oneshot_schema(
                        &bin,
                        &env,
                        cwd.as_deref(),
                        Some(&session_id),
                        &req,
                        allow_all,
                        &extra,
                    )
                    .await
                    {
                        Ok(res) => {
                            let _ = tx.send(Event::Done(res)).await;
                        }
                        Err(e) => {
                            let _ = tx
                                .send(Event::Error {
                                    message: e.to_string(),
                                })
                                .await;
                        }
                    }
                });
                return Ok(rx);
            }

            let proc = self
                .sessions
                .lock()
                .await
                .get(&session_id)
                .cloned()
                .ok_or_else(|| Error::SessionNotFound(session_id.clone()))?;
            if !proc.alive.load(Ordering::SeqCst) {
                return Err(Error::ProcessExited {
                    code: None,
                    stderr: "stream-json session exited".into(),
                });
            }

            let (tx, rx) = mpsc::channel(64);
            {
                let mut active = proc.active.lock().await;
                if active.is_some() {
                    return Err(Error::InvalidRequest(
                        "session already has an active turn".into(),
                    ));
                }
                *active = Some(ActiveTurn {
                    tx,
                    text: String::new(),
                    started: Instant::now(),
                });
            }

            let mut line = serde_json::to_string(&json!({
                "event": "user",
                "message": { "content": req.prompt },
            }))
            .map_err(|e| Error::Protocol(e.to_string()))?;
            line.push('\n');

            let write_res = {
                let mut stdin = proc.stdin.lock().await;
                match stdin.as_mut() {
                    Some(w) => match w.write_all(line.as_bytes()).await {
                        Ok(()) => w.flush().await,
                        Err(e) => Err(e),
                    },
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "stdin closed",
                    )),
                }
            };
            if let Err(e) = write_res {
                proc.active.lock().await.take();
                return Err(Error::Io(e));
            }
            Ok(rx)
        })
    }

    fn cancel_turn(&self, session_id: &str) -> BoxFuture<'_, Result<()>> {
        let session_id = session_id.to_owned();
        Box::pin(async move {
            let proc = self.sessions.lock().await.remove(&session_id);
            let Some(p) = proc else {
                return Err(Error::SessionNotFound(session_id));
            };
            p.shutdown().await;
            Ok(())
        })
    }

    fn acp_raw(&self, method: &str, _params: Value) -> BoxFuture<'_, Result<Value>> {
        let method = method.to_owned();
        Box::pin(async move {
            Err(Error::Unsupported(format!(
                "stream-json backend does not support raw ACP method `{method}`"
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_step_update_and_result_events() {
        let mut acc = String::new();
        let delta: Value = serde_json::from_str(
            r#"{"event":"step_update","step_update":{"text_delta":"hel"}}"#,
        )
        .unwrap();
        let (evs, done) = parse_stream_event(&delta, "s1", &mut acc, 10);
        assert!(!done);
        assert!(matches!(evs.as_slice(), [Event::Text { text }] if text == "hel"));

        let res: Value = serde_json::from_str(
            r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"hello","duration_seconds":1.25,"usage":{"input_tokens":3,"output_tokens":5,"total_tokens":8}}}"#,
        )
        .unwrap();
        let (evs, done) = parse_stream_event(&res, "s1", &mut acc, 10);
        assert!(done);
        match evs.as_slice() {
            [Event::Done(tr)] => {
                assert_eq!(tr.session_id, "c1");
                assert_eq!(tr.status, "end_turn");
                assert_eq!(tr.text, "hello");
                assert_eq!(tr.duration_ms, 1250);
                assert_eq!(tr.usage.total_tokens, 8);
            }
            other => panic!("unexpected events: {other:?}"),
        }
    }

    #[test]
    fn parse_error_result_event() {
        let mut acc = String::new();
        let res: Value = serde_json::from_str(
            r#"{"event":"result","result":{"conversation_id":"c2","status":"ERROR","response":"","error":"bad input","duration_seconds":2.5,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0}}}"#,
        )
        .unwrap();
        let (evs, done) = parse_stream_event(&res, "s1", &mut acc, 10);
        assert!(done);
        assert_eq!(evs.len(), 2);
        assert!(matches!(&evs[0], Event::Error { message } if message == "bad input"));
        assert!(matches!(&evs[1], Event::Done(tr) if tr.session_id == "c2" && tr.status == "error"));
    }
}
