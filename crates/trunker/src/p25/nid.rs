//! Network Identifier (NID) decoder.
//!
//! The 64-bit NID word follows every frame sync (TIA-102.BAAA-B §7.5): a
//! BCH(63,16,23) codeword in bits 63-1, protecting the 12-bit NAC and
//! 4-bit DUID, then the P bit in bit 0, whose value Table 18 fixes per
//! DUID.
//!
//! Two decoders:
//! - [`NidWord::decode`]: BCH, correcting up to 11 bit errors, any NAC.
//! - [`NidCandidates`]: on a voice channel locked to a NAC, minimum
//!   distance against the few NIDs a call can carry, for words BCH cannot
//!   correct (#157).

use crate::p25::bch;
use crate::p25::consts::NID_DIBITS;
use crate::p25::error::P25Error;
use crate::p25::types::{Dibit, Nac};

/// The P bit: the last (64th) bit of the NID word (TIA-102.BAAA-B §7.5.1).
const P_BIT_MASK: u64 = 1;

/// Number of distinct 4-bit DUID values.
const DUID_VALUES: usize = 16;

/// Data bits of a NID codeword: the 12-bit NAC and the 4-bit DUID.
const NID_DATA_BITS: usize = 16;

/// The data units a call continues with after an LDU: the only NIDs
/// [`NidCandidates`] returns.
const CALL_UNITS: [DataUnit; 4] = [
    DataUnit::VoiceLcFrameGroup,
    DataUnit::VoiceCcFrameGroup,
    DataUnit::VoiceSimpleTerminator,
    DataUnit::VoiceLcTerminator,
];

/// Reserved NAC on which a receiver opens for any NAC (TIA-102.BAAD-B
/// §2.5). Subscribers never transmit it.
pub const NAC_RECEIVE_ANY: u16 = 0xF7E;

/// Reserved NAC with which a repeater repeats any NAC (TIA-102.BAAD-B
/// §2.5). Subscribers never transmit it.
pub const NAC_REPEAT_ANY: u16 = 0xF7F;

/// Largest distance, in bits, from a candidate NID that
/// [`NidCandidates`] accepts.
///
/// A uniformly random 64-bit word lies within 16 bits of a given
/// codeword with probability 3.9e-5 (sum of C(64,k) for k <= 16, over
/// 2^64). Random words sit at 32 +/- 4 bits.
pub const MAX_CANDIDATE_DISTANCE: u32 = 16;

/// How much further than the accepted candidate, in bits, every other
/// codeword with the locked NAC must be.
///
/// Codewords of the BCH(63,16,23) code differ in at least 23 bits. For a
/// word to sit 4 bits nearer a wrong codeword than the transmitted one,
/// at least 14 of its errors must fall among the (at least 23) bits in
/// which those two differ.
pub const CANDIDATE_MARGIN: u32 = 4;

/// Policy for gating data unit routing on NID integrity.
///
/// Controls whether the receiver accepts or rejects NIDs that fail
/// integrity checks: BCH, the candidate match, or the channel's NAC.
/// Serialized as `strict` or `permissive` (investigation manifests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NidIntegrityPolicy {
    /// Reject NIDs that fail integrity checks. The receiver skips the
    /// data unit and waits for the next frame sync.
    #[default]
    Strict,
    /// Accept NIDs that fail BCH with a warning log, and do not lock to
    /// a NAC (no NAC gate, no candidate decoding). Useful for
    /// development and debugging noisy channels.
    Permissive,
}

/// Data Unit Identifier — identifies the type of P25 data unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataUnit {
    /// Voice header data unit (HDU), DUID = 0x0.
    VoiceHeader,
    /// Trunking signaling data unit (TSDU), DUID = 0x7.
    TrunkingSignaling,
    /// Voice simple terminator (TDU), DUID = 0x3.
    VoiceSimpleTerminator,
    /// Voice LC terminator (TDULC), DUID = 0xF.
    VoiceLcTerminator,
    /// Voice LC frame group 1 (LDU1), DUID = 0x5.
    VoiceLcFrameGroup,
    /// Voice CC frame group 2 (LDU2), DUID = 0xA.
    VoiceCcFrameGroup,
    /// Packet data unit, DUID = 0xC.
    DataPacket,
    /// Unrecognized DUID value.
    Unknown(u8),
}

impl DataUnit {
    /// Decode a 4-bit DUID value.
    pub fn from_bits(bits: u8) -> Self {
        match bits & 0x0F {
            0x0 => Self::VoiceHeader,
            0x3 => Self::VoiceSimpleTerminator,
            0x5 => Self::VoiceLcFrameGroup,
            0x7 => Self::TrunkingSignaling,
            0xA => Self::VoiceCcFrameGroup,
            0xC => Self::DataPacket,
            0xF => Self::VoiceLcTerminator,
            other => Self::Unknown(other),
        }
    }

    /// Return the raw 4-bit DUID value.
    pub fn to_bits(self) -> u8 {
        match self {
            Self::VoiceHeader => 0x0,
            Self::VoiceSimpleTerminator => 0x3,
            Self::VoiceLcFrameGroup => 0x5,
            Self::TrunkingSignaling => 0x7,
            Self::VoiceCcFrameGroup => 0xA,
            Self::DataPacket => 0xC,
            Self::VoiceLcTerminator => 0xF,
            Self::Unknown(v) => v,
        }
    }

    /// Whether this data unit is a trunking signaling data unit (TSDU).
    pub fn is_trunking_signaling(self) -> bool {
        matches!(self, Self::TrunkingSignaling)
    }

    /// The NID's P bit for this data unit, per TIA-102.BAAA-B §7.5.1
    /// Table 18: 0 for HDU, TDU, PDU and TDULC, 1 for LDU1 and LDU2.
    ///
    /// `None` for the DUIDs Table 18 leaves to other documents (TSDU and
    /// the reserved values). The P bit is a fixed value per DUID, not a
    /// parity over the word.
    pub fn p_bit(self) -> Option<bool> {
        match self {
            Self::VoiceHeader
            | Self::VoiceSimpleTerminator
            | Self::DataPacket
            | Self::VoiceLcTerminator => Some(false),
            Self::VoiceLcFrameGroup | Self::VoiceCcFrameGroup => Some(true),
            Self::TrunkingSignaling | Self::Unknown(_) => None,
        }
    }

    /// Whether this data unit can follow an LDU inside a voice call:
    /// LDU1, LDU2, TDU or TDULC.
    pub fn continues_call(self) -> bool {
        matches!(
            self,
            Self::VoiceLcFrameGroup
                | Self::VoiceCcFrameGroup
                | Self::VoiceSimpleTerminator
                | Self::VoiceLcTerminator
        )
    }

    /// Whether this data unit belongs to a voice call: HDU, LDU1, LDU2,
    /// TDU or TDULC.
    pub fn is_voice(self) -> bool {
        matches!(self, Self::VoiceHeader) || self.continues_call()
    }
}

/// Decoded Network Identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkId {
    /// Network Access Code (12 bits).
    pub access_code: Nac,
    /// Data unit type.
    pub data_unit: DataUnit,
    /// Whether the NID decoded: BCH corrected it, or it matched one of
    /// the channel's candidate NIDs. When `false`, the NAC and DUID are
    /// the received bits as they are.
    pub integrity_ok: bool,
}

/// A 64-bit NID word as received: the BCH(63,16,23) codeword in bits
/// 63-1 and the P bit in bit 0. The first transmitted bit is the most
/// significant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NidWord(u64);

impl NidWord {
    /// Assemble the word from the 32 NID dibits, first received first.
    pub fn from_dibits(dibits: &[Dibit]) -> Result<Self, P25Error> {
        if dibits.len() != NID_DIBITS {
            return Err(P25Error::NidDecode {
                reason: format!("expected {} dibits, got {}", NID_DIBITS, dibits.len()),
            });
        }
        let word = dibits
            .iter()
            .fold(0u64, |word, dibit| (word << 2) | u64::from(dibit.bits()));
        Ok(Self(word))
    }

    /// The word transmitted for `access_code` and `data_unit`, with the
    /// Table 18 P bit (0 where Table 18 defines none).
    pub fn encode(access_code: Nac, data_unit: DataUnit) -> Self {
        let data = (access_code.value() << 4) | u16::from(data_unit.to_bits() & 0x0F);
        let p_bit = u64::from(data_unit.p_bit().unwrap_or(false));
        Self((bch::encode(data) << 1) | p_bit)
    }

    /// The raw 64-bit word.
    pub fn value(self) -> u64 {
        self.0
    }

    /// Number of bits in which this word differs from the word
    /// transmitted for `access_code` and `data_unit`. The P bit counts
    /// only for a data unit Table 18 gives one.
    pub fn distance(self, access_code: Nac, data_unit: DataUnit) -> u32 {
        self.distance_to(Self::encode(access_code, data_unit), data_unit)
    }

    /// Number of bits in which this word differs from `transmitted`, the
    /// word for `data_unit`; the P bit counts as in [`distance`](Self::distance).
    fn distance_to(self, transmitted: NidWord, data_unit: DataUnit) -> u32 {
        let mut differences = self.0 ^ transmitted.0;
        if data_unit.p_bit().is_none() {
            differences &= !P_BIT_MASK;
        }
        differences.count_ones()
    }

    /// Decode with BCH(63,16,23), correcting up to 11 bit errors in bits
    /// 63-1. The P bit is not used. If BCH fails, the NAC and DUID are
    /// the received bits and `integrity_ok` is `false`.
    pub fn decode(self) -> NetworkId {
        let Some(result) = bch::decode(self.0 >> 1) else {
            let nac_bits = ((self.0 >> 52) & 0x0FFF) as u16;
            let duid_bits = ((self.0 >> 48) & 0x0F) as u8;
            tracing::trace!(
                nac = format_args!("0x{nac_bits:03X}"),
                duid = duid_bits,
                "BCH correction failed, NID uncorrectable"
            );
            return NetworkId {
                access_code: Nac::new(nac_bits),
                data_unit: DataUnit::from_bits(duid_bits),
                integrity_ok: false,
            };
        };
        let data = bch::extract_data(result.corrected);
        let data_unit = DataUnit::from_bits((data & 0x0F) as u8);
        let p_bit_ok = data_unit
            .p_bit()
            .is_none_or(|p_bit| p_bit == (self.0 & P_BIT_MASK == 1));
        if result.errors_corrected > 0 || !p_bit_ok {
            tracing::debug!(
                errors_corrected = result.errors_corrected,
                p_bit_ok,
                "BCH corrected NID bit errors"
            );
        }
        NetworkId {
            access_code: Nac::new(data >> 4),
            data_unit,
            integrity_ok: true,
        }
    }
}

/// Decode a NID from 32 data dibits with BCH error correction.
///
/// See [`NidWord::decode`]. Fails only if `dibits` is not 32 long.
pub fn decode_nid(dibits: &[Dibit]) -> Result<NetworkId, P25Error> {
    Ok(NidWord::from_dibits(dibits)?.decode())
}

/// The NIDs a voice call on a channel locked to one NAC can carry, for
/// decoding words BCH cannot correct (#157).
///
/// After an LDU, the next data unit is an LDU1, LDU2, TDU or TDULC with
/// the channel's NAC. [`decode`](Self::decode) takes the nearest of those
/// four (the P bit included) if it is within [`MAX_CANDIDATE_DISTANCE`]
/// bits, every other codeword with the NAC, for all 16 DUIDs, is at
/// least [`CANDIDATE_MARGIN`] bits further away, and no codeword with
/// another NAC is nearer. A tie with another NAC goes to the locked one:
/// on a locked channel another system's NID is far less likely.
///
/// Requiring the [`CANDIDATE_MARGIN`] against every NAC as well would
/// make the decoder all but useless: some one of the 65,536 codewords is
/// nearly always within 17 bits of a word with 14 errors. Recovery at 12
/// errors would fall to 47%, and from 14 errors to none.
///
/// Recovery of call NIDs that BCH cannot correct, in a Monte Carlo of
/// 4,000 per error count: 100% with 12 errors, 98.9% with 13, 93.6% with
/// 14, 73.7% with 15 and 33.2% with 16.
///
/// False accepts:
/// - A random word (noise after a false or coasted sync) is accepted
///   with probability about 8e-5 (8 of 100,000). On a locked channel BCH
///   alone, which corrects up to 11 bits towards any of the 65,536
///   codewords, accepted 5.5e-3 of random words; the NAC gate takes that
///   to 1.3e-6.
/// - A transmitted NID is taken for the wrong DUID only if at least 14
///   of its errors fall among the bits where two codewords differ: none
///   of 4,000 per error count from 12 to 20.
/// - A word strictly nearer another NAC's codeword is never accepted. The
///   4,004 other-NAC call NIDs within 24 bits of one of ours, sent with 12
///   to 16 errors that BCH cannot correct, were accepted 15 times in
///   192,000 (8e-5), against 6e-4 without the other-NAC check; with 17 to
///   20 errors about 2e-4, words by then as near our call NID as their
///   own. A call NID read one dibit early or late (its own bits shifted,
///   which the cyclic code makes another NAC's codeword) was accepted at
///   most 1e-4 of the time, with 14 to 16 errors.
///
/// Use it only on a voice channel, once a NAC is locked: on a control
/// channel any data unit can follow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NidCandidates {
    access_code: Nac,
    /// The BCH codeword of each data bit alone, bit 0 (the DUID's least
    /// significant) first. The code is linear: any codeword is the XOR
    /// of those of its set data bits.
    basis: [u64; NID_DATA_BITS],
}

impl NidCandidates {
    /// The candidate words for `access_code`.
    pub fn new(access_code: Nac) -> Self {
        let basis = std::array::from_fn(|bit| bch::encode(1 << bit));
        Self { access_code, basis }
    }

    /// The NAC the candidates carry.
    pub fn access_code(&self) -> Nac {
        self.access_code
    }

    /// The NID that `received` most likely is, if it is close enough to
    /// one call NID and far enough from every other codeword.
    pub fn decode(&self, received: NidWord) -> Option<NetworkId> {
        let (best_unit, best) = CALL_UNITS
            .iter()
            .map(|&data_unit| (data_unit, self.distance(received, data_unit)))
            .min_by_key(|&(_, distance)| distance)?;
        let runner_up = self.nearest_other_unit(received, best_unit);
        let accepted = best <= MAX_CANDIDATE_DISTANCE
            && runner_up >= best + CANDIDATE_MARGIN
            && self.nearest_other_nac(received) >= best;
        tracing::debug!(
            word = format_args!("{:016X}", received.0),
            nac = %self.access_code,
            duid = ?best_unit,
            distance = best,
            runner_up,
            accepted,
            "NID candidate match"
        );
        accepted.then_some(NetworkId {
            access_code: self.access_code,
            data_unit: best_unit,
            integrity_ok: true,
        })
    }

    /// Distance from `received` to the `data_unit` word with the NAC.
    fn distance(&self, received: NidWord, data_unit: DataUnit) -> u32 {
        received.distance_to(self.word(data_unit), data_unit)
    }

    /// The word transmitted for `data_unit` with the NAC, as
    /// [`NidWord::encode`] gives it.
    fn word(&self, data_unit: DataUnit) -> NidWord {
        let data = (self.access_code.value() << 4) | u16::from(data_unit.to_bits() & 0x0F);
        let p_bit = u64::from(data_unit.p_bit().unwrap_or(false));
        NidWord((self.codeword(data) << 1) | p_bit)
    }

    /// The 63-bit BCH codeword of 16 data bits: the XOR of the basis
    /// codewords of its set bits.
    fn codeword(&self, data: u16) -> u64 {
        (0..NID_DATA_BITS)
            .filter(|bit| data >> bit & 1 == 1)
            .fold(0, |codeword, bit| codeword ^ self.basis[bit])
    }

    /// Distance from `received` to the nearest codeword with the NAC
    /// other than the `data_unit` one.
    fn nearest_other_unit(&self, received: NidWord, data_unit: DataUnit) -> u32 {
        (0..DUID_VALUES as u8)
            .map(DataUnit::from_bits)
            .filter(|&other| other != data_unit)
            .map(|other| self.distance(received, other))
            .min()
            .unwrap_or(u32::MAX)
    }

    /// Distance from `received` to the nearest codeword with any NAC but
    /// this one, the P bit counted as in [`NidWord::distance`].
    ///
    /// Walks all 65,536 codewords in Gray code order, so each step flips
    /// one data bit and costs one XOR with its basis codeword: tens of
    /// microseconds, only for NIDs that BCH could not correct.
    fn nearest_other_nac(&self, received: NidWord) -> u32 {
        let received_p_bit = received.0 & P_BIT_MASK == 1;
        let p_bit_errors: [u32; DUID_VALUES] = std::array::from_fn(|duid| {
            let p_bit = DataUnit::from_bits(duid as u8).p_bit();
            u32::from(p_bit.is_some_and(|p_bit| p_bit != received_p_bit))
        });
        let own_nac = self.access_code.value();
        let mut data = 0u16;
        let mut codeword = 0u64;
        let mut nearest = u32::MAX;
        for step in 0..=u16::MAX {
            if step > 0 {
                let bit = step.trailing_zeros() as usize;
                data ^= 1 << bit;
                codeword ^= self.basis[bit];
            }
            if data >> 4 != own_nac {
                let distance = ((received.0 >> 1) ^ codeword).count_ones()
                    + p_bit_errors[usize::from(data & 0x0F)];
                nearest = nearest.min(distance);
            }
        }
        nearest
    }
}

/// Helpers for tests of NID decoding, here and in the receiver.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::SmallRng;

    /// A random pattern of exactly `weight` set bits among the 64.
    pub(crate) fn random_errors(rng: &mut SmallRng, weight: usize) -> u64 {
        rand::seq::index::sample(rng, 64, weight)
            .iter()
            .fold(0u64, |pattern, bit| pattern | 1u64 << bit)
    }

    /// The first random word, from a generator seeded with `errors`, with
    /// exactly `errors` bit errors from the `access_code`/`data_unit`
    /// word, that BCH cannot correct and that `wanted` accepts.
    fn find_word(
        access_code: Nac,
        data_unit: DataUnit,
        errors: usize,
        wanted: impl Fn(NidWord) -> bool,
    ) -> NidWord {
        let transmitted = NidWord::encode(access_code, data_unit).value();
        let mut rng = SmallRng::seed_from_u64(errors as u64);
        std::iter::repeat_with(|| NidWord(transmitted ^ random_errors(&mut rng, errors)))
            .find(|&received| !received.decode().integrity_ok && wanted(received))
            .expect("repeat_with never ends")
    }

    /// A word with exactly `errors` bit errors from the `access_code`/
    /// `data_unit` word, that BCH cannot correct, and whose nearest other
    /// codeword with the NAC is at least `min_other` bits away.
    pub(crate) fn uncorrectable_word(
        access_code: Nac,
        data_unit: DataUnit,
        errors: usize,
        min_other: u32,
    ) -> NidWord {
        let candidates = NidCandidates::new(access_code);
        find_word(access_code, data_unit, errors, |received| {
            candidates.nearest_other_unit(received, data_unit) >= min_other
        })
    }

    /// A word with exactly `errors` bit errors from the `access_code`/
    /// `data_unit` word, that BCH cannot correct but whose every other
    /// codeword is far enough away for the candidates to recover it.
    pub(crate) fn recoverable_word(
        access_code: Nac,
        data_unit: DataUnit,
        errors: usize,
    ) -> NidWord {
        let candidates = NidCandidates::new(access_code);
        let errors_u32 = errors as u32;
        find_word(access_code, data_unit, errors, |received| {
            candidates.nearest_other_unit(received, data_unit) >= errors_u32 + CANDIDATE_MARGIN
                && candidates.nearest_other_nac(received) >= errors_u32
        })
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{random_errors, recoverable_word, uncorrectable_word};
    use super::*;
    use rand::rngs::SmallRng;
    use rand::{Rng, SeedableRng};

    /// The NAC of the gold samples' system (SRRCS).
    fn test_nac() -> Nac {
        Nac::new(0x5FC)
    }

    /// Build 32 dibits from a 64-bit word.
    fn u64_to_dibits(word: u64) -> Vec<Dibit> {
        (0..32)
            .map(|i| {
                let shift = 62 - i * 2;
                Dibit::new(((word >> shift) & 0x03) as u8)
            })
            .collect()
    }

    /// Build NID dibits with the given NAC and DUID, as transmitted.
    fn nid_dibits(nac: u16, duid: u8) -> Vec<Dibit> {
        u64_to_dibits(NidWord::encode(Nac::new(nac), DataUnit::from_bits(duid)).value())
    }

    /// The `data_unit` word moved `steps` bits towards the `towards` word,
    /// flipping the bits in which they differ from the most significant.
    fn word_between(data_unit: DataUnit, towards: DataUnit, steps: usize) -> NidWord {
        let from = NidWord::encode(test_nac(), data_unit).value();
        let to = NidWord::encode(test_nac(), towards).value();
        let differences = (0..64u32)
            .rev()
            .filter(|bit| (from ^ to) >> bit & 1 == 1)
            .take(steps);
        NidWord(differences.fold(from, |word, bit| word ^ 1u64 << bit))
    }

    #[test]
    fn decode_tsdu_duid() {
        let nid = decode_nid(&nid_dibits(0x293, 0x7)).unwrap();

        assert_eq!(nid.access_code, Nac::new(0x293));
        assert!(nid.data_unit.is_trunking_signaling());
        assert!(nid.integrity_ok);
    }

    #[test]
    fn all_duid_values_parse() {
        let known_duids: [(u8, DataUnit); 7] = [
            (0x0, DataUnit::VoiceHeader),
            (0x3, DataUnit::VoiceSimpleTerminator),
            (0x5, DataUnit::VoiceLcFrameGroup),
            (0x7, DataUnit::TrunkingSignaling),
            (0xA, DataUnit::VoiceCcFrameGroup),
            (0xC, DataUnit::DataPacket),
            (0xF, DataUnit::VoiceLcTerminator),
        ];

        for (bits, expected) in &known_duids {
            let du = DataUnit::from_bits(*bits);
            assert_eq!(du, *expected, "DUID 0x{bits:X}");
            assert_eq!(du.to_bits(), *bits);
        }
    }

    #[test]
    fn unknown_duid_preserved() {
        let du = DataUnit::from_bits(0x1);
        assert_eq!(du, DataUnit::Unknown(0x1));
        assert_eq!(du.to_bits(), 0x1);
        assert!(!du.is_trunking_signaling());
        assert!(!du.is_voice());
    }

    #[test]
    fn p_bit_follows_table_18() {
        let table_18 = [
            (0x0, Some(false)),
            (0x3, Some(false)),
            (0x5, Some(true)),
            (0xA, Some(true)),
            (0xC, Some(false)),
            (0xF, Some(false)),
        ];
        for (duid, p_bit) in table_18 {
            assert_eq!(DataUnit::from_bits(duid).p_bit(), p_bit, "DUID 0x{duid:X}");
        }
        for duid in [0x1, 0x2, 0x4, 0x6, 0x7, 0x8, 0x9, 0xB, 0xD, 0xE] {
            assert_eq!(DataUnit::from_bits(duid).p_bit(), None, "DUID 0x{duid:X}");
        }
    }

    #[test]
    fn encode_sets_the_table_18_p_bit_not_parity() {
        let ldu1 = NidWord::encode(test_nac(), DataUnit::VoiceLcFrameGroup).value();
        let tdulc = NidWord::encode(test_nac(), DataUnit::VoiceLcTerminator).value();
        let tsdu = NidWord::encode(test_nac(), DataUnit::TrunkingSignaling).value();

        assert_eq!(ldu1 & 1, 1);
        assert_eq!(tdulc & 1, 0);
        assert_eq!(tsdu & 1, 0, "no Table 18 value: 0");
        assert_eq!(ldu1 >> 1, crate::p25::bch::encode(0x5FC5));
    }

    #[test]
    fn encode_round_trips_through_decode_for_every_duid() {
        for nac in [0x000, 0x293, 0x5FC, 0xFFF] {
            for duid in 0..16 {
                let data_unit = DataUnit::from_bits(duid);
                let nid = NidWord::encode(Nac::new(nac), data_unit).decode();
                assert_eq!(nid.access_code, Nac::new(nac));
                assert_eq!(nid.data_unit, data_unit);
                assert!(nid.integrity_ok);
            }
        }
    }

    #[test]
    fn special_nac_values() {
        for nac_val in [0x293u16, NAC_RECEIVE_ANY, NAC_REPEAT_ANY] {
            let nid = decode_nid(&nid_dibits(nac_val, 0x7)).unwrap();
            assert_eq!(nid.access_code.value(), nac_val);
        }
    }

    #[test]
    fn bch_corrects_single_bit_error() {
        let mut dibits = nid_dibits(0x293, 0x7);

        // Flip one bit — BCH should correct it.
        let flipped = dibits[15].bits() ^ 0x01;
        dibits[15] = Dibit::new(flipped);

        let nid = decode_nid(&dibits).unwrap();
        assert!(nid.integrity_ok, "BCH should correct single-bit error");
        assert_eq!(nid.access_code, Nac::new(0x293));
        assert!(nid.data_unit.is_trunking_signaling());
    }

    #[test]
    fn wrong_p_bit_does_not_fail_bch() {
        let word = NidWord::encode(test_nac(), DataUnit::VoiceLcFrameGroup).value() ^ P_BIT_MASK;

        let nid = NidWord(word).decode();

        assert!(nid.integrity_ok);
        assert_eq!(nid.data_unit, DataUnit::VoiceLcFrameGroup);
        assert_eq!(
            NidWord(word).distance(test_nac(), DataUnit::VoiceLcFrameGroup),
            1
        );
    }

    #[test]
    fn distance_counts_the_p_bit_only_where_table_18_defines_it() {
        let tsdu = NidWord::encode(test_nac(), DataUnit::TrunkingSignaling).value();

        let flipped = NidWord(tsdu ^ P_BIT_MASK);

        assert_eq!(flipped.distance(test_nac(), DataUnit::TrunkingSignaling), 0);
        assert_eq!(
            NidWord(tsdu ^ 0b110).distance(test_nac(), DataUnit::TrunkingSignaling),
            2
        );
    }

    #[test]
    fn bch_rejects_uncorrectable_errors() {
        let mut dibits = nid_dibits(0x293, 0x7);

        // Flip 12 bits (exceeds BCH correction capability of 11).
        for dibit in &mut dibits[16..22] {
            *dibit = Dibit::new(dibit.bits() ^ 0x03);
        }

        let nid = decode_nid(&dibits).unwrap();
        assert!(!nid.integrity_ok, "12 errors should exceed BCH capability");
    }

    #[test]
    fn wrong_dibit_count_returns_error() {
        let short: Vec<Dibit> = (0..20).map(|_| Dibit::new(0)).collect();
        let result = decode_nid(&short);
        assert!(result.is_err());
    }

    #[test]
    fn from_dibits_puts_the_first_dibit_in_the_top_bits() {
        let original: u64 = 0xA293_7000_0000_0001;
        let word = NidWord::from_dibits(&u64_to_dibits(original)).unwrap();
        assert_eq!(word.value(), original);
    }

    #[test]
    fn nac_extraction_all_bits() {
        // NAC = 0xFFF (all 12 bits set)
        let nid = decode_nid(&nid_dibits(0xFFF, 0x0)).unwrap();
        assert_eq!(nid.access_code.value(), 0x0FFF);
    }

    #[test]
    fn candidates_accept_every_exact_call_word() {
        let candidates = NidCandidates::new(test_nac());
        for data_unit in CALL_UNITS {
            let nid = candidates
                .decode(NidWord::encode(test_nac(), data_unit))
                .unwrap();
            assert_eq!(nid.data_unit, data_unit);
            assert_eq!(nid.access_code, test_nac());
            assert!(nid.integrity_ok);
        }
    }

    #[test]
    fn candidates_never_return_a_header_or_tsdu() {
        let candidates = NidCandidates::new(test_nac());
        for data_unit in [DataUnit::VoiceHeader, DataUnit::TrunkingSignaling] {
            let received = NidWord::encode(test_nac(), data_unit);
            assert_eq!(candidates.decode(received), None, "{data_unit:?}");
        }
    }

    #[test]
    fn candidates_recover_call_nids_just_beyond_the_bch_radius() {
        let candidates = NidCandidates::new(test_nac());
        for data_unit in CALL_UNITS {
            for errors in 12..=MAX_CANDIDATE_DISTANCE as usize {
                let received = recoverable_word(test_nac(), data_unit, errors);

                let nid = candidates.decode(received);

                assert_eq!(
                    nid.map(|nid| nid.data_unit),
                    Some(data_unit),
                    "{data_unit:?} with {errors} errors"
                );
            }
        }
    }

    #[test]
    fn candidates_reject_words_beyond_the_maximum_distance() {
        let candidates = NidCandidates::new(test_nac());
        for errors in [MAX_CANDIDATE_DISTANCE as usize + 1, 20, 24] {
            let ldu1 = DataUnit::VoiceLcFrameGroup;
            let received = uncorrectable_word(test_nac(), ldu1, errors, errors as u32);
            assert_eq!(candidates.decode(received), None, "{errors} errors");
        }
    }

    #[test]
    fn candidates_need_the_margin_over_the_runner_up() {
        let candidates = NidCandidates::new(test_nac());
        let ldu1 = DataUnit::VoiceLcFrameGroup;
        let ldu2 = DataUnit::VoiceCcFrameGroup;
        // LDU1 and LDU2 differ in 32 bits: 14 steps leave 14 and 18.
        let margin_met = word_between(ldu1, ldu2, 14);
        assert_eq!(margin_met.distance(test_nac(), ldu2), 18);
        assert!(candidates.nearest_other_unit(margin_met, ldu1) >= 18);
        assert!(candidates.nearest_other_nac(margin_met) >= 14);

        assert_eq!(
            candidates.decode(margin_met).map(|nid| nid.data_unit),
            Some(ldu1)
        );
        // 15 and 17, then 16 and 16: too close to call.
        assert_eq!(candidates.decode(word_between(ldu1, ldu2, 15)), None);
        assert_eq!(candidates.decode(word_between(ldu1, ldu2, 16)), None);
    }

    #[test]
    fn candidates_rarely_accept_random_words() {
        let candidates = NidCandidates::new(test_nac());
        let mut rng = SmallRng::seed_from_u64(157);

        let accepted = (0..20_000)
            .filter(|_| candidates.decode(NidWord(rng.random())).is_some())
            .count();

        // About 1.4e-4 of random words, so about 3 expected.
        assert!(accepted <= 10, "{accepted} of 20000 random words accepted");
    }

    #[test]
    fn candidates_reject_a_word_nearer_another_nacs_codeword() {
        // 12 bits from NAC 0x177's LDU1, 13 from 0x5FC's, and more than 11
        // from every codeword, so BCH fails (#157 review).
        let candidates = NidCandidates::new(test_nac());
        let received = NidWord(0x5F75_4835_83F6_2595);
        let ldu1 = DataUnit::VoiceLcFrameGroup;
        assert!(!received.decode().integrity_ok);
        assert_eq!(received.distance(Nac::new(0x177), ldu1), 12);
        assert_eq!(received.distance(test_nac(), ldu1), 13);
        assert!(candidates.nearest_other_unit(received, ldu1) >= 13 + CANDIDATE_MARGIN);

        assert_eq!(candidates.nearest_other_nac(received), 12);
        assert_eq!(candidates.decode(received), None);
    }

    #[test]
    fn candidates_accept_the_same_word_one_bit_nearer_the_call_nid() {
        // The word above with one of its errors towards 0x177 undone: now
        // 12 bits from 0x5FC's LDU1 and 13 from 0x177's.
        let candidates = NidCandidates::new(test_nac());
        let ldu1 = DataUnit::VoiceLcFrameGroup;
        let received = 0x5F75_4835_83F6_2595u64;
        let own = NidWord::encode(test_nac(), ldu1).value();
        let other = NidWord::encode(Nac::new(0x177), ldu1).value();
        let towards_other = (received ^ own) & !(received ^ other);
        let nearer = NidWord(received ^ (towards_other & towards_other.wrapping_neg()));
        assert_eq!(nearer.distance(test_nac(), ldu1), 12);
        assert_eq!(nearer.distance(Nac::new(0x177), ldu1), 13);
        assert!(!nearer.decode().integrity_ok);

        let nid = candidates.decode(nearer);

        assert_eq!(nid.map(|nid| nid.data_unit), Some(ldu1));
    }

    #[test]
    fn candidates_give_a_tie_with_another_nac_to_the_locked_nac() {
        let candidates = NidCandidates::new(test_nac());
        let ldu1 = DataUnit::VoiceLcFrameGroup;
        let own = NidWord::encode(test_nac(), ldu1).value();
        let mut rng = SmallRng::seed_from_u64(177);
        let tie = std::iter::repeat_with(|| NidWord(own ^ random_errors(&mut rng, 14)))
            .find(|&word| {
                !word.decode().integrity_ok
                    && candidates.nearest_other_unit(word, ldu1) >= 14 + CANDIDATE_MARGIN
                    && candidates.nearest_other_nac(word) == 14
            })
            .unwrap();

        let nid = candidates.decode(tie);

        assert_eq!(nid.map(|nid| nid.data_unit), Some(ldu1));
    }

    #[test]
    fn basis_codewords_sum_to_the_bch_encoding() {
        let candidates = NidCandidates::new(test_nac());
        let mut rng = SmallRng::seed_from_u64(16);
        for _ in 0..200 {
            let data: u16 = rng.random();
            assert_eq!(
                candidates.codeword(data),
                bch::encode(data),
                "data 0x{data:04X}"
            );
        }
        for duid in 0..16 {
            let data_unit = DataUnit::from_bits(duid);
            assert_eq!(
                candidates.word(data_unit),
                NidWord::encode(test_nac(), data_unit)
            );
        }
    }

    #[test]
    fn nearest_other_nac_finds_an_exact_codeword_and_skips_its_own() {
        let candidates = NidCandidates::new(test_nac());
        for (nac, duid) in [(0x293, 0x5), (0x000, 0x0), (0xFFF, 0xF), (0x5FB, 0x7)] {
            let word = NidWord::encode(Nac::new(nac), DataUnit::from_bits(duid));
            assert_eq!(candidates.nearest_other_nac(word), 0, "0x{nac:03X}/{duid}");
        }
        let own = NidWord::encode(test_nac(), DataUnit::VoiceLcFrameGroup);
        assert!(
            candidates.nearest_other_nac(own) >= 23,
            "BCH minimum distance"
        );
    }

    #[test]
    fn candidates_only_carry_their_own_nac() {
        let candidates = NidCandidates::new(test_nac());
        let other_nac = NidWord::encode(Nac::new(0x293), DataUnit::VoiceLcFrameGroup);

        assert_eq!(candidates.access_code(), test_nac());
        assert_eq!(candidates.decode(other_nac), None);
    }
}
