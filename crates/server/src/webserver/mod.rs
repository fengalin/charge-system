use std::net::{Ipv4Addr, SocketAddrV4};

use anyhow::Context;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use charge_system_common_model::Notification;

use crate::{CommandSender, args};

mod api;
mod state;
mod world;
use state::AppState;

#[derive(Debug)]
pub struct Webserver {
    listener: TcpListener,
    notif_tx: broadcast::Sender<Notification>,
    notif_rx: broadcast::Receiver<Notification>,
    cmd_tx: CommandSender,
}

impl Webserver {
    pub async fn new(
        args: &args::Args,
        // we need the sender to subscribe to it when
        // new client connect, without buffering messages unnecessary
        notif_tx: broadcast::Sender<Notification>,
        cmd_tx: CommandSender,
    ) -> anyhow::Result<Self> {
        let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, args.webserver_port);

        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("binding to {addr}"))?;
        info!(%addr, "Listening");

        // subscribe right now so we don't miss the initial notifications
        // even if they are sent before we start polling
        let notif_rx = notif_tx.subscribe();

        Ok(Webserver {
            listener,
            notif_tx,
            notif_rx,
            cmd_tx,
        })
    }

    pub async fn into_task(self, token: CancellationToken) {
        let appstate = AppState::new(self.cmd_tx, self.notif_tx);

        // The recording task is the sole writer of `world`; SSE clients
        // subscribe to the channel on their own (fresh receiver per
        // connection).
        let recorder_hdl = tokio::spawn(appstate.clone().into_task(self.notif_rx));

        tokio::select! {
            biased;
            _  = token.cancelled() => {
                info!("shutting down due to stop request");
            }
            serve_res = axum::serve(self.listener, api::router(appstate)) => {
                if let Err(err) = serve_res {
                    warn!(%err, "error serving webapp");
                }
            }
        }

        info!("aborting the recording task");
        recorder_hdl.abort();
        let _ = recorder_hdl.await;
    }
}
