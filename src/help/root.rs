pub const AFTER_HELP: &str = "\
BINARY LOOKUP:
  1. --bin <PATH>
  2. AGY_BIN environment variable
  3. PATH (agy / agy.exe)
  4. ~/.local/bin/agy (Unix) or %LOCALAPPDATA%\\agy\\bin\\agy.exe (Windows)

PASSTHROUGH ARGUMENTS:
  Arguments after `--` are forwarded verbatim to `agy` (both `agy acp` and
  one-shot `--json-schema` calls). Use this for newer or optional `agy` flags
  such as `--sandbox`, `--add-dir <DIR>`, `--agent <NAME>`, or `--disable-telemetry`.

EXAMPLES:
  gravpath run \"Explain this error\"
  gravpath --yolo run \"Fix tests\" -- --sandbox
  gravpath start --mode serve -b 127.0.0.1:4141
  gravpath start --mode acp -- --sandbox
  gravpath start --mode stdio

LOCKING:
  Only one `gravpath start` instance may run at a time, and `gravpath run` is
  blocked while a `start` server is active. Override lock path with GRAVPATH_LOCK.

EXIT CODES:
  0  Success
  1  Runtime or agy error
  2  Invalid CLI arguments or lock conflict
  3  agy binary not found or authentication required

Update src/help/*.rs alongside src/agy.rs and src/acp.rs when targeting a new agy release.";
