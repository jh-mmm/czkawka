use std::{panic, path::Path};

use imagia::{ColorType, Decode, Encode, Format, Image, Limits, Subsampling, ops::Filter};
use log::{error, trace};

use crate::{
    common::{create_crash_message, image_extensions::IMAGE_EXTENSIONS},
    flc,
};

#[cfg(target_os = "android")]
const MAXIMUM_IMAGE_PIXELS: u32 = 250_000_000;
#[cfg(not(target_os = "android"))]
const MAXIMUM_IMAGE_PIXELS: u32 = 2_000_000_000;

const MAXIMUM_IMAGE_FILE_SIZE: u64 = 500 * 1024 * 1024;

#[cfg(target_os = "android")]
const MAXIMUM_DECODED_BYTES: u64 = 512 * 1024 * 1024;
#[cfg(not(target_os = "android"))]
const MAXIMUM_DECODED_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const IMAGIA_ISSUES_URL: &str = "https://github.com/qarmin/imagia/issues";

pub struct LoadedImage {
    pub image: Image,
    pub original_width: u32,
    pub original_height: u32,
}

impl std::fmt::Debug for LoadedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedImage")
            .field("original_width", &self.original_width)
            .field("original_height", &self.original_height)
            .field(
                "image",
                &format!(
                    "{:?} image {}x{}",
                    self.image.color(),
                    self.image.width(),
                    self.image.height()
                ),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ImgResizeOptions {
    pub max_width: u32,
    pub max_height: u32,
}

fn decode_limits() -> Limits {
    Limits {
        max_pixels: u64::from(MAXIMUM_IMAGE_PIXELS),
        max_bytes: MAXIMUM_DECODED_BYTES,
        ..Limits::default()
    }
}

fn format_of(bytes: &[u8], path: &Path) -> Option<Format> {
    Format::detect(bytes).or_else(|| Format::from_extension(path.extension()?.to_str()?))
}

fn check_file_size(path: &str) -> Result<(), String> {
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > MAXIMUM_IMAGE_FILE_SIZE
    {
        let limit_mb = MAXIMUM_IMAGE_FILE_SIZE / 1024 / 1024;
        return Err(flc!("core_image_file_too_large", size = meta.len(), limit = limit_mb));
    }
    Ok(())
}

fn read_image_file(path: &str) -> Result<Vec<u8>, String> {
    check_file_size(path)?;
    imagia::read_file(path, MAXIMUM_IMAGE_FILE_SIZE).map_err(|e| e.to_string())
}

fn decode_bytes_with_mode(bytes: &[u8], path: &Path, strict: bool, partial: bool) -> Result<Image, String> {
    let mut decode = Decode::new(bytes)
        .limits(decode_limits())
        .threads(1)
        .orient(true)
        .raw_preview(true)
        .strict(strict)
        .partial(partial);
    if let Some(format) = format_of(bytes, path) {
        decode = decode.format(format);
    }
    decode.run().map_err(|e| e.to_string())
}

fn decode_bytes(bytes: &[u8], path: &Path, strict: bool) -> Result<Image, String> {
    decode_bytes_with_mode(bytes, path, strict, false)
}

fn check_dimensions(width: u32, height: u32, path: &str) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(flc!("core_image_zero_dimensions", path = path));
    }
    if u64::from(width) * u64::from(height) > u64::from(MAXIMUM_IMAGE_PIXELS) {
        return Err(flc!(
            "core_image_too_large",
            width = width,
            height = height,
            max = MAXIMUM_IMAGE_PIXELS
        ));
    }
    Ok(())
}

fn check_image_size(image: &Image, path: &str) -> Result<(), String> {
    check_dimensions(image.width(), image.height(), path)
}

/// Reads image dimensions from common container headers without decoding pixel data,
/// so decompression bombs can be rejected before calling `imagia::thumbnail_file` and
/// extreme aspect-ratio images can size their first decode appropriately.
pub(crate) fn probe_header_dimensions(path: &str) -> Option<(u32, u32)> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 32];
    let mut n = 0;
    while let Some(buf) = head.get_mut(n..) {
        if buf.is_empty() {
            break;
        }
        match file.read(buf) {
            Ok(0) => break,
            Ok(read) => n += read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    let h = head.get(..n)?;

    // PNG: 8-byte signature + 4-byte length + "IHDR" + u32 BE width + u32 BE height
    if h.get(..8) == Some(b"\x89PNG\r\n\x1a\n")
        && h.get(12..16) == Some(b"IHDR")
        && let (Some(wb), Some(hb)) = (h.get(16..20), h.get(20..24))
    {
        let w = u32::from_be_bytes(wb.try_into().ok()?);
        let ht = u32::from_be_bytes(hb.try_into().ok()?);
        return Some((w, ht));
    }

    // BMP: distinguish OS/2 BITMAPCOREHEADER (12 bytes, u16 LE dims at 18/20) from
    // Windows BITMAPINFOHEADER/V4/V5 (>= 40 bytes, i32 LE dims at 18/22).
    if h.get(..2) == Some(b"BM")
        && let Some(dib_bytes) = h.get(14..18)
    {
        let dib_size = u32::from_le_bytes(dib_bytes.try_into().ok()?);
        if dib_size == 12
            && let (Some(wb), Some(hb)) = (h.get(18..20), h.get(20..22))
        {
            let w = u32::from(u16::from_le_bytes(wb.try_into().ok()?));
            let ht = u32::from(u16::from_le_bytes(hb.try_into().ok()?));
            return Some((w, ht));
        }
        if dib_size >= 40
            && let (Some(wb), Some(hb)) = (h.get(18..22), h.get(22..26))
        {
            let w = i32::from_le_bytes(wb.try_into().ok()?).unsigned_abs();
            let ht = i32::from_le_bytes(hb.try_into().ok()?).unsigned_abs();
            return Some((w, ht));
        }
    }

    // WebP: "RIFF" + size + "WEBP" + chunk fourcc
    if h.get(..4) == Some(b"RIFF")
        && h.get(8..12) == Some(b"WEBP")
        && let Some(fourcc) = h.get(12..16)
    {
        match fourcc {
            b"VP8X" => {
                let wb = h.get(24..27)?;
                let hb = h.get(27..30)?;
                let w = u32::from_le_bytes([*wb.first()?, *wb.get(1)?, *wb.get(2)?, 0]) + 1;
                let ht = u32::from_le_bytes([*hb.first()?, *hb.get(1)?, *hb.get(2)?, 0]) + 1;
                return Some((w, ht));
            }
            b"VP8 " if h.get(23..26) == Some(b"\x9d\x01\x2a") => {
                let wb = h.get(26..28)?;
                let hb = h.get(28..30)?;
                let w = u32::from(u16::from_le_bytes(wb.try_into().ok()?) & 0x3FFF);
                let ht = u32::from(u16::from_le_bytes(hb.try_into().ok()?) & 0x3FFF);
                return Some((w, ht));
            }
            b"VP8L" if h.get(20) == Some(&0x2f) => {
                let bits = u32::from_le_bytes(h.get(21..25)?.try_into().ok()?);
                let w = (bits & 0x3FFF) + 1;
                let ht = ((bits >> 14) & 0x3FFF) + 1;
                return Some((w, ht));
            }
            _ => {}
        }
    }

    // JPEG: scan SOF markers from offset 2
    if h.get(..2) == Some(b"\xFF\xD8") {
        file.seek(SeekFrom::Start(2)).ok()?;
        let mut b = [0u8; 1];
        for _ in 0..256 {
            file.read_exact(&mut b).ok()?;
            if b[0] != 0xFF {
                continue;
            }
            // Skip fill 0xFF bytes
            while b[0] == 0xFF {
                file.read_exact(&mut b).ok()?;
            }
            let marker = b[0];
            if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
                continue;
            }
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            let mut len_buf = [0u8; 2];
            file.read_exact(&mut len_buf).ok()?;
            let seg_len = usize::from(u16::from_be_bytes(len_buf));
            if seg_len < 2 {
                break;
            }
            if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
                if seg_len < 7 {
                    break;
                }
                let mut sof = [0u8; 5];
                file.read_exact(&mut sof).ok()?;
                let ht = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
                let w = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
                // JPEG DNL (0xDC) images legitimately set height = 0 in SOF; defer to the decoder.
                return (w > 0 && ht > 0).then_some((w, ht));
            }
            file.seek(SeekFrom::Current((seg_len - 2) as i64)).ok()?;
        }
    }

    None
}

fn fit_loaded_image(image: Image, opts: Option<ImgResizeOptions>) -> Result<LoadedImage, String> {
    let original_width = image.width();
    let original_height = image.height();
    let image = if let Some(opts) = opts {
        image
            .resize_to_fit(opts.max_width, opts.max_height, Filter::Lanczos3)
            .map_err(|e| e.to_string())?
    } else {
        image
    };
    Ok(LoadedImage {
        image,
        original_width,
        original_height,
    })
}

fn load_image(path: &str, opts: Option<ImgResizeOptions>) -> Result<LoadedImage, String> {
    if let Some((orig_w, orig_h)) = probe_header_dimensions(path) {
        check_dimensions(orig_w, orig_h, path)?;
    }

    if let Some(opts) = opts {
        check_file_size(path)?;
        let fast_result = panic::catch_unwind(|| imagia::thumbnail_file(path, opts.max_width, opts.max_height));
        match fast_result {
            Ok(Ok(thumbnail)) => {
                // Reject oversized originals explicitly instead of falling through to full decode.
                if u64::from(thumbnail.original_width) * u64::from(thumbnail.original_height)
                    > u64::from(MAXIMUM_IMAGE_PIXELS)
                {
                    return Err(flc!(
                        "core_image_too_large",
                        width = thumbnail.original_width,
                        height = thumbnail.original_height,
                        max = MAXIMUM_IMAGE_PIXELS
                    ));
                }
                if check_dimensions(thumbnail.original_width, thumbnail.original_height, path).is_ok()
                    && check_image_size(&thumbnail.image, path).is_ok()
                {
                    return Ok(LoadedImage {
                        image: thumbnail.image,
                        original_width: thumbnail.original_width,
                        original_height: thumbnail.original_height,
                    });
                }
            }
            Ok(Err(_)) => {}
            Err(payload) => panic::resume_unwind(payload),
        }
    }

    let bytes = read_image_file(path)?;
    let image = decode_bytes(&bytes, Path::new(path), false)?;
    check_image_size(&image, path)?;
    fit_loaded_image(image, opts)
}

pub fn load_image_from_path(path: &str, opts: Option<ImgResizeOptions>) -> Result<LoadedImage, String> {
    trace!("decoding file \"{path}\"");

    panic::catch_unwind(|| load_image(path, opts).map_err(|e| flc!("core_image_open_failed", path = path, reason = e)))
        .unwrap_or_else(|_| {
            let message = create_crash_message("imagia", path, IMAGIA_ISSUES_URL);
            error!("{message}");
            Err(message)
        })
}

/// Like [`load_image_from_path`], but falls back to lenient partial decoding for
/// preview/comparison display when a file is slightly truncated or damaged.
pub fn load_image_from_path_lenient(path: &str, opts: Option<ImgResizeOptions>) -> Result<LoadedImage, String> {
    let primary_err = match load_image_from_path(path, opts) {
        Ok(loaded) => return Ok(loaded),
        Err(e) => e,
    };

    panic::catch_unwind(|| {
        if let Some((orig_w, orig_h)) = probe_header_dimensions(path) {
            check_dimensions(orig_w, orig_h, path)?;
        }
        let bytes = read_image_file(path)?;
        let image = decode_bytes_with_mode(&bytes, Path::new(path), false, true)?;
        check_image_size(&image, path)?;
        fit_loaded_image(image, opts)
    })
    .unwrap_or_else(|_| {
        let message = create_crash_message("imagia", path, IMAGIA_ISSUES_URL);
        error!("{message}");
        Err(message)
    })
    .map_err(|_| primary_err)
}

/// Fails on everything the decoders normally tolerate (cut data, bad checksums, trailing garbage).
pub fn check_image_decodes_strictly(path: &str) -> Result<(), String> {
    panic::catch_unwind(|| {
        let bytes = read_image_file(path)?;
        let image = decode_bytes(&bytes, Path::new(path), true)?;
        if image.width() == 0 || image.height() == 0 {
            return Err("Image has zero width or height".to_string());
        }
        Ok(())
    })
    .unwrap_or_else(|_| Err(create_crash_message("imagia", path, IMAGIA_ISSUES_URL)))
}

pub fn encode_rgba_as_png(rgba: Vec<u8>, width: u32, height: u32) -> Result<Vec<u8>, String> {
    Image::from_u8(width, height, ColorType::Rgba, rgba)
        .and_then(|image| image.encode(Encode::Png))
        .map_err(|e| e.to_string())
}

pub fn decode_png_as_rgba(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let image = Decode::new(bytes)
        .format(Format::Png)
        .limits(decode_limits())
        .threads(1)
        .run()
        .map_err(|e| e.to_string())?;
    let (width, height) = (image.width(), image.height());
    Ok((image.into_rgba8(), width, height))
}

/// Encodes an RGBA thumbnail for disk caching: uses fast, compact JPEG when opaque
/// and falls back to PNG when any pixel has transparency.
pub fn encode_rgba_as_thumbnail(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let pixels = rgba.as_chunks::<4>().0;
    let has_transparency = pixels.iter().any(|&[_, _, _, a]| a < 255);
    if has_transparency {
        encode_rgba_as_png(rgba.to_vec(), width, height)
    } else {
        let mut rgb = Vec::with_capacity(pixels.len() * 3);
        for &[r, g, b, _] in pixels {
            rgb.extend_from_slice(&[r, g, b]);
        }
        Image::from_u8(width, height, ColorType::Rgb, rgb)
            .and_then(|image| {
                image.encode(Encode::Jpeg {
                    quality: 82,
                    subsampling: Subsampling::S420,
                })
            })
            .map_err(|e| e.to_string())
    }
}

/// Decodes a cached thumbnail (JPEG or PNG, detected from header) into RGBA8 pixels.
pub fn decode_thumbnail_as_rgba(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    panic::catch_unwind(|| {
        let image = Decode::new(bytes)
            .limits(decode_limits())
            .threads(1)
            .run()
            .map_err(|e| e.to_string())?;
        let (width, height) = (image.width(), image.height());
        Ok((image.into_rgba8(), width, height))
    })
    .unwrap_or_else(|_| Err(create_crash_message("imagia", "<thumbnail cache>", IMAGIA_ISSUES_URL)))
}

pub fn resize_image_exact(image: &Image, width: u32, height: u32, filter: Filter) -> Image {
    image.resize(width, height, filter).unwrap_or_else(|_| image.clone())
}

pub fn check_if_can_display_image(path: &str) -> bool {
    let Some(extension) = Path::new(path).extension() else {
        return false;
    };
    let extension_str = extension.to_string_lossy().to_lowercase();
    IMAGE_EXTENSIONS.contains(&extension_str.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_NORMAL_IMAGE: &str = "test_resources/images/normal.jpg";
    const TEST_ROTATED_IMAGE: &str = "test_resources/images/rotated.jpg";

    #[test]
    fn test_image_loading_and_exif_rotation() {
        let normal = load_image_from_path(TEST_NORMAL_IMAGE, None).unwrap();
        let rotated = load_image_from_path(TEST_ROTATED_IMAGE, None).unwrap();
        assert!(normal.image.width() > 0 && normal.image.height() > 0);
        assert!(rotated.image.width() > 0 && rotated.image.height() > 0);

        let raw_rotated = imagia::decode(&std::fs::read(TEST_ROTATED_IMAGE).unwrap()).unwrap();
        let orientation = imagia::read_exif(&std::fs::read(TEST_ROTATED_IMAGE).unwrap())
            .unwrap()
            .and_then(|exif| exif.orientation());
        if matches!(orientation, Some(5..=8)) {
            assert_eq!(rotated.image.width(), raw_rotated.height());
            assert_eq!(rotated.image.height(), raw_rotated.width());
        }
    }

    #[test]
    fn test_loading_with_resize_keeps_aspect_and_reports_original_size() {
        let full = load_image_from_path(TEST_NORMAL_IMAGE, None).unwrap();
        let small = load_image_from_path(
            TEST_NORMAL_IMAGE,
            Some(ImgResizeOptions {
                max_width: 32,
                max_height: 32,
            }),
        )
        .unwrap();
        assert!(small.image.width() <= 32 && small.image.height() <= 32);
        assert_eq!(
            (small.original_width, small.original_height),
            (full.image.width(), full.image.height())
        );
    }

    #[test]
    fn test_resize_image_exact() {
        let image = Image::from_u8(4, 4, ColorType::Rgb, vec![100; 4 * 4 * 3]).unwrap();
        let resized = resize_image_exact(&image, 2, 3, Filter::Lanczos3);
        assert_eq!((resized.width(), resized.height()), (2, 3));
    }

    #[test]
    fn test_strict_check_accepts_valid_and_rejects_truncated_files() {
        check_image_decodes_strictly(TEST_NORMAL_IMAGE).unwrap();

        let mut bytes = std::fs::read(TEST_NORMAL_IMAGE).unwrap();
        bytes.truncate(bytes.len() / 2);
        let dir = tempfile::TempDir::new().unwrap();
        let truncated = dir.path().join("truncated.jpg");
        std::fs::write(&truncated, bytes).unwrap();
        check_image_decodes_strictly(&truncated.to_string_lossy()).unwrap_err();
    }

    #[test]
    fn test_png_round_trip_keeps_rgba_pixels() {
        let rgba = vec![1, 2, 3, 255, 10, 20, 30, 128];
        let png = encode_rgba_as_png(rgba.clone(), 2, 1).unwrap();
        assert_eq!(decode_png_as_rgba(&png).unwrap(), (rgba, 2, 1));
    }

    #[test]
    fn test_check_if_can_display_image() {
        assert!(check_if_can_display_image("test.jpg"));
        assert!(check_if_can_display_image("test.png"));
        assert!(check_if_can_display_image("test.webp"));
        assert!(check_if_can_display_image("test.jxl"));
        assert!(check_if_can_display_image("test.cr2"));
        assert!(check_if_can_display_image("test.dng"));
        assert!(check_if_can_display_image("test.JPG"));

        assert!(!check_if_can_display_image("test.txt"));
        assert!(!check_if_can_display_image("test.mp4"));
        assert!(!check_if_can_display_image("test"));
    }

    #[test]
    fn test_loading_netpbm_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("tiny.ppm");
        std::fs::write(&path, [b"P6\n2 1\n255\n".as_slice(), &[255, 0, 0, 0, 255, 0]].concat()).unwrap();
        let loaded = load_image_from_path(path.to_str().unwrap(), None).unwrap();
        assert_eq!((loaded.image.width(), loaded.image.height()), (2, 1));
    }

    #[test]
    fn test_lenient_load_recovers_truncated_jpeg() {
        let mut bytes = std::fs::read(TEST_NORMAL_IMAGE).unwrap();
        bytes.truncate(bytes.len() * 3 / 4);
        let dir = tempfile::TempDir::new().unwrap();
        let truncated = dir.path().join("truncated_lenient.jpg");
        std::fs::write(&truncated, bytes).unwrap();
        let loaded = load_image_from_path_lenient(
            &truncated.to_string_lossy(),
            Some(ImgResizeOptions {
                max_width: 64,
                max_height: 64,
            }),
        )
        .unwrap();
        assert!(loaded.image.width() > 0 && loaded.image.width() <= 64);
        assert!(loaded.image.height() > 0 && loaded.image.height() <= 64);
    }

    #[test]
    fn test_error_handling() {
        load_image_from_path("nonexistent.jpg", None).unwrap_err();
        load_image_from_path_lenient("nonexistent.jpg", None).unwrap_err();
        check_image_decodes_strictly("nonexistent.jpg").unwrap_err();
    }

    #[test]
    fn test_probe_header_dimensions_os2_bmp_and_jpeg_dnl() {
        let dir = tempfile::TempDir::new().unwrap();

        // OS/2 1.x BMP (BITMAPCOREHEADER: DIB header size = 12, u16 LE width=64, height=48)
        let mut os2_bmp = vec![0u8; 26];
        os2_bmp[0..2].copy_from_slice(b"BM");
        os2_bmp[14..18].copy_from_slice(&12u32.to_le_bytes());
        os2_bmp[18..20].copy_from_slice(&64u16.to_le_bytes());
        os2_bmp[20..22].copy_from_slice(&48u16.to_le_bytes());
        os2_bmp[22..24].copy_from_slice(&1u16.to_le_bytes());
        os2_bmp[24..26].copy_from_slice(&24u16.to_le_bytes());
        let os2_path = dir.path().join("os2.bmp");
        std::fs::write(&os2_path, os2_bmp).unwrap();
        assert_eq!(probe_header_dimensions(&os2_path.to_string_lossy()), Some((64, 48)));

        // Windows BITMAPINFOHEADER (DIB header size = 40, i32 LE width=100, negative height=-80)
        let mut win_bmp = vec![0u8; 26];
        win_bmp[0..2].copy_from_slice(b"BM");
        win_bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        win_bmp[18..22].copy_from_slice(&100i32.to_le_bytes());
        win_bmp[22..26].copy_from_slice(&(-80i32).to_le_bytes());
        let win_path = dir.path().join("win.bmp");
        std::fs::write(&win_path, win_bmp).unwrap();
        assert_eq!(probe_header_dimensions(&win_path.to_string_lossy()), Some((100, 80)));

        // JPEG SOF0 with height = 0 (DNL marker deferred) must return None instead of Some((w, 0))
        let mut dnl_jpg = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
        dnl_jpg.extend_from_slice(&0u16.to_be_bytes()); // height = 0
        dnl_jpg.extend_from_slice(&320u16.to_be_bytes()); // width = 320
        dnl_jpg.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        let dnl_path = dir.path().join("dnl.jpg");
        std::fs::write(&dnl_path, dnl_jpg).unwrap();
        assert_eq!(probe_header_dimensions(&dnl_path.to_string_lossy()), None);
    }

    #[test]
    fn test_decode_thumbnail_as_rgba_rejects_corrupt_bytes() {
        decode_thumbnail_as_rgba(b"not a valid image").unwrap_err();
    }
}
