#![cfg(feature = "server")]

use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use gravpath::frontend::http::router;
use gravpath::types::{
    Backend, BoxFuture, Error, Event, EventRx, ModelInfo, Result, SessionInfo, SessionOpts,
    TARGET_AGY_VERSION, TurnRequest, TurnResult, Usage, VERSION,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower::ServiceExt;

#[derive(Default)]
struct MockState {
    sessions: Vec<SessionInfo>,
    closed: Vec<String>,
    cancelled: Vec<String>,
    turns: Vec<(String, TurnRequest)>,
    next_id: usize,
    fail_list: Option<fn() -> Error>,
}

struct MockBackend {
    state: Mutex<MockState>,
}

impl MockBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockState::default()),
        })
    }

    fn with_error(factory: fn() -> Error) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockState {
                fail_list: Some(factory),
                ..Default::default()
            }),
        })
    }
}

impl Backend for MockBackend {
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> {
        Box::pin(async {
            Ok(vec![ModelInfo {
                id: "gemini-2.5-pro".into(),
                display_name: "Gemini 2.5 Pro".into(),
            }])
        })
    }

    fn create_session(&self, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        Box::pin(async move {
            let mut s = self.state.lock().unwrap();
            s.next_id += 1;
            let info = SessionInfo {
                id: format!("sess-{}", s.next_id),
                cwd: opts.cwd,
                model: opts.model,
                title: None,
            };
            s.sessions.push(info.clone());
            Ok(info)
        })
    }

    fn resume_session(&self, id: &str, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        let id = id.to_string();
        Box::pin(async move {
            let s = self.state.lock().unwrap();
            if let Some(existing) = s.sessions.iter().find(|x| x.id == id) {
                Ok(existing.clone())
            } else {
                Ok(SessionInfo {
                    id,
                    cwd: opts.cwd,
                    model: opts.model,
                    title: None,
                })
            }
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
        Box::pin(async {
            let s = self.state.lock().unwrap();
            if let Some(f) = s.fail_list {
                return Err(f());
            }
            Ok(s.sessions.clone())
        })
    }

    fn close_session(&self, id: &str) -> BoxFuture<'_, Result<()>> {
        let id = id.to_string();
        Box::pin(async move {
            let mut s = self.state.lock().unwrap();
            let before = s.sessions.len();
            s.sessions.retain(|x| x.id != id);
            if s.sessions.len() == before && !id.starts_with("sess-") {
                return Err(Error::SessionNotFound(id));
            }
            s.closed.push(id);
            Ok(())
        })
    }

    fn send_turn(&self, session_id: &str, req: TurnRequest) -> BoxFuture<'_, Result<EventRx>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .turns
                .push((session_id.clone(), req.clone()));

            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(async move {
                let _ = tx
                    .send(Event::Thought {
                        text: "thinking...".into(),
                    })
                    .await;
                let _ = tx
                    .send(Event::Text {
                        text: format!("echo: {}", req.prompt),
                    })
                    .await;
                let _ = tx
                    .send(Event::Done(TurnResult {
                        session_id,
                        status: "ok".into(),
                        text: format!("echo: {}", req.prompt),
                        structured_output: req.schema.map(|_| json!({"ok": true})),
                        usage: Usage {
                            input_tokens: 10,
                            output_tokens: 5,
                            thinking_tokens: 2,
                            cache_read_tokens: 0,
                            total_tokens: 17,
                        },
                        duration_ms: 42,
                    }))
                    .await;
            });
            Ok(rx)
        })
    }

    fn cancel_turn(&self, session_id: &str) -> BoxFuture<'_, Result<()>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            self.state.lock().unwrap().cancelled.push(session_id);
            Ok(())
        })
    }

    fn acp_raw(&self, _method: &str, _params: Value) -> BoxFuture<'_, Result<Value>> {
        Box::pin(async { Err(Error::Unsupported("acp_raw".into())) })
    }
}

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn health_is_unauthenticated() {
    let app = router(MockBackend::new(), Some("secret".into()));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["ok"], true);
    assert_eq!(json["version"], VERSION);
    assert_eq!(json["target_agy_version"], TARGET_AGY_VERSION);
}

#[tokio::test]
async fn bearer_auth_enforced_on_v1() {
    let backend = MockBackend::new();
    let app = router(backend, Some("secret".into()));

    let missing = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    assert!(body_json(missing).await["error"]["message"].is_string());

    let wrong = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header(header::AUTHORIZATION, "Bearer nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    let ok = app
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header(header::AUTHORIZATION, "Bearer secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let json = body_json(ok).await;
    assert_eq!(json["object"], "list");
    assert_eq!(json["data"][0]["id"], "gemini-2.5-pro");
    assert_eq!(json["data"][0]["object"], "model");
    assert_eq!(json["data"][0]["created"], 0);
    assert_eq!(json["data"][0]["owned_by"], "antigravity");
    assert_eq!(json["data"][0]["display_name"], "Gemini 2.5 Pro");
}

#[tokio::test]
async fn sessions_crud_and_cancel() {
    let backend = MockBackend::new();
    let app = router(backend.clone(), None);

    let created = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/sessions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"model":"gemini-2.5-pro"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let info = body_json(created).await;
    let id = info["id"].as_str().unwrap().to_string();

    let listed = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/sessions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    assert_eq!(body_json(listed).await["sessions"].as_array().unwrap().len(), 1);

    let cancelled = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v1/sessions/{id}/cancel"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancelled.status(), StatusCode::ACCEPTED);
    assert_eq!(body_json(cancelled).await["cancelled"], true);

    let deleted = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("/v1/sessions/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert_eq!(backend.state.lock().unwrap().closed, vec![id]);
}

#[tokio::test]
async fn run_ephemeral_and_stream() {
    let backend = MockBackend::new();
    let app = router(backend.clone(), None);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/run")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"hi"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["text"], "echo: hi");
    assert_eq!(backend.state.lock().unwrap().closed, vec!["sess-1"]);

    let stream_resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/run")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"prompt":"hi","session_id":"keep-1","stream":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let sse = body_string(stream_resp).await;
    assert!(sse.contains("event: thought"));
    assert!(sse.contains("event: text"));
    assert!(sse.contains("event: done"));
    assert!(!backend.state.lock().unwrap().closed.contains(&"keep-1".to_string()));
}

#[tokio::test]
async fn chat_completions_non_stream_and_schema() {
    let backend = MockBackend::new();
    let app = router(backend.clone(), None);

    let body = json!({
        "model": "gemini-2.5-pro",
        "messages": [
            {"role": "system", "content": "Be brief."},
            {"role": "user", "content": "Hello"}
        ],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "resp",
                "schema": {"type": "object"}
            }
        }
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["object"], "chat.completion");
    assert_eq!(json["usage"]["prompt_tokens"], 10);
    assert_eq!(json["usage"]["completion_tokens"], 5);
    assert_eq!(json["usage"]["total_tokens"], 17);
    assert!(
        json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap()
            .contains("system: Be brief.")
    );

    let state = backend.state.lock().unwrap();
    assert_eq!(state.turns[0].1.schema, Some(json!({"type": "object"})));
    assert_eq!(state.closed.len(), 1);
}

#[tokio::test]
async fn chat_completions_stream_and_session_header() {
    let backend = MockBackend::new();
    let app = router(backend.clone(), None);

    let body = json!({
        "stream": true,
        "messages": [
            {"role": "user", "content": "Stream me"}
        ]
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-session-id", "existing-1")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sse = body_string(resp).await;
    assert!(sse.contains("chat.completion.chunk"));
    assert!(sse.contains("reasoning_content"));
    assert!(sse.contains("\"content\":\"echo: Stream me\""));
    assert!(sse.contains("data: [DONE]"));

    let state = backend.state.lock().unwrap();
    assert_eq!(state.turns[0].0, "existing-1");
    assert!(state.closed.is_empty());
}

#[tokio::test]
async fn error_status_mapping() {
    let cases: Vec<(fn() -> Error, StatusCode)> = vec![
        (|| Error::InvalidRequest("bad".into()), StatusCode::BAD_REQUEST),
        (|| Error::AuthRequired("no auth".into()), StatusCode::UNAUTHORIZED),
        (|| Error::SessionNotFound("s".into()), StatusCode::NOT_FOUND),
        (|| Error::Unsupported("u".into()), StatusCode::NOT_IMPLEMENTED),
        (|| Error::Timeout, StatusCode::GATEWAY_TIMEOUT),
        (|| Error::Protocol("p".into()), StatusCode::INTERNAL_SERVER_ERROR),
    ];

    for (factory, expected) in cases {
        let app = router(MockBackend::with_error(factory), None);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expected);
        assert!(body_json(resp).await["error"]["message"].is_string());
    }
}
