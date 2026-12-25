use crate::types::{
    Backend, Error, EventRx, Mode, Result, SessionInfo, SessionOpts, TARGET_AGY_VERSION,
    TurnRequest, TurnResult, VERSION,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: Value,
}

#[derive(Debug, Clone)]
pub enum Incoming {
    Prompt(TurnRequest),
    Messages {
        messages: Vec<ChatMessage>,
        model: Option<String>,
        schema: Option<Value>,
        timeout_ms: Option<u64>,
        reuse_session: bool,
    },
    AcpRaw { method: String, params: Value },
}

pub enum RouteOutcome {
    Stream(EventRx),
    Raw(Value),
}

pub fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    p.get("text").and_then(|t| t.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn messages_to_prompt(messages: &[ChatMessage], reuse_session: bool) -> Result<String> {
    if messages.is_empty() {
        return Err(Error::InvalidRequest("messages must not be empty".into()));
    }

    if reuse_session {
        let msg = messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .unwrap_or(&messages[messages.len() - 1]);
        return Ok(message_text(&msg.content));
    }

    if messages.len() == 1 && messages[0].role == "user" {
        return Ok(message_text(&messages[0].content));
    }

    let folded = messages
        .iter()
        .map(|m| format!("{}: {}", m.role, message_text(&m.content)))
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(folded)
}

/// Force-translate common ACP JSON-RPC methods onto any Backend implementation.
pub async fn force_acp_via_backend(
    backend: &dyn Backend,
    method: &str,
    params: Value,
) -> Result<Value> {
    let parse_opts = |p: &Value| SessionOpts {
        cwd: p.get("cwd").and_then(Value::as_str).map(PathBuf::from),
        model: p.get("model").and_then(Value::as_str).map(str::to_owned),
        mode: p.get("mode").and_then(Value::as_str).map(str::to_owned),
    };
    let sid = |p: &Value| -> Result<String> {
        p.get("sessionId")
            .or_else(|| p.get("session_id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| Error::InvalidRequest("missing sessionId".into()))
    };
    let to_acp = |info: &SessionInfo| {
        let mut obj = json!({ "sessionId": info.id });
        if let Some(ref cwd) = info.cwd {
            obj["cwd"] = json!(cwd);
        }
        if let Some(ref model) = info.model {
            obj["model"] = json!(model);
        }
        if let Some(ref title) = info.title {
            obj["title"] = json!(title);
        }
        obj
    };
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": 1,
            "agentInfo": { "name": "gravpath", "version": VERSION },
            "agentCapabilities": {
                "loadSession": true,
                "sessionCapabilities": { "resume": {}, "list": {}, "close": {} }
            },
            "_meta": { "targetAgyVersion": TARGET_AGY_VERSION, "transformed": true }
        })),
        "session/new" => Ok(to_acp(&backend.create_session(parse_opts(&params)).await?)),
        "session/resume" => {
            let id = sid(&params)?;
            Ok(to_acp(&backend.resume_session(&id, parse_opts(&params)).await?))
        }
        "session/list" => {
            let list: Vec<Value> = backend.list_sessions().await?.iter().map(to_acp).collect();
            Ok(json!({ "sessions": list }))
        }
        "session/close" => {
            backend.close_session(&sid(&params)?).await?;
            Ok(json!({}))
        }
        "session/cancel" => {
            backend.cancel_turn(&sid(&params)?).await?;
            Ok(json!({}))
        }
        _ => Err(Error::Unsupported(format!(
            "backend does not support direct ACP method `{method}`"
        ))),
    }
}

/// Format a completed TurnResult into the requested output mode envelope.
pub fn format_turn_result(output: Mode, result: &TurnResult) -> Result<String> {
    let val = match output {
        Mode::Http => {
            let content = if result.text.is_empty() {
                result
                    .structured_output
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_default()
            } else {
                result.text.clone()
            };
            json!({
                "id": format!("chatcmpl-{}", result.session_id),
                "object": "chat.completion",
                "model": "antigravity",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": content },
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": result.usage.input_tokens,
                    "completion_tokens": result.usage.output_tokens,
                    "total_tokens": result.usage.total_tokens
                }
            })
        }
        Mode::Acp => {
            let mut out = json!({
                "sessionId": result.session_id,
                "stopReason": if result.status.is_empty() { "end_turn" } else { &result.status },
                "text": result.text,
                "usage": {
                    "inputTokens": result.usage.input_tokens,
                    "outputTokens": result.usage.output_tokens,
                    "thinkingTokens": result.usage.thinking_tokens,
                    "cacheReadTokens": result.usage.cache_read_tokens,
                    "totalTokens": result.usage.total_tokens
                },
                "durationMs": result.duration_ms
            });
            if let Some(ref structured) = result.structured_output {
                out["structuredOutput"] = structured.clone();
            }
            json!({ "jsonrpc": "2.0", "id": 1, "result": out })
        }
        Mode::Stdio => json!({ "id": 1, "type": "ok", "data": result }),
    };
    serde_json::to_string(&val).map_err(|e| Error::Protocol(e.to_string()))
}

pub async fn dispatch(
    backend: &dyn Backend,
    _mode: Mode,
    session_id: Option<&str>,
    input: Incoming,
) -> Result<RouteOutcome> {
    match input {
        Incoming::AcpRaw { method, params } => {
            let res = if backend.supports_raw_acp() {
                backend.acp_raw(&method, params).await?
            } else {
                force_acp_via_backend(backend, &method, params).await?
            };
            Ok(RouteOutcome::Raw(res))
        }
        Incoming::Prompt(req) => {
            let sid = session_id
                .ok_or_else(|| Error::InvalidRequest("session_id is required".into()))?;
            let rx = backend.send_turn(sid, req).await?;
            Ok(RouteOutcome::Stream(rx))
        }
        Incoming::Messages {
            messages,
            model,
            schema,
            timeout_ms,
            reuse_session,
        } => {
            let sid = session_id
                .ok_or_else(|| Error::InvalidRequest("session_id is required".into()))?;
            let prompt = messages_to_prompt(&messages, reuse_session)?;
            let req = TurnRequest {
                prompt,
                model,
                schema,
                timeout_ms,
            };
            let rx = backend.send_turn(sid, req).await?;
            Ok(RouteOutcome::Stream(rx))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_fold_and_reuse() {
        let msgs = vec![
            ChatMessage { role: "system".into(), content: json!("be brief") },
            ChatMessage { role: "user".into(), content: json!("hi") },
        ];
        assert_eq!(messages_to_prompt(&msgs, false).unwrap(), "system: be brief\n\nuser: hi");
        assert_eq!(messages_to_prompt(&msgs, true).unwrap(), "hi");
        assert!(messages_to_prompt(&[], false).is_err());
    }

    #[test]
    fn format_turn_result_supports_all_modes() {
        let res = TurnResult {
            session_id: "s1".into(),
            status: "end_turn".into(),
            text: "hello".into(),
            structured_output: None,
            usage: Default::default(),
            duration_ms: 42,
        };
        let http: Value = serde_json::from_str(&format_turn_result(Mode::Http, &res).unwrap()).unwrap();
        assert_eq!(http["object"], "chat.completion");
        assert_eq!(http["choices"][0]["message"]["content"], "hello");

        let acp: Value = serde_json::from_str(&format_turn_result(Mode::Acp, &res).unwrap()).unwrap();
        assert_eq!(acp["jsonrpc"], "2.0");
        assert_eq!(acp["result"]["sessionId"], "s1");

        let stdio: Value = serde_json::from_str(&format_turn_result(Mode::Stdio, &res).unwrap()).unwrap();
        assert_eq!(stdio["type"], "ok");
        assert_eq!(stdio["data"]["text"], "hello");
    }
}
