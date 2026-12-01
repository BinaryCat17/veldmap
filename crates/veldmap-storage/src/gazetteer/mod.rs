//! Offline `.bin.zst` gazetteer schema, bounded `zstd` decompressor,
//! `OnceLock` loader, and fast (`< 1 ms`) Unicode-aware prefix/substring ranker.
//!
//! Lives in `veldmap-storage` rather than `veldmap-core` so `veldmap-core`
//! remains permanently C-free (`core_forbidden` bans `zstd`) while reusing the
//! workspace's existing self-contained `zstd` crate (`0` new crates in
//! `Cargo.lock`).
//!
//! ## Binary Schema (`VMGZ` v1, little-endian, compressed with `zstd`)
//!
//! | Field | Type | Constraints |
//! |---|---|---|
//! | `magic` | `[u8; 4]` | `b"VMGZ"` |
//! | `version` | `u16` | `1` |
//! | `flags` | `u16` | `0` (reserved) |
//! | `entry_count` | `u32` | `<= MAX_GAZETTEER_ENTRIES` |
//!
//! Followed by `entry_count` records:
//! - `lat_e6: i32` (`[-90_000_000, 90_000_000]`)
//! - `lon_e6: i32` (`[-180_000_000, 180_000_000]`)
//! - `radius_m: u32` (suggested camera framing radius in metres, `> 0`)
//! - `population: u32` (prominence tie-breaker)
//! - `kind: u8` (`0..=5`, [`GazetteerKind`])
//! - `country_code: [u8; 2]` (uppercase ASCII ISO-3166-1 alpha-2 or `b"  "`)
//! - `name_len: u16` (`1..=MAX_GAZETTEER_NAME_BYTES`) + UTF-8 `name` bytes
//! - `alt_len: u16` (`0..=MAX_GAZETTEER_NAME_BYTES`) + UTF-8 `alt_name` bytes

use std::cmp::Reverse;
use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::OnceLock;

use thiserror::Error;

/// Magic header identifying an uncompressed VeldMap gazetteer payload.
pub const GAZETTEER_MAGIC: [u8; 4] = *b"VMGZ";

/// Current binary schema version for `.bin.zst` gazetteer payloads.
pub const GAZETTEER_VERSION: u16 = 1;

/// Hard upper bound on entry count admitted by [`GazetteerIndex::decode_zst`].
pub const MAX_GAZETTEER_ENTRIES: usize = 500_000;

/// Hard upper bound on decompressed gazetteer bytes (`32 MiB`) to prevent
/// zstd zip-bomb OOMs on corrupt or untrusted payloads.
pub const MAX_GAZETTEER_UNCOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

/// Hard upper bound on compressed `.bin.zst` file bytes (`16 MiB`).
pub const MAX_GAZETTEER_COMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// Maximum UTF-8 byte length of a single entry's `name` or `alt_name`.
pub const MAX_GAZETTEER_NAME_BYTES: usize = 256;

const HEADER_BYTES: usize = 12;
const ENTRY_FIXED_BYTES: usize = 23;
const METRES_PER_DEG: f64 = 111_320.0;
const MIN_RADIUS_M: u32 = 100;
const MAX_RADIUS_M: u32 = 5_000_000;
const MIN_RADIUS_DEG: f64 = 0.001;
const MAX_RADIUS_DEG: f64 = 45.0;

/// Coarse semantic category of a gazetteer place.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum GazetteerKind {
    Country = 0,
    Region = 1,
    City = 2,
    Town = 3,
    Landmark = 4,
    Water = 5,
}

impl GazetteerKind {
    fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Country),
            1 => Some(Self::Region),
            2 => Some(Self::City),
            3 => Some(Self::Town),
            4 => Some(Self::Landmark),
            5 => Some(Self::Water),
            _ => None,
        }
    }

    /// Short human-readable badge label for UI display.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Country => "Country",
            Self::Region => "Region",
            Self::City => "City",
            Self::Town => "Town",
            Self::Landmark => "Landmark",
            Self::Water => "Water",
        }
    }
}

/// Errors returned when encoding, decompressing, or decoding a `.bin.zst`
/// gazetteer payload.
#[derive(Debug, Error)]
pub enum GazetteerError {
    #[error("gazetteer I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("gazetteer zstd compression/decompression failed: {0}")]
    Codec(String),
    #[error("gazetteer payload exceeds {limit_bytes} B limit")]
    TooLarge { limit_bytes: usize },
    #[error("invalid gazetteer header magic")]
    InvalidMagic,
    #[error("unsupported gazetteer schema version {0} (expected {GAZETTEER_VERSION})")]
    UnsupportedVersion(u16),
    #[error("unsupported gazetteer header flags {0:#06x}")]
    UnsupportedFlags(u16),
    #[error("gazetteer entry count {0} exceeds {MAX_GAZETTEER_ENTRIES} limit")]
    TooManyEntries(usize),
    #[error("truncated gazetteer payload")]
    Truncated,
    #[error("unexpected trailing bytes ({0} B) after gazetteer entries")]
    TrailingBytes(usize),
    #[error("invalid UTF-8 in gazetteer entry")]
    InvalidUtf8,
    #[error("invalid coordinates ({lat_deg}, {lon_deg}) in gazetteer entry")]
    InvalidCoordinates { lat_deg: f64, lon_deg: f64 },
    #[error("invalid gazetteer entry: {0}")]
    InvalidEntry(String),
}

/// Single place record stored in a VeldMap offline gazetteer.
#[derive(Clone, Debug, PartialEq)]
pub struct GazetteerEntry {
    pub name: String,
    pub alt_name: String,
    pub country_code: [u8; 2],
    pub kind: GazetteerKind,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub radius_deg: f64,
    pub population: u32,
}

impl GazetteerEntry {
    /// Return the 2-letter ASCII country code if present and non-blank.
    pub fn country_code_str(&self) -> Option<&str> {
        if self.country_code == *b"  " {
            return None;
        }
        std::str::from_utf8(&self.country_code)
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// Ranked match returned by [`GazetteerIndex::search`].
#[derive(Clone, Debug, PartialEq)]
pub struct GazetteerMatch<'a> {
    pub entry: &'a GazetteerEntry,
    /// Lower rank is a stronger match (`0` = exact primary, `1` = exact alt,
    /// `2` = primary prefix, `3` = alt prefix, `4` = word prefix, `5` = substring).
    pub rank: u8,
}

struct IndexedEntry {
    entry: GazetteerEntry,
    name_folded: String,
    alt_folded: String,
}

/// In-memory offline gazetteer backed by pre-folded Unicode search keys for
/// sub-millisecond, zero-HTTP autocomplete.
pub struct GazetteerIndex {
    entries: Vec<IndexedEntry>,
}

static BUILTIN_GAZETTEER: OnceLock<GazetteerIndex> = OnceLock::new();

impl GazetteerIndex {
    /// Return the process-wide `OnceLock`-cached built-in offline gazetteer,
    /// decompressed once from the deterministic synthetic `.bin.zst` fixture.
    ///
    /// Full `Natural Earth 1:10m` / `GeoNames cities15000` `.bin.zst` asset
    /// ingestion and `CC BY 4.0` provenance remain deferred to human review.
    pub fn builtin() -> &'static Self {
        BUILTIN_GAZETTEER.get_or_init(|| {
            let entries = synthetic_fixture_entries();
            match encode_zst(&entries).and_then(|bytes| Self::decode_zst(&bytes)) {
                Ok(index) => index,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Failed to round-trip built-in synthetic gazetteer through zstd; falling back to direct entries"
                    );
                    Self::from_entries(entries)
                }
            }
        })
    }

    /// Construct a [`GazetteerIndex`] directly from validated in-memory entries.
    pub fn from_entries(entries: Vec<GazetteerEntry>) -> Self {
        let indexed = entries
            .into_iter()
            .map(|entry| {
                let name_folded = fold_search_text(&entry.name);
                let alt_folded = fold_search_text(&entry.alt_name);
                IndexedEntry {
                    entry,
                    name_folded,
                    alt_folded,
                }
            })
            .collect();
        Self { entries: indexed }
    }

    /// Load and decompress a `.bin.zst` gazetteer file from disk, enforcing
    /// compressed and decompressed byte caps before decoding.
    pub fn load_zst_file(path: &Path) -> Result<Self, GazetteerError> {
        let compressed = crate::file_source::read_regular_file_bytes_limited(
            path,
            MAX_GAZETTEER_COMPRESSED_BYTES as u64,
        )
        .map_err(|err| match err {
            crate::StorageError::FileTooLarge { .. } => GazetteerError::TooLarge {
                limit_bytes: MAX_GAZETTEER_COMPRESSED_BYTES,
            },
            crate::StorageError::Io(io_err) => GazetteerError::Io(io_err),
            other => GazetteerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                other.to_string(),
            )),
        })?;
        Self::decode_zst(&compressed)
    }

    /// Decompress and decode a `.bin.zst` gazetteer byte buffer with explicit
    /// memory, header, coordinate, and UTF-8 validation.
    pub fn decode_zst(compressed: &[u8]) -> Result<Self, GazetteerError> {
        if compressed.len() > MAX_GAZETTEER_COMPRESSED_BYTES {
            return Err(GazetteerError::TooLarge {
                limit_bytes: MAX_GAZETTEER_COMPRESSED_BYTES,
            });
        }
        let decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed))
            .map_err(|e| GazetteerError::Codec(e.to_string()))?;
        let mut raw = Vec::new();
        let cap = (MAX_GAZETTEER_UNCOMPRESSED_BYTES as u64).saturating_add(1);
        decoder
            .take(cap)
            .read_to_end(&mut raw)
            .map_err(|e| GazetteerError::Codec(e.to_string()))?;
        if raw.len() > MAX_GAZETTEER_UNCOMPRESSED_BYTES {
            return Err(GazetteerError::TooLarge {
                limit_bytes: MAX_GAZETTEER_UNCOMPRESSED_BYTES,
            });
        }
        Self::decode_raw(&raw)
    }

    /// Decode an uncompressed `VMGZ` v1 byte slice into a [`GazetteerIndex`].
    pub fn decode_raw(raw: &[u8]) -> Result<Self, GazetteerError> {
        if raw.len() < HEADER_BYTES {
            return Err(GazetteerError::Truncated);
        }
        if raw[0..4] != GAZETTEER_MAGIC {
            return Err(GazetteerError::InvalidMagic);
        }
        let version = u16::from_le_bytes([raw[4], raw[5]]);
        if version != GAZETTEER_VERSION {
            return Err(GazetteerError::UnsupportedVersion(version));
        }
        let flags = u16::from_le_bytes([raw[6], raw[7]]);
        if flags != 0 {
            return Err(GazetteerError::UnsupportedFlags(flags));
        }
        let entry_count = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize;
        if entry_count > MAX_GAZETTEER_ENTRIES {
            return Err(GazetteerError::TooManyEntries(entry_count));
        }
        let min_body_bytes = entry_count.saturating_mul(ENTRY_FIXED_BYTES);
        if raw.len().saturating_sub(HEADER_BYTES) < min_body_bytes {
            return Err(GazetteerError::Truncated);
        }

        let mut offset = HEADER_BYTES;
        let mut entries = Vec::with_capacity(entry_count);

        for _ in 0..entry_count {
            let fixed = read_slice(raw, &mut offset, ENTRY_FIXED_BYTES)?;
            let lat_e6 = i32::from_le_bytes([fixed[0], fixed[1], fixed[2], fixed[3]]);
            let lon_e6 = i32::from_le_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]);
            let radius_m = u32::from_le_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]);
            let population = u32::from_le_bytes([fixed[12], fixed[13], fixed[14], fixed[15]]);
            let kind_raw = fixed[16];
            let country_code = [fixed[17], fixed[18]];
            let name_len = u16::from_le_bytes([fixed[19], fixed[20]]) as usize;
            let alt_len = u16::from_le_bytes([fixed[21], fixed[22]]) as usize;

            if !(-90_000_000..=90_000_000).contains(&lat_e6)
                || !(-180_000_000..=180_000_000).contains(&lon_e6)
            {
                return Err(GazetteerError::InvalidCoordinates {
                    lat_deg: f64::from(lat_e6) * 1e-6,
                    lon_deg: f64::from(lon_e6) * 1e-6,
                });
            }
            if radius_m == 0 {
                return Err(GazetteerError::InvalidEntry(
                    "radius_m must be > 0".to_owned(),
                ));
            }
            let Some(kind) = GazetteerKind::from_u8(kind_raw) else {
                return Err(GazetteerError::InvalidEntry(format!(
                    "unknown gazetteer kind {kind_raw}"
                )));
            };
            if !is_valid_country_code(country_code) {
                return Err(GazetteerError::InvalidEntry(
                    "country code must be 2 uppercase ASCII letters or spaces".to_owned(),
                ));
            }
            if name_len == 0 || name_len > MAX_GAZETTEER_NAME_BYTES {
                return Err(GazetteerError::InvalidEntry(format!(
                    "name byte length {name_len} out of range 1..={MAX_GAZETTEER_NAME_BYTES}"
                )));
            }
            if alt_len > MAX_GAZETTEER_NAME_BYTES {
                return Err(GazetteerError::InvalidEntry(format!(
                    "alt_name byte length {alt_len} exceeds {MAX_GAZETTEER_NAME_BYTES}"
                )));
            }

            let name_bytes = read_slice(raw, &mut offset, name_len)?;
            let alt_bytes = read_slice(raw, &mut offset, alt_len)?;
            let name = std::str::from_utf8(name_bytes)
                .map_err(|_| GazetteerError::InvalidUtf8)?
                .to_owned();
            let alt_name = std::str::from_utf8(alt_bytes)
                .map_err(|_| GazetteerError::InvalidUtf8)?
                .to_owned();

            let lat_deg = f64::from(lat_e6) * 1e-6;
            let lon_deg = f64::from(lon_e6) * 1e-6;
            let radius_deg =
                (f64::from(radius_m) / METRES_PER_DEG).clamp(MIN_RADIUS_DEG, MAX_RADIUS_DEG);

            entries.push(GazetteerEntry {
                name,
                alt_name,
                country_code,
                kind,
                lat_deg,
                lon_deg,
                radius_deg,
                population,
            });
        }

        if offset != raw.len() {
            return Err(GazetteerError::TrailingBytes(raw.len() - offset));
        }

        Ok(Self::from_entries(entries))
    }

    /// Number of places indexed in this gazetteer.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return `true` when this gazetteer contains zero places.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Search for up to `limit` places matching `query` (Unicode case- and
    /// diacritic-folded exact > prefix > word-prefix > substring ranking,
    /// tie-broken by descending population then ascending name).
    pub fn search(&self, query: &str, limit: usize) -> Vec<GazetteerMatch<'_>> {
        if limit == 0 {
            return Vec::new();
        }
        let needle = fold_search_text(query);
        if needle.is_empty() {
            return Vec::new();
        }

        let mut matches: Vec<GazetteerMatch<'_>> = Vec::new();
        for item in &self.entries {
            if let Some(rank) = match_rank(item, &needle) {
                matches.push(GazetteerMatch {
                    entry: &item.entry,
                    rank,
                });
            }
        }
        matches.sort_by(|a, b| {
            (a.rank, Reverse(a.entry.population), a.entry.name.as_str()).cmp(&(
                b.rank,
                Reverse(b.entry.population),
                b.entry.name.as_str(),
            ))
        });
        matches.truncate(limit);
        matches
    }
}

/// Encode `entries` into the `VMGZ` v1 binary schema and compress with `zstd`.
pub fn encode_zst(entries: &[GazetteerEntry]) -> Result<Vec<u8>, GazetteerError> {
    let raw = encode_raw(entries)?;
    zstd::bulk::compress(&raw, 3).map_err(|e| GazetteerError::Codec(e.to_string()))
}

/// Encode `entries` into an uncompressed `VMGZ` v1 binary buffer.
pub fn encode_raw(entries: &[GazetteerEntry]) -> Result<Vec<u8>, GazetteerError> {
    if entries.len() > MAX_GAZETTEER_ENTRIES {
        return Err(GazetteerError::TooManyEntries(entries.len()));
    }
    let count_u32 =
        u32::try_from(entries.len()).map_err(|_| GazetteerError::TooManyEntries(entries.len()))?;

    let mut out = Vec::with_capacity(HEADER_BYTES + entries.len() * (ENTRY_FIXED_BYTES + 24));
    out.extend_from_slice(&GAZETTEER_MAGIC);
    out.extend_from_slice(&GAZETTEER_VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count_u32.to_le_bytes());

    for entry in entries {
        if !entry.lat_deg.is_finite()
            || !entry.lon_deg.is_finite()
            || !(-90.0..=90.0).contains(&entry.lat_deg)
            || !(-180.0..=180.0).contains(&entry.lon_deg)
        {
            return Err(GazetteerError::InvalidCoordinates {
                lat_deg: entry.lat_deg,
                lon_deg: entry.lon_deg,
            });
        }
        if !is_valid_country_code(entry.country_code) {
            return Err(GazetteerError::InvalidEntry(
                "country code must be 2 uppercase ASCII letters or spaces".to_owned(),
            ));
        }
        let name = entry.name.trim();
        let alt = entry.alt_name.trim();
        if name.is_empty() || name.len() > MAX_GAZETTEER_NAME_BYTES {
            return Err(GazetteerError::InvalidEntry(format!(
                "entry name byte length {} out of range 1..={MAX_GAZETTEER_NAME_BYTES}",
                name.len()
            )));
        }
        if alt.len() > MAX_GAZETTEER_NAME_BYTES {
            return Err(GazetteerError::InvalidEntry(format!(
                "entry alt_name byte length {} exceeds {MAX_GAZETTEER_NAME_BYTES}",
                alt.len()
            )));
        }
        let lat_e6 = (entry.lat_deg * 1_000_000.0).round() as i32;
        let lon_e6 = (entry.lon_deg * 1_000_000.0).round() as i32;
        let radius_m = if entry.radius_deg.is_finite() && entry.radius_deg > 0.0 {
            ((entry.radius_deg * METRES_PER_DEG).round() as i64)
                .clamp(i64::from(MIN_RADIUS_M), i64::from(MAX_RADIUS_M)) as u32
        } else {
            10_000
        };

        out.extend_from_slice(&lat_e6.to_le_bytes());
        out.extend_from_slice(&lon_e6.to_le_bytes());
        out.extend_from_slice(&radius_m.to_le_bytes());
        out.extend_from_slice(&entry.population.to_le_bytes());
        out.push(entry.kind as u8);
        out.extend_from_slice(&entry.country_code);
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(alt.len() as u16).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(alt.as_bytes());

        if out.len() > MAX_GAZETTEER_UNCOMPRESSED_BYTES {
            return Err(GazetteerError::TooLarge {
                limit_bytes: MAX_GAZETTEER_UNCOMPRESSED_BYTES,
            });
        }
    }

    Ok(out)
}

fn read_slice<'a>(
    raw: &'a [u8],
    offset: &mut usize,
    len: usize,
) -> Result<&'a [u8], GazetteerError> {
    let end = offset.checked_add(len).ok_or(GazetteerError::Truncated)?;
    let slice = raw.get(*offset..end).ok_or(GazetteerError::Truncated)?;
    *offset = end;
    Ok(slice)
}

fn is_valid_country_code(code: [u8; 2]) -> bool {
    code == *b"  " || (code[0].is_ascii_uppercase() && code[1].is_ascii_uppercase())
}

fn match_rank(item: &IndexedEntry, needle: &str) -> Option<u8> {
    if item.name_folded == needle {
        return Some(0);
    }
    if !item.alt_folded.is_empty() && item.alt_folded == needle {
        return Some(1);
    }
    if item.name_folded.starts_with(needle) {
        return Some(2);
    }
    if !item.alt_folded.is_empty() && item.alt_folded.starts_with(needle) {
        return Some(3);
    }
    if contains_word_prefix(&item.name_folded, needle)
        || (!item.alt_folded.is_empty() && contains_word_prefix(&item.alt_folded, needle))
    {
        return Some(4);
    }
    if item.name_folded.contains(needle)
        || (!item.alt_folded.is_empty() && item.alt_folded.contains(needle))
    {
        return Some(5);
    }
    None
}

fn contains_word_prefix(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.starts_with(needle))
}

/// Normalize text for case- and common Latin-diacritic-insensitive gazetteer
/// matching while preserving full Unicode scripts (e.g. Cyrillic, Greek, CJK).
pub(crate) fn fold_search_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        prev_space = false;
        for lower in ch.to_lowercase() {
            match lower {
                '\u{00e0}'..='\u{00e5}' | '\u{0101}' | '\u{0103}' | '\u{0105}' => out.push('a'),
                '\u{00e7}' | '\u{0107}' | '\u{010d}' => out.push('c'),
                '\u{010f}' | '\u{0111}' => out.push('d'),
                '\u{00e8}'..='\u{00eb}' | '\u{0113}' | '\u{0117}' | '\u{0119}' | '\u{011b}' => {
                    out.push('e');
                }
                '\u{00ec}'..='\u{00ef}' | '\u{012b}' | '\u{012f}' | '\u{0131}' => out.push('i'),
                '\u{0142}' => out.push('l'),
                '\u{00f1}' | '\u{0144}' | '\u{0148}' => out.push('n'),
                '\u{00f2}'..='\u{00f6}' | '\u{00f8}' | '\u{014d}' | '\u{0151}' => out.push('o'),
                '\u{0159}' => out.push('r'),
                '\u{015b}' | '\u{015f}' | '\u{0161}' => out.push('s'),
                '\u{00df}' => out.push_str("ss"),
                '\u{0163}' | '\u{0165}' => out.push('t'),
                '\u{00f9}'..='\u{00fc}' | '\u{016b}' | '\u{016f}' | '\u{0171}' | '\u{0173}' => {
                    out.push('u');
                }
                '\u{00fd}' | '\u{00ff}' => out.push('y'),
                '\u{017a}' | '\u{017c}' | '\u{017e}' => out.push('z'),
                // Cyrillic `io` (`\u{0451}`) folds to `ie` (`\u{0435}`).
                '\u{0451}' => out.push('\u{0435}'),
                other => out.push(other),
            }
        }
    }
    out
}

/// Deterministic in-repo synthetic offline gazetteer fixture spanning major
/// world cities and EO/Agronomy/Forestry/Cadastral reference places (zero
/// third-party dataset licensing; full `Natural Earth 1:10m` / `GeoNames`
/// ingestion is deferred to human review).
#[expect(
    clippy::too_many_arguments,
    reason = "concise table-driven synthetic fixture constructor"
)]
fn place(
    name: &str,
    alt_name: &str,
    country_code: [u8; 2],
    kind: GazetteerKind,
    lat_deg: f64,
    lon_deg: f64,
    radius_deg: f64,
    population: u32,
) -> GazetteerEntry {
    GazetteerEntry {
        name: name.to_owned(),
        alt_name: alt_name.to_owned(),
        country_code,
        kind,
        lat_deg,
        lon_deg,
        radius_deg,
        population,
    }
}

pub(crate) fn synthetic_fixture_entries() -> Vec<GazetteerEntry> {
    vec![
        place(
            "London",
            "Greater London",
            *b"GB",
            GazetteerKind::City,
            51.5074,
            -0.1278,
            0.25,
            8_982_000,
        ),
        place(
            "Paris",
            "\u{00ce}le-de-France",
            *b"FR",
            GazetteerKind::City,
            48.8566,
            2.3522,
            0.22,
            2_161_000,
        ),
        place(
            "Berlin",
            "Brandenburg",
            *b"DE",
            GazetteerKind::City,
            52.5200,
            13.4050,
            0.22,
            3_645_000,
        ),
        place(
            "Munich",
            "M\u{00fc}nchen",
            *b"DE",
            GazetteerKind::City,
            48.1351,
            11.5820,
            0.18,
            1_488_000,
        ),
        place(
            "Z\u{00fc}rich",
            "Zurich",
            *b"CH",
            GazetteerKind::City,
            47.3769,
            8.5417,
            0.14,
            421_000,
        ),
        place(
            "Geneva",
            "Gen\u{00e8}ve",
            *b"CH",
            GazetteerKind::City,
            46.2044,
            6.1432,
            0.12,
            203_000,
        ),
        place(
            "Amsterdam",
            "North Holland",
            *b"NL",
            GazetteerKind::City,
            52.3676,
            4.9041,
            0.16,
            872_000,
        ),
        place(
            "Madrid",
            "Comunidad de Madrid",
            *b"ES",
            GazetteerKind::City,
            40.4168,
            -3.7038,
            0.22,
            3_223_000,
        ),
        place(
            "Rome",
            "Roma",
            *b"IT",
            GazetteerKind::City,
            41.9028,
            12.4964,
            0.20,
            2_873_000,
        ),
        place(
            "Vienna",
            "Wien",
            *b"AT",
            GazetteerKind::City,
            48.2082,
            16.3738,
            0.18,
            1_921_000,
        ),
        place(
            "Warsaw",
            "Warszawa",
            *b"PL",
            GazetteerKind::City,
            52.2297,
            21.0122,
            0.20,
            1_794_000,
        ),
        place(
            "Stockholm",
            "Sweden",
            *b"SE",
            GazetteerKind::City,
            59.3293,
            18.0686,
            0.20,
            975_000,
        ),
        place(
            "Oslo",
            "Norway",
            *b"NO",
            GazetteerKind::City,
            59.9139,
            10.7522,
            0.18,
            697_000,
        ),
        place(
            "Athens",
            "Athina",
            *b"GR",
            GazetteerKind::City,
            37.9838,
            23.7275,
            0.18,
            664_000,
        ),
        place(
            "Istanbul",
            "Bosphorus",
            *b"TR",
            GazetteerKind::City,
            41.0082,
            28.9784,
            0.28,
            15_460_000,
        ),
        place(
            "Moscow",
            "\u{041c}\u{043e}\u{0441}\u{043a}\u{0432}\u{0430}",
            *b"RU",
            GazetteerKind::City,
            55.7558,
            37.6173,
            0.30,
            12_655_000,
        ),
        place(
            "Rostov-on-Don",
            "\u{0420}\u{043e}\u{0441}\u{0442}\u{043e}\u{0432}-\u{043d}\u{0430}-\u{0414}\u{043e}\u{043d}\u{0443}",
            *b"RU",
            GazetteerKind::City,
            47.2357,
            39.7015,
            0.18,
            1_137_000,
        ),
        place(
            "Kyiv",
            "\u{041a}\u{0438}\u{0457}\u{0432}",
            *b"UA",
            GazetteerKind::City,
            50.4501,
            30.5234,
            0.22,
            2_962_000,
        ),
        place(
            "New York",
            "New York City",
            *b"US",
            GazetteerKind::City,
            40.7128,
            -74.0060,
            0.28,
            8_336_000,
        ),
        place(
            "San Francisco",
            "Bay Area",
            *b"US",
            GazetteerKind::City,
            37.7749,
            -122.4194,
            0.20,
            873_000,
        ),
        place(
            "Fresno",
            "San Joaquin Valley",
            *b"US",
            GazetteerKind::City,
            36.7378,
            -119.7871,
            0.18,
            542_000,
        ),
        place(
            "Des Moines",
            "Iowa",
            *b"US",
            GazetteerKind::City,
            41.5868,
            -93.6250,
            0.18,
            214_000,
        ),
        place(
            "Anchorage",
            "Alaska",
            *b"US",
            GazetteerKind::City,
            61.2181,
            -149.9003,
            0.24,
            291_000,
        ),
        place(
            "Toronto",
            "Ontario",
            *b"CA",
            GazetteerKind::City,
            43.6532,
            -79.3832,
            0.22,
            2_794_000,
        ),
        place(
            "Montr\u{00e9}al",
            "Montreal",
            *b"CA",
            GazetteerKind::City,
            45.5017,
            -73.5673,
            0.20,
            1_763_000,
        ),
        place(
            "Mexico City",
            "Ciudad de M\u{00e9}xico",
            *b"MX",
            GazetteerKind::City,
            19.4326,
            -99.1332,
            0.26,
            9_209_000,
        ),
        place(
            "S\u{00e3}o Paulo",
            "Sao Paulo",
            *b"BR",
            GazetteerKind::City,
            -23.5505,
            -46.6333,
            0.28,
            12_325_000,
        ),
        place(
            "Manaus",
            "Amazonas",
            *b"BR",
            GazetteerKind::City,
            -3.1190,
            -60.0217,
            0.25,
            2_219_000,
        ),
        place(
            "Buenos Aires",
            "Argentina",
            *b"AR",
            GazetteerKind::City,
            -34.6037,
            -58.3816,
            0.26,
            3_075_000,
        ),
        place(
            "Cairo",
            "Al Qahirah",
            *b"EG",
            GazetteerKind::City,
            30.0444,
            31.2357,
            0.24,
            9_540_000,
        ),
        place(
            "Nairobi",
            "Kenya",
            *b"KE",
            GazetteerKind::City,
            -1.2921,
            36.8219,
            0.20,
            4_397_000,
        ),
        place(
            "Cape Town",
            "Western Cape",
            *b"ZA",
            GazetteerKind::City,
            -33.9249,
            18.4241,
            0.22,
            4_618_000,
        ),
        place(
            "Tokyo",
            "Kanto",
            *b"JP",
            GazetteerKind::City,
            35.6762,
            139.6503,
            0.28,
            13_960_000,
        ),
        place(
            "Seoul",
            "South Korea",
            *b"KR",
            GazetteerKind::City,
            37.5665,
            126.9780,
            0.24,
            9_776_000,
        ),
        place(
            "Beijing",
            "Peking",
            *b"CN",
            GazetteerKind::City,
            39.9042,
            116.4074,
            0.30,
            21_540_000,
        ),
        place(
            "Singapore",
            "SG",
            *b"SG",
            GazetteerKind::City,
            1.3521,
            103.8198,
            0.14,
            5_686_000,
        ),
        place(
            "New Delhi",
            "Delhi",
            *b"IN",
            GazetteerKind::City,
            28.6139,
            77.2090,
            0.26,
            16_787_000,
        ),
        place(
            "Sydney",
            "New South Wales",
            *b"AU",
            GazetteerKind::City,
            -33.8688,
            151.2093,
            0.24,
            5_312_000,
        ),
        place(
            "Melbourne",
            "Victoria",
            *b"AU",
            GazetteerKind::City,
            -37.8136,
            144.9631,
            0.24,
            5_078_000,
        ),
        place(
            "Mount Everest",
            "Sagarmatha",
            *b"NP",
            GazetteerKind::Landmark,
            27.9881,
            86.9250,
            0.08,
            0,
        ),
        place(
            "Lake Baikal",
            "\u{0411}\u{0430}\u{0439}\u{043a}\u{0430}\u{043b}",
            *b"RU",
            GazetteerKind::Water,
            53.5587,
            108.1650,
            2.50,
            0,
        ),
        place(
            "Redwood National Park",
            "Northern California",
            *b"US",
            GazetteerKind::Landmark,
            41.2132,
            -124.0046,
            0.15,
            0,
        ),
    ]
}

#[cfg(test)]
#[path = "gazetteer_tests.rs"]
mod tests;
