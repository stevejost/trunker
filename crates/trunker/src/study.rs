//! Study logs (#176): tracing at info under [`STUDY_TARGET`], to research
//! messages the decoder does not understand yet. They log stream times and
//! short fingerprints, never message contents. Enable them with
//! `RUST_LOG=trunker::study=info` (docs/TUNING.md).
//!
//! A study ends when its question is answered: a signal it confirms moves
//! into the decoder proper, and the study's code and its filter entry in
//! `p25`'s default log filter are removed.

use std::time::Duration;

use crate::p25::consts::MFID_MOTOROLA;
use crate::p25::tsbk::{Tsbk, TsbkPayload};

/// The tracing target of study logs.
pub const STUDY_TARGET: &str = "trunker::study";

/// Motorola (MFID $90) opcode 0x0B: an undocumented broadcast that
/// normally repeats one fixed payload. In the one capture with a
/// clear-the-air alert a second payload appeared about 6 s after the beeps
/// stopped (#176); its fields are not decoded.
const MOTOROLA_BROADCAST_0B: u8 = 0x0B;

/// FNV-1a 32-bit offset basis.
const FNV_OFFSET_BASIS: u32 = 0x811C_9DC5;

/// FNV-1a 32-bit prime.
const FNV_PRIME: u32 = 0x0100_0193;

/// Bits of the hash a fingerprint keeps: 24, six hex digits, far fewer
/// than the payload's 64, so it tells payloads apart without giving one
/// back.
const FINGERPRINT_BITS: u32 = 24;

/// Logs each change of the Motorola 0x0B broadcast's payload.
#[derive(Debug, Default)]
pub struct MotorolaBroadcastStudy {
    /// The payload last seen.
    last: Option<[u8; 8]>,
}

impl MotorolaBroadcastStudy {
    /// A study that has seen no 0x0B broadcast.
    pub fn new() -> Self {
        Self::default()
    }

    /// Take a control channel TSBK decoded at `now`. When it is a 0x0B
    /// broadcast whose payload differs from the last one, log the new
    /// payload's fingerprint and return it. The decoder needs only the
    /// log; the return value is there for tests.
    pub fn on_tsbk(&mut self, tsbk: &Tsbk, now: Duration) -> Option<String> {
        let header = &tsbk.header;
        if header.manufacturer_id != MFID_MOTOROLA
            || header.protected
            || header.opcode.raw() != MOTOROLA_BROADCAST_0B
        {
            return None;
        }
        let TsbkPayload::Unknown { data } = tsbk.payload else {
            return None;
        };
        if self.last == Some(data) {
            return None;
        }
        let first = self.last.is_none();
        self.last = Some(data);
        let fingerprint = fingerprint(&data);
        tracing::info!(
            target: STUDY_TARGET,
            stream_seconds = now.as_secs_f64(),
            fingerprint = %fingerprint,
            first,
            "motorola 0x0B payload changed"
        );
        Some(fingerprint)
    }
}

/// A short fingerprint of `data`: the top [`FINGERPRINT_BITS`] of its
/// FNV-1a hash, in hex.
fn fingerprint(data: &[u8]) -> String {
    let hash = data.iter().fold(FNV_OFFSET_BASIS, |hash, &byte| {
        (hash ^ u32::from(byte)).wrapping_mul(FNV_PRIME)
    });
    format!("{:06x}", hash >> (u32::BITS - FINGERPRINT_BITS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::tsbk::{TsbkHeader, TsbkOpcode};

    fn tsbk(manufacturer_id: u8, opcode: u8, protected: bool, data: [u8; 8]) -> Tsbk {
        Tsbk {
            header: TsbkHeader {
                opcode: TsbkOpcode::from_bits(opcode),
                last_block: true,
                protected,
                manufacturer_id,
            },
            payload: TsbkPayload::Unknown { data },
        }
    }

    #[test]
    fn logs_the_first_payload_and_each_change_only() {
        let mut study = MotorolaBroadcastStudy::new();
        let a = tsbk(MFID_MOTOROLA, 0x0B, false, [1, 2, 3, 4, 5, 6, 7, 8]);
        let b = tsbk(MFID_MOTOROLA, 0x0B, false, [1, 2, 3, 4, 5, 6, 7, 9]);
        let first = study.on_tsbk(&a, Duration::ZERO).unwrap();
        assert_eq!(study.on_tsbk(&a, Duration::from_secs(1)), None, "repeat");
        let second = study.on_tsbk(&b, Duration::from_secs(2)).unwrap();
        assert_ne!(first, second);
        assert_eq!(study.on_tsbk(&a, Duration::from_secs(3)), Some(first));
    }

    #[test]
    fn fingerprints_are_six_hex_digits_and_stable() {
        let print = fingerprint(&[0; 8]);
        assert_eq!(print.len(), 6);
        assert!(print.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(print, fingerprint(&[0; 8]));
    }

    #[test]
    fn other_messages_are_ignored() {
        let mut study = MotorolaBroadcastStudy::new();
        let data = [0; 8];
        for other in [
            tsbk(0x00, 0x0B, false, data),
            tsbk(MFID_MOTOROLA, 0x0A, false, data),
            tsbk(MFID_MOTOROLA, 0x0B, true, data),
        ] {
            assert_eq!(study.on_tsbk(&other, Duration::ZERO), None);
        }
    }
}
