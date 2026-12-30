pub const ABOUT: &str = "Start a persistent frontend (http, acp, stdio, or ipc)";

pub const AFTER_HELP: &str = "\
MODES (--mode):
  http    REST + OpenAI HTTP server on --bind (default 127.0.0.1:4141)
          Routes: /health, /v1/models, /v1/sessions, /v1/run, /v1/chat/completions
  acp     Normalized ACP v1 JSON-RPC 2.0 stdio frontend
  stdio   Concurrent NDJSON channel (ops: version, models, run, session.*)
  ipc     Multi-client NDJSON over Unix socket / Windows named pipe (--socket)

BACKENDS (--backend / --input):
  acp          `agy acp` stdio JSON-RPC server (default)
  stream-json  `agy --input-format stream-json --output-format stream-json`

PASSTHROUGH (`-- <AGY_ARGS>...`):
  Forwarded verbatim to `agy` (e.g. `--sandbox`, `--add-dir <DIR>`, `--agent <NAME>`).

EXAMPLES:
  gravpath start --mode http
  gravpath start --mode http --model gemini-4-neon-high -b 127.0.0.1:8080 --token secret
  gravpath --yolo start --mode acp -- --sandbox --add-dir /path/to/repo
  gravpath start --mode stdio
  gravpath start --mode ipc --socket /tmp/gravpath.sock

EXIT CODES:
  0 ok, 1 runtime error, 2 invalid args, 3 missing agy/auth.";
