use std::{io::IsTerminal, net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use mini_md_mcp::{
    auth::{Tokens, add_token},
    server::router,
    store::Store,
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// An MCP server for a git repository of markdown files.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve(ServeArgs),
    /// Create a token for a client and print it. Restart the server afterwards.
    AddToken {
        /// Shown as the author of the client's commits.
        name: String,
        /// The file of token hashes to add to.
        #[arg(long, env = "MINI_MD_MCP_TOKENS")]
        tokens: PathBuf,
    },
}

#[derive(Args)]
struct ServeArgs {
    /// The git repository containing the notes, for example
    /// git@github.com:you/notes.git.
    #[arg(long, env = "MINI_MD_MCP_REMOTE")]
    remote: String,

    /// The branch to read from and push to.
    #[arg(long, env = "MINI_MD_MCP_BRANCH", default_value = "main")]
    branch: String,

    /// Where to keep our clone. This must be empty or missing on the first run.
    #[arg(long, env = "MINI_MD_MCP_CLONE")]
    clone: PathBuf,

    /// The file of token hashes created by add-token.
    #[arg(long, env = "MINI_MD_MCP_TOKENS")]
    tokens: PathBuf,

    /// The address to listen on.
    #[arg(long, env = "MINI_MD_MCP_LISTEN", default_value = "127.0.0.1:8080")]
    listen: SocketAddr,

    /// How often to look for changes pushed by others, in seconds.
    #[arg(
        long,
        env = "MINI_MD_MCP_POLL_SECONDS",
        default_value_t = 60,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    poll_seconds: u64,

    /// Refuse changes that make a note longer than this. Longer notes can still
    /// be shortened.
    #[arg(long, env = "MINI_MD_MCP_MAX_NOTE_BYTES")]
    max_note_bytes: Option<usize>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "mini_md_mcp=info,warn".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    match Cli::parse().command {
        Command::Serve(args) => serve(args).await,
        Command::AddToken { name, tokens } => {
            println!("{}", add_token(&tokens, &name)?);
            Ok(())
        }
    }
}

async fn serve(args: ServeArgs) -> Result<()> {
    let tokens = Tokens::load(&args.tokens)?;
    let store = Store::open(&args.remote, &args.branch, &args.clone, args.max_note_bytes).await?;
    tokio::spawn(poll(store.clone(), Duration::from_secs(args.poll_seconds)));

    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("could not listen on {}", args.listen))?;
    tracing::info!("listening on http://{}/mcp", args.listen);

    let shutdown = CancellationToken::new();
    let router = router(store, tokens, shutdown.child_token());
    let mut terminate = signal(SignalKind::terminate())?;
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            shutdown.cancel();
        })
        .await?;
    Ok(())
}

/// Pick up changes that were pushed to the remote directly.
async fn poll(store: Store, interval: Duration) {
    loop {
        tokio::time::sleep(interval).await;
        if let Err(e) = store.pull().await {
            tracing::warn!("{e:#}");
        }
    }
}
