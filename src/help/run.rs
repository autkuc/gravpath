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

EXIT CODES:
  0 ok, 1 runtime error, 2 invalid args, 3 missing agy/auth.";
