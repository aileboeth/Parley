//! User image attachment validation, BMP->PNG transcoding, safe room storage,
//! desktop composer staging helpers, canonical containment, and orphan GC.

use std::collections::HashSet;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::{
    AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat as CrateImageFormat, ImageReader,
    Limits,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::claude_sync::atomic_write_file;
use crate::config::{normalize_path, strip_verbatim_prefix};
use crate::error::{ParleyError, Result};
use crate::rooms::models::RoomImageAttachment;

/// Maximum raw or encoded image size per attachment (20 MiB).
pub const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum number of images attached to a single user message.
pub const MAX_IMAGES_PER_MESSAGE: usize = 6;
/// Maximum number of active-turn images forwarded across combined unseen messages.
pub const MAX_ACTIVE_TURN_IMAGES: usize = 12;
/// Maximum accepted pixel width or height (guards against decompression bombs).
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;
/// Maximum total pixel count (`width * height`) allowed across ALL supported image formats (64 MP).
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;
/// Maximum pixel count allowed when decoding BMP -> PNG in memory (alias for `MAX_IMAGE_PIXELS`).
pub const MAX_BMP_DECODE_PIXELS: u64 = MAX_IMAGE_PIXELS;
/// Maximum number of frames accepted for animated GIF / WebP attachments.
pub const MAX_ANIMATION_FRAMES: usize = 300;
/// Maximum total RGBA decoded bytes across all frames of an animated GIF / WebP (256 MiB).
pub const MAX_ANIMATION_DECODED_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum memory budget handed to the `image` crate decoder (256 MiB).
const MAX_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;
/// Subdirectory inside `<PARLEY_HOME>/data/rooms/<room_id>/` holding user images.
pub const ATTACHMENTS_SUBDIR: &str = "attachments";

/// Supported image formats recognized strictly via magic bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedImageFormat {
    Png,
    Jpeg,
    Gif,
    Webp,
    Bmp,
}

impl DetectedImageFormat {
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
            Self::Bmp => "image/bmp",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Bmp => "bmp",
        }
    }

    const fn crate_format(self) -> CrateImageFormat {
        match self {
            Self::Png => CrateImageFormat::Png,
            Self::Jpeg => CrateImageFormat::Jpeg,
            Self::Gif => CrateImageFormat::Gif,
            Self::Webp => CrateImageFormat::WebP,
            Self::Bmp => CrateImageFormat::Bmp,
        }
    }
}

/// Validated image prepared for composer preview/send (either referencing the original
/// local file or staged as a temporary PNG/image file under `<PARLEY_HOME>/data/staging/`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedImage {
    pub id: String,
    pub path: PathBuf,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub is_staged_temp: bool,
}

/// Returns true if `path` ends with a supported raster image file extension (case-insensitive).
/// Used as a fast UI filter for drag-and-drop and clipboard file lists; actual ingestion ALWAYS
/// re-verifies magic bytes.
pub fn is_supported_image_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
    )
}

/// Detect supported raster image format strictly from magic bytes (never trusts extension).
/// Rejects SVG, HTML, text, and unsupported binary formats.
pub fn detect_image_format(bytes: &[u8]) -> Option<DetectedImageFormat> {
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        return Some(DetectedImageFormat::Png);
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(DetectedImageFormat::Jpeg);
    }
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        return Some(DetectedImageFormat::Gif);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(DetectedImageFormat::Webp);
    }
    if bytes.len() >= 26 && &bytes[0..2] == b"BM" {
        return Some(DetectedImageFormat::Bmp);
    }
    None
}

/// Defensive fix for GPUI 0.3's Windows `convert_dib_to_bmp` bug where a V4 (`header_size == 108`)
/// or V5 (`header_size == 124`) DIB header with `BI_BITFIELDS` (`compression == 3`) has an extra
/// `+12` added to `bfOffBits` even though V4/V5 headers already embed the RGBA bitfields inside
/// the header itself.
///
/// Returns `true` when `bfOffBits` was corrected in place.
pub fn sanitize_dib_v4v5_bmp_header(bytes: &mut [u8]) -> bool {
    if bytes.len() < 54 || &bytes[0..2] != b"BM" {
        return false;
    }
    let bf_off_bits = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
    let header_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    let width = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
    let height = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
    let bit_count = u16::from_le_bytes([bytes[28], bytes[29]]);
    let compression = u32::from_le_bytes([bytes[30], bytes[31], bytes[32], bytes[33]]);

    if width <= 0 || height == 0 {
        return false;
    }

    if header_size > 40 && bit_count > 8 && compression == 3 {
        let expected_correct = 14u32.saturating_add(header_size);
        let buggy_offset = expected_correct.saturating_add(12);
        if bf_off_bits == buggy_offset && (expected_correct as usize) <= bytes.len() {
            // Only patch when the buffer cannot hold full pixel data starting at `bf_off_bits`
            // (so valid on-disk V4/V5 BI_BITFIELDS BMPs carrying 12 extra bitmask bytes remain untouched).
            let Some(row_bits) = (width as u64).checked_mul(bit_count as u64) else {
                return false;
            };
            let Some(row_bytes) = row_bits.checked_add(31).map(|v| (v / 32) * 4) else {
                return false;
            };
            let Some(expected_pixel_bytes) =
                row_bytes.checked_mul(height.unsigned_abs() as u64)
            else {
                return false;
            };
            let Some(needed_at_buggy_offset) =
                (buggy_offset as u64).checked_add(expected_pixel_bytes)
            else {
                return false;
            };
            if (bytes.len() as u64) < needed_at_buggy_offset {
                bytes[10..14].copy_from_slice(&expected_correct.to_le_bytes());
                return true;
            }
        }
    }
    false
}

/// Sanitize a display image filename: strip directory components, control chars, and Windows-illegal
/// filename characters, cap at 80 UTF-8 characters while preserving extension, and fall back to
/// `"image.<fallback_ext>"`.
pub fn sanitize_image_filename(raw: &str, fallback_ext: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        return format!("image.{fallback_ext}");
    }
    if trimmed.chars().count() <= 80 {
        return trimmed.to_string();
    }
    // Preserve extension if short and reasonable.
    if let Some((stem, ext)) = trimmed.rsplit_once('.') {
        if !ext.is_empty() && ext.chars().count() <= 8 && !stem.is_empty() {
            let keep = 80usize.saturating_sub(ext.chars().count() + 1);
            let short_stem: String = stem.chars().take(keep.max(1)).collect();
            return format!("{short_stem}.{ext}");
        }
    }
    trimmed.chars().take(80).collect()
}

/// Rewrite a `.bmp` filename suffix to `.png` when BMP input is transcoded to PNG.
fn filename_for_stored_format(raw_hint: &str, was_bmp: bool, stored_ext: &str) -> String {
    let clean = sanitize_image_filename(raw_hint, stored_ext);
    if was_bmp {
        if let Some((stem, ext)) = clean.rsplit_once('.') {
            if ext.eq_ignore_ascii_case("bmp") && !stem.is_empty() {
                return format!("{stem}.{stored_ext}");
            }
        }
        if !clean.to_ascii_lowercase().ends_with(&format!(".{stored_ext}")) {
            return format!("{clean}.{stored_ext}");
        }
    }
    clean
}

/// Format concise `[Attached images: a.png, b.jpg]` summary marker for arbiter snapshots,
/// historical context tiers, and CLI display. Returns `None` when `images` is empty.
pub fn format_image_markers(images: &[RoomImageAttachment]) -> Option<String> {
    if images.is_empty() {
        return None;
    }
    let names: Vec<&str> = images
        .iter()
        .map(|img| {
            let n = img.filename.trim();
            if n.is_empty() {
                img.rel_path.as_str()
            } else {
                n
            }
        })
        .collect();
    Some(format!("[Attached images: {}]", names.join(", ")))
}

fn is_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn is_link_meta(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn decoder_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

#[derive(Debug)]
struct PreparedImage {
    bytes: Vec<u8>,
    ext: &'static str,
    mime_type: &'static str,
    width: Option<u32>,
    height: Option<u32>,
    was_bmp: bool,
}

fn validate_dimensions(w: u32, h: u32, label: &str, kind: &str) -> Result<()> {
    if w == 0 || h == 0 || w > MAX_IMAGE_DIMENSION || h > MAX_IMAGE_DIMENSION {
        return Err(ParleyError::InvalidInput(format!(
            "{kind} `{label}` dimensions ({w}x{h}) exceed allowed limit ({MAX_IMAGE_DIMENSION}px)"
        )));
    }
    if (w as u64).saturating_mul(h as u64) > MAX_IMAGE_PIXELS {
        return Err(ParleyError::InvalidInput(format!(
            "{kind} `{label}` pixel count ({w}x{h}) exceeds safety limit ({MAX_IMAGE_PIXELS} pixels)"
        )));
    }
    Ok(())
}

fn verify_animation_frames<'a, D: AnimationDecoder<'a>>(
    decoder: D,
    canvas_w: u32,
    canvas_h: u32,
    label: &str,
    kind: &str,
) -> Result<()> {
    let frame_rgba_bytes = (canvas_w as u64)
        .saturating_mul(canvas_h as u64)
        .saturating_mul(4);
    let mut frame_count = 0usize;
    let mut total_decoded_bytes = 0u64;

    for frame_res in decoder.into_frames() {
        frame_count += 1;
        if frame_count > MAX_ANIMATION_FRAMES {
            return Err(ParleyError::InvalidInput(format!(
                "{kind} `{label}` exceeds maximum frame count ({MAX_ANIMATION_FRAMES} frames)"
            )));
        }
        total_decoded_bytes = total_decoded_bytes.saturating_add(frame_rgba_bytes);
        if total_decoded_bytes > MAX_ANIMATION_DECODED_BYTES {
            return Err(ParleyError::InvalidInput(format!(
                "{kind} `{label}` decoded animation exceeds memory safety limit ({} MiB)",
                MAX_ANIMATION_DECODED_BYTES / (1024 * 1024)
            )));
        }
        let frame = frame_res.map_err(|e| {
            ParleyError::InvalidInput(format!("Corrupted {kind} `{label}` frame #{frame_count}: {e}"))
        })?;
        let (fw, fh) = frame.buffer().dimensions();
        if fw == 0 || fh == 0 || fw > MAX_IMAGE_DIMENSION || fh > MAX_IMAGE_DIMENSION {
            return Err(ParleyError::InvalidInput(format!(
                "{kind} `{label}` frame #{frame_count} dimensions ({fw}x{fh}) exceed allowed limit"
            )));
        }
    }

    if frame_count == 0 {
        return Err(ParleyError::InvalidInput(format!(
            "{kind} `{label}` contains no decodable frames"
        )));
    }
    Ok(())
}

fn validate_and_prepare_image_bytes(raw_bytes: &[u8], label: &str) -> Result<PreparedImage> {
    if raw_bytes.is_empty() {
        return Err(ParleyError::InvalidInput(format!(
            "Image `{label}` is empty"
        )));
    }
    if raw_bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(ParleyError::InvalidInput(format!(
            "Image `{label}` exceeds the {} MiB size limit",
            MAX_IMAGE_BYTES / (1024 * 1024)
        )));
    }

    let Some(fmt) = detect_image_format(raw_bytes) else {
        return Err(ParleyError::InvalidInput(format!(
            "Unsupported image format for `{label}` (supported: PNG, JPEG, GIF, WebP, BMP)"
        )));
    };

    if fmt == DetectedImageFormat::Bmp {
        let mut dim_reader =
            ImageReader::with_format(Cursor::new(raw_bytes), CrateImageFormat::Bmp);
        dim_reader.limits(decoder_limits());
        let (w, h) = dim_reader.into_dimensions().map_err(|e| {
            ParleyError::InvalidInput(format!("Invalid BMP image `{label}`: {e}"))
        })?;
        validate_dimensions(w, h, label, "BMP image")?;

        let mut dec_reader =
            ImageReader::with_format(Cursor::new(raw_bytes), CrateImageFormat::Bmp);
        dec_reader.limits(decoder_limits());
        let dynamic = dec_reader.decode().map_err(|e| {
            ParleyError::InvalidInput(format!("Failed to decode BMP image `{label}`: {e}"))
        })?;

        let mut png_bytes = Vec::new();
        dynamic
            .write_to(&mut Cursor::new(&mut png_bytes), CrateImageFormat::Png)
            .map_err(|e| {
                ParleyError::InvalidInput(format!("Failed to encode BMP `{label}` as PNG: {e}"))
            })?;
        if png_bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(ParleyError::InvalidInput(format!(
                "Converted PNG for `{label}` exceeds the {} MiB size limit",
                MAX_IMAGE_BYTES / (1024 * 1024)
            )));
        }
        return Ok(PreparedImage {
            bytes: png_bytes,
            ext: "png",
            mime_type: "image/png",
            width: Some(w),
            height: Some(h),
            was_bmp: true,
        });
    }

    let (w, h) = match fmt {
        DetectedImageFormat::Gif => {
            let mut decoder = GifDecoder::new(Cursor::new(raw_bytes)).map_err(|e| {
                ParleyError::InvalidInput(format!("Corrupted or invalid GIF `{label}`: {e}"))
            })?;
            let (w, h) = decoder.dimensions();
            validate_dimensions(w, h, label, "GIF image")?;
            decoder.set_limits(decoder_limits()).map_err(|e| {
                ParleyError::InvalidInput(format!("GIF image `{label}` exceeds safety limits: {e}"))
            })?;
            verify_animation_frames(decoder, w, h, label, "GIF image")?;
            (w, h)
        }
        DetectedImageFormat::Webp => {
            let decoder = WebPDecoder::new(Cursor::new(raw_bytes)).map_err(|e| {
                ParleyError::InvalidInput(format!("Corrupted or invalid WebP `{label}`: {e}"))
            })?;
            let (w, h) = decoder.dimensions();
            validate_dimensions(w, h, label, "WebP image")?;
            if decoder.total_bytes() > MAX_DECODE_ALLOC_BYTES {
                return Err(ParleyError::InvalidInput(format!(
                    "WebP image `{label}` exceeds memory safety limit"
                )));
            }
            if decoder.has_animation() {
                verify_animation_frames(decoder, w, h, label, "WebP animation")?;
            } else {
                DynamicImage::from_decoder(decoder).map_err(|e| {
                    ParleyError::InvalidInput(format!("Corrupted or invalid WebP `{label}`: {e}"))
                })?;
            }
            (w, h)
        }
        DetectedImageFormat::Png | DetectedImageFormat::Jpeg => {
            let mut dim_reader =
                ImageReader::with_format(Cursor::new(raw_bytes), fmt.crate_format());
            dim_reader.limits(decoder_limits());
            let (w, h) = dim_reader.into_dimensions().map_err(|e| {
                ParleyError::InvalidInput(format!("Corrupted or invalid image `{label}`: {e}"))
            })?;
            validate_dimensions(w, h, label, "Image")?;

            let mut dec_reader =
                ImageReader::with_format(Cursor::new(raw_bytes), fmt.crate_format());
            dec_reader.limits(decoder_limits());
            dec_reader.decode().map_err(|e| {
                ParleyError::InvalidInput(format!("Corrupted or invalid image `{label}`: {e}"))
            })?;
            (w, h)
        }
        DetectedImageFormat::Bmp => unreachable!(),
    };

    Ok(PreparedImage {
        bytes: raw_bytes.to_vec(),
        ext: fmt.extension(),
        mime_type: fmt.mime_type(),
        width: Some(w),
        height: Some(h),
        was_bmp: false,
    })
}

fn read_regular_file_bounded(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::metadata(path).map_err(|e| {
        ParleyError::InvalidInput(format!("Cannot read image `{}`: {e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(ParleyError::InvalidInput(format!(
            "Image path `{}` is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(ParleyError::InvalidInput(format!(
            "Image `{}` exceeds the {} MiB size limit",
            path.display(),
            MAX_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    let file = fs::File::open(path).map_err(|e| {
        ParleyError::InvalidInput(format!("Cannot open image `{}`: {e}", path.display()))
    })?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
    file.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(ParleyError::InvalidInput(format!(
            "Image `{}` exceeds the {} MiB size limit",
            path.display(),
            MAX_IMAGE_BYTES / (1024 * 1024)
        )));
    }
    Ok(bytes)
}

fn ensure_safe_storage_dir(dir: &Path) -> Result<PathBuf> {
    if dir.exists() {
        if is_symlink_or_reparse(dir) {
            return Err(ParleyError::InvalidInput(format!(
                "Refusing to write images into symlink/reparse directory `{}`",
                dir.display()
            )));
        }
        if !dir.is_dir() {
            return Err(ParleyError::InvalidInput(format!(
                "Image storage path `{}` is not a directory",
                dir.display()
            )));
        }
    } else {
        fs::create_dir_all(dir)?;
        if is_symlink_or_reparse(dir) {
            return Err(ParleyError::InvalidInput(format!(
                "Refusing to write images into symlink/reparse directory `{}`",
                dir.display()
            )));
        }
    }
    Ok(normalize_path(dir))
}

/// Validate clipboard image bytes (transcoding BMP -> PNG with V4/V5 offset fix) and stage them
/// atomically into `<staging_dir>/<uuid>.<ext>` for composer thumbnail preview and subsequent send.
pub fn stage_clipboard_image_bytes(
    staging_dir: &Path,
    raw_bytes: &[u8],
    filename_hint: Option<&str>,
) -> Result<StagedImage> {
    let hint = filename_hint.unwrap_or("pasted-image.png");
    let mut clipboard_bmp_buf;
    let effective_bytes = if detect_image_format(raw_bytes) == Some(DetectedImageFormat::Bmp) {
        clipboard_bmp_buf = raw_bytes.to_vec();
        sanitize_dib_v4v5_bmp_header(&mut clipboard_bmp_buf);
        clipboard_bmp_buf.as_slice()
    } else {
        raw_bytes
    };
    let prepared = validate_and_prepare_image_bytes(effective_bytes, hint)?;
    let safe_dir = ensure_safe_storage_dir(staging_dir)?;

    let id = Uuid::new_v4().simple().to_string();
    let stored_name = format!("{id}.{}", prepared.ext);
    let dst = safe_dir.join(&stored_name);
    atomic_write_file(&dst, &prepared.bytes)?;

    let filename = filename_for_stored_format(hint, prepared.was_bmp, prepared.ext);
    Ok(StagedImage {
        id,
        path: normalize_path(&dst),
        filename,
        mime_type: prepared.mime_type.to_string(),
        size_bytes: prepared.bytes.len() as u64,
        width: prepared.width,
        height: prepared.height,
        is_staged_temp: true,
    })
}

/// Validate a local picked or dropped image file for composer preview and subsequent send.
/// PNG/JPEG/GIF/WebP files are referenced in place (`is_staged_temp = false`); BMP files are
/// transcoded to PNG inside `staging_dir` (`is_staged_temp = true`).
pub fn stage_local_image_file(staging_dir: &Path, source_path: &Path) -> Result<StagedImage> {
    let raw_bytes = read_regular_file_bounded(source_path)?;
    let raw_name = source_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let prepared = validate_and_prepare_image_bytes(&raw_bytes, raw_name)?;

    let id = Uuid::new_v4().simple().to_string();
    let filename = filename_for_stored_format(raw_name, prepared.was_bmp, prepared.ext);

    if prepared.was_bmp {
        let safe_dir = ensure_safe_storage_dir(staging_dir)?;
        let stored_name = format!("{id}.{}", prepared.ext);
        let dst = safe_dir.join(&stored_name);
        atomic_write_file(&dst, &prepared.bytes)?;
        Ok(StagedImage {
            id,
            path: normalize_path(&dst),
            filename,
            mime_type: prepared.mime_type.to_string(),
            size_bytes: prepared.bytes.len() as u64,
            width: prepared.width,
            height: prepared.height,
            is_staged_temp: true,
        })
    } else {
        Ok(StagedImage {
            id,
            path: normalize_path(source_path),
            filename,
            mime_type: prepared.mime_type.to_string(),
            size_bytes: prepared.bytes.len() as u64,
            width: prepared.width,
            height: prepared.height,
            is_staged_temp: false,
        })
    }
}

/// Validate and copy `source_paths` into `<room_data_dir>/attachments/<uuid>.<ext>`.
/// Enforces `MAX_IMAGES_PER_MESSAGE`, `MAX_IMAGE_BYTES`, magic-byte verification, BMP->PNG
/// transcoding, and all-or-nothing rollback on any error.
pub fn ingest_room_images(
    room_data_dir: &Path,
    source_paths: &[String],
) -> Result<Vec<RoomImageAttachment>> {
    if source_paths.is_empty() {
        return Ok(Vec::new());
    }
    if source_paths.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(ParleyError::InvalidInput(format!(
            "Too many images ({}); maximum is {MAX_IMAGES_PER_MESSAGE} per message",
            source_paths.len()
        )));
    }
    if room_data_dir.exists() && is_symlink_or_reparse(room_data_dir) {
        return Err(ParleyError::InvalidInput(format!(
            "Refusing to write room images into symlink/reparse directory `{}`",
            room_data_dir.display()
        )));
    }

    let attachments_dir = ensure_safe_storage_dir(&room_data_dir.join(ATTACHMENTS_SUBDIR))?;
    let mut created_files: Vec<PathBuf> = Vec::with_capacity(source_paths.len());
    let mut records: Vec<RoomImageAttachment> = Vec::with_capacity(source_paths.len());

    let res: Result<()> = (|| {
        for raw_path in source_paths {
            let trimmed = raw_path.trim();
            if trimmed.is_empty() {
                return Err(ParleyError::InvalidInput(
                    "Image path cannot be empty".to_string(),
                ));
            }
            let src = Path::new(trimmed);
            let raw_bytes = read_regular_file_bounded(src)?;
            let raw_name = src
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("image");
            let prepared = validate_and_prepare_image_bytes(&raw_bytes, raw_name)?;

            let id = Uuid::new_v4().simple().to_string();
            let stored_name = format!("{id}.{}", prepared.ext);
            let dst = attachments_dir.join(&stored_name);
            atomic_write_file(&dst, &prepared.bytes)?;
            created_files.push(dst);

            let filename = filename_for_stored_format(raw_name, prepared.was_bmp, prepared.ext);
            records.push(RoomImageAttachment {
                id,
                filename,
                rel_path: format!("{ATTACHMENTS_SUBDIR}/{stored_name}"),
                mime_type: prepared.mime_type.to_string(),
                size_bytes: prepared.bytes.len() as u64,
                width: prepared.width,
                height: prepared.height,
            });
        }
        Ok(())
    })();

    if let Err(err) = res {
        for f in created_files {
            let _ = fs::remove_file(f);
        }
        return Err(err);
    }

    Ok(records)
}

fn validate_attachment_rel_filename(att: &RoomImageAttachment) -> Option<&str> {
    let filename = att
        .rel_path
        .strip_prefix("attachments/")
        .filter(|s| !s.is_empty())?;
    if filename.contains(['/', '\\', ':', '\0']) || filename == "." || filename == ".." {
        return None;
    }
    let mut comps = Path::new(filename).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Some(filename),
        _ => None,
    }
}

/// Compute the expected normalized absolute path for a `RoomImageAttachment` under
/// `<room_data_dir>/attachments/<filename>` WITHOUT requiring the file to exist on disk.
/// Used by UI cache eviction after `room.messages.deleted` (when physical files have already
/// been unlinked). Rejects traversal, nested paths, and invalid filenames.
pub fn expected_room_image_path(
    room_data_dir: &Path,
    att: &RoomImageAttachment,
) -> Option<PathBuf> {
    let filename = validate_attachment_rel_filename(att)?;
    if room_data_dir.exists() && is_symlink_or_reparse(room_data_dir) {
        return None;
    }
    let attachments_dir = room_data_dir.join(ATTACHMENTS_SUBDIR);
    if attachments_dir.exists() && is_symlink_or_reparse(&attachments_dir) {
        return None;
    }
    let norm_root = if attachments_dir.exists() {
        normalize_path(&attachments_dir)
    } else if room_data_dir.exists() {
        normalize_path(room_data_dir).join(ATTACHMENTS_SUBDIR)
    } else {
        normalize_path(&attachments_dir)
    };
    let expected = norm_root.join(filename);
    if !expected.starts_with(&norm_root) {
        return None;
    }
    Some(expected)
}

/// Safely resolve a persisted `RoomImageAttachment` strictly inside `<room_data_dir>/attachments/`.
/// Rejects path traversal, nested paths, symlinks/reparse points, and missing/non-regular files.
pub fn resolve_room_image_path(
    room_data_dir: &Path,
    att: &RoomImageAttachment,
) -> Option<PathBuf> {
    let filename = validate_attachment_rel_filename(att)?;

    if !room_data_dir.is_dir() || is_symlink_or_reparse(room_data_dir) {
        return None;
    }
    let attachments_dir = room_data_dir.join(ATTACHMENTS_SUBDIR);
    if !attachments_dir.is_dir() || is_symlink_or_reparse(&attachments_dir) {
        return None;
    }
    let candidate = attachments_dir.join(filename);
    let meta = fs::symlink_metadata(&candidate).ok()?;
    if is_link_meta(&meta) || !meta.file_type().is_file() {
        return None;
    }
    let norm_root = normalize_path(&attachments_dir);
    let norm_file = normalize_path(&candidate);
    if !norm_file.starts_with(&norm_root) {
        return None;
    }
    Some(norm_file)
}

/// Copy surviving room attachment files into `staging_dir` as temporary staged images
/// (`is_staged_temp = true`) so rewind and edit-and-resend can restore them into the composer
/// before the original room attachment files are unlinked.
pub fn stage_existing_room_attachments(
    room_data_dir: &Path,
    staging_dir: &Path,
    attachments: &[RoomImageAttachment],
) -> Vec<StagedImage> {
    if attachments.is_empty() {
        return Vec::new();
    }
    let Ok(safe_dir) = ensure_safe_storage_dir(staging_dir) else {
        return Vec::new();
    };
    let mut staged = Vec::new();
    for att in attachments.iter().take(MAX_IMAGES_PER_MESSAGE) {
        let Some(src) = resolve_room_image_path(room_data_dir, att) else {
            continue;
        };
        let Ok(bytes) = read_regular_file_bounded(&src) else {
            continue;
        };
        let Some(fmt) = detect_image_format(&bytes) else {
            continue;
        };
        let ext = fmt.extension();
        let id = Uuid::new_v4().simple().to_string();
        let dst = safe_dir.join(format!("{id}.{ext}"));
        if atomic_write_file(&dst, &bytes).is_err() {
            continue;
        }
        let filename = sanitize_image_filename(&att.filename, ext);
        staged.push(StagedImage {
            id,
            path: normalize_path(&dst),
            filename,
            mime_type: fmt.mime_type().to_string(),
            size_bytes: bytes.len() as u64,
            width: att.width,
            height: att.height,
            is_staged_temp: true,
        });
    }
    staged
}

/// Validate a file path before handing it to the OS shell (`ShellExecuteW` / external viewer):
/// - Rejects symlinks/reparse points on the target file and on every matched allowed root
///   (including intermediate directories between `root` and `path`).
/// - Enforces canonical containment inside one of `allowed_roots` (supporting both directory
///   roots and explicit non-symlink file paths).
/// - Requires a supported raster image extension AND valid raster magic bytes.
/// - Returns the canonicalized path with any Windows `\\?\` / `\\?\UNC\` verbatim prefix stripped.
pub fn validate_image_file_for_external_open(
    path: &Path,
    allowed_roots: &[PathBuf],
) -> Result<PathBuf> {
    let target_meta = fs::symlink_metadata(path).map_err(|e| {
        ParleyError::InvalidInput(format!(
            "Image file `{}` is not accessible: {e}",
            path.display()
        ))
    })?;
    if is_link_meta(&target_meta) || !target_meta.file_type().is_file() {
        return Err(ParleyError::InvalidInput(format!(
            "Refusing to open symlink or non-regular file `{}`",
            path.display()
        )));
    }

    let canon_target = fs::canonicalize(path).map_err(|e| {
        ParleyError::InvalidInput(format!(
            "Failed to canonicalize image `{}`: {e}",
            path.display()
        ))
    })?;

    let mut contained = false;
    for root in allowed_roots {
        let Ok(root_meta) = fs::symlink_metadata(root) else {
            continue;
        };
        if is_link_meta(&root_meta) {
            continue;
        }
        let Ok(canon_root) = fs::canonicalize(root) else {
            continue;
        };
        if root_meta.file_type().is_file() {
            if canon_target == canon_root {
                contained = true;
                break;
            }
            continue;
        }
        if !root_meta.is_dir() {
            continue;
        }
        if canon_target.starts_with(&canon_root) && canon_target != canon_root {
            // Walk every directory component between `path`'s parent and `root` to ensure no
            // intermediate symlink or Windows junction exists inside the allowed root.
            let mut intermediates_safe = true;
            let mut cur = path.parent();
            while let Some(dir) = cur {
                let Ok(dir_meta) = fs::symlink_metadata(dir) else {
                    intermediates_safe = false;
                    break;
                };
                if is_link_meta(&dir_meta) {
                    intermediates_safe = false;
                    break;
                }
                if fs::canonicalize(dir).ok().as_ref() == Some(&canon_root) {
                    break;
                }
                cur = dir.parent();
            }
            if intermediates_safe {
                contained = true;
                break;
            }
        }
    }

    if !contained {
        return Err(ParleyError::InvalidInput(format!(
            "Refusing to open `{}` outside allowed image locations",
            path.display()
        )));
    }

    if !is_supported_image_extension(&canon_target) {
        return Err(ParleyError::InvalidInput(format!(
            "Refusing to open non-image extension `{}`",
            canon_target.display()
        )));
    }

    let mut file = fs::File::open(&canon_target).map_err(|e| {
        ParleyError::InvalidInput(format!(
            "Cannot open image `{}` for verification: {e}",
            canon_target.display()
        ))
    })?;
    let mut header = [0u8; 32];
    let n = file.read(&mut header).map_err(|e| {
        ParleyError::InvalidInput(format!(
            "Cannot read image header `{}`: {e}",
            canon_target.display()
        ))
    })?;
    if detect_image_format(&header[..n]).is_none() {
        return Err(ParleyError::InvalidInput(format!(
            "Refusing to open `{}`: file content is not a supported raster image",
            canon_target.display()
        )));
    }

    Ok(strip_verbatim_prefix(canon_target))
}

/// Remove persisted image files for `images` strictly contained inside `<room_data_dir>/attachments/`.
pub fn cleanup_ingested_room_images(room_data_dir: &Path, images: &[RoomImageAttachment]) {
    for img in images {
        if let Some(p) = resolve_room_image_path(room_data_dir, img) {
            let _ = fs::remove_file(p);
        }
    }
}

/// Returns true if `path` is a regular, non-symlink file strictly contained inside `staging_dir`.
pub fn is_safe_staged_image_path(staging_dir: &Path, path: &Path) -> bool {
    if !staging_dir.is_dir() || is_symlink_or_reparse(staging_dir) {
        return false;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if is_link_meta(&meta) || !meta.file_type().is_file() {
        return false;
    }
    let norm_root = normalize_path(staging_dir);
    let norm_file = normalize_path(path);
    norm_file.starts_with(&norm_root)
}

/// Remove a temporary staged composer image file only if `staged.is_staged_temp` is true and
/// the path is strictly jailed inside `staging_dir`.
pub fn remove_staged_image_if_temp(staging_dir: &Path, staged: &StagedImage) {
    if staged.is_staged_temp && is_safe_staged_image_path(staging_dir, &staged.path) {
        let _ = fs::remove_file(&staged.path);
    }
}

fn file_older_than_meta(meta: &fs::Metadata, age: Duration) -> bool {
    if age.is_zero() {
        return true;
    }
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|d| d >= age)
        .unwrap_or(false)
}

/// Remove orphan image files under `<rooms_data_dir>/<room_id>/attachments/` that are no longer
/// referenced by any row in `room_messages.images_json` (skipping symlinks/junctions and files
/// younger than 10 minutes to avoid racing in-flight sends).
pub fn gc_orphan_room_attachments(
    rooms_data_dir: &Path,
    referenced: &HashSet<(String, String)>,
    dry_run: bool,
) -> usize {
    gc_orphan_room_attachments_with_age(rooms_data_dir, referenced, Duration::from_secs(600), dry_run)
}

pub(crate) fn gc_orphan_room_attachments_with_age(
    rooms_data_dir: &Path,
    referenced: &HashSet<(String, String)>,
    min_age: Duration,
    dry_run: bool,
) -> usize {
    let Ok(room_entries) = fs::read_dir(rooms_data_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for room_entry in room_entries.flatten() {
        let room_dir = room_entry.path();
        let Ok(rm_meta) = fs::symlink_metadata(&room_dir) else {
            continue;
        };
        if !rm_meta.is_dir() || is_link_meta(&rm_meta) {
            continue;
        }
        let Some(room_id) = room_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let att_dir = room_dir.join(ATTACHMENTS_SUBDIR);
        let Ok(att_meta) = fs::symlink_metadata(&att_dir) else {
            continue;
        };
        if !att_meta.is_dir() || is_link_meta(&att_meta) {
            continue;
        }
        let Ok(files) = fs::read_dir(&att_dir) else {
            continue;
        };
        for file_entry in files.flatten() {
            let file_path = file_entry.path();
            let Ok(meta) = fs::symlink_metadata(&file_path) else {
                continue;
            };
            if !meta.file_type().is_file() || is_link_meta(&meta) {
                continue;
            }
            let Some(name) = file_path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if referenced.contains(&(room_id.to_string(), name.to_string())) {
                continue;
            }
            if !file_older_than_meta(&meta, min_age) {
                continue;
            }
            if dry_run || fs::remove_file(&file_path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Remove abandoned temporary composer staging files in `<staging_dir>` older than `max_age_secs`
/// (default 24h in GC). Never follows symlinks or reparse points.
pub fn gc_staging_dir(staging_dir: &Path, max_age_secs: u64, dry_run: bool) -> usize {
    let Ok(dir_meta) = fs::symlink_metadata(staging_dir) else {
        return 0;
    };
    if !dir_meta.is_dir() || is_link_meta(&dir_meta) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(staging_dir) else {
        return 0;
    };
    let max_age = Duration::from_secs(max_age_secs);
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if !meta.file_type().is_file() || is_link_meta(&meta) {
            continue;
        }
        if !file_older_than_meta(&meta, max_age) {
            continue;
        }
        if dry_run || fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{DynamicImage, Rgba, RgbaImage};
    use tempfile::TempDir;

    fn make_sample_png(w: u32, h: u32) -> Vec<u8> {
        let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(w, h, Rgba([20, 140, 220, 255])));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), CrateImageFormat::Png)
            .unwrap();
        out
    }

    fn make_sample_bmp(w: u32, h: u32) -> Vec<u8> {
        let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(w, h, Rgba([200, 50, 90, 255])));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), CrateImageFormat::Bmp)
            .unwrap();
        out
    }

    #[test]
    fn magic_byte_detection_accepts_raster_and_rejects_svg_and_text() {
        let png = make_sample_png(4, 3);
        assert_eq!(detect_image_format(&png), Some(DetectedImageFormat::Png));
        assert_eq!(
            detect_image_format(b"\xFF\xD8\xFF\xE0xxxx"),
            Some(DetectedImageFormat::Jpeg)
        );
        assert_eq!(
            detect_image_format(b"GIF89a123456"),
            Some(DetectedImageFormat::Gif)
        );
        assert_eq!(
            detect_image_format(b"RIFF\x00\x00\x00\x00WEBP"),
            Some(DetectedImageFormat::Webp)
        );
        let bmp = make_sample_bmp(2, 2);
        assert_eq!(detect_image_format(&bmp), Some(DetectedImageFormat::Bmp));

        assert_eq!(detect_image_format(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), None);
        assert_eq!(detect_image_format(b"plain text"), None);
        assert_eq!(detect_image_format(b""), None);
    }

    #[test]
    fn sanitize_dib_v4v5_bmp_header_patches_gpui_bitfields_offset_bug() {
        // Construct a minimal 1x1 32-bpp BITMAPV5HEADER (124 B) BMP with BI_BITFIELDS (3)
        // and GPUI's buggy bfOffBits = 14 + 124 + 12 = 150 instead of 138.
        let header_size: u32 = 124;
        let pixel_offset_buggy: u32 = 14 + header_size + 12;
        let total_size: u32 = 14 + header_size + 4;
        let mut bmp = vec![0u8; total_size as usize];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&total_size.to_le_bytes());
        bmp[10..14].copy_from_slice(&pixel_offset_buggy.to_le_bytes());
        bmp[14..18].copy_from_slice(&header_size.to_le_bytes());
        bmp[18..22].copy_from_slice(&1i32.to_le_bytes()); // width = 1
        bmp[22..26].copy_from_slice(&1i32.to_le_bytes()); // height = 1
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes()); // planes = 1
        bmp[28..30].copy_from_slice(&32u16.to_le_bytes()); // bpp = 32
        bmp[30..34].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS = 3
        // RGBA masks inside V5 header (offsets 54..70)
        bmp[54..58].copy_from_slice(&0x00FF0000u32.to_le_bytes());
        bmp[58..62].copy_from_slice(&0x0000FF00u32.to_le_bytes());
        bmp[62..66].copy_from_slice(&0x000000FFu32.to_le_bytes());
        bmp[66..70].copy_from_slice(&0xFF000000u32.to_le_bytes());
        // Pixel data right at offset 138 (14 + 124): BGRA
        bmp[138..142].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);

        assert!(sanitize_dib_v4v5_bmp_header(&mut bmp));
        assert_eq!(
            u32::from_le_bytes([bmp[10], bmp[11], bmp[12], bmp[13]]),
            14 + header_size
        );

        // Must now transcode cleanly into a 1x1 PNG!
        let tmp = TempDir::new().unwrap();
        let staged = stage_clipboard_image_bytes(tmp.path(), &bmp, Some("snip.bmp")).unwrap();
        assert_eq!(staged.mime_type, "image/png");
        assert_eq!(staged.filename, "snip.png");
        assert_eq!(staged.width, Some(1));
        assert_eq!(staged.height, Some(1));
        assert!(staged.is_staged_temp);
        assert!(staged.path.is_file());
    }

    #[test]
    fn ingest_validates_transcodes_rolls_back_and_enforces_containment() {
        let tmp = TempDir::new().unwrap();
        let room_data = tmp.path().join("room_data");
        let src_dir = tmp.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();

        let png_src = src_dir.join("ui screenshot.png");
        fs::write(&png_src, make_sample_png(16, 12)).unwrap();

        let bmp_src = src_dir.join("capture.bmp");
        fs::write(&bmp_src, make_sample_bmp(8, 6)).unwrap();

        let bad_src = src_dir.join("fake.png");
        fs::write(&bad_src, b"<svg><script>alert(1)</script></svg>").unwrap();

        // Rollback check: second file fails -> first copied file must be cleaned up.
        let err = ingest_room_images(
            &room_data,
            &[
                png_src.to_string_lossy().to_string(),
                bad_src.to_string_lossy().to_string(),
            ],
        )
        .unwrap_err();
        assert!(err.to_string().contains("Unsupported image format"));
        let att_dir = room_data.join(ATTACHMENTS_SUBDIR);
        assert_eq!(fs::read_dir(&att_dir).unwrap().count(), 0);

        // Valid batch: PNG kept as PNG, BMP transcoded to PNG.
        let atts = ingest_room_images(
            &room_data,
            &[
                png_src.to_string_lossy().to_string(),
                bmp_src.to_string_lossy().to_string(),
            ],
        )
        .unwrap();
        assert_eq!(atts.len(), 2);
        assert_eq!(atts[0].filename, "ui screenshot.png");
        assert_eq!(atts[0].mime_type, "image/png");
        assert_eq!(atts[0].width, Some(16));
        assert_eq!(atts[0].height, Some(12));
        assert_eq!(atts[1].filename, "capture.png");
        assert_eq!(atts[1].mime_type, "image/png");
        assert_eq!(atts[1].width, Some(8));
        assert_eq!(atts[1].height, Some(6));

        let p0 = resolve_room_image_path(&room_data, &atts[0]).unwrap();
        assert!(p0.is_file());

        // Traversal attempt in rel_path must be rejected.
        let mut evil = atts[0].clone();
        evil.rel_path = "attachments/../secret.txt".to_string();
        assert!(resolve_room_image_path(&room_data, &evil).is_none());
        evil.rel_path = "../parley.db".to_string();
        assert!(resolve_room_image_path(&room_data, &evil).is_none());

        // Cleanup removes files cleanly.
        cleanup_ingested_room_images(&room_data, &atts);
        assert!(!p0.exists());
    }

    #[test]
    fn sanitize_filename_strips_paths_and_illegal_chars() {
        assert_eq!(
            sanitize_image_filename(r"C:\Users\me\foo:bar*?.png", "png"),
            "foobar.png"
        );
        assert_eq!(sanitize_image_filename("...", "png"), "image.png");
        assert!(is_supported_image_extension(Path::new("A.WEBP")));
        assert!(!is_supported_image_extension(Path::new("icon.svg")));
    }

    #[test]
    fn on_disk_v5_bitfields_bmp_with_extra_masks_is_not_corrupted() {
        // Construct a valid on-disk 1x1 32-bpp BITMAPV5HEADER (124 B) BMP with BI_BITFIELDS (3)
        // that legitimately carries 12 extra bitmask bytes after the header (bfOffBits = 150,
        // pixel data at 150..154, total size = 154).
        let header_size: u32 = 124;
        let pixel_offset: u32 = 14 + header_size + 12; // 150
        let total_size: u32 = pixel_offset + 4; // 154
        let mut bmp = vec![0u8; total_size as usize];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&total_size.to_le_bytes());
        bmp[10..14].copy_from_slice(&pixel_offset.to_le_bytes());
        bmp[14..18].copy_from_slice(&header_size.to_le_bytes());
        bmp[18..22].copy_from_slice(&1i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&1i32.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&32u16.to_le_bytes());
        bmp[30..34].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        // RGBA masks inside V5 header AND repeated in the 12 extra bytes (distinct non-pixel values).
        bmp[54..58].copy_from_slice(&0x00FF0000u32.to_le_bytes());
        bmp[58..62].copy_from_slice(&0x0000FF00u32.to_le_bytes());
        bmp[62..66].copy_from_slice(&0x000000FFu32.to_le_bytes());
        bmp[66..70].copy_from_slice(&0xFF000000u32.to_le_bytes());
        bmp[138..142].copy_from_slice(&0x00FF0000u32.to_le_bytes());
        bmp[142..146].copy_from_slice(&0x0000FF00u32.to_le_bytes());
        bmp[146..150].copy_from_slice(&0x000000FFu32.to_le_bytes());
        // True pixel at offset 150..154: B=0x11, G=0x22, R=0x33, A=0xFF.
        bmp[150..154].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);

        // Must NOT touch bfOffBits because full pixel bytes exist at offset 150.
        assert!(!sanitize_dib_v4v5_bmp_header(&mut bmp));
        assert_eq!(
            u32::from_le_bytes([bmp[10], bmp[11], bmp[12], bmp[13]]),
            pixel_offset
        );

        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("valid_v5.bmp");
        fs::write(&src, &bmp).unwrap();
        let staging = tmp.path().join("staging");
        let staged = stage_local_image_file(&staging, &src).unwrap();
        let decoded = image::open(&staged.path).unwrap().to_rgba8();
        let px = decoded.get_pixel(0, 0).0;
        assert_eq!(
            (px[0], px[1], px[2]),
            (0x33, 0x22, 0x11),
            "on-disk V5 BI_BITFIELDS BMP pixel must not be shifted into mask bytes: got {px:?}"
        );
    }

    #[test]
    fn clipboard_gpui_buggy_v5_bmp_is_fixed_automatically_on_stage() {
        let header_size: u32 = 124;
        let pixel_offset_buggy: u32 = 14 + header_size + 12;
        let total_size: u32 = 14 + header_size + 4;
        let mut bmp = vec![0u8; total_size as usize];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&total_size.to_le_bytes());
        bmp[10..14].copy_from_slice(&pixel_offset_buggy.to_le_bytes());
        bmp[14..18].copy_from_slice(&header_size.to_le_bytes());
        bmp[18..22].copy_from_slice(&1i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&1i32.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&32u16.to_le_bytes());
        bmp[30..34].copy_from_slice(&3u32.to_le_bytes());
        bmp[54..58].copy_from_slice(&0x00FF0000u32.to_le_bytes());
        bmp[58..62].copy_from_slice(&0x0000FF00u32.to_le_bytes());
        bmp[62..66].copy_from_slice(&0x000000FFu32.to_le_bytes());
        bmp[66..70].copy_from_slice(&0xFF000000u32.to_le_bytes());
        bmp[138..142].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);

        let tmp = TempDir::new().unwrap();
        let staged = stage_clipboard_image_bytes(tmp.path(), &bmp, Some("clip.bmp")).unwrap();
        let decoded = image::open(&staged.path).unwrap().to_rgba8();
        let px = decoded.get_pixel(0, 0).0;
        assert_eq!((px[0], px[1], px[2]), (0x33, 0x22, 0x11));
    }

    #[test]
    fn expected_room_image_path_matches_resolved_before_and_after_deletion() {
        let tmp = TempDir::new().unwrap();
        let room_data = tmp.path().join("rm_cache");
        let src = tmp.path().join("shot.png");
        fs::write(&src, make_sample_png(4, 4)).unwrap();

        let atts = ingest_room_images(&room_data, &[src.to_string_lossy().to_string()]).unwrap();
        let resolved = resolve_room_image_path(&room_data, &atts[0]).unwrap();
        let expected_before = expected_room_image_path(&room_data, &atts[0]).unwrap();
        assert_eq!(expected_before, resolved);

        cleanup_ingested_room_images(&room_data, &atts);
        assert!(resolve_room_image_path(&room_data, &atts[0]).is_none());
        let expected_after = expected_room_image_path(&room_data, &atts[0]).unwrap();
        assert_eq!(expected_after, resolved);

        let mut evil = atts[0].clone();
        evil.rel_path = "attachments/../evil.png".to_string();
        assert!(expected_room_image_path(&room_data, &evil).is_none());
        evil.rel_path = "attachments/a.png:ads".to_string();
        assert!(expected_room_image_path(&room_data, &evil).is_none());
    }

    #[test]
    fn stage_existing_room_attachments_copies_surviving_files_before_cleanup() {
        let tmp = TempDir::new().unwrap();
        let room_data = tmp.path().join("rm_rewind");
        let staging = tmp.path().join("staging");
        let src = tmp.path().join("diagram.png");
        fs::write(&src, make_sample_png(6, 5)).unwrap();

        let mut atts = ingest_room_images(&room_data, &[src.to_string_lossy().to_string()]).unwrap();
        let missing = RoomImageAttachment {
            id: "missing123".to_string(),
            filename: "gone.png".to_string(),
            rel_path: "attachments/missing123.png".to_string(),
            mime_type: "image/png".to_string(),
            size_bytes: 100,
            width: Some(10),
            height: Some(10),
        };
        atts.push(missing);

        let staged = stage_existing_room_attachments(&room_data, &staging, &atts);
        assert_eq!(staged.len(), 1);
        assert!(staged[0].is_staged_temp);
        assert_eq!(staged[0].filename, "diagram.png");
        assert_eq!(staged[0].width, Some(6));
        assert_eq!(staged[0].height, Some(5));
        assert!(staged[0].path.is_file());

        // Original room attachments can now be deleted without affecting staged copies.
        cleanup_ingested_room_images(&room_data, &atts);
        assert!(staged[0].path.is_file());
        assert!(is_safe_staged_image_path(&staging, &staged[0].path));
    }

    #[test]
    fn validate_image_file_for_external_open_enforces_containment_ext_magic_and_no_links() {
        let tmp = TempDir::new().unwrap();
        let allowed_dir = tmp.path().join("allowed");
        let outside_dir = tmp.path().join("outside");
        fs::create_dir_all(&allowed_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let good = allowed_dir.join("ok.png");
        fs::write(&good, make_sample_png(4, 4)).unwrap();
        let opened = validate_image_file_for_external_open(&good, &[allowed_dir.clone()]).unwrap();
        assert_eq!(opened, normalize_path(&good));
        #[cfg(windows)]
        assert!(!opened.to_string_lossy().starts_with(r"\\?\"));

        // Explicit file entry in allowed_roots also works (for local non-temp draft images).
        let local_draft = outside_dir.join("draft.png");
        fs::write(&local_draft, make_sample_png(4, 4)).unwrap();
        assert!(validate_image_file_for_external_open(&local_draft, &[allowed_dir.clone()]).is_err());
        assert!(
            validate_image_file_for_external_open(&local_draft, &[allowed_dir.clone(), local_draft.clone()])
                .is_ok()
        );

        // Non-image executable extension inside allowed_dir MUST be rejected even with PNG bytes!
        let bat_file = allowed_dir.join("payload.bat");
        fs::write(&bat_file, make_sample_png(2, 2)).unwrap();
        assert!(validate_image_file_for_external_open(&bat_file, &[allowed_dir.clone()]).is_err());

        // Spoofed .png containing script/SVG bytes MUST be rejected!
        let fake_png = allowed_dir.join("spoofed.png");
        fs::write(&fake_png, b"<svg><script>alert(1)</script></svg>").unwrap();
        assert!(validate_image_file_for_external_open(&fake_png, &[allowed_dir.clone()]).is_err());

        // Traversal outside allowed_dir MUST be rejected!
        let traversal = allowed_dir.join("..").join("outside").join("draft.png");
        assert!(validate_image_file_for_external_open(&traversal, &[allowed_dir.clone()]).is_err());

        // Windows NTFS directory junction inside allowed_dir MUST be rejected!
        #[cfg(windows)]
        {
            let junction = allowed_dir.join("junc");
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &junction.to_string_lossy(),
                    &outside_dir.to_string_lossy(),
                ])
                .output();
            if status.is_ok_and(|o| o.status.success()) {
                let via_junction = junction.join("draft.png");
                assert!(
                    validate_image_file_for_external_open(&via_junction, &[allowed_dir.clone()]).is_err(),
                    "junction escape inside allowed_dir must be refused"
                );
                let _ = fs::remove_dir(&junction);
            }
        }
    }

    #[test]
    fn non_bmp_decompression_bomb_corrupt_payload_and_excessive_gif_frames_are_rejected() {
        // 1. 16384x16384 PNG header (> MAX_IMAGE_PIXELS = 64 MP) must be rejected before full decode.
        let mut bomb_png = make_sample_png(2, 2);
        // Patch IHDR width (bytes 16..20) and height (bytes 20..24) to 16384x16384.
        bomb_png[16..20].copy_from_slice(&16_384u32.to_be_bytes());
        bomb_png[20..24].copy_from_slice(&16_384u32.to_be_bytes());
        let err = validate_and_prepare_image_bytes(&bomb_png, "bomb.png").unwrap_err();
        assert!(
            err.to_string().contains("pixel count") || err.to_string().contains("Corrupted"),
            "unexpected error for 16384x16384 PNG: {err}"
        );

        // 2. Truncated/corrupt PNG past IHDR must be rejected by decode verification.
        let mut corrupt_png = make_sample_png(16, 16);
        corrupt_png.truncate(40);
        assert!(
            validate_and_prepare_image_bytes(&corrupt_png, "truncated.png").is_err(),
            "truncated PNG payload must fail decode verification"
        );

        // 3. Small 2-frame GIF is accepted; animated GIF > MAX_ANIMATION_FRAMES is rejected.
        let make_gif = |frame_count: usize| -> Vec<u8> {
            let mut buf = Vec::new();
            {
                let mut enc = image::codecs::gif::GifEncoder::new(&mut buf);
                for i in 0..frame_count {
                    let frame = image::Frame::new(RgbaImage::from_pixel(
                        2,
                        2,
                        Rgba([(i % 255) as u8, 80, 160, 255]),
                    ));
                    enc.encode_frame(frame).unwrap();
                }
            }
            buf
        };
        let ok_gif = make_gif(2);
        assert!(validate_and_prepare_image_bytes(&ok_gif, "ok.gif").is_ok());

        let too_many_frames_gif = make_gif(MAX_ANIMATION_FRAMES + 1);
        let gif_err =
            validate_and_prepare_image_bytes(&too_many_frames_gif, "bomb.gif").unwrap_err();
        assert!(
            gif_err.to_string().contains("frame count"),
            "expected frame count rejection, got: {gif_err}"
        );
    }
}
