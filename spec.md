# gravpath

A small Rust library and standalone CLI that wraps the `agy` (Google Antigravity CLI) binary and exposes four stable headless interfaces: a Rust library, an HTTP server (REST + OpenAI-compatible), an ACP stdio proxy, and an NDJSON stdio channel. Runs identically on Linux, macOS, and Windows.

No TUI. No config files. No runtime probing or self-checks (maintained externally as `agy` changes). No `unsafe`. No shell wrappers.

---

## 1. Versioning & `agy` Wire Notes

Maintain version compatibility explicitly on our side—single source of truth in `src/types.rs` (kept in sync with `Cargo.toml` `[package.metadata.gravpath] target_agy = "1.6.2"`):
- `pub const VERSION: &str = env!("CARGO_PKG_VERSION");` — `gravpath`'s own SemVer (patch = `agy` compatibility updates, minor = additive API/route changes, major = breaking API/wire changes).
- `pub const TARGET_AGY_VERSION: &str = "1.6.2";` — the exact `agy` version this build targets and is tested against.
- Surfaced statically everywhere with zero subprocess calls: `gravpath --version` (`gravpath <VERSION> (target agy <TARGET_AGY_VERSION>)`), `GET /health`, ACP `initialize` `agentInfo`, and `stdio` `version` op.

All `agy`-specific code lives in just two files (`src/agy.rs`, `src/acp.rs`) so bumping `TARGET_AGY_VERSION` for a new `agy` release never touches the public API or servers.

1. **Binary lookup:** `Config::binary` -> `AGY_BIN` env -> `PATH` (`.exe` on Windows) -> `~/.local/bin/agy` (Unix) or `%LOCALAPPDATA%\agy\bin\agy.exe` (Windows).
2. **`agy acp` (the backend):** Newline-delimited JSON-RPC 2.0 over stdin/stdout (`protocolVersion: 1`). Pass `--process-per-session` (plus `--dangerously-skip-permissions` when `allow_all` is true).
   - Methods used: `initialize`, `session/new`, `session/resume`, `session/list`, `session/close`, `session/prompt`, `session/cancel`, `session/set_model`, `session/set_mode`.
   - `initialize` emits both `camelCase` and `snake_case` keys (`loadSession` + `load_session`, `sessionCapabilities` + `session_capabilities`). Accept both with `#[serde(alias = "...")]`.
   - Errors: `-32000` = auth required, `-32002` = session not found.
   - `agy` sends `session/request_permission` requests mid-turn; always reply immediately or the turn hangs.
3. **Structured JSON output (`--json-schema`):** ACP does not enforce schemas. When `TurnRequest::schema` is set, run one-shot `agy -p <prompt> --output-format json --json-schema <temp_path>` (with `--conversation <session_id>` and `--model` / `--dangerously-skip-permissions` if set). **Always write the schema to a temp file**—Windows strips quotes from inline JSON args.
4. **Model list (`agy models`):** Prints `\r⠋ Fetching available models...` spinner frames before `<slug>  <Display Name>` lines. Strip `\r`/ANSI lines before parsing.
5. **Tolerant decoding:** Never use `#[serde(deny_unknown_fields)]` on `agy` output. Put unknown events into `Event::Raw { payload }` and ignore blank or non-JSON stdout lines.

---

## 2. Layout & Crates

One Cargo crate (`gravpath`, edition 2024). Flat `src/`.

```text
gravpath/
├── Cargo.toml
├── src/
│   ├── types.rs       # Error, domain structs, Event, Backend trait (frozen in Phase 0)
│   ├── lib.rs         # Client, Session, public re-exports
│   ├── main.rs        # 4-command CLI: run, serve, acp, stdio
│   ├── agy.rs         # Binary lookup, path clean, child shutdown, models, oneshot --json-schema
│   ├── acp.rs         # agy acp JSON-RPC stdio backend
│   ├── http.rs        # REST + OpenAI axum router (feature = "server")
│   ├── proxy_acp.rs   # Stable ACP v1 stdio proxy
│   └── stdio.rs       # Stable NDJSON stdin/stdout channel
├── examples/
│   └── mock_agy.rs    # Pure-Rust fake agy for tests (never installed)
└── tests/
    ├── backend.rs     # Tests agy.rs + acp.rs against mock_agy
    ├── http.rs        # Tests http.rs against a mock Backend
    └── channels.rs    # Tests proxy_acp.rs + stdio.rs against a mock Backend
```

### Dependencies (`Cargo.toml`)
- Core: `tokio` (`rt-multi-thread`, `macros`, `process`, `io-util`, `sync`, `time`, `signal`, `net`), `serde` (`derive`), `serde_json`, `thiserror`, `tokio-stream`, `tempfile`, `uuid` (`v4`).
- `feature = "server"`: `axum` (`0.8`, `json`, `tokio`).
- `feature = "cli"`: `clap` (`4`, `derive`, `env`).
- `default = ["server", "cli"]`. `[[bin]] name = "gravpath"` requires `["cli"]`.
- Dev: `tower` (`util`, for `ServiceExt::oneshot`).

Cross-platform rules (zero `unsafe`, zero OS-specific crates):
- Spawn via `tokio::process::Command::new(&bin).args(...)` with `kill_on_drop(true)`.
- Clean shutdown: drop stdin, wait up to 1s, then `child.kill()`.
- Strip Windows `\\?\` verbatim prefixes from `cwd` paths before passing to `agy`.
- Handle `tokio::signal::ctrl_c()` everywhere (and `SIGTERM` on `#[cfg(unix)]`).

---

## 3. Frozen Core Contract (`src/types.rs`)

Phase 0 commits `src/types.rs` verbatim. Phase 1 branches read it and never edit it.

```rust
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

pub trait Backend: Send + Sync {
    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>>;
    fn create_session(&self, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>>;
    fn resume_session(&self, id: &str, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>>;
    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>>;
    fn close_session(&self, id: &str) -> BoxFuture<'_, Result<()>>;
    fn send_turn(&self, session_id: &str, req: TurnRequest) -> BoxFuture<'_, Result<EventRx>>;
    fn cancel_turn(&self, session_id: &str) -> BoxFuture<'_, Result<()>>;
    fn acp_raw(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>>;
}
```

---

## 4. Module Specs

### 4.1 Backend (`src/agy.rs`, `src/acp.rs`)

- **`src/agy.rs`:**
  - `find_binary(explicit: Option<&Path>) -> Result<PathBuf>`
  - `clean_path(p: &Path) -> PathBuf` (strip Windows `\\?\` prefix)
  - `models(bin, env) -> Result<Vec<ModelInfo>>` (run `agy models`, strip `\r`/ANSI spinner lines, parse `<slug>  <Display Name>`)
  - `oneshot_schema(bin, env, cwd, session_id, req, allow_all) -> Result<TurnResult>` (write schema to `NamedTempFile`, run `agy -p <prompt> --output-format json --json-schema <path>`, parse `structured_output`, `response`, `usage`)
  - `shutdown_child(child, stdin)` (drop stdin, wait up to 1s, then `child.kill()`)

- **`src/acp.rs` (`AcpBackend`):**
  - Spawns `agy acp --process-per-session` (+ `--dangerously-skip-permissions` when `cfg.allow_all`) and sends `initialize` (`protocolVersion: 1`).
  - Reader task routes JSON-RPC responses by integer `id`, `session/update` notifications to the active session's `EventRx`, and `session/request_permission` requests immediately (first allow option if `cfg.allow_all`, else first deny/reject option).
  - If `req.schema.is_some()`, delegates that turn to `agy::oneshot_schema(...)` and emits `Event::Text` + `Event::Done`.
  - If the child exits unexpectedly, fails pending waiters with `Error::ProcessExited` and transparently respawns + re-initializes on the next call.
  - Maps `-32000` -> `Error::AuthRequired`, `-32002` -> `Error::SessionNotFound`.

### 4.2 HTTP Server (`src/http.rs`, `#[cfg(feature = "server")]`)

Expose `pub fn router(backend: Arc<dyn Backend>, token: Option<String>) -> axum::Router`.
If `token` is set, require `Authorization: Bearer <token>` on `/v1/*` (`/health` stays open).

| Route | Behavior |
|---|---|
| `GET /health` | Instant `200 {"ok":true,"version":VERSION,"target_agy_version":TARGET_AGY_VERSION}` (no subprocess) |
| `GET /v1/models` | OpenAI list format: `{"object":"list","data":[{"id","object":"model","created":0,"owned_by":"antigravity","display_name"}]}` |
| `POST /v1/sessions` | Body `SessionOpts` -> `201 SessionInfo` |
| `GET /v1/sessions` | `200 {"sessions":[SessionInfo]}` |
| `DELETE /v1/sessions/{id}` | `204` |
| `POST /v1/sessions/{id}/cancel` | `202 {"cancelled":true}` |
| `POST /v1/run` | Body `{ prompt, session_id?, cwd?, model?, mode?, schema?, stream? }`. Reuses `session_id` or runs in an ephemeral session. Returns `200 TurnResult` or SSE (`event: <kind>\ndata: <Event>\n\n`). |
| `POST /v1/chat/completions` | Standard OpenAI `{ model?, messages, stream?, response_format? }`. Optional `x-session-id` header reuses a session; otherwise folds messages into an ephemeral session. Maps `response_format.json_schema.schema` to `TurnRequest::schema`. Non-stream returns `chat.completion` with `usage`; `stream: true` emits SSE `chat.completion.chunk` (`delta.content`, `delta.reasoning_content`) ending with `data: [DONE]`. |

Errors: `InvalidRequest` 400, `AuthRequired` 401, `SessionNotFound` 404, `Unsupported` 501, `Timeout` 504, other 500; body `{"error":{"message":"..."}}`.

### 4.3 ACP Proxy (`src/proxy_acp.rs`) & Stdio Channel (`src/stdio.rs`)

Both implement a generic `run_io(backend, reader, writer)` helper (for in-memory tests) plus `run(backend)` wired to `tokio::io::stdin/stdout`. Diagnostics go strictly to stderr; exit `0` on stdin EOF.

- **`proxy_acp`:** Clean ACP v1 JSON-RPC 2.0 (camelCase) server. `initialize` reports `agentInfo: {"name":"gravpath","version":VERSION}` and `_meta: {"targetAgyVersion":TARGET_AGY_VERSION}`. Routes `session/{new,resume,list,close,prompt,cancel}` through `Backend`, forwards other methods via `backend.acp_raw(...)`.
- **`stdio`:** Line-delimited JSON channel.
  - Input: `{"id": <str|int>, "op": "<op>", "params": {...}}`
  - Ops: `version`, `models`, `run`, `session.create`, `session.resume`, `session.list`, `session.send`, `session.cancel`, `session.close`. (`version` returns `{"version":VERSION,"target_agy_version":TARGET_AGY_VERSION}` immediately.)
  - Output: `{"id":...,"type":"event","event":<Event>}`, then `{"id":...,"type":"ok","data":<Value>}` or `{"id":...,"type":"error","message":"..."}`.
  - Spawns each request concurrently; serializes stdout writes over an mpsc channel.

### 4.4 Public Library (`src/lib.rs`) & CLI (`src/main.rs`)

- **Library:** `Client::connect(Config)` spawns `AcpBackend`. Exposes `models()`, `run(TurnRequest)`, `session(SessionOpts) -> Session`, `resume(id, SessionOpts) -> Session`, `list_sessions()`, and `backend() -> Arc<dyn Backend>`. `Session` exposes `id()`, `send(TurnRequest) -> Result<EventRx>`, `ask(&str) -> Result<TurnResult>`, `cancel()`, `close()`.
- **CLI (`gravpath`):** 4 commands, minimal flags (`--version` prints `gravpath <VERSION> (target agy <TARGET_AGY_VERSION>)`):
  ```text
  gravpath [--bin PATH] [--cwd DIR] [--allow-all] <command>
    run [PROMPT]   # reads stdin if omitted or "-"; flags: -m/--model, -s/--session, --json, --schema
    serve          # REST + OpenAI HTTP; flags: -b/--bind (default 127.0.0.1:4141, GRAVPATH_BIND), --token (GRAVPATH_TOKEN)
    acp            # stable ACP v1 stdio server
    stdio          # stable NDJSON stdin/stdout channel
  ```
  Exit codes: `0` ok, `1` runtime error, `2` bad args, `3` missing `agy` or auth required.

---

## 5. Parallel Subagent Plan (Git Worktrees)

### Rules for Subagents (Save Tokens)
1. Read **only** your listed sections of `spec.md`, `src/types.rs`, and the files you own.
2. Never edit `Cargo.toml` or `src/types.rs` in Phase 1.
3. Run **only** your own test file (`cargo test --test <name>`).
4. Reply in <= 5 lines: branch, files written, test result, blockers.

### Phase 0 — Coordinator (on `main`)
Init git, write `Cargo.toml` (including `[package.metadata.gravpath] target_agy = "1.6.2"`), `src/types.rs` (§3 verbatim), empty module stubs (`src/agy.rs`, `src/acp.rs`, `src/http.rs`, `src/proxy_acp.rs`, `src/stdio.rs`), `src/lib.rs` declaring `pub mod ...;`, and `examples/mock_agy.rs` (handles `models` with `\r` spinner, `acp` JSON-RPC loop, `-p --output-format json --json-schema`). Run `cargo check --examples`, commit, and tag `phase-0`.

### Phase 1 — 3 Parallel Worktrees (Zero Shared Files)

```bash
git worktree add -b feat/backend  ../gravpath-wt-backend  phase-0
git worktree add -b feat/http     ../gravpath-wt-http     phase-0
git worktree add -b feat/channels ../gravpath-wt-channels phase-0
```

| Agent | Worktree & Branch | Exclusive Owned Files | Read Only |
|---|---|---|---|
| **Backend** | `../gravpath-wt-backend` (`feat/backend`) | `src/agy.rs`, `src/acp.rs`, `tests/backend.rs` | `spec.md` §1–§3, §4.1; `src/types.rs`; `examples/mock_agy.rs` |
| **HTTP** | `../gravpath-wt-http` (`feat/http`) | `src/http.rs`, `tests/http.rs` | `spec.md` §3, §4.2; `src/types.rs` |
| **Channels** | `../gravpath-wt-channels` (`feat/channels`) | `src/proxy_acp.rs`, `src/stdio.rs`, `tests/channels.rs` | `spec.md` §3, §4.3; `src/types.rs` |

#### Subagent Prompts (Copy-Paste)
- **Backend Agent:**
  > Working in `../gravpath-wt-backend`. Read ONLY `spec.md` §1–§3, §4.1, §5 (rules), `src/types.rs`, and `examples/mock_agy.rs`. Implement `src/agy.rs` and `src/acp.rs`. Write `tests/backend.rs` (builds `mock_agy` once via `cargo build --example mock_agy` and tests binary lookup, `\\?\` stripping, CR spinner stripping on `models`, ACP session/stream/permission/crash-respawn/`-32000`/`-32002`, unknown-field tolerance, and tempfile `--json-schema`). Do not edit `Cargo.toml` or `src/types.rs`. Verify with `cargo test --test backend`. Reply in <= 5 lines.
- **HTTP Agent:**
  > Working in `../gravpath-wt-http`. Read ONLY `spec.md` §3, §4.2, §5 (rules) and `src/types.rs`. Implement `src/http.rs` (`#[cfg(feature = "server")]`) with all routes, bearer auth, error mapping, and OpenAI SSE streaming. Write `tests/http.rs` using an in-memory mock `Backend` and `tower::ServiceExt::oneshot`. Do not edit `Cargo.toml` or `src/types.rs`. Verify with `cargo test --test http`. Reply in <= 5 lines.
- **Channels Agent:**
  > Working in `../gravpath-wt-channels`. Read ONLY `spec.md` §3, §4.3, §5 (rules) and `src/types.rs`. Implement `src/proxy_acp.rs` and `src/stdio.rs` over generic `AsyncBufRead` + `AsyncWrite` helpers plus `run(backend)` wrapping stdin/stdout. Write `tests/channels.rs` using an in-memory mock `Backend` covering ACP framing, `acp_raw` passthrough, and concurrent multiplexed NDJSON requests. Do not edit `Cargo.toml` or `src/types.rs`. Verify with `cargo test --test channels`. Reply in <= 5 lines.

### Phase 2 — Merge & Finish (Coordinator)

```bash
git merge --no-ff feat/backend feat/http feat/channels
git worktree remove ../gravpath-wt-backend ../gravpath-wt-http ../gravpath-wt-channels
```

Implement `src/lib.rs` (`Client`, `Session`, re-exports including `VERSION` and `TARGET_AGY_VERSION`, plus a unit test asserting `TARGET_AGY_VERSION` matches `Cargo.toml` `[package.metadata.gravpath] target_agy`), `src/main.rs` (the 4 CLI commands), and `.github/workflows/ci.yml` (`ubuntu-latest`, `macos-latest`, `windows-latest`). Verify:

```bash
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --no-default-features
```
