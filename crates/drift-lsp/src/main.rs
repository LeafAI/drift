use std::net::SocketAddr;

use clap::Parser;
use tokio::net::TcpListener;
use tower_lsp::{LspService, Server};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

mod diagnostics;
mod server;

use server::Backend;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[arg(long, default_value_t = 2099)]
    port: u16,

    #[arg(long, default_value = "127.0.0.1")]
    host: String,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "drift_lsp=info,tower_lsp=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let args = Args::parse();

    let addr: SocketAddr = format!("{}:{}", args.host, args.port).parse().expect("invalid address");

    let listener = TcpListener::bind(addr).await.expect("failed to bind");
    tracing::info!("Drift LSP server listening on {}", addr);

    let (stream, _) = listener.accept().await.expect("failed to accept connection");
    let (read, write) = tokio::io::split(stream);

    let (service, socket) = LspService::new(Backend::new);
    Server::new(read, write, socket).serve(service).await;
}
