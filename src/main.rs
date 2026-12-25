mod capacity;
mod discord_profile;
mod error_watch;
mod events;
mod sanitize_check;
mod service_watch;
mod stats;
mod tailnet_forward;
mod task_store;
mod todo;
mod thread_watch;
mod thread_watch_ensure;
mod thread_watch_gc;
mod util;
mod verify_thread;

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
    ThreadWatch(thread_watch::Args),
    /// Ensure a Hermes cron watcher exists (and is armed) for a T3 Code thread
    #[command(name = "thread-watch-ensure")]
    ThreadWatchEnsure(thread_watch_ensure::Args),
    /// Garbage-collect old paused t3-watch-* cron jobs, auto scripts and completion markers
    #[command(name = "thread-watch-gc")]
    ThreadWatchGc(thread_watch_gc::Args),
    /// Watch the local T3 Code service and report down/recovery transitions
    #[command(name = "service-watch")]
    ServiceWatch(service_watch::Args),
    /// Tailnet-only TCP forwarder to loopback
    #[command(name = "tailnet-forward")]
    TailnetForward(tailnet_forward::Args),
    /// Update the Discord bot application description from the latest Hermes session
    #[command(name = "discord-profile")]
    DiscordProfile(discord_profile::Args),
    /// TODO/project dashboard across manual tasks, T3 Code threads and completion inbox
    #[command(name = "todo")]
    Todo(todo::Args),
    /// Record completion events for the persistent inbox
    #[command(name = "event")]
    Event(events::EventArgs),
    /// Inspect/verify/dismiss completion inbox events
    #[command(name = "inbox")]
    Inbox(events::InboxArgs),
    /// Per-task persistent file store (task.json/brief.md/log.jsonl/artifacts.json)
    #[command(name = "task")]
    Task(task_store::Args),
    /// Watch T3 Code error/terminal_failure items and report new matching errors
    #[command(name = "error-watch")]
    ErrorWatch(error_watch::Args),
    /// Scan tracked/target files for personal home paths, Discord IDs, private IPs and secrets
    #[command(name = "sanitize-check")]
    SanitizeCheck(sanitize_check::Args),
    /// Deterministic parent verification for a T3 Code thread (counts, paths, commits, linux-only)
    #[command(name = "verify-thread")]
    VerifyThread(verify_thread::Args),
    /// Report active T3 thread/subagent capacity and quota headroom for parallel execution
    #[command(name = "capacity")]
    Capacity(capacity::Args),
    /// Aggregate events/task_store/T3 run telemetry (completion, 503/429, dismiss, duration)
    #[command(name = "stats")]
    Stats(stats::Args),
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = match cli.command {
        Commands::ThreadWatch(args) => thread_watch::run(&args),
        Commands::ThreadWatchEnsure(args) => thread_watch_ensure::run(&args),
        Commands::ThreadWatchGc(args) => thread_watch_gc::run(&args),
        Commands::ServiceWatch(args) => service_watch::run(&args),
        Commands::TailnetForward(args) => tailnet_forward::run(&args).await,
        Commands::DiscordProfile(args) => discord_profile::run(&args),
        Commands::Todo(args) => todo::run(&args),
        Commands::Event(args) => events::run_event(&args),
        Commands::Inbox(args) => events::run_inbox(&args),
        Commands::Task(args) => task_store::run(&args),
        Commands::ErrorWatch(args) => error_watch::run(&args),
        Commands::SanitizeCheck(args) => sanitize_check::run(&args),
        Commands::VerifyThread(args) => verify_thread::run(&args),
        Commands::Capacity(args) => capacity::run(&args),
        Commands::Stats(args) => stats::run(&args),
    };
    ExitCode::from(code as u8)
}
