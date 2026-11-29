mod watch;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "rustiphy",
    version,
    about = "Token-efficient code graph for AI agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Keep the index of a repository up to date as files change.
    Watch {
        /// Repository root.
        #[arg(default_value = ".")]
        path: PathBuf,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Watch { path } => watch::run(&path).await,
    }
}
