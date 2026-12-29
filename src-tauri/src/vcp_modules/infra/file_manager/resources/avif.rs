//! Bounded container metadata for the Android static-AVIF display fallback.
//! This does not decode or validate AV1 payloads, and the encoded-byte/pixel
//! budgets are not a promise about the browser decoder's total memory usage.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const MAX_META_BYTES: u64 = 1024 * 1024;
const MAX_BOXES: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Metadata {
    pub size: u64,
    pub width: u32,
    pub height: u32,
}

type ProbeResult<T> = Result<T, String>;

fn invalid(reason: &str) -> String {
    format!("AVIF display metadata: {reason}")
}

fn count_box(remaining: &mut usize) -> ProbeResult<()> {
    *remaining = remaining
        .checked_sub(1)
        .ok_or_else(|| invalid("too many boxes"))?;
    Ok(())
}

struct FileBox {
    kind: [u8; 4],
    body: u64,
    end: u64,
}

fn file_box(
    reader: &mut (impl Read + Seek),
    start: u64,
    parent_end: u64,
    remaining: &mut usize,
) -> ProbeResult<FileBox> {
    count_box(remaining)?;
    if parent_end.saturating_sub(start) < 8 {
        return Err(invalid("truncated box header"));
    }
    reader
        .seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    let mut header = [0; 8];
    reader.read_exact(&mut header).map_err(|e| e.to_string())?;
    let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let kind = [header[4], header[5], header[6], header[7]];
    let (length, header_size) = match length {
        0 => (parent_end - start, 8),
        1 => {
            if parent_end - start < 16 {
                return Err(invalid("truncated extended box header"));
            }
            let mut extended = [0; 8];
            reader
                .read_exact(&mut extended)
                .map_err(|e| e.to_string())?;
            (u64::from_be_bytes(extended), 16)
        }
        value => (u64::from(value), 8),
    };
    let end = start
        .checked_add(length)
        .filter(|end| *end <= parent_end)
        .ok_or_else(|| invalid("box extends beyond its parent"))?;
    if length < header_size {
        return Err(invalid("box is smaller than its header"));
    }
    let body = start
        .checked_add(header_size)
        .ok_or_else(|| invalid("box offset overflow"))?;
    Ok(FileBox { kind, body, end })
}

fn static_avif_brand(reader: &mut impl Read, bytes: u64) -> ProbeResult<()> {
    if bytes < 8 || !bytes.is_multiple_of(4) {
        return Err(invalid("invalid ftyp length"));
    }
    let mut brand = [0; 4];
    reader.read_exact(&mut brand).map_err(|e| e.to_string())?;
    let mut avif = brand == *b"avif";
    let mut sequence = brand == *b"avis";
    // minor_version is an integer, not a compatible brand.
    reader.read_exact(&mut brand).map_err(|e| e.to_string())?;
    for _ in 0..(bytes - 8) / 4 {
        reader.read_exact(&mut brand).map_err(|e| e.to_string())?;
        avif |= brand == *b"avif";
        sequence |= brand == *b"avis";
    }
    if !avif || sequence {
        return Err(invalid("only static avif branding is supported"));
    }
    Ok(())
}

pub(super) fn probe(source: &Path, max_bytes: u64, max_pixels: u64) -> ProbeResult<Metadata> {
    let file = File::open(source).map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    let size = metadata.len();
    if !metadata.is_file() || size == 0 || size > max_bytes {
        return Err(invalid("source exceeds the encoded file budget"));
    }
    let mut reader = BufReader::new(file);
    let mut remaining = MAX_BOXES;
    let mut offset = 0;
    let mut branded = false;
    let mut dimensions = None;
    while offset < size {
        let item = file_box(&mut reader, offset, size, &mut remaining)?;
        if offset == 0 && item.kind != *b"ftyp" {
            return Err(invalid("ftyp must be the first box"));
        }
        match &item.kind {
            b"ftyp" => {
                if branded {
                    return Err(invalid("duplicate ftyp"));
                }
                static_avif_brand(&mut reader, item.end - item.body)?;
                branded = true;
            }
            b"meta" => {
                if dimensions.is_some() || item.end - offset > MAX_META_BYTES {
                    return Err(invalid("duplicate or oversized meta"));
                }
                let length = usize::try_from(item.end - item.body)
                    .map_err(|_| invalid("metadata size overflow"))?;
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).map_err(|e| e.to_string())?;
                dimensions = Some(parse_meta(&bytes, &mut remaining, max_pixels)?);
            }
            b"moov" => return Err(invalid("image sequences are not supported")),
            // In particular, mdat is skipped by seeking to the next top-level
            // header. Its declared size is checked, but its payload is not read.
            _ => {}
        }
        offset = item.end;
    }
    if !branded
        || reader
            .get_ref()
            .metadata()
            .map_err(|e| e.to_string())?
            .len()
            != size
    {
        return Err(invalid("file changed during metadata inspection"));
    }
    let (width, height) = dimensions.ok_or_else(|| invalid("missing meta"))?;
    Ok(Metadata {
        size,
        width,
        height,
    })
}

fn take<'a>(bytes: &mut &'a [u8], length: usize) -> ProbeResult<&'a [u8]> {
    let (value, rest) = bytes
        .split_at_checked(length)
        .ok_or_else(|| invalid("truncated metadata field"))?;
    *bytes = rest;
    Ok(value)
}

fn byte(bytes: &mut &[u8]) -> ProbeResult<u8> {
    Ok(take(bytes, 1)?[0])
}

fn word(bytes: &mut &[u8]) -> ProbeResult<u16> {
    let value = take(bytes, 2)?;
    Ok(u16::from_be_bytes([value[0], value[1]]))
}

fn dword(bytes: &mut &[u8]) -> ProbeResult<u32> {
    let value = take(bytes, 4)?;
    Ok(u32::from_be_bytes([value[0], value[1], value[2], value[3]]))
}

fn full_box(bytes: &mut &[u8]) -> ProbeResult<(u8, u32)> {
    let value = dword(bytes)?;
    Ok(((value >> 24) as u8, value & 0x00ff_ffff))
}

struct SliceBox<'a> {
    kind: [u8; 4],
    body: &'a [u8],
}

fn next_box<'a>(bytes: &mut &'a [u8], remaining: &mut usize) -> ProbeResult<Option<SliceBox<'a>>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    count_box(remaining)?;
    let parent_length = bytes.len();
    let size = dword(bytes)?;
    let kind = take(bytes, 4)?;
    let kind = [kind[0], kind[1], kind[2], kind[3]];
    let (size, header) = match size {
        0 => (parent_length as u64, 8),
        1 => {
            let value = take(bytes, 8)?;
            let size = u64::from_be_bytes([
                value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
            ]);
            (size, 16)
        }
        value => (u64::from(value), 8),
    };
    let length = size
        .checked_sub(header)
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| invalid("invalid metadata box length"))?;
    Ok(Some(SliceBox {
        kind,
        body: take(bytes, length)?,
    }))
}

fn parse_primary(mut bytes: &[u8]) -> ProbeResult<u32> {
    let (version, flags) = full_box(&mut bytes)?;
    if flags != 0 {
        return Err(invalid("unsupported pitm flags"));
    }
    let id = match version {
        0 => u32::from(word(&mut bytes)?),
        1 => dword(&mut bytes)?,
        _ => return Err(invalid("unsupported pitm version")),
    };
    if id == 0 || !bytes.is_empty() {
        return Err(invalid("invalid primary item"));
    }
    Ok(id)
}

fn parse_meta(mut bytes: &[u8], remaining: &mut usize, max_pixels: u64) -> ProbeResult<(u32, u32)> {
    if full_box(&mut bytes)? != (0, 0) {
        return Err(invalid("unsupported meta version or flags"));
    }
    let mut primary = None;
    let mut properties = None;
    while let Some(item) = next_box(&mut bytes, remaining)? {
        match &item.kind {
            b"pitm" => {
                if primary.replace(parse_primary(item.body)?).is_some() {
                    return Err(invalid("duplicate pitm"));
                }
            }
            b"iprp" if properties.is_some() => return Err(invalid("duplicate iprp")),
            b"iprp" => properties = Some(item.body),
            _ => {}
        }
    }
    parse_properties(
        properties.ok_or_else(|| invalid("missing iprp"))?,
        primary.ok_or_else(|| invalid("missing pitm"))?,
        remaining,
        max_pixels,
    )
}

#[derive(Clone, Copy)]
enum Property {
    Dimensions(u32, u32),
    Rotation(u8),
    Crop,
    Other,
}

fn dimensions(mut bytes: &[u8], max_pixels: u64) -> ProbeResult<Property> {
    if full_box(&mut bytes)? != (0, 0) {
        return Err(invalid("unsupported ispe version or flags"));
    }
    let width = dword(&mut bytes)?;
    let height = dword(&mut bytes)?;
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| invalid("pixel count overflow"))?;
    if width == 0 || height == 0 || pixels > max_pixels || !bytes.is_empty() {
        return Err(invalid("invalid or oversized spatial extents"));
    }
    Ok(Property::Dimensions(width, height))
}

fn parse_properties(
    mut bytes: &[u8],
    primary: u32,
    remaining: &mut usize,
    max_pixels: u64,
) -> ProbeResult<(u32, u32)> {
    let mut container = None;
    let mut association_boxes = Vec::new();
    while let Some(item) = next_box(&mut bytes, remaining)? {
        match &item.kind {
            b"ipco" => {
                if container.replace(item.body).is_some() {
                    return Err(invalid("duplicate ipco"));
                }
            }
            b"ipma" => association_boxes.push(item.body),
            _ => {}
        }
    }
    let mut bytes = container.ok_or_else(|| invalid("missing ipco"))?;
    let mut properties = Vec::new();
    while let Some(item) = next_box(&mut bytes, remaining)? {
        // Preserve every property's 1-based index, including unneeded types.
        properties.push(match &item.kind {
            b"ispe" => dimensions(item.body, max_pixels)?,
            b"irot" => {
                if item.body.len() != 1 || item.body[0] > 3 {
                    return Err(invalid("invalid irot"));
                }
                Property::Rotation(item.body[0])
            }
            b"clap" => Property::Crop,
            _ => Property::Other,
        });
    }
    let mut size = None;
    let mut rotation = None;
    let mut primary_entries = 0;
    for mut bytes in association_boxes {
        let (version, flags) = full_box(&mut bytes)?;
        if version > 1 || flags & !1 != 0 {
            return Err(invalid("unsupported ipma version or flags"));
        }
        let entries = dword(&mut bytes)?;
        // Each entry consumes at least an item ID and association count. This
        // check bounds the loop before trusting its declared entry count.
        let minimum_entry_bytes = if version == 0 { 3 } else { 5 };
        if u64::from(entries) > (bytes.len() / minimum_entry_bytes) as u64 {
            return Err(invalid("truncated ipma entries"));
        }
        for _ in 0..entries {
            let id = if version == 0 {
                u32::from(word(&mut bytes)?)
            } else {
                dword(&mut bytes)?
            };
            let count = byte(&mut bytes)?;
            if id == primary {
                primary_entries += 1;
                if primary_entries > 1 {
                    return Err(invalid("ambiguous primary associations"));
                }
            }
            for _ in 0..count {
                let (index, essential) = if flags & 1 == 0 {
                    let value = byte(&mut bytes)?;
                    (usize::from(value & 0x7f), value & 0x80 != 0)
                } else {
                    let value = word(&mut bytes)?;
                    (usize::from(value & 0x7fff), value & 0x8000 != 0)
                };
                if index == 0 {
                    if essential {
                        return Err(invalid("essential property has index zero"));
                    }
                    continue;
                }
                let property = properties
                    .get(index - 1)
                    .ok_or_else(|| invalid("property index outside ipco"))?;
                if id != primary {
                    continue;
                }
                match *property {
                    Property::Dimensions(width, height) => {
                        if size.replace((width, height)).is_some() {
                            return Err(invalid("multiple primary spatial extents"));
                        }
                    }
                    Property::Rotation(angle) => {
                        if rotation.replace(angle).is_some() {
                            return Err(invalid("multiple primary rotations"));
                        }
                    }
                    Property::Crop => {
                        return Err(invalid(
                            "primary crop is not supported by the display fallback",
                        ))
                    }
                    Property::Other => {}
                }
            }
        }
        if !bytes.is_empty() {
            return Err(invalid("trailing ipma data"));
        }
    }
    let (width, height) = size.ok_or_else(|| invalid("primary item has no spatial extents"))?;
    Ok(if rotation.is_some_and(|angle| angle % 2 == 1) {
        (height, width)
    } else {
        (width, height)
    })
}
