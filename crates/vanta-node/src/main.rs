#![forbid(unsafe_code)]

use clap::Parser;
use mimalloc::MiMalloc;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;
use vanta_mesh::MeshServer;
use vanta_node::ctl_link::{start_mesh_server, start_registration};
use vanta_node::{CdpProxy, Cli, Commands, NodeConfig, NodeRuntime, NodeServer};
use vanta_proto::VantaError;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Serve(args) => run_serve(args.into_node_config()).await,
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(code = ?err.code, message = %err.message, detail = ?err.detail, "vanta-node failed");
            ExitCode::FAILURE
        }
    }
}

async fn run_serve(config: NodeConfig) -> Result<(), VantaError> {
    config.check_exposure()?;
    let runtime = NodeRuntime::start(config).await?;
    let outcome = serve(&runtime).await;

    runtime.shutdown().await;
    outcome
}

async fn serve(runtime: &NodeRuntime) -> Result<(), VantaError> {
    let mesh = start_mesh_server(runtime)?;
    let server = NodeServer::bind(runtime.clone()).await?;
    let cdp = match runtime.config().cdp_port {
        0 => None,
        port => Some(CdpProxy::bind(runtime.clone(), port).await?),
    };
    let mesh_addr = mesh.as_ref().map(MeshServer::local_addr);
    let registration = start_registration(runtime, mesh_addr, server.local_addr())?;

    let config = runtime.config();
    tracing::info!(
        node_name = %config.node_name,
        zone = %config.zone,
        engine = %config.engine,
        render_mode = ?config.render_mode,
        pid1 = config.pid1,
        http_addr = %server.local_addr(),
        mesh_addr = ?mesh_addr,
        cdp_addr = ?cdp.as_ref().map(CdpProxy::local_addr),
        "vanta-node ready"
    );
    shutdown_signal().await;

    drop(cdp);
    if let Some(registration) = registration {
        registration.abort();
    }
    server.shutdown().await;
    if let Some(mesh) = mesh {
        let _ = mesh.shutdown().await;
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            let _ = sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
