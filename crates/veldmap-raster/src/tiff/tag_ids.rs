//! Centralized Classic TIFF, BigTIFF, GeoTIFF, YCbCr, and GDAL tag ID,
//! field type, header version, compression, predictor, photometric, planar,
//! sample-format, and extra-samples constants shared across IFD reading,
//! GeoKeys, Float32 export, and test-support fixtures.

pub(in crate::tiff) const TIFF_VERSION_CLASSIC: u16 = 42;
pub(in crate::tiff) const TIFF_VERSION_BIG: u16 = 43;

pub(in crate::tiff) const SUBFILE_TYPE_REDUCED_IMAGE: u32 = 1;
pub(in crate::tiff) const SUBFILE_TYPE_MASK: u32 = 4;

pub(in crate::tiff) const TIFF_TYPE_BYTE: u16 = 1;
pub(in crate::tiff) const TIFF_TYPE_ASCII: u16 = 2;
pub(in crate::tiff) const TIFF_TYPE_SHORT: u16 = 3;
pub(in crate::tiff) const TIFF_TYPE_LONG: u16 = 4;
pub(in crate::tiff) const TIFF_TYPE_RATIONAL: u16 = 5;
pub(in crate::tiff) const TIFF_TYPE_SBYTE: u16 = 6;
pub(in crate::tiff) const TIFF_TYPE_UNDEFINED: u16 = 7;
pub(in crate::tiff) const TIFF_TYPE_SSHORT: u16 = 8;
pub(in crate::tiff) const TIFF_TYPE_SLONG: u16 = 9;
pub(in crate::tiff) const TIFF_TYPE_SRATIONAL: u16 = 10;
pub(in crate::tiff) const TIFF_TYPE_FLOAT: u16 = 11;
pub(in crate::tiff) const TIFF_TYPE_DOUBLE: u16 = 12;
pub(in crate::tiff) const TIFF_TYPE_IFD: u16 = 13;
pub(in crate::tiff) const TIFF_TYPE_LONG8: u16 = 16;
pub(in crate::tiff) const TIFF_TYPE_SLONG8: u16 = 17;
pub(in crate::tiff) const TIFF_TYPE_IFD8: u16 = 18;

pub(in crate::tiff) const COMPRESSION_NONE: u16 = 1;
pub(in crate::tiff) const COMPRESSION_LZW: u16 = 5;
pub(in crate::tiff) const COMPRESSION_JPEG: u16 = 7;
pub(in crate::tiff) const COMPRESSION_DEFLATE: u16 = 8;
pub(in crate::tiff) const COMPRESSION_PACKBITS: u16 = 0x8005;
pub(in crate::tiff) const COMPRESSION_OLD_DEFLATE: u16 = 0x80B2;
pub(in crate::tiff) const COMPRESSION_ZSTD: u16 = 50_000;
pub(in crate::tiff) const COMPRESSION_WEBP: u16 = 50_001;

pub(in crate::tiff) const PREDICTOR_NONE: u16 = 1;
pub(in crate::tiff) const PREDICTOR_HORIZONTAL: u16 = 2;
pub(in crate::tiff) const PREDICTOR_FLOATING_POINT: u16 = 3;

pub(in crate::tiff) const PHOTOMETRIC_WHITE_IS_ZERO: u16 = 0;
pub(in crate::tiff) const PHOTOMETRIC_BLACK_IS_ZERO: u16 = 1;
pub(in crate::tiff) const PHOTOMETRIC_RGB: u16 = 2;
pub(in crate::tiff) const PHOTOMETRIC_PALETTE: u16 = 3;
pub(in crate::tiff) const PHOTOMETRIC_YCBCR: u16 = 6;

pub(in crate::tiff) const PLANAR_CHUNKY: u16 = 1;
pub(in crate::tiff) const PLANAR_PLANAR: u16 = 2;

pub(in crate::tiff) const SAMPLE_FORMAT_UINT: u16 = 1;
pub(in crate::tiff) const SAMPLE_FORMAT_INT: u16 = 2;
pub(in crate::tiff) const SAMPLE_FORMAT_IEEE_FP: u16 = 3;

pub(in crate::tiff) const EXTRA_SAMPLE_ASSOC_ALPHA: u16 = 1;
pub(in crate::tiff) const EXTRA_SAMPLE_UNASSOC_ALPHA: u16 = 2;

pub(in crate::tiff) const TAG_NEW_SUBFILE_TYPE: u16 = 254;
pub(in crate::tiff) const TAG_IMAGE_WIDTH: u16 = 256;
pub(in crate::tiff) const TAG_IMAGE_LENGTH: u16 = 257;
pub(in crate::tiff) const TAG_BITS_PER_SAMPLE: u16 = 258;
pub(in crate::tiff) const TAG_COMPRESSION: u16 = 259;
pub(in crate::tiff) const TAG_PHOTOMETRIC: u16 = 262;
pub(in crate::tiff) const TAG_IMAGE_DESCRIPTION: u16 = 270;
pub(in crate::tiff) const TAG_STRIP_OFFSETS: u16 = 273;
pub(in crate::tiff) const TAG_SAMPLES_PER_PIXEL: u16 = 277;
pub(in crate::tiff) const TAG_ROWS_PER_STRIP: u16 = 278;
pub(in crate::tiff) const TAG_STRIP_BYTE_COUNTS: u16 = 279;
pub(in crate::tiff) const TAG_PLANAR_CONFIG: u16 = 284;
pub(in crate::tiff) const TAG_SOFTWARE: u16 = 305;
pub(in crate::tiff) const TAG_DATETIME: u16 = 306;
pub(in crate::tiff) const TAG_PREDICTOR: u16 = 317;
pub(in crate::tiff) const TAG_COLOR_MAP: u16 = 320;
pub(in crate::tiff) const TAG_TILE_WIDTH: u16 = 322;
pub(in crate::tiff) const TAG_TILE_LENGTH: u16 = 323;
pub(in crate::tiff) const TAG_TILE_OFFSETS: u16 = 324;
pub(in crate::tiff) const TAG_TILE_BYTE_COUNTS: u16 = 325;
pub(in crate::tiff) const TAG_EXTRA_SAMPLES: u16 = 338;
pub(in crate::tiff) const TAG_SAMPLE_FORMAT: u16 = 339;
pub(in crate::tiff) const TAG_JPEG_TABLES: u16 = 347;
pub(in crate::tiff) const TAG_YCBCR_COEFFICIENTS: u16 = 529;
pub(in crate::tiff) const TAG_YCBCR_SUBSAMPLING: u16 = 530;
pub(in crate::tiff) const TAG_REFERENCE_BLACK_WHITE: u16 = 532;
pub(in crate::tiff) const TAG_MODEL_PIXEL_SCALE: u16 = 33550;
pub(in crate::tiff) const TAG_MODEL_TIEPOINT: u16 = 33922;
pub(in crate::tiff) const TAG_MODEL_TRANSFORMATION: u16 = 34264;
pub(in crate::tiff) const TAG_GEO_KEY_DIRECTORY: u16 = 34735;
pub(in crate::tiff) const TAG_GEO_DOUBLE_PARAMS: u16 = 34736;
pub(in crate::tiff) const TAG_GEO_ASCII_PARAMS: u16 = 34737;
pub(in crate::tiff) const TAG_GDAL_METADATA: u16 = 42112;
pub(in crate::tiff) const TAG_GDAL_NODATA: u16 = 42113;
