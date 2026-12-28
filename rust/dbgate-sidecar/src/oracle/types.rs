//! Data types and their negotiation with the server

pub const VARCHAR: u8 = 1;
pub const NUMBER: u8 = 2;
pub const BINARY_INTEGER: u8 = 3;
pub const LONG: u8 = 8;
pub const ROWID: u8 = 11;
pub const DATE: u8 = 12;
pub const RAW: u8 = 23;
pub const LONG_RAW: u8 = 24;
pub const CHAR: u8 = 96;
pub const BINARY_FLOAT: u8 = 100;
pub const BINARY_DOUBLE: u8 = 101;
pub const CURSOR: u8 = 102;
pub const OBJECT: u8 = 109;
pub const CLOB: u8 = 112;
pub const BLOB: u8 = 113;
pub const BFILE: u8 = 114;
pub const JSON: u8 = 119;
pub const VECTOR: u8 = 127;
pub const TIMESTAMP: u8 = 180;
pub const TIMESTAMP_TZ: u8 = 181;
pub const INTERVAL_YM: u8 = 182;
pub const INTERVAL_DS: u8 = 183;
pub const UROWID: u8 = 208;
pub const TIMESTAMP_LTZ: u8 = 231;
pub const BOOLEAN: u8 = 252;

/// Text in the national character set, it is transferred in UTF-16.
pub const FORM_NCHAR: u8 = 2;

const UNIVERSAL: u16 = 1;
const ORACLE: u16 = 10;

/// Ranges of types, which are not converted
const NATIVE_TYPES: [(u16, u16); 59] = [
    (1, 1),
    (8, 8),
    (10, 11),
    (23, 26),
    (28, 33),
    (39, 41),
    (96, 96),
    (100, 102),
    (106, 106),
    (109, 109),
    (111, 115),
    (117, 117),
    (119, 120),
    (127, 127),
    (146, 146),
    (178, 183),
    (185, 190),
    (198, 198),
    (208, 208),
    (231, 231),
    (233, 233),
    (252, 252),
    (290, 294),
    (298, 313),
    (315, 323),
    (327, 329),
    (331, 331),
    (333, 346),
    (348, 349),
    (354, 355),
    (359, 359),
    (363, 363),
    (380, 391),
    (393, 401),
    (404, 407),
    (413, 427),
    (429, 433),
    (449, 450),
    (454, 463),
    (466, 486),
    (490, 496),
    (498, 502),
    (509, 510),
    (513, 514),
    (516, 543),
    (560, 560),
    (563, 565),
    (572, 576),
    (578, 585),
    (590, 605),
    (611, 616),
    (622, 632),
    (636, 640),
    (646, 647),
    (652, 652),
    (660, 661),
    (663, 663),
    (665, 665),
    (668, 670),
];

/// Types and types used for their transfer
const CONVERTED_TYPES: [(u16, u16, u16); 31] = [
    (2, 2, ORACLE),
    (12, 12, ORACLE),
    (27, 27, ORACLE),
    (3, 2, ORACLE),
    (4, 2, ORACLE),
    (5, 1, UNIVERSAL),
    (6, 2, ORACLE),
    (7, 2, ORACLE),
    (9, 1, UNIVERSAL),
    (15, 1, UNIVERSAL),
    (68, 2, ORACLE),
    (91, 2, ORACLE),
    (94, 1, UNIVERSAL),
    (95, 23, UNIVERSAL),
    (97, 96, UNIVERSAL),
    (104, 11, UNIVERSAL),
    (108, 109, UNIVERSAL),
    (110, 111, UNIVERSAL),
    (116, 102, UNIVERSAL),
    (152, 2, ORACLE),
    (153, 2, ORACLE),
    (154, 2, ORACLE),
    (155, 1, UNIVERSAL),
    (156, 12, ORACLE),
    (172, 2, ORACLE),
    (184, 12, ORACLE),
    (195, 112, UNIVERSAL),
    (196, 113, UNIVERSAL),
    (197, 114, UNIVERSAL),
    (232, 231, UNIVERSAL),
    (241, 109, UNIVERSAL),
];

/// Items of the negotiation: type, transferred type and representation
pub fn negotiated_types() -> impl Iterator<Item = (u16, u16, u16)> {
    let native = NATIVE_TYPES
        .iter()
        .flat_map(|(first, last)| (*first..=*last).map(|x| (x, x, UNIVERSAL)));
    native.chain(CONVERTED_TYPES)
}

#[derive(Debug, Clone, Default)]
pub struct Column {
    pub name: String,
    pub type_id: u8,
    pub charset_form: u8,
    pub max_size: u32,
    pub is_xml: bool,
}

impl Column {
    /// Objects need descriptions of their types, other values are loaded by next commands.
    pub fn is_supported(&self) -> bool {
        !matches!(self.type_id, CURSOR | BFILE) && (self.type_id != OBJECT || self.is_xml)
    }

    /// Values have to be requested explicitly.
    pub fn needs_define(&self) -> bool {
        matches!(self.type_id, CLOB | BLOB | JSON | VECTOR)
    }

    /// Type used for the transfer
    pub fn fetch_type(&self) -> u8 {
        match self.type_id {
            CLOB => LONG,
            BLOB => LONG_RAW,
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation() {
        assert_eq!(negotiated_types().count(), 322);
    }
}
