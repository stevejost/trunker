//! Test-point hooks inside the receive chain (#172).
//!
//! The pipeline and demodulators call a [`Probe`] at each test point.
//! Production passes [`NoProbe`], whose methods are empty: the calls are
//! resolved at compile time (generics, not trait objects) and inline to
//! nothing, so the production path has no test-point branch at all, per
//! sample or otherwise. `p25 debug probe` passes a recorder that writes
//! the taps (see docs/TUNING.md).
//!
//! Arguments are the values the stage already has, or a reference to the
//! stage itself, so a hook costs nothing to call when it does nothing.

use num_complex::Complex;

use super::agc::Agc;
use super::costas::CostasLoop;
use super::gardner::GardnerTed;
use crate::p25::types::Dibit;

/// A frame sync the demodulator detected, as the pipeline saw it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncTap {
    /// Bit errors of the 48 sync bits.
    pub bit_errors: u32,
    /// Slicer thresholds after the sync: (upper, mid, lower), in levels.
    pub thresholds: (f32, f32, f32),
    /// Symbols since the previous frame sync, detected or coasted.
    pub spacing_symbols: u32,
    /// The sync fell inside a data unit whose NID was accepted, so the
    /// pipeline took it as data.
    pub ignored: bool,
}

/// Hooks called at the receiver's test points. Every method defaults to
/// doing nothing.
pub trait Probe {
    /// TP1: one 24 kHz IF sample, after the NCO and the decimator.
    #[inline]
    fn if_sample(&mut self, _sample: Complex<f32>) {}

    /// TP2: one CQPSK AGC output sample, and the AGC (for its gain).
    #[inline]
    fn agc(&mut self, _output: Complex<f32>, _agc: &Agc) {}

    /// TP3: one CQPSK receive filter output sample.
    #[inline]
    fn rx_filter(&mut self, _output: Complex<f32>) {}

    /// TP4: the Gardner loop just produced a symbol. `if_delay` is how
    /// far the symbol's on-time instant lies before the newest IF sample,
    /// in IF samples, the receive filter's delay included.
    #[inline]
    fn gardner(&mut self, _gardner: &GardnerTed, _if_delay: f32) {}

    /// TP6: the differential product of the latest symbol, the Costas
    /// loop after it updated on that product, and the carrier offset the
    /// AFC removed ahead of the AGC, in hertz (#162). The product's whole
    /// rotation is the Costas phase plus 2π·`afc_offset_hz`/4800.
    #[inline]
    fn carrier(&mut self, _product: Complex<f32>, _costas: &CostasLoop, _afc_offset_hz: f64) {}

    /// TP10: one C4FM integrate-and-dump output sample: the phase change
    /// over the symbol period ending at this IF sample, in levels.
    #[inline]
    fn c4fm(&mut self, _baseband: f32) {}

    /// The C4FM timing lock is about to decide a symbol: `if_delay` is how
    /// far its decision instant lies before the newest TP10 sample, in IF
    /// samples (the signal feed's eye; not a `p25 debug probe` tap).
    #[inline]
    fn c4fm_timing(&mut self, _if_delay: f32) {}

    /// TP7: one symbol decision: the soft level (±1 and ±3 ideal) and the
    /// dibit sliced from it.
    #[inline]
    fn slicer(&mut self, _level: f32, _dibit: Dibit) {}

    /// TP8: a frame sync detection.
    #[inline]
    fn sync(&mut self, _sync: &SyncTap) {}

    /// The symbol just decided (TP7) lies inside a data unit, so it was
    /// counted in the pipeline's symbol quality sums.
    #[inline]
    fn data_symbol(&mut self) {}
}

/// The production probe: records nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProbe;

impl Probe for NoProbe {}
