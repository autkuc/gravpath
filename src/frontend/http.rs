#![cfg(feature = "http")]

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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

use crate::transform::{self, ChatMessage};
use crate::types::{
    Backend, Error, Event, EventRx, SessionOpts, TARGET_AGY_VERSION, TurnRequest, TurnResult,
    VERSION,
};

static COMPLETION_SEQ: AtomicU64 = AtomicU64::new(1);

type ApiResult<T> = std::result::Result<T, ApiError>;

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
    let state = AppState {
        backend,
        token: token.filter(|t| !t.is_empty()),
    };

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

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn bearer_auth(State(state): State<AppState>, req: Request, next: Next) -> ApiResult<Response> {
    if let Some(expected) = state.token.as_deref() {
        let supplied = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        if !supplied.is_some_and(|s| ct_eq(s.as_bytes(), expected.as_bytes())) {
            return Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "missing or invalid bearer token",
            ));
        }
    }
    Ok(next.run(req).await)
}

async fn health() -> impl IntoResponse {
    Json(json!({ "ok": true, "version": VERSION, "target_agy_version": TARGET_AGY_VERSION }))
}

async fn list_models(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let data: Vec<Value> = state
        .backend
        .models()
        .await?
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
    Ok(Json(json!({ "object": "list", "data": data })))
}

async fn create_session(
    State(state): State<AppState>,
    Json(opts): Json<SessionOpts>,
) -> ApiResult<impl IntoResponse> {
    Ok((StatusCode::CREATED, Json(state.backend.create_session(opts).await?)))
}

async fn list_sessions(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "sessions": state.backend.list_sessions().await? })))
}

async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    state.backend.close_session(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    state.backend.cancel_turn(&id).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "cancelled": true }))))
}

struct ActiveTurn {
    session_id: String,
    model: Option<String>,
    ephemeral: bool,
    rx: EventRx,
}

async fn start_turn(
    backend: &Arc<dyn Backend>,
    existing_id: Option<String>,
    opts: SessionOpts,
    turn_req: TurnRequest,
) -> ApiResult<ActiveTurn> {
    let (session_id, model, ephemeral) = match existing_id {
        Some(id) => (id, None, false),
        None => {
            let info = backend.create_session(opts).await?;
            (info.id, info.model, true)
        }
    };
    match backend.send_turn(&session_id, turn_req).await {
        Ok(rx) => Ok(ActiveTurn {
            session_id,
            model,
            ephemeral,
            rx,
        }),
        Err(err) => {
            if ephemeral {
                let _ = backend.close_session(&session_id).await;
            }
            Err(err.into())
        }
    }
}

fn sse_response<F>(
    backend: Arc<dyn Backend>,
    turn: ActiveTurn,
    trailer: Option<SseEvent>,
    mut map: F,
) -> Response
where
    F: FnMut(Event) -> Option<SseEvent> + Send + 'static,
{
    let (tx, out_rx) = mpsc::channel::<std::result::Result<SseEvent, Infallible>>(32);
    tokio::spawn(async move {
        let mut rx = turn.rx;
        while let Some(ev) = rx.recv().await {
            if let Some(sse) = map(ev)
                && tx.send(Ok(sse)).await.is_err()
            {
                break;
            }
        }
        if let Some(last) = trailer {
            let _ = tx.send(Ok(last)).await;
        }
        if turn.ephemeral {
            let _ = backend.close_session(&turn.session_id).await;
        }
    });
    Sse::new(ReceiverStream::new(out_rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn finish_turn(backend: &Arc<dyn Backend>, mut turn: ActiveTurn) -> ApiResult<TurnResult> {
    let mut done = None;
    let mut last_error = None;
    while let Some(ev) = turn.rx.recv().await {
        match ev {
            Event::Done(res) => done = Some(res),
            Event::Error { message } => last_error = Some(message),
            _ => {}
        }
    }
    if turn.ephemeral {
        let _ = backend.close_session(&turn.session_id).await;
    }
    done.ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            last_error.unwrap_or_else(|| "turn ended without result".into()),
        )
    })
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

async fn run(State(state): State<AppState>, Json(req): Json<RunRequest>) -> ApiResult<Response> {
    let opts = SessionOpts {
        cwd: req.cwd,
        model: req.model.clone(),
        mode: req.mode,
    };
    let turn_req = TurnRequest {
        prompt: req.prompt,
        model: req.model,
        schema: req.schema,
        timeout_ms: None,
    };
    let turn = start_turn(&state.backend, req.session_id, opts, turn_req).await?;

    if req.stream.unwrap_or(false) {
        return Ok(sse_response(state.backend, turn, None, |ev| {
            let data = serde_json::to_string(&ev).ok()?;
            Some(SseEvent::default().event(event_kind(&ev)).data(data))
        }));
    }
    Ok(Json(finish_turn(&state.backend, turn).await?).into_response())
}

#[derive(Debug, Deserialize)]
struct ChatCompletionRequest {
    model: Option<String>,
    messages: Vec<ChatMessage>,
    stream: Option<bool>,
    response_format: Option<Value>,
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
) -> ApiResult<Response> {
    let header_session = headers
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let prompt = transform::messages_to_prompt(&req.messages, header_session.is_some())?;
    let schema = req
        .response_format
        .as_ref()
        .and_then(|rf| rf.pointer("/json_schema/schema"))
        .cloned();
    let opts = SessionOpts {
        cwd: None,
        model: req.model.clone(),
        mode: None,
    };
    let turn_req = TurnRequest {
        prompt,
        model: req.model.clone(),
        schema,
        timeout_ms: None,
    };
    let turn = start_turn(&state.backend, header_session, opts, turn_req).await?;
    let model_name = req
        .model
        .or_else(|| turn.model.clone())
        .unwrap_or_else(|| "antigravity".into());
    let created = unix_timestamp();
    let seq = COMPLETION_SEQ.fetch_add(1, Ordering::Relaxed);
    let completion_id = format!("chatcmpl-{created}-{seq}");

    if req.stream.unwrap_or(false) {
        return Ok(sse_response(
            state.backend,
            turn,
            Some(SseEvent::default().data("[DONE]")),
            move |ev| {
                let payload = match ev {
                    Event::Text { text } => {
                        json!({
                            "id": completion_id, "object": "chat.completion.chunk",
                            "created": created, "model": model_name,
                            "choices": [{ "index": 0, "delta": { "content": text }, "finish_reason": Value::Null }],
                        })
                    }
                    Event::Thought { text } => {
                        json!({
                            "id": completion_id, "object": "chat.completion.chunk",
                            "created": created, "model": model_name,
                            "choices": [{ "index": 0, "delta": { "reasoning_content": text }, "finish_reason": Value::Null }],
                        })
                    }
                    Event::Done(_) => {
                        json!({
                            "id": completion_id, "object": "chat.completion.chunk",
                            "created": created, "model": model_name,
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                        })
                    }
                    Event::Error { message } => {
                        json!({ "error": { "message": message } })
                    }
                    _ => return None,
                };
                serde_json::to_string(&payload)
                    .ok()
                    .map(|d| SseEvent::default().data(d))
            },
        ));
    }

    let result = finish_turn(&state.backend, turn).await?;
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
        "choices": [{ "index": 0, "message": { "role": "assistant", "content": content }, "finish_reason": "stop" }],
        "usage": {
            "prompt_tokens": result.usage.input_tokens,
            "completion_tokens": result.usage.output_tokens,
            "total_tokens": result.usage.total_tokens,
        },
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::ct_eq;

    #[test]
    fn ct_eq_checks_exact_match() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secrex"));
        assert!(!ct_eq(b"secret", b"short"));
    }
}
