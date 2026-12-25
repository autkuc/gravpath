pub mod backend {
    pub mod acp;
    pub mod agy;
    #[cfg(feature = "http")]
    pub mod http;
    #[cfg(feature = "stdio")]
    pub mod stdio;
}
pub mod frontend {
    #[cfg(feature = "acp")]
    pub mod acp;
    #[cfg(feature = "http")]
    pub mod http;
    #[cfg(feature = "stdio")]
    pub mod stdio;

    /// Bridge blocking std::io::{stdin,stdout} to async duplex streams so we don't need tokio's `io-std`.
    #[cfg(any(feature = "acp", feature = "stdio"))]
    pub(crate) async fn bridge_stdio<F, Fut>(f: F) -> crate::types::Result<()>
    where
        F: FnOnce(tokio::io::BufReader<tokio::io::DuplexStream>, tokio::io::DuplexStream) -> Fut,
        Fut: std::future::Future<Output = crate::types::Result<()>>,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::sync::mpsc;

        let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(32);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 8192];
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 || in_tx.blocking_send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let (mut pump_write, server_read) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            while let Some(chunk) = in_rx.recv().await {
                if pump_write.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });

        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(32);
        let (server_write, mut pump_read) = tokio::io::duplex(64 * 1024);
        let out_pump = tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            while let Ok(n) = pump_read.read(&mut buf).await {
                if n == 0 || out_tx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
        });
        let out_thread = std::thread::spawn(move || {
            use std::io::Write;
            let mut stdout = std::io::stdout().lock();
            while let Some(chunk) = out_rx.blocking_recv() {
                if stdout.write_all(&chunk).is_err() || stdout.flush().is_err() {
                    break;
                }
            }
        });

        let res = f(BufReader::new(server_read), server_write).await;
        let _ = out_pump.await;
        let _ = out_thread.join();
        res
    }
}
pub mod transform;
pub mod types;

pub use types::*;

use std::sync::Arc;

#[derive(Clone)]
pub struct Client {
    backend: Arc<dyn Backend>,
}

impl Client {
    pub async fn connect(cfg: Config) -> Result<Self> {
        Self::connect_with_mode(cfg, Mode::Acp).await
    }

    pub async fn connect_with_mode(cfg: Config, input: Mode) -> Result<Self> {
        let backend: Arc<dyn Backend> = match input {
            Mode::Acp => Arc::new(backend::acp::AcpBackend::connect(cfg).await?),
            #[cfg(feature = "http")]
            Mode::Http => Arc::new(backend::http::HttpBackend::connect(cfg).await?),
            #[cfg(not(feature = "http"))]
            Mode::Http => return Err(Error::Unsupported("http feature not enabled".into())),
            #[cfg(feature = "stdio")]
            Mode::Stdio => Arc::new(backend::stdio::StdioBackend::connect(cfg).await?),
            #[cfg(not(feature = "stdio"))]
            Mode::Stdio => return Err(Error::Unsupported("stdio feature not enabled".into())),
        };
        Ok(Self { backend })
    }

    pub fn backend(&self) -> Arc<dyn Backend> {
        Arc::clone(&self.backend)
    }

    pub async fn models(&self) -> Result<Vec<ModelInfo>> {
        self.backend.models().await
    }

    pub async fn session(&self, opts: SessionOpts) -> Result<Session> {
        let info = self.backend.create_session(opts).await?;
        Ok(Session {
            backend: Arc::clone(&self.backend),
            info,
        })
    }

    pub async fn resume(&self, id: &str, opts: SessionOpts) -> Result<Session> {
        let info = self.backend.resume_session(id, opts).await?;
        Ok(Session {
            backend: Arc::clone(&self.backend),
            info,
        })
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        self.backend.list_sessions().await
    }

    pub async fn run(&self, req: TurnRequest) -> Result<TurnResult> {
        let opts = SessionOpts {
            model: req.model.clone(),
            ..Default::default()
        };
        let session = self.session(opts).await?;
        let res = session.ask_request(req).await;
        let _ = session.close().await;
        res
    }
}

pub struct Session {
    backend: Arc<dyn Backend>,
    info: SessionInfo,
}

impl Session {
    pub fn id(&self) -> &str {
        &self.info.id
    }

    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    pub async fn send(&self, req: TurnRequest) -> Result<EventRx> {
        self.backend.send_turn(&self.info.id, req).await
    }

    pub async fn ask(&self, prompt: &str) -> Result<TurnResult> {
        self.ask_request(TurnRequest {
            prompt: prompt.to_string(),
            ..Default::default()
        })
        .await
    }

    pub async fn ask_request(&self, req: TurnRequest) -> Result<TurnResult> {
        let mut rx = self.send(req).await?;
        let mut text = String::new();
        let mut last_err: Option<String> = None;

        while let Some(ev) = rx.recv().await {
            match ev {
                Event::Text { text: t } => text.push_str(&t),
                Event::Done(result) => return Ok(result),
                Event::Error { message } => last_err = Some(message),
                _ => {}
            }
        }

        if let Some(msg) = last_err {
            return Err(Error::Protocol(msg));
        }
        Err(Error::Protocol(format!(
            "turn ended without Done event (partial text: {text})"
        )))
    }

    pub async fn cancel(&self) -> Result<()> {
        self.backend.cancel_turn(&self.info.id).await
    }

    pub async fn close(self) -> Result<()> {
        self.backend.close_session(&self.info.id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_agy_version_matches_cargo_toml() {
        let manifest = include_str!("../Cargo.toml");
        let needle = format!("target_agy = \"{TARGET_AGY_VERSION}\"");
        assert!(
            manifest.contains(&needle),
            "Cargo.toml [package.metadata.gravpath] must contain `{needle}`"
        );
    }
}
