#![forbid(unsafe_code)]

use clap::Parser;
use std::io::Write;
use std::process::ExitCode;
use vanta::{Cli, execute_cli};

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();

    let cli = Cli::parse();
    let json_mode = cli.json;

    match execute_cli(cli).await {
        Ok(output) => {
            if !output.stdout.is_empty() {
                let _ = std::io::stdout().write_all(output.stdout.as_bytes());
            }
            if !output.stderr.is_empty() {
                let _ = std::io::stderr().write_all(output.stderr.as_bytes());
            }
            if output.exit_code == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            if json_mode {
                if let Ok(json) = serde_json::to_string_pretty(&err) {
                    let _ = writeln!(std::io::stdout(), "{json}");
                } else {
                    let _ = writeln!(std::io::stderr(), "error: {err}");
                }
            } else {
                let _ = writeln!(std::io::stderr(), "error: {err}");
                if let Some(detail) = &err.detail {
                    let _ = writeln!(std::io::stderr(), "detail: {detail}");
                }
            }
            ExitCode::FAILURE
        }
    }
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
