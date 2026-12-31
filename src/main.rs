mod capacity;
mod discord_profile;
mod error_watch;
mod events;
mod features;
mod inmu_route;
mod mcp;
mod sanitize_check;
mod secret_drop;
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
    /// Override the features JSON file path (default ~/.config/muse-ops/features.json; env MUSE_OPS_FEATURES_FILE)
    #[arg(long, global = true)]
    features_file: Option<String>,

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
    /// Inspect and toggle optional features (features.json) and profiles
    #[command(name = "features")]
    Features(features::Args),
    /// One-time tailnet URL form that saves a login directly into the Hermes Vault
    ///
    /// Plain HTTP is acceptable only inside the tailnet, where Tailscale encrypts
    /// traffic with WireGuard. Never expose this listener to the public internet
    /// or a LAN. --bind accepts only loopback or Tailscale/tailnet addresses.
    #[command(name = "secret-drop")]
    SecretDrop(secret_drop::Args),
    /// Route inmu prompts to Engramer memory or a llama.cpp fallback server
    #[command(name = "inmu-route")]
    InmuRoute(inmu_route::Args),
    /// Run the MCP stdio server exposing muse_* operational tools
    #[command(name = "mcp")]
    Mcp(mcp::Args),
}

fn gate(cli_features_file: Option<&str>, feature_id: &str) -> Result<(), ExitCode> {
    match features::ensure_enabled(cli_features_file, feature_id) {
        Ok(()) => Ok(()),
        Err((code, msg)) => {
            eprintln!("error: {msg}");
            Err(ExitCode::from(code as u8))
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let features_file = cli.features_file.clone();
    let features_file_arg = features_file.as_deref();
    features::set_cli_features_file(features_file_arg);

    macro_rules! gate_cmd {
        ($name:expr) => {
            if let Some(feature_id) = features::feature_for_command($name) {
                if let Err(code) = gate(features_file_arg, feature_id) {
                    return code;
                }
            }
        };
    }

    let code = match cli.command {
        Commands::ThreadWatch(args) => {
            gate_cmd!("thread-watch");
            thread_watch::run(&args)
        }
        Commands::ThreadWatchEnsure(args) => {
            gate_cmd!("thread-watch-ensure");
            thread_watch_ensure::run(&args)
        }
        Commands::ThreadWatchGc(args) => {
            gate_cmd!("thread-watch-gc");
            thread_watch_gc::run(&args)
        }
        Commands::ServiceWatch(args) => {
            gate_cmd!("service-watch");
            service_watch::run(&args)
        }
        Commands::TailnetForward(args) => {
            gate_cmd!("tailnet-forward");
            tailnet_forward::run(&args).await
        }
        Commands::DiscordProfile(args) => {
            gate_cmd!("discord-profile");
            discord_profile::run(&args)
        }
        Commands::Todo(args) => {
            gate_cmd!("todo");
            todo::run(&args)
        }
        Commands::Event(args) => {
            gate_cmd!("event");
            events::run_event(&args)
        }
        Commands::Inbox(args) => {
            gate_cmd!("inbox");
            events::run_inbox(&args)
        }
        Commands::Task(args) => {
            gate_cmd!("task");
            task_store::run(&args)
        }
        Commands::ErrorWatch(args) => {
            gate_cmd!("error-watch");
            if args.to_inbox {
                if let Err(code) = gate(features_file_arg, "event_inbox") {
                    return code;
                }
            }
            error_watch::run(&args)
        }
        Commands::SanitizeCheck(args) => {
            gate_cmd!("sanitize-check");
            sanitize_check::run(&args)
        }
        Commands::VerifyThread(args) => {
            gate_cmd!("verify-thread");
            if args.record {
                if let Err(code) = gate(features_file_arg, "task_store") {
                    return code;
                }
            }
            verify_thread::run(&args)
        }
        Commands::Capacity(args) => {
            gate_cmd!("capacity");
            capacity::run(&args)
        }
        Commands::Stats(args) => {
            gate_cmd!("stats");
            stats::run(&args)
        }
        Commands::Features(args) => features::run(&args),
        Commands::SecretDrop(args) => {
            gate_cmd!("secret-drop");
            secret_drop::run(&args).await
        }
        Commands::InmuRoute(args) => {
            gate_cmd!("inmu-route");
            inmu_route::run(&args)
        }
        Commands::Mcp(args) => {
            gate_cmd!("mcp");
            mcp::run(&args)
        }
    };
    ExitCode::from(code as u8)
}
