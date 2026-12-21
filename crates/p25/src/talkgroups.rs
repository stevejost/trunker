//! Talkgroup names from a RadioReference talkgroup CSV export
//! (`p25 trunk --talkgroups FILE`).
//!
//! The export has a header row naming its columns: Decimal, Hex, Alpha
//! Tag, Mode, Description, Tag and Category. Columns are matched by name,
//! ignoring case and surrounding spaces, so their order does not matter
//! and unknown columns are ignored. Only Decimal is required; a missing
//! optional column reads as empty. Fields may be quoted, with `""` for a
//! quote inside, so a quoted field may hold commas. A row whose talkgroup
//! is not a number from 1 to 65535 is skipped with a warning naming its
//! line; a later row for the same talkgroup replaces an earlier one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use thiserror::Error;
use trunker::p25::types::TalkgroupId;

/// Header of the talkgroup number column.
const DECIMAL_COLUMN: &str = "decimal";
/// Header of the short display name column.
const ALPHA_TAG_COLUMN: &str = "alpha tag";
/// Header of the mode column (D digital, A analog, E/T encrypted...).
const MODE_COLUMN: &str = "mode";
/// Header of the long description column.
const DESCRIPTION_COLUMN: &str = "description";
/// Header of the service tag column (e.g. "Law Dispatch").
const TAG_COLUMN: &str = "tag";
/// Header of the category column (e.g. "Sheriff").
const CATEGORY_COLUMN: &str = "category";

/// Byte order mark some spreadsheet tools put before the header.
const BYTE_ORDER_MARK: char = '\u{feff}';

/// Why a talkgroup file could not be loaded.
#[derive(Debug, Error)]
pub enum TalkgroupError {
    /// The file could not be read.
    #[error("cannot read talkgroup file {}: {source}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
    /// The file has no header row.
    #[error("talkgroup file {} is empty; expected a RadioReference CSV header row", path.display())]
    Empty {
        /// The file.
        path: PathBuf,
    },
    /// The header row has no Decimal column.
    #[error(
        "talkgroup file {} has no Decimal column; header was {header:?}",
        path.display()
    )]
    MissingDecimalColumn {
        /// The file.
        path: PathBuf,
        /// The header row as read.
        header: String,
    },
}

/// One named talkgroup, as sent to web clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Talkgroup {
    /// Talkgroup number (serialized as a bare number).
    pub talkgroup: TalkgroupId,
    /// Short display name ("Alpha Tag").
    pub alpha_tag: String,
    /// Long description.
    pub description: String,
    /// Service tag, such as "Law Dispatch".
    pub tag: String,
    /// Category (agency or group), such as "Sheriff".
    pub category: String,
    /// Mode as RadioReference writes it, such as "D" (digital) or "DE"
    /// (digital, encrypted).
    pub mode: String,
}

impl Talkgroup {
    /// This entry as trunker-wire carries it (#251).
    pub fn to_wire(&self) -> trunker_wire::TalkgroupInfo {
        trunker_wire::TalkgroupInfo {
            talkgroup: u32::from(self.talkgroup.value()),
            alpha_tag: self.alpha_tag.clone(),
            description: self.description.clone(),
            tag: self.tag.clone(),
            category: self.category.clone(),
            mode: self.mode.clone(),
        }
    }
}

/// Talkgroup names by talkgroup number.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TalkgroupTable {
    talkgroups: BTreeMap<TalkgroupId, Talkgroup>,
}

impl TalkgroupTable {
    /// Load a RadioReference talkgroup CSV export.
    pub fn load(path: &Path) -> Result<Self, TalkgroupError> {
        let text = std::fs::read_to_string(path).map_err(|source| TalkgroupError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&text, path)
    }

    /// Parse the text of a talkgroup CSV export read from `path` (named in
    /// errors and warnings).
    pub fn parse(text: &str, path: &Path) -> Result<Self, TalkgroupError> {
        let text = text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(text);
        let mut lines = text.lines().enumerate();
        let Some((_, header)) = lines.find(|(_, line)| !line.trim().is_empty()) else {
            return Err(TalkgroupError::Empty {
                path: path.to_path_buf(),
            });
        };
        let columns =
            Columns::from_header(header).ok_or_else(|| TalkgroupError::MissingDecimalColumn {
                path: path.to_path_buf(),
                header: header.to_string(),
            })?;
        let mut table = Self::default();
        for (index, line) in lines.filter(|(_, line)| !line.trim().is_empty()) {
            let line_number = index + 1;
            match columns.talkgroup(&split_fields(line)) {
                Some(talkgroup) => table.insert(talkgroup),
                None => tracing::warn!(
                    path = %path.display(),
                    line = line_number,
                    "skipping talkgroup row: Decimal is not a talkgroup number from 1 to 65535"
                ),
            }
        }
        if table.is_empty() {
            tracing::warn!(path = %path.display(), "talkgroup file names no talkgroups");
        } else {
            tracing::info!(path = %path.display(), talkgroups = table.len(), "talkgroup names loaded");
        }
        Ok(table)
    }

    /// The talkgroups in number order.
    pub fn talkgroups(&self) -> impl Iterator<Item = &Talkgroup> {
        self.talkgroups.values()
    }

    /// The entry for `talkgroup`, if the table names it.
    #[cfg(test)]
    pub fn get(&self, talkgroup: TalkgroupId) -> Option<&Talkgroup> {
        self.talkgroups.get(&talkgroup)
    }

    /// Number of talkgroups in the table.
    pub fn len(&self) -> usize {
        self.talkgroups.len()
    }

    /// Whether the table names no talkgroup.
    pub fn is_empty(&self) -> bool {
        self.talkgroups.is_empty()
    }

    fn insert(&mut self, talkgroup: Talkgroup) {
        self.talkgroups.insert(talkgroup.talkgroup, talkgroup);
    }
}

/// Where each known column sits in a row.
struct Columns {
    decimal: usize,
    alpha_tag: Option<usize>,
    mode: Option<usize>,
    description: Option<usize>,
    tag: Option<usize>,
    category: Option<usize>,
}

impl Columns {
    /// Find the columns by header name; `None` without a Decimal column.
    fn from_header(header: &str) -> Option<Self> {
        let names: Vec<String> = split_fields(header)
            .iter()
            .map(|name| name.trim().to_lowercase())
            .collect();
        let find = |wanted: &str| names.iter().position(|name| name == wanted);
        Some(Self {
            decimal: find(DECIMAL_COLUMN)?,
            alpha_tag: find(ALPHA_TAG_COLUMN),
            mode: find(MODE_COLUMN),
            description: find(DESCRIPTION_COLUMN),
            tag: find(TAG_COLUMN),
            category: find(CATEGORY_COLUMN),
        })
    }

    /// The talkgroup a row describes; `None` if its number is not valid.
    fn talkgroup(&self, fields: &[String]) -> Option<Talkgroup> {
        let text = |column: Option<usize>| {
            column
                .and_then(|index| fields.get(index))
                .map_or_else(String::new, |field| field.trim().to_string())
        };
        let talkgroup = fields
            .get(self.decimal)?
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&number| number != 0)
            .map(TalkgroupId::new)?;
        Some(Talkgroup {
            talkgroup,
            alpha_tag: text(self.alpha_tag),
            description: text(self.description),
            tag: text(self.tag),
            category: text(self.category),
            mode: text(self.mode),
        })
    }
}

/// Split one CSV line into fields (RFC 4180, without line breaks inside
/// fields): commas separate fields, a field may be quoted, and `""` in a
/// quoted field is one quote. An unterminated quote runs to the end of
/// the line.
fn split_fields(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, quoted) {
            ('"', true) if chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            ('"', true) => quoted = false,
            ('"', false) if field.trim().is_empty() => {
                field.clear();
                quoted = true;
            }
            (',', false) => fields.push(std::mem::take(&mut field)),
            _ => field.push(c),
        }
    }
    fields.push(field);
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic export in RadioReference's column order.
    const FIXTURE: &str = "\
Decimal,Hex,Alpha Tag,Mode,Description,Tag,Category
4101,1005,Sheriff Dispatch,D,\"Sheriff Dispatch, North\",Law Dispatch,Sheriff
4102,1006,Sheriff Tac 2,DE,Sheriff Tactical 2,Law Tac,Sheriff
4201,1069,\"Fire \"\"Main\"\"\",D,Fire Dispatch,Fire Dispatch,Fire
";

    fn parse(text: &str) -> Result<TalkgroupTable, TalkgroupError> {
        TalkgroupTable::parse(text, Path::new("talkgroups.csv"))
    }

    #[test]
    fn parses_a_radioreference_export() {
        let table = parse(FIXTURE).unwrap();
        assert_eq!(table.len(), 3);
        assert_eq!(
            table.get(TalkgroupId::new(4101)),
            Some(&Talkgroup {
                talkgroup: TalkgroupId::new(4101),
                alpha_tag: "Sheriff Dispatch".into(),
                description: "Sheriff Dispatch, North".into(),
                tag: "Law Dispatch".into(),
                category: "Sheriff".into(),
                mode: "D".into(),
            })
        );
        let fire = table.get(TalkgroupId::new(4201)).unwrap();
        assert_eq!(fire.alpha_tag, "Fire \"Main\"");
        let numbers: Vec<u16> = table.talkgroups().map(|tg| tg.talkgroup.value()).collect();
        assert_eq!(numbers, [4101, 4102, 4201], "in number order");
    }

    #[test]
    fn columns_match_by_name_in_any_order_and_case() {
        let text = "\
 category ,ALPHA TAG,Extra,decimal
Sheriff,Sheriff Dispatch,ignored,4101
";
        let table = parse(text).unwrap();
        let entry = table.get(TalkgroupId::new(4101)).unwrap();
        assert_eq!(entry.alpha_tag, "Sheriff Dispatch");
        assert_eq!(entry.category, "Sheriff");
        assert_eq!(entry.description, "", "missing column reads as empty");
        assert_eq!(entry.mode, "");
    }

    #[test]
    fn bad_rows_are_skipped_and_the_rest_kept() {
        let text = "\
Decimal,Alpha Tag
4101,Sheriff Dispatch
abc,Not A Number
0,Reserved
70000,Too Big

4102,Sheriff Tac 2
,Empty
";
        let table = parse(text).unwrap();
        let numbers: Vec<u16> = table.talkgroups().map(|tg| tg.talkgroup.value()).collect();
        assert_eq!(numbers, [4101, 4102]);
    }

    #[test]
    fn a_later_row_replaces_an_earlier_one() {
        let text = "Decimal,Alpha Tag\n4101,Old\n4101,New\n";
        let table = parse(text).unwrap();
        assert_eq!(table.get(TalkgroupId::new(4101)).unwrap().alpha_tag, "New");
    }

    #[test]
    fn byte_order_mark_and_crlf_are_tolerated() {
        let text = "\u{feff}Decimal,Alpha Tag\r\n4101,Sheriff Dispatch\r\n";
        let table = parse(text).unwrap();
        assert_eq!(
            table.get(TalkgroupId::new(4101)).unwrap().alpha_tag,
            "Sheriff Dispatch"
        );
    }

    #[test]
    fn header_only_is_an_empty_table() {
        assert!(parse("Decimal,Alpha Tag\n").unwrap().is_empty());
    }

    #[test]
    fn empty_file_is_an_error() {
        let error = parse("\n  \n").unwrap_err();
        assert!(matches!(error, TalkgroupError::Empty { .. }), "{error}");
        assert!(error.to_string().contains("talkgroups.csv"), "{error}");
    }

    #[test]
    fn missing_decimal_column_is_an_error_naming_the_header() {
        let error = parse("Hex,Alpha Tag\n1005,Sheriff Dispatch\n").unwrap_err();
        assert!(
            matches!(error, TalkgroupError::MissingDecimalColumn { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("Hex,Alpha Tag"), "{error}");
    }

    #[test]
    fn unreadable_file_is_an_error_naming_it() {
        let error = TalkgroupTable::load(Path::new("/nonexistent/talkgroups.csv")).unwrap_err();
        assert!(matches!(error, TalkgroupError::Read { .. }), "{error}");
        assert!(error.to_string().contains("/nonexistent/talkgroups.csv"));
    }

    #[test]
    fn split_fields_handles_quotes() {
        assert_eq!(split_fields("a,b,,c"), ["a", "b", "", "c"]);
        assert_eq!(split_fields("\"a,b\",c"), ["a,b", "c"]);
        assert_eq!(split_fields("\"say \"\"hi\"\"\",x"), ["say \"hi\"", "x"]);
        assert_eq!(split_fields(" \"padded\" ,x"), ["padded ", "x"]);
        assert_eq!(split_fields("\"open,end"), ["open,end"]);
        assert_eq!(split_fields(""), [""]);
    }

    #[test]
    fn talkgroups_serialize_as_the_web_protocol_names_them() {
        let table = parse(FIXTURE).unwrap();
        let first = table.talkgroups().next().unwrap();
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::json!({
                "talkgroup": 4101, "alpha_tag": "Sheriff Dispatch",
                "description": "Sheriff Dispatch, North", "tag": "Law Dispatch",
                "category": "Sheriff", "mode": "D"
            })
        );
    }
}
