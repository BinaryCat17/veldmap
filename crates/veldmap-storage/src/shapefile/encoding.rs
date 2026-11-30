//! Explicit `.cpg` and `.dbf` Language Driver ID (LDID) byte →
//! `encoding_rs` mapping tables bridged into `dbase::encoding::EncodingRs`
//! without pulling `yore`.

use dbase::encoding::{DynEncoding, EncodingRs};
use encoding_rs::Encoding as RsEncoding;

/// Resolved dBASE string encoding targeting `encoding_rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ResolvedEncoding(&'static RsEncoding);

impl ResolvedEncoding {
    #[cfg(test)]
    pub(super) fn name(self) -> &'static str {
        self.0.name()
    }

    pub(super) fn into_dbase(self) -> DynEncoding {
        EncodingRs::from(self.0).into()
    }
}

/// Resolve the `.dbf` text encoding with `.cpg` taking priority over the
/// `.dbf` header LDID byte (offset `29`), defaulting to UTF-8 when neither
/// specifies an encoding.
pub(super) fn resolve_dbf_encoding(
    cpg_text: Option<&str>,
    dbf_ldid: Option<u8>,
) -> ResolvedEncoding {
    if let Some(label) = cpg_text
        && let Some(enc) = encoding_from_cpg_label(label)
    {
        return ResolvedEncoding(enc);
    }
    if let Some(ldid) = dbf_ldid
        && let Some(enc) = encoding_from_dbf_ldid(ldid)
    {
        return ResolvedEncoding(enc);
    }
    ResolvedEncoding(encoding_rs::UTF_8)
}

/// Map a `.cpg` sidecar label (e.g. `"UTF-8"`, `"CP1251"`, `"ANSI 1252"`,
/// `"OEM 866"`, `"LDID/87"`, `"ISO-8859-1"`) to an `encoding_rs::Encoding`.
pub(super) fn encoding_from_cpg_label(raw: &str) -> Option<&'static RsEncoding> {
    let trimmed = raw
        .trim()
        .trim_start_matches('\u{FEFF}')
        .trim_matches('"')
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();

    // Handle ESRI `LDID/<decimal>` or `LDID/0x<hex>` syntax.
    if let Some(rest) = upper.strip_prefix("LDID/") {
        let code = if let Some(hex) = rest.strip_prefix("0X") {
            u8::from_str_radix(hex, 16).ok()
        } else {
            rest.parse::<u8>().ok()
        };
        if let Some(ldid) = code {
            return encoding_from_dbf_ldid(ldid);
        }
    }

    // Normalize common prefixes ("ANSI 1251" -> "1251", "OEM 866" -> "866", "WIN-1251" -> "1251").
    // Check longer `"WINDOWS-"` / `"WINDOWS"` prefixes before `"WIN-"` / `"WIN"` so they are not shadowed.
    let stripped = upper
        .strip_prefix("ANSI ")
        .or_else(|| upper.strip_prefix("OEM "))
        .or_else(|| upper.strip_prefix("CODEPAGE "))
        .or_else(|| upper.strip_prefix("CP-"))
        .or_else(|| upper.strip_prefix("CP"))
        .or_else(|| upper.strip_prefix("WINDOWS-"))
        .or_else(|| upper.strip_prefix("WINDOWS"))
        .or_else(|| upper.strip_prefix("WIN-"))
        .or_else(|| upper.strip_prefix("WIN"))
        .unwrap_or(upper.as_str())
        .trim();

    let explicit = match stripped {
        "UTF-8" | "UTF8" | "65001" => Some(encoding_rs::UTF_8),
        "1250" => Some(encoding_rs::WINDOWS_1250),
        "1251" => Some(encoding_rs::WINDOWS_1251),
        "1252" | "LATIN1" | "LATIN-1" | "ISO-8859-1" | "ISO8859-1" | "ISO88591" | "88591" => {
            Some(encoding_rs::WINDOWS_1252)
        }
        "1253" => Some(encoding_rs::WINDOWS_1253),
        "1254" => Some(encoding_rs::WINDOWS_1254),
        "1255" => Some(encoding_rs::WINDOWS_1255),
        "1256" => Some(encoding_rs::WINDOWS_1256),
        "1257" => Some(encoding_rs::WINDOWS_1257),
        "1258" => Some(encoding_rs::WINDOWS_1258),
        "874" => Some(encoding_rs::WINDOWS_874),
        "866" | "IBM866" => Some(encoding_rs::IBM866),
        "KOI8-R" | "KOI8R" | "20866" => Some(encoding_rs::KOI8_R),
        "KOI8-U" | "KOI8U" | "21866" => Some(encoding_rs::KOI8_U),
        "932" | "SHIFT_JIS" | "SHIFT-JIS" | "SJIS" => Some(encoding_rs::SHIFT_JIS),
        "936" | "GBK" => Some(encoding_rs::GBK),
        "54936" | "GB18030" => Some(encoding_rs::GB18030),
        "949" | "EUC-KR" | "EUCKR" => Some(encoding_rs::EUC_KR),
        "950" | "BIG5" | "BIG-5" => Some(encoding_rs::BIG5),
        "ISO-8859-2" | "ISO8859-2" | "ISO88592" | "LATIN2" => Some(encoding_rs::ISO_8859_2),
        "ISO-8859-3" | "ISO8859-3" | "ISO88593" => Some(encoding_rs::ISO_8859_3),
        "ISO-8859-4" | "ISO8859-4" | "ISO88594" => Some(encoding_rs::ISO_8859_4),
        "ISO-8859-5" | "ISO8859-5" | "ISO88595" => Some(encoding_rs::ISO_8859_5),
        "ISO-8859-6" | "ISO8859-6" | "ISO88596" => Some(encoding_rs::ISO_8859_6),
        "ISO-8859-7" | "ISO8859-7" | "ISO88597" => Some(encoding_rs::ISO_8859_7),
        "ISO-8859-8" | "ISO8859-8" | "ISO88598" => Some(encoding_rs::ISO_8859_8),
        "ISO-8859-10" | "ISO8859-10" => Some(encoding_rs::ISO_8859_10),
        "ISO-8859-13" | "ISO8859-13" => Some(encoding_rs::ISO_8859_13),
        "ISO-8859-14" | "ISO8859-14" => Some(encoding_rs::ISO_8859_14),
        "ISO-8859-15" | "ISO8859-15" | "LATIN9" => Some(encoding_rs::ISO_8859_15),
        "ISO-8859-16" | "ISO8859-16" => Some(encoding_rs::ISO_8859_16),
        "MACINTOSH" | "MACROMAN" | "10000" => Some(encoding_rs::MACINTOSH),
        "X-MAC-CYRILLIC" | "MACCYRILLIC" | "10007" => Some(encoding_rs::X_MAC_CYRILLIC),
        _ => None,
    };
    explicit.or_else(|| RsEncoding::for_label(trimmed.as_bytes()))
}

/// Map a `.dbf` Language Driver ID (header byte 29) to an
/// `encoding_rs::Encoding` per the ESRI / dBASE IV / Visual FoxPro LDID table.
pub(super) fn encoding_from_dbf_ldid(ldid: u8) -> Option<&'static RsEncoding> {
    match ldid {
        // Western European / ANSI / DOS US-Multilingual
        0x01 | 0x02 | 0x03 | 0x57 | 0x58 | 0x59 => Some(encoding_rs::WINDOWS_1252),
        // Mac Roman
        0x04 => Some(encoding_rs::MACINTOSH),
        // Japanese Shift-JIS
        0x13 | 0x7B => Some(encoding_rs::SHIFT_JIS),
        // Central / Eastern European (DOS 852 / Windows 1250)
        0x1D | 0x1F | 0x22 | 0x23 | 0x64 | 0x68 | 0x69 | 0xC8 => Some(encoding_rs::WINDOWS_1250),
        // Cyrillic DOS / OEM 866
        0x24 | 0x26 | 0x65 => Some(encoding_rs::IBM866),
        // Simplified Chinese GBK (936)
        0x4D | 0x7A => Some(encoding_rs::GBK),
        // Korean EUC-KR (949)
        0x4E | 0x79 => Some(encoding_rs::EUC_KR),
        // Traditional Chinese Big5 (950)
        0x4F | 0x78 => Some(encoding_rs::BIG5),
        // Thai Windows-874
        0x50 | 0x7C => Some(encoding_rs::WINDOWS_874),
        // Greek (737 / 1253)
        0x6A | 0xCB => Some(encoding_rs::WINDOWS_1253),
        // Turkish (857 / 1254)
        0x6B | 0xCA => Some(encoding_rs::WINDOWS_1254),
        // Hebrew Windows-1255
        0x7D => Some(encoding_rs::WINDOWS_1255),
        // Arabic Windows-1256
        0x7E => Some(encoding_rs::WINDOWS_1256),
        // Mac Cyrillic
        0x96 => Some(encoding_rs::X_MAC_CYRILLIC),
        // Mac Eastern European / Greek
        0x97 => Some(encoding_rs::WINDOWS_1250),
        0x98 => Some(encoding_rs::WINDOWS_1253),
        // Windows-1251 Cyrillic
        0xC9 => Some(encoding_rs::WINDOWS_1251),
        // Windows-1257 Baltic
        0xCC => Some(encoding_rs::WINDOWS_1257),
        // UTF-8 (QGIS / GDAL convention)
        0xF0 => Some(encoding_rs::UTF_8),
        _ => None,
    }
}
