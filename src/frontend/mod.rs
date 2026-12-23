#[cfg(feature = "acp")]
pub mod acp;
#[cfg(feature = "http")]
pub mod http;
#[cfg(feature = "stdio")]
pub mod stdio;

#[cfg(any(feature = "acp", feature = "stdio"))]
use crate::types::Result;
#[cfg(any(feature = "acp", feature = "stdio"))]
use std::future::Future;
#[cfg(any(feature = "acp", feature = "stdio"))]
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
#[cfg(any(feature = "acp", feature = "stdio"))]
use tokio::sync::mpsc;

/// Bridge blocking std::io::{stdin,stdout} to async duplex streams so we don't need tokio's `io-std`.
#[cfg(any(feature = "acp", feature = "stdio"))]
pub(crate) async fn bridge_stdio<F, Fut>(f: F) -> Result<()>
where
    F: FnOnce(BufReader<DuplexStream>, DuplexStream) -> Fut,
    Fut: Future<Output = Result<()>>,
{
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
