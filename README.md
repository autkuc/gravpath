<p align="center">
  <img src="assets/gravpath.svg" alt="gravpath" width="320" />
</p>

`agy` (the Google Antigravity CLI) moves fast, and scripting directly against it gets brittle across updates. `gravpath` wraps your local `agy` binary and exposes a steady interface you can talk to over HTTP (including `/v1/chat/completions`), ACP, stdio, IPC (Unix socket / Windows named pipe), or directly as a Rust crate.

Currently tracks `agy 1.6.5` across Linux, macOS, and Windows.

## Build

Requires Rust with edition 2024 support, plus `agy` installed and signed in on your machine.

```bash
cargo build --release
```


## Usage

For one-off prompts, use `run` (either pass a prompt string or pipe into stdin):

```bash
gravpath run "Explain what changed in the last commit"
git diff | gravpath run -m gemini-4-neon-high
gravpath run --json --schema '{"type":"object"}' "Parse v1.2.3"
```

To keep a server or pipe open, use `start` with `--mode` set to `http`, `acp`, `stdio`, or `ipc`:

```bash
gravpath start --mode http -b 127.0.0.1:4141 --token my-secret
gravpath start --mode acp
gravpath start --mode stdio
gravpath start --mode ipc --socket /tmp/gravpath.sock
```

By default `gravpath` drives `agy acp`. You can switch to `agy`'s `stream-json` backend (`--input-format stream-json --output-format stream-json`) with `--backend stream-json` (alias: `--input`, `ndjson`) and pair it with any frontend mode:

```bash
gravpath --backend stream-json start --mode http
gravpath --backend stream-json run "Summarize this diff"
```

Only one `start` process is allowed at a time, and `gravpath run` won't run while a server is up.

If you want `agy` to run tools without stopping for confirmation, pass `--yolo` (or `--dangerously-skip-permissions`). Any flags placed after `--` are forwarded as-is to `agy`:

```bash
gravpath --yolo start --mode acp -- --sandbox --add-dir /path/to/repo
```

In `http` mode, `--token` puts bearer auth in front of `/v1/*` (`/v1/chat/completions`, `/v1/models`, `/v1/sessions`, `/v1/run`).

## Using as a crate

All four frontends (`acp`, `http`, `stdio`, `ipc`) are enabled by default. Both `agy` backends (`acp` and `stream-json`) are always available. If you only want the Rust client without pulling in `axum`, turn default features off:

```toml
[dependencies]
gravpath = { git = "https://github.com/autkuc/gravpath", default-features = false }
```

```rust
use gravpath::{Client, Config, TurnRequest};

#[tokio::main]
async fn main() -> gravpath::Result<()> {
    let client = Client::connect(Config::default()).await?;
    let reply = client
        .run(TurnRequest {
            prompt: "Summarize src/lib.rs in two sentences.".into(),
            ..Default::default()
        })
        .await?;

    println!("{}", reply.text);
    Ok(())
}
```

## License

Copyright (c) 2026 Ali Utku Çakır

Licensed under the [MIT License](LICENSE).
