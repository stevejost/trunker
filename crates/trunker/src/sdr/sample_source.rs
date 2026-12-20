//! Unified IQ sample source abstraction over files and SDR hardware.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use num_complex::Complex;

use super::cf32_reader::Cf32Reader;
use super::error::SdrError;
use super::iq_recorder::{IqTap, SourceCounts};
use super::iq_sidecar::RadioDescription;
use super::passband::Passband;
use super::sdrplay_config::TunerBandwidth;
use super::sdrplay_source::SdrplaySource;
use super::soapy_source::SoapySource;
use super::u8_reader::U8Reader;
use super::wav_reader::WavIqReader;

/// IQ sample source: file or live SDR hardware.
pub enum SampleSource {
    /// Read from a CF32 IQ file.
    Cf32(Cf32Reader),
    /// Read from a U8 IQ file (RTL-SDR native / .cu8).
    U8(U8Reader),
    /// Read from a 16-bit stereo IQ WAV file (RIFF, RF64 or BW64).
    Wav(WavIqReader),
    /// Stream from a SoapySDR device.
    Soapy(SoapySource),
    /// Stream from an SDRplay device through the native API.
    Sdrplay(SdrplaySource),
}

impl SampleSource {
    /// Whether this is live SDR hardware rather than a file.
    pub fn is_live(&self) -> bool {
        matches!(self, SampleSource::Soapy(_) | SampleSource::Sdrplay(_))
    }

    /// Whether this reads a regular file, which can be read as slowly as
    /// the decoder needs (#131).
    ///
    /// A CF32 or U8 reader may be reading a FIFO, a pipe or a device fed
    /// in real time, which is not a regular file. A WAV reader needs to
    /// seek, so its input is always taken as a regular file. If the file's
    /// metadata cannot be read, it is taken as regular too.
    pub fn reads_regular_file(&self) -> bool {
        match self {
            SampleSource::Cf32(reader) => is_regular(reader.file()),
            SampleSource::U8(reader) => is_regular(reader.file()),
            SampleSource::Wav(_) => true,
            SampleSource::Soapy(_) | SampleSource::Sdrplay(_) => false,
        }
    }

    /// The analog passband in front of the samples (#168): the tuner
    /// filter of a live radio. A file records its filter only in a
    /// `--record-iq` sidecar (#144):
    ///
    /// - a WAV with a sidecar gets the passband the live decode used, once
    ///   the caller has read it and set it ([`WavIqReader::set_passband`]);
    /// - a WAV without one is an SDRconnect capture, so from an SDRplay,
    ///   and gets the tuner filter the native source picks for its rate
    ///   (5 MHz at 6 MS/s, as measured on RUSH1M; 1.536 MHz at 2.4 to
    ///   4.8 MS/s);
    /// - CF32 and U8 files are taken to come from an RTL-SDR, and are
    ///   [`Passband::Flat`].
    pub fn passband(&self) -> Passband {
        match self {
            SampleSource::Cf32(_) | SampleSource::U8(_) => Passband::Flat,
            SampleSource::Wav(reader) => reader
                .passband()
                .unwrap_or_else(|| TunerBandwidth::default_for(reader.sample_rate()).passband()),
            SampleSource::Soapy(source) => source.passband(),
            SampleSource::Sdrplay(source) => source.passband(),
        }
    }

    /// Returns shared SDR reader stats handles, or `None` for file-based sources.
    ///
    /// Call this before the source is consumed by a `for` loop so that stats
    /// remain accessible during iteration.
    pub fn sdr_stats_handles(&self) -> Option<SdrStatsHandles> {
        match self {
            SampleSource::Soapy(source) => Some(SdrStatsHandles {
                chunk_count: source.chunk_count_handle(),
                overflow_count: source.overflow_count_handle(),
                adc_overload_count: None,
            }),
            SampleSource::Sdrplay(source) => Some(SdrStatsHandles {
                chunk_count: source.chunk_count_handle(),
                overflow_count: source.overflow_count_handle(),
                adc_overload_count: Some(source.overload_count_handle()),
            }),
            _ => None,
        }
    }

    /// What a live radio is set to, for an IQ recording's sidecar; `None`
    /// for a file.
    pub fn radio_description(&self) -> Option<&RadioDescription> {
        match self {
            SampleSource::Soapy(source) => Some(source.radio_description()),
            SampleSource::Sdrplay(source) => Some(source.radio_description()),
            _ => None,
        }
    }

    /// Record every sample the decoder is given from now on through
    /// `tap` (`--record-iq`, #144): after the driver and the settling
    /// discard, before the DC blocker and channelizer.
    ///
    /// Only a live radio is recorded: a file source, which has no
    /// [`Self::radio_description`], drops `tap`.
    pub fn record_to(&mut self, tap: IqTap) {
        match self {
            SampleSource::Soapy(source) => source.record_to(tap),
            SampleSource::Sdrplay(source) => source.record_to(tap),
            _ => {}
        }
    }

    /// What a live radio has counted so far, for an IQ recording's
    /// sidecar: overflow events, and ADC overloads where the source
    /// reports them (the native SDRplay source). Empty for a file.
    pub fn radio_counts(&self) -> SourceCounts {
        match self {
            SampleSource::Soapy(source) => SourceCounts {
                overflow_events: Some(source.overflow_count_handle().load(Ordering::Relaxed)),
                adc_overload_events: None,
            },
            SampleSource::Sdrplay(source) => {
                let shared = source.shared();
                SourceCounts {
                    overflow_events: Some(shared.overflow_events.load(Ordering::Relaxed)),
                    adc_overload_events: Some(shared.overload_count.load(Ordering::Relaxed)),
                }
            }
            _ => SourceCounts::default(),
        }
    }

    /// Stop recording and return the tap given to [`Self::record_to`].
    pub fn take_recorder(&mut self) -> Option<IqTap> {
        match self {
            SampleSource::Soapy(source) => source.take_recorder(),
            SampleSource::Sdrplay(source) => source.take_recorder(),
            _ => None,
        }
    }

    /// Return the device error if the stream ended due to a hardware failure.
    ///
    /// Returns `None` for file-based sources or when the SDR stream ended
    /// normally. Check this after iteration completes to distinguish
    /// graceful shutdown from device errors.
    pub fn device_error(&self) -> Option<&SdrError> {
        match self {
            SampleSource::Soapy(source) => source.device_error(),
            SampleSource::Sdrplay(source) => source.device_error(),
            _ => None,
        }
    }
}

/// Shared atomic counters from the SDR reader thread.
pub struct SdrStatsHandles {
    /// Number of chunks read from the SDR device.
    pub chunk_count: Arc<AtomicU64>,
    /// Number of overflow events detected.
    pub overflow_count: Arc<AtomicU64>,
    /// ADC power overload events, where the source reports them (the
    /// native SDRplay source).
    pub adc_overload_count: Option<Arc<AtomicU64>>,
}

impl SdrStatsHandles {
    /// Read the current chunk and overflow counts.
    pub fn snapshot(&self) -> (u64, u64) {
        (
            self.chunk_count.load(Ordering::Relaxed),
            self.overflow_count.load(Ordering::Relaxed),
        )
    }
}

/// Whether `file` is a regular file; `true` if its metadata cannot be read.
fn is_regular(file: &std::fs::File) -> bool {
    match file.metadata() {
        Ok(metadata) => metadata.is_file(),
        Err(_) => true,
    }
}

impl Iterator for SampleSource {
    type Item = Complex<f32>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            SampleSource::Cf32(reader) => reader.next(),
            SampleSource::U8(reader) => reader.next(),
            SampleSource::Wav(reader) => reader.next(),
            SampleSource::Soapy(source) => source.next(),
            SampleSource::Sdrplay(source) => source.next(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn file_source_is_not_live_and_has_no_sdr_state() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&[0_u8; 16]).unwrap();
        let reader = Cf32Reader::open(file.path(), 2_400_000).unwrap();
        let source = SampleSource::Cf32(reader);
        assert!(!source.is_live());
        assert!(source.reads_regular_file());
        assert!(source.sdr_stats_handles().is_none());
        assert!(source.device_error().is_none());
        assert!(source.radio_description().is_none());
        assert_eq!(source.radio_counts(), SourceCounts::default());
        assert_eq!(source.passband(), Passband::Flat);
        assert_eq!(source.count(), 2);
    }

    /// A device file such as `/dev/null` stands in for a FIFO or pipe:
    /// neither is a regular file, and opening one does not block.
    #[cfg(unix)]
    #[test]
    fn file_reader_on_a_device_is_not_a_regular_file() {
        let path = std::path::Path::new("/dev/null");
        let cf32 = SampleSource::Cf32(Cf32Reader::open(path, 2_400_000).unwrap());
        let u8 = SampleSource::U8(U8Reader::open(path, 2_400_000).unwrap());
        assert!(!cf32.reads_regular_file());
        assert!(!u8.reads_regular_file());
    }

    /// A WAV file of one IQ sample (0.5, -0.5) at `sample_rate`, and a
    /// source reading it.
    fn wav_source(sample_rate: u32) -> (tempfile::NamedTempFile, SampleSource) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0")
            .unwrap();
        file.write_all(&sample_rate.to_le_bytes()).unwrap();
        file.write_all(&(sample_rate * 4).to_le_bytes()).unwrap();
        file.write_all(&[4, 0, 16, 0]).unwrap();
        file.write_all(b"data\x04\0\0\0\0\x40\0\xc0").unwrap();
        let source = SampleSource::Wav(WavIqReader::open(file.path()).unwrap());
        (file, source)
    }

    #[test]
    fn wav_source_is_a_file_source() {
        let (_file, source) = wav_source(48_000);
        assert!(!source.is_live());
        assert!(source.reads_regular_file());
        assert!(source.sdr_stats_handles().is_none());
        assert_eq!(source.collect::<Vec<_>>(), [Complex::new(0.5, -0.5)]);
    }

    #[test]
    fn a_wav_takes_the_passband_its_sidecar_gives() {
        // An RTL-SDR recording at 2.4 MS/s, where the SDRplay default
        // would be the 1.536 MHz filter.
        let (_file, mut source) = wav_source(2_400_000);
        if let SampleSource::Wav(reader) = &mut source {
            reader.set_passband(Passband::Flat);
        }
        assert_eq!(source.passband(), Passband::Flat);
    }

    #[test]
    fn a_wav_has_the_sdrplay_tuner_filter_for_its_rate() {
        // SDRconnect captures: the 1.536 MHz filter at 2.4 MS/s, and the
        // 5 MHz filter at 6 MS/s (measured on RUSH1M).
        for (rate, bandwidth_hz) in [(2_400_000, 1_536_000), (6_000_000, 5_000_000)] {
            let (_file, source) = wav_source(rate);
            assert_eq!(
                source.passband(),
                Passband::Analog { bandwidth_hz },
                "{rate}"
            );
        }
    }
}
