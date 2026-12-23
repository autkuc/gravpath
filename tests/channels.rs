use gravpath::types::{
    Backend, BoxFuture, Error, Event, EventRx, ModelInfo, Result, SessionInfo, SessionOpts,
    TARGET_AGY_VERSION, TurnRequest, TurnResult, Usage, VERSION,
};
use gravpath::frontend::{acp as proxy_acp, stdio};
use serde_json::{Value, json};
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc};

#[derive(Default)]
struct MockBackend {
    cancelled: Mutex<Vec<String>>,
    closed: Mutex<Vec<String>>,
}

impl Backend for MockBackend {
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> {
        Box::pin(async {
            Ok(vec![ModelInfo {
                id: "m1".into(),
                display_name: "Model One".into(),
            }])
        })
    }

    fn create_session(&self, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        Box::pin(async move {
            Ok(SessionInfo {
                id: "sess-1".into(),
                cwd: opts.cwd,
                model: opts.model,
                title: Some("New".into()),
            })
        })
    }

    fn resume_session(&self, id: &str, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        let id = id.to_owned();
        Box::pin(async move {
            if id == "missing" {
                return Err(Error::SessionNotFound(id));
            }
            if id == "auth" {
                return Err(Error::AuthRequired("please login".into()));
            }
            Ok(SessionInfo {
                id,
                cwd: opts.cwd,
                model: opts.model,
                title: Some("Resumed".into()),
            })
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
        Box::pin(async {
            Ok(vec![SessionInfo {
                id: "sess-1".into(),
                cwd: None,
                model: Some("m1".into()),
                title: Some("One".into()),
            }])
        })
    }

    fn close_session(&self, id: &str) -> BoxFuture<'_, Result<()>> {
        let id = id.to_owned();
        Box::pin(async move {
            self.closed.lock().await.push(id);
            Ok(())
        })
    }

    fn send_turn(&self, session_id: &str, req: TurnRequest) -> BoxFuture<'_, Result<EventRx>> {
        let session_id = session_id.to_owned();
        Box::pin(async move {
            if session_id == "missing" {
                return Err(Error::SessionNotFound(session_id));
            }
            if session_id == "auth" {
                return Err(Error::AuthRequired("token expired".into()));
            }

            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(async move {
                if req.prompt == "slow" {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                let _ = tx
                    .send(Event::Thought {
                        text: "thinking".into(),
                    })
                    .await;
                let _ = tx
                    .send(Event::Text {
                        text: format!("echo:{}", req.prompt),
                    })
                    .await;
                let _ = tx
                    .send(Event::Done(TurnResult {
                        session_id,
                        status: "end_turn".into(),
                        text: format!("echo:{}", req.prompt),
                        structured_output: None,
                        usage: Usage {
                            input_tokens: 1,
                            output_tokens: 2,
                            thinking_tokens: 3,
                            cache_read_tokens: 0,
                            total_tokens: 6,
                        },
                        duration_ms: 10,
                    }))
                    .await;
            });
            Ok(rx)
        })
    }

    fn cancel_turn(&self, session_id: &str) -> BoxFuture<'_, Result<()>> {
        let session_id = session_id.to_owned();
        Box::pin(async move {
            self.cancelled.lock().await.push(session_id);
            Ok(())
        })
    }

    fn acp_raw(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
        let method = method.to_owned();
        Box::pin(async move {
            Ok(json!({
                "passthrough": true,
                "method": method,
                "params": params,
            }))
        })
    }
}

async fn run_acp(backend: Arc<dyn Backend>, input_lines: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for line in input_lines {
        input.push_str(&serde_json::to_string(line).unwrap());
        input.push('\n');
    }

    let (client_write, server_read) = tokio::io::duplex(64 * 1024);
    let (server_write, client_read) = tokio::io::duplex(64 * 1024);

    let server = tokio::spawn(async move {
        proxy_acp::run_io(backend, BufReader::new(server_read), server_write)
            .await
            .unwrap();
    });

    let mut writer = client_write;
    writer.write_all(input.as_bytes()).await.unwrap();
    writer.shutdown().await.unwrap();
    drop(writer);

    let mut lines = Vec::new();
    let mut reader = BufReader::new(client_read);
    let mut buf = String::new();
    while reader.read_line(&mut buf).await.unwrap() > 0 {
        let trimmed = buf.trim();
        if !trimmed.is_empty() {
            lines.push(serde_json::from_str::<Value>(trimmed).unwrap());
        }
        buf.clear();
    }

    server.await.unwrap();
    lines
}

#[tokio::test]
async fn acp_initialize_sessions_prompt_cancel_and_raw() {
    let backend = Arc::new(MockBackend::default());
    let out = run_acp(
        backend.clone(),
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"model":"m1"}}),
            json!({"jsonrpc":"2.0","id":3,"method":"session/list"}),
            json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"sess-1","prompt":"hello"}}),
            json!({"jsonrpc":"2.0","id":5,"method":"session/cancel","params":{"sessionId":"sess-1"}}),
            json!({"jsonrpc":"2.0","id":6,"method":"session/close","params":{"sessionId":"sess-1"}}),
            json!({"jsonrpc":"2.0","id":7,"method":"custom/ping","params":{"x":42}}),
            json!({"jsonrpc":"2.0","id":8,"method":"session/resume","params":{"sessionId":"missing"}}),
            json!({"jsonrpc":"2.0","id":9,"method":"session/resume","params":{"sessionId":"auth"}}),
        ],
    )
    .await;

    let by_id = |id: i64| -> &Value {
        out.iter()
            .find(|v| v.get("id").and_then(Value::as_i64) == Some(id))
            .unwrap_or_else(|| panic!("missing response for id {id}: {out:?}"))
    };

    // initialize
    let init = &by_id(1)["result"];
    assert_eq!(init["protocolVersion"], 1);
    assert_eq!(init["agentInfo"]["name"], "gravpath");
    assert_eq!(init["agentInfo"]["version"], VERSION);
    assert_eq!(init["_meta"]["targetAgyVersion"], TARGET_AGY_VERSION);
    assert!(init["agentCapabilities"].is_object());

    // session/new
    assert_eq!(by_id(2)["result"]["sessionId"], "sess-1");

    // session/list
    assert_eq!(by_id(3)["result"]["sessions"][0]["sessionId"], "sess-1");

    // session/prompt emitted session/update notifications
    let updates: Vec<&Value> = out
        .iter()
        .filter(|v| v.get("method").and_then(Value::as_str) == Some("session/update"))
        .collect();
    assert!(updates.len() >= 2, "expected session/update notifications: {out:?}");
    assert_eq!(by_id(4)["result"]["text"], "echo:hello");
    assert_eq!(by_id(4)["result"]["usage"]["totalTokens"], 6);

    // session/cancel & close
    assert_eq!(by_id(5)["result"], json!({}));
    assert_eq!(by_id(6)["result"], json!({}));
    assert_eq!(backend.cancelled.lock().await.as_slice(), ["sess-1"]);
    assert_eq!(backend.closed.lock().await.as_slice(), ["sess-1"]);

    // acp_raw passthrough
    let raw = &by_id(7)["result"];
    assert_eq!(raw["passthrough"], true);
    assert_eq!(raw["method"], "custom/ping");
    assert_eq!(raw["params"]["x"], 42);

    // Error code mapping
    assert_eq!(by_id(8)["error"]["code"], -32002);
    assert_eq!(by_id(9)["error"]["code"], -32000);
}

#[tokio::test]
async fn stdio_concurrent_multiplexed_and_version() {
    let backend = Arc::new(MockBackend::default());
    let mut input = String::new();
    for line in [
        json!({"id":"slow-1","op":"session.send","params":{"session_id":"sess-1","prompt":"slow"}}),
        json!({"id":2,"op":"version","params":{}}),
        json!({"id":"models-3","op":"models"}),
        json!({"id":"create-4","op":"session.create","params":{"model":"m1"}}),
        json!({"id":"list-5","op":"session.list"}),
        json!({"id":"run-6","op":"run","params":{"prompt":"quick"}}),
        json!({"id":"resume-7","op":"session.resume","params":{"session_id":"sess-9"}}),
        json!({"id":"cancel-8","op":"session.cancel","params":{"session_id":"sess-9"}}),
        json!({"id":"close-9","op":"session.close","params":{"session_id":"sess-9"}}),
    ] {
        input.push_str(&serde_json::to_string(&line).unwrap());
        input.push('\n');
    }

    let (server_write, client_read) = tokio::io::duplex(64 * 1024);
    let reader = BufReader::new(Cursor::new(input.into_bytes()));

    let server = tokio::spawn(async move {
        stdio::run_io(backend, reader, server_write).await.unwrap();
    });

    let mut out = Vec::new();
    let mut reader = BufReader::new(client_read);
    let mut buf = String::new();
    while reader.read_line(&mut buf).await.unwrap() > 0 {
        let trimmed = buf.trim();
        if !trimmed.is_empty() {
            out.push(serde_json::from_str::<Value>(trimmed).unwrap());
        }
        buf.clear();
    }

    server.await.unwrap();

    // `version` must finish before `slow-1`'s `ok` line because requests execute concurrently.
    let version_idx = out
        .iter()
        .position(|v| v["id"] == json!(2) && v["type"] == "ok")
        .expect("version ok missing");
    let slow_ok_idx = out
        .iter()
        .position(|v| v["id"] == json!("slow-1") && v["type"] == "ok")
        .expect("slow-1 ok missing");
    assert!(
        version_idx < slow_ok_idx,
        "expected version ({version_idx}) to complete before slow-1 ({slow_ok_idx}): {out:?}"
    );

    assert_eq!(out[version_idx]["data"]["version"], VERSION);
    assert_eq!(
        out[version_idx]["data"]["target_agy_version"],
        TARGET_AGY_VERSION
    );

    let slow_events = out
        .iter()
        .filter(|v| v["id"] == json!("slow-1") && v["type"] == "event")
        .count();
    assert_eq!(slow_events, 3);
    assert_eq!(out[slow_ok_idx]["data"]["text"], "echo:slow");

    // Spot-check all other ops succeeded.
    for id in [
        json!("models-3"),
        json!("create-4"),
        json!("list-5"),
        json!("run-6"),
        json!("resume-7"),
        json!("cancel-8"),
        json!("close-9"),
    ] {
        assert!(
            out.iter().any(|v| v["id"] == id && v["type"] == "ok"),
            "missing ok for {id}: {out:?}"
        );
    }
}
