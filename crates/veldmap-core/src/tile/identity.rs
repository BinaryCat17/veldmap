//! Source, band, pixel-format, and stream-partitioning identifiers
//! (`SourceFingerprint`, `SourceId`, `BandKey`, `PixelFormat`,
//! `TileStreamSpec`, `StreamKey`, `fnv1a_64`).

use std::fmt;

/// Deterministic 64-bit FNV-1a hash used for stable `Copy` source/band keys.
pub const fn fnv1a_64(bytes: &[u8]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
        i += 1;
    }
    hash
}

/// Opaque 256-bit content fingerprint uniquely identifying a raster byte stream
/// (sampled BLAKE3 digest for local files, or metadata digest for remote COGs).
///
/// Formats as 64 lowercase ASCII hex characters, which always satisfies strict
/// disk-cache `source_key` validation (`<= 128` safe ASCII bytes).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceFingerprint([u8; 32]);

impl SourceFingerprint {
    /// Wrap a 32-byte digest into an opaque [`SourceFingerprint`].
    pub const fn from_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// Borrow the raw 32-byte digest.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Encode as 64 lowercase hexadecimal ASCII characters.
    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for &byte in &self.0 {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    /// Decode a 64-character ASCII hexadecimal digest back into a
    /// [`SourceFingerprint`], returning `None` on wrong length or non-hex bytes.
    pub fn from_hex(hex: &str) -> Option<Self> {
        let bytes = hex.as_bytes();
        if bytes.len() != 64 {
            return None;
        }
        let decode_nibble = |b: u8| -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        };
        let mut digest = [0u8; 32];
        for (i, slot) in digest.iter_mut().enumerate() {
            let hi = decode_nibble(bytes[i * 2])?;
            let lo = decode_nibble(bytes[i * 2 + 1])?;
            *slot = (hi << 4) | lo;
        }
        Some(Self(digest))
    }
}

impl fmt::Display for SourceFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for SourceFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = self.to_hex();
        write!(f, "SourceFingerprint({}..)", &hex[..12])
    }
}

/// Compact identifier for a tile data source (bundled basemap, live XYZ/TMS
/// layer, local GeoTIFF, or cloud COG).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId(u64);

impl SourceId {
    /// Reserved source ID for the bundled offline global basemap.
    pub const BUNDLED_BASEMAP: Self = Self(1);

    /// Construct a `SourceId` from a raw integer (for synthetic test fixtures).
    #[cfg(any(test, feature = "test-support"))]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Whether this identifier refers to [`Self::BUNDLED_BASEMAP`].
    pub const fn is_bundled(self) -> bool {
        self.0 == Self::BUNDLED_BASEMAP.0
    }

    /// Raw 64-bit source identifier value.
    pub(super) const fn raw(self) -> u64 {
        self.0
    }

    /// Derive a deterministic `SourceId` from a stable ASCII/UTF-8 source key
    /// (e.g. a live basemap layer ID or normalized URL template).
    ///
    /// Sets the high bit so derived IDs never collide with small reserved
    /// constants such as [`Self::BUNDLED_BASEMAP`].
    pub const fn from_stable_key(key: &str) -> Self {
        Self(fnv1a_64(key.as_bytes()) | (1u64 << 63))
    }

    /// Derive a deterministic [`SourceId`] directly from the first 8 bytes of
    /// a uniform 256-bit [`SourceFingerprint`] digest, setting the high bit so
    /// it never collides with reserved constants.
    pub const fn from_fingerprint(fingerprint: &SourceFingerprint) -> Self {
        let b = fingerprint.as_bytes();
        let low = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
        Self(low | (1u64 << 63))
    }
}

/// Deterministic, `Copy` band selector avoiding heap allocations in `TileKey`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BandKey {
    /// Display-ready color composite (e.g. sRGB basemap or RGB orthophoto).
    Display,
    /// Zero-based numeric band index in a multi-band raster.
    Index(u16),
    /// Named band/variable key identified by deterministic 64-bit FNV-1a hash
    /// (raw variable name `String`s are persisted separately in metadata/JSON).
    Named(u64),
}

impl BandKey {
    /// Derive a deterministic [`BandKey::Named`] from a band/variable name via
    /// 64-bit FNV-1a ([`fnv1a_64`]).
    pub const fn named(name: &str) -> Self {
        Self::Named(fnv1a_64(name.as_bytes()))
    }
}

/// Pixel storage format for GPU and CPU tile caches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PixelFormat {
    /// 8-bit sRGB RGBA display imagery (4 bytes/pixel).
    Rgba8UnormSrgb,
    /// 32-bit IEEE float scientific samples (4 bytes/pixel, NaN = nodata).
    R32Float,
    /// 8-bit unsigned integer categorical/QA masks (1 byte/pixel).
    R8Uint,
    /// 16-bit unsigned integer tiles (2 bytes/pixel): used for both lossless
    /// scientific optical bands (identified by [`SCIENTIFIC_U16_REV_BIT`] in
    /// [`TileStreamSpec::decode_rev`]) and discrete categorical/QA masks.
    R16Uint,
}

/// Bit 29 of [`TileStreamSpec::decode_rev`] reserved to identify lossless
/// scientific `R16Uint` optical streams (nodata-skipping numeric resampling,
/// full `u16` mipmap chain, linear `dn * scale + offset` GPU Pass A scaling,
/// and scalar CPU probing), keeping them strictly disjoint from discrete
/// categorical/QA `R16Uint` streams (`bit 29 == 0`) across `TileKey`,
/// `DiskTileKey`, `StreamKey`, and `SharedChunkCache`.
///
/// Preserved across all [`NodataOverride`] variants (`Source`, `Disabled` in
/// bit 30, and `Value` in bit 31).
pub const SCIENTIFIC_U16_REV_BIT: u32 = 0x2000_0000;

impl PixelFormat {
    /// Exact unpacked byte size of a single pixel in this format.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgba8UnormSrgb | Self::R32Float => 4,
            Self::R8Uint => 1,
            Self::R16Uint => 2,
        }
    }
}

/// Source-independent stream-partitioning descriptor (`band`, `format`,
/// `gutter`, `decode_rev`) shared across `TileKey`, `DiskTileKey`, and
/// `PyramidMeta` so tile cache/key comparisons stay in lockstep.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TileStreamSpec {
    pub band: BandKey,
    pub format: PixelFormat,
    /// Border gutter width in texels (`0` for standard tiles, `1` for DEM
    /// relief tiles) so guttered and unguttered tiles never alias in caches.
    pub gutter: u8,
    pub decode_rev: u32,
}

/// Explicit user-configured NoData / black-collar override applied at decode
/// time (never per-frame drag) and folded deterministically into
/// [`TileStreamSpec::decode_rev`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum NodataOverride {
    /// Respect the raster source's embedded NoData metadata.
    #[default]
    Source,
    /// Treat pixels matching this exact numeric value as NoData (on Display
    /// RGB/RGBA streams, pixels where every color channel equals this value,
    /// e.g., `0.0` for black collars).
    Value(f64),
    /// Ignore embedded NoData metadata and treat all finite pixels as data.
    Disabled,
}

impl serde::Serialize for NodataOverride {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        #[serde(tag = "mode", rename_all = "snake_case")]
        enum Tagged {
            Source,
            Value { value: f64 },
            Disabled,
        }
        let tagged = match self.sanitized() {
            Self::Source => Tagged::Source,
            Self::Value(value) => Tagged::Value { value },
            Self::Disabled => Tagged::Disabled,
        };
        tagged.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for NodataOverride {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct Raw {
            mode: Option<String>,
            value: Option<f64>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(match raw.mode.as_deref() {
            Some("value") => raw.value.and_then(Self::value).unwrap_or(Self::Source),
            Some("disabled") => Self::Disabled,
            _ => Self::Source,
        })
    }
}

/// Canonical hashable/orderable key corresponding to [`NodataOverride`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NodataOverrideKey {
    #[default]
    Source,
    Value(u64),
    Disabled,
}

impl NodataOverride {
    /// Construct [`Self::Value`] if `value` is finite (canonicalizing `-0.0`
    /// to `0.0`), returning `None` for non-finite inputs.
    pub fn value(value: f64) -> Option<Self> {
        if value.is_finite() {
            let v = if value == 0.0 { 0.0 } else { value };
            Some(Self::Value(v))
        } else {
            None
        }
    }

    /// Normalize non-finite values to [`Self::Source`] and `-0.0` to `0.0`.
    pub fn sanitized(self) -> Self {
        match self {
            Self::Source => Self::Source,
            Self::Disabled => Self::Disabled,
            Self::Value(v) => Self::value(v).unwrap_or(Self::Source),
        }
    }

    /// Return `true` when this override uses the source's embedded NoData.
    pub fn is_source_default(self) -> bool {
        matches!(self.sanitized(), Self::Source)
    }

    /// Resolve effective NoData against embedded `source_nodata`.
    pub fn resolve(self, source_nodata: Option<f64>) -> Option<f64> {
        match self.sanitized() {
            Self::Source => source_nodata,
            Self::Value(v) => Some(v),
            Self::Disabled => None,
        }
    }

    /// Resolve effective unsigned integer categorical NoData (`0..=u32::MAX`).
    pub fn resolve_u32(self, source_nodata: Option<u32>) -> Option<u32> {
        match self.sanitized() {
            Self::Source => source_nodata,
            Self::Disabled => None,
            Self::Value(v) => {
                if v >= 0.0 && v <= f64::from(u32::MAX) && v.fract() == 0.0 {
                    Some(v as u32)
                } else {
                    None
                }
            }
        }
    }

    /// Resolve effective 8-bit collar value for PNG/JPEG display decoders when
    /// `self` specifies an integer value in `0..=255`.
    pub fn resolve_u8_collar(self) -> Option<u8> {
        match self.sanitized() {
            Self::Value(v) if (0.0..=255.0).contains(&v) && v.fract() == 0.0 => Some(v as u8),
            _ => None,
        }
    }

    /// Return a canonical hashable key for cache partitioning.
    pub fn cache_key(self) -> NodataOverrideKey {
        match self.sanitized() {
            Self::Source => NodataOverrideKey::Source,
            Self::Disabled => NodataOverrideKey::Disabled,
            Self::Value(v) => NodataOverrideKey::Value(v.to_bits()),
        }
    }

    /// Derive a deterministic `decode_rev` from a base revision `base_rev`.
    ///
    /// - [`Self::Source`] preserves `base_rev` unchanged so existing tile
    ///   caches experience zero invalidation.
    /// - [`Self::Disabled`] maps to `0x4000_0000 | (base_rev & 0x3FFF_FFFF)`.
    /// - [`Self::Value`] maps to
    ///   `0x8000_0000 | (base_rev & SCIENTIFIC_U16_REV_BIT) | (hash & 0x1FFF_FFFF)`
    ///   using a deterministic FNV-1a hash of `(base_rev, canonical_f64_bits)`,
    ///   preserving [`SCIENTIFIC_U16_REV_BIT`] (bit 29) across all overrides.
    pub fn decode_rev(self, base_rev: u32) -> u32 {
        let sci_bit = base_rev & SCIENTIFIC_U16_REV_BIT;
        match self.sanitized() {
            Self::Source => base_rev,
            Self::Disabled => 0x4000_0000 | (base_rev & 0x3FFF_FFFF),
            Self::Value(v) => {
                let mut bytes = [0u8; 12];
                bytes[..4].copy_from_slice(&base_rev.to_le_bytes());
                bytes[4..].copy_from_slice(&v.to_bits().to_le_bytes());
                let h = fnv1a_64(&bytes);
                let folded = ((h ^ (h >> 32)) as u32) & 0x1FFF_FFFF;
                0x8000_0000 | sci_bit | folded
            }
        }
    }
}

impl TileStreamSpec {
    /// Canonical display stream (`BandKey::Display`, `Rgba8UnormSrgb`,
    /// `gutter = 0`, `decode_rev = 0`).
    pub const DISPLAY: Self = Self {
        band: BandKey::Display,
        format: PixelFormat::Rgba8UnormSrgb,
        gutter: 0,
        decode_rev: 0,
    };

    /// Construct a stream descriptor.
    pub const fn new(band: BandKey, format: PixelFormat, gutter: u8, decode_rev: u32) -> Self {
        Self {
            band,
            format,
            gutter,
            decode_rev,
        }
    }

    /// Return a copy of this spec with `gutter` replaced.
    pub const fn with_gutter(self, gutter: u8) -> Self {
        Self { gutter, ..self }
    }

    /// Return a copy of this spec with `decode_rev` replaced.
    pub const fn with_decode_rev(self, decode_rev: u32) -> Self {
        Self { decode_rev, ..self }
    }

    /// Return a copy of this spec whose `decode_rev` reflects `nodata`
    /// applied on top of this spec's base `decode_rev`.
    pub fn with_nodata_override(self, nodata: NodataOverride) -> Self {
        self.with_decode_rev(nodata.decode_rev(self.decode_rev))
    }

    /// Return `true` when this stream is a lossless scientific `R16Uint`
    /// optical stream (as opposed to a discrete categorical/QA `R16Uint` mask).
    pub const fn is_scientific_u16(self) -> bool {
        matches!(self.format, PixelFormat::R16Uint)
            && (self.decode_rev & SCIENTIFIC_U16_REV_BIT) != 0
    }

    /// Return `true` when this stream carries continuous scientific scalar
    /// samples (`R32Float` or lossless scientific `R16Uint`).
    pub const fn is_scientific(self) -> bool {
        matches!(self.format, PixelFormat::R32Float) || self.is_scientific_u16()
    }

    /// Return `true` when `self` and `other` address the same `(band, format,
    /// gutter, scientific_u16)` stream independent of `NodataOverride` revision
    /// bits.
    pub const fn same_stream(self, other: Self) -> bool {
        let same_band = match (self.band, other.band) {
            (BandKey::Display, BandKey::Display) => true,
            (BandKey::Index(a), BandKey::Index(b)) => a == b,
            (BandKey::Named(a), BandKey::Named(b)) => a == b,
            _ => false,
        };
        let same_format = matches!(
            (self.format, other.format),
            (PixelFormat::Rgba8UnormSrgb, PixelFormat::Rgba8UnormSrgb)
                | (PixelFormat::R32Float, PixelFormat::R32Float)
                | (PixelFormat::R8Uint, PixelFormat::R8Uint)
                | (PixelFormat::R16Uint, PixelFormat::R16Uint)
        );
        same_band
            && same_format
            && self.gutter == other.gutter
            && self.is_scientific_u16() == other.is_scientific_u16()
    }
}

/// Identifies one independent raster pyramid stream (`source`, `band`,
/// `format`, `gutter`, `scientific_u16`) independent of `NodataOverride`
/// revisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StreamKey {
    pub source: SourceId,
    pub band: BandKey,
    pub format: PixelFormat,
    pub gutter: u8,
    pub scientific_u16: bool,
}

impl StreamKey {
    /// Construct a [`StreamKey`] for `(source, band, format, gutter)` with
    /// default (`scientific_u16 = false`) semantics.
    pub const fn new(source: SourceId, band: BandKey, format: PixelFormat, gutter: u8) -> Self {
        Self {
            source,
            band,
            format,
            gutter,
            scientific_u16: false,
        }
    }

    /// Construct a [`StreamKey`] from `(source, spec)`, preserving whether an
    /// `R16Uint` stream carries scientific optical samples vs discrete classes.
    pub const fn from_spec(source: SourceId, spec: TileStreamSpec) -> Self {
        Self {
            source,
            band: spec.band,
            format: spec.format,
            gutter: spec.gutter,
            scientific_u16: spec.is_scientific_u16(),
        }
    }

    /// Construct the canonical display [`StreamKey`] (`BandKey::Display`,
    /// `PixelFormat::Rgba8UnormSrgb`, `gutter = 0`) for `source`.
    pub const fn display(source: SourceId) -> Self {
        Self::new(source, BandKey::Display, PixelFormat::Rgba8UnormSrgb, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::SourceFingerprint;

    #[test]
    fn source_fingerprint_hex_round_trips_and_rejects_malformed_inputs() {
        let mut digest = [0u8; 32];
        for (i, slot) in digest.iter_mut().enumerate() {
            *slot = (i as u8).wrapping_mul(7).wrapping_add(0x13);
        }
        let fp = SourceFingerprint::from_digest(digest);
        let hex = fp.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(SourceFingerprint::from_hex(&hex), Some(fp));
        assert_eq!(
            SourceFingerprint::from_hex(&hex.to_ascii_uppercase()),
            Some(fp)
        );
        assert_eq!(SourceFingerprint::from_hex(""), None);
        assert_eq!(SourceFingerprint::from_hex(&hex[..63]), None);
        assert_eq!(
            SourceFingerprint::from_hex(&format!("z{}", &hex[1..])),
            None
        );
    }

    #[test]
    fn scientific_u16_rev_bit_survives_all_nodata_overrides_and_partitions_streams() {
        use super::{
            BandKey, NodataOverride, PixelFormat, SCIENTIFIC_U16_REV_BIT, SourceId, StreamKey,
            TileStreamSpec,
        };

        let cat = TileStreamSpec::new(BandKey::Index(0), PixelFormat::R16Uint, 0, 2);
        let sci = TileStreamSpec::new(
            BandKey::Index(0),
            PixelFormat::R16Uint,
            0,
            2 | SCIENTIFIC_U16_REV_BIT,
        );
        assert!(!cat.is_scientific_u16());
        assert!(!cat.is_scientific());
        assert!(sci.is_scientific_u16());
        assert!(sci.is_scientific());
        assert!(!cat.same_stream(sci));

        let src = SourceId::new(42);
        assert_ne!(
            StreamKey::from_spec(src, cat),
            StreamKey::from_spec(src, sci)
        );

        for ov in [
            NodataOverride::Source,
            NodataOverride::Disabled,
            NodataOverride::Value(0.0),
            NodataOverride::Value(65535.0),
            NodataOverride::Value(-9999.0),
        ] {
            let cat_ov = cat.with_nodata_override(ov);
            let sci_ov = sci.with_nodata_override(ov);
            assert!(
                !cat_ov.is_scientific_u16(),
                "cat must stay non-sci for {ov:?}"
            );
            assert!(sci_ov.is_scientific_u16(), "sci must stay sci for {ov:?}");
            assert_ne!(cat_ov.decode_rev, sci_ov.decode_rev);
            assert!(cat.same_stream(cat_ov));
            assert!(sci.same_stream(sci_ov));
            assert!(!cat_ov.same_stream(sci_ov));
        }
    }
}
