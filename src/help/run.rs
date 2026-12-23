pub const ABOUT: &str = "Run a single prompt (reads stdin if omitted or \"-\")";

pub const AFTER_HELP: &str = "\
BINARY LOOKUP:
  --bin <PATH> -> AGY_BIN -> PATH -> ~/.local/bin/agy or %LOCALAPPDATA%\\agy\\bin\\agy.exe

PASSTHROUGH (`-- <AGY_ARGS>...`):
  Forwarded verbatim to `agy` (e.g. `--sandbox`, `--add-dir <DIR>`, `--agent <NAME>`).

EXAMPLES:
  gravpath run \"Summarize this repo\"
  cat diff.txt | gravpath run -m gemini-4-neon-high
  gravpath run --json --schema '{\"type\":\"object\"}' \"Parse v1.2.3\"
  gravpath --yolo run \"Run tests\" -- --sandbox

LOCKING & EXIT CODES:
  Blocked while `gravpath start` is running (override path via GRAVPATH_LOCK).
  Exit codes: 0 ok, 1 runtime error, 2 invalid args/lock conflict, 3 missing agy/auth.

CHANGES:
  v0.1.0 (target agy 1.6.2)
    - Initial release; --dangerously-skip-permissions (alias: --yolo)
    - Verbatim `-- <AGY_ARGS>...` passthrough and tempfile --schema handling
    - Blocked while `gravpath start` holds the OS lock";
