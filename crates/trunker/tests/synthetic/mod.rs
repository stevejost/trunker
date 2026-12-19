//! Builders for synthetic P25 Phase 1 data units, as dibits ready for
//! `cqpsk_modulate`, shared by the integration tests that decode a
//! synthesized signal.
//!
//! Each builder is the transmit side of a decoder in the library, built
//! from the library's public encoders (trellis, interleave, BCH, Golay,
//! Hamming, Reed-Solomon, cyclic, the TSBK encoder of `p25 debug`). A
//! data unit is frame sync (TIA-102.BAAA-B §7.3), NID (§7.5) and payload,
//! with a status symbol as every 36th dibit (§7.4). The voice frame
//! interleave is read back from the library's own deinterleaver, so these
//! builders do not check it; the deinterleaver's unit tests do.
//!
//! Committed tests must give these builders synthetic IDs only.

// Each test binary uses only part of this module.
#![allow(dead_code)]

use std::f64::consts::TAU;
use std::sync::LazyLock;

use num_complex::Complex;
use trunker::debug::probe::pulse::encode_tsbk;
use trunker::p25::coding::{cyclic, golay, hamming, reed_solomon};
use trunker::p25::consts::{DIBITS_PER_STATUS_UPDATE, FRAME_SYNC, SYNC_SYMBOLS};
use trunker::p25::crc;
use trunker::p25::nid::{DataUnit, NidWord};
use trunker::p25::types::{Dibit, Hexbit, Nac};
use trunker::p25::voice::descramble::{VOICE_FRAME_DIBITS, descramble};
use trunker::p25::voice::pn::PseudoRandom;

/// Dibits of a NID (64 bits).
const NID_DIBITS: usize = 32;

/// The status symbol value written; receivers discard it.
const STATUS_SYMBOL: Dibit = Dibit::new(0b11);

/// DUID of a voice header (HDU).
pub const DUID_HDU: u8 = 0x0;
/// DUID of a simple terminator (TDU).
pub const DUID_TDU: u8 = 0x3;
/// DUID of a logical link data unit 1 (LDU1, link control).
pub const DUID_LDU1: u8 = 0x5;
/// DUID of a trunking signaling data unit (TSDU).
pub const DUID_TSDU: u8 = 0x7;
/// DUID of a logical link data unit 2 (LDU2, encryption sync).
pub const DUID_LDU2: u8 = 0xA;

/// Null dibits after the HDU's header code word (10 null bits).
const HDU_NULL_DIBITS: usize = 5;

/// Null dibits after a TDU's NID (28 null bits).
const TDU_NULL_DIBITS: usize = 14;

/// Algorithm ID of unencrypted traffic.
pub const ALGORITHM_CLEAR: u8 = 0x80;

/// Bytes of a TSBK before its CRC: opcode octet, MFID, 8 argument octets.
pub const TSBK_DATA_BYTES: usize = 10;

/// Voice frames per LDU.
pub const FRAMES_PER_LDU: usize = 9;

/// The 8 data chunks u_0..u_7 of one IMBE voice frame (12, 12, 12, 12,
/// 11, 11, 11 and 7 bits).
pub type ImbeChunks = [u32; 8];

/// Alternating outer constellation points, for idle (no data unit) time.
pub fn idle(index: usize) -> Dibit {
    Dibit::new(if index.is_multiple_of(2) { 0b01 } else { 0b11 })
}

/// `count` idle dibits.
pub fn idle_dibits(count: usize) -> Vec<Dibit> {
    (0..count).map(idle).collect()
}

/// The low `count` dibits of `word`, most significant first.
pub fn word_dibits(word: u64, count: usize) -> impl Iterator<Item = Dibit> {
    (0..count)
        .rev()
        .map(move |i| Dibit::new(((word >> (2 * i)) & 0x03) as u8))
}

/// The NID for `nac` and `duid` as transmitted: BCH codeword and the
/// TIA-102.BAAA-B Table 18 P bit.
pub fn nid_dibits(nac: u16, duid: u8) -> Vec<Dibit> {
    let nid = NidWord::encode(Nac::new(nac), DataUnit::from_bits(duid)).value();
    word_dibits(nid, NID_DIBITS).collect()
}

/// A whole data unit: frame sync, the NID for `nac` and `duid`, then
/// `payload`, with status symbols inserted.
pub fn data_unit(nac: u16, duid: u8, payload: &[Dibit]) -> Vec<Dibit> {
    let data = word_dibits(FRAME_SYNC, SYNC_SYMBOLS)
        .chain(nid_dibits(nac, duid))
        .chain(payload.iter().copied());
    let mut output = Vec::new();
    for dibit in data {
        output.push(dibit);
        if (output.len() + 1).is_multiple_of(DIBITS_PER_STATUS_UPDATE) {
            output.push(STATUS_SYMBOL);
        }
    }
    output
}

// ---------------------------------------------------------------------------
// Trunking signaling
// ---------------------------------------------------------------------------

/// A standard (MFID 0) TSBK's data octets: `octet0` (last-block flag and
/// opcode), the MFID, then `arguments`.
pub fn tsbk_data(octet0: u8, arguments: [u8; 8]) -> [u8; TSBK_DATA_BYTES] {
    let mut data = [0u8; TSBK_DATA_BYTES];
    data[0] = octet0;
    data[2..].copy_from_slice(&arguments);
    data
}

/// One TSBK's 98 transmitted dibits: CRC-16 appended, trellis coded and
/// interleaved (TIA-102.AABB-B §2.1).
pub fn coded_tsbk(data: &[u8; TSBK_DATA_BYTES]) -> Vec<Dibit> {
    let mut bytes = [0u8; TSBK_DATA_BYTES + 2];
    bytes[..TSBK_DATA_BYTES].copy_from_slice(data);
    bytes[TSBK_DATA_BYTES..].copy_from_slice(&crc::crc16(data).to_be_bytes());
    encode_tsbk(&bytes)
}

/// A TSDU carrying `tsbks` in order. Each TSBK's opcode octet must carry
/// its own last-block flag.
pub fn tsdu(nac: u16, tsbks: &[[u8; TSBK_DATA_BYTES]]) -> Vec<Dibit> {
    let payload: Vec<Dibit> = tsbks.iter().flat_map(coded_tsbk).collect();
    data_unit(nac, DUID_TSDU, &payload)
}

// ---------------------------------------------------------------------------
// Voice
// ---------------------------------------------------------------------------

/// Pack bytes into hexbits, most significant bit first.
fn bytes_to_hexbits(bytes: &[u8], hexbits: &mut [Hexbit]) {
    let mut accumulator: u32 = 0;
    let mut bits = 0;
    let mut output = hexbits.iter_mut();
    for &byte in bytes {
        accumulator = (accumulator << 8) | u32::from(byte);
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            if let Some(hexbit) = output.next() {
                *hexbit = Hexbit::new(((accumulator >> bits) & 0x3F) as u8);
            }
        }
    }
}

/// Coded bits of the chunks u_0..u_7: Golay (23,12), Hamming (15,11),
/// and u_7 uncoded. They fill the frame's 144 bits.
const CODED_CHUNK_BITS: [usize; 8] = [23, 23, 23, 23, 15, 15, 15, 7];

/// Where each coded bit of a voice frame is sent: `[chunk][bit]` (bit 0
/// the LSB) to (dibit index, the bit's mask in that dibit).
type InterleaveMap = [[(usize, u8); 23]; 8];

/// The voice frame interleave, read once off the library's [`descramble`].
static INTERLEAVE_MAP: LazyLock<InterleaveMap> = LazyLock::new(interleave_map);

/// Read the interleave off [`descramble`] one set bit at a time, and check
/// that every one of the 144 bits belongs to exactly one chunk bit.
fn interleave_map() -> InterleaveMap {
    let mut map = [[(usize::MAX, 0); 23]; 8];
    let mut placed = 0;
    for dibit in 0..VOICE_FRAME_DIBITS {
        for mask in [0b10, 0b01] {
            let mut probe = [Dibit::new(0); VOICE_FRAME_DIBITS];
            probe[dibit] = Dibit::new(mask);
            for (chunk, bits) in map.iter_mut().enumerate() {
                let word = descramble(&probe, chunk);
                if word != 0 {
                    bits[word.trailing_zeros() as usize] = (dibit, mask);
                    placed += 1;
                }
            }
        }
    }
    // 144 placements filling all 144 chunk bits: a one-to-one map.
    assert_eq!(placed, 2 * VOICE_FRAME_DIBITS, "frame bits placed");
    for (bits, count) in map.iter().zip(CODED_CHUNK_BITS) {
        assert!(
            bits[..count]
                .iter()
                .all(|&(dibit, _)| dibit < VOICE_FRAME_DIBITS)
        );
    }
    map
}

/// One IMBE voice frame's 72 dibits: Golay and Hamming coded, PN
/// scrambled with the seed u_0, and interleaved (the inverse of
/// `VoiceFrame::decode`).
pub fn voice_frame(chunks: &ImbeChunks) -> [Dibit; VOICE_FRAME_DIBITS] {
    let mut frame = [0u8; VOICE_FRAME_DIBITS];
    for (chunk, (word, bits)) in code_chunks(chunks).iter().zip(&*INTERLEAVE_MAP).enumerate() {
        for (bit, &(dibit, mask)) in bits[..CODED_CHUNK_BITS[chunk]].iter().enumerate() {
            if (word >> bit) & 1 != 0 {
                frame[dibit] |= mask;
            }
        }
    }
    frame.map(Dibit::new)
}

/// The coded chunks of a voice frame: u_0 Golay coded, u_1..u_3 Golay and
/// u_4..u_6 Hamming coded and PN scrambled with the seed u_0, and u_7 as
/// it is (TIA-102.BAAA-B §7.5).
fn code_chunks(chunks: &ImbeChunks) -> [u32; 8] {
    let seed = chunks[0] as u16;
    let mut pn = PseudoRandom::new(seed);
    let mut coded = [0u32; 8];
    coded[0] = golay::standard::encode(seed);
    for index in 1..=3 {
        coded[index] = golay::standard::encode(chunks[index] as u16) ^ pn.next_23();
    }
    for index in 4..=6 {
        coded[index] = u32::from(hamming::standard::encode(chunks[index] as u16)) ^ pn.next_15();
    }
    coded[7] = chunks[7];
    coded
}

/// The 24 hexbits of an LDU's extra pieces as transmitted: each hexbit
/// Hamming (10,6,3) coded into 5 dibits.
fn extra_pieces(hexbits: &[Hexbit; 24]) -> Vec<Vec<Dibit>> {
    hexbits
        .chunks(4)
        .map(|piece| {
            piece
                .iter()
                .flat_map(|hexbit| {
                    word_dibits(u64::from(hamming::shortened::encode(hexbit.bits())), 5)
                })
                .collect()
        })
        .collect()
}

/// The extra pieces of an LDU1: a 9-byte link control word, RS (24,12,13)
/// coded.
pub fn link_control_pieces(link_control: &[u8; 9]) -> Vec<Vec<Dibit>> {
    let mut hexbits = [Hexbit::default(); 24];
    bytes_to_hexbits(link_control, &mut hexbits[..12]);
    reed_solomon::short::encode(&mut hexbits);
    extra_pieces(&hexbits)
}

/// The extra pieces of an LDU2: 12 bytes of encryption sync (MI,
/// algorithm ID, key ID), RS (24,16,9) coded.
pub fn encryption_sync_pieces(encryption_sync: &[u8; 12]) -> Vec<Vec<Dibit>> {
    let mut hexbits = [Hexbit::default(); 24];
    bytes_to_hexbits(encryption_sync, &mut hexbits[..16]);
    reed_solomon::medium::encode(&mut hexbits);
    extra_pieces(&hexbits)
}

/// Low-speed data: two bytes, each cyclic (16,8,5) coded into 8 dibits.
fn low_speed_data(bytes: [u8; 2]) -> Vec<Dibit> {
    bytes
        .iter()
        .flat_map(|&byte| word_dibits(u64::from(cyclic::encode(byte)), 8))
        .collect()
}

/// An LDU1 or LDU2 (by `duid`): 9 voice frames with the 6 extra pieces
/// after frames 2 to 7 and the low-speed data after frame 8.
pub fn ldu(
    nac: u16,
    duid: u8,
    frames: &[ImbeChunks; FRAMES_PER_LDU],
    pieces: &[Vec<Dibit>],
) -> Vec<Dibit> {
    let mut payload = Vec::new();
    for (index, chunks) in frames.iter().enumerate() {
        payload.extend(voice_frame(chunks));
        match index {
            1..=6 => payload.extend(&pieces[index - 1]),
            7 => payload.extend(low_speed_data([0, 0])),
            _ => {}
        }
    }
    data_unit(nac, duid, &payload)
}

/// A voice header (HDU) for a clear call to `talkgroup`: MI, MFID,
/// algorithm ID, key ID and talkgroup, RS (36,20,17) coded, each hexbit
/// Golay (18,6,8) coded into 9 dibits.
pub fn hdu(nac: u16, talkgroup: u16) -> Vec<Dibit> {
    let mut header = [0u8; 15];
    header[10] = ALGORITHM_CLEAR;
    header[13..15].copy_from_slice(&talkgroup.to_be_bytes());
    let mut hexbits = [Hexbit::default(); 36];
    bytes_to_hexbits(&header, &mut hexbits[..20]);
    reed_solomon::long::encode(&mut hexbits);
    let mut payload: Vec<Dibit> = hexbits
        .iter()
        .flat_map(|hexbit| word_dibits(u64::from(golay::shortened::encode(hexbit.bits())), 9))
        .collect();
    payload.extend(std::iter::repeat_n(Dibit::new(0), HDU_NULL_DIBITS));
    data_unit(nac, DUID_HDU, &payload)
}

/// A simple terminator (TDU).
pub fn tdu(nac: u16) -> Vec<Dibit> {
    data_unit(nac, DUID_TDU, &[Dibit::new(0); TDU_NULL_DIBITS])
}

// ---------------------------------------------------------------------------
// Wideband
// ---------------------------------------------------------------------------

/// A wideband capture at `sample_rate` of `channels`: each baseband
/// shifted by its offset from the center (hertz), shorter ones padded
/// with silence, summed and scaled by the number of channels.
pub fn mix(channels: &[(Vec<Complex<f32>>, f64)], sample_rate: u32) -> Vec<Complex<f32>> {
    let length = channels
        .iter()
        .map(|(baseband, _)| baseband.len())
        .max()
        .unwrap_or(0);
    let scale = 1.0 / channels.len() as f32;
    (0..length)
        .map(|n| {
            let mut sum = Complex::new(0.0, 0.0);
            for (baseband, offset) in channels {
                let phase = TAU * offset * n as f64 / f64::from(sample_rate);
                let tone = Complex::new(phase.cos() as f32, phase.sin() as f32);
                sum += baseband.get(n).copied().unwrap_or_default() * tone;
            }
            sum * scale
        })
        .collect()
}
