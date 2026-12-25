#![cfg(feature = "http")]

// Minimal HTTP/1.1 client backend over tokio::net::TcpStream (zero extra deps).
// Talks to a gravpath-compatible HTTP server (/v1/models, /v1/sessions, /v1/run).
use crate::types::{
    Backend, BoxFuture, Config, Error, Event, EventRx, ModelInfo, Result, SessionInfo,
    SessionOpts, TurnRequest,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:4141";

#[derive(Clone)]
struct Endpoint {
    host: String,
    port: u16,
    prefix: String,
}

impl Endpoint {
    fn parse(raw: &str) -> Result<Self> {
        if raw.starts_with("https://") {
            return Err(Error::Unsupported(
                "https:// upstream not supported; use plain http://".into(),
            ));
        }
        let rest = raw
            .strip_prefix("http://")
            .unwrap_or(raw)
            .trim_end_matches('/');
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(Error::InvalidRequest(format!("invalid http url: {raw}")));
        }
        let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
            if let Ok(port_num) = p.parse::<u16>() {
                (h.trim_matches(['[', ']']).to_string(), port_num)
            } else {
                (authority.trim_matches(['[', ']']).to_string(), 80)
            }
        } else {
            (authority.trim_matches(['[', ']']).to_string(), 80)
        };
        Ok(Self {
            host,
            port,
            prefix: path.trim_end_matches('/').to_string(),
        })
    }

    fn host_header(&self) -> String {
        if self.port == 80 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn full_path(&self, path: &str) -> String {
        format!("{}{}", self.prefix, path)
    }
}

pub struct HttpBackend {
    endpoint: Endpoint,
    token: Option<String>,
    model: Option<String>,
}

impl HttpBackend {
    pub async fn connect(cfg: Config) -> Result<Self> {
        let raw_url = cfg
            .binary
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let endpoint = Endpoint::parse(&raw_url)?;
        let token = cfg
            .env
            .get("GRAVPATH_TOKEN")
            .cloned()
            .filter(|t| !t.is_empty());
        Ok(Self {
            endpoint,
            token,
            model: cfg.model,
        })
    }

    async fn open_stream(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<BufReader<TcpStream>> {
        let mut stream = TcpStream::connect((self.endpoint.host.as_str(), self.endpoint.port))
            .await
            .map_err(|e| Error::Protocol(format!("http connect failed: {e}")))?;
        let payload = body
            .map(|v| serde_json::to_vec(v).map_err(|e| Error::Protocol(e.to_string())))
            .transpose()?
            .unwrap_or_default();

        let mut req = format!(
            "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json, text/event-stream\r\n",
            self.endpoint.full_path(path),
            self.endpoint.host_header()
        );
        if let Some(tok) = &self.token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if !payload.is_empty() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");

        stream.write_all(req.as_bytes()).await?;
        if !payload.is_empty() {
            stream.write_all(&payload).await?;
        }
        stream.flush().await?;
        Ok(BufReader::new(stream))
    }

    async fn read_status_and_headers(reader: &mut BufReader<TcpStream>) -> Result<(u16, bool)> {
        let mut status_line = String::new();
        let n = reader.read_line(&mut status_line).await?;
        if n == 0 {
            return Err(Error::Protocol("empty http response".into()));
        }
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| Error::Protocol(format!("bad http status line: {}", status_line.trim())))?;

        let mut chunked = false;
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
        Ok((status, chunked))
    }

    async fn read_body(reader: &mut BufReader<TcpStream>, chunked: bool) -> Result<String> {
        if !chunked {
            let mut body = String::new();
            reader.read_to_string(&mut body).await?;
            return Ok(body);
        }
        let mut out = Vec::new();
        let mut size_line = String::new();
        loop {
            size_line.clear();
            let n = reader.read_line(&mut size_line).await?;
            if n == 0 {
                break;
            }
            let hex = size_line.trim().split(';').next().unwrap_or("").trim();
            if hex.is_empty() {
                continue;
            }
            let size = usize::from_str_radix(hex, 16)
                .map_err(|e| Error::Protocol(format!("bad chunk size `{hex}`: {e}")))?;
            if size == 0 {
                break;
            }
            let mut chunk = vec![0u8; size];
            reader.read_exact(&mut chunk).await?;
            out.extend_from_slice(&chunk);
            let mut crlf = String::new();
            let _ = reader.read_line(&mut crlf).await;
        }
        String::from_utf8(out).map_err(|e| Error::Protocol(format!("invalid utf8 body: {e}")))
    }

    async fn request_json(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut reader = self.open_stream(method, path, body).await?;
        let (status, chunked) = Self::read_status_and_headers(&mut reader).await?;
        let text = Self::read_body(&mut reader, chunked).await?;
        if status >= 400 {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.pointer("/error/message").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| text.trim().to_string());
            return Err(match status {
                400 => Error::InvalidRequest(msg),
                401 | 403 => Error::AuthRequired(msg),
                404 => Error::SessionNotFound(msg),
                501 => Error::Unsupported(msg),
                504 => Error::Timeout,
                _ => Error::Protocol(format!("http {status}: {msg}")),
            });
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .map_err(|e| Error::Protocol(format!("invalid http json response: {e}")))
    }
}

impl Backend for HttpBackend {
    fn supports_raw_acp(&self) -> bool {
        false
    }

    fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> {
        Box::pin(async move {
            let val = self.request_json("GET", "/v1/models", None).await?;
            let list = val
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(list
                .into_iter()
                .filter_map(|m| {
                    let id = m.get("id")?.as_str()?.to_string();
                    let display_name = m
                        .get("display_name")
                        .and_then(Value::as_str)
                        .unwrap_or(&id)
                        .to_string();
                    Some(ModelInfo { id, display_name })
                })
                .collect())
        })
    }

    fn create_session(&self, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        Box::pin(async move {
            let opts = SessionOpts {
                model: opts.model.or_else(|| self.model.clone()),
                ..opts
            };
            let body = serde_json::to_value(&opts).map_err(|e| Error::Protocol(e.to_string()))?;
            let val = self.request_json("POST", "/v1/sessions", Some(&body)).await?;
            serde_json::from_value(val)
                .map_err(|e| Error::Protocol(format!("invalid session response: {e}")))
        })
    }

    fn resume_session(&self, id: &str, opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
        let id = id.to_string();
        Box::pin(async move {
            Ok(SessionInfo {
                id,
                cwd: opts.cwd,
                model: opts.model.or_else(|| self.model.clone()),
                title: None,
            })
        })
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
        Box::pin(async move {
            let val = self.request_json("GET", "/v1/sessions", None).await?;
            let list = val.get("sessions").cloned().unwrap_or_else(|| json!([]));
            serde_json::from_value(list)
                .map_err(|e| Error::Protocol(format!("invalid sessions response: {e}")))
        })
    }

    fn close_session(&self, id: &str) -> BoxFuture<'_, Result<()>> {
        let id = id.to_string();
        Box::pin(async move {
            let _ = self
                .request_json("DELETE", &format!("/v1/sessions/{id}"), None)
                .await?;
            Ok(())
        })
    }

    fn send_turn(&self, session_id: &str, req: TurnRequest) -> BoxFuture<'_, Result<EventRx>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            let mut body = json!({
                "prompt": req.prompt,
                "session_id": session_id,
                "stream": true,
            });
            if let Some(m) = req.model.or_else(|| self.model.clone()) {
                body["model"] = json!(m);
            }
            if let Some(s) = req.schema {
                body["schema"] = s;
            }

            let mut reader = self.open_stream("POST", "/v1/run", Some(&body)).await?;
            let (status, _chunked) = Self::read_status_and_headers(&mut reader).await?;
            if status >= 400 {
                let text = Self::read_body(&mut reader, false).await.unwrap_or_default();
                return Err(Error::Protocol(format!("http {status}: {}", text.trim())));
            }

            let (tx, rx) = mpsc::channel(256);
            tokio::spawn(async move {
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if let Some(data) = trimmed.strip_prefix("data:") {
                                let data = data.trim();
                                if data.is_empty() || data == "[DONE]" {
                                    continue;
                                }
                                if let Ok(ev) = serde_json::from_str::<Event>(data)
                                    && tx.send(ev).await.is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            let _ = tx
                                .send(Event::Error {
                                    message: format!("http stream read error: {e}"),
                                })
                                .await;
                            break;
                        }
                    }
                }
            });

            Ok(rx)
        })
    }

    fn cancel_turn(&self, session_id: &str) -> BoxFuture<'_, Result<()>> {
        let session_id = session_id.to_string();
        Box::pin(async move {
            let _ = self
                .request_json("POST", &format!("/v1/sessions/{session_id}/cancel"), None)
                .await?;
            Ok(())
        })
    }

    fn acp_raw(&self, method: &str, params: Value) -> BoxFuture<'_, Result<Value>> {
        let method = method.to_string();
        Box::pin(async move { crate::transform::force_acp_via_backend(self, &method, params).await })
    }
}

#[cfg(test)]
mod tests {
    use super::Endpoint;

    #[test]
    fn parses_http_endpoints() {
        let ep = Endpoint::parse("http://127.0.0.1:8080/api/").unwrap();
        assert_eq!(ep.host, "127.0.0.1");
        assert_eq!(ep.port, 8080);
        assert_eq!(ep.full_path("/v1/models"), "/api/v1/models");

        let ep2 = Endpoint::parse("localhost").unwrap();
        assert_eq!(ep2.host, "localhost");
        assert_eq!(ep2.port, 80);

        assert!(Endpoint::parse("https://example.com").is_err());
    }
}
