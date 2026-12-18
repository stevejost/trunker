//! The probe's test points: which exist, and the files they write.
//!
//! A stream tap writes `<id>_<name>.bin` (packed little-endian records,
//! one per sample or symbol) and `<id>_<name>.json` (its header: rate,
//! record layout, record count). TP1 writes a CF32 file with an IF clip
//! sidecar instead, so it can be probed again with `--clip`. Event taps
//! write `<id>_<name>.jsonl`.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::pipeline::Modulation;

/// A test point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TapId {
    /// TP1: the 24 kHz IF after the NCO and decimator.
    If,
    /// TP2: the CQPSK AGC output and gain.
    Agc,
    /// TP3: the CQPSK receive filter output.
    RxFilter,
    /// TP4: the Gardner loop, per symbol.
    Gardner,
    /// TP5: re-encoded TSDUs with their IF, for a pulse fit.
    Pulse,
    /// TP6: differential product and Costas loop, per symbol.
    Carrier,
    /// TP7: soft level and decision, per symbol.
    Slicer,
    /// TP8: frame sync detections.
    Sync,
    /// TP9: NIDs, flywheel and decoded data units.
    Framing,
    /// TP10: the C4FM discriminator and baseband.
    C4fm,
}

/// Every tap: id, short name, what it records.
pub const TAPS: [(TapId, &str, &str); 10] = [
    (
        TapId::If,
        "if",
        "24 kHz IF after the NCO and decimator, CF32",
    ),
    (
        TapId::Agc,
        "agc",
        "CQPSK AGC output re, im and gain, per IF sample",
    ),
    (
        TapId::RxFilter,
        "rxf",
        "CQPSK receive filter output re, im, per IF sample",
    ),
    (
        TapId::Gardner,
        "gardner",
        "Gardner per symbol: IF time, symbol, mu, omega, errors",
    ),
    (
        TapId::Pulse,
        "pulse",
        "Re-encoded TSDUs with their raw IF, for a pulse fit",
    ),
    (
        TapId::Carrier,
        "carrier",
        "Differential product and Costas state, per symbol",
    ),
    (TapId::Slicer, "slicer", "Soft level and dibit, per symbol"),
    (TapId::Sync, "sync", "Frame sync detections (JSONL)"),
    (
        TapId::Framing,
        "framing",
        "NIDs, flywheel coasts, resets and data units (JSONL)",
    ),
    (
        TapId::C4fm,
        "c4fm",
        "C4FM discriminator and baseband, per IF sample",
    ),
];

impl TapId {
    /// The tap's number, 1 for TP1.
    pub fn number(self) -> usize {
        self as usize + 1
    }

    /// The tap's short name.
    pub fn name(self) -> &'static str {
        TAPS[self as usize].1
    }

    /// File stem of the tap's output, e.g. `tp2_agc`.
    pub fn stem(self) -> String {
        format!("tp{}_{}", self.number(), self.name())
    }

    /// Whether the tap exists in the `modulation` receiver chain.
    pub fn applies_to(self, modulation: Modulation) -> bool {
        match self {
            Self::Agc | Self::RxFilter | Self::Gardner | Self::Pulse | Self::Carrier => {
                modulation == Modulation::Cqpsk
            }
            Self::C4fm => modulation == Modulation::C4fm,
            Self::If | Self::Slicer | Self::Sync | Self::Framing => true,
        }
    }
}

/// Parse a `--tap` list for a `modulation` decode: names (`agc`), ids
/// (`TP2`, `tp2`), or `all` for every tap of that modulation.
pub fn parse_taps(items: &[String], modulation: Modulation) -> Result<Vec<TapId>> {
    let mut taps = Vec::new();
    for item in items.iter().map(|item| item.trim().to_ascii_lowercase()) {
        if item == "all" {
            let all = TAPS.iter().map(|(id, ..)| *id);
            taps.extend(all.filter(|id| id.applies_to(modulation)));
            continue;
        }
        let Some((id, ..)) = TAPS
            .iter()
            .find(|(id, name, _)| *name == item || format!("tp{}", id.number()) == item)
        else {
            let names: Vec<&str> = TAPS.iter().map(|(_, name, _)| *name).collect();
            bail!(
                "unknown tap '{item}': use TP1..TP10, all, or one of {}",
                names.join(", ")
            );
        };
        if !id.applies_to(modulation) {
            bail!(
                "tap {item} (TP{}) is not in the {modulation:?} receiver chain",
                id.number()
            );
        }
        taps.push(*id);
    }
    taps.sort();
    taps.dedup();
    Ok(taps)
}

/// The type of a stream tap record's field (little-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldType {
    /// 32-bit float.
    F32,
    /// 64-bit float.
    F64,
    /// Unsigned byte.
    U8,
}

impl FieldType {
    /// Bytes the field takes.
    pub fn bytes(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::F64 => 8,
            Self::U8 => 1,
        }
    }

    /// The type's name in a tap header (as NumPy spells it, less the
    /// byte order).
    pub fn name(self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::F64 => "f64",
            Self::U8 => "u8",
        }
    }
}

/// One field of a stream tap's record: its name and type.
pub type Field = (&'static str, FieldType);

/// Record layout of each stream tap.
pub fn fields(tap: TapId) -> &'static [Field] {
    use FieldType::{F32, F64, U8};
    match tap {
        TapId::If | TapId::RxFilter => &[("re", F32), ("im", F32)],
        TapId::Agc => &[("re", F32), ("im", F32), ("gain", F32)],
        TapId::Gardner => &[
            ("if_time", F64),
            ("re", F32),
            ("im", F32),
            ("mu", F32),
            ("omega", F32),
            ("raw_error", F32),
            ("error", F32),
        ],
        TapId::Carrier => &[
            ("product_re", F32),
            ("product_im", F32),
            ("phase", F32),
            ("frequency", F32),
            ("detector", F32),
            ("afc_hz", F32),
        ],
        TapId::Slicer => &[("level", F32), ("dibit", U8)],
        TapId::C4fm => &[("discriminator", F32), ("baseband", F32)],
        TapId::Pulse | TapId::Sync | TapId::Framing => &[],
    }
}

/// Bytes of one record of `fields`.
fn record_bytes(fields: &[Field]) -> usize {
    fields.iter().map(|(_, kind)| kind.bytes()).sum()
}

/// A stream tap's open data file.
pub struct StreamTap {
    tap: TapId,
    path: PathBuf,
    writer: BufWriter<File>,
    records: u64,
    /// The first write error; reported when the tap is finished.
    error: Option<std::io::Error>,
}

impl StreamTap {
    /// Create the data file of `tap` in `dir` (`.cf32` for TP1).
    pub fn create(dir: &Path, tap: TapId) -> Result<Self> {
        let extension = if tap == TapId::If { "cf32" } else { "bin" };
        let path = dir.join(format!("{}.{extension}", tap.stem()));
        let file =
            File::create(&path).with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Self {
            tap,
            path,
            writer: BufWriter::new(file),
            records: 0,
            error: None,
        })
    }

    /// Append raw bytes of the current record.
    pub fn put(&mut self, bytes: &[u8]) {
        if self.error.is_none()
            && let Err(error) = self.writer.write_all(bytes)
        {
            self.error = Some(error);
        }
    }

    /// Append an f32 field.
    pub fn f32(&mut self, value: f32) -> &mut Self {
        self.put(&value.to_le_bytes());
        self
    }

    /// Append an f64 field.
    pub fn f64(&mut self, value: f64) -> &mut Self {
        self.put(&value.to_le_bytes());
        self
    }

    /// Append a u8 field.
    pub fn u8(&mut self, value: u8) -> &mut Self {
        self.put(&[value]);
        self
    }

    /// End the current record.
    pub fn end(&mut self) {
        self.records += 1;
    }

    /// Records written.
    pub fn records(&self) -> u64 {
        self.records
    }

    /// Flush the data file and write the header next to it, with
    /// `extra` (rate, parameters, source) merged in.
    pub fn finish(mut self, extra: serde_json::Value) -> Result<()> {
        if let Some(error) = self.error.take() {
            return Err(error).with_context(|| format!("cannot write {}", self.path.display()));
        }
        self.writer.flush()?;
        let fields = fields(self.tap);
        let mut header = serde_json::json!({
            "tap": format!("TP{}", self.tap.number()),
            "name": self.tap.name(),
            "data_file": self.path.file_name().map(|n| n.to_string_lossy().to_string()),
            "records": self.records,
            "record_bytes": record_bytes(fields),
            "fields": fields.iter().map(|(name, kind)| [*name, kind.name()]).collect::<Vec<_>>(),
        });
        merge(&mut header, extra);
        write_json(&self.path.with_extension("json"), &header)
    }
}

/// An event tap's open JSONL file.
pub struct EventTap {
    path: PathBuf,
    writer: BufWriter<File>,
    error: Option<std::io::Error>,
}

impl EventTap {
    /// Create `<stem>.jsonl` of `tap` in `dir`.
    pub fn create(dir: &Path, tap: TapId) -> Result<Self> {
        let path = dir.join(format!("{}.jsonl", tap.stem()));
        let file =
            File::create(&path).with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Self {
            path,
            writer: BufWriter::new(file),
            error: None,
        })
    }

    /// Append one event.
    pub fn write(&mut self, event: &serde_json::Value) {
        if self.error.is_some() {
            return;
        }
        let result = serde_json::to_writer(&mut self.writer, event)
            .map_err(std::io::Error::other)
            .and_then(|()| self.writer.write_all(b"\n"));
        if let Err(error) = result {
            self.error = Some(error);
        }
    }

    /// Flush the file.
    pub fn finish(mut self) -> Result<()> {
        if let Some(error) = self.error.take() {
            return Err(error).with_context(|| format!("cannot write {}", self.path.display()));
        }
        self.writer.flush()?;
        Ok(())
    }
}

/// Copy the fields of the object `extra` into the object `into`.
fn merge(into: &mut serde_json::Value, extra: serde_json::Value) {
    if let (Some(into), serde_json::Value::Object(extra)) = (into.as_object_mut(), extra) {
        into.extend(extra);
    }
}

/// Write `value` as pretty JSON to `path`.
pub fn write_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    std::fs::write(path, text + "\n").with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn taps_parse_by_name_and_number() {
        let taps = parse_taps(&strings(&["agc", "TP1", "tp5"]), Modulation::Cqpsk).unwrap();
        assert_eq!(taps, vec![TapId::If, TapId::Agc, TapId::Pulse]);
    }

    #[test]
    fn all_selects_every_tap_of_the_modulation_once() {
        let cqpsk = parse_taps(&strings(&["all", "agc"]), Modulation::Cqpsk).unwrap();
        assert_eq!(cqpsk.len(), TAPS.len() - 1);
        assert!(!cqpsk.contains(&TapId::C4fm));
        let c4fm = parse_taps(&strings(&["all"]), Modulation::C4fm).unwrap();
        assert_eq!(
            c4fm,
            vec![
                TapId::If,
                TapId::Slicer,
                TapId::Sync,
                TapId::Framing,
                TapId::C4fm
            ]
        );
    }

    #[test]
    fn a_tap_outside_the_chain_is_refused() {
        let error = parse_taps(&strings(&["agc"]), Modulation::C4fm)
            .unwrap_err()
            .to_string();
        assert!(error.contains("TP2") && error.contains("C4fm"), "{error}");
    }

    #[test]
    fn unknown_tap_lists_the_names() {
        let error = parse_taps(&strings(&["agcc"]), Modulation::Cqpsk)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("'agcc'") && error.contains("gardner"),
            "{error}"
        );
    }

    #[test]
    fn tap_numbers_follow_the_table() {
        for (index, (id, name, _)) in TAPS.iter().enumerate() {
            assert_eq!(id.number(), index + 1);
            assert_eq!(id.name(), *name);
        }
        assert_eq!(TapId::Pulse.stem(), "tp5_pulse");
    }

    #[test]
    fn record_sizes_match_the_fields() {
        assert_eq!(record_bytes(fields(TapId::Gardner)), 8 + 6 * 4);
        assert_eq!(record_bytes(fields(TapId::Slicer)), 5);
    }
}
