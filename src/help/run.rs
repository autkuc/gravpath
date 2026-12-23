pub const AFTER_HELP: &str = "\
INPUT:
  Pass PROMPT positionally, omit it to pipe from stdin, or pass `-` for stdin.

SCHEMA OUTPUT:
  `--schema` accepts inline JSON or a path to a JSON schema file. The schema is
  always written to a temporary file before invoking `agy -p --output-format json
  --json-schema <path>` so quoting works identically on Linux, macOS, and Windows.

COMMON AGY PASSTHROUGH FLAGS (after `--`):
  --sandbox                 Run agy with terminal sandbox restrictions enabled
  --add-dir <DIR>           Add an extra directory to the workspace (repeatable)
  --agent <NAME>            Select a custom agent for the run
  --disable-telemetry       Disable agy telemetry

EXAMPLES:
  gravpath run \"Summarize this repo\"
  cat diff.txt | gravpath run -m gemini-4-neon-high
  gravpath run --json --schema '{\"type\":\"object\"}' \"Parse v1.2.3\"
  gravpath --dangerously-skip-permissions run \"Run tests\" -- --sandbox

NOTE:
  Refuses to run while `gravpath start` is active (shared/exclusive OS file lock).";
