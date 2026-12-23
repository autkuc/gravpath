pub mod acp;
pub mod agy;
#[cfg(feature = "server")]
pub mod http;
pub mod proxy_acp;
pub mod stdio;
pub mod types;

pub use types::*;

use std::sync::Arc;

/// High-level client wrapping an `AcpBackend`.
#[derive(Clone)]
pub struct Client {
    backend: Arc<dyn Backend>,
}

impl Client {
    pub async fn connect(cfg: Config) -> Result<Self> {
        let backend = acp::AcpBackend::connect(cfg).await?;
        Ok(Self {
            backend: Arc::new(backend),
        })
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

    /// Runs a single turn in an ephemeral session and closes it afterward.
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

/// Active conversation session.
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
