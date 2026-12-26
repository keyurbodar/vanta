#![forbid(unsafe_code)]

pub mod cli;
pub mod commands;
pub mod daemon;
pub mod doctor;
pub mod executor;

pub use cli::{
    Cli, Command, DEFAULT_TIMEOUT_MS, DaemonCommand, FlowCommand, GetCommand, SessionCommand,
    VpsCommand,
};
pub use commands::{CliOutput, default_store_path, execute_cli, resolve_cli_engine};
pub use daemon::{DaemonStatus, DaemonStopResult, LocalNodeState};
pub use doctor::{ALL_ENGINES, DoctorReport, EngineStatus, build_doctor_report, run_doctor};
pub use executor::HbCliExecutor;

use clap::Parser;
use std::ffi::OsString;
use vanta_proto::{ErrorCode, VantaError};

pub async fn run_cli_from<I, T>(args: I) -> Result<CliOutput, VantaError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::try_parse_from(args).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            "failed to parse CLI arguments",
            err.to_string(),
        )
    })?;
    execute_cli(cli).await
}
