pub const ABOUT: &str = "Start a persistent frontend (http, acp, or stdio)";

pub const AFTER_HELP: &str = "\
MODES (--mode):
  http    REST + OpenAI HTTP server on --bind (default 127.0.0.1:4141) [alias: serve]
          Routes: /health, /v1/models, /v1/sessions, /v1/run, /v1/chat/completions
  acp     Normalized ACP v1 JSON-RPC 2.0 stdio frontend
  stdio   Concurrent NDJSON channel (ops: version, models, run, session.*)

ENVIRONMENT:
  AGY_BIN         Override path to the agy binary
  GRAVPATH_BIND   HTTP listen address for --mode http (default 127.0.0.1:4141)
  GRAVPATH_TOKEN  Optional bearer token required on /v1/* HTTP routes

PASSTHROUGH (`-- <AGY_ARGS>...`):
  Forwarded verbatim to `agy` (e.g. `--sandbox`, `--add-dir <DIR>`, `--agent <NAME>`).

EXAMPLES:
  gravpath start --mode http
  gravpath start --mode http -b 127.0.0.1:8080 --token secret -- --sandbox
  gravpath --yolo start --mode acp -- --sandbox --add-dir /path/to/repo
  gravpath start --mode stdio

EXIT CODES:
  0 ok, 1 runtime error, 2 invalid args, 3 missing agy/auth.";
