//! Data unit receiver state machine.
//!
//! Consumes data dibits (after status symbol removal) and decodes
//! P25 data units: TSDU (trunking signaling), LDU1/LDU2 (voice),
//! and terminator frames.

use crate::p25::consts::{CODING_DIBITS, NID_DIBITS, TSBK_DIBITS};
use crate::p25::error::P25Error;
use crate::p25::interleave;
use crate::p25::nid::{
    DataUnit, NAC_RECEIVE_ANY, NAC_REPEAT_ANY, NetworkId, NidCandidates, NidIntegrityPolicy,
    NidWord,
};
use crate::p25::soft::SoftDibit;
use crate::p25::trellis;
use crate::p25::tsbk::{self, Tsbk};
use crate::p25::types::{Dibit, Nac};
use crate::p25::voice::control::LinkControlFields;
use crate::p25::voice::crypto::CryptoControlFields;
use crate::p25::voice::frame::{VoiceDecoding, VoiceFrame};
use crate::p25::voice::frame_group::{FrameGroupEvent, FrameGroupReceiver, FrameGroupType};
use crate::p25::voice::header::{VoiceHeaderFields, VoiceHeaderReceiver};
use crate::p25::voice::terminator::VoiceLcTerminatorReceiver;

/// Events produced by the data unit receiver.
#[derive(Debug)]
pub enum ReceiverEvent {
    /// A NID was successfully decoded.
    Nid(NetworkId),
    /// A TSBK was successfully decoded and CRC-verified.
    Tsbk(Tsbk),
    /// A decoded IMBE voice frame.
    VoiceFrame(VoiceFrame),
    /// A decoded Link Control word (from LDU1).
    LinkControl(LinkControlFields),
    /// A decoded Crypto Control word (from LDU2).
    CryptoControl(CryptoControlFields),
    /// A decoded voice header (from HDU).
    VoiceHeader(VoiceHeaderFields),
    /// A 16-bit low-speed data fragment from a voice frame group.
    DataFragment(u16),
    /// A decode error occurred (logged, not fatal).
    Error(P25Error),
}

/// Most bit errors, the P bit included, that a NID may carry and still
/// settle what the channel is (#157).
///
/// BCH brings a random word to within 4 bits of some codeword with
/// probability 4.5e-9 (2^16 x the sum of C(63,k) for k <= 4, over
/// 2^63), against 5.5e-3 within its full 11, so a miscorrection does
/// not lock a wrong NAC.
const CHANNEL_NID_MAX_BIT_ERRORS: u32 = 4;

/// What the receiver has learned about its channel from its first clean
/// NID (see [`CHANNEL_NID_MAX_BIT_ERRORS`]). Kept across data units and
/// only used with the strict policy (#157).
#[derive(Debug)]
enum ChannelKind {
    /// No clean voice or TSDU NID yet: NIDs are decoded with BCH alone.
    Unknown,
    /// A voice channel locked to the NAC of its first clean voice NID. A
    /// decoded NID with another NAC is rejected, and a NID that BCH
    /// cannot correct is matched against the call NIDs with that NAC.
    Voice(NidCandidates),
    /// A control channel (its first clean NID was a TSDU): NIDs are
    /// decoded with BCH alone, for good.
    Control,
}

/// Internal state of the data unit receiver.
#[derive(Debug)]
enum State {
    /// Collecting NID dibits after frame sync.
    CollectNid,
    /// Collecting coded TSBK dibits (98 per block).
    CollectTsbk,
    /// Decoding an LDU1 (link control) frame group.
    DecodeLcFrameGroup,
    /// Decoding an LDU2 (crypto control) frame group.
    DecodeCcFrameGroup,
    /// Decoding a voice header (HDU).
    DecodeHeader,
    /// Decoding a voice LC terminator (TDULC).
    DecodeLcTerminator,
    /// Skipping non-TSDU data unit until next sync.
    Skip,
}

/// Receives data dibits and decodes P25 data units.
///
/// After frame sync is detected externally, the caller feeds data
/// symbols (with status symbols already removed) into this receiver,
/// each with its soft level.
/// It collects the NID, dispatches based on DUID, and decodes TSDU
/// (trunking signaling), LDU1/LDU2 (voice), and terminator data units.
pub struct DataUnitReceiver {
    state: State,
    /// Symbols collected in the current phase: a NID, or one coded TSBK
    /// block, the longer of the two.
    buffer: [SoftDibit; CODING_DIBITS],
    /// How many dibits of `buffer` the current phase has collected.
    buffered: usize,
    /// Dibits the current phase collects: [`NID_DIBITS`] or
    /// [`CODING_DIBITS`].
    target: usize,
    /// The NID from the current data unit.
    current_nid: Option<NetworkId>,
    /// Frame group receiver for LDU1/LDU2 voice data units.
    frame_group: Option<FrameGroupReceiver>,
    /// Voice header receiver for HDU data units.
    header_receiver: Option<VoiceHeaderReceiver>,
    /// Voice LC terminator receiver for TDULC data units.
    terminator_receiver: Option<VoiceLcTerminatorReceiver>,
    /// Policy for accepting/rejecting NIDs with failed integrity checks.
    integrity_policy: NidIntegrityPolicy,
    /// Voice channel (with its NAC) or control channel, once known.
    channel: ChannelKind,
    /// How voice frames are decoded: soft or hard decisions.
    voice_decoding: VoiceDecoding,
}

impl DataUnitReceiver {
    /// Create a new receiver with the given NID integrity policy.
    pub fn new(integrity_policy: NidIntegrityPolicy) -> Self {
        Self {
            state: State::CollectNid,
            buffer: [SoftDibit::hard(Dibit::new(0)); CODING_DIBITS],
            buffered: 0,
            target: NID_DIBITS,
            current_nid: None,
            frame_group: None,
            header_receiver: None,
            terminator_receiver: None,
            integrity_policy,
            channel: ChannelKind::Unknown,
            voice_decoding: VoiceDecoding::default(),
        }
    }

    /// This receiver, decoding voice frames as `decoding` says (hard
    /// decisions unless told otherwise).
    pub fn with_voice_decoding(self, decoding: VoiceDecoding) -> Self {
        Self {
            voice_decoding: decoding,
            ..self
        }
    }

    /// Reset the receiver to await a new NID after frame sync. What it has
    /// learned about the channel (its NAC) is kept.
    pub fn reset(&mut self) {
        self.state = State::CollectNid;
        self.buffered = 0;
        self.target = NID_DIBITS;
        self.current_nid = None;
        self.frame_group = None;
        self.header_receiver = None;
        self.terminator_receiver = None;
    }

    /// Feed one data symbol into the receiver.
    ///
    /// Returns an event when a NID, TSBK, voice frame, or other
    /// component is decoded. Returns `None` when more dibits are needed.
    pub fn feed(&mut self, symbol: SoftDibit) -> Option<ReceiverEvent> {
        match self.state {
            State::CollectNid | State::CollectTsbk => self.feed_collect(symbol),
            State::DecodeLcFrameGroup | State::DecodeCcFrameGroup => self.feed_frame_group(symbol),
            State::DecodeHeader => self.feed_header(symbol.dibit()),
            State::DecodeLcTerminator => self.feed_terminator(symbol.dibit()),
            // Discard dibits until externally reset via reset().
            State::Skip => None,
        }
    }

    /// Add `symbol` to the NID or TSBK block being collected, and decode
    /// it once it has its `target` dibits.
    fn feed_collect(&mut self, symbol: SoftDibit) -> Option<ReceiverEvent> {
        // In bounds: `buffered` is below `target`, at most CODING_DIBITS,
        // since it restarts at 0 on reaching it.
        self.buffer[self.buffered] = symbol;
        self.buffered += 1;
        if self.buffered < self.target {
            return None;
        }
        self.buffered = 0;
        if matches!(self.state, State::CollectNid) {
            self.process_nid()
        } else {
            self.process_tsbk()
        }
    }

    /// Whether the receiver has finished processing the current data unit.
    ///
    /// Returns `true` when the receiver is in Skip state, after the
    /// last TSBK has been decoded, or after a frame group is complete.
    pub fn is_done(&self) -> bool {
        matches!(self.state, State::Skip)
    }

    /// Process a complete NID.
    fn process_nid(&mut self) -> Option<ReceiverEvent> {
        let dibits: [Dibit; NID_DIBITS] = std::array::from_fn(|i| self.buffer[i].dibit());
        let received = match NidWord::from_dibits(&dibits) {
            Ok(received) => received,
            Err(err) => {
                self.state = State::Skip;
                return Some(ReceiverEvent::Error(err));
            }
        };

        let nid = self.decode_nid(received);
        let rejection = self
            .check_nid_integrity(&nid)
            .or_else(|| self.check_nac(&nid));
        if rejection.is_some() {
            return rejection;
        }

        self.current_nid = Some(nid);
        self.route_data_unit(nid.data_unit);
        Some(ReceiverEvent::Nid(nid))
    }

    /// Decode a received NID with BCH. With the strict policy, a clean NID
    /// settles what the channel is; and on a voice channel, a NID that BCH
    /// cannot correct is matched against the channel's call NIDs.
    ///
    /// A NID that BCH corrects to another NAC is not matched: it is nearer
    /// that codeword (at most 11 bits) than any of the channel's (at least
    /// 12), and on the rush-hour capture such NIDs were read one dibit
    /// late, so taking them as call NIDs gave LDUs of misaligned frames.
    fn decode_nid(&mut self, received: NidWord) -> NetworkId {
        let nid = received.decode();
        if self.integrity_policy == NidIntegrityPolicy::Permissive {
            return nid;
        }
        if nid.integrity_ok {
            self.learn_channel(received, &nid);
            return nid;
        }
        match &self.channel {
            ChannelKind::Voice(candidates) => candidates.decode(received).unwrap_or(nid),
            ChannelKind::Unknown | ChannelKind::Control => nid,
        }
    }

    /// Settle what the channel is from its first clean NID: a TSDU makes
    /// it a control channel; a voice data unit makes it a voice channel
    /// and locks its NAC (never one of the reserved receive-side NACs,
    /// which are not transmitted).
    fn learn_channel(&mut self, received: NidWord, nid: &NetworkId) {
        if !matches!(self.channel, ChannelKind::Unknown)
            || received.distance(nid.access_code, nid.data_unit) > CHANNEL_NID_MAX_BIT_ERRORS
        {
            return;
        }
        if nid.data_unit.is_trunking_signaling() {
            self.channel = ChannelKind::Control;
        } else if nid.data_unit.is_voice() && !is_reserved_nac(nid.access_code) {
            tracing::debug!(nac = %nid.access_code, "voice channel NAC locked");
            self.channel = ChannelKind::Voice(NidCandidates::new(nid.access_code));
        }
    }

    /// Check NID integrity and return an error event if the policy rejects it.
    ///
    /// Returns `Some(error_event)` if rejected, `None` if accepted.
    fn check_nid_integrity(&mut self, nid: &NetworkId) -> Option<ReceiverEvent> {
        if nid.integrity_ok {
            return None;
        }
        match self.integrity_policy {
            NidIntegrityPolicy::Strict => {
                self.state = State::Skip;
                Some(ReceiverEvent::Error(P25Error::NidRejected {
                    reason: "BCH cannot correct it",
                    nac: nid.access_code.value(),
                    duid: nid.data_unit.to_bits(),
                }))
            }
            NidIntegrityPolicy::Permissive => {
                tracing::warn!(
                    nac = %nid.access_code,
                    duid = ?nid.data_unit,
                    "NID failed BCH, continuing (permissive mode)"
                );
                None
            }
        }
    }

    /// On a voice channel, reject a decoded NID that carries another NAC
    /// than the channel's: a NID read one dibit late (the code is cyclic,
    /// so it decodes to a shifted codeword), another miscorrection, or
    /// another system's transmission.
    fn check_nac(&mut self, nid: &NetworkId) -> Option<ReceiverEvent> {
        let ChannelKind::Voice(candidates) = &self.channel else {
            return None;
        };
        let locked_nac = candidates.access_code();
        if !nid.integrity_ok || nid.access_code == locked_nac {
            return None;
        }
        tracing::debug!(
            nac = %nid.access_code,
            locked_nac = %locked_nac,
            duid = ?nid.data_unit,
            "NID rejected: not the voice channel's NAC"
        );
        self.state = State::Skip;
        Some(ReceiverEvent::Error(P25Error::NidRejected {
            reason: "NAC differs from the voice channel's locked NAC",
            nac: nid.access_code.value(),
            duid: nid.data_unit.to_bits(),
        }))
    }

    /// Transition receiver state based on the data unit type.
    fn route_data_unit(&mut self, data_unit: DataUnit) {
        match data_unit {
            DataUnit::TrunkingSignaling => {
                self.state = State::CollectTsbk;
                self.target = CODING_DIBITS;
            }
            DataUnit::VoiceLcFrameGroup => {
                self.frame_group = Some(FrameGroupReceiver::new(
                    FrameGroupType::LinkControl,
                    self.voice_decoding,
                ));
                self.state = State::DecodeLcFrameGroup;
            }
            DataUnit::VoiceCcFrameGroup => {
                self.frame_group = Some(FrameGroupReceiver::new(
                    FrameGroupType::CryptoControl,
                    self.voice_decoding,
                ));
                self.state = State::DecodeCcFrameGroup;
            }
            DataUnit::VoiceHeader => {
                self.header_receiver = Some(VoiceHeaderReceiver::new());
                self.state = State::DecodeHeader;
            }
            DataUnit::VoiceLcTerminator => {
                self.terminator_receiver = Some(VoiceLcTerminatorReceiver::new());
                self.state = State::DecodeLcTerminator;
            }
            DataUnit::VoiceSimpleTerminator | DataUnit::DataPacket | DataUnit::Unknown(_) => {
                self.state = State::Skip;
            }
        }
    }

    /// Process a complete set of 98 coded TSBK dibits.
    fn process_tsbk(&mut self) -> Option<ReceiverEvent> {
        // Deinterleave the 98 coded symbols, then trellis decode them on
        // their soft levels: 98 coded dibits -> 48 data dibits. Soft
        // decoding is not a superset of hard (a C4FM level clamped at ±4,
        // or a CQPSK level the calibrated slicer reads differently), so a
        // block whose CRC fails soft is tried again on the hard decisions.
        let coded = interleave::deinterleave(&self.buffer);
        let parsed = decode_tsbk(&trellis::decode_soft(&coded)).or_else(|soft_error| {
            let hard = coded.map(SoftDibit::dibit);
            decode_tsbk(&trellis::decode(&hard)).map_err(|_| soft_error)
        });

        match parsed {
            Ok(tsbk_msg) => {
                if tsbk_msg.header.last_block {
                    // Last block: done with this data unit.
                    self.state = State::Skip;
                }
                // If not last, stay in CollectTsbk to read another block.

                Some(ReceiverEvent::Tsbk(tsbk_msg))
            }
            Err(err) => {
                self.state = State::Skip;
                Some(ReceiverEvent::Error(err))
            }
        }
    }

    /// Feed a symbol into the active frame group receiver and translate
    /// frame group events into receiver events.
    fn feed_frame_group(&mut self, symbol: SoftDibit) -> Option<ReceiverEvent> {
        let fg = match self.frame_group.as_mut() {
            Some(fg) => fg,
            None => {
                self.state = State::Skip;
                return None;
            }
        };

        let event = fg.feed(symbol)?;

        // Check if the frame group is finished after this event.
        if fg.is_done() {
            self.state = State::Skip;
            self.frame_group = None;
        }

        // Translate frame group events to receiver events.
        Some(match event {
            FrameGroupEvent::VoiceFrame(vf) => ReceiverEvent::VoiceFrame(vf),
            FrameGroupEvent::LinkControl(lc) => ReceiverEvent::LinkControl(lc),
            FrameGroupEvent::CryptoControl(cc) => ReceiverEvent::CryptoControl(cc),
            FrameGroupEvent::DataFragment(frag) => ReceiverEvent::DataFragment(frag),
            FrameGroupEvent::Error(err) => ReceiverEvent::Error(err),
        })
    }

    /// Feed a dibit into the active voice header receiver.
    fn feed_header(&mut self, dibit: Dibit) -> Option<ReceiverEvent> {
        let recv = match self.header_receiver.as_mut() {
            Some(r) => r,
            None => {
                self.state = State::Skip;
                return None;
            }
        };

        let result = recv.feed(dibit)?;

        if recv.is_done() {
            self.state = State::Skip;
            self.header_receiver = None;
        }

        Some(match result {
            Ok(fields) => ReceiverEvent::VoiceHeader(fields),
            Err(err) => ReceiverEvent::Error(err),
        })
    }

    /// Feed a dibit into the active voice LC terminator receiver.
    fn feed_terminator(&mut self, dibit: Dibit) -> Option<ReceiverEvent> {
        let recv = match self.terminator_receiver.as_mut() {
            Some(r) => r,
            None => {
                self.state = State::Skip;
                return None;
            }
        };

        let result = recv.feed(dibit)?;

        if recv.is_done() {
            self.state = State::Skip;
            self.terminator_receiver = None;
        }

        Some(match result {
            Ok(lc) => ReceiverEvent::LinkControl(lc),
            Err(err) => ReceiverEvent::Error(err),
        })
    }
}

/// The TSBK in 48 trellis-decoded `dibits`, CRC-verified.
fn decode_tsbk(dibits: &[Dibit; TSBK_DIBITS]) -> Result<Tsbk, P25Error> {
    let bytes = tsbk::dibits_to_bytes(dibits)?;
    tracing::trace!(bytes = %format!("{bytes:02X?}"), "TSBK raw bytes");
    tsbk::parse(&bytes)
}

/// Whether `access_code` is one of the NACs reserved for receivers and
/// repeaters, which subscribers never transmit (TIA-102.BAAD-B §2.5).
fn is_reserved_nac(access_code: Nac) -> bool {
    matches!(access_code.value(), NAC_RECEIVE_ANY | NAC_REPEAT_ANY)
}

impl Default for DataUnitReceiver {
    fn default() -> Self {
        Self::new(NidIntegrityPolicy::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::crc;
    use crate::p25::nid::MAX_CANDIDATE_DISTANCE;
    use crate::p25::nid::test_support as nid_test_support;
    use crate::p25::trellis::TrellisEncoder;
    use crate::p25::tsbk::TsbkOpcode;
    use rand::SeedableRng;
    use rand::rngs::SmallRng;

    /// Interleave permutation table (from p25.rs reference).
    /// `transmitted[i] = original[INTERLEAVE_TABLE[i]]` — output position i
    /// gets the value from input position INTERLEAVE_TABLE[i].
    const INTERLEAVE_TABLE: [usize; CODING_DIBITS] = [
        0, 1, 8, 9, 16, 17, 24, 25, 32, 33, 40, 41, 48, 49, 56, 57, 64, 65, 72, 73, 80, 81, 88, 89,
        96, 97, 2, 3, 10, 11, 18, 19, 26, 27, 34, 35, 42, 43, 50, 51, 58, 59, 66, 67, 74, 75, 82,
        83, 90, 91, 4, 5, 12, 13, 20, 21, 28, 29, 36, 37, 44, 45, 52, 53, 60, 61, 68, 69, 76, 77,
        84, 85, 92, 93, 6, 7, 14, 15, 22, 23, 30, 31, 38, 39, 46, 47, 54, 55, 62, 63, 70, 71, 78,
        79, 86, 87, 94, 95,
    ];

    /// Interleave 98 coded dibits for test construction.
    fn interleave_for_test(original: &[Dibit; CODING_DIBITS]) -> [Dibit; CODING_DIBITS] {
        let mut output = [Dibit::new(0); CODING_DIBITS];
        for (output_index, &input_index) in INTERLEAVE_TABLE.iter().enumerate() {
            output[output_index] = original[input_index];
        }
        output
    }

    /// Build 32 NID dibits from a 64-bit word.
    fn u64_to_dibits(word: u64) -> Vec<Dibit> {
        (0..32)
            .map(|i| {
                let shift = 62 - i * 2;
                Dibit::new(((word >> shift) & 0x03) as u8)
            })
            .collect()
    }

    /// Build a NID word with given NAC and DUID, as transmitted: BCH
    /// codeword and Table 18 P bit.
    fn make_nid_word(nac: u16, duid: u8) -> u64 {
        NidWord::encode(Nac::new(nac), DataUnit::from_bits(duid)).value()
    }

    /// Build NID dibits for a TSDU with the given NAC.
    fn make_tsdu_nid_dibits(nac: u16) -> Vec<Dibit> {
        u64_to_dibits(make_nid_word(nac, 0x7))
    }

    /// Build a TSBK byte payload with valid CRC, then trellis-encode
    /// and interleave it to produce 98 coded dibits.
    fn make_coded_tsbk(opcode_byte: u8, payload: &[u8; 8]) -> Vec<Dibit> {
        let mut data = [0u8; 10];
        data[0] = opcode_byte;
        data[1] = 0x00; // manufacturer ID
        data[2..10].copy_from_slice(payload);

        let crc_val = crc::crc16(&data);
        let mut tsbk_bytes = [0u8; 12];
        tsbk_bytes[..10].copy_from_slice(&data);
        tsbk_bytes[10] = (crc_val >> 8) as u8;
        tsbk_bytes[11] = crc_val as u8;

        // Convert bytes to 48 dibits.
        let dibits: Vec<Dibit> = tsbk_bytes
            .iter()
            .flat_map(|&byte| {
                [
                    Dibit::new((byte >> 6) & 0x03),
                    Dibit::new((byte >> 4) & 0x03),
                    Dibit::new((byte >> 2) & 0x03),
                    Dibit::new(byte & 0x03),
                ]
            })
            .collect();

        // Trellis encode (48 data dibits + flush = 98 coded dibits).
        let mut encoder = TrellisEncoder::new();
        let encoded = encoder.encode_all(&dibits);
        assert_eq!(encoded.len(), CODING_DIBITS);

        // Interleave for transmission order.
        let encoded_array: [Dibit; CODING_DIBITS] = encoded.try_into().unwrap();
        let interleaved = interleave_for_test(&encoded_array);
        interleaved.to_vec()
    }

    #[test]
    fn new_receiver_starts_in_collect_nid() {
        let receiver = DataUnitReceiver::default();
        assert!(!receiver.is_done());
        assert!(matches!(receiver.state, State::CollectNid));
    }

    #[test]
    fn nid_decode_produces_event() {
        let mut receiver = DataUnitReceiver::default();
        let nid_dibits = make_tsdu_nid_dibits(0x293);

        let mut events = Vec::new();
        for dibit in &nid_dibits {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Nid(nid) => {
                assert_eq!(nid.access_code, Nac::new(0x293));
                assert!(nid.data_unit.is_trunking_signaling());
            }
            other => panic!("expected Nid event, got {other:?}"),
        }
    }

    #[test]
    fn hdu_nid_transitions_to_decode_header() {
        let mut receiver = DataUnitReceiver::default();
        // Voice header (DUID = 0x0)
        let nid_dibits = u64_to_dibits(make_nid_word(0x293, 0x0));

        for dibit in &nid_dibits {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        assert!(!receiver.is_done());
        assert!(matches!(receiver.state, State::DecodeHeader));
        assert!(receiver.header_receiver.is_some());
    }

    #[test]
    fn tdulc_nid_transitions_to_decode_lc_terminator() {
        let mut receiver = DataUnitReceiver::default();
        // TDULC (DUID = 0xF)
        let nid_dibits = u64_to_dibits(make_nid_word(0x293, 0xF));

        for dibit in &nid_dibits {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        assert!(!receiver.is_done());
        assert!(matches!(receiver.state, State::DecodeLcTerminator));
        assert!(receiver.terminator_receiver.is_some());
    }

    #[test]
    fn simple_terminator_transitions_to_skip() {
        let mut receiver = DataUnitReceiver::default();
        // VoiceSimpleTerminator (DUID = 0x3)
        let nid_dibits = u64_to_dibits(make_nid_word(0x293, 0x3));

        for dibit in &nid_dibits {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        assert!(receiver.is_done());
    }

    #[test]
    fn tsdu_nid_transitions_to_collect_tsbk() {
        let mut receiver = DataUnitReceiver::default();
        let nid_dibits = make_tsdu_nid_dibits(0x293);

        for dibit in &nid_dibits {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        assert!(!receiver.is_done());
        assert!(matches!(receiver.state, State::CollectTsbk));
    }

    #[test]
    fn decode_single_tsbk_from_tsdu() {
        let mut receiver = DataUnitReceiver::default();

        // Feed NID.
        let nid_dibits = make_tsdu_nid_dibits(0x293);
        for dibit in &nid_dibits {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        // Feed one TSBK (last_block=1, opcode=0x3A RFSS status).
        // 0xBA = last_block(1) | protected(0) | opcode(0x3A)
        let payload: [u8; 8] = [0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51];
        let coded_tsbk = make_coded_tsbk(0xBA, &payload);

        let mut events = Vec::new();
        for dibit in &coded_tsbk {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Tsbk(tsbk) => {
                assert!(tsbk.header.last_block);
                assert_eq!(tsbk.header.opcode, TsbkOpcode::RfssStatusBroadcast);
            }
            other => panic!("expected Tsbk event, got {other:?}"),
        }

        assert!(receiver.is_done());
    }

    #[test]
    fn tsbks_are_trellis_decoded_on_their_soft_levels() {
        use crate::p25::soft::ideal_level;
        let mut receiver = DataUnitReceiver::default();
        for dibit in &make_tsdu_nid_dibits(0x293) {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        // Every coded dibit's hard decision inverted, its soft level
        // right: only a decoder that reads the soft levels gets the TSBK.
        let payload: [u8; 8] = [0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51];
        let events: Vec<ReceiverEvent> = make_coded_tsbk(0xBA, &payload)
            .iter()
            .filter_map(|&dibit| {
                let wrong = Dibit::new(dibit.bits() ^ 0b11);
                let symbol = SoftDibit::new(wrong, ideal_level(dibit));
                receiver.feed(symbol)
            })
            .collect();

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Tsbk(tsbk) => {
                assert_eq!(tsbk.header.opcode, TsbkOpcode::RfssStatusBroadcast);
            }
            other => panic!("expected Tsbk event, got {other:?}"),
        }
    }

    #[test]
    fn a_tsbk_soft_decoding_loses_is_decoded_hard() {
        use crate::p25::soft::ideal_level;
        let mut receiver = DataUnitReceiver::default();
        for dibit in &make_tsdu_nid_dibits(0x293) {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        // Every hard decision right, every soft level at the opposite
        // symbol (as a slipped or clamped level can be): the soft decode
        // fails its CRC, and the hard retry gets the TSBK.
        let payload: [u8; 8] = [0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51];
        let events: Vec<ReceiverEvent> = make_coded_tsbk(0xBA, &payload)
            .iter()
            .filter_map(|&dibit| {
                let opposite = Dibit::new(dibit.bits() ^ 0b11);
                receiver.feed(SoftDibit::new(dibit, ideal_level(opposite)))
            })
            .collect();

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Tsbk(tsbk) => {
                assert_eq!(tsbk.header.opcode, TsbkOpcode::RfssStatusBroadcast);
            }
            other => panic!("expected Tsbk event, got {other:?}"),
        }
    }

    #[test]
    fn a_tsbk_both_decodes_lose_reports_the_crc_mismatch() {
        let mut receiver = DataUnitReceiver::default();
        for dibit in &make_tsdu_nid_dibits(0x293) {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        // Every symbol inverted, hard and soft alike.
        let payload: [u8; 8] = [0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51];
        let events: Vec<ReceiverEvent> = make_coded_tsbk(0xBA, &payload)
            .iter()
            .filter_map(|&dibit| receiver.feed(SoftDibit::hard(Dibit::new(dibit.bits() ^ 0b11))))
            .collect();

        assert_eq!(events.len(), 1);
        assert!(
            matches!(
                events[0],
                ReceiverEvent::Error(P25Error::CrcMismatch { .. })
            ),
            "expected a CRC mismatch, got {:?}",
            events[0]
        );
        assert!(matches!(receiver.state, State::Skip));
    }

    #[test]
    fn decode_multiple_tsbks_in_tsdu() {
        let mut receiver = DataUnitReceiver::default();

        // Feed NID.
        let nid_dibits = make_tsdu_nid_dibits(0x293);
        for dibit in &nid_dibits {
            receiver.feed(SoftDibit::hard(*dibit));
        }

        // First TSBK: last_block=0 (0x3A = opcode, bit 7 = 0 for not-last)
        // 0x3A = protected(0) | opcode(0x3A), last_block=0
        let payload1: [u8; 8] = [0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51];
        let coded_tsbk1 = make_coded_tsbk(0x3A, &payload1);

        let mut events = Vec::new();
        for dibit in &coded_tsbk1 {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Tsbk(tsbk) => {
                assert!(!tsbk.header.last_block);
                assert_eq!(tsbk.header.opcode, TsbkOpcode::RfssStatusBroadcast);
            }
            other => panic!("expected Tsbk event, got {other:?}"),
        }
        assert!(!receiver.is_done());

        // Second TSBK: last_block=1
        // 0xBA = last_block(1) | opcode(0x3A)
        let payload2: [u8; 8] = [0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51];
        let coded_tsbk2 = make_coded_tsbk(0xBA, &payload2);

        events.clear();
        for dibit in &coded_tsbk2 {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Tsbk(tsbk) => {
                assert!(tsbk.header.last_block);
            }
            other => panic!("expected Tsbk event, got {other:?}"),
        }
        assert!(receiver.is_done());
    }

    #[test]
    fn reset_returns_to_collect_nid() {
        let mut receiver = DataUnitReceiver::default();

        // Feed NID and transition to CollectTsbk.
        let nid_dibits = make_tsdu_nid_dibits(0x293);
        for dibit in &nid_dibits {
            receiver.feed(SoftDibit::hard(*dibit));
        }
        assert!(matches!(receiver.state, State::CollectTsbk));

        // Reset.
        receiver.reset();
        assert!(matches!(receiver.state, State::CollectNid));
        assert!(!receiver.is_done());
    }

    #[test]
    fn skip_state_discards_dibits() {
        let mut receiver = DataUnitReceiver::default();

        // Feed a non-TSDU NID to enter Skip state.
        let nid_dibits = u64_to_dibits(make_nid_word(0x293, 0x3)); // VoiceSimpleTerminator
        for dibit in &nid_dibits {
            receiver.feed(SoftDibit::hard(*dibit));
        }
        assert!(receiver.is_done());

        // Feeding more dibits should produce no events.
        for _ in 0..100 {
            let event = receiver.feed(SoftDibit::hard(Dibit::new(0)));
            assert!(event.is_none());
        }
    }

    #[test]
    fn full_tsdu_sequence_nid_plus_tsbk() {
        let mut receiver = DataUnitReceiver::default();
        let mut all_events = Vec::new();

        // Build complete TSDU: NID + one TSBK.
        let nid_dibits = make_tsdu_nid_dibits(0x293);

        // Group voice channel grant (opcode 0x00, last_block=1)
        // 0x80 = last_block(1) | opcode(0x00)
        let payload: [u8; 8] = [
            0x00, // service options
            0x61, 0x23, // channel
            0x00, 0x42, // talkgroup 66
            0x01, 0x02, 0x03, // source
        ];
        let coded_tsbk = make_coded_tsbk(0x80, &payload);

        // Feed NID.
        for dibit in &nid_dibits {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                all_events.push(event);
            }
        }

        // Feed TSBK.
        for dibit in &coded_tsbk {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                all_events.push(event);
            }
        }

        // Should have: 1 NID event + 1 TSBK event.
        assert_eq!(all_events.len(), 2);
        assert!(matches!(&all_events[0], ReceiverEvent::Nid(_)));
        assert!(matches!(&all_events[1], ReceiverEvent::Tsbk(_)));

        match &all_events[1] {
            ReceiverEvent::Tsbk(tsbk) => {
                assert_eq!(tsbk.header.opcode, TsbkOpcode::GroupVoiceChannelGrant);
                assert!(tsbk.header.last_block);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn ldu1_nid_transitions_to_decode_lc_frame_group() {
        let mut receiver = DataUnitReceiver::default();
        // LDU1: DUID = 0x5
        let nid_dibits = u64_to_dibits(make_nid_word(0x293, 0x5));

        let mut events = Vec::new();
        for dibit in &nid_dibits {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Nid(nid) => {
                assert_eq!(nid.data_unit, DataUnit::VoiceLcFrameGroup);
            }
            other => panic!("expected Nid event, got {other:?}"),
        }
        assert!(!receiver.is_done());
        assert!(matches!(receiver.state, State::DecodeLcFrameGroup));
        assert!(receiver.frame_group.is_some());
    }

    #[test]
    fn ldu2_nid_transitions_to_decode_cc_frame_group() {
        let mut receiver = DataUnitReceiver::default();
        // LDU2: DUID = 0xA
        let nid_dibits = u64_to_dibits(make_nid_word(0x293, 0xA));

        let mut events = Vec::new();
        for dibit in &nid_dibits {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Nid(nid) => {
                assert_eq!(nid.data_unit, DataUnit::VoiceCcFrameGroup);
            }
            other => panic!("expected Nid event, got {other:?}"),
        }
        assert!(!receiver.is_done());
        assert!(matches!(receiver.state, State::DecodeCcFrameGroup));
        assert!(receiver.frame_group.is_some());
    }

    // -- NID integrity policy tests --

    /// Build NID dibits with uncorrectable errors (12 bit flips in parity area).
    ///
    /// Flips both bits of dibits 16-21, producing 12 errors in the BCH
    /// codeword's parity area. This exceeds BCH(63,16,23)'s correction
    /// capability of 11 bits. Data bits (NAC/DUID in dibits 0-7) are
    /// preserved so fallback extraction still returns the correct values.
    fn make_uncorrectable_nid_dibits(nac: u16, duid: u8) -> Vec<Dibit> {
        let word = make_nid_word(nac, duid);
        let mut dibits = u64_to_dibits(word);
        for dibit in &mut dibits[16..22] {
            *dibit = Dibit::new(dibit.bits() ^ 0x03);
        }
        dibits
    }

    #[test]
    fn strict_policy_rejects_uncorrectable_nid() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);
        let nid_dibits = make_uncorrectable_nid_dibits(0x293, 0x7);

        let mut events = Vec::new();
        for dibit in &nid_dibits {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        assert!(
            matches!(
                &events[0],
                ReceiverEvent::Error(P25Error::NidRejected { .. })
            ),
            "strict mode should reject an uncorrectable NID, got {:?}",
            events[0]
        );
        assert!(
            receiver.is_done(),
            "should skip to next sync after rejection"
        );
    }

    #[test]
    fn permissive_policy_accepts_uncorrectable_nid() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Permissive);
        let nid_dibits = make_uncorrectable_nid_dibits(0x293, 0x7);

        let mut events = Vec::new();
        for dibit in &nid_dibits {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Nid(nid) => {
                assert!(!nid.integrity_ok, "the failed NID should be flagged");
            }
            other => panic!("permissive mode should emit Nid event, got {other:?}"),
        }
        // Should have transitioned to CollectTsbk (DUID 0x7 = TSDU).
        assert!(!receiver.is_done());
        assert!(matches!(receiver.state, State::CollectTsbk));
    }

    #[test]
    fn strict_policy_accepts_correctable_nid() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);
        let nid_dibits = make_tsdu_nid_dibits(0x293);

        let mut events = Vec::new();
        for dibit in &nid_dibits {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        assert_eq!(events.len(), 1);
        match &events[0] {
            ReceiverEvent::Nid(nid) => {
                assert!(nid.integrity_ok);
                assert!(nid.data_unit.is_trunking_signaling());
            }
            other => panic!("expected Nid event, got {other:?}"),
        }
        assert!(!receiver.is_done());
    }

    #[test]
    fn strict_rejection_includes_nac_and_duid() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);
        let nid_dibits = make_uncorrectable_nid_dibits(0x5FC, 0x5);

        let mut events = Vec::new();
        for dibit in &nid_dibits {
            if let Some(event) = receiver.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }

        match &events[0] {
            ReceiverEvent::Error(err @ P25Error::NidRejected { nac, duid, .. }) => {
                assert_eq!(*nac, 0x5FC);
                assert_eq!(*duid, 0x5);
                // Error message should contain actionable diagnostics.
                let msg = format!("{err}");
                assert!(msg.contains("5FC"), "error should contain NAC: {msg}");
            }
            other => panic!("expected NidRejected error, got {other:?}"),
        }
    }

    #[test]
    fn default_policy_is_strict() {
        assert_eq!(NidIntegrityPolicy::default(), NidIntegrityPolicy::Strict);
    }

    // -- Voice channel NAC lock, NAC gate and candidate decoding (#157) --

    /// The NAC of the gold samples' system (SRRCS).
    const LOCKED_NAC: u16 = 0x5FC;

    const LDU1: u8 = 0x5;
    const LDU2: u8 = 0xA;
    const TSDU: u8 = 0x7;
    const HDU: u8 = 0x0;

    /// Start a new data unit and feed it a NID word; collect the events.
    fn feed_nid(receiver: &mut DataUnitReceiver, word: u64) -> Vec<ReceiverEvent> {
        receiver.reset();
        u64_to_dibits(word)
            .iter()
            .filter_map(|&dibit| receiver.feed(SoftDibit::hard(dibit)))
            .collect()
    }

    /// The `nac`/`duid` NID word with exactly `errors` bit errors, chosen
    /// so that BCH cannot correct it but the candidates can (when `errors`
    /// is within their distance).
    fn uncorrectable_word(nac: u16, duid: u8, errors: usize) -> u64 {
        let (nac, data_unit) = (Nac::new(nac), DataUnit::from_bits(duid));
        let word = if errors <= MAX_CANDIDATE_DISTANCE as usize {
            nid_test_support::recoverable_word(nac, data_unit, errors)
        } else {
            nid_test_support::uncorrectable_word(nac, data_unit, errors, errors as u32)
        };
        word.value()
    }

    /// The `nac`/`duid` NID word with its first `errors` bits flipped;
    /// BCH corrects up to 11.
    fn correctable_word(nac: u16, duid: u8, errors: u32) -> u64 {
        make_nid_word(nac, duid) ^ (u64::MAX << (64 - errors))
    }

    /// A strict receiver locked to `LOCKED_NAC` by a clean LDU1.
    fn locked_receiver() -> DataUnitReceiver {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);
        feed_nid(&mut receiver, make_nid_word(LOCKED_NAC, LDU1));
        receiver
    }

    /// The accepted NID among `events`, if any.
    fn accepted_nid(events: &[ReceiverEvent]) -> Option<NetworkId> {
        events.iter().find_map(|event| match event {
            ReceiverEvent::Nid(nid) => Some(*nid),
            _ => None,
        })
    }

    /// Whether `events` hold a NID rejection.
    fn rejected(events: &[ReceiverEvent]) -> bool {
        events
            .iter()
            .any(|event| matches!(event, ReceiverEvent::Error(P25Error::NidRejected { .. })))
    }

    #[test]
    fn voice_channel_recovers_call_nids_beyond_the_bch_radius() {
        let mut receiver = locked_receiver();

        for (duid, errors) in [(LDU2, 12), (LDU1, 14), (LDU2, 16)] {
            let events = feed_nid(&mut receiver, uncorrectable_word(LOCKED_NAC, duid, errors));

            let nid = accepted_nid(&events).expect("candidate decoding recovers the NID");
            assert_eq!(nid.access_code, Nac::new(LOCKED_NAC));
            assert_eq!(nid.data_unit, DataUnit::from_bits(duid));
            assert!(nid.integrity_ok);
        }
        assert!(matches!(receiver.state, State::DecodeCcFrameGroup));
    }

    #[test]
    fn a_clean_header_also_locks_the_nac() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);
        feed_nid(&mut receiver, make_nid_word(LOCKED_NAC, HDU));

        let events = feed_nid(&mut receiver, uncorrectable_word(LOCKED_NAC, LDU1, 14));

        assert!(accepted_nid(&events).is_some());
    }

    #[test]
    fn voice_channel_rejects_words_beyond_the_candidate_distance() {
        let mut receiver = locked_receiver();

        let events = feed_nid(&mut receiver, uncorrectable_word(LOCKED_NAC, LDU1, 18));

        assert!(rejected(&events));
        assert!(receiver.is_done());
    }

    #[test]
    fn no_candidate_decoding_before_a_nac_lock() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);

        let events = feed_nid(&mut receiver, uncorrectable_word(LOCKED_NAC, LDU1, 14));

        assert!(rejected(&events));
    }

    #[test]
    fn a_noisy_first_nid_does_not_lock_the_nac() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);
        let first = feed_nid(&mut receiver, correctable_word(LOCKED_NAC, LDU1, 6));
        assert!(accepted_nid(&first).is_some(), "BCH corrects it");

        let other_nac = feed_nid(&mut receiver, make_nid_word(0x293, LDU1));
        let beyond_bch = feed_nid(&mut receiver, uncorrectable_word(LOCKED_NAC, LDU1, 14));

        assert!(
            accepted_nid(&other_nac).is_some(),
            "no NAC gate without a lock"
        );
        assert!(rejected(&beyond_bch), "no candidates without a lock");
    }

    #[test]
    fn a_reserved_nac_does_not_lock() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);
        feed_nid(&mut receiver, make_nid_word(NAC_RECEIVE_ANY, LDU1));

        let events = feed_nid(&mut receiver, uncorrectable_word(NAC_RECEIVE_ANY, LDU1, 14));

        assert!(rejected(&events));
        assert!(matches!(receiver.channel, ChannelKind::Unknown));
    }

    #[test]
    fn control_channel_never_locks_or_uses_candidates() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Strict);
        feed_nid(&mut receiver, make_nid_word(LOCKED_NAC, TSDU));
        feed_nid(&mut receiver, make_nid_word(LOCKED_NAC, LDU1));

        let beyond_bch = feed_nid(&mut receiver, uncorrectable_word(LOCKED_NAC, LDU2, 14));
        let other_nac = feed_nid(&mut receiver, make_nid_word(0x293, TSDU));

        assert!(matches!(receiver.channel, ChannelKind::Control));
        assert!(rejected(&beyond_bch));
        assert!(
            accepted_nid(&other_nac).is_some(),
            "no NAC gate on a control channel"
        );
    }

    #[test]
    fn voice_channel_rejects_a_decoded_nid_with_another_nac() {
        let mut receiver = locked_receiver();

        for word in [
            make_nid_word(0x293, LDU1),
            correctable_word(0xFFF, LDU2, 10),
            make_nid_word(0x7F0, TSDU),
        ] {
            let events = feed_nid(&mut receiver, word);

            match &events[..] {
                [ReceiverEvent::Error(err @ P25Error::NidRejected { nac, .. })] => {
                    assert_ne!(*nac, LOCKED_NAC);
                    assert!(format!("{err}").contains("locked NAC"), "{err}");
                }
                other => panic!("expected a NAC rejection, got {other:?}"),
            }
            assert!(receiver.is_done());
        }
    }

    #[test]
    fn voice_channel_rejects_a_nid_that_bch_corrects_to_another_nac() {
        // A 14-error LDU2 that BCH miscorrects to a codeword with another
        // NAC: that codeword is nearer, so it is not a call NID, and the
        // candidates do not take it for the LDU2 either.
        let nac = Nac::new(LOCKED_NAC);
        let transmitted = make_nid_word(LOCKED_NAC, LDU2);
        let mut rng = SmallRng::seed_from_u64(157);
        let received = std::iter::repeat_with(|| {
            NidWord::from_dibits(&u64_to_dibits(
                transmitted ^ nid_test_support::random_errors(&mut rng, 14),
            ))
            .unwrap()
        })
        .find(|received| {
            let bch = received.decode();
            bch.integrity_ok && bch.access_code != nac
        })
        .unwrap();
        assert_eq!(NidCandidates::new(nac).decode(received), None);
        let mut receiver = locked_receiver();

        let events = feed_nid(&mut receiver, received.value());

        assert!(rejected(&events));
        assert!(receiver.is_done());
    }

    #[test]
    fn voice_channel_accepts_corrected_nids_with_its_nac() {
        let mut receiver = locked_receiver();

        let events = feed_nid(&mut receiver, correctable_word(LOCKED_NAC, LDU2, 11));

        let nid = accepted_nid(&events).expect("BCH corrects 11 errors");
        assert_eq!(nid.data_unit, DataUnit::VoiceCcFrameGroup);
    }

    #[test]
    fn permissive_policy_never_locks_gates_or_recovers() {
        let mut receiver = DataUnitReceiver::new(NidIntegrityPolicy::Permissive);
        feed_nid(&mut receiver, make_nid_word(LOCKED_NAC, LDU1));

        let other_nac = feed_nid(&mut receiver, make_nid_word(0x293, LDU1));
        let beyond_bch = feed_nid(&mut receiver, uncorrectable_word(LOCKED_NAC, LDU2, 14));

        assert!(matches!(receiver.channel, ChannelKind::Unknown));
        assert!(accepted_nid(&other_nac).is_some());
        let raw = accepted_nid(&beyond_bch).expect("permissive passes it on");
        assert!(!raw.integrity_ok, "as the received bits, not a candidate");
    }
}
