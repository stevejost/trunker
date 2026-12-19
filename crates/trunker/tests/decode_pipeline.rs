//! Integration test: end-to-end decode of a synthetic P25 TSDU.
//!
//! Constructs a realistic P25 data stream (NID + coded TSBK with
//! status symbols inserted at the correct positions) and feeds it
//! through the full protocol decode pipeline to verify JSON output.

mod synthetic;

use trunker::p25::consts::SYNC_SYMBOLS;
use trunker::p25::ident::IdentTable;
use trunker::p25::receiver::{DataUnitReceiver, ReceiverEvent};
use trunker::p25::soft::SoftDibit;
use trunker::p25::status::{StatusDeinterleaver, StreamSymbol};
use trunker::p25::tsbk::{TsbkOpcode, TsbkPayload};
use trunker::p25::types::Nac;

use synthetic::DUID_TSDU;

/// Full pipeline: construct a synthetic TSDU, insert status symbols,
/// strip them back out, decode the NID and TSBK, verify JSON output.
#[test]
fn decode_synthetic_tsdu_through_full_pipeline() {
    let nac_value: u16 = 0x293;

    // 1. Build the raw data stream: NID dibits + coded TSBK dibits.
    // RFSS status broadcast: last_block=1, opcode=0x3A -> 0xBA
    let payload: [u8; 8] = [0xCC, 0x10, 0xAA, 0xE7, 0x18, 0xD5, 0x73, 0x51];
    let block = synthetic::tsbk_data(0xBA, payload);
    let mut raw_data = synthetic::nid_dibits(nac_value, DUID_TSDU);
    raw_data.extend(synthetic::coded_tsbk(&block));

    // 2. The transmitted TSDU after its frame sync: the same data with
    // status symbols inserted.
    let transmitted = &synthetic::tsdu(nac_value, &[block])[SYNC_SYMBOLS..];

    // 3. Run through StatusDeinterleaver to strip status symbols.
    let mut status_deinterleaver = StatusDeinterleaver::new();
    let mut data_dibits = Vec::new();
    for &dibit in transmitted {
        match status_deinterleaver.feed(SoftDibit::hard(dibit)) {
            StreamSymbol::Data(d) => data_dibits.push(d),
            StreamSymbol::Status(_) => { /* discard */ }
        }
    }

    // Verify we recovered the original data.
    assert_eq!(data_dibits.len(), raw_data.len());
    let recovered: Vec<_> = data_dibits.iter().map(|symbol| symbol.dibit()).collect();
    assert_eq!(recovered, raw_data);

    // 4. Feed into DataUnitReceiver.
    let mut receiver = DataUnitReceiver::default();
    let mut events = Vec::new();
    for &dibit in &data_dibits {
        if let Some(event) = receiver.feed(dibit) {
            events.push(event);
        }
    }

    // Should get: NID event + TSBK event.
    assert_eq!(events.len(), 2);

    // 5. Verify NID.
    let nid = match &events[0] {
        ReceiverEvent::Nid(nid) => {
            assert_eq!(nid.access_code, Nac::new(nac_value));
            assert!(nid.data_unit.is_trunking_signaling());
            *nid
        }
        other => panic!("expected Nid event, got {other:?}"),
    };

    // 6. Verify TSBK.
    let tsbk = match &events[1] {
        ReceiverEvent::Tsbk(tsbk) => {
            assert!(tsbk.header.last_block);
            assert_eq!(tsbk.header.opcode, TsbkOpcode::RfssStatusBroadcast);
            tsbk
        }
        other => panic!("expected Tsbk event, got {other:?}"),
    };

    match &tsbk.payload {
        TsbkPayload::RfssStatusBroadcast {
            system_id,
            rfss_id,
            site_id,
            channel,
            ..
        } => {
            assert_eq!(system_id.value(), 0x0AA);
            assert_eq!(rfss_id.value(), 0xE7);
            assert_eq!(site_id.value(), 0x18);
            assert_eq!(channel.value(), 0xD573);
        }
        other => panic!("expected RfssStatusBroadcast payload, got {other:?}"),
    }

    // 7. Verify JSON output.
    let ident_table = IdentTable::new();
    let json = trunker::output::json::to_json_line(nid.access_code, tsbk, &ident_table);

    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["nac"], "0x293");
    assert_eq!(v["name"], "RFSS_STS_BCST");
    assert_eq!(v["opcode"], "0x3A");
    assert_eq!(v["system_id"], "0x0AA");
    assert_eq!(v["rfss_id"], 0xE7);
    assert_eq!(v["site_id"], 0x18);
    assert_eq!(v["channel"], 0xD573);
    assert!(v["frequency"].is_null());
    assert!(!json.contains('\n'));
}

/// Test with identifier table populated: frequencies should resolve.
#[test]
fn decode_grant_with_frequency_resolution() {
    let nac_value: u16 = 0x293;

    // First TSBK: identifier update (last_block=0, opcode=0x3D -> 0x3D)
    // Uses the p25.rs test vector: id=6, bw=12500, spacing=6250, base=851006250
    let ident_payload: [u8; 8] = [0x63, 0x22, 0xD0, 0x32, 0x0A, 0x25, 0x10, 0xA2];
    let ident = synthetic::tsbk_data(0x3D, ident_payload);

    // Second TSBK: group voice grant (last_block=1, opcode=0x00 -> 0x80)
    // Channel 0x6009 (id=6, index=9), talkgroup=100, source=12345
    let grant_payload: [u8; 8] = [
        0x00, // service options
        0x60, 0x09, // channel 0x6009
        0x00, 0x64, // talkgroup 100
        0x00, 0x30, 0x39, // source 12345
    ];
    let grant = synthetic::tsbk_data(0x80, grant_payload);

    // The transmitted TSDU after its frame sync; strip the status symbols.
    let transmitted = &synthetic::tsdu(nac_value, &[ident, grant])[SYNC_SYMBOLS..];
    let mut status_deinterleaver = StatusDeinterleaver::new();
    let mut data_dibits = Vec::new();
    for &dibit in transmitted {
        if let StreamSymbol::Data(d) = status_deinterleaver.feed(SoftDibit::hard(dibit)) {
            data_dibits.push(d);
        }
    }

    // Feed into receiver.
    let mut receiver = DataUnitReceiver::default();
    let mut events = Vec::new();
    for &dibit in &data_dibits {
        if let Some(event) = receiver.feed(dibit) {
            events.push(event);
        }
    }

    // Should get: NID + ident TSBK + grant TSBK.
    assert_eq!(events.len(), 3);
    assert!(matches!(&events[0], ReceiverEvent::Nid(_)));

    let nac = match &events[0] {
        ReceiverEvent::Nid(nid) => nid.access_code,
        _ => unreachable!(),
    };

    // Populate identifier table from first TSBK.
    let mut ident_table = IdentTable::new();
    let ident_tsbk = match &events[1] {
        ReceiverEvent::Tsbk(tsbk) => {
            assert_eq!(tsbk.header.opcode, TsbkOpcode::IdentifierUpdate);
            assert!(!tsbk.header.last_block);
            ident_table.update(tsbk);
            tsbk
        }
        other => panic!("expected ident TSBK, got {other:?}"),
    };

    // Verify ident table was populated.
    let entry = ident_table
        .get(6)
        .expect("identifier 6 should be populated");
    assert_eq!(entry.base_frequency, 851_006_250);
    assert_eq!(entry.channel_spacing, 6_250);

    // Verify grant TSBK with frequency resolution.
    let grant_tsbk = match &events[2] {
        ReceiverEvent::Tsbk(tsbk) => {
            assert_eq!(tsbk.header.opcode, TsbkOpcode::GroupVoiceChannelGrant);
            assert!(tsbk.header.last_block);
            tsbk
        }
        other => panic!("expected grant TSBK, got {other:?}"),
    };

    // JSON output should have resolved frequency.
    let json = trunker::output::json::to_json_line(nac, grant_tsbk, &ident_table);
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();

    assert_eq!(v["name"], "GRP_V_CH_GRANT");
    assert_eq!(v["channel"], 0x6009);
    assert_eq!(v["talkgroup"], 100);
    assert_eq!(v["source"], 12345);

    // Channel 0x6009: identifier=6, index=9
    // freq = 851006250 + 6250 * 9 = 851062500 Hz = 851.0625 MHz
    let freq = v["frequency"]
        .as_f64()
        .expect("frequency should be resolved");
    assert!((freq - 851.0625).abs() < 0.0001);

    // Also verify ident TSBK JSON.
    let ident_json = trunker::output::json::to_json_line(nac, ident_tsbk, &ident_table);
    let iv: serde_json::Value = serde_json::from_str(&ident_json).unwrap();
    assert_eq!(iv["name"], "IDEN_UP");
    assert_eq!(iv["identifier"], 6);
    assert_eq!(iv["bandwidth"], 12_500);
    assert_eq!(iv["base_frequency"], 851_006_250u64);
}
