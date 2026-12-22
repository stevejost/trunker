//! `trunker-gateway`: run the gateway (see the library's docs and
//! README.md). LAN only until TLS and connection limits (#259).

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use trunker_gateway::app::AppFiles;
use trunker_gateway::auth::{AuthConfig, Verifier, fetch_https};
use trunker_gateway::{GatewayConfig, start};
use trunker_wire::engine_link::{ENGINE_LINK_PATH, EngineCredential};

/// Relay one trunker engine to web clients on the LAN.
///
/// The engine connects out to ws://ADDR/engine with the engine credential
/// (`p25 trunk --gateway ws://ADDR/engine`); clients connect to
/// ws://ADDR/wire. With --oidc-issuer clients must sign in. No TLS yet:
/// LAN only.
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

    /// Make clients sign in with this OpenID Connect provider: its issuer,
    /// an https URL, exactly as in its tokens.
    #[arg(long, value_name = "URL", requires_all = ["oidc_client_id", "oidc_audience"])]
    oidc_issuer: Option<String>,

    /// The public client (PKCE, no secret) the apps sign in as.
    #[arg(long, value_name = "ID", requires = "oidc_issuer")]
    oidc_client_id: Option<String>,

    /// The audience access tokens must carry: this gateway's URL, as
    /// registered with the provider.
    #[arg(long, value_name = "URL", requires = "oidc_issuer")]
    oidc_audience: Option<String>,

    /// A user with the admin role, by the provider's subject (`sub`); may
    /// be repeated. Everyone else who signs in is a listener.
    #[arg(long, value_name = "SUB", requires = "oidc_issuer")]
    admin_subject: Vec<String>,
}

impl Cli {
    /// The token verifier, when a provider is configured.
    fn verifier(&mut self) -> Result<Option<Verifier>> {
        let (Some(issuer), Some(client_id), Some(audience)) = (
            self.oidc_issuer.take(),
            self.oidc_client_id.take(),
            self.oidc_audience.take(),
        ) else {
            return Ok(None);
        };
        let config = AuthConfig {
            issuer,
            client_id,
            audience,
            admin_subjects: std::mem::take(&mut self.admin_subject),
        };
        Ok(Some(Verifier::new(config, Box::new(fetch_https))?))
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
                // At trace level it logs every message, access tokens too.
                .add_directive("tungstenite=debug".parse()?),
        )
        .with_writer(std::io::stderr)
        .init();
    let mut cli = Cli::parse();
    let auth = cli.verifier()?;
    let sign_in = auth.is_some();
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
        auth,
    })?;
    let address = gateway
        .local_addr()
        .context("the listener has no address")?;
    tracing::info!(
        %address,
        engine = %format!("ws://{address}{ENGINE_LINK_PATH}"),
        app_files,
        sign_in,
        "gateway listening: plain HTTP and WebSocket without TLS, LAN only"
    );
    if !sign_in {
        tracing::warn!("no --oidc-issuer: everyone on the LAN can listen and save conversations");
    }
    gateway.wait();
    Ok(())
}
