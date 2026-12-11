use clap::{Parser, Subcommand};
use fleetly::cli::{service::ServiceCommand, setup::SetupArgs, token::TokenCommand};

#[derive(Parser)]
#[command(
    name = "fleetly",
    version,
    about = "Mailbox and delivery gateway for coordinated coding agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the bridge of one harness (started by the harness itself).
    Bridge {
        #[command(subcommand)]
        harness: Harness,
    },
    /// Run the gateway server.
    Serve,
    /// Write the config and register the bridge in the installed harnesses.
    Setup(SetupArgs),
    /// Install or remove the per-user background service.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Show connected sessions and tasks in flight (never message content).
    Status,
    /// Manage installation tokens (run on the server host).
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
}

#[derive(Subcommand)]
enum Harness {
    /// Claude Code: MCP stdio server, one per session.
    Claude,
    /// Codex: MCP stdio server, one per thread.
    Codex,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Bridge {
            harness: Harness::Claude,
        } => fleetly::bridge::claude::run().await,
        Command::Bridge {
            harness: Harness::Codex,
        } => fleetly::bridge::codex::run().await,
        Command::Serve => serve().await,
        Command::Setup(args) => fleetly::cli::setup::run(args),
        Command::Service { command } => fleetly::cli::service::run_command(command),
        Command::Status => fleetly::cli::status::run().await,
        Command::Token { command } => fleetly::cli::token::run(command).await,
    }
}

/// `fleetly serve`: config, store, JSON logs, then the HTTP server until SIGINT/SIGTERM.
async fn serve() -> anyhow::Result<()> {
    use fleetly::{domain::SystemClock, server, store::Store};
    use std::sync::Arc;
    use tokio::signal::unix::{SignalKind, signal};

    let cfg = fleetly::config::load_server()?;
    server::init_logging();
    let store = Store::open(cfg.store_config(), Arc::new(SystemClock))?;
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let transport = server::ServerConfig {
        bind: cfg.bind,
        ..Default::default()
    };
    server::serve(transport, store, async move {
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
    })
    .await?;
    Ok(())
}
