//! `trunker-gateway`: run the gateway (see the library's docs and
//! README.md). Its port is plain HTTP, for the engine and a TLS proxy.

use std::env::VarError;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use trunker_gateway::app::AppFiles;
use trunker_gateway::auth::{AuthConfig, Verifier, fetch_https};
use trunker_gateway::store::{Store, StoreError};
use trunker_gateway::{GatewayConfig, metrics, start};
use trunker_wire::engine_link::{ENGINE_LINK_PATH, EngineCredential};

/// The environment variable that holds the database URL when no file is
/// given.
const DATABASE_URL_ENV: &str = "TRUNKER_DATABASE_URL";

/// Relay one trunker engine to web and mobile clients.
///
/// The engine connects out to ws://ADDR/engine with the engine credential
/// (`p25 trunk --gateway ws://ADDR/engine`); clients connect to
/// ws://ADDR/wire. Clients must sign in with the --oidc-issuer, unless
/// --no-sign-in is given. The port is plain HTTP: for public access put a
/// TLS proxy in front, and let only the proxy and the engine reach it.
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
    /// an https URL, exactly as in its tokens. Needed unless --no-sign-in
    /// is given.
    #[arg(long, value_name = "URL", requires_all = ["oidc_client_id", "oidc_audience"])]
    oidc_issuer: Option<String>,

    /// Let everyone who can reach the gateway do everything, as an admin,
    /// without signing in. Only for a LAN you trust, never behind a public
    /// proxy.
    #[arg(long, conflicts_with = "oidc_issuer")]
    no_sign_in: bool,

    /// The public client (PKCE, no secret) the apps sign in as.
    #[arg(long, value_name = "ID", requires = "oidc_issuer")]
    oidc_client_id: Option<String>,

    /// The audience access tokens must carry: this gateway's URL, as
    /// registered with the provider.
    #[arg(long, value_name = "URL", requires = "oidc_issuer")]
    oidc_audience: Option<String>,

    /// A user with the admin role, by the provider's subject (`sub`); may
    /// be repeated. Everyone else has the role stored in the database, or
    /// is a listener.
    #[arg(long, value_name = "SUB", requires = "oidc_issuer")]
    admin_subject: Vec<String>,

    /// Also accept tokens from this Clerk JWT template, for apps that
    /// sign in with Clerk's native SDK. The template must set `aud` to
    /// the --oidc-audience.
    #[arg(long, value_name = "NAME", requires = "oidc_issuer")]
    clerk_token_template: Option<String>,

    /// File holding the URL of the PostgreSQL database for users' roles
    /// and profiles: postgres://USER:PASSWORD@HOST:PORT/DATABASE. Without
    /// it the URL is read from the TRUNKER_DATABASE_URL environment
    /// variable; without either, no roles or profiles are kept. Needs
    /// --oidc-issuer.
    #[arg(long, value_name = "FILE", requires = "oidc_issuer")]
    database_url_file: Option<PathBuf>,

    /// Serve metrics for Prometheus at http://ADDR/metrics: totals only,
    /// no users. A loopback or LAN address, on a port that the proxy in
    /// front of the web app does not pass on. Off by default.
    #[arg(long, value_name = "ADDR")]
    metrics_listen: Option<SocketAddr>,
}

impl Cli {
    /// The token verifier; `None` only with --no-sign-in. Neither that nor
    /// a provider is an error, so that options lost from a public
    /// deployment stop it instead of opening it to everyone.
    fn verifier(&mut self) -> Result<Option<Verifier>> {
        let (Some(issuer), Some(client_id), Some(audience)) = (
            self.oidc_issuer.take(),
            self.oidc_client_id.take(),
            self.oidc_audience.take(),
        ) else {
            if !self.no_sign_in {
                bail!(
                    "clients have no way to sign in: give --oidc-issuer, --oidc-client-id and \
                     --oidc-audience, or --no-sign-in to make everyone who can reach the gateway \
                     an admin"
                );
            }
            return Ok(None);
        };
        let config = AuthConfig {
            issuer,
            client_id,
            audience,
            admin_subjects: std::mem::take(&mut self.admin_subject),
            token_template: self.clerk_token_template.take(),
        };
        Ok(Some(Verifier::new(config, Box::new(fetch_https))?))
    }
}

/// The database URL in `file` if one is given, else in the environment
/// variable, if that is set and not empty. No error repeats it.
fn database_url(file: Option<&Path>) -> Result<Option<String>> {
    if let Some(path) = file {
        let url = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the database URL file {}", path.display()))?;
        return Ok(Some(url.trim().to_owned()));
    }
    database_url_from_env(std::env::var(DATABASE_URL_ENV))
}

/// The database URL in the environment variable's `value`. An empty one
/// counts as not set: that is how compose files pass on an unset one.
fn database_url_from_env(value: Result<String, VarError>) -> Result<Option<String>> {
    match value {
        Ok(url) => Ok(Some(url.trim().to_owned()).filter(|url| !url.is_empty())),
        Err(VarError::NotPresent) => Ok(None),
        // Its own message would quote the value.
        Err(VarError::NotUnicode(_)) => bail!("{DATABASE_URL_ENV} is not valid UTF-8"),
    }
}

/// The store in the database at `url`. If the database does not work now
/// the gateway starts anyway, as calls and audio do not need it, and the
/// store connects when it can. Only what waiting cannot mend is an error:
/// a bad URL, or a schema from a newer gateway.
fn open_store(url: &str) -> Result<Store> {
    let store = Store::new(url)?;
    match store.check() {
        Ok(()) => tracing::info!("the profile database is ready"),
        Err(error @ StoreError::NewerSchema { .. }) => return Err(error.into()),
        Err(error) => tracing::warn!(
            %error,
            "the profile database does not work; until it does, profiles are unavailable and \
             only --admin-subject users have more than the listener role"
        ),
    }
    Ok(store)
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
    let database_url = database_url(cli.database_url_file.as_deref())?;
    if database_url.is_some() && !sign_in {
        bail!("{DATABASE_URL_ENV} is set, but profiles need users who sign in: give --oidc-issuer");
    }
    let store = database_url.as_deref().map(open_store).transpose()?;
    let profiles = store.is_some();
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
        store,
    })?;
    let address = gateway
        .local_addr()
        .context("the listener has no address")?;
    tracing::info!(
        %address,
        engine = %format!("ws://{address}{ENGINE_LINK_PATH}"),
        app_files,
        sign_in,
        profiles,
        "gateway listening: plain HTTP and WebSocket, for the engine and a TLS proxy"
    );
    if !sign_in {
        tracing::warn!(
            "--no-sign-in: everyone who can reach this address is an admin; keep it on the LAN"
        );
    }
    if let Some(address) = cli.metrics_listen {
        let address = metrics::serve(address, Arc::clone(gateway.state()))?;
        tracing::info!(%address, "serving metrics for Prometheus at /metrics");
    }
    gateway.wait();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_url_file_needs_sign_in() {
        let alone = Cli::try_parse_from(["trunker-gateway", "--database-url-file", "url"]);
        assert!(alone.is_err());
        let with_sign_in = Cli::try_parse_from([
            "trunker-gateway",
            "--database-url-file=url",
            "--oidc-issuer=https://id.example",
            "--oidc-client-id=app",
            "--oidc-audience=https://gateway.example",
        ]);
        assert!(with_sign_in.is_ok());
    }

    #[test]
    fn the_database_url_is_read_from_its_file_without_the_newline() {
        let path = std::env::temp_dir().join(format!("trunker-gateway-url-{}", std::process::id()));
        std::fs::write(&path, "postgres://localhost/db\n").unwrap();
        let url = database_url(Some(&path));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(url.unwrap().as_deref(), Some("postgres://localhost/db"));
        let missing = database_url(Some(&path)).unwrap_err().to_string();
        assert!(missing.contains("cannot read the database URL file"));
    }

    #[test]
    fn an_empty_database_url_variable_counts_as_not_set() {
        for empty in ["", " \n"] {
            assert_eq!(database_url_from_env(Ok(empty.into())).unwrap(), None);
        }
        let url = database_url_from_env(Ok("postgres://localhost/db".into()));
        assert_eq!(url.unwrap().as_deref(), Some("postgres://localhost/db"));
    }

    #[test]
    fn a_database_that_is_down_does_not_stop_the_start_but_a_bad_url_does() {
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(open_store(&format!("postgres://gateway:hunter2@{address}/db")).is_ok());
        let error = open_store("postgres://gateway:hunter2@localhost:notaport/db").err();
        assert!(!format!("{:?}", error.unwrap()).contains("hunter2"));
        // An empty file's, and URLs without a host.
        for url in [
            "",
            "postgres://u:p@/db",
            "postgres://u:p@:5432/db",
            "postgres:///db",
        ] {
            assert!(open_store(url).is_err(), "{url:?}");
        }
    }
}
