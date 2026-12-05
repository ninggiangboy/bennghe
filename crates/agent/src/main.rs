// SPDX-License-Identifier: AGPL-3.0-only
use std::path::PathBuf;

use anyhow::Context;
use bn_agent::{Agent, Exit, Options, VERSION, config::DEFAULT_DATA_DIR, config::Paths, dockerx::DockerEngine};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "bennghe-agent", version = VERSION, about = "Bennghe node agent")]
struct Cli {
    /// Where the agent keeps its key, state and binaries.
    #[arg(long, global = true, default_value = DEFAULT_DATA_DIR)]
    data_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Register this node with a control plane.
    Enroll {
        /// Address of the control plane, such as https://bennghe.example.com.
        #[arg(long)]
        cp: String,
        /// Fingerprint of the control plane key, from the install command.
        #[arg(long)]
        cp_key: String,
        /// One-time join token. Can also be given in BN_JOIN_TOKEN to keep it out of `ps`.
        #[arg(long)]
        token: Option<String>,
        /// Extra CA certificates (PEM), for a control plane behind a private CA.
        #[arg(long)]
        ca_file: Option<PathBuf>,
    },
    /// Connect and keep this node in its desired state.
    Run,
    /// Rebuild `bn-wg0` from the local cache without the control plane. Used by
    /// `bn-wg-up.service` before Docker starts.
    WgUp,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_ansi(false).with_target(false).with_writer(std::io::stderr).init();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    // One thread: the agent mostly waits, and every extra thread costs memory.
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(execute(cli))
}

async fn execute(cli: Cli) -> anyhow::Result<()> {
    let paths = Paths::new(cli.data_dir);
    match cli.command {
        Command::Enroll { cp, cp_key, token, ca_file } => {
            let token =
                token.or_else(|| std::env::var("BN_JOIN_TOKEN").ok()).context("a join token is required (--token or BN_JOIN_TOKEN)")?;
            bn_agent::enroll(&paths, &DockerEngine::default(), &Options::default(), &cp, &cp_key, &token, ca_file).await?;
            println!("enrolled; start the service with: systemctl enable --now bennghe-agent");
            Ok(())
        }
        Command::Run => {
            let agent = Agent::open(paths, DockerEngine::default(), Options::default())?;
            match agent.run(shutdown_signal()).await? {
                Exit::Shutdown => Ok(()),
                // systemd starts the new binary (Restart=always).
                Exit::Restart => Ok(()),
            }
        }
        Command::WgUp => {
            // Fail closed: a node whose overlay cannot be rebuilt must not start Docker.
            bn_agent::wg::up_from_cache(&paths)?;
            bn_agent::firewall::restore_from_cache(&paths)?;
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}
