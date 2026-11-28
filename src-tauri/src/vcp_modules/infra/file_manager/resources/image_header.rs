use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

const MAX_JPEG_SEGMENTS: usize = 512;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ImageHeader {
    pub mime: String,
    pub size: u64,
    pub width: u32,
    pub height: u32,
}

/// Probes an image's container/header for zero-copy direct display without allocating pixel buffers.
/// Returns `None` for unsupported formats, malformed headers, or images exceeding the given budgets.
pub(super) fn probe_direct_display(
    path: &Path,
    max_bytes: u64,
    max_dimension: u32,
    max_pixels: u64,
) -> Option<ImageHeader> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let size = metadata.len();
    if size == 0 || size > max_bytes {
        return None;
    }
    let mime = infer::get_from_path(path).ok()??.mime_type();
    let (width, height) = match mime {
        "image/png" => read_png_dimensions(path)?,
        "image/gif" => read_gif_dimensions(path)?,
        "image/webp" => read_webp_dimensions(path)?,
        "image/jpeg" => read_jpeg_dimensions(path)?,
        "image/avif" => {
            let avif_meta = super::avif::probe(path, max_bytes, max_pixels).ok()?;
            if avif_meta.size != size {
                return None;
            }
            (avif_meta.width, avif_meta.height)
        }
        _ => return None,
    };
    if width == 0 || height == 0 || width.max(height) > max_dimension {
        return None;
    }
    let pixels = u64::from(width).checked_mul(u64::from(height))?;
    if pixels > max_pixels {
        return None;
    }
    Some(ImageHeader {
        mime: mime.to_string(),
        size,
        width,
        height,
    })
}

fn read_png_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 24];
    file.read_exact(&mut buf).ok()?;
    if &buf[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let chunk_len = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    if chunk_len < 13 || &buf[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]);
    let height = u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]);
    Some((width, height))
}

fn read_gif_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let mut buf = [0u8; 10];
    file.read_exact(&mut buf).ok()?;
    if &buf[0..6] != b"GIF87a" && &buf[0..6] != b"GIF89a" {
        return None;
    }
    let width = u32::from(u16::from_le_bytes([buf[6], buf[7]]));
    let height = u32::from(u16::from_le_bytes([buf[8], buf[9]]));
    Some((width, height))
}

fn read_webp_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 20];
    file.read_exact(&mut header).ok()?;
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        return None;
    }
    let chunk_size = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    match &header[12..16] {
        b"VP8 " => {
            if chunk_size < 10 {
                return None;
            }
            let mut payload = [0u8; 10];
            file.read_exact(&mut payload).ok()?;
            if (payload[0] & 1) != 0 || payload[3..6] != [0x9D, 0x01, 0x2A] {
                return None;
            }
            let width = u32::from(u16::from_le_bytes([payload[6], payload[7]]) & 0x3FFF);
            let height = u32::from(u16::from_le_bytes([payload[8], payload[9]]) & 0x3FFF);
            Some((width, height))
        }
        b"VP8L" => {
            if chunk_size < 5 {
                return None;
            }
            let mut payload = [0u8; 5];
            file.read_exact(&mut payload).ok()?;
            if payload[0] != 0x2F {
                return None;
            }
            let bits = u32::from_le_bytes([payload[1], payload[2], payload[3], payload[4]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Some((width, height))
        }
        b"VP8X" => {
            if chunk_size < 10 {
                return None;
            }
            let mut payload = [0u8; 10];
            file.read_exact(&mut payload).ok()?;
            let width = 1
                + (u32::from(payload[4])
                    | (u32::from(payload[5]) << 8)
                    | (u32::from(payload[6]) << 16));
            let height = 1
                + (u32::from(payload[7])
                    | (u32::from(payload[8]) << 8)
                    | (u32::from(payload[9]) << 16));
            Some((width, height))
        }
        _ => None,
    }
}

fn read_byte(reader: &mut impl Read) -> Option<u8> {
    let mut b = [0u8; 1];
    reader.read_exact(&mut b).ok()?;
    Some(b[0])
}

fn read_u16_be(reader: &mut impl Read) -> Option<u16> {
    let mut b = [0u8; 2];
    reader.read_exact(&mut b).ok()?;
    Some(u16::from_be_bytes(b))
}

fn read_jpeg_dimensions(path: &Path) -> Option<(u32, u32)> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut soi = [0u8; 2];
    reader.read_exact(&mut soi).ok()?;
    if soi != [0xFF, 0xD8] {
        return None;
    }

    for _ in 0..MAX_JPEG_SEGMENTS {
        let mut byte = read_byte(&mut reader)?;
        while byte != 0xFF {
            byte = read_byte(&mut reader)?;
        }
        let mut marker = read_byte(&mut reader)?;
        while marker == 0xFF {
            marker = read_byte(&mut reader)?;
        }
        if marker == 0x00 {
            return None;
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        let seg_len = read_u16_be(&mut reader)?;
        if seg_len < 2 {
            return None;
        }
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) {
            if seg_len < 7 {
                return None;
            }
            let mut sof = [0u8; 5];
            reader.read_exact(&mut sof).ok()?;
            let height = u32::from(u16::from_be_bytes([sof[1], sof[2]]));
            let width = u32::from(u16::from_be_bytes([sof[3], sof[4]]));
            return Some((width, height));
        }
        reader.seek_relative(i64::from(seg_len - 2)).ok()?;
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn with_temp_file(ext: &str, bytes: &[u8], f: impl FnOnce(&Path)) {
        let root = Path::new("target").join("image-header-tests");
        std::fs::create_dir_all(&root).expect("temp root");
        let path = root.join(format!("{}.{ext}", uuid::Uuid::new_v4()));
        std::fs::write(&path, bytes).expect("write temp image");
        f(&path);
        let _ = std::fs::remove_file(&path);
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend_from_slice(&[0; 4]);
        out
    }

    fn gif_bytes(width: u16, height: u16) -> Vec<u8> {
        let mut out = Vec::from(*b"GIF89a");
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out
    }

    fn webp_vp8_bytes(width: u16, height: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&22u32.to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(b"VP8 ");
        out.extend_from_slice(&10u32.to_le_bytes());
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A]);
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out
    }

    fn webp_vp8l_bytes(width: u32, height: u32) -> Vec<u8> {
        let bits = ((width - 1) & 0x3FFF) | (((height - 1) & 0x3FFF) << 14);
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&17u32.to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(b"VP8L");
        out.extend_from_slice(&5u32.to_le_bytes());
        out.push(0x2F);
        out.extend_from_slice(&bits.to_le_bytes());
        out
    }

    fn webp_vp8x_bytes(width: u32, height: u32) -> Vec<u8> {
        let w = width - 1;
        let h = height - 1;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&22u32.to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(b"VP8X");
        out.extend_from_slice(&10u32.to_le_bytes());
        out.extend_from_slice(&[0x10, 0, 0, 0]);
        out.extend_from_slice(&[w as u8, (w >> 8) as u8, (w >> 16) as u8]);
        out.extend_from_slice(&[h as u8, (h >> 8) as u8, (h >> 16) as u8]);
        out
    }

    fn jpeg_bytes(width: u16, height: u16, with_app0: bool) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8];
        if with_app0 {
            out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
            out.extend_from_slice(b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00");
        }
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    }

    #[test]
    fn probes_supported_raster_formats() {
        let max_bytes = 32 * 1024 * 1024;
        let max_dim = 8192;
        let max_pixels = 24 * 1024 * 1024;

        with_temp_file("png", &png_bytes(1920, 1080), |p| {
            let h = probe_direct_display(p, max_bytes, max_dim, max_pixels).expect("png");
            assert_eq!(
                (h.mime.as_str(), h.width, h.height),
                ("image/png", 1920, 1080)
            );
        });
        with_temp_file("gif", &gif_bytes(320, 240), |p| {
            let h = probe_direct_display(p, max_bytes, max_dim, max_pixels).expect("gif");
            assert_eq!(
                (h.mime.as_str(), h.width, h.height),
                ("image/gif", 320, 240)
            );
        });
        with_temp_file("webp", &webp_vp8_bytes(800, 600), |p| {
            let h = probe_direct_display(p, max_bytes, max_dim, max_pixels).expect("vp8");
            assert_eq!(
                (h.mime.as_str(), h.width, h.height),
                ("image/webp", 800, 600)
            );
        });
        with_temp_file("webp", &webp_vp8l_bytes(1024, 768), |p| {
            let h = probe_direct_display(p, max_bytes, max_dim, max_pixels).expect("vp8l");
            assert_eq!(
                (h.mime.as_str(), h.width, h.height),
                ("image/webp", 1024, 768)
            );
        });
        with_temp_file("webp", &webp_vp8x_bytes(4096, 2160), |p| {
            let h = probe_direct_display(p, max_bytes, max_dim, max_pixels).expect("vp8x");
            assert_eq!(
                (h.mime.as_str(), h.width, h.height),
                ("image/webp", 4096, 2160)
            );
        });
        with_temp_file("jpg", &jpeg_bytes(4000, 3000, true), |p| {
            let h = probe_direct_display(p, max_bytes, max_dim, max_pixels).expect("jpeg");
            assert_eq!(
                (h.mime.as_str(), h.width, h.height),
                ("image/jpeg", 4000, 3000)
            );
        });

        let avif_path = PathBuf::from("tests/fixtures/images/display.avif");
        let h = probe_direct_display(&avif_path, max_bytes, max_dim, max_pixels).expect("avif");
        assert_eq!((h.mime.as_str(), h.width, h.height), ("image/avif", 32, 16));
    }

    #[test]
    fn enforces_dimension_pixel_byte_and_header_validity_budgets() {
        let max_bytes = 32 * 1024 * 1024;
        let max_dim = 8192;
        let max_pixels = 24 * 1024 * 1024;

        with_temp_file("png", &png_bytes(8193, 100), |p| {
            assert!(probe_direct_display(p, max_bytes, max_dim, max_pixels).is_none());
        });
        with_temp_file("png", &png_bytes(5000, 5000), |p| {
            // 25,000,000 pixels < 24 * 1024 * 1024 (25,165,824) passes; test 5017x5017 > 24 MiP
            assert!(probe_direct_display(p, max_bytes, max_dim, max_pixels).is_some());
        });
        with_temp_file("png", &png_bytes(5100, 5100), |p| {
            assert!(probe_direct_display(p, max_bytes, max_dim, max_pixels).is_none());
        });
        with_temp_file("png", &png_bytes(0, 100), |p| {
            assert!(probe_direct_display(p, max_bytes, max_dim, max_pixels).is_none());
        });
        let png = png_bytes(100, 100);
        with_temp_file("png", &png, |p| {
            assert!(probe_direct_display(p, png.len() as u64 - 1, max_dim, max_pixels).is_none());
        });
        with_temp_file("png", &png[..16], |p| {
            assert!(probe_direct_display(p, max_bytes, max_dim, max_pixels).is_none());
        });
        with_temp_file("jpg", &[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02], |p| {
            assert!(probe_direct_display(p, max_bytes, max_dim, max_pixels).is_none());
        });
    }
}
