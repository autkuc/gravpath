pub const AFTER_HELP: &str = "\
MODES (--mode):
  serve   Start the REST + OpenAI-compatible HTTP server on --bind (default 127.0.0.1:4141).
          Routes: GET /health, GET /v1/models, POST /v1/sessions, GET /v1/sessions,
          DELETE /v1/sessions/{id}, POST /v1/sessions/{id}/cancel, POST /v1/run,
          POST /v1/chat/completions.
  acp     Run a normalized ACP v1 JSON-RPC 2.0 proxy over stdin/stdout.
  stdio   Run a concurrent NDJSON IPC channel over stdin/stdout.
          Ops: version, models, run, session.{create,resume,list,send,cancel,close}.

ENVIRONMENT:
  GRAVPATH_BIND   HTTP listen address for --mode serve (default 127.0.0.1:4141)
  GRAVPATH_TOKEN  Optional bearer token required on all /v1/* HTTP routes
  GRAVPATH_LOCK   Override single-instance lock file path
  AGY_BIN         Override path to the agy binary

COMMON AGY PASSTHROUGH FLAGS (after `--`):
  --sandbox                 Run agy with terminal sandbox restrictions enabled
  --add-dir <DIR>           Add an extra directory to the workspace (repeatable)
  --agent <NAME>            Select a custom agent
  --disable-telemetry       Disable agy telemetry

EXAMPLES:
  gravpath start --mode serve
  gravpath start --mode serve -b 127.0.0.1:8080 --token secret -- --sandbox
  gravpath start --mode acp -- --sandbox --add-dir /path/to/repo
  gravpath --yolo start --mode stdio -- --sandbox

LOCKING:
  Acquires an exclusive OS file lock for the lifetime of the process. Prevents
  running multiple `start` instances (even with different modes) and blocks
  single-shot `gravpath run` while active.";
