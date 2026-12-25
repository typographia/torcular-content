//! Minimal reader for Adobe binary CMaps (`.bcmap`).
//!
//! Torcular only needs the source-code → CID mapping from predefined CMaps.
//! Unicode mappings stored in the same file (bfchar/bfrange) are skipped.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn byte(&mut self) -> Option<u8> {
        let byte = *self.data.get(self.position)?;
        self.position += 1;
        Some(byte)
    }

    fn number(&mut self) -> Option<u32> {
        let mut value = 0u32;
        loop {
            let byte = self.byte()?;
            value = value.checked_shl(7)? | u32::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
    }

    fn signed(&mut self) -> Option<i64> {
        let value = i64::from(self.number()?);
        Some(if value & 1 != 0 {
            !(value >> 1)
        } else {
            value >> 1
        })
    }

    fn hex(&mut self, size: usize) -> Option<u32> {
        let end = self.position.checked_add(size + 1)?;
        let bytes = self.data.get(self.position..end)?;
        self.position = end;
        Some(
            bytes
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte)),
        )
    }

    fn hex_number(&mut self, size: usize) -> Option<u32> {
        let mut stack = Vec::new();
        loop {
            let byte = self.byte()?;
            stack.push(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
        }
        let mut output = vec![0u8; size + 1];
        let mut buffer = 0u32;
        let mut bits = 0u32;
        for index in (0..=size).rev() {
            while bits < 8 {
                let Some(value) = stack.pop() else {
                    break;
                };
                buffer |= u32::from(value) << bits;
                bits += 7;
            }
            output[index] = (buffer & 0xff) as u8;
            buffer >>= 8;
            bits = bits.saturating_sub(8);
        }
        Some(
            output
                .iter()
                .fold(0u32, |value, byte| (value << 8) | u32::from(*byte)),
        )
    }

    fn hex_signed(&mut self, size: usize) -> Option<i64> {
        let value = self.hex_number(size)?;
        let bytes = value.to_be_bytes();
        let start = 4usize.saturating_sub(size + 1);
        let sign = if bytes[3] & 1 != 0 { 0xff } else { 0 };
        let mut carry = 0u16;
        let mut output = 0i64;
        for byte in &bytes[start..] {
            carry = ((carry & 1) << 8) | u16::from(*byte);
            output = (output << 8) | i64::from(((carry >> 1) as u8) ^ sign);
        }
        Some(output)
    }

    fn string(&mut self) -> Option<String> {
        let length = self.number()? as usize;
        let mut output = String::new();
        for _ in 0..length {
            output.push(char::from_u32(self.number()?)?);
        }
        Some(output)
    }
}

fn add(value: u32, delta: u32, size: usize) -> u32 {
    let mask = if size + 1 >= 4 {
        u32::MAX
    } else {
        (1u32 << (8 * (size + 1))) - 1
    };
    value.wrapping_add(delta) & mask
}

fn increment(value: u32, size: usize) -> u32 {
    add(value, 1, size)
}

/// Parses a binary CMap into `source code → CID`.  `base` supplies the
/// mappings inherited through `usecmap`.
pub(crate) fn parse(data: &[u8], base: Option<&BTreeMap<u32, u32>>) -> Option<BTreeMap<u32, u32>> {
    let mut reader = Reader::new(data);
    let _header = reader.byte()?;
    let mut mapping = base.cloned().unwrap_or_default();

    while let Some(tag) = reader.byte() {
        let kind = tag >> 5;
        if kind == 7 {
            match tag & 0x1f {
                0 => {
                    reader.string()?;
                }
                1 => {
                    reader.string()?;
                }
                _ => {}
            }
            continue;
        }
        let sequence = tag & 0x10 != 0;
        let size = usize::from(tag & 0x0f);
        let count = reader.number()?;
        match kind {
            0 => {
                let mut start = reader.hex(size)?;
                let mut end = reader.hex_number(size)?;
                end = add(end, start, size);
                for _ in 1..count {
                    end = increment(end, size);
                    start = reader.hex_number(size)?;
                    start = add(start, end, size);
                    end = reader.hex_number(size)?;
                    end = add(end, start, size);
                }
            }
            1 => {
                let mut start = reader.hex(size)?;
                let mut end = reader.hex_number(size)?;
                end = add(end, start, size);
                reader.number()?;
                for _ in 1..count {
                    end = increment(end, size);
                    start = reader.hex_number(size)?;
                    start = add(start, end, size);
                    end = reader.hex_number(size)?;
                    end = add(end, start, size);
                    reader.number()?;
                }
            }
            2 => {
                let mut character = reader.hex(size)?;
                let mut code = reader.number()?;
                insert(&mut mapping, character, code);
                for _ in 1..count {
                    character = increment(character, size);
                    if !sequence {
                        character = add(character, reader.hex_number(size)?, size);
                    }
                    code = (reader.signed()? + i64::from(code) + 1) as u32;
                    insert(&mut mapping, character, code);
                }
            }
            3 => {
                let mut start = reader.hex(size)?;
                let mut end = reader.hex_number(size)?;
                end = add(end, start, size);
                let mut code = reader.number()?;
                insert_range(&mut mapping, start, end, code);
                for _ in 1..count {
                    end = increment(end, size);
                    if !sequence {
                        start = add(reader.hex_number(size)?, end, size);
                    } else {
                        start = end;
                    }
                    end = reader.hex_number(size)?;
                    end = add(end, start, size);
                    code = reader.number()?;
                    insert_range(&mut mapping, start, end, code);
                }
            }
            4 => {
                let mut character = reader.hex(1)?;
                let mut code = reader.hex(size)?;
                insert(&mut mapping, character, code);
                for _ in 1..count {
                    character = increment(character, 1);
                    if !sequence {
                        character = add(character, reader.hex_number(1)?, 1);
                    }
                    code = increment(code, size);
                    code = add(code, reader.hex_signed(size)? as u32, size);
                    insert(&mut mapping, character, code);
                }
            }
            5 => {
                let mut start = reader.hex(1)?;
                let mut end = reader.hex_number(1)?;
                end = add(end, start, 1);
                let mut code = reader.hex(size)?;
                insert_range(&mut mapping, start, end, code);
                for _ in 1..count {
                    end = increment(end, 1);
                    if !sequence {
                        start = add(reader.hex_number(1)?, end, 1);
                    } else {
                        start = end;
                    }
                    end = reader.hex_number(1)?;
                    end = add(end, start, 1);
                    code = reader.hex(size)?;
                    insert_range(&mut mapping, start, end, code);
                }
            }
            _ => return None,
        }
    }

    Some(mapping)
}

/// Parsed predefined CMaps are shared by every font that uses them.
pub(crate) type CidMap = Arc<BTreeMap<u32, u32>>;

fn cached(
    slot: &'static OnceLock<Option<CidMap>>,
    data: &'static [u8],
    base: Option<&BTreeMap<u32, u32>>,
) -> Option<CidMap> {
    slot.get_or_init(|| parse(data, base).map(Arc::new)).clone()
}

pub(crate) fn unigb_utf16_h() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    cached(
        &CELL,
        include_bytes!("../data/cmaps/UniGB-UTF16-H.bcmap"),
        None,
    )
}

pub(crate) fn unigb_utf16_v() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    if let Some(mapping) = CELL.get() {
        return mapping.clone();
    }
    let horizontal = unigb_utf16_h();
    let parsed = parse(
        include_bytes!("../data/cmaps/UniGB-UTF16-V.bcmap"),
        horizontal.as_deref(),
    )
    .map(Arc::new)
    .or(horizontal);
    CELL.get_or_init(|| parsed).clone()
}

pub(crate) fn rksj_h() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    cached(
        &CELL,
        include_bytes!("../data/cmaps/90ms-RKSJ-H.bcmap"),
        None,
    )
}

pub(crate) fn rksj_v() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    if let Some(mapping) = CELL.get() {
        return mapping.clone();
    }
    let horizontal = rksj_h();
    let parsed = parse(
        include_bytes!("../data/cmaps/90ms-RKSJ-V.bcmap"),
        horizontal.as_deref(),
    )
    .map(Arc::new)
    .or(horizontal);
    CELL.get_or_init(|| parsed).clone()
}

pub(crate) fn rksj_90pv_h() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    cached(
        &CELL,
        include_bytes!("../data/cmaps/90pv-RKSJ-H.bcmap"),
        None,
    )
}

pub(crate) fn rksj_90pv_v() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    if let Some(mapping) = CELL.get() {
        return mapping.clone();
    }
    let horizontal = rksj_90pv_h();
    let parsed = parse(
        include_bytes!("../data/cmaps/90pv-RKSJ-V.bcmap"),
        horizontal.as_deref(),
    )
    .map(Arc::new)
    .or(horizontal);
    CELL.get_or_init(|| parsed).clone()
}

pub(crate) fn adobe_japan1_ucs2() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    cached(
        &CELL,
        include_bytes!("../data/cmaps/Adobe-Japan1-UCS2.bcmap"),
        None,
    )
}

pub(crate) fn adobe_gb1_ucs2() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    cached(
        &CELL,
        include_bytes!("../data/cmaps/Adobe-GB1-UCS2.bcmap"),
        None,
    )
}

pub(crate) fn adobe_cns1_ucs2() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    cached(
        &CELL,
        include_bytes!("../data/cmaps/Adobe-CNS1-UCS2.bcmap"),
        None,
    )
}

pub(crate) fn adobe_korea1_ucs2() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    cached(
        &CELL,
        include_bytes!("../data/cmaps/Adobe-Korea1-UCS2.bcmap"),
        None,
    )
}

pub(crate) fn gbk_euc_h() -> Option<CidMap> {
    static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
    cached(&CELL, include_bytes!("../data/cmaps/GBK-EUC-H.bcmap"), None)
}

fn insert(mapping: &mut BTreeMap<u32, u32>, character: u32, code: u32) {
    // Full codepoints: the Adobe UCS2 CMaps carry non-BMP values too, and
    // they pack astral codepoints as a UTF-16 surrogate pair inside the
    // 32-bit value (Adobe-Japan1 CID 13706 stores D842 DFB7 = U+20BB7;
    // pdf.js reads the pair as two UTF-16 units, which fixes
    // pdf.js issue16176.pdf).  Truncating to u16 silently dropped those
    // entries and left the CID unmapped.
    let code = if (0xD800..0xDC00).contains(&(code >> 16))
        && (0xDC00..0xE000).contains(&(code & 0xFFFF))
    {
        0x10000 + ((code >> 16) - 0xD800) * 0x400 + (code & 0xFFFF) - 0xDC00
    } else {
        code
    };
    mapping.insert(character, code);
}

fn insert_range(mapping: &mut BTreeMap<u32, u32>, start: u32, end: u32, code: u32) {
    if end < start {
        return;
    }
    // CMaps in the wild can cover the whole BMP; cap obvious corruption.
    if end - start > 0x1_0000 {
        return;
    }
    for offset in 0..=end - start {
        insert(mapping, start + offset, code + offset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Adobe-Japan1-UCS2 packs astral codepoints as UTF-16 surrogate pairs
    // inside the 32-bit value: CID 13706 stores D842 DFB7 = U+20BB7.
    // pdf.js reads the pair as two UTF-16 units (its multi-byte-entry fix
    // for issue16176.pdf); truncating to u16 left the CID unmapped.
    #[test]
    fn japan1_ucs2_unpacks_surrogate_pairs() {
        let map = parse(
            include_bytes!("../data/cmaps/Adobe-Japan1-UCS2.bcmap"),
            None,
        )
        .expect("Japan1-UCS2 parses");
        assert_eq!(map.get(&13706), Some(&0x20BB7));
        // BMP neighbours stay exact.
        assert_eq!(map.get(&13705), Some(&0x98e2));
        assert_eq!(map.get(&13707), Some(&0x55ab));
    }

    #[test]
    fn remaining_standard_cmaps_load() {
        for name in [
            b"78-EUC-H".as_slice(),
            b"Add-RKSJ-H",
            b"EUC-H",
            b"H",
            b"HKscs-B5-H",
            b"KSCms-UHC-H",
            b"UniJIS2004-UTF16-H",
        ] {
            let mapping = predefined(name)
                .unwrap_or_else(|| panic!("{} missing", String::from_utf8_lossy(name)));
            assert!(
                !mapping.is_empty(),
                "{} empty",
                String::from_utf8_lossy(name)
            );
        }
        // A vertical table inherits its horizontal counterpart.
        let horizontal = predefined(b"78-EUC-H").expect("78-EUC-H");
        let vertical = predefined(b"78-EUC-V").expect("78-EUC-V");
        // The vertical table overrides some codes with vertical CIDs but
        // inherits the rest of its horizontal base.
        assert!(vertical.len() >= horizontal.len());
        assert!(
            horizontal
                .iter()
                .any(|(code, cid)| vertical.get(code) == Some(cid)),
            "78-EUC-V lost its horizontal base"
        );
    }

    #[test]
    fn predefined_cjk_cmaps_load() {
        for name in [
            b"UniJIS-UTF16-H".as_slice(),
            b"UniKS-UCS2-H",
            b"UniCNS-UTF16-H",
            b"UniGB-UCS2-H",
            b"B5-H",
            b"ETen-B5-H",
            b"GBK2K-H",
            b"GBKp-EUC-H",
        ] {
            let mapping = predefined(name)
                .unwrap_or_else(|| panic!("{} missing", String::from_utf8_lossy(name)));
            assert!(
                !mapping.is_empty(),
                "{} empty",
                String::from_utf8_lossy(name)
            );
        }
        let jis = predefined(b"UniJIS-UTF16-H").expect("UniJIS");
        assert!(jis.contains_key(&0x3042), "hiragana A must map to a CID");
    }

    #[test]
    fn unigb_utf16_maps_ascii_and_cjk() {
        let mapping = parse(include_bytes!("../data/cmaps/UniGB-UTF16-H.bcmap"), None)
            .expect("UniGB-UTF16-H.bcmap");
        assert_eq!(mapping.get(&u32::from(b'H')), Some(&41));
        assert_eq!(mapping.get(&u32::from(b' ')), Some(&1));
        assert_eq!(mapping.get(&0x2014), Some(&105));
    }

    #[test]
    fn vertical_cmap_layers_on_the_horizontal_one() {
        let horizontal = parse(include_bytes!("../data/cmaps/UniGB-UTF16-H.bcmap"), None)
            .expect("UniGB-UTF16-H.bcmap");
        let vertical = parse(
            include_bytes!("../data/cmaps/UniGB-UTF16-V.bcmap"),
            Some(&horizontal),
        )
        .expect("UniGB-UTF16-V.bcmap");
        assert_eq!(vertical.get(&u32::from(b'H')), Some(&41));
        assert_eq!(vertical.get(&0x2014), Some(&598));
    }

    #[test]
    fn adobe_japan1_cid_unicode() {
        let mapping = parse(
            include_bytes!("../data/cmaps/Adobe-Japan1-UCS2.bcmap"),
            None,
        )
        .expect("Adobe-Japan1-UCS2.bcmap");
        assert_eq!(mapping.get(&7891), Some(&12540));
        assert_eq!(mapping.get(&982), Some(&12506));
    }

    #[test]
    fn rksj_vertical_uses_horizontal_base() {
        let mapping = parse(
            include_bytes!("../data/cmaps/90ms-RKSJ-V.bcmap"),
            parse(include_bytes!("../data/cmaps/90ms-RKSJ-H.bcmap"), None).as_ref(),
        )
        .expect("90ms-RKSJ-V.bcmap");
        assert_eq!(mapping.get(&0x815B), Some(&7891));
    }

    #[test]
    fn rksj_90pv_maps_extended_codes() {
        let mapping = parse(include_bytes!("../data/cmaps/90pv-RKSJ-H.bcmap"), None)
            .expect("90pv-RKSJ-H.bcmap");
        assert_eq!(mapping.get(&0xEB5B), Some(&7891));
    }

    #[test]
    fn gbk_maps_ascii_and_two_byte_codes() {
        let mapping =
            parse(include_bytes!("../data/cmaps/GBK-EUC-H.bcmap"), None).expect("GBK-EUC-H.bcmap");
        assert_eq!(mapping.get(&u32::from(b'C')), Some(&848));
        assert_eq!(mapping.get(&0xB9FA), Some(&1875));
    }

    #[test]
    fn rksj_maps_ascii_codes() {
        let mapping = parse(include_bytes!("../data/cmaps/90ms-RKSJ-H.bcmap"), None)
            .expect("90ms-RKSJ-H.bcmap");
        assert_eq!(mapping.get(&u32::from(b'C')), Some(&266));
        assert_eq!(mapping.get(&u32::from(b' ')), Some(&231));
    }
}

/// A CMap stream embedded in the PDF (`/Encoding` is a stream, not a name).
///
/// Only the source-code -> CID part is needed: codespace ranges drive byte
/// splitting, and cidchar/cidrange entries drive CIDs.  ToUnicode still owns
/// the text mapping.
#[derive(Clone, Debug, Default)]
pub(crate) struct EmbeddedCmap {
    /// (low, high, byte length) for each codespace range.
    codespaces: Vec<(u32, u32, u8)>,
    cid_map: BTreeMap<u32, u16>,
}

impl EmbeddedCmap {
    pub(crate) fn parse(data: &[u8]) -> Option<Self> {
        use torcular_syntax::lopdf::content::Content;
        use torcular_syntax::Object;

        let content = Content::decode(data).ok()?;
        let mut cmap = EmbeddedCmap::default();
        #[derive(Clone, Copy, PartialEq)]
        enum Mode {
            Codespace,
            CidChar,
            CidRange,
        }
        let mut mode: Option<Mode> = None;
        for operation in &content.operations {
            match operation.operator.as_ref() {
                "begincodespacerange" => mode = Some(Mode::Codespace),
                "begincidchar" => mode = Some(Mode::CidChar),
                "begincidrange" => mode = Some(Mode::CidRange),
                "usecmap" => {
                    if let Some(Object::Name(name)) = operation.operands.first() {
                        if let Some(base) = predefined(name) {
                            cmap.cid_map.extend(base.iter().map(|(code, cid)| {
                                let cid = u16::try_from(*cid).unwrap_or(0);
                                (*code, cid)
                            }));
                        }
                    }
                }
                "endcodespacerange" | "endcidchar" | "endcidrange" => {
                    let Some(current) = mode.take() else {
                        continue;
                    };
                    match current {
                        Mode::Codespace => {
                            for pair in operation.operands.chunks(2) {
                                let (Some(low), Some(high)) = (
                                    pair.first().and_then(|object| object.as_str().ok()),
                                    pair.get(1).and_then(|object| object.as_str().ok()),
                                ) else {
                                    continue;
                                };
                                if low.len() != high.len() || !(1..=4).contains(&low.len()) {
                                    continue;
                                }
                                let size = low.len() as u8;
                                let Some(low) = bytes_value(low) else {
                                    continue;
                                };
                                let Some(high) = bytes_value(high) else {
                                    continue;
                                };
                                cmap.codespaces.push((low, high, size));
                            }
                        }
                        Mode::CidChar => {
                            for pair in operation.operands.chunks(2) {
                                let Some(code) = pair
                                    .first()
                                    .and_then(|object| object.as_str().ok())
                                    .and_then(bytes_value)
                                else {
                                    continue;
                                };
                                let Some(cid) = pair
                                    .get(1)
                                    .and_then(|object| object.as_i64().ok())
                                    .and_then(|value| u16::try_from(value).ok())
                                else {
                                    continue;
                                };
                                cmap.cid_map.insert(code, cid);
                            }
                        }
                        Mode::CidRange => {
                            for triple in operation.operands.chunks(3) {
                                let (Some(start), Some(end), Some(cid)) = (
                                    triple.first().and_then(|object| object.as_str().ok()),
                                    triple.get(1).and_then(|object| object.as_str().ok()),
                                    triple.get(2).and_then(|object| object.as_i64().ok()),
                                ) else {
                                    continue;
                                };
                                let (Some(mut start), Some(end)) =
                                    (bytes_value(start), bytes_value(end))
                                else {
                                    continue;
                                };
                                if cid < 0 || end < start {
                                    continue;
                                }
                                for offset in 0..=(end - start) {
                                    if let Ok(cid) = u16::try_from(cid + i64::from(offset)) {
                                        cmap.cid_map.insert(start, cid);
                                    }
                                    start = start.saturating_add(1);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if cmap.codespaces.is_empty() && cmap.cid_map.is_empty() {
            return None;
        }
        Some(cmap)
    }

    pub(crate) fn split<'a>(&self, bytes: &'a [u8]) -> Vec<&'a [u8]> {
        let mut chunks = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            let mut length = 1usize;
            for &(low, high, size) in &self.codespaces {
                let size = usize::from(size);
                if index + size <= bytes.len() {
                    if let Some(value) = bytes_value(&bytes[index..index + size]) {
                        if low <= value && value <= high && size > length {
                            length = size;
                        }
                    }
                }
            }
            let end = (index + length).min(bytes.len());
            chunks.push(&bytes[index..end]);
            index = end;
        }
        chunks
    }

    pub(crate) fn cid(&self, code: u32) -> Option<u16> {
        self.cid_map.get(&code).copied()
    }

    pub(crate) fn codespaces(&self) -> &[(u32, u32, u8)] {
        &self.codespaces
    }

    pub(crate) fn mapped_codes(&self) -> impl Iterator<Item = u32> + '_ {
        self.cid_map.keys().copied()
    }

    pub(crate) fn cid_pairs(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.cid_map
            .iter()
            .map(|(code, cid)| (*code, u32::from(*cid)))
    }

    pub(crate) fn from_parts(codespaces: &[(u32, u32, u8)], cids: &[(u32, u32)]) -> Self {
        Self {
            codespaces: codespaces.to_vec(),
            cid_map: cids
                .iter()
                .map(|(code, cid)| (*code, u16::try_from(*cid).unwrap_or(0)))
                .collect(),
        }
    }
}

fn bytes_value(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 4 {
        return None;
    }
    Some(
        bytes
            .iter()
            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte)),
    )
}

macro_rules! cmap_h_loader {
    ($function:ident, $file:literal) => {
        pub(crate) fn $function() -> Option<CidMap> {
            static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
            cached(&CELL, include_bytes!($file), None)
        }
    };
}

macro_rules! cmap_v_loader {
    ($function:ident, $horizontal:ident, $file:literal) => {
        pub(crate) fn $function() -> Option<CidMap> {
            static CELL: OnceLock<Option<CidMap>> = OnceLock::new();
            if let Some(mapping) = CELL.get() {
                return mapping.clone();
            }
            let base = $horizontal();
            let parsed = parse(include_bytes!($file), base.as_deref())
                .map(Arc::new)
                .or(base);
            CELL.get_or_init(|| parsed).clone()
        }
    };
}

cmap_h_loader!(unigb_ucs2_h, "../data/cmaps/UniGB-UCS2-H.bcmap");
cmap_v_loader!(
    unigb_ucs2_v,
    unigb_ucs2_h,
    "../data/cmaps/UniGB-UCS2-V.bcmap"
);
cmap_h_loader!(unijis_ucs2_h, "../data/cmaps/UniJIS-UCS2-H.bcmap");
cmap_v_loader!(
    unijis_ucs2_v,
    unijis_ucs2_h,
    "../data/cmaps/UniJIS-UCS2-V.bcmap"
);
cmap_h_loader!(unijis_utf16_h, "../data/cmaps/UniJIS-UTF16-H.bcmap");
cmap_v_loader!(
    unijis_utf16_v,
    unijis_utf16_h,
    "../data/cmaps/UniJIS-UTF16-V.bcmap"
);
cmap_h_loader!(uniks_ucs2_h, "../data/cmaps/UniKS-UCS2-H.bcmap");
cmap_v_loader!(
    uniks_ucs2_v,
    uniks_ucs2_h,
    "../data/cmaps/UniKS-UCS2-V.bcmap"
);
cmap_h_loader!(uniks_utf16_h, "../data/cmaps/UniKS-UTF16-H.bcmap");
cmap_v_loader!(
    uniks_utf16_v,
    uniks_utf16_h,
    "../data/cmaps/UniKS-UTF16-V.bcmap"
);
cmap_h_loader!(unicns_ucs2_h, "../data/cmaps/UniCNS-UCS2-H.bcmap");
cmap_v_loader!(
    unicns_ucs2_v,
    unicns_ucs2_h,
    "../data/cmaps/UniCNS-UCS2-V.bcmap"
);
cmap_h_loader!(unicns_utf16_h, "../data/cmaps/UniCNS-UTF16-H.bcmap");
cmap_v_loader!(
    unicns_utf16_v,
    unicns_utf16_h,
    "../data/cmaps/UniCNS-UTF16-V.bcmap"
);
cmap_h_loader!(b5_h, "../data/cmaps/B5-H.bcmap");
cmap_v_loader!(b5_v, b5_h, "../data/cmaps/B5-V.bcmap");
cmap_h_loader!(b5pc_h, "../data/cmaps/B5pc-H.bcmap");
cmap_v_loader!(b5pc_v, b5pc_h, "../data/cmaps/B5pc-V.bcmap");
cmap_h_loader!(eten_b5_h, "../data/cmaps/ETen-B5-H.bcmap");
cmap_v_loader!(eten_b5_v, eten_b5_h, "../data/cmaps/ETen-B5-V.bcmap");
cmap_h_loader!(gbk2k_h, "../data/cmaps/GBK2K-H.bcmap");
cmap_v_loader!(gbk2k_v, gbk2k_h, "../data/cmaps/GBK2K-V.bcmap");
cmap_h_loader!(gbkp_euc_h, "../data/cmaps/GBKp-EUC-H.bcmap");

fn gbkp_euc_h_placeholder() -> Option<CidMap> {
    gbkp_euc_h()
}
cmap_v_loader!(
    gbkp_euc_v,
    gbkp_euc_h_placeholder,
    "../data/cmaps/GBKp-EUC-V.bcmap"
);

/// Every vendored bcmap name not already special-cased above.
fn bcmap_bytes(name: &[u8]) -> Option<&'static [u8]> {
    const TABLES: &[(&str, &[u8])] = &[
        ("78-EUC-H", include_bytes!("../data/cmaps/78-EUC-H.bcmap")),
        ("78-EUC-V", include_bytes!("../data/cmaps/78-EUC-V.bcmap")),
        ("78-H", include_bytes!("../data/cmaps/78-H.bcmap")),
        ("78-V", include_bytes!("../data/cmaps/78-V.bcmap")),
        (
            "83pv-RKSJ-H",
            include_bytes!("../data/cmaps/83pv-RKSJ-H.bcmap"),
        ),
        ("Add-H", include_bytes!("../data/cmaps/Add-H.bcmap")),
        (
            "Add-RKSJ-V",
            include_bytes!("../data/cmaps/Add-RKSJ-V.bcmap"),
        ),
        ("Add-V", include_bytes!("../data/cmaps/Add-V.bcmap")),
        (
            "Adobe-CNS1-0",
            include_bytes!("../data/cmaps/Adobe-CNS1-0.bcmap"),
        ),
        (
            "Adobe-CNS1-1",
            include_bytes!("../data/cmaps/Adobe-CNS1-1.bcmap"),
        ),
        (
            "Adobe-CNS1-2",
            include_bytes!("../data/cmaps/Adobe-CNS1-2.bcmap"),
        ),
        (
            "Adobe-CNS1-3",
            include_bytes!("../data/cmaps/Adobe-CNS1-3.bcmap"),
        ),
        (
            "Adobe-CNS1-4",
            include_bytes!("../data/cmaps/Adobe-CNS1-4.bcmap"),
        ),
        (
            "Adobe-CNS1-5",
            include_bytes!("../data/cmaps/Adobe-CNS1-5.bcmap"),
        ),
        (
            "Adobe-CNS1-6",
            include_bytes!("../data/cmaps/Adobe-CNS1-6.bcmap"),
        ),
        (
            "Adobe-GB1-0",
            include_bytes!("../data/cmaps/Adobe-GB1-0.bcmap"),
        ),
        (
            "Adobe-GB1-1",
            include_bytes!("../data/cmaps/Adobe-GB1-1.bcmap"),
        ),
        (
            "Adobe-GB1-2",
            include_bytes!("../data/cmaps/Adobe-GB1-2.bcmap"),
        ),
        (
            "Adobe-GB1-3",
            include_bytes!("../data/cmaps/Adobe-GB1-3.bcmap"),
        ),
        (
            "Adobe-GB1-4",
            include_bytes!("../data/cmaps/Adobe-GB1-4.bcmap"),
        ),
        (
            "Adobe-GB1-5",
            include_bytes!("../data/cmaps/Adobe-GB1-5.bcmap"),
        ),
        (
            "Adobe-Japan1-0",
            include_bytes!("../data/cmaps/Adobe-Japan1-0.bcmap"),
        ),
        (
            "Adobe-Japan1-1",
            include_bytes!("../data/cmaps/Adobe-Japan1-1.bcmap"),
        ),
        (
            "Adobe-Japan1-2",
            include_bytes!("../data/cmaps/Adobe-Japan1-2.bcmap"),
        ),
        (
            "Adobe-Japan1-3",
            include_bytes!("../data/cmaps/Adobe-Japan1-3.bcmap"),
        ),
        (
            "Adobe-Japan1-4",
            include_bytes!("../data/cmaps/Adobe-Japan1-4.bcmap"),
        ),
        (
            "Adobe-Japan1-5",
            include_bytes!("../data/cmaps/Adobe-Japan1-5.bcmap"),
        ),
        (
            "Adobe-Japan1-6",
            include_bytes!("../data/cmaps/Adobe-Japan1-6.bcmap"),
        ),
        (
            "Adobe-Korea1-0",
            include_bytes!("../data/cmaps/Adobe-Korea1-0.bcmap"),
        ),
        (
            "Adobe-Korea1-1",
            include_bytes!("../data/cmaps/Adobe-Korea1-1.bcmap"),
        ),
        (
            "Adobe-Korea1-2",
            include_bytes!("../data/cmaps/Adobe-Korea1-2.bcmap"),
        ),
        ("CNS-EUC-H", include_bytes!("../data/cmaps/CNS-EUC-H.bcmap")),
        ("CNS-EUC-V", include_bytes!("../data/cmaps/CNS-EUC-V.bcmap")),
        ("CNS1-H", include_bytes!("../data/cmaps/CNS1-H.bcmap")),
        ("CNS1-V", include_bytes!("../data/cmaps/CNS1-V.bcmap")),
        ("CNS2-H", include_bytes!("../data/cmaps/CNS2-H.bcmap")),
        ("CNS2-V", include_bytes!("../data/cmaps/CNS2-V.bcmap")),
        ("ETHK-B5-H", include_bytes!("../data/cmaps/ETHK-B5-H.bcmap")),
        ("ETHK-B5-V", include_bytes!("../data/cmaps/ETHK-B5-V.bcmap")),
        (
            "ETenms-B5-H",
            include_bytes!("../data/cmaps/ETenms-B5-H.bcmap"),
        ),
        (
            "ETenms-B5-V",
            include_bytes!("../data/cmaps/ETenms-B5-V.bcmap"),
        ),
        ("EUC-H", include_bytes!("../data/cmaps/EUC-H.bcmap")),
        ("EUC-V", include_bytes!("../data/cmaps/EUC-V.bcmap")),
        ("Ext-H", include_bytes!("../data/cmaps/Ext-H.bcmap")),
        (
            "Ext-RKSJ-H",
            include_bytes!("../data/cmaps/Ext-RKSJ-H.bcmap"),
        ),
        (
            "Ext-RKSJ-V",
            include_bytes!("../data/cmaps/Ext-RKSJ-V.bcmap"),
        ),
        ("Ext-V", include_bytes!("../data/cmaps/Ext-V.bcmap")),
        ("GB-EUC-H", include_bytes!("../data/cmaps/GB-EUC-H.bcmap")),
        ("GB-EUC-V", include_bytes!("../data/cmaps/GB-EUC-V.bcmap")),
        ("GB-H", include_bytes!("../data/cmaps/GB-H.bcmap")),
        ("GB-V", include_bytes!("../data/cmaps/GB-V.bcmap")),
        ("GBT-EUC-H", include_bytes!("../data/cmaps/GBT-EUC-H.bcmap")),
        ("GBT-EUC-V", include_bytes!("../data/cmaps/GBT-EUC-V.bcmap")),
        ("GBT-H", include_bytes!("../data/cmaps/GBT-H.bcmap")),
        ("GBT-V", include_bytes!("../data/cmaps/GBT-V.bcmap")),
        (
            "GBTpc-EUC-H",
            include_bytes!("../data/cmaps/GBTpc-EUC-H.bcmap"),
        ),
        (
            "GBTpc-EUC-V",
            include_bytes!("../data/cmaps/GBTpc-EUC-V.bcmap"),
        ),
        (
            "GBpc-EUC-H",
            include_bytes!("../data/cmaps/GBpc-EUC-H.bcmap"),
        ),
        (
            "GBpc-EUC-V",
            include_bytes!("../data/cmaps/GBpc-EUC-V.bcmap"),
        ),
        ("H", include_bytes!("../data/cmaps/H.bcmap")),
        (
            "HKdla-B5-H",
            include_bytes!("../data/cmaps/HKdla-B5-H.bcmap"),
        ),
        (
            "HKdla-B5-V",
            include_bytes!("../data/cmaps/HKdla-B5-V.bcmap"),
        ),
        (
            "HKdlb-B5-H",
            include_bytes!("../data/cmaps/HKdlb-B5-H.bcmap"),
        ),
        (
            "HKdlb-B5-V",
            include_bytes!("../data/cmaps/HKdlb-B5-V.bcmap"),
        ),
        (
            "HKgccs-B5-H",
            include_bytes!("../data/cmaps/HKgccs-B5-H.bcmap"),
        ),
        (
            "HKgccs-B5-V",
            include_bytes!("../data/cmaps/HKgccs-B5-V.bcmap"),
        ),
        (
            "HKm314-B5-H",
            include_bytes!("../data/cmaps/HKm314-B5-H.bcmap"),
        ),
        (
            "HKm314-B5-V",
            include_bytes!("../data/cmaps/HKm314-B5-V.bcmap"),
        ),
        (
            "HKm471-B5-H",
            include_bytes!("../data/cmaps/HKm471-B5-H.bcmap"),
        ),
        (
            "HKm471-B5-V",
            include_bytes!("../data/cmaps/HKm471-B5-V.bcmap"),
        ),
        (
            "HKscs-B5-H",
            include_bytes!("../data/cmaps/HKscs-B5-H.bcmap"),
        ),
        (
            "HKscs-B5-V",
            include_bytes!("../data/cmaps/HKscs-B5-V.bcmap"),
        ),
        ("Hankaku", include_bytes!("../data/cmaps/Hankaku.bcmap")),
        ("Hiragana", include_bytes!("../data/cmaps/Hiragana.bcmap")),
        ("KSC-EUC-H", include_bytes!("../data/cmaps/KSC-EUC-H.bcmap")),
        ("KSC-EUC-V", include_bytes!("../data/cmaps/KSC-EUC-V.bcmap")),
        ("KSC-H", include_bytes!("../data/cmaps/KSC-H.bcmap")),
        (
            "KSC-Johab-H",
            include_bytes!("../data/cmaps/KSC-Johab-H.bcmap"),
        ),
        (
            "KSC-Johab-V",
            include_bytes!("../data/cmaps/KSC-Johab-V.bcmap"),
        ),
        ("KSC-V", include_bytes!("../data/cmaps/KSC-V.bcmap")),
        (
            "KSCms-UHC-H",
            include_bytes!("../data/cmaps/KSCms-UHC-H.bcmap"),
        ),
        (
            "KSCms-UHC-HW-H",
            include_bytes!("../data/cmaps/KSCms-UHC-HW-H.bcmap"),
        ),
        (
            "KSCms-UHC-HW-V",
            include_bytes!("../data/cmaps/KSCms-UHC-HW-V.bcmap"),
        ),
        (
            "KSCms-UHC-V",
            include_bytes!("../data/cmaps/KSCms-UHC-V.bcmap"),
        ),
        (
            "KSCpc-EUC-H",
            include_bytes!("../data/cmaps/KSCpc-EUC-H.bcmap"),
        ),
        (
            "KSCpc-EUC-V",
            include_bytes!("../data/cmaps/KSCpc-EUC-V.bcmap"),
        ),
        ("Katakana", include_bytes!("../data/cmaps/Katakana.bcmap")),
        ("NWP-H", include_bytes!("../data/cmaps/NWP-H.bcmap")),
        ("NWP-V", include_bytes!("../data/cmaps/NWP-V.bcmap")),
        ("Roman", include_bytes!("../data/cmaps/Roman.bcmap")),
        (
            "UniCNS-UTF32-H",
            include_bytes!("../data/cmaps/UniCNS-UTF32-H.bcmap"),
        ),
        (
            "UniCNS-UTF32-V",
            include_bytes!("../data/cmaps/UniCNS-UTF32-V.bcmap"),
        ),
        (
            "UniCNS-UTF8-H",
            include_bytes!("../data/cmaps/UniCNS-UTF8-H.bcmap"),
        ),
        (
            "UniCNS-UTF8-V",
            include_bytes!("../data/cmaps/UniCNS-UTF8-V.bcmap"),
        ),
        (
            "UniGB-UTF32-H",
            include_bytes!("../data/cmaps/UniGB-UTF32-H.bcmap"),
        ),
        (
            "UniGB-UTF32-V",
            include_bytes!("../data/cmaps/UniGB-UTF32-V.bcmap"),
        ),
        (
            "UniGB-UTF8-H",
            include_bytes!("../data/cmaps/UniGB-UTF8-H.bcmap"),
        ),
        (
            "UniGB-UTF8-V",
            include_bytes!("../data/cmaps/UniGB-UTF8-V.bcmap"),
        ),
        (
            "UniJIS-UCS2-HW-H",
            include_bytes!("../data/cmaps/UniJIS-UCS2-HW-H.bcmap"),
        ),
        (
            "UniJIS-UCS2-HW-V",
            include_bytes!("../data/cmaps/UniJIS-UCS2-HW-V.bcmap"),
        ),
        (
            "UniJIS-UTF32-H",
            include_bytes!("../data/cmaps/UniJIS-UTF32-H.bcmap"),
        ),
        (
            "UniJIS-UTF32-V",
            include_bytes!("../data/cmaps/UniJIS-UTF32-V.bcmap"),
        ),
        (
            "UniJIS-UTF8-H",
            include_bytes!("../data/cmaps/UniJIS-UTF8-H.bcmap"),
        ),
        (
            "UniJIS-UTF8-V",
            include_bytes!("../data/cmaps/UniJIS-UTF8-V.bcmap"),
        ),
        (
            "UniJIS2004-UTF16-H",
            include_bytes!("../data/cmaps/UniJIS2004-UTF16-H.bcmap"),
        ),
        (
            "UniJIS2004-UTF16-V",
            include_bytes!("../data/cmaps/UniJIS2004-UTF16-V.bcmap"),
        ),
        (
            "UniJIS2004-UTF32-H",
            include_bytes!("../data/cmaps/UniJIS2004-UTF32-H.bcmap"),
        ),
        (
            "UniJIS2004-UTF32-V",
            include_bytes!("../data/cmaps/UniJIS2004-UTF32-V.bcmap"),
        ),
        (
            "UniJIS2004-UTF8-H",
            include_bytes!("../data/cmaps/UniJIS2004-UTF8-H.bcmap"),
        ),
        (
            "UniJIS2004-UTF8-V",
            include_bytes!("../data/cmaps/UniJIS2004-UTF8-V.bcmap"),
        ),
        (
            "UniJISPro-UCS2-HW-V",
            include_bytes!("../data/cmaps/UniJISPro-UCS2-HW-V.bcmap"),
        ),
        (
            "UniJISPro-UCS2-V",
            include_bytes!("../data/cmaps/UniJISPro-UCS2-V.bcmap"),
        ),
        (
            "UniJISPro-UTF8-V",
            include_bytes!("../data/cmaps/UniJISPro-UTF8-V.bcmap"),
        ),
        (
            "UniJISX0213-UTF32-H",
            include_bytes!("../data/cmaps/UniJISX0213-UTF32-H.bcmap"),
        ),
        (
            "UniJISX0213-UTF32-V",
            include_bytes!("../data/cmaps/UniJISX0213-UTF32-V.bcmap"),
        ),
        (
            "UniJISX02132004-UTF32-H",
            include_bytes!("../data/cmaps/UniJISX02132004-UTF32-H.bcmap"),
        ),
        (
            "UniJISX02132004-UTF32-V",
            include_bytes!("../data/cmaps/UniJISX02132004-UTF32-V.bcmap"),
        ),
        (
            "UniKS-UTF32-H",
            include_bytes!("../data/cmaps/UniKS-UTF32-H.bcmap"),
        ),
        (
            "UniKS-UTF32-V",
            include_bytes!("../data/cmaps/UniKS-UTF32-V.bcmap"),
        ),
        (
            "UniKS-UTF8-H",
            include_bytes!("../data/cmaps/UniKS-UTF8-H.bcmap"),
        ),
        (
            "UniKS-UTF8-V",
            include_bytes!("../data/cmaps/UniKS-UTF8-V.bcmap"),
        ),
        ("V", include_bytes!("../data/cmaps/V.bcmap")),
        ("WP-Symbol", include_bytes!("../data/cmaps/WP-Symbol.bcmap")),
    ];
    TABLES
        .iter()
        .find(|(candidate, _)| candidate.as_bytes() == name)
        .map(|(_, data)| *data)
}

/// Parses a predefined CMap lazily and caches the result.  Vertical tables
/// inherit their horizontal counterpart through `usecmap`.
fn generic_bcmap(name: &[u8]) -> Option<CidMap> {
    static CACHE: OnceLock<Mutex<BTreeMap<Vec<u8>, Option<CidMap>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Some(cached) = cache.lock().ok()?.get(name) {
        return cached.clone();
    }
    let data = bcmap_bytes(name);
    let base = if name.ends_with(b"-V") {
        let mut horizontal = name.to_vec();
        *horizontal.last_mut()? = b'H';
        predefined(&horizontal)
    } else {
        None
    };
    let parsed = data
        .and_then(|data| parse(data, base.as_deref()))
        .map(Arc::new);
    cache.lock().ok()?.insert(name.to_vec(), parsed.clone());
    parsed
}

/// The vendored predefined CMaps, by PDF CMap name.
pub(crate) fn predefined(name: &[u8]) -> Option<CidMap> {
    match name {
        b"UniGB-UTF16-H" => unigb_utf16_h(),
        b"UniGB-UTF16-V" => unigb_utf16_v(),
        b"90ms-RKSJ-H" => rksj_h(),
        b"90ms-RKSJ-V" => rksj_v(),
        b"90pv-RKSJ-H" => rksj_90pv_h(),
        b"90pv-RKSJ-V" => rksj_90pv_v(),
        b"Adobe-Japan1-UCS2" => adobe_japan1_ucs2(),
        b"Adobe-GB1-UCS2" => adobe_gb1_ucs2(),
        b"Adobe-CNS1-UCS2" => adobe_cns1_ucs2(),
        b"Adobe-Korea1-UCS2" => adobe_korea1_ucs2(),
        b"GBK-EUC-H" | b"GBK-EUC-V" => gbk_euc_h(),
        b"UniGB-UCS2-H" => unigb_ucs2_h(),
        b"UniGB-UCS2-V" => unigb_ucs2_v(),
        b"UniJIS-UCS2-H" => unijis_ucs2_h(),
        b"UniJIS-UCS2-V" => unijis_ucs2_v(),
        b"UniJIS-UTF16-H" => unijis_utf16_h(),
        b"UniJIS-UTF16-V" => unijis_utf16_v(),
        b"UniKS-UCS2-H" => uniks_ucs2_h(),
        b"UniKS-UCS2-V" => uniks_ucs2_v(),
        b"UniKS-UTF16-H" => uniks_utf16_h(),
        b"UniKS-UTF16-V" => uniks_utf16_v(),
        b"UniCNS-UCS2-H" => unicns_ucs2_h(),
        b"UniCNS-UCS2-V" => unicns_ucs2_v(),
        b"UniCNS-UTF16-H" => unicns_utf16_h(),
        b"UniCNS-UTF16-V" => unicns_utf16_v(),
        b"B5-H" => b5_h(),
        b"B5-V" => b5_v(),
        b"B5pc-H" => b5pc_h(),
        b"B5pc-V" => b5pc_v(),
        b"ETen-B5-H" => eten_b5_h(),
        b"ETen-B5-V" => eten_b5_v(),
        b"GBK2K-H" => gbk2k_h(),
        b"GBK2K-V" => gbk2k_v(),
        b"GBKp-EUC-H" => gbkp_euc_h(),
        b"GBKp-EUC-V" => gbkp_euc_v(),
        b"90msp-RKSJ-H" | b"Add-RKSJ-H" | b"78ms-RKSJ-H" | b"78-RKSJ-H" | b"RKSJ-H" => rksj_h(),
        b"90msp-RKSJ-V" | b"78ms-RKSJ-V" | b"78-RKSJ-V" | b"RKSJ-V" => rksj_v(),
        _ => generic_bcmap(name),
    }
}
