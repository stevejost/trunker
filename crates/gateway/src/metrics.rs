//! Metrics for Prometheus (and so Grafana), in its text format, on a port
//! of their own: what is served on the gateway's port is open to whoever
//! reaches the web app. Totals only: no users and no addresses.

use std::fmt::Write as _;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::headers::SecurityHeaders;
use crate::history::Counts;
use crate::http::{self, Status, TimedStream};
use crate::lock;
use crate::server::{StartError, listen};
use crate::state::Gateway;

/// The path Prometheus asks for by default.
const METRICS_PATH: &str = "/metrics";

/// The text format's version 0.0.4.
const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Longest a peer may take over its whole request, and then to take the
/// whole answer. Peers are served one at a time.
const PEER_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause after a failed accept, so that a lasting failure does not spin.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

/// What the metrics tell.
#[derive(Debug, Clone, Copy, Default)]
pub struct Metrics {
    /// Clients, and what they were sent.
    pub counts: Counts,
    /// Connections dropped for not keeping up.
    pub too_slow: u32,
    /// Whether an engine is linked and has said hello.
    pub engine_linked: bool,
    /// Times an engine linked.
    pub engine_links: u64,
    /// Received from engines, in network bytes.
    pub received_bytes: u64,
    /// Calls in progress.
    pub open_calls: usize,
    /// When the gateway started, in seconds since the Unix epoch.
    pub started_at: u64,
}

impl Metrics {
    /// The metrics as text.
    fn text(&self) -> String {
        let mut text = String::new();
        let mut add = |name: &str, kind: &str, help: &str, value: u64| {
            // Writing to a string cannot fail.
            let _ = write!(
                text,
                "# HELP trunker_gateway_{name} {help}\n# TYPE trunker_gateway_{name} {kind}\n\
                 trunker_gateway_{name} {value}\n"
            );
        };
        let Counts {
            connections,
            audio,
            sent_bytes,
        } = self.counts;
        add(
            "connections",
            "gauge",
            "Signed-in clients.",
            connections.into(),
        );
        add(
            "audio_connections",
            "gauge",
            "Signed-in clients subscribed to audio.",
            audio.into(),
        );
        add(
            "sent_bytes_total",
            "counter",
            "Sent to clients, with the estimated overhead of the network.",
            sent_bytes,
        );
        add(
            "slow_disconnects_total",
            "counter",
            "Clients dropped because they could not keep up.",
            self.too_slow.into(),
        );
        add(
            "engine_linked",
            "gauge",
            "Whether a receiver is linked.",
            self.engine_linked.into(),
        );
        add(
            "engine_links_total",
            "counter",
            "Times a receiver linked.",
            self.engine_links,
        );
        add(
            "engine_received_bytes_total",
            "counter",
            "Received from receivers, with the estimated overhead of the network.",
            self.received_bytes,
        );
        add(
            "open_calls",
            "gauge",
            "Calls in progress.",
            self.open_calls as u64,
        );
        add(
            "start_time_seconds",
            "gauge",
            "When the gateway started, in seconds since the Unix epoch.",
            self.started_at,
        );
        text
    }
}

/// Serve the metrics of the gateway `state` at `address`, a loopback or LAN
/// one, for as long as the process runs. Returns where it listens.
pub fn serve(address: SocketAddr, state: Arc<Mutex<Gateway>>) -> Result<SocketAddr, StartError> {
    let error = |source| StartError::Listen { address, source };
    let listener = listen(address)?;
    let bound = listener.local_addr().map_err(error)?;
    thread::Builder::new()
        .name("gateway-metrics".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        if let Err(error) = answer(&stream, &state) {
                            tracing::debug!(%error, "a metrics request failed");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "accept failed for a metrics request");
                        thread::sleep(ACCEPT_ERROR_BACKOFF);
                    }
                }
            }
        })
        .map_err(error)?;
    Ok(bound)
}

fn answer(stream: &TcpStream, state: &Mutex<Gateway>) -> io::Result<()> {
    let read = http::read_request(&mut TimedStream::new(stream, Instant::now() + PEER_TIMEOUT));
    let mut answer = TimedStream::new(stream, Instant::now() + PEER_TIMEOUT);
    let headers = SecurityHeaders::new(&[]);
    let request = match read {
        Ok(request) => request,
        Err(error) => {
            return match error.status() {
                Some(status) => http::write_status(&mut answer, &headers, status),
                None => Ok(()),
            };
        }
    };
    if request.method != "GET" || request.path != METRICS_PATH {
        return http::write_status(&mut answer, &headers, Status::NotFound);
    }
    let text = lock(state).metrics().text();
    http::write_text(&mut answer, &headers, CONTENT_TYPE, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_metric_has_its_help_type_and_value() {
        let metrics = Metrics {
            counts: Counts {
                connections: 3,
                audio: 2,
                sent_bytes: 5_000_000_000,
            },
            engine_linked: true,
            ..Metrics::default()
        };
        let text = metrics.text();
        assert!(text.starts_with(
            "# HELP trunker_gateway_connections Signed-in clients.\n\
             # TYPE trunker_gateway_connections gauge\ntrunker_gateway_connections 3\n"
        ));
        for line in [
            "trunker_gateway_audio_connections 2",
            "trunker_gateway_sent_bytes_total 5000000000",
            "trunker_gateway_engine_linked 1",
        ] {
            assert!(text.lines().any(|found| found == line), "{line}");
        }
        assert_eq!(text.lines().count() % 3, 0);
    }
}
