use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("mock_agy: missing arguments");
        std::process::exit(2);
    }

    if args[0] == "models" {
        print!("\r\u{280b} Fetching available models...\r\u{2819} Fetching available models...\r");
        println!("gemini-4-neon-high            Gemini Neon (High)");
        println!("gemini-4-hydrogen-low         Gemini Hydrogen (Low)");
        return;
    }

    if args[0] == "acp" {
        run_acp(&args[1..]);
        return;
    }

    if let Some(pos) = args.iter().position(|a| a == "-p") {
        let prompt = args.get(pos + 1).cloned().unwrap_or_default();
        let schema_path = args
            .iter()
            .position(|a| a == "--json-schema")
            .and_then(|i| args.get(i + 1));
        let conv_id = args
            .iter()
            .position(|a| a == "--conversation")
            .and_then(|i| args.get(i + 1))
            .cloned()
            .unwrap_or_else(|| "mock-conv-1".to_string());

        let schema_exists = schema_path
            .map(|p| std::path::Path::new(p).exists())
            .unwrap_or(false);
        let structured = if schema_exists {
            let content = std::fs::read_to_string(schema_path.unwrap()).unwrap_or_default();
            let parsed: Value = serde_json::from_str(&content).unwrap_or(json!({}));
            json!({ "ok": true, "prompt": prompt, "schema_type": parsed.get("type").cloned().unwrap_or(json!("unknown")) })
        } else {
            json!({ "ok": false, "error": "missing schema file" })
        };

        let envelope = json!({
            "conversation_id": conv_id,
            "status": "SUCCESS",
            "response": serde_json::to_string(&structured).unwrap(),
            "structured_output": structured,
            "duration_seconds": 0.25,
            "num_turns": 1,
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "thinking_tokens": 0,
                "cache_read_tokens": 0,
                "total_tokens": 15
            },
            "extra_future_field": true
        });
        println!("{envelope}");
        return;
    }

    eprintln!("mock_agy: unsupported args: {args:?}");
    std::process::exit(2);
}

fn send(val: &Value) {
    let mut out = io::stdout().lock();
    writeln!(out, "{val}").unwrap();
    out.flush().unwrap();
}

fn run_acp(acp_args: &[String]) {
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let mut sessions: HashMap<String, Value> = HashMap::new();
    let mut counter: u64 = 1;
    let crash_on_prompt = std::env::var("MOCK_AGY_CRASH_ONCE").ok().as_deref() == Some("1");
    let crash_marker = std::env::var("MOCK_AGY_CRASH_MARKER").ok();

    while let Some(line) = lines.next() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));

        // Handle response to our own permission request (ignored here; driven inline in session/prompt)
        if method.is_empty() {
            continue;
        }

        match method {
            "initialize" => {
                if let Some(id) = id {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentCapabilities": {
                                "loadSession": true,
                                "load_session": true,
                                "sessionCapabilities": { "resume": {}, "list": {}, "close": {} },
                                "session_capabilities": { "resume": {}, "list": {}, "close": {} }
                            },
                            "agentInfo": { "name": "Mock AGY", "version": "1.6.2" },
                            "unknownFutureField": "ignored"
                        }
                    }));
                }
            }
            "session/new" => {
                let sid = format!("sess-{counter}");
                counter += 1;
                let info = json!({
                    "sessionId": sid,
                    "cwd": params.get("cwd").cloned().unwrap_or(Value::Null),
                    "model": params.get("model").cloned().unwrap_or(Value::Null),
                });
                sessions.insert(sid.clone(), info);
                if let Some(id) = id {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "sessionId": sid }
                    }));
                }
            }
            "session/resume" | "session/load" => {
                let sid = params
                    .get("sessionId")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                if sid == "auth-err" {
                    if let Some(id) = id {
                        send(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32000, "message": "authentication required" }
                        }));
                    }
                } else if !sessions.contains_key(&sid) {
                    if let Some(id) = id {
                        send(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32002, "message": format!("Session not found: {sid}") }
                        }));
                    }
                } else if let Some(id) = id {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "sessionId": sid }
                    }));
                }
            }
            "session/list" => {
                let list: Vec<Value> = sessions
                    .values()
                    .map(|v| json!({
                        "sessionId": v.get("sessionId"),
                        "cwd": v.get("cwd"),
                        "title": "Mock Session"
                    }))
                    .collect();
                if let Some(id) = id {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "sessions": list }
                    }));
                }
            }
            "session/close" => {
                if let Some(sid) = params.get("sessionId").and_then(|s| s.as_str()) {
                    sessions.remove(sid);
                }
                if let Some(id) = id {
                    send(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                }
            }
            "session/set_model" | "session/set_mode" => {
                if let Some(id) = id {
                    send(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                }
            }
            "session/prompt" => {
                let sid = params
                    .get("sessionId")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                let text = params
                    .get("prompt")
                    .and_then(|p| p.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|b| b.get("text"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string();

                if text == "__ARGS__" {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": acp_args.join(" ") }
                            }
                        }
                    }));
                    if let Some(id) = id {
                        send(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "stopReason": "end_turn" }
                        }));
                    }
                    continue;
                }

                if text == "__AUTH__" {
                    if let Some(id) = id {
                        send(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32000, "message": "not logged in" }
                        }));
                    }
                    continue;
                }

                if text == "__CRASH__" && crash_on_prompt {
                    if let Some(marker) = &crash_marker {
                        if !std::path::Path::new(marker).exists() {
                            let _ = std::fs::write(marker, "crashed");
                            eprintln!("simulated crash");
                            std::process::exit(42);
                        }
                    } else {
                        eprintln!("simulated crash");
                        std::process::exit(42);
                    }
                }

                if text == "__PERM__" {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": 9001,
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": sid,
                            "toolCall": { "title": "run_command" },
                            "options": [
                                { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                                { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
                            ]
                        }
                    }));
                    // Read permission response from stdin
                    if let Some(Ok(resp_line)) = lines.next() {
                        let resp: Value = serde_json::from_str(&resp_line).unwrap_or(json!({}));
                        let outcome = resp
                            .pointer("/result/outcome/optionId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("none");
                        send(&json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": format!("perm:{outcome}") }
                                }
                            }
                        }));
                    }
                    if let Some(id) = id {
                        send(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "stopReason": "end_turn" }
                        }));
                    }
                    continue;
                }

                // Emit thought, text chunks, unknown update, then finish
                send(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": { "type": "text", "text": "thinking..." }
                        }
                    }
                }));
                send(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("echo:{text}") }
                        }
                    }
                }));
                send(&json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "future_event_type",
                            "data": 123
                        }
                    }
                }));
                if let Some(id) = id {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "stopReason": "end_turn",
                            "_meta": {
                                "antigravity": {
                                    "turnUsage": {
                                        "input_tokens": 12,
                                        "output_tokens": 6,
                                        "thinking_tokens": 2,
                                        "cache_read_tokens": 0,
                                        "total_tokens": 20
                                    }
                                }
                            }
                        }
                    }));
                }
            }
            "session/cancel" => {
                // Notification; no response
            }
            other => {
                if let Some(id) = id {
                    send(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "echo_method": other, "params": params }
                    }));
                }
            }
        }
    }
}
