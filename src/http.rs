#![cfg(feature = "server")]

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::types::{
    Backend, Error, Event, SessionOpts, TARGET_AGY_VERSION, TurnRequest, TurnResult, VERSION,
};

#[derive(Clone)]
struct AppState {
    backend: Arc<dyn Backend>,
    token: Option<String>,
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<Error> for ApiError {
    fn from(err: Error) -> Self {
        let status = match &err {
            Error::InvalidRequest(_) => StatusCode::BAD_REQUEST,
            Error::AuthRequired(_) => StatusCode::UNAUTHORIZED,
            Error::SessionNotFound(_) => StatusCode::NOT_FOUND,
            Error::Unsupported(_) => StatusCode::NOT_IMPLEMENTED,
            Error::Timeout => StatusCode::GATEWAY_TIMEOUT,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            message: err.to_string(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "error": { "message": self.message } })),
        )
            .into_response()
    }
}

pub fn router(backend: Arc<dyn Backend>, token: Option<String>) -> Router {
    let state = AppState { backend, token };

    let v1 = Router::new()
        .route("/models", get(list_models))
        .route("/sessions", post(create_session).get(list_sessions))
        .route("/sessions/{id}", delete(delete_session))
        .route("/sessions/{id}/cancel", post(cancel_session))
        .route("/run", post(run))
        .route("/chat/completions", post(chat_completions))
        .route_layer(middleware::from_fn_with_state(state.clone(), bearer_auth));

    Router::new()
        .route("/health", get(health))
        .nest("/v1", v1)
        .with_state(state)
}

async fn bearer_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> std::result::Result<Response, ApiError> {
    if let Some(expected) = state.token.as_deref() {
        let supplied = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));

        if supplied != Some(expected) {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "missing or invalid bearer token",
            ));
        }
    }
    Ok(next.run(req).await)
}

async fn health() -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "version": VERSION,
        "target_agy_version": TARGET_AGY_VERSION,
    }))
}

async fn list_models(State(state): State<AppState>) -> std::result::Result<Json<Value>, ApiError> {
    let models = state.backend.models().await?;
    let data: Vec<Value> = models
        .into_iter()
        .map(|m| {
            json!({
                "id": m.id,
                "object": "model",
                "created": 0,
                "owned_by": "antigravity",
                "display_name": m.display_name,
            })
        })
        .collect();
    Ok(Json(json!({
        "object": "list",
        "data": data,
    })))
}

async fn create_session(
    State(state): State<AppState>,
    Json(opts): Json<SessionOpts>,
) -> std::result::Result<impl IntoResponse, ApiError> {
    let info = state.backend.create_session(opts).await?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn list_sessions(State(state): State<AppState>) -> std::result::Result<Json<Value>, ApiError> {
    let sessions = state.backend.list_sessions().await?;
    Ok(Json(json!({ "sessions": sessions })))
}

async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> std::result::Result<StatusCode, ApiError> {
    state.backend.close_session(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> std::result::Result<impl IntoResponse, ApiError> {
    state.backend.cancel_turn(&id).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "cancelled": true }))))
}

#[derive(Debug, Deserialize)]
struct RunRequest {
    prompt: String,
    session_id: Option<String>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    mode: Option<String>,
    schema: Option<Value>,
    stream: Option<bool>,
}

fn event_kind(event: &Event) -> &'static str {
    match event {
        Event::Text { .. } => "text",
        Event::Thought { .. } => "thought",
        Event::ToolCall { .. } => "tool_call",
        Event::ToolResult { .. } => "tool_result",
        Event::Done(_) => "done",
        Event::Error { .. } => "error",
        Event::Raw { .. } => "raw",
    }
}

async fn run(
    State(state): State<AppState>,
    Json(req): Json<RunRequest>,
) -> std::result::Result<Response, ApiError> {
    let (session_id, ephemeral) = match req.session_id {
        Some(id) => (id, false),
        None => {
            let info = state
                .backend
                .create_session(SessionOpts {
                    cwd: req.cwd,
                    model: req.model.clone(),
                    mode: req.mode,
                })
                .await?;
            (info.id, true)
        }
    };

    let turn_req = TurnRequest {
        prompt: req.prompt,
        model: req.model,
        schema: req.schema,
        timeout_ms: None,
    };

    let rx = match state.backend.send_turn(&session_id, turn_req).await {
        Ok(rx) => rx,
        Err(err) => {
            if ephemeral {
                let _ = state.backend.close_session(&session_id).await;
            }
            return Err(err.into());
        }
    };

    if req.stream.unwrap_or(false) {
        let (tx, out_rx) = mpsc::channel::<std::result::Result<SseEvent, Infallible>>(32);
        let backend = state.backend.clone();
        tokio::spawn(async move {
            let mut rx = rx;
            while let Some(ev) = rx.recv().await {
                let kind = event_kind(&ev);
                if let Ok(data) = serde_json::to_string(&ev)
                    && tx
                        .send(Ok(SseEvent::default().event(kind).data(data)))
                        .await
                        .is_err()
                {
                    break;
                }
            }
            if ephemeral {
                let _ = backend.close_session(&session_id).await;
            }
        });

        return Ok(Sse::new(ReceiverStream::new(out_rx))
            .keep_alive(KeepAlive::default())
            .into_response());
    }

    let result = collect_turn(rx).await;
    if ephemeral {
        let _ = state.backend.close_session(&session_id).await;
    }
    Ok(Json(result?).into_response())
}

#[derive(Debug, Deserialize)]
struct ChatCompletionRequest {
    model: Option<String>,
    messages: Vec<ChatMessage>,
    stream: Option<bool>,
    response_format: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    role: String,
    content: Value,
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    p.get("text").and_then(|t| t.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn build_chat_prompt(messages: &[ChatMessage], reuse_session: bool) -> std::result::Result<String, ApiError> {
    if messages.is_empty() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "messages must not be empty",
        ));
    }

    if reuse_session {
        let msg = messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .unwrap_or(&messages[messages.len() - 1]);
        return Ok(message_text(&msg.content));
    }

    if messages.len() == 1 && messages[0].role == "user" {
        return Ok(message_text(&messages[0].content));
    }

    let folded = messages
        .iter()
        .map(|m| format!("{}: {}", m.role, message_text(&m.content)))
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(folded)
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ChatCompletionRequest>,
) -> std::result::Result<Response, ApiError> {
    let header_session = headers
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let prompt = build_chat_prompt(&req.messages, header_session.is_some())?;

    let schema = req
        .response_format
        .as_ref()
        .and_then(|rf| rf.get("json_schema"))
        .and_then(|js| js.get("schema"))
        .cloned();

    let (session_id, session_model, ephemeral) = match header_session {
        Some(id) => (id, None, false),
        None => {
            let info = state
                .backend
                .create_session(SessionOpts {
                    cwd: None,
                    model: req.model.clone(),
                    mode: None,
                })
                .await?;
            (info.id, info.model, true)
        }
    };

    let model_name = req
        .model
        .clone()
        .or(session_model)
        .unwrap_or_else(|| "antigravity".to_string());

    let turn_req = TurnRequest {
        prompt,
        model: req.model,
        schema,
        timeout_ms: None,
    };

    let rx = match state.backend.send_turn(&session_id, turn_req).await {
        Ok(rx) => rx,
        Err(err) => {
            if ephemeral {
                let _ = state.backend.close_session(&session_id).await;
            }
            return Err(err.into());
        }
    };

    let completion_id = format!("chatcmpl-{}", Uuid::new_v4());
    let created = unix_timestamp();

    if req.stream.unwrap_or(false) {
        let (tx, out_rx) = mpsc::channel::<std::result::Result<SseEvent, Infallible>>(32);
        let backend = state.backend.clone();
        tokio::spawn(async move {
            let mut rx = rx;
            while let Some(ev) = rx.recv().await {
                let chunk = match ev {
                    Event::Text { text } => Some(json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_name,
                        "choices": [{
                            "index": 0,
                            "delta": { "content": text },
                            "finish_reason": Value::Null,
                        }],
                    })),
                    Event::Thought { text } => Some(json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_name,
                        "choices": [{
                            "index": 0,
                            "delta": { "reasoning_content": text },
                            "finish_reason": Value::Null,
                        }],
                    })),
                    Event::Done(_) => Some(json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_name,
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop",
                        }],
                    })),
                    _ => None,
                };

                if let Some(payload) = chunk
                    && let Ok(data) = serde_json::to_string(&payload)
                    && tx.send(Ok(SseEvent::default().data(data))).await.is_err()
                {
                    break;
                }
            }

            let _ = tx.send(Ok(SseEvent::default().data("[DONE]"))).await;
            if ephemeral {
                let _ = backend.close_session(&session_id).await;
            }
        });

        return Ok(Sse::new(ReceiverStream::new(out_rx))
            .keep_alive(KeepAlive::default())
            .into_response());
    }

    let result = collect_turn(rx).await;
    if ephemeral {
        let _ = state.backend.close_session(&session_id).await;
    }
    let result = result?;
    let content = if result.text.is_empty() {
        result
            .structured_output
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_default()
    } else {
        result.text
    };

    Ok(Json(json!({
        "id": completion_id,
        "object": "chat.completion",
        "created": created,
        "model": model_name,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content,
            },
            "finish_reason": "stop",
        }],
        "usage": {
            "prompt_tokens": result.usage.input_tokens,
            "completion_tokens": result.usage.output_tokens,
            "total_tokens": result.usage.total_tokens,
        },
    }))
    .into_response())
}

async fn collect_turn(mut rx: tokio::sync::mpsc::Receiver<Event>) -> std::result::Result<TurnResult, ApiError> {
    let mut done: Option<TurnResult> = None;
    let mut last_error: Option<String> = None;

    while let Some(ev) = rx.recv().await {
        match ev {
            Event::Done(res) => done = Some(res),
            Event::Error { message } => last_error = Some(message),
            _ => {}
        }
    }

    if let Some(res) = done {
        Ok(res)
    } else if let Some(msg) = last_error {
        Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, msg))
    } else {
        Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "turn ended without result",
        ))
    }
}
