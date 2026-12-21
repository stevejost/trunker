//! `trunker-gateway`: run the gateway (see the library's docs and
//! README.md). LAN only until client authentication (#204) and TLS (#259).

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use trunker_gateway::app::AppFiles;
use trunker_gateway::{GatewayConfig, start};
use trunker_wire::engine_link::{ENGINE_LINK_PATH, EngineCredential};

/// Relay one trunker engine to web clients on the LAN.
///
/// The engine connects out to ws://ADDR/engine with the engine credential
/// (`p25 trunk --gateway ws://ADDR/engine`); clients connect to
/// ws://ADDR/wire. No client authentication and no TLS yet: LAN only.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Address to listen on: a loopback or LAN address, never every
    /// interface (0.0.0.0) or a public one.
    #[arg(long, value_name = "ADDR", default_value = "127.0.0.1:7360")]
    listen: SocketAddr,

    /// File holding the engine credential. Without it the credential is
    /// read from the TRUNKER_ENGINE_CREDENTIAL environment variable. Make
    /// one with `openssl rand -hex 32`.
    #[arg(long, value_name = "FILE")]
    engine_credential_file: Option<PathBuf>,

    /// The built web app (clients/apps/scanner-web/dist), served at
    /// /app/. Without it the gateway serves no pages.
    #[arg(long, value_name = "DIR")]
    app_dir: Option<PathBuf>,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let credential = EngineCredential::load(cli.engine_credential_file.as_deref())?;
    let app = cli
        .app_dir
        .as_deref()
        .map(AppFiles::load)
        .transpose()?
        .unwrap_or_default();
    let app_files = app.len();
    let gateway = start(GatewayConfig {
        listen: cli.listen,
        credential,
        app,
    })?;
    let address = gateway
        .local_addr()
        .context("the listener has no address")?;
    tracing::info!(
        %address,
        engine = %format!("ws://{address}{ENGINE_LINK_PATH}"),
        app_files,
        "gateway listening: plain HTTP and WebSocket, no client authentication or TLS, LAN only"
    );
    gateway.wait();
    Ok(())
}
