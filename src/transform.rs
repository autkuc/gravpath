use crate::types::{Backend, Error, EventRx, Mode, Result, TurnRequest};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Message shape accepted by OpenAI-style Completions frontends.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: Value,
}

/// Normalized input handed by any frontend into the central transformer.
#[derive(Debug, Clone)]
pub enum Incoming {
    /// Direct prompt turn (from `run`, `stdio`, or REST `/v1/run`).
    Prompt(TurnRequest),
    /// OpenAI chat messages to be folded into a prompt turn.
    Messages {
        messages: Vec<ChatMessage>,
        model: Option<String>,
        schema: Option<Value>,
        timeout_ms: Option<u64>,
        reuse_session: bool,
    },
    /// Raw ACP JSON-RPC request (from `acp` frontend).
    AcpRaw { method: String, params: Value },
}

/// Output produced by [`dispatch`].
pub enum RouteOutcome {
    Stream(EventRx),
    Raw(Value),
}

/// Extract plain text from an OpenAI-style message `content` field.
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

/// Transform OpenAI chat messages into a single prompt string for a backend turn.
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

/// Transform any frontend [`Incoming`] payload and either route it directly to a
/// matching backend or shape it into a [`TurnRequest`] for the active backend.
pub async fn dispatch(
    backend: &dyn Backend,
    _mode: Mode,
    session_id: Option<&str>,
    input: Incoming,
) -> Result<RouteOutcome> {
    match input {
        Incoming::AcpRaw { method, params } => {
            if backend.supports_raw_acp() {
                let res = backend.acp_raw(&method, params).await?;
                Ok(RouteOutcome::Raw(res))
            } else {
                Err(Error::Unsupported(format!(
                    "backend does not support direct ACP method `{method}`"
                )))
            }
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
}
