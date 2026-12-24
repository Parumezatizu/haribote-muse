mod service_watch;
mod tailnet_forward;
mod thread_watch;
mod util;

use clap::{Parser, Subcommand};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "muse-ops",
    version,
    about = "Operational helpers for Haribote Muse"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Watch one T3 Code thread and report once when its run ends
    #[command(name = "thread-watch")]
    ThreadWatch,
    /// Watch the local T3 Code service and report down/recovery transitions
    #[command(name = "service-watch")]
    ServiceWatch,
    /// Tailnet-only TCP forwarder to loopback
    #[command(name = "tailnet-forward")]
    TailnetForward,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.command {
        Commands::ThreadWatch => thread_watch::run(),
        Commands::ServiceWatch => service_watch::run(),
        Commands::TailnetForward => tailnet_forward::run().await,
    };
    ExitCode::from(code as u8)
}
