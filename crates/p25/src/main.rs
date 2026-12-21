use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use trunker::decode::ControlChannelConfig;
use trunker::decode::TrunkedDecoderConfig;
use trunker::decode::control_channel;
use trunker::decode::find::{self, FindConfig, FindReport};
use trunker::decode::heartbeat;
use trunker::decode::trunked;
use trunker::dsp::cqpsk_rx_filter::{self, CqpskRxFilter};
use trunker::investigate::bundle::{self as investigate_bundle, RunSettings};
use trunker::investigate::{self, InvestigateConfig, Investigation};
use trunker::output::call_writer::AudioFormat;
use trunker::output::json;
use trunker::p25::nid::NidIntegrityPolicy;
use trunker::p25::types::Frequency;
use trunker::pipeline;
use trunker::sdr::cf32_reader::Cf32Reader;
use trunker::sdr::error::SdrError;
use trunker::sdr::iq_recorder::IqRecorder;
use trunker::sdr::iq_sidecar::{self, BuildInfo};
use trunker::sdr::passband::{self, Passband};
use trunker::sdr::sample_source::SampleSource;
use trunker::sdr::sdrplay_config::{self, DeviceRoute, SdrplayArgs, SdrplayOptions};
use trunker::sdr::sdrplay_source::{self, SdrplaySource};
use trunker::sdr::soapy_source::{self, SoapySource};
use trunker::sdr::u8_reader::U8Reader;
use trunker::sdr::wav_reader::{self, WavIqReader};
use trunker::signal::{SignalControl, SignalSetup};
use trunker_wire::engine_link::EngineCredential;

mod feed;
mod gateway_link;
mod hub;
mod listen;
mod mixer;
mod serve;
mod talkgroups;
mod web;

/// Lock a mutex, recovering the data if another thread panicked holding it.
///
/// The shared state here (mixer, client registry) holds no invariant a
/// panic mid-update could break badly enough to matter.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Parse `--prefill`: a frame count from 1 to [`mixer::MAX_QUEUE_FRAMES`].
///
/// The jitter buffer trims an over-full queue down to the prefill depth, so
/// a prefill at or above the maximum depth would leave the queue unbounded.
fn parse_prefill(text: &str) -> Result<usize, String> {
    let max = mixer::MAX_QUEUE_FRAMES;
    match text.parse::<usize>() {
        Ok(frames) if (1..=max).contains(&frames) => Ok(frames),
        _ => Err(format!(
            "prefill must be a whole number of frames from 1 to {max} (20 ms each)"
        )),
    }
}

/// P25 trunked radio decoder — RF in, JSON out.
#[derive(Parser)]
#[command(name = "p25", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Modulation type for CLI argument parsing.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliModulation {
    /// C4FM (continuous 4-level FM) -- standard P25 modulation.
    C4fm,
    /// CQPSK (compatible quadrature phase shift keying) -- P25 simulcast.
    Cqpsk,
}

impl From<CliModulation> for pipeline::Modulation {
    fn from(m: CliModulation) -> Self {
        match m {
            CliModulation::C4fm => Self::C4fm,
            CliModulation::Cqpsk => Self::Cqpsk,
        }
    }
}

/// NID integrity policy for CLI argument parsing.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliNidIntegrity {
    /// Reject data units when the NID fails integrity checks.
    Strict,
    /// Accept data units with failed NID integrity (for debugging).
    Permissive,
}

impl From<CliNidIntegrity> for NidIntegrityPolicy {
    fn from(p: CliNidIntegrity) -> Self {
        match p {
            CliNidIntegrity::Strict => Self::Strict,
            CliNidIntegrity::Permissive => Self::Permissive,
        }
    }
}

/// CQPSK receive filter for CLI argument parsing (#155, hidden: for the
/// live A/B of the old RRC against the spec filter only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliCqpskRxFilter {
    /// Flat over the TIA-102.BAAA-B transmitted spectrum (the default).
    Spec,
    /// The root raised cosine used before #155.
    Rrc,
}

impl From<CliCqpskRxFilter> for CqpskRxFilter {
    fn from(filter: CliCqpskRxFilter) -> Self {
        match filter {
            CliCqpskRxFilter::Spec => Self::Spec,
            CliCqpskRxFilter::Rrc => Self::Rrc,
        }
    }
}

/// Use `filter` for every CQPSK demodulator of this run, and log it when
/// it is not the default.
fn apply_cqpsk_rx_filter(filter: CliCqpskRxFilter) -> Result<()> {
    let filter = CqpskRxFilter::from(filter);
    if filter != CqpskRxFilter::default() {
        tracing::warn!(
            ?filter,
            "CQPSK receive filter overridden (A/B testing only)"
        );
    }
    cqpsk_rx_filter::set_process_rx_filter(filter)?;
    Ok(())
}

/// Audio file format for CLI argument parsing.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliAudioFormat {
    /// WAV: 8 kHz, 16-bit signed PCM, mono.
    Wav,
    /// Opus: 8 kHz, mono, VOIP mode, 16 kbps, OGG container.
    Opus,
}

impl From<CliAudioFormat> for AudioFormat {
    fn from(f: CliAudioFormat) -> Self {
        match f {
            CliAudioFormat::Wav => Self::Wav,
            CliAudioFormat::Opus => Self::Opus,
        }
    }
}

/// Input source selection: file or live SDR device (mutually exclusive).
#[derive(Args)]
#[group(required = true, multiple = false)]
struct InputSource {
    /// Path to an IQ sample file.
    #[arg(short, long)]
    input: Option<String>,

    /// SoapySDR device argument string (e.g. "driver=rtlsdr"), or
    /// "sdrplay" / "driver=sdrplay,serial=X" for the native SDRplay source
    /// (builds with the `sdrplay` feature).
    #[arg(short, long)]
    device: Option<String>,
}

/// IQ file sample format.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliFormat {
    /// Interleaved 32-bit float I/Q pairs (8 bytes per sample).
    Cf32,
    /// Unsigned 8-bit I/Q pairs (2 bytes per sample, RTL-SDR native).
    U8,
}

/// Gain control for live SDR mode (mutually exclusive).
#[derive(Args)]
#[group(required = false, multiple = false)]
struct GainControl {
    /// Manual gain in dB for live SDR mode.
    #[arg(long)]
    gain: Option<f64>,

    /// Enable automatic gain control for live SDR mode.
    #[arg(long)]
    auto_gain: bool,
}

/// Device-specific settings applied via SoapySDR write_setting().
///
/// These correspond to the "Other Settings" shown by `SoapySDRUtil --probe`.
/// Each setting is a key=value pair. Can be specified multiple times.
///
/// Example: `--setting rfgain_sel=24 --setting hdr_ctrl=false`
#[derive(Args, Clone)]
struct DeviceSettings {
    /// Device-specific setting as key=value (repeatable).
    #[arg(long = "setting", value_name = "KEY=VALUE")]
    settings: Vec<String>,
}

/// Available subcommands.
#[derive(Subcommand)]
enum Command {
    /// Decode a P25 control channel from IQ samples.
    Cc {
        #[command(flatten)]
        source: InputSource,

        #[command(flatten)]
        gain_control: GainControl,

        #[command(flatten)]
        device_settings: DeviceSettings,

        #[command(flatten)]
        sdrplay: SdrplayArgs,

        /// Antenna port name (e.g. "Antenna A"). See `p25 devices` output.
        #[arg(long)]
        antenna: Option<String>,

        /// Raw IQ file format: cf32 or u8 (RTL-SDR native / .cu8).
        /// Without it, a WAV file (16-bit stereo IQ, e.g. from SDRconnect)
        /// is detected by its header and anything else is read as cf32.
        #[arg(long)]
        format: Option<CliFormat>,

        /// Sample rate in Hz [default: 2400000]. WAV input takes it from
        /// the file header.
        #[arg(short, long)]
        sample_rate: Option<u32>,

        /// Signal frequency in Hz (required for live SDR mode).
        #[arg(short, long, default_value_t = 0)]
        frequency: u64,

        /// Center frequency of the IQ capture in Hz; for live SDR, the
        /// frequency to tune. When provided with --frequency, an NCO
        /// shifts the signal to baseband. For file input it defaults to
        /// the file's --record-iq sidecar (PATH.json), else a
        /// `_<digits>HZ` suffix of the file name, if there is one.
        #[arg(long)]
        center_freq: Option<u64>,

        /// Modulation type: c4fm (default) or cqpsk (simulcast).
        #[arg(short, long, default_value = "c4fm")]
        modulation: CliModulation,

        /// NID integrity policy: strict (default) rejects data units whose
        /// NID does not decode; permissive continues with a warning.
        #[arg(long, default_value = "strict")]
        nid_integrity: CliNidIntegrity,

        /// Decode IMBE voice frames into audio (CPU-intensive).
        #[arg(long)]
        decode_audio: bool,

        /// Write decoded audio to a WAV file (implies --decode-audio).
        #[arg(long)]
        audio_file: Option<String>,

        /// SDR read buffer depth in milliseconds (live SDR mode only).
        ///
        /// Larger values absorb more processing jitter but add latency.
        #[arg(long, default_value_t = 500)]
        buffer_ms: u32,

        /// Record the radio's IQ, exactly as the decoder receives it, to
        /// a 16-bit stereo WAV file at PATH (RF64 past 4 GiB), with its
        /// settings and drop counts in PATH.json. Live --device input
        /// only; an existing PATH or PATH.json is never overwritten.
        /// `--input PATH` decodes the recording later with the same
        /// --frequency and --modulation; the centre comes from PATH.json.
        #[arg(long, value_name = "PATH")]
        record_iq: Option<String>,

        /// Heartbeat interval in seconds. Emits a periodic JSON heartbeat
        /// line to stdout with decoder health metrics.
        /// Defaults to 10 for live SDR, 0 (disabled) for file input.
        #[arg(long)]
        heartbeat_interval: Option<u64>,

        /// Disable heartbeat JSON output.
        #[arg(long)]
        no_heartbeat: bool,

        /// Report demodulator quality (#135): print a `channel_quality`
        /// JSON line for the control channel at the end (EVM, SNR
        /// estimate, power). Without it the output is unchanged.
        #[arg(long)]
        quality: bool,

        /// CQPSK receive filter: spec (default) or rrc, the filter used
        /// before #155. Hidden: for live A/B comparison only. rrc reverts
        /// the receive filter alone; later receiver fixes stay active.
        /// --quality's snr_est_db reads about 0.3 dB high under rrc (the
        /// SNR estimate assumes the spec filter).
        #[arg(long, value_enum, default_value = "spec", hide = true)]
        cqpsk_rx_filter: CliCqpskRxFilter,
    },

    /// Decode a wideband P25 trunked system (control + voice channels).
    #[command(
        group(ArgGroup::new("server").args(["serve", "web", "gateway"]).multiple(true)),
        group(ArgGroup::new("investigator").args(["web", "gateway"]).multiple(true))
    )]
    Trunk {
        #[command(flatten)]
        source: InputSource,

        #[command(flatten)]
        gain_control: GainControl,

        #[command(flatten)]
        device_settings: DeviceSettings,

        #[command(flatten)]
        sdrplay: SdrplayArgs,

        /// Antenna port name (e.g. "Antenna A"). See `p25 devices` output.
        #[arg(long)]
        antenna: Option<String>,

        /// Raw IQ file format: cf32 or u8 (RTL-SDR native / .cu8).
        /// Without it, a WAV file (16-bit stereo IQ, e.g. from SDRconnect)
        /// is detected by its header and anything else is read as cf32.
        #[arg(long)]
        format: Option<CliFormat>,

        /// Sample rate in Hz [default: 2400000]. WAV input takes it from
        /// the file header.
        #[arg(short, long)]
        sample_rate: Option<u32>,

        /// Control channel frequency in Hz; repeat it for a site that
        /// moves its control channel (e.g. --frequency 853450000
        /// --frequency 852350000). The candidates are probed in order and
        /// the decoder follows the control channel between them and the
        /// alternates the site announces. All must lie inside the capture.
        /// Defaults to --center-freq.
        #[arg(long)]
        frequency: Vec<u64>,

        /// Center frequency of the capture in Hz; for live SDR, the
        /// frequency to tune. For file input it defaults to the file's
        /// --record-iq sidecar (PATH.json), else a `_<digits>HZ` suffix
        /// of the file name, such as SDRconnect's `..._852453125HZ.wav`.
        #[arg(short = 'f', long)]
        center_freq: Option<u64>,

        /// Modulation type: c4fm or cqpsk (default cqpsk for trunking).
        #[arg(short, long, default_value = "cqpsk")]
        modulation: CliModulation,

        /// Seconds before tearing down an idle voice channel.
        #[arg(long, default_value_t = 3.0)]
        call_timeout: f64,

        /// NID integrity policy: strict (default) rejects data units whose
        /// NID does not decode; permissive continues with a warning.
        #[arg(long, default_value = "strict")]
        nid_integrity: CliNidIntegrity,

        /// Decode IMBE voice frames into audio (CPU-intensive).
        #[arg(long)]
        decode_audio: bool,

        /// Output directory for per-call audio recordings.
        ///
        /// When set, each voice call is recorded to a separate file,
        /// `{output_dir}/{talkgroup}_{call_id}.{ext}`, with the same
        /// boundaries as the calls --serve streams. Files from earlier
        /// runs are never overwritten. Implies --decode-audio.
        #[arg(long)]
        output_dir: Option<String>,

        /// Audio file format for call recordings: wav (default) or opus.
        ///
        /// Opus produces significantly smaller files at 16 kbps with
        /// negligible quality loss for voice (VOIP mode, 8 kHz mono).
        #[arg(long, default_value = "wav")]
        audio_format: CliAudioFormat,

        /// SDR read buffer depth in milliseconds (live SDR mode only).
        ///
        /// Larger values absorb more processing jitter but add latency.
        #[arg(long, default_value_t = 500)]
        buffer_ms: u32,

        /// Record the radio's IQ, exactly as the decoder receives it, to
        /// a 16-bit stereo WAV file at PATH (RF64 past 4 GiB), with its
        /// settings and drop counts in PATH.json. Live --device input
        /// only; an existing PATH or PATH.json is never overwritten.
        /// `--input PATH` decodes the recording later with the same
        /// --frequency and --modulation; the centre comes from PATH.json.
        #[arg(long, value_name = "PATH")]
        record_iq: Option<String>,

        /// Maximum simultaneous voice channel pipelines (0 = unlimited).
        ///
        /// Each voice channel runs on its own thread at a fixed CPU cost
        /// (about a quarter of a core at 6 MS/s), whether or not anyone
        /// is talking. Calls granted beyond the cap are not decoded: they
        /// are counted in the stats line and shutdown summary, warned
        /// about, and reported as `voice_dropped` lines with
        /// --json-output. The default, 0, decodes every call; set a cap
        /// only on a machine that cannot keep up.
        #[arg(long, default_value_t = 0)]
        max_voices: usize,

        /// Emit full JSON lines for every decoded event (TSBK, voice frame,
        /// link control, etc.) instead of periodic stats summaries.
        ///
        /// Default behavior prints a compact stats line every 10 seconds.
        /// Use --json-output to get per-event JSON for piping to downstream
        /// consumers like `p25 monitor`.
        #[arg(long)]
        json_output: bool,

        /// Heartbeat interval in seconds. Emits a periodic JSON heartbeat
        /// line to stdout with decoder health metrics.
        /// Defaults to 10 for live SDR, 0 (disabled) for file input.
        #[arg(long)]
        heartbeat_interval: Option<u64>,

        /// Disable heartbeat JSON output.
        #[arg(long)]
        no_heartbeat: bool,

        /// Pace file input at real time (sample rate) instead of reading
        /// as fast as possible. Implied by --serve with --input. Live SDR
        /// input is already real time.
        #[arg(long, conflicts_with_all = ["device", "no_realtime"])]
        realtime: bool,

        /// With --serve, --web or --gateway and --input, read the file as fast as
        /// possible instead of at real time. For tests and benchmarks
        /// only: live listeners cannot keep up and are disconnected.
        #[arg(long, requires = "server", conflicts_with = "device")]
        no_realtime: bool,

        /// Serve call events and per-call Opus audio to TCP clients on
        /// HOST:PORT (e.g. 127.0.0.1:7355). Implies --decode-audio, and
        /// --realtime for file input unless --no-realtime is given.
        #[arg(long, value_name = "ADDR")]
        serve: Option<String>,

        /// Serve the scanner web page and its live feed over plain HTTP on
        /// HOST:PORT (e.g. 0.0.0.0:8080), for a browser on the LAN. No
        /// authentication: never expose it to the internet. Implies
        /// --decode-audio, and --realtime for file input unless
        /// --no-realtime is given.
        #[arg(long, value_name = "ADDR")]
        web: Option<String>,

        /// Link to a trunker gateway at URL (ws://HOST:PORT/engine), which
        /// relays calls to web clients: the engine connects out, and
        /// reconnects whenever the link drops. The engine credential comes
        /// from --engine-credential-file or the TRUNKER_ENGINE_CREDENTIAL
        /// environment variable, never the command line. Plain WebSocket,
        /// so the gateway must be at a LAN address. Implies
        /// --decode-audio, and --realtime for file input unless
        /// --no-realtime is given.
        #[arg(long, value_name = "URL")]
        gateway: Option<String>,

        /// File holding the engine credential for --gateway; without it,
        /// the TRUNKER_ENGINE_CREDENTIAL environment variable.
        #[arg(long, value_name = "FILE", requires = "gateway")]
        engine_credential_file: Option<PathBuf>,

        /// Talkgroup names for the web page and wire clients: a
        /// RadioReference talkgroup CSV export (columns Decimal, Alpha
        /// Tag, Description, Tag, Category, Mode). Needs --serve, --web or
        /// --gateway.
        #[arg(long, value_name = "FILE", requires = "server")]
        talkgroups: Option<String>,

        /// Seconds of recent signal kept so the web page can save a
        /// conversation for investigation; 0 turns the buffer off and the
        /// page disables the feature. Saves go to
        /// $XDG_DATA_HOME/trunker/investigations (Windows:
        /// %LOCALAPPDATA%\trunker\investigations). Needs --web or
        /// --gateway.
        #[arg(
            long,
            value_name = "SECONDS",
            requires = "investigator",
            default_value_t = investigate::DEFAULT_WINDOW_SECONDS,
            value_parser = clap::value_parser!(u32).range(0..=i64::from(MAX_INVESTIGATE_SECONDS)),
        )]
        investigate_buffer: u32,

        /// System name used in served events and subscriptions.
        #[arg(long, default_value = "p25", requires = "server")]
        system: String,

        /// Offer the signal feed (spectrum, per-channel table, inspected
        /// channel, receiver log) to wire clients that subscribe. Hidden:
        /// an admin diagnostic, documented in docs/TUNING.md only.
        #[arg(long, requires = "server", hide = true)]
        signal_debug: bool,

        /// Report voice quality (#135): what the listener hears (frames
        /// clean, corrected, repeated, muted or lost) and why (EVM, SNR
        /// estimate, power, idle power). With --json-output, a
        /// `call_quality` line as each call ends and a `channel_quality`
        /// line per channel at the end; otherwise a `quality:` part on
        /// each stats line and a per-channel table on stderr at the end.
        /// Without it the output is unchanged.
        #[arg(long)]
        quality: bool,

        /// CQPSK receive filter: spec (default) or rrc, the filter used
        /// before #155. Hidden: for live A/B comparison only. rrc reverts
        /// the receive filter alone; later receiver fixes stay active.
        /// --quality's snr_est_db reads about 0.3 dB high under rrc (the
        /// SNR estimate assumes the spec filter).
        #[arg(long, value_enum, default_value = "spec", hide = true)]
        cqpsk_rx_filter: CliCqpskRxFilter,
    },

    /// Find the P25 control channels in a capture or a live band.
    ///
    /// Screens the band for channels above the noise floor, listens to
    /// each with CQPSK and C4FM receivers, and reports every channel
    /// that carries a continuous stream of valid TSBKs: its frequency,
    /// NAC, WACN, system, RFSS, site and the receiver that decoded it
    /// best, with the control channels the site announces and a
    /// `p25 trunk` command line. It stops once every channel it screened
    /// has been checked, usually within ten seconds.
    Find {
        #[command(flatten)]
        source: InputSource,

        #[command(flatten)]
        gain_control: GainControl,

        #[command(flatten)]
        device_settings: DeviceSettings,

        #[command(flatten)]
        sdrplay: SdrplayArgs,

        /// Antenna port name (e.g. "Antenna A"). See `p25 devices` output.
        #[arg(long)]
        antenna: Option<String>,

        /// Raw IQ file format: cf32 or u8 (RTL-SDR native / .cu8).
        /// Without it, a WAV file (16-bit stereo IQ, e.g. from SDRconnect)
        /// is detected by its header and anything else is read as cf32.
        #[arg(long)]
        format: Option<CliFormat>,

        /// Sample rate in Hz [default: 2400000]. WAV input takes it from
        /// the file header.
        #[arg(short, long)]
        sample_rate: Option<u32>,

        /// Center frequency of the capture in Hz; for live SDR, the
        /// frequency to tune. For file input it defaults to a
        /// `_<digits>HZ` suffix of the file name.
        #[arg(short = 'f', long)]
        center_freq: Option<u64>,

        /// Print one JSON line per control channel found instead of a
        /// table.
        #[arg(long)]
        json_output: bool,

        /// SDR read buffer depth in milliseconds (live SDR mode only).
        #[arg(long, default_value_t = 500)]
        buffer_ms: u32,
    },

    /// Diagnostic tools for inspecting IQ files and debugging the DSP pipeline.
    Debug {
        #[command(subcommand)]
        action: trunker::debug::DebugAction,
    },

    /// List available SDR devices (native SDRplay, then SoapySDR).
    Devices,

    /// Monitor P25 control channel activity from JSON lines on stdin.
    Monitor {
        /// Grant expiry timeout in seconds.
        #[arg(long, default_value_t = 3)]
        grant_timeout: u64,
    },

    /// Play live calls from a `p25 trunk --serve` server.
    ///
    /// Writes 8 kHz stereo s16le PCM to stdout and every server event as a
    /// JSON line to stderr. Each call is mixed locally at its own pan:
    ///
    ///   p25 listen 127.0.0.1:7355 --talkgroup 1234:L | aplay -f S16_LE -r 8000 -c 2
    Listen {
        /// Server address, such as 127.0.0.1:7355.
        address: String,

        /// Talkgroup to play as TG or TG:PAN, where PAN is L, C, R, or a
        /// number from -1 (left) to 1 (right). Repeatable. Without any,
        /// every call plays centred.
        #[arg(long = "talkgroup", value_name = "TG[:PAN]")]
        talkgroups: Vec<listen::TalkgroupPan>,

        /// System name the talkgroups belong to (as named by the server).
        #[arg(long, default_value = "p25")]
        system: String,

        /// Frames (20 ms each) to buffer before a call starts playing.
        /// 6 suits live SDR; 4 is enough for file input on a LAN.
        #[arg(long, default_value_t = mixer::DEFAULT_PREFILL_FRAMES, value_parser = parse_prefill)]
        prefill: usize,
    },
}

fn main() -> Result<()> {
    let result = run();
    if result.is_err() {
        // A fatal error must reach the user even when stderr was suppressed
        // for a TUI (#149); returning it prints it to the restored stderr.
        restore_stderr();
    }
    result
}

/// Parse the command line and run the command.
fn run() -> Result<()> {
    // When stdout is piped (e.g., `p25 cc ... | p25 monitor`) and stderr is
    // the terminal, suppress all stderr output. SoapySDR and hardware
    // drivers print directly to stderr and cannot be individually silenced,
    // corrupting downstream TUI displays. A redirected stderr (a file, the
    // journal) is kept: `p25 cc ... 2>decode.log | p25 monitor`. A fatal
    // error is still shown: `main` restores stderr to print it. So is a
    // panic: a hook prints it to the terminal (#212).
    // Skip suppression if RUST_LOG is set so debug output is visible.
    // `p25 listen` is exempt: its stdout is always piped audio and its
    // stderr carries the event stream. So is `p25 debug`: it reads files
    // only, and its output is nearly always redirected, so suppressing
    // stderr would hide its errors. So is `p25 trunk` with `--serve` or
    // `--web`: it runs as a server, whose clients are not a TUI on this
    // terminal, and its listening address, warnings and errors must show.
    // So is `p25 trunk` without `--json-output`: its stats lines and
    // `--quality` table are on stderr. On a live SDR its stdout still
    // carries heartbeat lines, so piping that into a TUI mixes the stats
    // lines and driver noise into the terminal; that niche use is accepted.
    let cli = Cli::parse();
    let rust_log_set = std::env::var_os("RUST_LOG").is_some();
    let keeps_stderr = match &cli.command {
        Command::Trunk {
            serve,
            web,
            gateway,
            json_output,
            ..
        } => serve.is_some() || web.is_some() || gateway.is_some() || !json_output,
        // `p25 find` logs its screen, its cap and what it skipped there.
        Command::Listen { .. } | Command::Debug { .. } | Command::Find { .. } => true,
        _ => false,
    };
    // `p25 find` runs two control channel pipelines per candidate, and
    // their sync-timeout resets would bury its own lines at info. Study
    // logs (#176) are for research: only `RUST_LOG` turns them on.
    let default_filter = match &cli.command {
        Command::Find { .. } => "info,trunker::pipeline=warn,trunker::study=off",
        _ => "info,trunker::study=off",
    };
    if !std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
        && !rust_log_set
        && !keeps_stderr
    {
        suppress_stderr();
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter)),
        )
        .with_writer(std::io::stderr)
        .init();

    match cli.command {
        Command::Cc {
            source,
            gain_control,
            device_settings,
            sdrplay,
            antenna,
            format,
            sample_rate,
            frequency,
            center_freq,
            modulation,
            nid_integrity,
            decode_audio,
            audio_file,
            buffer_ms,
            record_iq,
            heartbeat_interval,
            no_heartbeat,
            quality,
            cqpsk_rx_filter,
        } => {
            apply_cqpsk_rx_filter(cqpsk_rx_filter)?;
            check_record_iq(record_iq.as_deref(), source.input.is_some())?;
            let running = setup_signal_handler()?;
            let settings = parse_settings(&device_settings.settings)?;
            let live = LiveDeviceArgs {
                gain_control: &gain_control,
                antenna: antenna.as_deref(),
                settings: &settings,
                sdrplay: &sdrplay,
                buffer_ms,
            };
            let capture = resolve_capture(center_freq, source.input.as_deref())?;
            // No centre frequency means the signal is at the centre.
            let center_freq = capture.center_freq.unwrap_or(0);
            // A file's centre is what it was tuned to; a live radio is
            // tuned here.
            let tune_frequency = if source.input.is_some() {
                center_freq
            } else {
                live_tune_frequency(frequency, center_freq)
            };
            let (mut sample_source, sample_rate) = open_sample_source(
                source,
                format,
                &live,
                sample_rate,
                tune_frequency,
                frequency,
                running.clone(),
            )?;
            apply_recorded_passband(&mut sample_source, capture.passband);
            let recording = start_recording(record_iq.as_deref(), &mut sample_source)?;

            // --audio-file implies --decode-audio.
            let decode_audio = decode_audio || audio_file.is_some();

            // Compute NCO offset when both --frequency and --center-freq are set.
            let offset_hz = if frequency != 0 && center_freq != 0 {
                frequency as f64 - center_freq as f64
            } else {
                0.0
            };

            let is_sdr = sample_source.is_live();
            let heartbeat_seconds =
                heartbeat::resolve_heartbeat_interval(heartbeat_interval, no_heartbeat, is_sdr);

            let pipeline_modulation: pipeline::Modulation = modulation.into();
            let nid_policy: NidIntegrityPolicy = nid_integrity.into();
            tracing::info!(
                sample_rate,
                frequency,
                center_freq,
                modulation = ?modulation,
                nid_integrity = ?nid_policy,
                heartbeat_seconds,
                "starting control channel decoder"
            );
            let channel_hz = if frequency != 0 {
                frequency
            } else {
                center_freq
            };
            let cc_config = ControlChannelConfig {
                sample_rate,
                offset_hz,
                modulation: pipeline_modulation,
                nid_integrity: nid_policy,
                decode_audio,
                audio_file,
                heartbeat_seconds,
                quality,
                channel_frequency: Frequency::from_hz(channel_hz),
            };
            let result =
                control_channel::decode_control_channel(&mut sample_source, &cc_config, &running);
            finish_recording(recording, &mut sample_source);
            result?;
            check_device_error(&sample_source);
        }
        Command::Trunk {
            source,
            gain_control,
            device_settings,
            sdrplay,
            antenna,
            format,
            sample_rate,
            frequency,
            center_freq,
            modulation,
            call_timeout,
            nid_integrity,
            decode_audio,
            output_dir,
            audio_format,
            buffer_ms,
            record_iq,
            max_voices,
            json_output,
            heartbeat_interval,
            no_heartbeat,
            realtime,
            no_realtime,
            serve,
            web,
            gateway,
            engine_credential_file,
            talkgroups,
            investigate_buffer,
            system,
            signal_debug,
            quality,
            cqpsk_rx_filter,
        } => {
            apply_cqpsk_rx_filter(cqpsk_rx_filter)?;
            check_record_iq(record_iq.as_deref(), source.input.is_some())?;
            let running = setup_signal_handler()?;
            let settings = parse_settings(&device_settings.settings)?;
            let live = LiveDeviceArgs {
                gain_control: &gain_control,
                antenna: antenna.as_deref(),
                settings: &settings,
                sdrplay: &sdrplay,
                buffer_ms,
            };
            let capture = resolve_capture(center_freq, source.input.as_deref())?;
            let center_freq = capture.center_freq.ok_or_else(|| {
                anyhow::anyhow!(
                    "--center-freq is required: give it in Hz, or keep the IQ file's \
                     --record-iq sidecar (PATH.json) next to it, or name the file with a \
                     _<digits>HZ suffix (e.g. capture_852453125HZ.wav)"
                )
            })?;
            let (mut sample_source, sample_rate) = open_sample_source(
                source,
                format,
                &live,
                sample_rate,
                center_freq,
                frequency.first().copied().unwrap_or(center_freq),
                running.clone(),
            )?;
            apply_recorded_passband(&mut sample_source, capture.passband);

            // --output-dir, --serve, --web and --gateway imply --decode-audio.
            let serving = serve.is_some() || web.is_some() || gateway.is_some();
            let decode_audio = decode_audio || output_dir.is_some() || serving;
            let is_sdr = sample_source.is_live();
            let paced = pace_file_input(realtime, no_realtime, serving, is_sdr);
            if paced && !realtime {
                tracing::info!("serving file input at real time; --no-realtime reads it unpaced");
            }
            let realtime = paced;
            // Load the table and bind before decoding so mistakes fail fast.
            let talkgroup_table = talkgroups
                .map(|path| talkgroups::TalkgroupTable::load(Path::new(&path)))
                .transpose()?
                .unwrap_or_default();
            let gateway_credential = gateway
                .as_ref()
                .map(|_| EngineCredential::load(engine_credential_file.as_deref()))
                .transpose()?;
            let investigation = if web.is_some() || gateway.is_some() {
                start_investigation(RunSettings {
                    sample_rate,
                    center_frequency_hz: center_freq,
                    modulation: modulation.into(),
                    nid_integrity: nid_integrity.into(),
                    cqpsk_rx_filter: cqpsk_rx_filter::process_rx_filter(),
                    call_timeout_s: call_timeout,
                    window_s: investigate_buffer,
                    binary_version: env!("CARGO_PKG_VERSION").into(),
                    git_sha: option_env!("TRUNKER_GIT_SHA").map(Into::into),
                })
            } else {
                None
            };
            let investigate = investigation.as_ref().map(Investigation::handle);
            let signal = signal_debug
                .then(|| {
                    signal_control(
                        &system,
                        &sample_source,
                        sample_rate,
                        center_freq,
                        modulation.into(),
                    )
                })
                .transpose()?;
            // --web serves the wire protocol at /wire, and --gateway
            // relays it, so both need the wire feed even without --serve.
            let feed_settings = || serve::FeedSettings {
                system: system.clone(),
                signal: signal.clone(),
                investigate: investigate.clone(),
                talkgroups: talkgroup_table.clone(),
            };
            let wire = match &serve {
                Some(address) => Some(serve::start(address, feed_settings())?),
                None => (web.is_some() || gateway.is_some())
                    .then(|| serve::feed(feed_settings()))
                    .transpose()?,
            };
            if let (Some(url), Some(credential), Some(wire)) = (&gateway, gateway_credential, &wire)
            {
                gateway_link::start(url, credential, wire.endpoint())?;
            }
            let web = web
                .map(|address| {
                    let wire = wire.as_ref().expect("--web always starts the wire feed");
                    web::start(
                        &address,
                        system,
                        &talkgroup_table,
                        investigate.clone(),
                        wire.endpoint(),
                    )
                })
                .transpose()?;
            let mut servers = feed::Servers { wire, web };

            let heartbeat_seconds =
                heartbeat::resolve_heartbeat_interval(heartbeat_interval, no_heartbeat, is_sdr);

            let pipeline_modulation: pipeline::Modulation = modulation.into();
            let nid_policy: NidIntegrityPolicy = nid_integrity.into();
            tracing::info!(
                sample_rate,
                center_freq,
                control_channels = ?frequency,
                modulation = ?modulation,
                nid_integrity = ?nid_policy,
                call_timeout,
                ?output_dir,
                heartbeat_seconds,
                realtime,
                "starting wideband trunked decoder"
            );
            // max_voices=0 means unlimited; otherwise cap at the given value.
            let max_voices = if max_voices == 0 {
                None
            } else {
                Some(max_voices)
            };
            let trunk_config = TrunkedDecoderConfig {
                sample_rate,
                center_frequency: center_freq,
                // With no --frequency the control channel is the center.
                cc_offset_hz: 0.0,
                modulation: pipeline_modulation,
                nid_integrity: nid_policy,
                call_timeout,
                decode_audio,
                output_dir: output_dir.map(|d| Path::new(&d).to_path_buf()),
                audio_format: audio_format.into(),
                max_voices,
                json_output,
                heartbeat_seconds,
                control_channels: frequency,
                realtime,
                investigate,
                signal,
            };
            // Started last, so that nothing above can fail with it open.
            let recording = start_recording(record_iq.as_deref(), &mut sample_source)?;
            let event_sink = (!servers.is_empty())
                .then_some(&mut servers as &mut dyn trunker::decode::EventSink);
            // The writer, and its stdout lock, is dropped when the decode returns.
            let result = trunked::decode_trunked_to(
                &mut sample_source,
                &trunk_config,
                quality,
                &running,
                event_sink,
                &mut std::io::LineWriter::new(std::io::stdout().lock()),
            );
            // Saves in progress end with the decode, before the page goes.
            if let Some(investigation) = investigation {
                investigation.finish();
            }
            servers.shutdown();
            finish_recording(recording, &mut sample_source);
            result?;
            check_device_error(&sample_source);
        }
        Command::Find {
            source,
            gain_control,
            device_settings,
            sdrplay,
            antenna,
            format,
            sample_rate,
            center_freq,
            json_output,
            buffer_ms,
        } => {
            let running = setup_signal_handler()?;
            let settings = parse_settings(&device_settings.settings)?;
            let live = LiveDeviceArgs {
                gain_control: &gain_control,
                antenna: antenna.as_deref(),
                settings: &settings,
                sdrplay: &sdrplay,
                buffer_ms,
            };
            let capture = resolve_capture(center_freq, source.input.as_deref())?;
            let center_freq = capture.center_freq.ok_or_else(|| {
                anyhow::anyhow!(
                    "--center-freq is required: give it in Hz, or keep the IQ file's \
                     --record-iq sidecar (PATH.json) next to it, or name the file with a \
                     _<digits>HZ suffix (e.g. capture_852453125HZ.wav)"
                )
            })?;
            let input_arguments = trunk_input_arguments(&source, format, sample_rate, &live);
            // No control channel is known yet, so none to warn about on
            // the DC spike: 0 Hz never is.
            let (mut sample_source, sample_rate) = open_sample_source(
                source,
                format,
                &live,
                sample_rate,
                center_freq,
                0,
                running.clone(),
            )?;
            apply_recorded_passband(&mut sample_source, capture.passband);
            let center = Frequency::from_hz(center_freq);
            let config = FindConfig {
                sample_rate,
                center_frequency: center,
                passband: sample_source.passband(),
            };
            tracing::info!(sample_rate, center_freq, "scanning for control channels");
            let report = find::find_control_channels(&mut sample_source, config, &running)?;
            check_device_error(&sample_source);
            print_find_report(&report, center, &input_arguments, json_output)?;
        }
        Command::Debug { action } => {
            trunker::debug::run(action)?;
        }
        Command::Devices => {
            sdrplay_source::list_devices();
            if trunker::sdr::SOAPY_BUILT || !trunker::sdr::SDRPLAY_BUILT {
                soapy_source::list_devices();
            }
        }
        Command::Monitor { grant_timeout } => {
            let config = trunker::monitor::MonitorConfig {
                grant_timeout: std::time::Duration::from_secs(grant_timeout),
            };
            trunker::monitor::run(config)?;
        }
        Command::Listen {
            address,
            talkgroups,
            system,
            prefill,
        } => {
            let config = listen::ListenConfig {
                address,
                targets: talkgroups,
                system,
                prefill_frames: prefill,
            };
            listen::run(&config)?;
        }
    }

    Ok(())
}

/// The `p25 trunk` arguments that open the input `p25 find` scanned:
/// the file with its `--format` and `-s`, or the radio with its rate,
/// gain and device options, as they were given. The SDRplay flags come
/// from [`SdrplayArgs::to_arguments`]; a device flag added to `p25 trunk`
/// outside those must be added here too.
fn trunk_input_arguments(
    source: &InputSource,
    format: Option<CliFormat>,
    sample_rate: Option<u32>,
    live: &LiveDeviceArgs,
) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let flag = |words: &mut Vec<String>, name: &str, value: String| {
        words.extend([name.to_string(), value]);
    };
    if let Some(input) = &source.input {
        flag(&mut words, "--input", input.clone());
        if let Some(name) = format.and_then(|format| format.to_possible_value()) {
            flag(&mut words, "--format", name.get_name().to_string());
        }
    } else if let Some(device) = &source.device {
        flag(&mut words, "--device", device.clone());
        if let Some(gain) = live.gain_control.gain {
            flag(&mut words, "--gain", gain.to_string());
        }
        if let Some(antenna) = live.antenna {
            flag(&mut words, "--antenna", antenna.to_string());
        }
        for (key, value) in live.settings {
            flag(&mut words, "--setting", format!("{key}={value}"));
        }
        words.extend(live.sdrplay.to_arguments());
    }
    if let Some(sample_rate) = sample_rate {
        flag(&mut words, "-s", sample_rate.to_string());
    }
    if source.input.is_none() && live.gain_control.auto_gain {
        words.push("--auto-gain".to_string());
    }
    words
}

/// Print what `p25 find` found: a table, or with `json_output` one JSON
/// line per control channel and a `find_summary` line.
fn print_find_report(
    report: &FindReport,
    center: Frequency,
    input_arguments: &[String],
    json_output: bool,
) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    if !json_output {
        find::write_table(report, center, input_arguments, &mut stdout)?;
        return Ok(());
    }
    for found in &report.control_channels {
        let command = report
            .site_of(found)
            .map(|site| find::trunk_command(site, center, input_arguments))
            .unwrap_or_default();
        writeln!(stdout, "{}", json::control_channel_line(found, &command))?;
    }
    writeln!(stdout, "{}", json::find_summary_line(report))?;
    Ok(())
}

/// Longest `--investigate-buffer`, seconds: ten minutes of every channel
/// already approaches the memory cap.
const MAX_INVESTIGATE_SECONDS: u32 = 600;

/// Start the investigate buffer for `--web` with the window in
/// `settings`, or `None` when it is off (`--investigate-buffer 0`) or
/// cannot run (no save folder, or one that cannot be written), which is
/// logged: the page then disables the feature.
fn start_investigation(settings: RunSettings) -> Option<Investigation> {
    if settings.window_s == 0 {
        return None;
    }
    let Some(save_dir) = investigate_bundle::default_save_dir() else {
        tracing::warn!(
            "investigate buffer off: no XDG_DATA_HOME, HOME or LOCALAPPDATA to save under"
        );
        return None;
    };
    let config = InvestigateConfig::new(settings.window_s, save_dir, settings);
    Investigation::start(config)
        .inspect_err(|error| tracing::warn!(%error, "investigate buffer off"))
        .ok()
}

/// Whether `p25 trunk` paces its input at real time.
///
/// File input is paced when `--realtime` asks for it, or when it is served
/// to live listeners (`--serve`, `--web`) unless `--no-realtime` opts out: read
/// unpaced, a file decodes many times faster than real time and listeners
/// are disconnected for falling behind. Live SDR input is never paced; it
/// arrives in real time already.
fn pace_file_input(realtime: bool, no_realtime: bool, serving: bool, is_sdr: bool) -> bool {
    !is_sdr && (realtime || (serving && !no_realtime))
}

/// Process exit code for device hardware errors.
///
/// Used when the SDR reader thread encounters a fatal stream failure,
/// distinguishing hardware problems from normal termination (0) and
/// general application errors (1).
const EXIT_CODE_DEVICE_ERROR: i32 = 2;

/// Check the sample source for a device error after iteration completes.
///
/// If the SDR reader thread reported a fatal hardware failure, logs the
/// error and exits the process with `EXIT_CODE_DEVICE_ERROR` (2). For
/// file-based sources or normal SDR shutdown this is a no-op.
fn check_device_error(source: &SampleSource) {
    if let Some(err) = source.device_error() {
        restore_stderr();
        tracing::error!(error = %err, "SDR device error — exiting with code {EXIT_CODE_DEVICE_ERROR}");
        eprintln!("device error: {err}");
        process::exit(EXIT_CODE_DEVICE_ERROR);
    }
}

/// The terminal's stderr, kept while [`suppress_stderr`] sends stderr to
/// `/dev/null`, so that [`restore_stderr`] can show a fatal error (#149).
#[cfg(unix)]
static TERMINAL_STDERR: std::sync::OnceLock<std::os::fd::OwnedFd> = std::sync::OnceLock::new();

/// Redirect stderr to `/dev/null` for the rest of the run.
///
/// Called when stdout is piped and stderr is the terminal, so that stderr
/// noise from SoapySDR drivers, tracing output, and overflow indicators
/// doesn't corrupt downstream displays. The terminal's stderr is kept for
/// [`restore_stderr`], and panics are reported there (#212); if it cannot
/// be kept, stderr is left alone. A no-op on non-Unix platforms.
fn suppress_stderr() {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let Ok(terminal) = std::io::stderr().as_fd().try_clone_to_owned() else {
            return;
        };
        let Ok(devnull) = std::fs::OpenOptions::new().write(true).open("/dev/null") else {
            return;
        };
        if !redirect_stderr(devnull.as_fd()) {
            return;
        }
        if let Ok(copy) = terminal.try_clone() {
            std::panic::set_hook(Box::new(report_panics_to(std::fs::File::from(copy))));
        }
        // Set once: `run` suppresses at most once.
        let _ = TERMINAL_STDERR.set(terminal);
    }
}

/// A panic hook that writes the panic to `terminal`, in the default hook's
/// `thread '..' panicked at ..` form, while stderr stays suppressed (#212).
///
/// It replaces the default hook, whose output would go to `/dev/null`.
/// Stderr is not restored, so driver noise stays off the TUI even after a
/// worker panic that is caught and handled. No backtrace is printed: with
/// `RUST_LOG` set, stderr is not suppressed and the default hook runs.
#[cfg(unix)]
fn report_panics_to(
    terminal: std::fs::File,
) -> impl Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static {
    move |info| {
        use std::io::Write;
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        // Best effort: a failed write has nowhere left to be reported.
        let _ = writeln!(&terminal, "thread '{name}' {info}");
    }
}

/// Point stderr back at the terminal after [`suppress_stderr`], so that a
/// fatal error is seen. A no-op when stderr was not suppressed, and on
/// non-Unix platforms.
fn restore_stderr() {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        if let Some(terminal) = TERMINAL_STDERR.get() {
            redirect_stderr(terminal.as_fd());
        }
    }
}

/// Make file descriptor 2 a duplicate of `target`; false if `dup2` fails.
#[cfg(unix)]
fn redirect_stderr(target: std::os::fd::BorrowedFd<'_>) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: dup2 on two open descriptors touches no memory; `target` is
    // borrowed, so it stays open for the call.
    unsafe { libc::dup2(target.as_raw_fd(), libc::STDERR_FILENO) >= 0 }
}

/// Install a Ctrl-C handler that sets the returned flag to `false`.
fn setup_signal_handler() -> Result<Arc<AtomicBool>> {
    let running = Arc::new(AtomicBool::new(true));
    let running_clone = running.clone();
    ctrlc::set_handler(move || {
        running_clone.store(false, Ordering::Relaxed);
    })?;
    Ok(running)
}

/// Frequency to tune a live radio to in `p25 cc`: `--center-freq` when
/// given (the NCO then moves `--frequency` to baseband), else `--frequency`.
fn live_tune_frequency(frequency: u64, center_freq: u64) -> u64 {
    if center_freq != 0 {
        center_freq
    } else {
        frequency
    }
}

/// CLI settings for a live radio (`--device`), SoapySDR or SDRplay.
struct LiveDeviceArgs<'a> {
    gain_control: &'a GainControl,
    antenna: Option<&'a str>,
    settings: &'a [(String, String)],
    sdrplay: &'a SdrplayArgs,
    /// Sample buffer length in milliseconds.
    buffer_ms: u32,
}

/// Open the appropriate sample source based on CLI arguments.
///
/// `frequency` is the frequency to tune, or a file's centre (0 when
/// unknown); `control_channel_hz` is only used to warn when the control
/// channel sits on the zero-IF DC spike there.
///
/// Returns the source and its sample rate in Hz: `sample_rate` (the `-s`
/// flag), the WAV header's rate, or [`DEFAULT_SAMPLE_RATE_HZ`].
fn open_sample_source(
    source: InputSource,
    format: Option<CliFormat>,
    live: &LiveDeviceArgs,
    sample_rate: Option<u32>,
    frequency: u64,
    control_channel_hz: u64,
    running: Arc<AtomicBool>,
) -> Result<(SampleSource, u32)> {
    report_control_channel_on_dc(frequency, control_channel_hz, source.input.is_none());
    let sdrplay = live.sdrplay;
    if let Some(input_path) = source.input {
        sdrplay.reject_for("file input")?;
        return open_file_source(Path::new(&input_path), format, sample_rate);
    }
    let Some(device_args) = source.device else {
        // clap's required group ensures we never reach here.
        bail!("specify --input or --device")
    };
    let sample_rate = resolve_sample_rate(sample_rate, None)?;
    let opened = open_device_source(&device_args, live, sample_rate, frequency, running)?;
    Ok((opened, sample_rate))
}

/// Whether the control channel at `control_channel_hz` sits on the
/// zero-IF DC spike of a capture centred on `center_hz`; a centre of 0 is
/// unknown, and never on it.
fn control_channel_on_dc(center_hz: u64, control_channel_hz: u64) -> bool {
    center_hz != 0 && passband::near_dc(center_hz, control_channel_hz)
}

/// Report a control channel on the zero-IF DC spike (#168): a warning
/// for a `live` radio, which can be tuned off-channel, and a note for a
/// file, which cannot.
fn report_control_channel_on_dc(center_hz: u64, control_channel_hz: u64, live: bool) {
    if !control_channel_on_dc(center_hz, control_channel_hz) {
        return;
    }
    if live {
        tracing::warn!(
            center_hz,
            control_channel_hz,
            "control channel is within {} Hz of the tuned centre (zero-IF DC spike); \
             tune off-channel, e.g. -f 852453125 for SRRCS",
            passband::DC_GUARD_HZ
        );
    } else {
        tracing::info!(
            center_hz,
            control_channel_hz,
            "control channel is within {} Hz of the capture's centre (zero-IF DC spike); \
             captures tuned off-channel decode it better",
            passband::DC_GUARD_HZ
        );
    }
}

/// Sample rate of raw IQ files and live radios without `-s`, in Hz.
const DEFAULT_SAMPLE_RATE_HZ: u32 = 2_400_000;

/// How to read an `--input` file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    /// Interleaved f32 I/Q.
    Cf32,
    /// Unsigned 8-bit I/Q.
    U8,
    /// 16-bit stereo IQ WAV (RIFF, RF64 or BW64).
    Wav,
}

/// Choose how to read `path`: `--format` when given (with a warning if
/// the file is really a WAV), else WAV when the header says so, else CF32.
fn detect_file_kind(path: &Path, format: Option<CliFormat>) -> Result<FileKind> {
    let is_wav = wav_reader::is_wav_file(path)?;
    let kind = match format {
        None if is_wav => FileKind::Wav,
        None | Some(CliFormat::Cf32) => FileKind::Cf32,
        Some(CliFormat::U8) => FileKind::U8,
    };
    if is_wav && format.is_some() {
        tracing::warn!(
            path = %path.display(),
            "file has a WAV header but --format {kind:?} was given; reading it as raw \
             {kind:?} (drop --format to read the WAV)"
        );
    }
    Ok(kind)
}

/// Open an IQ file; see [`open_sample_source`] for the returned rate.
fn open_file_source(
    path: &Path,
    format: Option<CliFormat>,
    sample_rate: Option<u32>,
) -> Result<(SampleSource, u32)> {
    match detect_file_kind(path, format)? {
        FileKind::Wav => {
            let reader = WavIqReader::open(path)?;
            let sample_rate = resolve_sample_rate(sample_rate, Some(reader.sample_rate()))?;
            Ok((SampleSource::Wav(reader), sample_rate))
        }
        FileKind::Cf32 => {
            let sample_rate = resolve_sample_rate(sample_rate, None)?;
            let reader = Cf32Reader::open(path, sample_rate)?;
            Ok((SampleSource::Cf32(reader), sample_rate))
        }
        FileKind::U8 => {
            let sample_rate = resolve_sample_rate(sample_rate, None)?;
            let reader = U8Reader::open(path, sample_rate)?;
            Ok((SampleSource::U8(reader), sample_rate))
        }
    }
}

/// The sample rate in Hz: the WAV header's (`-s` may only repeat it),
/// else `-s`, else [`DEFAULT_SAMPLE_RATE_HZ`].
fn resolve_sample_rate(flag: Option<u32>, header: Option<u32>) -> Result<u32> {
    match (flag, header) {
        (Some(flag), Some(header)) if flag != header => {
            bail!("WAV header says {header} Hz but -s {flag} was given; drop -s")
        }
        (_, Some(header)) => Ok(header),
        (flag, None) => Ok(flag.unwrap_or(DEFAULT_SAMPLE_RATE_HZ)),
    }
}

/// What an `--input` file says about its capture, read once.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CaptureFacts {
    /// Centre frequency in Hz: `--center-freq`, else the file's.
    center_freq: Option<u64>,
    /// The analog passband its `--record-iq` sidecar records, if any.
    passband: Option<Passband>,
}

/// The capture's centre frequency in Hz: `--center-freq`, else the
/// `--input` file's own (its `--record-iq` sidecar, else a `_<digits>HZ`
/// file name), else `None`; and the sidecar's passband.
///
/// When the flag and the file differ, the flag wins with a warning. The
/// file's sidecar and name disagreeing, or a broken sidecar, is an error
/// without the flag and a warning with it.
fn resolve_capture(flag: Option<u64>, input: Option<&str>) -> Result<CaptureFacts> {
    let Some(path) = input.map(Path::new) else {
        return Ok(CaptureFacts {
            center_freq: flag,
            passband: None,
        });
    };
    let head = iq_sidecar::read_recording_head(path).or_else(|error| {
        unless_flag(
            flag,
            error,
            "using --center-freq and the default passband for the file",
        )
    })?;
    let sidecar_hz = head.map(|head| head.center_frequency_hz);
    let from_file = wav_reader::capture_center_frequency(path, sidecar_hz)
        .or_else(|error| unless_flag(flag, error, "using --center-freq"))?;
    match (flag, from_file) {
        (Some(flag), Some(file)) if flag != file => tracing::warn!(
            center_freq = flag,
            file_hz = file,
            "--center-freq differs from the file's own centre frequency; using --center-freq"
        ),
        (None, Some(file)) => tracing::info!(
            center_freq = file,
            "centre frequency taken from the input file's sidecar or name"
        ),
        _ => {}
    }
    Ok(CaptureFacts {
        center_freq: flag.or(from_file),
        passband: head.map(|head| head.passband),
    })
}

/// `error`, unless `--center-freq` was given (`flag`): then a warning
/// that says what is used instead (`instead`), and `None`.
fn unless_flag<T>(
    flag: Option<u64>,
    error: SdrError,
    instead: &str,
) -> Result<Option<T>, SdrError> {
    if flag.is_none() {
        return Err(error);
    }
    tracing::warn!(%error, "{instead}");
    Ok(None)
}

/// Give a WAV recording the analog passband its `--record-iq` sidecar
/// records, in place of the SDRplay default for its rate.
fn apply_recorded_passband(source: &mut SampleSource, passband: Option<Passband>) {
    if let (SampleSource::Wav(reader), Some(passband)) = (source, passband) {
        reader.set_passband(passband);
    }
}

/// Check `--record-iq` before the radio opens: it needs live input
/// (with `--input` the file already is a recording), and neither its file
/// nor its sidecar may exist yet.
fn check_record_iq(record_iq: Option<&str>, file_input: bool) -> Result<()> {
    let Some(path) = record_iq else {
        return Ok(());
    };
    if file_input {
        bail!(
            "--record-iq records a live radio (--device); with --input there is nothing \
             to record, the file already is the recording"
        );
    }
    let sidecar = iq_sidecar::sidecar_path(Path::new(path));
    for existing in [Path::new(path), sidecar.as_path()] {
        if existing.exists() {
            bail!(
                "--record-iq: {} already exists; choose a new file name",
                existing.display()
            );
        }
    }
    Ok(())
}

/// The signal feed (`--signal-debug`) of system `system` for `source`,
/// tuned to `center_hz` at `sample_rate` samples per second, for a
/// `modulation` decode.
fn signal_control(
    system: &str,
    source: &SampleSource,
    sample_rate: u32,
    center_hz: u64,
    modulation: pipeline::Modulation,
) -> Result<Arc<SignalControl>> {
    // The driver and model only: never a serial number or a path.
    let device = source.radio_description().map_or_else(
        || "file".to_owned(),
        |radio| match &radio.model {
            Some(model) => format!("{} {model}", radio.driver),
            None => radio.driver.clone(),
        },
    );
    let setup = SignalSetup {
        system: system.to_owned(),
        device,
        sample_rate,
        center: Frequency::from_hz(center_hz),
        passband: source.passband(),
        modulation,
    };
    let control = SignalControl::new(setup).context("cannot start the signal feed")?;
    tracing::info!("signal feed offered to wire clients (--signal-debug)");
    Ok(Arc::new(control))
}

/// Start `--record-iq PATH`, if given: create the recording and its
/// sidecar and have `source` feed it every sample the decoder gets.
fn start_recording(path: Option<&str>, source: &mut SampleSource) -> Result<Option<IqRecorder>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let radio = source
        .radio_description()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("--record-iq needs a live radio (--device)"))?;
    let build = BuildInfo {
        trunker_version: env!("CARGO_PKG_VERSION").into(),
        git_sha: option_env!("TRUNKER_GIT_SHA").map(Into::into),
    };
    let (recorder, tap) = IqRecorder::start(Path::new(path), radio, build)?;
    source.record_to(tap);
    Ok(Some(recorder))
}

/// End a `--record-iq` recording after the decode: flush it, finalise
/// its header and write its sidecar. A failure is logged; the decode's
/// own result stands.
fn finish_recording(recorder: Option<IqRecorder>, source: &mut SampleSource) {
    let Some(recorder) = recorder else {
        return;
    };
    if let Err(error) = recorder.finish(source.take_recorder(), source.radio_counts()) {
        tracing::error!(%error, "IQ recording did not finish cleanly");
    }
}

/// Open a live radio (`--device`): native SDRplay or SoapySDR.
fn open_device_source(
    device_args: &str,
    live: &LiveDeviceArgs,
    sample_rate: u32,
    frequency: u64,
    running: Arc<AtomicBool>,
) -> Result<SampleSource> {
    let device_args = match sdrplay_config::route_device(device_args, trunker::sdr::SDRPLAY_BUILT) {
        DeviceRoute::Sdrplay { serial } => {
            return open_sdrplay(serial, live, sample_rate, frequency, running);
        }
        DeviceRoute::Soapy(device_args) => device_args,
    };
    live.sdrplay.reject_for(if trunker::sdr::SDRPLAY_BUILT {
        "SoapySDR input"
    } else {
        "this build (rebuild with --features sdrplay)"
    })?;
    validate_device_args(frequency, live.gain_control)?;
    let gain = resolve_gain(live.gain_control);
    let soapy = SoapySource::open(
        &device_args,
        frequency,
        sample_rate,
        gain,
        live.antenna,
        live.settings,
        live.buffer_ms,
        running,
    )?;
    Ok(SampleSource::Soapy(soapy))
}

/// Open the native SDRplay source (`--device sdrplay`).
fn open_sdrplay(
    serial: Option<String>,
    live: &LiveDeviceArgs,
    sample_rate: u32,
    frequency: u64,
    running: Arc<AtomicBool>,
) -> Result<SampleSource> {
    validate_sdrplay_args(frequency, live.gain_control, live.settings)?;
    let sdrplay = live.sdrplay;
    let options = SdrplayOptions {
        serial,
        center_frequency_hz: frequency,
        sample_rate_hz: sample_rate,
        bandwidth_khz: sdrplay.bandwidth,
        lna_state: sdrplay.lna_state,
        if_gain_reduction_db: sdrplay.if_gain_reduction,
        auto_gain: live.gain_control.auto_gain,
        antenna: live.antenna.map(str::to_string),
        ppm: sdrplay.ppm,
        buffer_ms: live.buffer_ms,
    };
    let source = SdrplaySource::open(&options.validate()?, running)?;
    Ok(SampleSource::Sdrplay(source))
}

/// Parse `key=value` setting strings into tuples.
fn parse_settings(raw: &[String]) -> Result<Vec<(String, String)>> {
    raw.iter()
        .map(|s| {
            let (key, value) = s
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("invalid setting '{s}': expected key=value"))?;
            Ok((key.to_string(), value.to_string()))
        })
        .collect()
}

/// Validate that required args are present for live SDR mode.
fn validate_device_args(frequency: u64, gain_control: &GainControl) -> Result<()> {
    if frequency == 0 {
        bail!("frequency is required for live SDR mode (use --frequency)");
    }
    if gain_control.gain.is_none() && !gain_control.auto_gain {
        bail!("specify --gain or --auto-gain for live SDR mode");
    }
    Ok(())
}

/// Validate the CLI for the native SDRplay source: a frequency is needed,
/// and the SoapySDR-only `--gain` and `--setting` are rejected.
fn validate_sdrplay_args(
    frequency: u64,
    gain_control: &GainControl,
    settings: &[(String, String)],
) -> Result<()> {
    if frequency == 0 {
        bail!("frequency is required for live SDR mode (use --frequency or --center-freq)");
    }
    if gain_control.gain.is_some() {
        bail!(
            "--gain is not used with --device sdrplay; set --lna-state and \
             --if-gain-reduction instead, or use --auto-gain"
        );
    }
    if let Some((key, _)) = settings.first() {
        bail!("--setting {key}=... is SoapySDR-only and not used with --device sdrplay");
    }
    Ok(())
}

/// Convert GainControl args into the Option<f64> that SoapySource expects.
fn resolve_gain(gain_control: &GainControl) -> Option<f64> {
    if gain_control.auto_gain {
        None
    } else {
        gain_control.gain
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use num_complex::Complex;
    use std::io::Write;
    use tempfile::NamedTempFile;

    // -- CLI parsing tests --

    #[test]
    fn cli_file_mode_parses() {
        let cli = Cli::try_parse_from(["p25", "cc", "--input", "test.iq"]);
        assert!(cli.is_ok(), "file mode should parse: {:?}", cli.err());
    }

    #[test]
    fn cli_file_mode_with_modulation_parses() {
        let cli = Cli::try_parse_from(["p25", "cc", "--input", "test.iq", "--modulation", "cqpsk"]);
        assert!(cli.is_ok());
    }

    #[test]
    fn cli_device_mode_with_gain_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "cc",
            "--device",
            "driver=rtlsdr",
            "--frequency",
            "852350000",
            "--gain",
            "40",
        ]);
        assert!(
            cli.is_ok(),
            "device mode with gain should parse: {:?}",
            cli.err()
        );
    }

    #[test]
    fn cli_device_mode_with_auto_gain_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "cc",
            "--device",
            "driver=rtlsdr",
            "--frequency",
            "852350000",
            "--auto-gain",
        ]);
        assert!(
            cli.is_ok(),
            "device mode with auto-gain should parse: {:?}",
            cli.err()
        );
    }

    /// The CQPSK receive filter of a parsed `cc` or `trunk` command line.
    fn parsed_rx_filter(args: &[&str]) -> CliCqpskRxFilter {
        match Cli::try_parse_from(args).expect("parses").command {
            Command::Cc {
                cqpsk_rx_filter, ..
            }
            | Command::Trunk {
                cqpsk_rx_filter, ..
            } => cqpsk_rx_filter,
            _ => panic!("not cc or trunk"),
        }
    }

    #[test]
    fn cqpsk_rx_filter_defaults_to_spec() {
        let filter = parsed_rx_filter(&["p25", "cc", "--input", "x.iq"]);
        assert_eq!(filter, CliCqpskRxFilter::Spec);
        assert_eq!(CqpskRxFilter::from(filter), CqpskRxFilter::Spec);
    }

    #[test]
    fn cqpsk_rx_filter_rrc_parses_on_cc_and_trunk() {
        for command in ["cc", "trunk"] {
            let args = [
                "p25",
                command,
                "--input",
                "x.iq",
                "--cqpsk-rx-filter",
                "rrc",
            ];
            let filter = parsed_rx_filter(&args);
            assert_eq!(CqpskRxFilter::from(filter), CqpskRxFilter::Rrc, "{command}");
        }
    }

    #[test]
    fn cqpsk_rx_filter_rejects_unknown_values() {
        let args = [
            "p25",
            "cc",
            "--input",
            "x.iq",
            "--cqpsk-rx-filter",
            "boxcar",
        ];
        assert!(Cli::try_parse_from(args).is_err());
    }

    #[test]
    fn cqpsk_rx_filter_is_hidden_from_help() {
        use clap::CommandFactory;
        let mut command = Cli::command();
        for name in ["cc", "trunk"] {
            let help = command
                .find_subcommand_mut(name)
                .expect("subcommand")
                .render_long_help()
                .to_string();
            assert!(!help.contains("cqpsk-rx-filter"), "{name} help shows it");
        }
    }

    #[test]
    fn signal_debug_is_hidden_and_needs_a_server() {
        use clap::CommandFactory;
        let help = Cli::command()
            .find_subcommand_mut("trunk")
            .expect("subcommand")
            .render_long_help()
            .to_string();
        assert!(!help.contains("signal-debug"));
        let base = ["p25", "trunk", "--input", "x.iq", "--signal-debug"];
        assert!(Cli::try_parse_from(base).is_err(), "no server");
        let served = [&base[..], &["--serve", "127.0.0.1:0"]].concat();
        assert!(Cli::try_parse_from(served).is_ok());
    }

    #[test]
    fn cli_devices_subcommand_parses() {
        let cli = Cli::try_parse_from(["p25", "devices"]);
        assert!(cli.is_ok());
    }

    #[test]
    fn cli_rejects_input_and_device_together() {
        let cli = Cli::try_parse_from([
            "p25",
            "cc",
            "--input",
            "test.iq",
            "--device",
            "driver=rtlsdr",
        ]);
        assert!(cli.is_err(), "should reject --input and --device together");
    }

    #[test]
    fn cli_rejects_gain_and_auto_gain_together() {
        let cli = Cli::try_parse_from([
            "p25",
            "cc",
            "--device",
            "driver=rtlsdr",
            "--gain",
            "40",
            "--auto-gain",
        ]);
        assert!(
            cli.is_err(),
            "should reject --gain and --auto-gain together"
        );
    }

    #[test]
    fn cli_requires_input_or_device() {
        let cli = Cli::try_parse_from(["p25", "cc"]);
        assert!(cli.is_err(), "should require --input or --device");
    }

    // -- Validation tests --

    #[test]
    fn validate_device_args_requires_frequency() {
        let gain = GainControl {
            gain: Some(40.0),
            auto_gain: false,
        };
        let result = validate_device_args(0, &gain);
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            msg.contains("frequency"),
            "error should mention frequency: {msg}"
        );
    }

    #[test]
    fn validate_device_args_requires_gain() {
        let gain = GainControl {
            gain: None,
            auto_gain: false,
        };
        let result = validate_device_args(852_350_000, &gain);
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(msg.contains("gain"), "error should mention gain: {msg}");
    }

    #[test]
    fn validate_device_args_accepts_manual_gain() {
        let gain = GainControl {
            gain: Some(40.0),
            auto_gain: false,
        };
        assert!(validate_device_args(852_350_000, &gain).is_ok());
    }

    #[test]
    fn validate_device_args_accepts_auto_gain() {
        let gain = GainControl {
            gain: None,
            auto_gain: true,
        };
        assert!(validate_device_args(852_350_000, &gain).is_ok());
    }

    // -- resolve_gain tests --

    #[test]
    fn resolve_gain_returns_manual_value() {
        let gain = GainControl {
            gain: Some(42.5),
            auto_gain: false,
        };
        assert_eq!(resolve_gain(&gain), Some(42.5));
    }

    #[test]
    fn resolve_gain_returns_none_for_auto() {
        let gain = GainControl {
            gain: None,
            auto_gain: true,
        };
        assert_eq!(resolve_gain(&gain), None);
    }

    // -- SampleSource::Cf32 delegation test --

    fn write_test_cf32(samples: &[Complex<f32>]) -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("create temp file");
        for s in samples {
            file.write_all(&s.re.to_ne_bytes()).expect("write real");
            file.write_all(&s.im.to_ne_bytes()).expect("write imag");
        }
        file.flush().expect("flush");
        file
    }

    #[test]
    fn sample_source_file_delegates_to_cf32_reader() {
        let expected = vec![
            Complex::new(1.0, 2.0),
            Complex::new(3.0, 4.0),
            Complex::new(-0.5, 0.25),
        ];
        let temp = write_test_cf32(&expected);

        let reader = Cf32Reader::open(temp.path(), 2_400_000).unwrap();
        let source = SampleSource::Cf32(reader);
        let samples: Vec<_> = source.collect();

        assert_eq!(samples.len(), 3);
        for (got, want) in samples.iter().zip(expected.iter()) {
            assert_eq!(got.re, want.re);
            assert_eq!(got.im, want.im);
        }
    }

    #[test]
    fn sample_source_file_empty_yields_none() {
        let temp = write_test_cf32(&[]);
        let reader = Cf32Reader::open(temp.path(), 48_000).unwrap();
        let source = SampleSource::Cf32(reader);
        let samples: Vec<_> = source.collect();
        assert!(samples.is_empty());
    }

    // -- Find CLI tests --

    /// The parsed `p25 find` command of `args` (after `p25 find`).
    fn parse_find(args: &[&str]) -> Command {
        let mut argv = vec!["p25", "find"];
        argv.extend(args);
        Cli::try_parse_from(argv).unwrap().command
    }

    #[test]
    fn cli_find_parses_with_defaults() {
        let Command::Find {
            source,
            center_freq,
            json_output,
            ..
        } = parse_find(&["--input", "capture.wav"])
        else {
            panic!("expected Find");
        };
        assert_eq!(source.input.as_deref(), Some("capture.wav"));
        assert_eq!(center_freq, None);
        assert!(!json_output);
    }

    #[test]
    fn cli_find_takes_centre_and_json_output() {
        let Command::Find {
            center_freq,
            json_output,
            sample_rate,
            ..
        } = parse_find(&[
            "--device",
            "driver=rtlsdr",
            "--gain",
            "40",
            "-s",
            "2400000",
            "-f",
            "852350000",
            "--json-output",
        ])
        else {
            panic!("expected Find");
        };
        assert_eq!(center_freq, Some(852_350_000));
        assert!(json_output);
        assert_eq!(sample_rate, Some(2_400_000));
    }

    #[test]
    fn cli_find_has_no_modulation_or_duration_flag() {
        for flag in [["--modulation", "c4fm"], ["--duration", "20"]] {
            let mut argv = vec!["p25", "find", "--input", "x.iq"];
            argv.extend(flag);
            assert!(Cli::try_parse_from(argv).is_err(), "{flag:?}");
        }
    }

    /// The `p25 trunk` input arguments `find` derives from `args`.
    fn input_arguments(args: &[&str]) -> Vec<String> {
        let Command::Find {
            source,
            gain_control,
            device_settings,
            sdrplay,
            antenna,
            format,
            sample_rate,
            buffer_ms,
            ..
        } = parse_find(args)
        else {
            panic!("expected Find");
        };
        let settings = parse_settings(&device_settings.settings).unwrap();
        let live = LiveDeviceArgs {
            gain_control: &gain_control,
            antenna: antenna.as_deref(),
            settings: &settings,
            sdrplay: &sdrplay,
            buffer_ms,
        };
        trunk_input_arguments(&source, format, sample_rate, &live)
    }

    #[test]
    fn find_suggests_trunk_with_the_same_file_input() {
        assert_eq!(
            input_arguments(&["--input", "live.u8", "--format", "u8", "-s", "2400000"]),
            ["--input", "live.u8", "--format", "u8", "-s", "2400000"]
        );
        assert_eq!(
            input_arguments(&["--input", "rush.wav"]),
            ["--input", "rush.wav"]
        );
    }

    #[test]
    fn find_suggests_trunk_with_the_same_radio_settings() {
        assert_eq!(
            input_arguments(&[
                "--device",
                "driver=rtlsdr",
                "--gain",
                "40",
                "--setting",
                "biastee=true",
                "-s",
                "2400000",
            ]),
            [
                "--device",
                "driver=rtlsdr",
                "--gain",
                "40",
                "--setting",
                "biastee=true",
                "-s",
                "2400000"
            ]
        );
        assert_eq!(
            input_arguments(&[
                "--device",
                "sdrplay",
                "--lna-state",
                "4",
                "--ppm",
                "-0.5",
                "--auto-gain",
                "-s",
                "6000000",
            ]),
            [
                "--device",
                "sdrplay",
                "--lna-state",
                "4",
                "--ppm",
                "-0.5",
                "-s",
                "6000000",
                "--auto-gain"
            ]
        );
    }

    // -- Trunk CLI parsing tests --

    #[test]
    fn cli_trunk_file_mode_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ]);
        assert!(cli.is_ok(), "trunk file mode should parse: {:?}", cli.err());
    }

    #[test]
    fn cli_trunk_frequency_repeats_in_order() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--frequency",
            "853450000",
            "--frequency",
            "852350000",
        ])
        .unwrap();
        let Command::Trunk { frequency, .. } = cli.command else {
            panic!("expected trunk");
        };
        assert_eq!(frequency, [853_450_000, 852_350_000]);
    }

    #[test]
    fn cli_trunk_frequency_defaults_to_none() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ])
        .unwrap();
        let Command::Trunk { frequency, .. } = cli.command else {
            panic!("expected trunk");
        };
        assert!(frequency.is_empty());
    }

    #[test]
    fn cli_trunk_frequency_rejects_non_numbers() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--frequency",
            "853.45MHz",
        ]);
        assert!(cli.is_err());
    }

    #[test]
    fn cli_trunk_with_all_options_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--modulation",
            "cqpsk",
            "--call-timeout",
            "5.0",
            "--sample-rate",
            "2400000",
        ]);
        assert!(
            cli.is_ok(),
            "trunk with all options should parse: {:?}",
            cli.err()
        );
    }

    #[test]
    fn cli_trunk_center_freq_is_optional_for_parsing() {
        // The file name or sidecar may carry it; resolve_capture decides.
        let cli = Cli::try_parse_from(["p25", "trunk", "--input", "x_852453125HZ.wav"]).unwrap();
        let Command::Trunk { center_freq, .. } = cli.command else {
            panic!("expected trunk");
        };
        assert_eq!(center_freq, None);
    }

    // -- WAV input: centre frequency, sample rate, format detection --

    #[test]
    fn center_freq_flag_beats_file_name() {
        let wav = Some("/x/SDRconnect_IQ_20261217_101353_852453125HZ.wav");
        let resolve = |flag| resolve_capture(flag, wav).unwrap().center_freq;
        assert_eq!(resolve(None), Some(852_453_125));
        assert_eq!(resolve(Some(852_453_125)), Some(852_453_125));
        assert_eq!(resolve(Some(852_350_000)), Some(852_350_000));
    }

    #[test]
    fn center_freq_missing_everywhere_is_none() {
        let raw = Some("samples/iq/srrcs_wideband_852350000_2400k_cf32.iq");
        let resolve = |flag, input| resolve_capture(flag, input).unwrap();
        let none = CaptureFacts {
            center_freq: None,
            passband: None,
        };
        assert_eq!(resolve(None, raw), none);
        assert_eq!(resolve(None, None), none);
        assert_eq!(
            resolve(Some(852_350_000), raw).center_freq,
            Some(852_350_000)
        );
    }

    // -- --record-iq --

    /// Sample rate of the test recordings, in hertz.
    const RECORDING_RATE: u32 = 2_400_000;

    /// A finished `--record-iq` recording of `samples` from an RTL-SDR
    /// at `center_hz`, written at `path`, as the live path makes it.
    fn record(path: &Path, center_hz: u64, samples: &[Complex<f32>]) {
        use trunker::sdr::iq_recorder::SourceCounts;
        use trunker::sdr::iq_sidecar::{GainSettings, RadioDescription};
        let radio = RadioDescription {
            center_frequency_hz: center_hz,
            sample_rate_hz: RECORDING_RATE,
            driver: "soapysdr/rtlsdr".into(),
            model: None,
            antenna: None,
            ppm: None,
            gain: GainSettings::Soapy {
                gain_db: Some(40.0),
                settings: Vec::new(),
            },
            passband: Passband::Flat,
            device_center_frequency_hz: Some(center_hz as f64),
            device_sample_rate_hz: Some(f64::from(RECORDING_RATE)),
        };
        let build = BuildInfo {
            trunker_version: "test".into(),
            git_sha: None,
        };
        let (recorder, mut tap) = IqRecorder::start(path, radio, build).unwrap();
        tap.record(samples);
        recorder.finish(Some(tap), SourceCounts::default()).unwrap();
    }

    /// A recording needs no --center-freq, and keeps its passband; the
    /// control channel still comes from --frequency, as live.
    #[test]
    fn a_recording_needs_no_center_freq_and_keeps_its_passband() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.wav");
        let samples: Vec<_> = (0..1000)
            .map(|n| Complex::new(n as f32 / 32768.0, -(n as f32) / 32768.0))
            .collect();
        record(&path, 852_453_125, &samples);
        let capture = resolve_capture(None, path.to_str()).unwrap();
        assert_eq!(
            capture,
            CaptureFacts {
                center_freq: Some(852_453_125),
                passband: Some(Passband::Flat),
            }
        );
        let (mut source, sample_rate) = open_file_source(&path, None, None).unwrap();
        assert_eq!(sample_rate, RECORDING_RATE);
        assert_ne!(source.passband(), Passband::Flat, "the SDRplay default");
        apply_recorded_passband(&mut source, capture.passband);
        assert_eq!(source.passband(), Passband::Flat, "the recording's own");
        assert_eq!(source.collect::<Vec<_>>(), samples);
    }

    #[test]
    fn a_broken_sidecar_is_an_error_unless_center_freq_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.wav");
        record(&path, 852_453_125, &[]);
        std::fs::write(iq_sidecar::sidecar_path(&path), "{").unwrap();
        let input = path.to_str();
        let err = resolve_capture(None, input).unwrap_err().to_string();
        assert!(err.contains("live.wav.json"), "{err}");
        assert_eq!(
            resolve_capture(Some(852_000_000), input).unwrap(),
            CaptureFacts {
                center_freq: Some(852_000_000),
                passband: None,
            }
        );
    }

    #[test]
    fn a_sidecar_that_disagrees_with_the_file_name_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live_852350000HZ.wav");
        record(&path, 852_453_125, &[]);
        let input = path.to_str();
        let err = resolve_capture(None, input).unwrap_err().to_string();
        assert!(
            err.contains("852350000") && err.contains("852453125"),
            "{err}"
        );
        // --center-freq settles it; the sidecar's passband still holds.
        assert_eq!(
            resolve_capture(Some(852_453_125), input).unwrap(),
            CaptureFacts {
                center_freq: Some(852_453_125),
                passband: Some(Passband::Flat),
            }
        );
    }

    #[test]
    fn record_iq_needs_live_input_and_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("new.wav");
        let new = new.to_str().unwrap();
        let err = check_record_iq(Some(new), true).unwrap_err();
        assert!(err.to_string().contains("nothing to record"), "{err}");
        assert!(check_record_iq(Some(new), false).is_ok());
        assert!(check_record_iq(None, true).is_ok());
        let old = dir.path().join("old.wav");
        std::fs::write(&old, b"").unwrap();
        let err = check_record_iq(old.to_str(), false).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        // A sidecar left behind by a recording that was moved away.
        let moved = dir.path().join("moved.wav");
        std::fs::write(iq_sidecar::sidecar_path(&moved), b"{}").unwrap();
        let err = check_record_iq(moved.to_str(), false).unwrap_err();
        assert!(err.to_string().contains("moved.wav.json"), "{err}");
    }

    #[test]
    fn record_iq_parses_on_cc_and_trunk_and_defaults_off() {
        let cli =
            Cli::try_parse_from(["p25", "cc", "-d", "sdrplay", "--record-iq", "a.wav"]).unwrap();
        let Command::Cc { record_iq, .. } = cli.command else {
            panic!("expected cc");
        };
        assert_eq!(record_iq.as_deref(), Some("a.wav"));
        let cli =
            Cli::try_parse_from(["p25", "trunk", "-d", "sdrplay", "--record-iq", "b.wav"]).unwrap();
        let Command::Trunk { record_iq, .. } = cli.command else {
            panic!("expected trunk");
        };
        assert_eq!(record_iq.as_deref(), Some("b.wav"));
        let cli = Cli::try_parse_from(["p25", "trunk", "-i", "x.wav"]).unwrap();
        let Command::Trunk { record_iq, .. } = cli.command else {
            panic!("expected trunk");
        };
        assert_eq!(record_iq, None);
    }

    #[test]
    fn a_file_source_is_not_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.wav");
        record(&path, 852_453_125, &[]);
        let (mut source, _) = open_file_source(&path, None, None).unwrap();
        let out = dir.path().join("out.wav");
        let err = start_recording(out.to_str(), &mut source).unwrap_err();
        assert!(err.to_string().contains("live radio"), "{err}");
        assert!(start_recording(None, &mut source).unwrap().is_none());
        assert!(!out.exists());
    }

    #[test]
    fn sample_rate_comes_from_wav_header() {
        assert_eq!(
            resolve_sample_rate(None, Some(6_000_000)).unwrap(),
            6_000_000
        );
        assert_eq!(
            resolve_sample_rate(Some(6_000_000), Some(6_000_000)).unwrap(),
            6_000_000
        );
        let err = resolve_sample_rate(Some(2_400_000), Some(6_000_000)).unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("6000000") && message.contains("-s 2400000"),
            "{message}"
        );
    }

    #[test]
    fn sample_rate_defaults_for_raw_iq() {
        assert_eq!(resolve_sample_rate(None, None).unwrap(), 2_400_000);
        assert_eq!(
            resolve_sample_rate(Some(6_000_000), None).unwrap(),
            6_000_000
        );
    }

    /// A 16-bit stereo IQ WAV at 6 MS/s holding `samples` (I, Q).
    fn write_test_wav(samples: &[(i16, i16)]) -> NamedTempFile {
        let data: Vec<u8> = samples
            .iter()
            .flat_map(|&(i, q)| [i.to_le_bytes(), q.to_le_bytes()].concat())
            .collect();
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0".to_vec();
        bytes.extend_from_slice(&6_000_000u32.to_le_bytes());
        bytes.extend_from_slice(&24_000_000u32.to_le_bytes());
        bytes.extend_from_slice(&[4, 0, 16, 0]);
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&data);
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(&bytes).unwrap();
        file
    }

    #[test]
    fn wav_file_is_detected_without_format() {
        let wav = write_test_wav(&[(16384, -16384)]);
        assert_eq!(detect_file_kind(wav.path(), None).unwrap(), FileKind::Wav);
        let (source, rate) = open_file_source(wav.path(), None, None).unwrap();
        assert_eq!(rate, 6_000_000);
        assert!(matches!(source, SampleSource::Wav(_)));
        assert_eq!(source.collect::<Vec<_>>(), [Complex::new(0.5, -0.5)]);
    }

    #[test]
    fn explicit_format_overrides_wav_header() {
        let wav = write_test_wav(&[(1, 2)]);
        let kind = detect_file_kind(wav.path(), Some(CliFormat::U8)).unwrap();
        assert_eq!(kind, FileKind::U8);
        let (source, rate) = open_file_source(wav.path(), Some(CliFormat::Cf32), None).unwrap();
        assert_eq!(rate, 2_400_000);
        assert!(matches!(source, SampleSource::Cf32(_)));
    }

    #[test]
    fn raw_file_without_format_is_cf32() {
        let temp = write_test_cf32(&[Complex::new(0.25, 0.5)]);
        assert_eq!(detect_file_kind(temp.path(), None).unwrap(), FileKind::Cf32);
        let (source, rate) = open_file_source(temp.path(), None, Some(48_000)).unwrap();
        assert_eq!(rate, 48_000);
        assert_eq!(source.collect::<Vec<_>>(), [Complex::new(0.25, 0.5)]);
    }

    #[test]
    fn wav_with_conflicting_sample_rate_is_rejected() {
        let wav = write_test_wav(&[(1, 2)]);
        let Err(err) = open_file_source(wav.path(), None, Some(2_400_000)) else {
            panic!("a -s that contradicts the WAV header must be rejected");
        };
        assert!(err.to_string().contains("drop -s"), "{err}");
    }

    #[test]
    fn missing_input_file_is_an_error() {
        let Err(err) = open_file_source(Path::new("/nonexistent/x.wav"), None, None) else {
            panic!("missing file must be an error");
        };
        assert!(err.to_string().contains("/nonexistent/x.wav"), "{err}");
    }

    #[test]
    fn cli_trunk_requires_input_or_device() {
        let cli = Cli::try_parse_from(["p25", "trunk", "--center-freq", "852350000"]);
        assert!(cli.is_err(), "trunk should require --input or --device");
    }

    #[test]
    fn cli_trunk_defaults_to_cqpsk() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ])
        .unwrap();
        match cli.command {
            Command::Trunk { modulation, .. } => {
                assert!(matches!(modulation, CliModulation::Cqpsk));
            }
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_default_call_timeout_is_3() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ])
        .unwrap();
        match cli.command {
            Command::Trunk { call_timeout, .. } => {
                assert!((call_timeout - 3.0).abs() < 1e-6);
            }
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_quality_is_off_by_default_and_parses_on_trunk_and_cc() {
        let trunk = |extra: &[&str]| {
            let args = [
                "p25",
                "trunk",
                "--input",
                "test.iq",
                "--center-freq",
                "852000000",
            ];
            match Cli::try_parse_from(args.iter().chain(extra))
                .unwrap()
                .command
            {
                Command::Trunk { quality, .. } => quality,
                _ => panic!("expected Trunk"),
            }
        };
        assert!(!trunk(&[]));
        assert!(trunk(&["--quality"]));
        let cc = |extra: &[&str]| {
            let args = ["p25", "cc", "--input", "test.iq"];
            match Cli::try_parse_from(args.iter().chain(extra))
                .unwrap()
                .command
            {
                Command::Cc { quality, .. } => quality,
                _ => panic!("expected Cc"),
            }
        };
        assert!(!cc(&[]));
        assert!(cc(&["--quality"]));
    }

    #[test]
    fn cli_trunk_max_voices_defaults_to_unlimited() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ])
        .unwrap();
        match cli.command {
            Command::Trunk { max_voices, .. } => assert_eq!(max_voices, 0),
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_max_voices_parses_a_cap_and_rejects_a_negative() {
        let args = |value| {
            [
                "p25",
                "trunk",
                "--input",
                "wideband.iq",
                "--center-freq",
                "852350000",
                "--max-voices",
                value,
            ]
        };
        match Cli::try_parse_from(args("12")).unwrap().command {
            Command::Trunk { max_voices, .. } => assert_eq!(max_voices, 12),
            _ => panic!("expected Trunk command"),
        }
        assert!(Cli::try_parse_from(args("-1")).is_err());
    }

    // -- output-dir CLI tests --

    #[test]
    fn cli_trunk_output_dir_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--output-dir",
            "/tmp/recordings",
        ]);
        assert!(
            cli.is_ok(),
            "trunk with --output-dir should parse: {:?}",
            cli.err()
        );
        match cli.unwrap().command {
            Command::Trunk { output_dir, .. } => {
                assert_eq!(output_dir.as_deref(), Some("/tmp/recordings"));
            }
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_output_dir_defaults_to_none() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ])
        .unwrap();
        match cli.command {
            Command::Trunk { output_dir, .. } => {
                assert!(output_dir.is_none());
            }
            _ => panic!("expected Trunk command"),
        }
    }

    // -- Audio file CLI tests --

    #[test]
    fn cli_cc_audio_file_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "cc",
            "--input",
            "test.iq",
            "--audio-file",
            "output.wav",
        ]);
        assert!(
            cli.is_ok(),
            "cc with --audio-file should parse: {:?}",
            cli.err()
        );
        match cli.unwrap().command {
            Command::Cc { audio_file, .. } => {
                assert_eq!(audio_file.as_deref(), Some("output.wav"));
            }
            _ => panic!("expected Cc command"),
        }
    }

    #[test]
    fn cli_cc_audio_file_defaults_to_none() {
        let cli = Cli::try_parse_from(["p25", "cc", "--input", "test.iq"]).unwrap();
        match cli.command {
            Command::Cc { audio_file, .. } => {
                assert!(audio_file.is_none());
            }
            _ => panic!("expected Cc command"),
        }
    }

    // -- center-freq CLI tests --

    #[test]
    fn cli_cc_center_freq_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "cc",
            "--input",
            "wideband.iq",
            "--frequency",
            "852350000",
            "--center-freq",
            "851000000",
        ]);
        assert!(
            cli.is_ok(),
            "cc with --center-freq should parse: {:?}",
            cli.err()
        );
        match cli.unwrap().command {
            Command::Cc {
                frequency,
                center_freq,
                ..
            } => {
                assert_eq!(frequency, 852_350_000);
                assert_eq!(center_freq, Some(851_000_000));
            }
            _ => panic!("expected Cc command"),
        }
    }

    #[test]
    fn cli_cc_center_freq_defaults_to_none() {
        let cli = Cli::try_parse_from(["p25", "cc", "--input", "test.iq"]).unwrap();
        match cli.command {
            Command::Cc {
                center_freq,
                format,
                sample_rate,
                ..
            } => {
                assert_eq!(center_freq, None);
                assert!(format.is_none() && sample_rate.is_none());
            }
            _ => panic!("expected Cc command"),
        }
    }

    // -- Device error recovery tests --

    #[test]
    fn device_error_returns_none_for_file_source() {
        let temp = write_test_cf32(&[Complex::new(1.0, 0.0)]);
        let reader = Cf32Reader::open(temp.path(), 48_000).unwrap();
        let mut source = SampleSource::Cf32(reader);

        // Consume the iterator completely (normal EOF).
        while source.next().is_some() {}

        assert!(
            source.device_error().is_none(),
            "file source should report no device error on EOF"
        );
    }

    #[test]
    fn device_error_returns_none_for_empty_file_source() {
        let temp = write_test_cf32(&[]);
        let reader = Cf32Reader::open(temp.path(), 48_000).unwrap();
        let source = SampleSource::Cf32(reader);
        assert!(
            source.device_error().is_none(),
            "empty file source should report no device error"
        );
    }

    #[test]
    fn check_device_error_is_noop_for_file_source() {
        let temp = write_test_cf32(&[Complex::new(1.0, 0.0)]);
        let reader = Cf32Reader::open(temp.path(), 48_000).unwrap();
        let mut source = SampleSource::Cf32(reader);

        // Consume the iterator.
        while source.next().is_some() {}

        // Should not panic or exit.
        check_device_error(&source);
    }

    #[test]
    fn exit_code_device_error_is_two() {
        assert_eq!(EXIT_CODE_DEVICE_ERROR, 2);
    }

    #[test]
    fn cli_cc_heartbeat_interval_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "cc",
            "--input",
            "test.iq",
            "--heartbeat-interval",
            "30",
        ]);
        assert!(cli.is_ok());
        match cli.unwrap().command {
            Command::Cc {
                heartbeat_interval, ..
            } => assert_eq!(heartbeat_interval, Some(30)),
            _ => panic!("expected Cc command"),
        }
    }

    #[test]
    fn cli_cc_no_heartbeat_parses() {
        let cli = Cli::try_parse_from(["p25", "cc", "--input", "test.iq", "--no-heartbeat"]);
        assert!(cli.is_ok());
        match cli.unwrap().command {
            Command::Cc { no_heartbeat, .. } => assert!(no_heartbeat),
            _ => panic!("expected Cc command"),
        }
    }

    #[test]
    fn cli_trunk_heartbeat_interval_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--heartbeat-interval",
            "5",
        ]);
        assert!(cli.is_ok());
        match cli.unwrap().command {
            Command::Trunk {
                heartbeat_interval, ..
            } => assert_eq!(heartbeat_interval, Some(5)),
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_realtime_parses_for_file_input() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--realtime",
        ]);
        match cli.expect("--realtime with --input should parse").command {
            Command::Trunk { realtime, .. } => assert!(realtime),
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_serve_with_system_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--serve",
            "127.0.0.1:7355",
            "--system",
            "srrcs",
        ]);
        match cli.expect("--serve with --system should parse").command {
            Command::Trunk { serve, system, .. } => {
                assert_eq!(serve.as_deref(), Some("127.0.0.1:7355"));
                assert_eq!(system, "srrcs");
            }
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_serve_defaults() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--serve",
            "127.0.0.1:0",
        ]);
        match cli.unwrap().command {
            Command::Trunk { serve, system, .. } => {
                assert!(serve.is_some());
                assert_eq!(system, "p25");
            }
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_system_requires_serve() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--system",
            "srrcs",
        ]);
        assert!(
            cli.is_err(),
            "--system without --serve or --web should be rejected"
        );
    }

    #[test]
    fn cli_trunk_realtime_defaults_off() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ]);
        match cli.unwrap().command {
            Command::Trunk { realtime, .. } => assert!(!realtime),
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_realtime_rejected_with_device() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--device",
            "driver=rtlsdr",
            "--center-freq",
            "852350000",
            "--gain",
            "40",
            "--realtime",
        ]);
        let err = cli
            .err()
            .expect("--realtime with --device should be rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    fn trunk_file_args<'a>(extra: &[&'a str]) -> Vec<&'a str> {
        let mut args = vec![
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ];
        args.extend_from_slice(extra);
        args
    }

    /// The `--investigate-buffer` a trunk command line parses to.
    fn investigate_buffer(extra: &[&str]) -> Result<u32, clap::Error> {
        match Cli::try_parse_from(trunk_file_args(extra))?.command {
            Command::Trunk {
                investigate_buffer, ..
            } => Ok(investigate_buffer),
            _ => panic!("expected trunk command"),
        }
    }

    #[test]
    fn cli_investigate_buffer_defaults_on_at_120_s_and_0_turns_it_off() {
        let web = ["--web", "127.0.0.1:0"];
        assert_eq!(investigate_buffer(&web).unwrap(), 120);
        let off = investigate_buffer(&[&web[..], &["--investigate-buffer", "0"]].concat());
        assert_eq!(off.unwrap(), 0);
        let long = investigate_buffer(&[&web[..], &["--investigate-buffer", "600"]].concat());
        assert_eq!(long.unwrap(), 600);
        let too_long = investigate_buffer(&[&web[..], &["--investigate-buffer", "601"]].concat());
        assert_eq!(
            too_long.unwrap_err().kind(),
            clap::error::ErrorKind::ValueValidation
        );
        let without_web = investigate_buffer(&["--investigate-buffer", "60"]);
        assert_eq!(
            without_web.unwrap_err().kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn cli_trunk_gateway_is_a_server_with_an_investigate_buffer() {
        let gateway = ["--gateway", "ws://127.0.0.1:7360/engine"];
        let with_buffer = [&gateway[..], &["--investigate-buffer", "60"]].concat();
        assert_eq!(investigate_buffer(&with_buffer).unwrap(), 60);
        let args = trunk_file_args(
            &[
                &gateway[..],
                &[
                    "--system",
                    "srrcs",
                    "--engine-credential-file",
                    "engine.key",
                ],
            ]
            .concat(),
        );
        match Cli::try_parse_from(args).unwrap().command {
            Command::Trunk {
                gateway,
                engine_credential_file,
                system,
                serve,
                web,
                ..
            } => {
                assert_eq!(gateway.as_deref(), Some("ws://127.0.0.1:7360/engine"));
                assert_eq!(engine_credential_file, Some(PathBuf::from("engine.key")));
                assert_eq!(system, "srrcs");
                assert!(serve.is_none() && web.is_none());
            }
            _ => panic!("expected trunk command"),
        }
        let file_alone = trunk_file_args(&["--engine-credential-file", "engine.key"]);
        assert_eq!(
            Cli::try_parse_from(file_alone)
                .err()
                .map(|error| error.kind()),
            Some(clap::error::ErrorKind::MissingRequiredArgument)
        );
    }

    #[test]
    fn cli_trunk_web_parses_with_talkgroups_and_system() {
        let args = trunk_file_args(&[
            "--web",
            "0.0.0.0:8080",
            "--talkgroups",
            "talkgroups.csv",
            "--system",
            "srrcs",
        ]);
        match Cli::try_parse_from(args).unwrap().command {
            Command::Trunk {
                web,
                talkgroups,
                system,
                serve,
                ..
            } => {
                assert_eq!(web.as_deref(), Some("0.0.0.0:8080"));
                assert_eq!(talkgroups.as_deref(), Some("talkgroups.csv"));
                assert_eq!(system, "srrcs");
                assert!(serve.is_none(), "--web is independent of --serve");
            }
            _ => panic!("expected trunk command"),
        }
    }

    #[test]
    fn cli_trunk_web_and_serve_run_together_with_no_realtime() {
        let args = trunk_file_args(&[
            "--web",
            "127.0.0.1:0",
            "--serve",
            "127.0.0.1:0",
            "--no-realtime",
        ]);
        assert!(Cli::try_parse_from(args).is_ok());
        let web_only = trunk_file_args(&["--web", "127.0.0.1:0", "--no-realtime"]);
        assert!(Cli::try_parse_from(web_only).is_ok());
    }

    #[test]
    fn cli_trunk_talkgroups_requires_a_server() {
        let args = trunk_file_args(&["--talkgroups", "talkgroups.csv"]);
        assert!(Cli::try_parse_from(args).is_err());
        let serve_only = trunk_file_args(&["--serve", "127.0.0.1:0", "--talkgroups", "t.csv"]);
        assert!(
            Cli::try_parse_from(serve_only).is_ok(),
            "wire clients get it"
        );
    }

    #[test]
    fn serving_a_file_paces_it_unless_opted_out() {
        // (realtime, no_realtime, serving, is_sdr) -> paced
        assert!(pace_file_input(false, false, true, false), "--serve file");
        assert!(!pace_file_input(false, true, true, false), "--no-realtime");
        assert!(pace_file_input(true, false, false, false), "--realtime");
        assert!(!pace_file_input(false, false, false, false), "plain file");
        assert!(!pace_file_input(false, false, true, true), "--serve SDR");
    }

    #[test]
    fn cli_trunk_no_realtime_parses_with_serve() {
        let args = trunk_file_args(&["--serve", "127.0.0.1:0", "--no-realtime"]);
        match Cli::try_parse_from(args).unwrap().command {
            Command::Trunk {
                realtime,
                no_realtime,
                ..
            } => assert!(no_realtime && !realtime),
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_no_realtime_requires_serve() {
        let error = Cli::try_parse_from(trunk_file_args(&["--no-realtime"]))
            .err()
            .expect("--no-realtime without --serve should be rejected");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn cli_trunk_no_realtime_conflicts_with_realtime() {
        let args = trunk_file_args(&["--serve", "127.0.0.1:0", "--realtime", "--no-realtime"]);
        let error = Cli::try_parse_from(args)
            .err()
            .expect("--realtime with --no-realtime should be rejected");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    // -- Audio format CLI tests --

    #[test]
    fn cli_trunk_audio_format_defaults_to_wav() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
        ])
        .unwrap();
        match cli.command {
            Command::Trunk { audio_format, .. } => {
                assert!(matches!(audio_format, CliAudioFormat::Wav));
            }
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_audio_format_opus_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--audio-format",
            "opus",
        ]);
        assert!(
            cli.is_ok(),
            "trunk with --audio-format opus should parse: {:?}",
            cli.err()
        );
        match cli.unwrap().command {
            Command::Trunk { audio_format, .. } => {
                assert!(matches!(audio_format, CliAudioFormat::Opus));
            }
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_audio_format_wav_parses() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--audio-format",
            "wav",
        ])
        .unwrap();
        match cli.command {
            Command::Trunk { audio_format, .. } => {
                assert!(matches!(audio_format, CliAudioFormat::Wav));
            }
            _ => panic!("expected Trunk command"),
        }
    }

    #[test]
    fn cli_trunk_audio_format_invalid_rejected() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--input",
            "wideband.iq",
            "--center-freq",
            "852350000",
            "--audio-format",
            "mp3",
        ]);
        assert!(cli.is_err(), "invalid audio format should be rejected");
    }

    // -- SDRplay CLI tests (no hardware is opened) --

    fn no_gain() -> GainControl {
        GainControl {
            gain: None,
            auto_gain: false,
        }
    }

    fn open_with_sdrplay_flag(source: InputSource) -> anyhow::Error {
        let sdrplay = SdrplayArgs {
            lna_state: Some(3),
            ..SdrplayArgs::default()
        };
        let gain_control = GainControl {
            gain: Some(30.0),
            auto_gain: false,
        };
        let live = LiveDeviceArgs {
            gain_control: &gain_control,
            antenna: None,
            settings: &[],
            sdrplay: &sdrplay,
            buffer_ms: 500,
        };
        let result = open_sample_source(
            source,
            Some(CliFormat::Cf32),
            &live,
            Some(2_400_000),
            852_350_000,
            852_350_000,
            Arc::new(AtomicBool::new(true)),
        );
        match result {
            Ok(_) => panic!("SDRplay-only flag must be rejected"),
            Err(err) => err,
        }
    }

    #[test]
    fn sdrplay_flags_rejected_for_file_input() {
        let temp = write_test_cf32(&[Complex::new(0.0, 0.0)]);
        let err = open_with_sdrplay_flag(InputSource {
            input: Some(temp.path().to_string_lossy().into_owned()),
            device: None,
        });
        let message = err.to_string();
        assert!(
            message.contains("--lna-state") && message.contains("file input"),
            "{message}"
        );
    }

    #[test]
    fn sdrplay_flags_rejected_for_soapy_device() {
        // Rejected before any device is opened.
        let err = open_with_sdrplay_flag(InputSource {
            input: None,
            device: Some("driver=rtlsdr".to_string()),
        });
        assert!(err.to_string().contains("--lna-state"), "{err}");
    }

    #[test]
    fn validate_sdrplay_args_accepts_defaults() {
        assert!(validate_sdrplay_args(852_453_125, &no_gain(), &[]).is_ok());
        let auto = GainControl {
            gain: None,
            auto_gain: true,
        };
        assert!(validate_sdrplay_args(852_453_125, &auto, &[]).is_ok());
    }

    #[test]
    fn validate_sdrplay_args_requires_frequency() {
        let err = validate_sdrplay_args(0, &no_gain(), &[]).unwrap_err();
        assert!(err.to_string().contains("frequency is required"));
    }

    #[test]
    fn validate_sdrplay_args_rejects_gain() {
        let gain = GainControl {
            gain: Some(30.0),
            auto_gain: false,
        };
        let err = validate_sdrplay_args(852_453_125, &gain, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("--lna-state") && err.contains("--if-gain-reduction"));
    }

    #[test]
    fn validate_sdrplay_args_rejects_settings() {
        let settings = [("rfgain_sel".to_string(), "5".to_string())];
        let err = validate_sdrplay_args(852_453_125, &no_gain(), &settings)
            .unwrap_err()
            .to_string();
        assert!(err.contains("rfgain_sel") && err.contains("SoapySDR-only"));
    }

    #[test]
    fn live_tune_frequency_prefers_center_freq() {
        assert_eq!(live_tune_frequency(852_350_000, 0), 852_350_000);
        assert_eq!(live_tune_frequency(852_350_000, 852_453_125), 852_453_125);
    }

    #[test]
    fn control_channel_on_dc_needs_a_known_centre() {
        // A known centre tuned off-channel, as for SRRCS.
        assert!(!control_channel_on_dc(852_453_125, 852_350_000));
        // An unknown centre (a file without --center-freq).
        assert!(!control_channel_on_dc(0, 852_350_000));
        // The control channel on the centre, and just inside the guard.
        assert!(control_channel_on_dc(852_350_000, 852_350_000));
        assert!(control_channel_on_dc(852_350_000, 852_362_499));
    }

    #[test]
    fn cli_trunk_sdrplay_flags_parse() {
        let cli = Cli::try_parse_from([
            "p25",
            "trunk",
            "--device",
            "sdrplay",
            "-s",
            "6000000",
            "-f",
            "852453125",
            "--frequency",
            "852350000",
            "--antenna",
            "A",
            "--lna-state",
            "5",
            "--if-gain-reduction",
            "40",
            "--bandwidth",
            "5000",
            "--ppm",
            "-1.5",
        ])
        .unwrap();
        let Command::Trunk { sdrplay, .. } = cli.command else {
            panic!("expected trunk");
        };
        assert_eq!(sdrplay.lna_state, Some(5));
        assert_eq!(sdrplay.if_gain_reduction, Some(40));
        assert_eq!(sdrplay.bandwidth, Some(5000));
        assert_eq!(sdrplay.ppm, Some(-1.5));
    }

    #[test]
    fn cli_cc_sdrplay_flags_default_to_none() {
        let cli = Cli::try_parse_from(["p25", "cc", "--input", "test.iq"]).unwrap();
        let Command::Cc { sdrplay, .. } = cli.command else {
            panic!("expected cc");
        };
        assert_eq!(sdrplay.first_flag_used(), None);
    }

    #[cfg(unix)]
    #[test]
    fn panic_report_names_the_thread_location_and_message() {
        const THREAD: &str = "panic-report-test";
        let report = NamedTempFile::new().unwrap();
        let hook = report_panics_to(report.reopen().unwrap());
        // The hook is process-wide and tests run in parallel: route only
        // this test's thread to it, then put the default hook back.
        let others = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().name() == Some(THREAD) {
                hook(info);
            } else {
                others(info);
            }
        }));
        let joined = std::thread::Builder::new()
            .name(THREAD.to_string())
            .spawn(|| panic!("synthetic failure 212"))
            .unwrap()
            .join();
        drop(std::panic::take_hook());
        assert!(joined.is_err());
        let text = std::fs::read_to_string(report.path()).unwrap();
        assert!(
            text.starts_with(&format!("thread '{THREAD}' panicked at ")),
            "{text:?}"
        );
        assert!(text.contains(file!()), "{text:?}");
        assert!(text.ends_with(":\nsynthetic failure 212\n"), "{text:?}");
    }
}
