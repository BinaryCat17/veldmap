//! Typed TIFF IFD tag decoders over [`IfdDirectory`] and [`SinglePassIfdReader`].

use crate::RasterError;

use super::super::tag_ids::{
    TIFF_TYPE_ASCII, TIFF_TYPE_BYTE, TIFF_TYPE_DOUBLE, TIFF_TYPE_FLOAT, TIFF_TYPE_IFD,
    TIFF_TYPE_IFD8, TIFF_TYPE_LONG, TIFF_TYPE_LONG8, TIFF_TYPE_RATIONAL, TIFF_TYPE_SBYTE,
    TIFF_TYPE_SHORT, TIFF_TYPE_SLONG, TIFF_TYPE_SLONG8, TIFF_TYPE_SRATIONAL, TIFF_TYPE_SSHORT,
    TIFF_TYPE_UNDEFINED,
};
use super::wire::{IfdDirectory, SinglePassIfdReader, TiffByteOrder, field_type_size};

fn unsigned_elem_size(tag: u16, field_type: u16) -> Result<usize, RasterError> {
    if !matches!(
        field_type,
        TIFF_TYPE_BYTE
            | TIFF_TYPE_SHORT
            | TIFF_TYPE_LONG
            | TIFF_TYPE_IFD
            | TIFF_TYPE_LONG8
            | TIFF_TYPE_IFD8
    ) {
        return Err(RasterError::Decode(format!(
            "TIFF tag {tag} has unexpected non-unsigned field type {field_type}"
        )));
    }
    let size = field_type_size(field_type).ok_or_else(|| {
        RasterError::Decode(format!(
            "TIFF tag {tag} has unexpected non-unsigned field type {field_type}"
        ))
    })?;
    Ok(size as usize)
}

fn for_each_unsigned_value(
    order: TiffByteOrder,
    field_type: u16,
    bytes: &[u8],
    count: usize,
    mut visit: impl FnMut(u64) -> Result<(), RasterError>,
) -> Result<(), RasterError> {
    match field_type {
        TIFF_TYPE_BYTE => {
            for &b in bytes.iter().take(count) {
                visit(u64::from(b))?;
            }
        }
        TIFF_TYPE_SHORT => {
            for chunk in bytes.as_chunks::<2>().0.iter().take(count) {
                visit(u64::from(order.read_u16(chunk)))?;
            }
        }
        TIFF_TYPE_LONG | TIFF_TYPE_IFD => {
            for chunk in bytes.as_chunks::<4>().0.iter().take(count) {
                visit(u64::from(order.read_u32(chunk)))?;
            }
        }
        TIFF_TYPE_LONG8 | TIFF_TYPE_IFD8 => {
            for chunk in bytes.as_chunks::<8>().0.iter().take(count) {
                visit(order.read_u64(chunk))?;
            }
        }
        _ => unreachable!("field_type validated by unsigned_elem_size"),
    }
    Ok(())
}

impl IfdDirectory {
    fn with_unsigned_tag<R>(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
        f: impl FnOnce(u16, &[u8], usize) -> Result<R, RasterError>,
    ) -> Result<Option<R>, RasterError> {
        let Some(entry) = self.entry(tag) else {
            return Ok(None);
        };
        let field_type = entry.field_type();
        let elem_size = unsigned_elem_size(tag, field_type)?;
        let bytes = self.resolve_bytes(&entry, reader)?;
        let raw_count = usize::try_from(entry.count()).map_err(|_| {
            RasterError::DecoderLimitsExceeded(format!("TIFF tag {tag} count overflow"))
        })?;
        let count = raw_count.min(bytes.len() / elem_size);
        f(field_type, bytes, count).map(Some)
    }

    fn read_u64_scalar_strict(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Result<Option<u64>, RasterError> {
        let order = self.byte_order();
        self.with_unsigned_tag(reader, tag, |field_type, bytes, count| {
            if count != 1 {
                return Err(RasterError::Decode(format!(
                    "TIFF tag {tag} expected 1 unsigned value, got {count}"
                )));
            }
            let mut scalar = None;
            for_each_unsigned_value(order, field_type, bytes, 1, |v| {
                scalar = Some(v);
                Ok(())
            })?;
            scalar.ok_or_else(|| {
                RasterError::Decode(format!("TIFF tag {tag} expected 1 unsigned value, got 0"))
            })
        })
    }

    pub(super) fn read_u16_strict(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Result<Option<u16>, RasterError> {
        let Some(val) = self.read_u64_scalar_strict(reader, tag)? else {
            return Ok(None);
        };
        let v = u16::try_from(val).map_err(|_| {
            RasterError::Decode(format!("TIFF tag {tag} value {val} overflows u16"))
        })?;
        Ok(Some(v))
    }

    pub(super) fn read_u32_strict(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Result<Option<u32>, RasterError> {
        let Some(val) = self.read_u64_scalar_strict(reader, tag)? else {
            return Ok(None);
        };
        let v = u32::try_from(val).map_err(|_| {
            RasterError::Decode(format!("TIFF tag {tag} value {val} overflows u32"))
        })?;
        Ok(Some(v))
    }

    pub(in crate::tiff) fn read_u32_opt(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Option<u32> {
        self.read_u32_strict(reader, tag).ok().flatten()
    }

    pub(super) fn read_u16_vec_strict(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Result<Option<Vec<u16>>, RasterError> {
        let order = self.byte_order();
        self.with_unsigned_tag(reader, tag, |field_type, bytes, count| {
            let mut out = Vec::with_capacity(count);
            for_each_unsigned_value(order, field_type, bytes, count, |v| {
                out.push(u16::try_from(v).map_err(|_| {
                    RasterError::Decode(format!("TIFF tag {tag} value {v} overflows u16"))
                })?);
                Ok(())
            })?;
            Ok(out)
        })
    }

    pub(in crate::tiff) fn read_u16_vec_opt(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Vec<u16> {
        self.read_u16_vec_strict(reader, tag)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    pub(super) fn read_u64_vec_strict(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Result<Option<Vec<u64>>, RasterError> {
        let order = self.byte_order();
        self.with_unsigned_tag(reader, tag, |field_type, bytes, count| {
            let mut out = Vec::with_capacity(count);
            for_each_unsigned_value(order, field_type, bytes, count, |v| {
                out.push(v);
                Ok(())
            })?;
            Ok(out)
        })
    }

    pub(super) fn read_u8_vec_strict(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Result<Option<Vec<u8>>, RasterError> {
        let Some(entry) = self.entry(tag) else {
            return Ok(None);
        };
        let field_type = entry.field_type();
        if !matches!(field_type, TIFF_TYPE_BYTE | TIFF_TYPE_UNDEFINED) {
            return Err(RasterError::Decode(format!(
                "TIFF tag {tag} expected BYTE/UNDEFINED, got field type {field_type}"
            )));
        }
        let bytes = self.resolve_bytes(&entry, reader)?;
        Ok(Some(bytes.to_vec()))
    }

    pub(super) fn read_numeric_f64_vec_opt(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Option<Vec<f64>> {
        let entry = self.entry(tag)?;
        let field_type = entry.field_type();
        if matches!(field_type, TIFF_TYPE_ASCII | TIFF_TYPE_UNDEFINED) {
            return None;
        }
        let elem_size = field_type_size(field_type)? as usize;
        let bytes = self.resolve_bytes(&entry, reader).ok()?;
        let count = usize::try_from(entry.count())
            .ok()?
            .min(bytes.len() / elem_size);
        let order = self.byte_order();
        let mut out = Vec::with_capacity(count);
        match field_type {
            TIFF_TYPE_BYTE | TIFF_TYPE_SHORT | TIFF_TYPE_LONG | TIFF_TYPE_IFD | TIFF_TYPE_LONG8
            | TIFF_TYPE_IFD8 => {
                for_each_unsigned_value(order, field_type, bytes, count, |v| {
                    out.push(v as f64);
                    Ok(())
                })
                .ok()?;
            }
            TIFF_TYPE_SBYTE => out.extend(bytes.iter().take(count).map(|&b| f64::from(b as i8))),
            TIFF_TYPE_SSHORT => out.extend(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .take(count)
                    .map(|c| f64::from(order.read_i16(c))),
            ),
            TIFF_TYPE_SLONG => out.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take(count)
                    .map(|c| f64::from(order.read_i32(c))),
            ),
            TIFF_TYPE_SLONG8 => out.extend(
                bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .take(count)
                    .map(|c| order.read_i64(c) as f64),
            ),
            TIFF_TYPE_RATIONAL => {
                for c in bytes.as_chunks::<8>().0.iter().take(count) {
                    let n = order.read_u32(&c[0..4]);
                    let d = order.read_u32(&c[4..8]);
                    if d == 0 {
                        return None;
                    }
                    out.push(f64::from(n) / f64::from(d));
                }
            }
            TIFF_TYPE_SRATIONAL => {
                for c in bytes.as_chunks::<8>().0.iter().take(count) {
                    let n = order.read_i32(&c[0..4]);
                    let d = order.read_i32(&c[4..8]);
                    if d == 0 {
                        return None;
                    }
                    out.push(f64::from(n) / f64::from(d));
                }
            }
            TIFF_TYPE_FLOAT => out.extend(
                bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take(count)
                    .map(|c| f64::from(order.read_f32(c))),
            ),
            TIFF_TYPE_DOUBLE => out.extend(
                bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .take(count)
                    .map(|c| order.read_f64(c)),
            ),
            _ => return None,
        }
        Some(out)
    }

    pub(in crate::tiff) fn read_f64_vec_opt(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Vec<f64> {
        let Some(entry) = self.entry(tag) else {
            return Vec::new();
        };
        if !matches!(entry.field_type(), TIFF_TYPE_FLOAT | TIFF_TYPE_DOUBLE) {
            return Vec::new();
        }
        self.read_numeric_f64_vec_opt(reader, tag)
            .unwrap_or_default()
    }

    pub(in crate::tiff) fn read_ascii_bytes_opt(
        &self,
        reader: &SinglePassIfdReader,
        tag: u16,
    ) -> Vec<u8> {
        let Some(entry) = self.entry(tag) else {
            return Vec::new();
        };
        if !matches!(
            entry.field_type(),
            TIFF_TYPE_ASCII | TIFF_TYPE_BYTE | TIFF_TYPE_UNDEFINED
        ) {
            return Vec::new();
        }
        let Ok(bytes) = self.resolve_bytes(&entry, reader) else {
            return Vec::new();
        };
        // Truncate TIFF ASCII payloads at the first NUL byte.
        bytes.split(|&b| b == 0).next().unwrap_or(&[]).to_vec()
    }

    pub(in crate::tiff) fn read_ascii_opt(&self, reader: &SinglePassIfdReader, tag: u16) -> String {
        let raw = self.read_ascii_bytes_opt(reader, tag);
        if raw.is_empty() {
            return String::new();
        }
        String::from_utf8_lossy(&raw).into_owned()
    }
}
