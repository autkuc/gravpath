<p align="center">
  <img src="assets/gravpath.svg" alt="gravpath" width="340" />
</p>

# gravpath

Cross-platform (Linux, macOS, Windows) Rust library and standalone CLI that wraps the `agy` (Google Antigravity CLI) binary and serves it over four stable headless interfaces: **Rust library**, **REST + OpenAI-compatible HTTP**, **ACP stdio proxy**, and **NDJSON stdio channel**.

- **Target `agy` version:** `1.6.2` (`gravpath::TARGET_AGY_VERSION`, mirrored in `Cargo.toml`)
- **Zero `unsafe`**, no shell wrappers, no config files, no TUI.

## Build

```bash
cargo build --release
./target/release/gravpath --version
```

Select only the frontends you need (`acp`, `http`, `stdio`; all enabled by default):

```toml
gravpath = { path = ".", default-features = false, features = ["acp"] }
```

## CLI

Two commands: `run` and `start --mode <http|acp|stdio>`. No custom environment variables.

```bash
# Single-shot prompt (or pipe via stdin)
gravpath run "Explain this diff"
cat diff.txt | gravpath run -m gemini-4-neon-high
gravpath run --json --schema '{"type":"object"}' "Parse v1.2.3"

# Start a persistent frontend (only one `start` may run at a time; blocks `run` while active)
gravpath start --mode http --model gemini-4-neon-high -b 127.0.0.1:4141
gravpath start --mode acp
gravpath start --mode stdio

# Auto-approve tool permissions (--dangerously-skip-permissions or --yolo)
# Pass extra flags straight through to `agy` after `--`
gravpath --yolo start --mode acp -- --sandbox --add-dir /path/to/repo
gravpath --dangerously-skip-permissions run "Run tests" -- --sandbox
```

## HTTP Routes (`start --mode http`)

Set `--token` to require `Authorization: Bearer <token>` on all `/v1/*` routes.

| Method & Path | Purpose |
|---|---|
| `GET /health` | Instant `{"ok":true,"version","target_agy_version"}` |
| `GET /v1/models` | OpenAI-compatible model list |
| `POST /v1/sessions` | Create session (`SessionOpts`) |
| `GET /v1/sessions` | List sessions |
| `DELETE /v1/sessions/{id}` | Close session |
| `POST /v1/sessions/{id}/cancel` | Cancel in-flight turn |
| `POST /v1/run` | One-shot or session turn (`stream: true` for SSE) |
| `POST /v1/chat/completions` | OpenAI Chat Completions (sync & SSE, `response_format` schema, optional `x-session-id`) |

## Rust Library

```rust
use gravpath::{Client, Config, TurnRequest};

#[tokio::main]
async fn main() -> gravpath::Result<()> {
    let client = Client::connect(Config {
        allow_all: false,
        extra_args: vec!["--sandbox".into()],
        ..Default::default()
    }).await?;

    let res = client.run(TurnRequest {
        prompt: "Reply with ok".into(),
        ..Default::default()
    }).await?;
    println!("{}", res.text);
    Ok(())
}
```

## Updating for New `agy` Releases

All `agy`-specific code is isolated to:
- `src/types.rs` (`TARGET_AGY_VERSION`) & `Cargo.toml` (`[package.metadata.gravpath] target_agy`)
- `src/backend/` (`agy.rs`, `acp.rs`)
- `src/transform.rs` (routes frontend requests directly or transforms them into `TurnRequest`)
- `src/frontend/` (`http.rs`, `acp.rs`, `stdio.rs`)
- `src/help/*.rs`
