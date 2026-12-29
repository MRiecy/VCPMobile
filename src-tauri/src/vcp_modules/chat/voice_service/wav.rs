//! Strict PCM16 mono RIFF reader for the native ASR export.

pub(super) fn pcm16_mono(bytes: &[u8], sample_rate: u32) -> Result<Vec<u8>, String> {
    let mut pcm = Vec::new();
    read_pcm16_mono(bytes, sample_rate, |chunk| pcm.extend_from_slice(chunk))?;
    Ok(pcm)
}

pub(super) fn pcm16_mono_sample_count(bytes: &[u8], sample_rate: u32) -> Result<usize, String> {
    read_pcm16_mono(bytes, sample_rate, |_| {})
}

fn read_pcm16_mono(
    bytes: &[u8],
    sample_rate: u32,
    mut consume: impl FnMut(&[u8]),
) -> Result<usize, String> {
    let invalid = || "语音服务返回的 WAV 音频格式无效。".to_string();
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(invalid());
    }
    let read_u16 = |slice: &[u8]| u16::from_le_bytes([slice[0], slice[1]]);
    let read_u32 = |slice: &[u8]| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
    let end = (read_u32(&bytes[4..8]) as usize)
        .checked_add(8)
        .ok_or_else(invalid)?;
    if end > bytes.len() || end < 12 {
        return Err(invalid());
    }
    let mut position = 12usize;
    let mut format_found = false;
    let mut sample_count = 0;
    while position < end {
        if end - position < 8 {
            return Err(invalid());
        }
        let id = &bytes[position..position + 4];
        let size = read_u32(&bytes[position + 4..position + 8]) as usize;
        let start = position + 8;
        let chunk_end = start
            .checked_add(size)
            .filter(|value| *value <= end)
            .ok_or_else(invalid)?;
        if id == b"fmt " {
            if size < 16 || format_found {
                return Err(invalid());
            }
            let format = &bytes[start..chunk_end];
            if read_u16(format) != 1
                || read_u16(&format[2..]) != 1
                || read_u32(&format[4..]) != sample_rate
                || read_u16(&format[12..]) != 2
                || read_u16(&format[14..]) != 16
            {
                return Err("语音服务需要单声道 PCM16 音频及约定采样率。".into());
            }
            format_found = true;
        } else if id == b"data" {
            if !size.is_multiple_of(2) {
                return Err(invalid());
            }
            sample_count += size / 2;
            consume(&bytes[start..chunk_end]);
        }
        position = chunk_end
            .checked_add(size % 2)
            .filter(|value| *value <= end)
            .ok_or_else(invalid)?;
    }
    if !format_found || sample_count == 0 {
        return Err(invalid());
    }
    Ok(sample_count)
}
