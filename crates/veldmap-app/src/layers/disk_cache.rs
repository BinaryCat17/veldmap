//! Format-dispatched lossless overlay disk-cache helpers
//! (`TileBlobEncoding::Qoi` for `Rgba8UnormSrgb` display tiles; byte-shuffled
//! `TileBlobEncoding::Lz4Raw` for `R32Float` / `R8Uint` / `R16Uint` scientific
//! & categorical tiles) and backpressured [`TileWriteBatch`] commits for
//! `ServeMode::Pass`.

use veldmap_core::sync::CancelToken;
use veldmap_core::tile::{DecodedTile, PixelFormat, TileStreamSpec};
use veldmap_raster::{
    MAX_CACHED_TILE_DECODED_BYTES, decode_lz4_raw_tile, decode_qoi_rgba8,
    generate_stream_tile_mipmaps,
};
use veldmap_storage::{DiskTileKey, TileBlobEncoding, TileDiskCache};

use crate::tile_writer::{
    TILE_WRITE_BATCH_MAX_BYTES, TILE_WRITE_BATCH_MAX_TILES, encode_tile_blob,
};

fn encoding_for_format(format: PixelFormat) -> TileBlobEncoding {
    match format {
        PixelFormat::Rgba8UnormSrgb => TileBlobEncoding::Qoi,
        PixelFormat::R32Float | PixelFormat::R8Uint | PixelFormat::R16Uint => {
            TileBlobEncoding::Lz4Raw
        }
    }
}

/// Look up and decode a cached overlay tile's base mip0 (`Qoi` or `Lz4Raw`)
/// from `disk` without regenerating CPU mip chains, recording its debounced LRU
/// touch only after validation succeeds and purging corrupt entries.
///
/// Used directly by off-UI-thread hover probing (`HoverSampler`) so warm disk
/// tiles answer single-pixel / `3×3` / QA neighborhood queries in `< 0.5 ms`
/// without rebuilding GPU mipmaps.
pub(super) fn load_cached_tile_mip0(
    disk: &TileDiskCache,
    disk_key: &DiskTileKey,
) -> Option<DecodedTile> {
    let expected_encoding = encoding_for_format(disk_key.format);
    let (entry, _, payload) = disk
        .get_encoded_entry(disk_key, Some(expected_encoding))
        .ok()??;

    let decoded = match disk_key.format {
        PixelFormat::Rgba8UnormSrgb => decode_qoi_rgba8(&payload, MAX_CACHED_TILE_DECODED_BYTES)
            .and_then(|(w, h, rgba)| {
                DecodedTile::try_new(w, h, PixelFormat::Rgba8UnormSrgb, rgba)
                    .map_err(|e| veldmap_raster::RasterError::Decode(e.to_string()))
            }),
        PixelFormat::R32Float | PixelFormat::R8Uint | PixelFormat::R16Uint => {
            decode_lz4_raw_tile(&payload, disk_key.format, MAX_CACHED_TILE_DECODED_BYTES)
        }
    };

    match decoded {
        Ok(tile) => {
            disk.touch_entry(entry);
            Some(tile)
        }
        Err(err) => {
            tracing::warn!(
                source_key = %disk_key.source_key,
                format = ?disk_key.format,
                level = disk_key.level,
                x = disk_key.x,
                y = disk_key.y,
                error = %err,
                "Purging corrupt cached overlay tile entry"
            );
            let _ = disk.delete_entry(entry);
            None
        }
    }
}

/// Look up and decode a cached overlay tile (`Qoi` or `Lz4Raw`) from `disk`,
/// recording its debounced LRU touch ONLY after validation succeeds and
/// regenerating CPU mip chains (`Rgba8UnormSrgb` / `R32Float` / scientific
/// `R16Uint`).
pub(super) fn load_cached_tile(
    disk: &TileDiskCache,
    disk_key: &DiskTileKey,
    scientific_u16_nodata: Option<u16>,
) -> Option<DecodedTile> {
    let mut tile = load_cached_tile_mip0(disk, disk_key)?;
    let spec = TileStreamSpec::new(
        disk_key.band,
        disk_key.format,
        disk_key.gutter,
        disk_key.decode_rev,
    );
    generate_stream_tile_mipmaps(&mut tile, spec, scientific_u16_nodata);
    Some(tile)
}

/// Bounded write buffer amortizing SQLite WAL commits across sequential-pass
/// tile emissions (`Qoi` or `Lz4Raw`).
pub(super) struct TileWriteBatch {
    entries: Vec<(DiskTileKey, TileBlobEncoding, Vec<u8>)>,
    bytes: usize,
}

impl TileWriteBatch {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::with_capacity(TILE_WRITE_BATCH_MAX_TILES),
            bytes: 0,
        }
    }

    pub(super) fn push_and_maybe_flush(
        &mut self,
        disk: &TileDiskCache,
        disk_key: DiskTileKey,
        tile: &DecodedTile,
        cancel: &CancelToken,
    ) {
        if disk.max_bytes() == 0 || cancel.is_cancelled() {
            return;
        }
        let Some((encoding, encoded)) = encode_tile_blob(tile) else {
            return;
        };
        self.bytes = self.bytes.saturating_add(encoded.len());
        self.entries.push((disk_key, encoding, encoded));
        if self.entries.len() >= TILE_WRITE_BATCH_MAX_TILES
            || self.bytes >= TILE_WRITE_BATCH_MAX_BYTES
        {
            self.flush(disk, cancel);
        }
    }

    pub(super) fn flush(&mut self, disk: &TileDiskCache, cancel: &CancelToken) {
        if self.entries.is_empty() {
            return;
        }
        if !cancel.is_cancelled() && disk.max_bytes() > 0 {
            let refs: Vec<(&DiskTileKey, TileBlobEncoding, &[u8])> = self
                .entries
                .iter()
                .map(|(k, enc, bytes)| (k, *enc, bytes.as_slice()))
                .collect();
            let _ = disk.put_encoded_batch_if_uncancelled(&refs, cancel);
        }
        self.clear();
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use veldmap_core::sync::CancelToken;
    use veldmap_core::tile::{
        BandKey, DecodedTile, PixelFormat, SCIENTIFIC_U16_REV_BIT, SourceId, TileKey, TileScheme,
        max_mip_levels,
    };
    use veldmap_raster::{scientific_r16u_stream_spec_for_band, stream_spec_for_band};
    use veldmap_storage::{DiskTileKey, TileDiskCache};

    use super::{TileWriteBatch, load_cached_tile};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "veldmap_disk_cache_{label}_{}_{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn u16_bytes(vals: &[u16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(vals.len() * 2);
        for &v in vals {
            out.extend_from_slice(&v.to_ne_bytes());
        }
        out
    }

    #[test]
    fn scientific_and_categorical_r16u_disk_cache_entries_stay_disjoint_and_rebuild_mips() {
        let dir = TempDirGuard::new("r16u_disjoint");
        let db_path = dir.0.join("tiles.sqlite3");
        let disk = TileDiskCache::open(&db_path, 64 * 1024 * 1024).expect("open disk cache");
        let cancel = CancelToken::new();

        let sci_spec = scientific_r16u_stream_spec_for_band(BandKey::Index(0));
        let cat_spec = stream_spec_for_band(BandKey::Index(0), PixelFormat::R16Uint);
        assert!(sci_spec.is_scientific_u16());
        assert_ne!(sci_spec.decode_rev & SCIENTIFIC_U16_REV_BIT, 0);
        assert!(!cat_spec.is_scientific_u16());

        // 4x4 scientific optical tile: top-left 2x2 has one nodata=0 pixel and
        // three valid pixels (1000, 2000, 3000) -> mip1(0,0) = round(6000/3) = 2000.
        // Top-right 2x2 is all nodata=0 -> mip1(1,0) = 0.
        let sci_pixels: [u16; 16] = [
            0, 1000, 0, 0, // row 0
            2000, 3000, 0, 0, // row 1
            4000, 4000, 5000, 5000, // row 2
            4000, 4000, 5000, 5000, // row 3
        ];
        let cat_pixels: [u16; 16] = [7; 16];

        let sci_tile =
            DecodedTile::try_new(4, 4, PixelFormat::R16Uint, u16_bytes(&sci_pixels)).expect("sci");
        let cat_tile =
            DecodedTile::try_new(4, 4, PixelFormat::R16Uint, u16_bytes(&cat_pixels)).expect("cat");

        let scheme = TileScheme::RasterPyramid { max_level: 0 };
        let sci_tk = TileKey::from_stream(SourceId::new(1), sci_spec, scheme, 0, 0, 0);
        let cat_tk = TileKey::from_stream(SourceId::new(1), cat_spec, scheme, 0, 0, 0);
        let sci_key = DiskTileKey::from_tile_key("test_fp_r16u", &sci_tk);
        let cat_key = DiskTileKey::from_tile_key("test_fp_r16u", &cat_tk);
        assert_ne!(sci_key, cat_key);

        let mut batch = TileWriteBatch::new();
        batch.push_and_maybe_flush(&disk, sci_key.clone(), &sci_tile, &cancel);
        batch.push_and_maybe_flush(&disk, cat_key.clone(), &cat_tile, &cancel);
        batch.flush(&disk, &cancel);

        // Scientific R16Uint hit must rebuild full nodata-skipping u16 mip chain.
        let loaded_sci =
            load_cached_tile(&disk, &sci_key, Some(0)).expect("scientific R16Uint cache hit");
        assert_eq!(loaded_sci.data(), sci_tile.data());
        assert_eq!(loaded_sci.mip_level_count(), max_mip_levels(4, 4));
        assert_eq!(loaded_sci.mip_dims(1), (2, 2));
        let mip1 = loaded_sci.mip_data(1).expect("mip1");
        let mip1_vals: Vec<u16> = mip1
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_ne_bytes)
            .collect();
        assert_eq!(mip1_vals, vec![2000, 0, 4000, 5000]);

        // Categorical R16Uint hit stays disjoint and retains mip0 only (nearest-neighbor).
        let loaded_cat =
            load_cached_tile(&disk, &cat_key, None).expect("categorical R16Uint cache hit");
        assert_eq!(loaded_cat.data(), cat_tile.data());
        assert_eq!(loaded_cat.mip_level_count(), 1);
    }
}
