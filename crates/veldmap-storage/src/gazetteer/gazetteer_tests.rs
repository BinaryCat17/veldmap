//! Unit tests for the offline `.bin.zst` gazetteer schema, `zstd` codec,
//! corruption/bounds rejection, `OnceLock` built-in fixture, and Unicode ranker.

use super::{
    GAZETTEER_MAGIC, GAZETTEER_VERSION, GazetteerEntry, GazetteerError, GazetteerIndex,
    GazetteerKind, MAX_GAZETTEER_ENTRIES, encode_raw, encode_zst,
};
use crate::test_support::TestTempDir;

#[test]
fn zst_round_trip_and_file_load_preserve_entries() {
    let entries = vec![
        GazetteerEntry {
            name: "Z\u{00fc}rich".to_owned(),
            alt_name: "Zurich".to_owned(),
            country_code: *b"CH",
            kind: GazetteerKind::City,
            lat_deg: 47.3769,
            lon_deg: 8.5417,
            radius_deg: 0.14,
            population: 421_000,
        },
        GazetteerEntry {
            name: "Rostov-on-Don".to_owned(),
            alt_name: "\u{0420}\u{043e}\u{0441}\u{0442}\u{043e}\u{0432}-\u{043d}\u{0430}-\u{0414}\u{043e}\u{043d}\u{0443}".to_owned(),
            country_code: *b"RU",
            kind: GazetteerKind::City,
            lat_deg: 47.2357,
            lon_deg: 39.7015,
            radius_deg: 0.18,
            population: 1_137_000,
        },
        GazetteerEntry {
            name: "Antarctic Ridge".to_owned(),
            alt_name: String::new(),
            country_code: *b"  ",
            kind: GazetteerKind::Landmark,
            lat_deg: -75.25,
            lon_deg: 123.35,
            radius_deg: 0.5,
            population: 0,
        },
    ];

    let zst_bytes = encode_zst(&entries).expect("encode_zst");
    let decoded = GazetteerIndex::decode_zst(&zst_bytes).expect("decode_zst");
    assert_eq!(decoded.len(), 3);

    let hits = decoded.search("zurich", 5);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry.name, "Z\u{00fc}rich");
    assert_eq!(hits[0].entry.country_code_str(), Some("CH"));
    assert!((hits[0].entry.lat_deg - 47.3769).abs() < 1e-5);
    assert!((hits[0].entry.lon_deg - 8.5417).abs() < 1e-5);

    // Cyrillic query via `\u{...}` escapes (English-only CI hygiene).
    let cyr_hits = decoded.search("\u{0440}\u{043e}\u{0441}\u{0442}\u{043e}\u{0432}", 5);
    assert_eq!(cyr_hits.len(), 1);
    assert_eq!(cyr_hits[0].entry.name, "Rostov-on-Don");
    assert_eq!(cyr_hits[0].rank, 3); // alt prefix

    let blank_cc = decoded.search("Antarctic", 5);
    assert_eq!(blank_cc.len(), 1);
    assert_eq!(blank_cc[0].entry.country_code_str(), None);

    // Verify on-disk `.bin.zst` file loader.
    let dir = TestTempDir::new("gazetteer-file");
    let path = dir.path().join("places.bin.zst");
    std::fs::write(&path, &zst_bytes).expect("write zst file");
    let from_file = GazetteerIndex::load_zst_file(&path).expect("load_zst_file");
    assert_eq!(from_file.len(), 3);
}

#[test]
fn builtin_oncelock_fixture_searches_unicode_and_ranks_exact_prefix_population() {
    let idx = GazetteerIndex::builtin();
    assert!(!idx.is_empty());
    assert!(idx.len() >= 30);

    // Diacritic folding: ASCII "sao paulo" and "montreal" match accented entries.
    let sp = idx.search("sao paulo", 5);
    assert!(!sp.is_empty());
    assert_eq!(sp[0].entry.name, "S\u{00e3}o Paulo");

    let mtl = idx.search("Montreal", 5);
    assert!(!mtl.is_empty());
    assert_eq!(mtl[0].entry.name, "Montr\u{00e9}al");

    // Cyrillic `io` folding and case-insensitive match.
    let msk = idx.search("\u{043c}\u{043e}\u{0441}\u{043a}\u{0432}\u{0430}", 5);
    assert_eq!(msk.len(), 1);
    assert_eq!(msk[0].entry.name, "Moscow");

    // Prefix ranking tie-breaks by descending population (`New Delhi` > `New York`).
    let new_hits = idx.search("New ", 5);
    assert!(new_hits.len() >= 2);
    assert_eq!(new_hits[0].entry.name, "New Delhi");
    assert_eq!(new_hits[1].entry.name, "New York");

    // Empty / whitespace queries return empty without error.
    assert!(idx.search("   ", 5).is_empty());
    assert!(idx.search("London", 0).is_empty());
}

#[test]
fn corrupt_truncated_and_invalid_payloads_fail_cleanly() {
    // Garbage zstd frame.
    let err = GazetteerIndex::decode_zst(b"not valid zstd").err();
    assert!(matches!(err, Some(GazetteerError::Codec(_))));

    // Bad magic.
    let bad_magic = zstd::bulk::compress(b"XXXX\x01\x00\x00\x00\x00\x00\x00\x00", 1).expect("zst");
    assert!(matches!(
        GazetteerIndex::decode_zst(&bad_magic),
        Err(GazetteerError::InvalidMagic)
    ));

    // Unsupported version.
    let mut bad_ver = Vec::new();
    bad_ver.extend_from_slice(&GAZETTEER_MAGIC);
    bad_ver.extend_from_slice(&(GAZETTEER_VERSION + 1).to_le_bytes());
    bad_ver.extend_from_slice(&0u16.to_le_bytes());
    bad_ver.extend_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        GazetteerIndex::decode_raw(&bad_ver),
        Err(GazetteerError::UnsupportedVersion(2))
    ));

    // Entry count exceeding MAX_GAZETTEER_ENTRIES.
    let mut too_many = Vec::new();
    too_many.extend_from_slice(&GAZETTEER_MAGIC);
    too_many.extend_from_slice(&GAZETTEER_VERSION.to_le_bytes());
    too_many.extend_from_slice(&0u16.to_le_bytes());
    too_many.extend_from_slice(&((MAX_GAZETTEER_ENTRIES as u32) + 1).to_le_bytes());
    assert!(matches!(
        GazetteerIndex::decode_raw(&too_many),
        Err(GazetteerError::TooManyEntries(_))
    ));

    // Truncated body.
    let valid_raw = encode_raw(&[GazetteerEntry {
        name: "Test".to_owned(),
        alt_name: String::new(),
        country_code: *b"US",
        kind: GazetteerKind::Town,
        lat_deg: 10.0,
        lon_deg: 20.0,
        radius_deg: 0.1,
        population: 1000,
    }])
    .expect("encode_raw");
    assert!(matches!(
        GazetteerIndex::decode_raw(&valid_raw[..valid_raw.len() - 2]),
        Err(GazetteerError::Truncated)
    ));

    // Trailing garbage bytes.
    let mut with_tail = valid_raw.clone();
    with_tail.push(0xAA);
    assert!(matches!(
        GazetteerIndex::decode_raw(&with_tail),
        Err(GazetteerError::TrailingBytes(1))
    ));

    // Invalid UTF-8 inside name bytes.
    let mut bad_utf8 = valid_raw;
    let last_idx = bad_utf8.len() - 1;
    bad_utf8[last_idx] = 0xFF;
    assert!(matches!(
        GazetteerIndex::decode_raw(&bad_utf8),
        Err(GazetteerError::InvalidUtf8)
    ));

    // Out-of-range coordinates rejected on encode.
    assert!(matches!(
        encode_raw(&[GazetteerEntry {
            name: "BadLat".to_owned(),
            alt_name: String::new(),
            country_code: *b"US",
            kind: GazetteerKind::Town,
            lat_deg: 95.0,
            lon_deg: 0.0,
            radius_deg: 0.1,
            population: 0,
        }]),
        Err(GazetteerError::InvalidCoordinates { .. })
    ));
}
