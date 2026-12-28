#![cfg(feature = "ipc")]

use crate::types::{Backend, Result};
use std::future::Future;
use std::sync::Arc;
use tokio::io::BufReader;
use tokio::task::JoinSet;

/// Returns the default platform-specific IPC endpoint path.
pub fn default_endpoint() -> String {
    #[cfg(unix)]
    {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            return std::path::PathBuf::from(dir)
                .join("gravpath.sock")
                .to_string_lossy()
                .into_owned();
        }
        std::env::temp_dir()
            .join("gravpath.sock")
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(windows)]
    {
        r"\\.\pipe\gravpath".to_string()
    }
}

pub async fn serve(backend: Arc<dyn Backend>, endpoint: &str) -> Result<()> {
    serve_with_shutdown(backend, endpoint, std::future::pending()).await
}

pub async fn serve_with_shutdown<F>(
    backend: Arc<dyn Backend>,
    endpoint: &str,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send,
{
    #[cfg(unix)]
    {
        serve_unix(backend, endpoint, shutdown).await
    }
    #[cfg(windows)]
    {
        serve_windows(backend, endpoint, shutdown).await
    }
}

#[cfg(unix)]
struct SocketCleanup(std::path::PathBuf);

#[cfg(unix)]
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
async fn serve_unix<F>(backend: Arc<dyn Backend>, endpoint: &str, shutdown: F) -> Result<()>
where
    F: Future<Output = ()> + Send,
{
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    let path = std::path::PathBuf::from(endpoint);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    let listener = UnixListener::bind(&path)?;
    let _cleanup = SocketCleanup(path.clone());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

    let mut tasks = JoinSet::new();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let backend = Arc::clone(&backend);
                tasks.spawn(async move {
                    let (reader, writer) = tokio::io::split(stream);
                    if let Err(err) = crate::frontend::stdio::run_io(
                        backend,
                        BufReader::new(reader),
                        writer,
                    )
                    .await
                    {
                        eprintln!("gravpath ipc: client error: {err}");
                    }
                });
            }
        }
        while let Some(res) = tasks.try_join_next() {
            if let Err(err) = res {
                eprintln!("gravpath ipc: task join error: {err}");
            }
        }
    }

    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

#[cfg(windows)]
async fn serve_windows<F>(backend: Arc<dyn Backend>, endpoint: &str, shutdown: F) -> Result<()>
where
    F: Future<Output = ()> + Send,
{
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(endpoint)?;

    let mut tasks = JoinSet::new();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            res = server.connect() => {
                res?;
                let client = server;
                server = ServerOptions::new().create(endpoint)?;
                let backend = Arc::clone(&backend);
                tasks.spawn(async move {
                    let (reader, writer) = tokio::io::split(client);
                    if let Err(err) = crate::frontend::stdio::run_io(
                        backend,
                        BufReader::new(reader),
                        writer,
                    )
                    .await
                    {
                        eprintln!("gravpath ipc: client error: {err}");
                    }
                });
            }
        }
        while let Some(res) = tasks.try_join_next() {
            if let Err(err) = res {
                eprintln!("gravpath ipc: task join error: {err}");
            }
        }
    }

    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::types::{
        BoxFuture, Error, EventRx, ModelInfo, SessionInfo, SessionOpts, TARGET_AGY_VERSION,
        TurnRequest, VERSION,
    };
    use serde_json::Value;
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    use tokio::sync::oneshot;

    struct DummyBackend;

    impl Backend for DummyBackend {
        fn models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn create_session(&self, _opts: SessionOpts) -> BoxFuture<'_, Result<SessionInfo>> {
            Box::pin(async { Err(Error::Unsupported("dummy".into())) })
        }
        fn resume_session(
            &self,
            _id: &str,
            _opts: SessionOpts,
        ) -> BoxFuture<'_, Result<SessionInfo>> {
            Box::pin(async { Err(Error::Unsupported("dummy".into())) })
        }
        fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn close_session(&self, _id: &str) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn send_turn(&self, _id: &str, _req: TurnRequest) -> BoxFuture<'_, Result<EventRx>> {
            Box::pin(async { Err(Error::Unsupported("dummy".into())) })
        }
        fn cancel_turn(&self, _id: &str) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn acp_raw(&self, _method: &str, _params: Value) -> BoxFuture<'_, Result<Value>> {
            Box::pin(async { Err(Error::Unsupported("dummy".into())) })
        }
    }

    async fn query_version(path: &str, id: u64) -> Value {
        let stream = UnixStream::connect(path).await.unwrap();
        let (r, mut w) = tokio::io::split(stream);
        let req = format!("{{\"id\":{id},\"op\":\"version\"}}\n");
        w.write_all(req.as_bytes()).await.unwrap();
        w.flush().await.unwrap();

        let mut reader = BufReader::new(r);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(line.trim()).unwrap()
    }

    #[tokio::test]
    async fn unix_ipc_serves_concurrent_clients_and_cleans_up() {
        let path = std::env::temp_dir()
            .join(format!("gravpath-test-{}.sock", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let (tx, rx) = oneshot::channel::<()>();
        let server_path = path.clone();
        let server = tokio::spawn(async move {
            serve_with_shutdown(Arc::new(DummyBackend), &server_path, async {
                let _ = rx.await;
            })
            .await
        });

        for _ in 0..50 {
            if std::path::Path::new(&path).exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let (r1, r2) = tokio::join!(query_version(&path, 1), query_version(&path, 2));
        for (res, id) in [(r1, 1), (r2, 2)] {
            assert_eq!(res["id"], id);
            assert_eq!(res["type"], "ok");
            assert_eq!(res["data"]["version"], VERSION);
            assert_eq!(res["data"]["target_agy_version"], TARGET_AGY_VERSION);
        }

        let _ = tx.send(());
        server.await.unwrap().unwrap();
        assert!(!std::path::Path::new(&path).exists());
    }
}
