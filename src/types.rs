use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use tokio::sync::mpsc;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const TARGET_AGY_VERSION: &str = env!("TARGET_AGY_VERSION");

pub type Result<T> = std::result::Result<T, Error>;
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type EventRx = mpsc::Receiver<Event>;

#[derive(Debug)]
pub enum Error {
    BinaryNotFound,
    AuthRequired(String),
    SessionNotFound(String),
    InvalidRequest(String),
    Unsupported(String),
    ProcessExited { code: Option<i32>, stderr: String },
    Protocol(String),
    Timeout,
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BinaryNotFound => write!(f, "agy binary not found"),
            Self::AuthRequired(m) => write!(f, "authentication required: {m}"),
            Self::SessionNotFound(id) => write!(f, "session not found: {id}"),
            Self::InvalidRequest(m) => write!(f, "invalid request: {m}"),
            Self::Unsupported(m) => write!(f, "unsupported: {m}"),
            Self::ProcessExited { code, stderr } => write!(f, "agy exited ({code:?}): {stderr}"),
            Self::Protocol(m) => write!(f, "protocol error: {m}"),
            Self::Timeout => write!(f, "timed out"),
            Self::Io(e) => write!(f, "io: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub binary: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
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

/// Backend transport modes supported natively by the `agy` binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendMode {
    Acp,
    StreamJson,
}

impl BackendMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acp => "acp",
            Self::StreamJson => "stream-json",
        }
    }
}

/// Frontend modes exposed by `gravpath` to callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FrontendMode {
    Http,
    Acp,
    Stdio,
    Ipc,
}

impl FrontendMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Acp => "acp",
            Self::Stdio => "stdio",
            Self::Ipc => "ipc",
        }
    }
}

pub trait Backend: Send + Sync {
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
