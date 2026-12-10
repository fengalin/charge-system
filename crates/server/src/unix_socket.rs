use anyhow::{Context, bail};
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use std::path::Path;
use std::time::Duration;

use charge_system_common_model::notification::{self, Notification};

const RECONNECT: Duration = Duration::from_secs(5);
/// Bound on writes to the OLED status client: if it stops reading, drop it
/// instead of blocking the accept loop forever.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct UnixSocketNotifier {
    listener: UnixListener,
    notif_rx: broadcast::Receiver<Notification>,
}

impl UnixSocketNotifier {
    pub fn new(notif_rx: broadcast::Receiver<Notification>) -> anyhow::Result<Self> {
        let socket_path = Path::new(notification::UNIX_SOCKET_PATH);
        if socket_path.exists() {
            std::fs::remove_file(socket_path).context("unix socket")?;
        }

        let listener = UnixListener::bind(socket_path).context("binding unix socket")?;

        Ok(UnixSocketNotifier { listener, notif_rx })
    }

    pub async fn into_task(mut self, token: CancellationToken) {
        tokio::select! {
            biased;
            _  = token.cancelled() => {
                info!("shutting down due to stop request");
            }
            _ = self.accept() => (),
        }

        self.remove_socket();
    }

    pub async fn accept(&mut self) -> anyhow::Result<()> {
        let mut log_accept_failure = true;

        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    log_accept_failure = true;

                    if let Err(err) = self.serve(stream).await {
                        info!("error serving unix socket: {err}");
                    }
                }
                Err(err) => {
                    if log_accept_failure {
                        log_accept_failure = false;
                        warn!("error accepting unix socket: {err}");
                    }

                    tokio::time::sleep(RECONNECT).await;
                }
            }
        }
    }

    /// Serve a single client serially (the status app is the only client);
    /// once it disconnects (or stalls past `WRITE_TIMEOUT`), go back to
    /// `accept`.
    async fn serve(&mut self, mut stream: UnixStream) -> anyhow::Result<()> {
        let mut buf = vec![0; 1024];
        loop {
            let msg = self.notif_rx.recv().await.context("notif chan receiver")?;
            match &msg {
                Notification::Status { .. }
                | Notification::BmsUpdate { .. }
                | Notification::Connection { .. }
                | Notification::ChargingPlan(_) => (),
                Notification::Metrics(_) => continue,
            }

            buf.clear();
            serde_json::to_writer(&mut buf, &msg)?;
            buf.push(b'\n');

            match timeout(WRITE_TIMEOUT, stream.write(buf.as_slice())).await {
                Ok(res) => {
                    res.context("writing to unix socket")?;
                }
                Err(_) => bail!("timed out writing to the unix socket client, dropping it"),
            }
        }
    }

    fn remove_socket(&self) {
        let socket_path = Path::new(notification::UNIX_SOCKET_PATH);
        if socket_path.exists() {
            let _ = std::fs::remove_file(socket_path)
                .inspect_err(|err| error!("error removing socket {err}"));
        }
    }
}

impl Drop for UnixSocketNotifier {
    fn drop(&mut self) {
        self.remove_socket();
    }
}
