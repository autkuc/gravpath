<p align="center">
  <img src="assets/gravpath.svg" alt="gravpath" width="340" />
</p>

# gravpath

Stable headless bridge for `agy` (Google Antigravity CLI), exposed as a Rust library and CLI over HTTP, ACP, and stdio.

Targets `agy 1.6.2` on Linux, macOS, and Windows.

## Build

Requires a Rust toolchain with edition 2024 support.

```bash
cargo build --release
./target/release/gravpath --version
```

The binary is in `target/release/gravpath`.

## Usage

`gravpath` has two commands: `run` for one-shot prompts and `start` for a long-running frontend (`http`, `acp`, or `stdio`).

```bash
# One-shot prompt (or pipe from stdin)
gravpath run "Explain this diff"
cat diff.txt | gravpath run -m gemini-4-neon-high
gravpath run --json --schema '{"type":"object"}' "Parse v1.2.3"

# Start a frontend (only one runs at a time; blocks `run` while active)
gravpath start --mode http -b 127.0.0.1:4141
gravpath start --mode acp
gravpath start --mode stdio
```

Pass `--dangerously-skip-permissions` (or `--yolo`) to auto-approve tool calls, and put extra `agy` flags after `--`:

```bash
gravpath --yolo start --mode acp -- --sandbox --add-dir /path/to/repo
```

In `http` mode, pass `--token <SECRET>` to require `Authorization: Bearer <SECRET>` on `/v1/*`:

- `GET /health`
- `GET /v1/models`
- `POST /v1/sessions`, `GET /v1/sessions`, `DELETE /v1/sessions/{id}`, `POST /v1/sessions/{id}/cancel`
- `POST /v1/run` (sync or SSE with `stream: true`)
- `POST /v1/chat/completions` (OpenAI-compatible, sync or SSE, optional `x-session-id` header)

Run `gravpath run --help` or `gravpath start --help` for full flags.

## Library

Enable only the frontends you want (`acp`, `http`, `stdio`; all enabled by default):

```toml
gravpath = { path = ".", default-features = false, features = ["acp"] }
```

```rust
use gravpath::{Client, Config, TurnRequest};

#[tokio::main]
async fn main() -> gravpath::Result<()> {
    let client = Client::connect(Config::default()).await?;
    let res = client.run(TurnRequest {
        prompt: "Reply with ok".into(),
        ..Default::default()
    }).await?;
    println!("{}", res.text);
    Ok(())
}
```

## License

Copyright (c) 2026 Ali Utku Çakır

Licensed under the [MIT License](LICENSE).
