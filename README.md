<p align="center">
  <img src="assets/gravpath.svg" alt="gravpath" width="340" />
</p>

# gravpath

Headless wrapper around `agy` (Google Antigravity CLI). Works as a Rust library or a standalone CLI over HTTP, ACP, or stdio.

Targets `agy 1.6.2` on Linux, macOS, and Windows.

## Build

Needs a Rust toolchain (edition 2024).

```bash
cargo build --release
```

Binary lands at `target/release/gravpath`.

## Usage

Two commands: `run` for a single prompt, `start` for a long-running frontend (`http`, `acp`, or `stdio`).

```bash
gravpath run "Explain this diff"
cat diff.txt | gravpath run -m gemini-4-neon-high
gravpath run --json --schema '{"type":"object"}' "Parse v1.2.3"

gravpath start --mode http -b 127.0.0.1:4141
gravpath start --mode acp
gravpath start --mode stdio
```

Only one `start` runs at a time, and `run` refuses while `start` is active.

Use `--yolo` (or `--dangerously-skip-permissions`) to auto-approve tool calls. Anything after `--` goes straight to `agy`:

```bash
gravpath --yolo start --mode acp -- --sandbox --add-dir /path/to/repo
```

In `http` mode, `--token <SECRET>` protects `/v1/*` with bearer auth. Endpoints: `/health`, `/v1/models`, `/v1/sessions`, `/v1/run`, `/v1/chat/completions`.

See `gravpath run --help` and `gravpath start --help` for the rest.

## Library

Pick the frontends you want (`acp`, `http`, `stdio`; all on by default):

```toml
gravpath = { path = ".", default-features = false, features = ["acp"] }
```

```rust
use gravpath::{Client, Config, TurnRequest};

let client = Client::connect(Config::default()).await?;
let res = client.run(TurnRequest {
    prompt: "Reply with ok".into(),
    ..Default::default()
}).await?;
println!("{}", res.text);
```

## License

Copyright (c) 2026 Ali Utku Çakır

Licensed under the [MIT License](LICENSE).
