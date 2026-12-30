use crate::types::{Error, FrontendMode, Result, TurnResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: Value,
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

/// Format a completed TurnResult into the requested frontend output envelope.
pub fn format_turn_result(output: FrontendMode, result: &TurnResult) -> Result<String> {
    let val = match output {
        FrontendMode::Http => {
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
        FrontendMode::Acp => {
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
        FrontendMode::Stdio | FrontendMode::Ipc => json!({ "id": 1, "type": "ok", "data": result }),
    };
    serde_json::to_string(&val).map_err(|e| Error::Protocol(e.to_string()))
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
        let http: Value = serde_json::from_str(&format_turn_result(FrontendMode::Http, &res).unwrap()).unwrap();
        assert_eq!(http["object"], "chat.completion");
        assert_eq!(http["choices"][0]["message"]["content"], "hello");

        let acp: Value = serde_json::from_str(&format_turn_result(FrontendMode::Acp, &res).unwrap()).unwrap();
        assert_eq!(acp["jsonrpc"], "2.0");
        assert_eq!(acp["result"]["sessionId"], "s1");

        let stdio: Value = serde_json::from_str(&format_turn_result(FrontendMode::Stdio, &res).unwrap()).unwrap();
        assert_eq!(stdio["type"], "ok");
        assert_eq!(stdio["data"]["text"], "hello");

        let ipc: Value = serde_json::from_str(&format_turn_result(FrontendMode::Ipc, &res).unwrap()).unwrap();
        assert_eq!(ipc["type"], "ok");
        assert_eq!(ipc["data"]["text"], "hello");
    }
}
