#![forbid(unsafe_code)]

use clap::{Args, Parser, Subcommand};
use serde::de::DeserializeOwned;
use std::error::Error;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;
use vanta_ctl::{
    ControlPlane, ControlPlaneConfig, TlsListener, load_tls_config, router, start_mesh_server,
};
use vanta_store::HbStore;
use vanta_vault::derive_key_argon2;

#[derive(Parser)]
#[command(name = "vanta-ctl", version, about = "Vanta control plane")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve(ServeArgs),
}

#[derive(Args)]
struct ServeArgs {
    #[arg(long, env = "VANTA_CTL_BIND", default_value = "127.0.0.1:8443")]
    bind: SocketAddr,

    #[arg(long, env = "VANTA_CTL_DB", default_value = "vanta-ctl.db")]
    db: PathBuf,

    #[arg(long, env = "VANTA_CTL_MESH_BIND", default_value = "127.0.0.1:10000")]
    mesh_bind: SocketAddr,

    #[arg(long, env = "VANTA_CTL_MESH_NAME", value_delimiter = ',')]
    mesh_name: Vec<String>,

    #[arg(long, env = "VANTA_CTL_JWT_SECRET", hide_env_values = true)]
    jwt_secret: String,

    #[arg(long, env = "VANTA_CTL_VAULT_PASSPHRASE", hide_env_values = true)]
    vault_passphrase: String,

    #[arg(long, env = "VANTA_CTL_API_TOKEN", hide_env_values = true)]
    api_token: Option<String>,

    #[arg(long, env = "VANTA_CTL_ALLOW_ORIGIN", value_delimiter = ',')]
    allow_origin: Vec<String>,

    #[arg(long, env = "VANTA_CTL_POLICY_FILE")]
    policy_file: Option<PathBuf>,

    #[arg(long, env = "VANTA_CTL_EGRESS_FILE")]
    egress_file: Option<PathBuf>,

    #[arg(long, env = "VANTA_CTL_TLS_CERT", requires = "tls_key")]
    tls_cert: Option<PathBuf>,

    #[arg(long, env = "VANTA_CTL_TLS_KEY", requires = "tls_cert")]
    tls_key: Option<PathBuf>,

    #[arg(long, env = "VANTA_CTL_ALLOW_INSECURE_WS")]
    allow_insecure_ws: bool,

    #[arg(long, env = "VANTA_CTL_NODE_TLS_CA")]
    node_tls_ca: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let Command::Serve(args) = Cli::parse().command;
    match serve(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "vanta-ctl stopped");
            ExitCode::FAILURE
        }
    }
}

async fn serve(args: ServeArgs) -> Result<(), Box<dyn Error>> {
    if args.api_token.is_none() && !args.bind.ip().is_loopback() {
        return Err("--bind is reachable from the network: set --api-token".into());
    }
    let tls = match (&args.tls_cert, &args.tls_key) {
        (Some(cert), Some(key)) => Some(load_tls_config(cert, key)?),
        _ => None,
    };
    let store = HbStore::open(&args.db)?;
    let salt = load_or_create_salt(&args.db)?;
    let vault_key = derive_key_argon2(args.vault_passphrase.as_bytes(), &salt)?;

    let mut config = ControlPlaneConfig::new(args.jwt_secret, vault_key);
    config.api_token = args.api_token;
    config.allow_origins = args.allow_origin;
    config.mesh_names.extend(args.mesh_name);
    if !args.mesh_bind.ip().is_unspecified() {
        config.mesh_names.push(args.mesh_bind.ip().to_string());
    }
    if let Some(path) = args.policy_file {
        config.action_policy = read_json(&path)?;
    }
    if let Some(path) = args.egress_file {
        config.egress = read_json(&path)?;
    }

    config.allow_insecure_ws = args.allow_insecure_ws;
    if let Some(path) = args.node_tls_ca {
        let pem = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read '{}': {e}", path.display()))?;
        config.node_tls_ca = Some(pem);
    }

    let ctl = ControlPlane::new(store, config)?;
    let mesh = start_mesh_server(ctl.clone(), args.mesh_bind)?;
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    let addr = listener.local_addr()?;
    tracing::info!(http = %addr, tls = tls.is_some(), mesh = %mesh.local_addr(), "vanta-ctl is running");
    let app = router(ctl);
    match tls {
        Some(tls) => {
            axum::serve(TlsListener::new(listener, tls)?, app)
                .with_graceful_shutdown(shutdown_signal())
                .await?;
        }
        None => {
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await?;
        }
    }
    mesh.shutdown().await?;
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, Box<dyn Error>> {
    let text = std::fs::read(path).map_err(|e| format!("cannot read '{}': {e}", path.display()))?;
    Ok(serde_json::from_slice(&text)
        .map_err(|e| format!("invalid settings in '{}': {e}", path.display()))?)
}

fn load_or_create_salt(db: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut path = OsString::from(db);
    path.push(".salt");
    let path = PathBuf::from(path);
    match std::fs::read(&path) {
        Ok(salt) => return Ok(salt),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read '{}': {e}", path.display()).into()),
    }
    let salt = uuid::Uuid::new_v4().into_bytes();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| format!("cannot create '{}': {e}", path.display()))?;
    file.write_all(&salt)?;
    file.sync_all()?;
    Ok(salt.to_vec())
}

async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();
    let terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
    match terminate {
        Ok(mut terminate) => {
            tokio::select! {
                _ = interrupt => {}
                _ = terminate.recv() => {}
            }
        }
        Err(_) => {
            let _ = interrupt.await;
        }
    }
}
