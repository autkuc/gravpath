use crate::types::{Error, ModelInfo, Result, TurnRequest, TurnResult, Usage};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::process::{Child, ChildStdin, Command};

static SCHEMA_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempFile(PathBuf);

impl TempFile {
    fn create(bytes: &[u8]) -> Result<Self> {
        use std::io::Write;
        let seq = SCHEMA_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("gravpath-schema-{}-{seq}.json", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        file.write_all(bytes)?;
        Ok(Self(path))
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Strip Windows verbatim path prefixes (`\\?\` and `\\?\UNC\`).
pub fn clean_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Resolve `agy`: explicit path -> `PATH` -> OS default install location.
pub fn find_binary(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        let cleaned = clean_path(p);
        return if cleaned.is_file() {
            Ok(cleaned)
        } else {
            Err(Error::BinaryNotFound)
        };
    }

    let names: &[&str] = if cfg!(windows) {
        &["agy.exe", "agy"]
    } else {
        &["agy"]
    };

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(clean_path(&candidate));
                }
            }
        }
    }

    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let candidate = PathBuf::from(local).join("agy").join("bin").join("agy.exe");
            if candidate.is_file() {
                return Ok(clean_path(&candidate));
            }
        }
    } else if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(home).join(".local").join("bin").join("agy");
        if candidate.is_file() {
            return Ok(clean_path(&candidate));
        }
    }

    Err(Error::BinaryNotFound)
}

/// Cleanly shut down a spawned child process: drop stdin, wait up to 1s, then kill.
pub async fn shutdown_child(mut child: Child, stdin: Option<ChildStdin>) {
    drop(stdin);
    if tokio::time::timeout(Duration::from_secs(1), child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

/// Strip ANSI CSI escape sequences from a string.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse `agy models` stdout after stripping `\r` spinner frames and ANSI sequences.
pub fn parse_models(raw: &str) -> Vec<ModelInfo> {
    let mut out = Vec::new();
    for line in raw.lines() {
        // Spinner frames overwrite the same line using `\r`; keep the last non-empty segment.
        let segment = line
            .split('\r')
            .map(strip_ansi)
            .map(|s| s.trim().to_string())
            .rfind(|s| !s.is_empty());
        let Some(clean) = segment else {
            continue;
        };

        if clean.starts_with("Fetching available models")
            || clean.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
        {
            continue;
        }

        // Expect `<slug>  <Display Name>` (two or more spaces, or a tab).
        let Some((id, display)) = split_model_line(&clean) else {
            continue;
        };
        let id = id.trim();
        let display = display.trim();
        if !id.is_empty() && !display.is_empty() && !id.contains(' ') {
            out.push(ModelInfo {
                id: id.to_string(),
                display_name: display.to_string(),
            });
        }
    }
    out
}

fn split_model_line(line: &str) -> Option<(&str, &str)> {
    if let Some(idx) = line.find('\t') {
        return Some((&line[..idx], &line[idx + 1..]));
    }
    let bytes = line.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i] == b' ' && bytes[i + 1] == b' ' {
            return Some((&line[..i], &line[i + 2..]));
        }
    }
    None
}

/// Run `agy models` and return the parsed model list.
pub async fn models(bin: &Path, env: &BTreeMap<String, String>) -> Result<Vec<ModelInfo>> {
    let output = Command::new(bin)
        .arg("models")
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await?;

    if !output.status.success() {
        return Err(Error::ProcessExited {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_models(&stdout))
}

#[derive(Debug, Default, Deserialize)]
struct OneshotEnvelope {
    #[serde(default, alias = "session_id", alias = "conversationId")]
    conversation_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    response: Option<String>,
    #[serde(default)]
    structured_output: Option<Value>,
    #[serde(default)]
    duration_seconds: Option<f64>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    usage: Option<Usage>,
}

/// Run a one-shot `agy -p <prompt> --output-format json --json-schema <temp_path>`.
/// Writes the JSON schema to a temporary file to avoid cross-platform quoting issues.
pub async fn oneshot_schema(
    bin: &Path,
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    session_id: Option<&str>,
    req: &TurnRequest,
    allow_all: bool,
    extra_args: &[String],
) -> Result<TurnResult> {
    let schema = req
        .schema
        .as_ref()
        .ok_or_else(|| Error::InvalidRequest("schema is required for oneshot_schema".into()))?;

    let schema_bytes = serde_json::to_vec(schema)
        .map_err(|e| Error::InvalidRequest(format!("invalid schema json: {e}")))?;
    let tmp = TempFile::create(&schema_bytes)?;
    let schema_path = tmp.0.clone();

    let mut cmd = Command::new(bin);
    cmd.arg("-p")
        .arg(&req.prompt)
        .arg("--output-format")
        .arg("json")
        .arg("--json-schema")
        .arg(&schema_path);

    if let Some(sid) = session_id
        && !sid.is_empty()
    {
        cmd.arg("--conversation").arg(sid);
    }
    if let Some(model) = &req.model {
        cmd.arg("--model").arg(model);
    }
    if allow_all {
        cmd.arg("--dangerously-skip-permissions");
    }
    if !extra_args.is_empty() {
        cmd.args(extra_args);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(clean_path(dir));
    }

    cmd.envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let start = Instant::now();
    let child = cmd.spawn()?;
    let fut = child.wait_with_output();
    let output = if let Some(ms) = req.timeout_ms {
        tokio::time::timeout(Duration::from_millis(ms), fut)
            .await
            .map_err(|_| Error::Timeout)??
    } else {
        fut.await?
    };

    // Keep temp file alive until after child finishes.
    drop(tmp);

    if !output.status.success() {
        return Err(Error::ProcessExited {
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let env_parsed: OneshotEnvelope = parse_envelope(&stdout)
        .ok_or_else(|| Error::Protocol(format!("invalid oneshot JSON output: {}", stdout.trim())))?;

    let elapsed_ms = start.elapsed().as_millis() as u64;
    let duration_ms = env_parsed
        .duration_ms
        .or_else(|| env_parsed.duration_seconds.map(|s| (s * 1000.0).round() as u64))
        .unwrap_or(elapsed_ms);

    Ok(TurnResult {
        session_id: env_parsed
            .conversation_id
            .or_else(|| session_id.map(ToString::to_string))
            .unwrap_or_default(),
        status: env_parsed.status.unwrap_or_else(|| "SUCCESS".to_string()),
        text: env_parsed.response.unwrap_or_default(),
        structured_output: env_parsed.structured_output,
        usage: env_parsed.usage.unwrap_or_default(),
        duration_ms,
    })
}

fn parse_envelope(stdout: &str) -> Option<OneshotEnvelope> {
    if let Ok(v) = serde_json::from_str::<OneshotEnvelope>(stdout.trim()) {
        return Some(v);
    }
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<OneshotEnvelope>(trimmed) {
            return Some(v);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_path_strips_verbatim_prefixes() {
        assert_eq!(clean_path(Path::new(r"\\?\C:\foo\bar")), PathBuf::from(r"C:\foo\bar"));
        assert_eq!(clean_path(Path::new(r"\\?\UNC\srv\share\a")), PathBuf::from(r"\\srv\share\a"));
        assert_eq!(clean_path(Path::new("/tmp/a")), PathBuf::from("/tmp/a"));
    }

    #[test]
    fn parse_models_strips_spinner_frames() {
        let raw = "\r\u{280b} Fetching available models...\rgemini-4-neon-high   Gemini Neon (High)\ngemini-4-hydrogen-low\tGemini Hydrogen (Low)\n";
        let m = parse_models(raw);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].id, "gemini-4-neon-high");
        assert_eq!(m[1].display_name, "Gemini Hydrogen (Low)");
    }
}
