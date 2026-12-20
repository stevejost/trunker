//! The signal feed (#203): an admin diagnostic of the receiver, behind
//! the hidden `--signal-debug` flag (docs/TUNING.md, "Signal feed").
//!
//! While a client subscribes, the decode thread measures the band's
//! spectrum from the channelizer's own FFT, keeps per-second records of
//! every channel's power, noise and decode quality, and reads an
//! inspected channel's receiver at its test points. Without the flag
//! nothing of this is built; with it and no subscriber, the decode thread
//! checks one atomic per channelizer block. The feed only reads: the
//! decoder's output is byte for byte the same with it.
//!
//! - [`SignalControl`]: the subscriptions, shared with the connections.
//! - `feed`: the decode thread's side, which builds [`SignalOutput`]s.
//! - `spectrum`, `history`, `probe`, `strip`, `log`: the measurements.
//! - `knobs`, `shadow`: the shadow receiver (developer tuning): a twin and
//!   a shadow of the inspected channel's receiver, beside it on its own
//!   thread, built with a subscriber's knobs; readouts only.
//!
//! The messages are the wire's ([`trunker_wire::SignalEvent`] and
//! [`trunker_wire::SpectrumRow`]): they exist for nothing else. They
//! carry no unit ID and no location, never more than a few contiguous
//! symbols, and an encrypted call is only labelled.

mod control;
mod feed;
mod history;
mod knobs;
mod log;
mod probe;
mod shadow;
mod spectrum;
mod strip;

use trunker_wire::{LogEntry, SignalInspect, SignalTable, SignalWindow, SpectrumRow};

pub use control::{MAX_SUBSCRIBERS, SignalControl, SignalSetup, SignalSubscription, Subscribed};
pub(crate) use feed::{ReceiverView, SignalFeed};
pub(crate) use probe::{ChannelScope, SignalProbe};
pub(crate) use shadow::{LiveReceiver, ShadowPair};

/// One message of the feed, with what decides who gets it.
#[derive(Debug, Clone, PartialEq)]
pub enum SignalOutput {
    /// A spectrum row, for every subscriber.
    Spectrum(SpectrumRow),
    /// A table, for the subscribers of its window.
    Table(SignalTable),
    /// An inspected channel, for the subscribers inspecting it; one with
    /// a window (carrying that window's frame counts) only for those of
    /// the window.
    Inspect {
        /// The window of its frame counts, if it carries them.
        window: Option<SignalWindow>,
        /// The event.
        inspect: Box<SignalInspect>,
    },
    /// Receiver log entries, for every subscriber.
    Log(Vec<LogEntry>),
}

impl SignalOutput {
    /// Whether `subscription` gets this message.
    pub fn is_for(&self, subscription: &SignalSubscription) -> bool {
        match self {
            Self::Spectrum(_) | Self::Log(_) => true,
            Self::Table(table) => table.window == subscription.window(),
            Self::Inspect { window, inspect } => {
                subscription.inspect_hz() == Some(inspect.frequency_hz)
                    && window.is_none_or(|window| window == subscription.window())
            }
        }
    }
}
