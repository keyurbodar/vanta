#![forbid(unsafe_code)]

mod audio;
pub mod browser;
pub mod cdp_proxy;
pub mod cli;
pub mod config;
pub mod control_bridge;
pub mod ctl_link;
pub mod display;
pub mod egress;
pub mod egress_proxy;
pub mod http;
pub mod mesh;
mod node_commands;
pub mod profiles;
#[cfg(target_os = "linux")]
mod reaper;
pub mod rtc;
pub mod runtime;
pub mod script_exec;
pub mod session_controls;
pub mod stream;
mod x11_stream;

pub use browser::{BrowserLaunchConfig, BrowserSessionManager, SessionView};
pub use cdp_proxy::CdpProxy;
pub use cli::{Cli, CliEngine, Commands, ServeArgs};
pub use config::{NodeConfig, ScreenSize, UdpPorts};
pub use control_bridge::UnifiedControl;
pub use egress::EgressGate;
pub use http::build_router;
pub use runtime::{HealthResponse, NodeRuntime, ScreencastStatsDto};

use std::net::SocketAddr;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vanta_proto::{ErrorCode, VantaError};

pub struct NodeServer {
    local_addr: SocketAddr,
    runtime: NodeRuntime,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl NodeServer {
    pub async fn bind(runtime: NodeRuntime) -> Result<Self, VantaError> {
        runtime.config().check_exposure()?;
        let listener = TcpListener::bind(runtime.config().bind_addr)
            .await
            .map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    "failed to bind vanta-node HTTP listener",
                    err.to_string(),
                )
            })?;
        let local_addr = listener.local_addr().map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                "failed to read vanta-node local_addr",
                err.to_string(),
            )
        })?;

        let service =
            build_router(runtime.clone()).into_make_service_with_connect_info::<SocketAddr>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let task = tokio::spawn(async move {
            let server = axum::serve(listener, service).with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            });
            if let Err(err) = server.await {
                tracing::error!(error = %err, "vanta-node HTTP server exited with error");
            }
        });

        Ok(Self {
            local_addr,
            runtime,
            shutdown_tx: Some(shutdown_tx),
            task,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn runtime(&self) -> &NodeRuntime {
        &self.runtime
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
        self.runtime.shutdown().await;
    }
}
