//! LDU frame group receiver for P25 voice transmissions.
//!
//! Each frame group (LDU1 or LDU2) contains:
//! - 9 IMBE voice frames (72 dibits each)
//! - 6 "extra" pieces (20 dibits each, carrying LC or CC data)
//! - 1 low-speed data fragment (16 dibits = 2 cyclic code words)
//!
//! The structure within a frame group:
//! ```text
//! [frame 1] [frame 2] [extra 1] [frame 3] [extra 2] [frame 4] [extra 3]
//! [frame 5] [extra 4] [frame 6] [extra 5] [frame 7] [extra 6]
//! [frame 8] [data frag] [frame 9]
//! ```
//!
//! Extra pieces are Hamming(10,6,3)-decoded into hexbits, then the 24
//! hexbits are Reed-Solomon decoded into either Link Control (9 bytes,
//! RS short) or Crypto Control (12 bytes, RS medium).
//!
//! SRRCS sends a word that is no codeword (0x026) for a hexbit it marks
//! as erased (#227). It fills every extra piece from piece 2 or 5 on with
//! it in the last LDU of a transmission that ends in the voice fill, and
//! sends it on single hexbits in the middle of transmissions. Those words
//! are erasures, the transmitter's and not a receive loss. See
//! docs/DECODER.md §7.

use crate::p25::coding::reed_solomon::Erasures;
use crate::p25::coding::{cyclic, hamming, reed_solomon};
use crate::p25::consts::{
    DATA_FRAG_DIBITS, EXTRA_HEXBITS, EXTRA_PIECE_DIBITS, EXTRA_WORD_DIBITS, VOICE_FRAME_DIBITS,
};
use crate::p25::error::P25Error;
use crate::p25::soft::SoftDibit;
use crate::p25::types::{Dibit, Hexbit};
use crate::p25::voice::control::{LINK_CONTROL_BYTES, LinkControlFields};
use crate::p25::voice::crypto::{CRYPTO_CONTROL_BYTES, CryptoControlFields};
use crate::p25::voice::frame::{VoiceDecoding, VoiceFrame};

// ---------------------------------------------------------------------------
// Frame group events
// ---------------------------------------------------------------------------

/// Events produced during frame group decoding.
#[derive(Debug)]
pub enum FrameGroupEvent {
    /// A decoded IMBE voice frame.
    VoiceFrame(VoiceFrame),
    /// A decoded Link Control word (from LDU1).
    LinkControl(LinkControlFields),
    /// A decoded Crypto Control word (from LDU2).
    CryptoControl(CryptoControlFields),
    /// A 16-bit low-speed data fragment.
    DataFragment(u16),
    /// A non-fatal decode error.
    Error(P25Error),
}

// ---------------------------------------------------------------------------
// Extra packet decoder (shared between LC and CC)
// ---------------------------------------------------------------------------

/// Accumulates extra pieces and decodes hexbits for the LC/CC payload.
///
/// Each of the 6 extra pieces is 20 dibits = 4 coded words of 5 dibits
/// each. Each 5-dibit word decodes via Hamming(10,6,3) to one hexbit.
/// After all 6 pieces (24 hexbits), Reed-Solomon decoding recovers the
/// payload bytes.
struct ExtraReceiver {
    /// Accumulated hexbits from all pieces so far.
    hexbits: [Hexbit; EXTRA_HEXBITS],
    /// Number of hexbits collected.
    hexbit_count: usize,
    /// Hexbits whose Hamming word failed to decode (#170).
    erasures: Erasures,
    /// Dibit accumulator for the current 5-dibit word.
    word_accumulator: u16,
    /// Number of dibits in the current word.
    word_dibit_count: usize,
}

impl ExtraReceiver {
    fn new() -> Self {
        Self {
            hexbits: [Hexbit::default(); EXTRA_HEXBITS],
            hexbit_count: 0,
            erasures: Erasures::new(),
            word_accumulator: 0,
            word_dibit_count: 0,
        }
    }

    /// Feed one dibit. Returns `true` when the current piece is complete
    /// (every 20 dibits).
    fn feed(&mut self, dibit: Dibit) -> bool {
        self.word_accumulator = (self.word_accumulator << 2) | u16::from(dibit.bits());
        self.word_dibit_count += 1;

        if self.word_dibit_count < EXTRA_WORD_DIBITS {
            return false;
        }

        // Complete 5-dibit word (10 bits) -- decode via Hamming.
        let word = self.word_accumulator & 0x03FF;
        self.word_accumulator = 0;
        self.word_dibit_count = 0;

        // A word Hamming cannot decode is an erasure for RS to fill in.
        let hexbit = hamming::shortened::decode(word).map(|(data, _errors)| data);
        if self.hexbit_count < EXTRA_HEXBITS {
            if hexbit.is_none() {
                self.erasures.insert(self.hexbit_count);
            }
            self.hexbits[self.hexbit_count] = Hexbit::new(hexbit.unwrap_or(0));
            self.hexbit_count += 1;
        }

        // A piece is 20 dibits = 4 words. Check if we're at a piece boundary.
        self.hexbit_count.is_multiple_of(4)
    }

    /// Whether all 24 hexbits have been collected.
    fn complete(&self) -> bool {
        self.hexbit_count >= EXTRA_HEXBITS
    }

    /// Decode as Link Control (RS short). Consumes the accumulated hexbits.
    fn decode_link_control(&mut self) -> Result<LinkControlFields, P25Error> {
        let (_data, _errors) = reed_solomon::short::decode(&mut self.hexbits, self.erasures)
            .ok_or(P25Error::RsShortUnrecoverable)?;

        // Convert first 12 hexbits (72 bits) to 9 bytes.
        let mut bytes = [0u8; LINK_CONTROL_BYTES];
        hexbits_to_bytes(&self.hexbits[..12], &mut bytes);
        Ok(LinkControlFields::new(bytes))
    }

    /// Decode as Crypto Control (RS medium). Consumes the accumulated hexbits.
    fn decode_crypto_control(&mut self) -> Result<CryptoControlFields, P25Error> {
        let (_data, _errors) = reed_solomon::medium::decode(&mut self.hexbits, self.erasures)
            .ok_or(P25Error::RsMediumUnrecoverable)?;

        // Convert first 16 hexbits (96 bits) to 12 bytes.
        let mut bytes = [0u8; CRYPTO_CONTROL_BYTES];
        hexbits_to_bytes(&self.hexbits[..16], &mut bytes);
        Ok(CryptoControlFields::new(bytes))
    }
}

/// Convert a slice of hexbits (6-bit symbols) into packed bytes.
///
/// Processes hexbits in pairs: each pair of 6-bit values produces
/// 12 bits = 1.5 bytes. The overall conversion packs N hexbits into
/// ceil(N * 6 / 8) bytes.
pub fn hexbits_to_bytes(hexbits: &[Hexbit], bytes: &mut [u8]) {
    let mut bit_accumulator: u32 = 0;
    let mut bits_available: usize = 0;
    let mut byte_index = 0;

    for hexbit in hexbits {
        bit_accumulator = (bit_accumulator << 6) | u32::from(hexbit.bits());
        bits_available += 6;

        while bits_available >= 8 && byte_index < bytes.len() {
            bits_available -= 8;
            bytes[byte_index] = ((bit_accumulator >> bits_available) & 0xFF) as u8;
            byte_index += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Data fragment decoder
// ---------------------------------------------------------------------------

/// Number of cyclic (16,8,5) code words in the low-speed data of a frame
/// group (TIA-102.BAAA-B Figures 31/32: "LSD, 32 bits, 2 cyclic code
/// words").
const LSD_CODE_WORDS: usize = 2;

/// Bits in one cyclic (16,8,5) code word.
const LSD_CODE_WORD_BITS: u32 = 16;

/// Accumulates the low-speed data fragment and decodes via cyclic code.
///
/// Per TIA-102.BAAA-B Figures 31/32: "LSD, 32 bits, 2 cyclic code words".
/// Each code word is 8 dibits (16 bits), decoded via cyclic(16,8,5) to one
/// data byte. The two bytes form a 16-bit low-speed data word.
///
/// Both code words are always taken in before anything is decoded, so a
/// failed first word cannot cut the fragment short and shift voice
/// frame 9.
struct DataFragmentReceiver {
    /// The coded bits received so far, first received in the most
    /// significant position.
    coded: u32,
    /// Number of dibits received.
    dibit_count: usize,
}

impl DataFragmentReceiver {
    fn new() -> Self {
        Self {
            coded: 0,
            dibit_count: 0,
        }
    }

    /// Feed one dibit. Returns `Some(Ok(value))` once both cyclic code
    /// words are in and decoded, or `Some(Err)` at that point if either
    /// one is uncorrectable.
    fn feed(&mut self, dibit: Dibit) -> Option<Result<u16, P25Error>> {
        self.coded = (self.coded << 2) | u32::from(dibit.bits());
        self.dibit_count += 1;

        if self.dibit_count < DATA_FRAG_DIBITS * LSD_CODE_WORDS {
            return None;
        }

        // Each half is one 16-bit code word; the casts keep its 16 bits.
        let first = cyclic::decode((self.coded >> LSD_CODE_WORD_BITS) as u16);
        let second = cyclic::decode(self.coded as u16);
        let result = match (first, second) {
            (Some((high, _)), Some((low, _))) => Ok((u16::from(high) << 8) | u16::from(low)),
            _ => Err(P25Error::CyclicUnrecoverable),
        };
        Some(result)
    }
}

// ---------------------------------------------------------------------------
// Frame group state machine
// ---------------------------------------------------------------------------

/// Internal state of the frame group receiver.
enum State {
    /// Collecting dibits for a voice frame.
    VoiceFrame,
    /// Collecting dibits for an extra piece.
    Extra,
    /// Collecting dibits for the low-speed data fragment.
    DataFragment,
    /// Frame group decoding is complete.
    Done,
}

/// The type of extra data carried in this frame group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameGroupType {
    /// LDU1: carries Link Control (RS short).
    LinkControl,
    /// LDU2: carries Crypto Control (RS medium).
    CryptoControl,
}

/// Receives and decodes a complete LDU frame group (LDU1 or LDU2).
///
/// Feed dibits one at a time via [`feed()`](Self::feed). The receiver
/// tracks its position within the frame group structure and emits events
/// as voice frames, extra packets, and data fragments are decoded.
pub struct FrameGroupReceiver {
    /// What type of extra data we're decoding.
    group_type: FrameGroupType,
    /// Current state in the frame group structure.
    state: State,
    /// Current voice frame symbol buffer (fixed-size, indexed by `frame_buffer_count`).
    frame_buffer: [SoftDibit; VOICE_FRAME_DIBITS],
    /// How voice frames are decoded: soft or hard decisions.
    decoding: VoiceDecoding,
    /// Number of dibits collected in the current frame.
    frame_buffer_count: usize,
    /// Extra piece accumulator (persists across pieces).
    extra: ExtraReceiver,
    /// Data fragment decoder.
    data_fragment: DataFragmentReceiver,
    /// Dibit count within the current extra piece.
    extra_dibit_count: usize,
    /// Which voice frame we're on (0-indexed, 0..9).
    frame_index: usize,
}

impl FrameGroupReceiver {
    /// Create a new frame group receiver for the given type, decoding its
    /// voice frames as `decoding` says.
    pub fn new(group_type: FrameGroupType, decoding: VoiceDecoding) -> Self {
        Self {
            group_type,
            state: State::VoiceFrame,
            frame_buffer: [SoftDibit::hard(Dibit::new(0)); VOICE_FRAME_DIBITS],
            decoding,
            frame_buffer_count: 0,
            extra: ExtraReceiver::new(),
            data_fragment: DataFragmentReceiver::new(),
            extra_dibit_count: 0,
            frame_index: 0,
        }
    }

    /// Whether the full frame group (all 9 frames) has been received.
    pub fn is_done(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// Feed one data symbol into the receiver.
    ///
    /// Returns an event when a component is decoded, or `None` when more
    /// symbols are needed. Only voice frames use the soft level; the extra
    /// pieces and the low-speed data are decoded from the hard dibit.
    pub fn feed(&mut self, symbol: SoftDibit) -> Option<FrameGroupEvent> {
        match self.state {
            State::VoiceFrame => self.feed_voice_frame(symbol),
            State::Extra => self.feed_extra(symbol.dibit()),
            State::DataFragment => self.feed_data_fragment(symbol.dibit()),
            State::Done => None,
        }
    }

    /// Collect a voice frame symbol.
    fn feed_voice_frame(&mut self, symbol: SoftDibit) -> Option<FrameGroupEvent> {
        self.frame_buffer[self.frame_buffer_count] = symbol;
        self.frame_buffer_count += 1;

        if self.frame_buffer_count < VOICE_FRAME_DIBITS {
            return None;
        }

        // Decode the complete voice frame.
        let frame_array = self.frame_buffer;
        self.frame_buffer_count = 0;

        self.frame_index += 1;

        // Determine next state based on frame position.
        self.state = match self.frame_index {
            1 => State::VoiceFrame,   // After frame 1: frame 2
            2..=7 => State::Extra,    // After frames 2-7: extra piece
            8 => State::DataFragment, // After frame 8: data fragment
            9 => State::Done,         // After frame 9: done
            _ => State::Done,
        };

        Some(FrameGroupEvent::VoiceFrame(VoiceFrame::decode(
            &frame_array,
            self.decoding,
        )))
    }

    /// Collect an extra piece dibit.
    fn feed_extra(&mut self, dibit: Dibit) -> Option<FrameGroupEvent> {
        self.extra.feed(dibit);
        self.extra_dibit_count += 1;

        if self.extra_dibit_count >= EXTRA_PIECE_DIBITS {
            // Piece complete, transition to next voice frame.
            self.extra_dibit_count = 0;
            self.state = State::VoiceFrame;

            // If all 6 pieces collected, decode the extra payload.
            if self.extra.complete() {
                let event = match self.group_type {
                    FrameGroupType::LinkControl => match self.extra.decode_link_control() {
                        Ok(lc) => FrameGroupEvent::LinkControl(lc),
                        Err(err) => FrameGroupEvent::Error(err),
                    },
                    FrameGroupType::CryptoControl => match self.extra.decode_crypto_control() {
                        Ok(cc) => FrameGroupEvent::CryptoControl(cc),
                        Err(err) => FrameGroupEvent::Error(err),
                    },
                };
                return Some(event);
            }
        }

        None
    }

    /// Collect a data fragment dibit.
    fn feed_data_fragment(&mut self, dibit: Dibit) -> Option<FrameGroupEvent> {
        let result = self.data_fragment.feed(dibit)?;
        self.state = State::VoiceFrame;
        Some(match result {
            Ok(data) => FrameGroupEvent::DataFragment(data),
            Err(err) => FrameGroupEvent::Error(err),
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p25::coding::{golay, hamming as hamming_code};
    use crate::p25::voice::pn::PseudoRandom;

    /// Build a clean voice frame from all-zero IMBE data.
    fn build_zero_voice_frame() -> [Dibit; VOICE_FRAME_DIBITS] {
        build_voice_frame(&[0u32; 8])
    }

    /// Build a voice frame from given chunk values (same as frame.rs test helper).
    fn build_voice_frame(data_chunks: &[u32; 8]) -> [Dibit; VOICE_FRAME_DIBITS] {
        let seed = data_chunks[0] as u16;
        let mut pn = PseudoRandom::new(seed);

        let mut coded = [0u32; 8];
        coded[0] = golay::standard::encode(seed);

        for i in 1..=3 {
            coded[i] = golay::standard::encode(data_chunks[i] as u16) ^ pn.next_23();
        }
        for i in 4..=6 {
            coded[i] = hamming_code::standard::encode(data_chunks[i] as u16) as u32 ^ pn.next_15();
        }
        coded[7] = data_chunks[7];

        scramble_into_dibits(&coded)
    }

    /// Reverse the zigzag interleave (from frame.rs tests).
    fn scramble_into_dibits(coded: &[u32; 8]) -> [Dibit; VOICE_FRAME_DIBITS] {
        let mut hi_bits = [0u8; VOICE_FRAME_DIBITS];
        let mut lo_bits = [0u8; VOICE_FRAME_DIBITS];

        let widths = [23, 23, 23, 23, 15, 15, 15, 7];
        let segments: [&[(usize, bool, usize)]; 8] = [
            &[(0, true, 23)],
            &[(69, false, 1), (0, false, 22)],
            &[(66, false, 2), (1, true, 21)],
            &[(64, false, 3), (1, false, 20)],
            &[(61, false, 4), (2, true, 11)],
            &[(35, false, 13), (2, false, 2)],
            &[(8, false, 15)],
            &[(53, true, 7)],
        ];

        for (chunk_idx, chunk_segments) in segments.iter().enumerate() {
            let chunk_val = coded[chunk_idx];
            let width = widths[chunk_idx];
            let mut bit_pos = width;

            for &(start, start_high, count) in *chunk_segments {
                let mut dibit_idx = start;
                let mut use_high = start_high;

                for _ in 0..count {
                    bit_pos -= 1;
                    let bit = ((chunk_val >> bit_pos) & 1) as u8;

                    if use_high {
                        hi_bits[dibit_idx] = bit;
                    } else {
                        lo_bits[dibit_idx] = bit;
                    }

                    dibit_idx += 3;
                    use_high = !use_high;
                }
            }
        }

        let mut dibits = [Dibit::new(0); VOICE_FRAME_DIBITS];
        for i in 0..VOICE_FRAME_DIBITS {
            dibits[i] = Dibit::new((hi_bits[i] << 1) | lo_bits[i]);
        }
        dibits
    }

    /// Build an extra piece (20 dibits) containing 4 Hamming-encoded hexbits.
    fn build_extra_piece(hexbits: &[u8; 4]) -> Vec<Dibit> {
        let mut dibits = Vec::with_capacity(EXTRA_PIECE_DIBITS);
        for &hb in hexbits {
            let coded = hamming_code::shortened::encode(hb & 0x3F);
            // 10 bits -> 5 dibits
            for i in (0..EXTRA_WORD_DIBITS).rev() {
                dibits.push(Dibit::new(((coded >> (i * 2)) & 0x03) as u8));
            }
        }
        dibits
    }

    /// Build a data fragment (16 dibits = 2 cyclic code words) from two bytes.
    fn build_data_fragment(hi_byte: u8, lo_byte: u8) -> Vec<Dibit> {
        build_data_fragment_with_errors(hi_byte, lo_byte, [0, 0])
    }

    /// Build a data fragment from two bytes, with `errors[i]` XORed into
    /// code word `i`.
    fn build_data_fragment_with_errors(hi_byte: u8, lo_byte: u8, errors: [u16; 2]) -> Vec<Dibit> {
        let mut dibits = Vec::with_capacity(DATA_FRAG_DIBITS * 2);
        for (byte_val, error) in [hi_byte, lo_byte].into_iter().zip(errors) {
            let coded = cyclic::encode(byte_val) ^ error;
            for i in (0..8).rev() {
                dibits.push(Dibit::new(((coded >> (i * 2)) & 0x03) as u8));
            }
        }
        dibits
    }

    /// A 3-bit error pattern the cyclic (16,8,5) decoder cannot correct in
    /// the code word for `byte` (it corrects 2 errors at most).
    fn uncorrectable_error(byte: u8) -> u16 {
        let codeword = cyclic::encode(byte);
        (0..=u16::MAX)
            .find(|pattern| {
                pattern.count_ones() == 3 && cyclic::decode(codeword ^ pattern).is_none()
            })
            .expect("some 3-bit error pattern is uncorrectable")
    }

    /// The 6 extra pieces of an LDU1 carrying a valid link control word.
    fn build_lc_extra_pieces() -> Vec<Vec<Dibit>> {
        let mut hexbit_buf = [Hexbit::default(); 24];
        let lc_bytes = [0x00u8, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01];
        bytes_to_hexbits(&lc_bytes, &mut hexbit_buf[..12]);
        reed_solomon::short::encode(&mut hexbit_buf);
        hexbit_buf
            .chunks(4)
            .map(|piece| {
                build_extra_piece(&[
                    piece[0].bits(),
                    piece[1].bits(),
                    piece[2].bits(),
                    piece[3].bits(),
                ])
            })
            .collect()
    }

    /// Build a whole LDU1 in transmission order: `frame` as each of the 9
    /// voice frames, valid link control, and `data_fragment` as the
    /// low-speed data between frames 8 and 9.
    fn build_ldu1(frame: &[Dibit; VOICE_FRAME_DIBITS], data_fragment: &[Dibit]) -> Vec<Dibit> {
        let extra_pieces = build_lc_extra_pieces();
        let mut dibits = Vec::new();
        for frame_index in 0..9 {
            dibits.extend_from_slice(frame);
            match frame_index {
                1..=6 => dibits.extend_from_slice(&extra_pieces[frame_index - 1]),
                7 => dibits.extend_from_slice(data_fragment),
                _ => {}
            }
        }
        dibits
    }

    /// Feed every dibit and collect the events.
    fn feed_all(recv: &mut FrameGroupReceiver, dibits: &[Dibit]) -> Vec<FrameGroupEvent> {
        dibits
            .iter()
            .filter_map(|&dibit| recv.feed(SoftDibit::hard(dibit)))
            .collect()
    }

    /// The voice frames among `events`.
    fn voice_frames(events: &[FrameGroupEvent]) -> Vec<&VoiceFrame> {
        events
            .iter()
            .filter_map(|event| match event {
                FrameGroupEvent::VoiceFrame(frame) => Some(frame),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn hexbits_to_bytes_basic() {
        // 12 hexbits (72 bits) -> 9 bytes
        let hexbits: Vec<Hexbit> = (0..12).map(Hexbit::new).collect();
        let mut bytes = [0u8; 9];
        hexbits_to_bytes(&hexbits, &mut bytes);

        // hexbit 0 = 0b000000, hexbit 1 = 0b000001 -> 12 bits: 000000_000001
        //   byte 0 = 0b00000000 = 0x00, remaining 4 bits = 0001
        // hexbit 2 = 0b000010 -> 10 bits: 0001_000010
        //   byte 1 = 0b00010000 = 0x10, remaining 2 bits = 10
        // hexbit 3 = 0b000011 -> 8 bits: 10_000011
        //   byte 2 = 0b10000011 = 0x83
        assert_eq!(bytes[0], 0x00);
        assert_eq!(bytes[1], 0x10);
        assert_eq!(bytes[2], 0x83);
    }

    #[test]
    fn hexbits_to_bytes_all_ones() {
        let hexbits = [Hexbit::new(0x3F); 12];
        let mut bytes = [0u8; 9];
        hexbits_to_bytes(&hexbits, &mut bytes);
        // All bits set -> all bytes 0xFF
        assert_eq!(bytes, [0xFF; 9]);
    }

    #[test]
    fn extra_receiver_piece_boundary() {
        let mut extra = ExtraReceiver::new();
        let piece = build_extra_piece(&[0, 0, 0, 0]);

        let mut piece_done_count = 0;
        for dibit in &piece {
            if extra.feed(*dibit) {
                piece_done_count += 1;
            }
        }
        // One piece should trigger one piece_done.
        assert_eq!(piece_done_count, 1);
        assert_eq!(extra.hexbit_count, 4);
    }

    /// A 10-bit word the Hamming (10,6,3) decoder cannot decode: `hexbit`'s
    /// codeword with two bits flipped onto an unused syndrome.
    fn uncorrectable_hamming(hexbit: u8) -> u16 {
        let codeword = hamming_code::shortened::encode(hexbit);
        (0..10)
            .flat_map(|a| (0..a).map(move |b| codeword ^ (1 << a) ^ (1 << b)))
            .find(|&word| hamming_code::shortened::decode(word).is_none())
            .expect("the shortened code has unused syndromes")
    }

    /// A fresh extra receiver fed the 10-bit word `word(index, hexbit)` for
    /// each of the 24 hexbits.
    fn extra_from_words(
        hexbits: &[Hexbit; 24],
        word: impl Fn(usize, Hexbit) -> u16,
    ) -> ExtraReceiver {
        let mut extra = ExtraReceiver::new();
        for (index, hexbit) in hexbits.iter().enumerate() {
            let word = word(index, *hexbit);
            for i in (0..EXTRA_WORD_DIBITS).rev() {
                extra.feed(Dibit::new(((word >> (i * 2)) & 0x03) as u8));
            }
        }
        assert!(extra.complete());
        extra
    }

    /// Feed an LC's 24 hexbits to a fresh extra receiver, with the words
    /// at `erased` replaced by uncorrectable ones, and decode it.
    fn decode_with_erased_words(
        hexbits: &[Hexbit; 24],
        erased: &[usize],
    ) -> Result<LinkControlFields, P25Error> {
        extra_from_words(hexbits, |index, hexbit| {
            if erased.contains(&index) {
                uncorrectable_hamming(hexbit.bits())
            } else {
                hamming_code::shortened::encode(hexbit.bits())
            }
        })
        .decode_link_control()
    }

    /// The 10-bit word SRRCS sends in every Hamming word of the extra
    /// pieces it fills at the end of a transmission (#227): the same on
    /// every recording, and no codeword is within one bit of it.
    const SRRCS_FILL_WORD: u16 = 0x026;

    /// Hamming words (hexbits) per extra piece.
    const WORDS_PER_PIECE: usize = EXTRA_PIECE_DIBITS / EXTRA_WORD_DIBITS;

    /// A fresh extra receiver fed `hexbits`' codewords, with every word
    /// from extra piece `first_fill_piece` (1 to 6) on replaced by
    /// [`SRRCS_FILL_WORD`], as SRRCS fills the last LDU of a transmission.
    fn extra_with_fill(hexbits: &[Hexbit; 24], first_fill_piece: usize) -> ExtraReceiver {
        extra_with_fill_and_fault(hexbits, first_fill_piece, None)
    }

    /// As [`extra_with_fill`], with the word at `fault.0` (before the
    /// fill) replaced by `fault.1`.
    fn extra_with_fill_and_fault(
        hexbits: &[Hexbit; 24],
        first_fill_piece: usize,
        fault: Option<(usize, u16)>,
    ) -> ExtraReceiver {
        let first_fill_word = (first_fill_piece - 1) * WORDS_PER_PIECE;
        extra_from_words(hexbits, |index, hexbit| match fault {
            _ if index >= first_fill_word => SRRCS_FILL_WORD,
            Some((position, word)) if position == index => word,
            _ => hamming_code::shortened::encode(hexbit.bits()),
        })
    }

    #[test]
    fn the_transmitter_fill_word_is_an_erasure() {
        assert_eq!(hamming_code::shortened::decode(SRRCS_FILL_WORD), None);
    }

    #[test]
    fn link_control_decodes_from_a_final_ldu1_filled_from_piece_5() {
        let lc_bytes = [0x00u8, 0x00, 0xB5, 0x00, 0x00, 0x01, 0xDE, 0xAD, 0xBE];
        let mut hexbits = [Hexbit::default(); 24];
        bytes_to_hexbits(&lc_bytes, &mut hexbits[..12]);
        reed_solomon::short::encode(&mut hexbits);

        // Pieces 5 and 6 (fill from voice frame 7): 8 parity erasures, the
        // whole RS (24,12,13) budget, so the rest must be error-free.
        let lc = extra_with_fill(&hexbits, 5)
            .decode_link_control()
            .expect("decodes");
        assert_eq!(lc.raw(), &lc_bytes);

        // The fill leaves no budget (#170): one more fault in pieces 1 to
        // 4 is refused. A wrong hexbit costs 2 · 1 + ⌈3 · 8 / 2⌉ = 14 > 12;
        // an erased word (as on RUSH1M) makes 9 erasures, 14 > 12 again.
        let wrong_hexbit = hamming_code::shortened::encode(hexbits[3].bits() ^ 1);
        let erased_word = uncorrectable_hamming(hexbits[3].bits());
        for faulty_word in [wrong_hexbit, erased_word] {
            assert!(matches!(
                extra_with_fill_and_fault(&hexbits, 5, Some((3, faulty_word)))
                    .decode_link_control(),
                Err(P25Error::RsShortUnrecoverable)
            ));
        }

        // Pieces 2 to 6 (fill from voice frame 4): 20 erasures.
        assert!(matches!(
            extra_with_fill(&hexbits, 2).decode_link_control(),
            Err(P25Error::RsShortUnrecoverable)
        ));
    }

    #[test]
    fn encryption_sync_from_a_final_ldu2_filled_from_piece_5_is_refused() {
        let mut hexbits = [Hexbit::default(); 24];
        for (index, hexbit) in hexbits[..16].iter_mut().enumerate() {
            *hexbit = Hexbit::new(index as u8);
        }
        reed_solomon::medium::encode(&mut hexbits);

        // Pieces 5 and 6 are the 8 parity hexbits of RS (24,16,9): with
        // all of them erased nothing is left to check the data.
        assert!(matches!(
            extra_with_fill(&hexbits, 5).decode_crypto_control(),
            Err(P25Error::RsMediumUnrecoverable)
        ));
        // Without the fill the same word decodes.
        let mut clean = extra_from_words(&hexbits, |_, hexbit| {
            hamming_code::shortened::encode(hexbit.bits())
        });
        assert!(clean.decode_crypto_control().is_ok());
    }

    #[test]
    fn erased_hamming_words_are_filled_in_by_reed_solomon() {
        let lc_bytes = [0x00u8, 0x00, 0xB5, 0x00, 0x00, 0x01, 0xDE, 0xAD, 0xBE];
        let mut hexbits = [Hexbit::default(); 24];
        bytes_to_hexbits(&lc_bytes, &mut hexbits[..12]);
        reed_solomon::short::encode(&mut hexbits);

        // Eight erasures fit the RS (24,12,13) erasure budget (12 of 12);
        // read as errors (zeros), eight are beyond its 6.
        let erased = [0, 2, 5, 9, 13, 17, 20, 23];
        let lc = decode_with_erased_words(&hexbits, &erased).expect("decodes");
        assert_eq!(lc.raw(), &lc_bytes);

        // A ninth is beyond the budget.
        let erased = [0, 2, 5, 9, 13, 17, 20, 23, 1];
        assert!(matches!(
            decode_with_erased_words(&hexbits, &erased),
            Err(P25Error::RsShortUnrecoverable)
        ));
    }

    #[test]
    fn extra_receiver_full_lc_decode() {
        let mut extra = ExtraReceiver::new();

        // Build 24 hexbits: 12 data + 12 parity for RS short.
        let mut hexbit_buf = [Hexbit::default(); 24];
        // Set some data bytes that form a valid LC.
        let lc_bytes = [0x00u8, 0x00, 0xB5, 0x00, 0x00, 0x01, 0xDE, 0xAD, 0xBE];
        // Convert bytes to hexbits.
        bytes_to_hexbits(&lc_bytes, &mut hexbit_buf[..12]);
        // Encode RS parity.
        reed_solomon::short::encode(&mut hexbit_buf);

        // Build 6 extra pieces from the 24 hexbits.
        for piece_idx in 0..6 {
            let start = piece_idx * 4;
            let piece_hexbits = [
                hexbit_buf[start].bits(),
                hexbit_buf[start + 1].bits(),
                hexbit_buf[start + 2].bits(),
                hexbit_buf[start + 3].bits(),
            ];
            let piece_dibits = build_extra_piece(&piece_hexbits);

            for dibit in &piece_dibits {
                extra.feed(*dibit);
            }
        }

        assert!(extra.complete());
        let lc = extra.decode_link_control().unwrap();
        assert_eq!(
            lc.opcode(),
            crate::p25::voice::control::LinkControlOpcode::GroupVoiceTraffic
        );
    }

    #[test]
    fn data_fragment_decode() {
        let mut frag = DataFragmentReceiver::new();
        let dibits = build_data_fragment(0xAB, 0xCD);

        let mut result = None;
        for dibit in &dibits {
            if let Some(r) = frag.feed(*dibit) {
                result = Some(r);
            }
        }

        assert_eq!(result.unwrap().unwrap(), 0xABCD);
    }

    #[test]
    fn frame_group_receiver_counts_frames() {
        let mut recv = FrameGroupReceiver::new(FrameGroupType::LinkControl, VoiceDecoding::Soft);

        let frame = build_zero_voice_frame();

        // Feed frame 1.
        let mut events = Vec::new();
        for dibit in &frame {
            if let Some(event) = recv.feed(SoftDibit::hard(*dibit)) {
                events.push(event);
            }
        }
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], FrameGroupEvent::VoiceFrame(_)));
        assert_eq!(recv.frame_index, 1);
        assert!(!recv.is_done());
    }

    #[test]
    fn frame_group_receiver_full_ldu1() {
        let mut recv = FrameGroupReceiver::new(FrameGroupType::LinkControl, VoiceDecoding::Soft);
        let ldu1 = build_ldu1(&build_zero_voice_frame(), &build_data_fragment(0x42, 0x37));

        let events = feed_all(&mut recv, &ldu1);

        assert!(recv.is_done());

        // Count event types.
        let lc_events = events
            .iter()
            .filter(|e| matches!(e, FrameGroupEvent::LinkControl(_)))
            .count();
        let data_events: Vec<u16> = events
            .iter()
            .filter_map(|e| match e {
                FrameGroupEvent::DataFragment(data) => Some(*data),
                _ => None,
            })
            .collect();
        let errors: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                FrameGroupEvent::Error(err) => Some(format!("{err}")),
                _ => None,
            })
            .collect();

        assert_eq!(voice_frames(&events).len(), 9, "expected 9 voice frames");
        assert_eq!(lc_events, 1, "expected 1 link control event");
        assert_eq!(data_events, [0x4237], "expected 1 data fragment event");
        assert!(errors.is_empty(), "expected no errors, got: {errors:?}");
    }

    /// Decode an LDU1 whose low-speed data carries `errors`, and check
    /// that the LSD is reported as an error while voice frame 9 still
    /// decodes cleanly, at its place.
    fn assert_frame_9_aligned_despite_lsd_errors(errors: [u16; 2]) {
        let frame = build_voice_frame(&[0x123, 0x456, 0x789, 0xABC, 0x1F0, 0x2E1, 0x3D2, 0x55]);
        let expected = VoiceFrame::decode(&frame.map(SoftDibit::hard), VoiceDecoding::Soft);
        let mut recv = FrameGroupReceiver::new(FrameGroupType::LinkControl, VoiceDecoding::Soft);
        let ldu1 = build_ldu1(&frame, &build_data_fragment_with_errors(0x42, 0x37, errors));

        let events = feed_all(&mut recv, &ldu1);

        let frames = voice_frames(&events);
        assert_eq!(frames.len(), 9, "expected 9 voice frames");
        let frame_9 = frames[8];
        assert_eq!(
            frame_9.chunks, expected.chunks,
            "voice frame 9 must stay aligned"
        );
        assert_eq!(
            frame_9.total_errors(),
            0,
            "voice frame 9 must decode cleanly"
        );
        let lsd_errors = events
            .iter()
            .filter(|e| matches!(e, FrameGroupEvent::Error(P25Error::CyclicUnrecoverable)))
            .count();
        assert_eq!(lsd_errors, 1, "the failed low-speed data is reported once");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, FrameGroupEvent::DataFragment(_))),
            "no data fragment from a failed code word"
        );
        assert!(recv.is_done());
    }

    #[test]
    fn failed_first_lsd_code_word_keeps_voice_frame_9_aligned() {
        assert_frame_9_aligned_despite_lsd_errors([uncorrectable_error(0x42), 0]);
    }

    #[test]
    fn failed_second_lsd_code_word_keeps_voice_frame_9_aligned() {
        assert_frame_9_aligned_despite_lsd_errors([0, uncorrectable_error(0x37)]);
    }

    #[test]
    fn data_fragment_waits_for_both_code_words_when_the_first_fails() {
        let mut frag = DataFragmentReceiver::new();
        let dibits = build_data_fragment_with_errors(0xAB, 0xCD, [uncorrectable_error(0xAB), 0]);

        let (last, rest) = dibits.split_last().unwrap();
        for dibit in rest {
            assert!(frag.feed(*dibit).is_none(), "no result before 16 dibits");
        }
        assert!(matches!(
            frag.feed(*last),
            Some(Err(P25Error::CyclicUnrecoverable))
        ));
    }

    #[test]
    fn data_fragment_corrects_two_errors_per_code_word() {
        let mut frag = DataFragmentReceiver::new();
        let dibits = build_data_fragment_with_errors(0xAB, 0xCD, [0x8001, 0x0180]);

        let result = dibits.iter().find_map(|dibit| frag.feed(*dibit));

        assert_eq!(result.unwrap().unwrap(), 0xABCD);
    }

    /// Convert bytes to hexbits (6 bits each, MSB first).
    fn bytes_to_hexbits(bytes: &[u8], hexbits: &mut [Hexbit]) {
        let mut bit_accumulator: u32 = 0;
        let mut bits_available: usize = 0;
        let mut hexbit_index = 0;

        for &byte in bytes {
            bit_accumulator = (bit_accumulator << 8) | u32::from(byte);
            bits_available += 8;

            while bits_available >= 6 && hexbit_index < hexbits.len() {
                bits_available -= 6;
                hexbits[hexbit_index] =
                    Hexbit::new(((bit_accumulator >> bits_available) & 0x3F) as u8);
                hexbit_index += 1;
            }
        }
    }
}
