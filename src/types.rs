use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use thiserror::Error;
use tokio::sync::mpsc;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const TARGET_AGY_VERSION: &str = "1.6.2";

pub type Result<T> = std::result::Result<T, Error>;
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type EventRx = mpsc::Receiver<Event>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("agy binary not found")]
    BinaryNotFound,
    #[error("authentication required: {0}")]
    AuthRequired(String),
    #[error("session not found: {0}")]
    SessionNotFound(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("agy exited ({code:?}): {stderr}")]
    ProcessExited { code: Option<i32>, stderr: String },
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("timed out")]
    Timeout,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub binary: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub allow_all: bool,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionOpts {
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnRequest {
    pub prompt: String,
    pub model: Option<String>,
    pub schema: Option<Value>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnResult {
    pub session_id: String,
    pub status: String,
    pub text: String,
    pub structured_output: Option<Value>,
    pub usage: Usage,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Text { text: String },
    Thought { text: String },
    ToolCall { name: String, input: Value },
    ToolResult { name: String, output: Value, is_error: bool },
    Done(TurnResult),
    Error { message: String },
    Raw { payload: Value },
}

/// Unified naming scheme for all frontends and CLI `--mode` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Http,
    Acp,
    Stdio,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Acp => "acp",
            Self::Stdio => "stdio",
        }
    }
}

pub trait Backend: Send + Sync {
    /// Whether this backend can handle raw ACP JSON-RPC passthrough directly.
    fn supports_raw_acp(&self) -> bool {
        true
    }
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>>;
    fn create_session(&self, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>>;
    fn resume_session(&self, id: &str, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>>;
    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>>;
    fn close_session(&self, id: &str) -> BoxFuture<'_, Result<()>>;
    fn send_turn(&self, session_id: &str, req: TurnRequest) -> BoxFuture<'_, Result<EventRx>>;
    fn cancel_turn(&self, session_id: &str) -> BoxFuture<'_, Result<()>>;
    fn acp_raw(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>>;
}
